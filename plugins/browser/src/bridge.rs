//! Plugin side of the extension link: a unix socket server holding at most
//! one extension connection, with id-correlated request/response.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

/// One line from the extension may carry a screenshot; cap it.
const MAX_LINE: usize = 48 * 1024 * 1024;

type Pending = HashMap<u64, oneshot::Sender<Result<Value, String>>>;

struct Conn {
    generation: u64,
    tx: mpsc::Sender<String>,
}

#[derive(Default)]
pub struct Bridge {
    conn: Mutex<Option<Conn>>,
    pending: Mutex<Pending>,
    hello: Mutex<Option<Value>>,
    next_id: AtomicU64,
    generations: AtomicU64,
}

pub fn not_connected() -> String {
    "ERR_BROWSER_NOT_CONNECTED: no browser extension is connected (install the extension and the \
     native host: `browser --install-native-host`)"
        .to_string()
}

impl Bridge {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn connected(&self) -> bool {
        self.conn.lock().unwrap().is_some()
    }

    pub fn hello(&self) -> Option<Value> {
        self.hello.lock().unwrap().clone()
    }

    /// Bind `path` (0600), replacing a stale socket file but never a live
    /// one, then accept forever. A new connection replaces the old one:
    /// the newest browser session wins.
    pub async fn listen(
        self: Arc<Self>,
        path: &Path,
    ) -> Result<tokio::task::JoinHandle<()>, String> {
        if path.exists() {
            if UnixStream::connect(path).await.is_ok() {
                return Err(format!(
                    "{} is in use by another browser plugin",
                    path.display()
                ));
            }
            std::fs::remove_file(path)
                .map_err(|e| format!("remove stale {}: {e}", path.display()))?;
        }
        let listener =
            UnixListener::bind(path).map_err(|e| format!("bind {}: {e}", path.display()))?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("chmod {}: {e}", path.display()))?;
        }
        Ok(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => self.clone().attach(stream),
                    Err(e) => {
                        eprintln!("[browser] accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }))
    }

    /// Take over a freshly accepted connection.
    pub fn attach(self: Arc<Self>, stream: UnixStream) {
        let generation = self.generations.fetch_add(1, Ordering::SeqCst) + 1;
        let (r, mut w) = stream.into_split();
        let (tx, mut rx) = mpsc::channel::<String>(64);
        if self
            .conn
            .lock()
            .unwrap()
            .replace(Conn { generation, tx })
            .is_some()
        {
            // Requests sent to the old connection will never be answered.
            self.fail_all("ERR_BROWSER_NOT_CONNECTED: the browser reconnected mid-request");
        }
        *self.hello.lock().unwrap() = None;
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if w.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let mut reader = BufReader::new(r);
            let mut line = String::new();
            loop {
                line.clear();
                match (&mut reader)
                    .take(MAX_LINE as u64)
                    .read_line(&mut line)
                    .await
                {
                    Ok(0) | Err(_) => break,
                    Ok(_) if !line.ends_with('\n') && line.len() >= MAX_LINE => {
                        eprintln!("[browser] extension message over {MAX_LINE} bytes; dropping the connection");
                        break;
                    }
                    Ok(_) => self.on_line(generation, line.trim()),
                }
            }
            self.detach(generation);
        });
    }

    fn on_line(&self, generation: u64, line: &str) {
        if line.is_empty() {
            return;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            eprintln!("[browser] ignoring non-JSON line from the extension");
            return;
        };
        if msg["type"] == "hello" {
            if self.conn.lock().unwrap().as_ref().map(|c| c.generation) == Some(generation) {
                *self.hello.lock().unwrap() = Some(msg);
            }
            return;
        }
        let Some(id) = msg["id"].as_u64() else { return };
        if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
            let result = if msg["ok"].as_bool() == Some(true) {
                Ok(msg["result"].clone())
            } else {
                Err(format!(
                    "ERR_BROWSER_EXTENSION: {}",
                    msg["error"]
                        .as_str()
                        .unwrap_or("the extension reported an error")
                ))
            };
            let _ = tx.send(result);
        }
    }

    fn detach(&self, generation: u64) {
        let mut conn = self.conn.lock().unwrap();
        if conn.as_ref().map(|c| c.generation) == Some(generation) {
            *conn = None;
            drop(conn);
            *self.hello.lock().unwrap() = None;
            self.fail_all("ERR_BROWSER_NOT_CONNECTED: the browser disconnected mid-request");
        }
    }

    fn fail_all(&self, why: &str) {
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(why.to_string()));
        }
    }

    /// Send `{id, op, args}` to the extension and wait for its reply.
    pub async fn call(&self, op: &str, args: Value, timeout: Duration) -> Result<Value, String> {
        let tx = self
            .conn
            .lock()
            .unwrap()
            .as_ref()
            .map(|c| c.tx.clone())
            .ok_or_else(not_connected)?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, reply_tx);
        let mut line = json!({"id": id, "op": op, "args": args}).to_string();
        line.push('\n');
        if tx.send(line).await.is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(not_connected());
        }
        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(not_connected()),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(format!(
                    "ERR_BROWSER_TIMEOUT: the extension did not answer {op} within {} ms",
                    timeout.as_millis()
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncBufReadExt;

    /// A fake extension on the far side of the socket: answers `tabs`,
    /// fails everything else, after sending hello.
    async fn fake_extension(path: &Path) -> tokio::task::JoinHandle<()> {
        let stream = UnixStream::connect(path).await.unwrap();
        tokio::spawn(async move {
            let (r, mut w) = stream.into_split();
            w.write_all(b"{\"type\":\"hello\",\"browser\":\"chromium\"}\n")
                .await
                .unwrap();
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let reply = if req["op"] == "tabs" {
                    json!({"id": req["id"], "ok": true, "result": {"tabs": [{"id": 1}]}})
                } else if req["op"] == "hang" {
                    continue;
                } else {
                    json!({"id": req["id"], "ok": false, "error": "nope"})
                };
                w.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
        })
    }

    async fn wait_connected(b: &Bridge) {
        for _ in 0..100 {
            if b.connected() && b.hello().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never connected");
    }

    #[tokio::test]
    async fn request_reply_errors_timeouts_and_disconnects() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.sock");
        let bridge = Bridge::new();
        bridge.clone().listen(&path).await.unwrap();
        let mode = std::fs::metadata(&path).map(|m| {
            use std::os::unix::fs::PermissionsExt;
            m.permissions().mode() & 0o777
        });
        assert_eq!(mode.unwrap(), 0o600);

        let err = bridge
            .call("tabs", json!({}), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(err.starts_with("ERR_BROWSER_NOT_CONNECTED"));

        let ext = fake_extension(&path).await;
        wait_connected(&bridge).await;
        assert_eq!(bridge.hello().unwrap()["browser"], "chromium");
        let r = bridge
            .call("tabs", json!({}), Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(r["tabs"][0]["id"], 1);
        let e = bridge
            .call("open", json!({}), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(e, "ERR_BROWSER_EXTENSION: nope");
        let e = bridge
            .call("hang", json!({}), Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(e.starts_with("ERR_BROWSER_TIMEOUT"), "{e}");

        ext.abort();
        for _ in 0..100 {
            if !bridge.connected() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!bridge.connected(), "disconnect detected");
    }

    #[tokio::test]
    async fn stale_socket_is_replaced_but_a_live_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.sock");
        std::fs::write(&path, b"").unwrap();
        let first = Bridge::new();
        first.clone().listen(&path).await.unwrap();
        let err = Bridge::new().listen(&path).await.unwrap_err();
        assert!(err.contains("in use"), "{err}");
    }
}
