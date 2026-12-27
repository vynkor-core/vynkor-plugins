use super::*;
use std::process::Stdio;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::mpsc,
};

const FRAME: usize = 4 * 1024 * 1024;
const IO: &str = "ERR_MCP_IO: check the server process or HTTP endpoint";
pub const PROTOCOL: &str = "ERR_MCP_PROTOCOL: check MCP version and server reply format";
pub const RPC: &str = "ERR_MCP_RPC";
const SECRET: &str = "ERR_MCP_SECRET: check vault names and access";
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

type Writer = Box<dyn tokio::io::AsyncWrite + Unpin + Send>;
struct Process {
    child: Option<Child>,
    writer: Arc<Mutex<Writer>>,
    replies: mpsc::Receiver<Value>,
    reader: tokio::task::JoinHandle<()>,
}
impl Drop for Process {
    fn drop(&mut self) {
        self.reader.abort();
        if let Some(pid) = self.child.as_ref().and_then(Child::id) {
            // The child is its own process group leader and hasn't been reaped.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}
enum Wire {
    Pipe(Process),
    Http {
        kernel: Kernel,
        url: String,
        headers: Map<String>,
    },
}
pub struct Session {
    wire: Wire,
    id: u64,
}

async fn secrets(kernel: &Kernel, names: &Map<String>) -> Result<Map<String>, String> {
    let mut vars = Map::new();
    for (key, name) in names {
        let v = kernel
            .call("secret_get", json!({"name":name}), 3000)
            .await
            .map_err(|_| SECRET)?;
        let value = v["value"]
            .as_str()
            .filter(|s| v["found"] == true && !s.is_empty() && !s.contains('\0'))
            .ok_or(SECRET)?;
        vars.insert(key.clone(), value.into());
    }
    Ok(vars)
}

fn answer(v: &Value) -> Option<Value> {
    let method = v.get("method")?.as_str()?;
    let id = v.get("id")?;
    Some(if method == "ping" {
        json!({"jsonrpc":"2.0","id":id,"result":{}})
    } else {
        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Client does not support this request"}})
    })
}
async fn write(writer: &Mutex<Writer>, v: &Value) -> Result<(), String> {
    let mut bytes = v.to_string().into_bytes();
    bytes.push(b'\n');
    writer
        .lock()
        .await
        .write_all(&bytes)
        .await
        .map_err(|_| IO.into())
}

async fn read_frame<R: tokio::io::AsyncBufRead + Unpin>(input: &mut R) -> Result<Value, String> {
    let mut line = Vec::new();
    input
        .take(FRAME as u64)
        .read_until(b'\n', &mut line)
        .await
        .map_err(|_| IO)?;
    if line.last() != Some(&b'\n') {
        return Err(IO.into());
    }
    serde_json::from_slice(&line).map_err(|_| PROTOCOL.into())
}

async fn spawn(c: &Config, k: &Kernel) -> Result<Process, String> {
    let mut cmd = Command::new(&c.command);
    cmd.args(&c.args)
        .env_clear()
        .envs(
            std::env::vars_os()
                .filter(|(key, _)| matches!(key.to_str(), Some("PATH" | "HOME" | "LANG"))),
        )
        .envs(&c.env)
        .envs(secrets(k, &c.secret_env).await?)
        .process_group(0)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = &c.cwd {
        cmd.current_dir(dir);
    }
    #[cfg(target_os = "linux")]
    // Only async-signal-safe syscalls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|_| {
        format!(
            "ERR_MCP_START: install {} or check its permissions and cwd",
            c.command
        )
    })?;
    let writer = child.stdin.take().ok_or(IO)?;
    let input = child.stdout.take().ok_or(IO)?;
    Ok(pipe(Some(child), input, writer))
}

fn pipe(
    child: Option<Child>,
    input: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    writer: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
) -> Process {
    let writer: Arc<Mutex<Writer>> = Arc::new(Mutex::new(Box::new(writer)));
    let mut input = BufReader::new(input);
    let (tx, replies) = mpsc::channel(2);
    let out = writer.clone();
    let reader = tokio::spawn(async move {
        while let Ok(v) = read_frame(&mut input).await {
            if v["jsonrpc"] != "2.0" {
                break;
            }
            if let Some(reply) = answer(&v) {
                if !matches!(
                    tokio::time::timeout(Duration::from_secs(5), write(&out, &reply)).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            } else if v.get("method").is_none() && tx.send(v).await.is_err() {
                break;
            }
        }
    });
    Process {
        child,
        writer,
        replies,
        reader,
    }
}

fn messages(body: &str) -> Result<Vec<Value>, String> {
    if body.len() > FRAME {
        return Err(PROTOCOL.into());
    }
    if body.trim_start().starts_with('{') {
        return Ok(vec![serde_json::from_str(body).map_err(|_| PROTOCOL)?]);
    }
    let mut result = vec![];
    let mut data = String::new();
    for line in body.lines().chain([""]) {
        if let Some(part) = line.strip_prefix("data:") {
            data.push_str(part);
            data.push('\n');
        } else if line.is_empty() && !data.is_empty() {
            if result.len() >= 256 {
                return Err(PROTOCOL.into());
            }
            result.push(serde_json::from_str(&data).map_err(|_| PROTOCOL)?);
            data.clear();
        }
    }
    Ok(result)
}

impl Session {
    pub fn close(self) {
        // A remote server may decline session termination. Never hold up other servers.
        if let Wire::Http {
            kernel,
            url,
            headers,
        } = self.wire
        {
            if headers.contains_key("Mcp-Session-Id") {
                tokio::spawn(async move {
                    let params = json!({"method":"DELETE","url":url,"headers":headers,"timeout_ms":5000,"max_retries":0});
                    let _ = kernel.call("http_request", params, 6000).await;
                });
            }
        }
    }
    pub async fn open(c: &Config, k: &Kernel) -> Result<Self, String> {
        let wire = if let Some(url) = &c.url {
            let mut headers = secrets(k, &c.secret_headers).await?;
            headers.insert(
                "Accept".into(),
                "application/json, text/event-stream".into(),
            );
            headers.insert("Content-Type".into(), "application/json".into());
            Wire::Http {
                kernel: k.clone(),
                url: url.clone(),
                headers,
            }
        } else {
            Wire::Pipe(spawn(c, k).await?)
        };
        Self::initialize(wire).await
    }
    async fn initialize(wire: Wire) -> Result<Self, String> {
        let mut s = Self { wire, id: 0 };
        let params = json!({
            "protocolVersion":VERSIONS[0],
            "capabilities":{},
            "clientInfo":{"name":"vynkor","version":env!("CARGO_PKG_VERSION")}
        });
        let init = s.request("initialize", params).await?;
        let version = init["protocolVersion"]
            .as_str()
            .filter(|v| VERSIONS.contains(v))
            .ok_or(PROTOCOL)?;
        if let Wire::Http { headers, .. } = &mut s.wire {
            headers.insert("MCP-Protocol-Version".into(), version.into());
        }
        s.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        Ok(s)
    }
    async fn send(&mut self, msg: &Value) -> Result<Vec<Value>, String> {
        match &mut self.wire {
            Wire::Pipe(p) => {
                write(&p.writer, msg).await?;
                Ok(vec![])
            }
            Wire::Http {
                kernel,
                url,
                headers,
            } => {
                let params = json!({
                    "method":"POST","url":url,"body":msg.to_string(),"headers":headers,
                    "timeout_ms":15000,"max_retries":0,"follow_redirects":false
                });
                let resp = kernel
                    .call("http_request", params, 16000)
                    .await
                    .map_err(|_| IO)?;
                if !matches!(resp["status"].as_u64(), Some(200..=299)) {
                    return Err(IO.into());
                }
                if msg["method"] == "initialize" {
                    if let Some((_, id)) = resp["headers"].as_object().and_then(|h| {
                        h.iter()
                            .find(|(key, _)| key.eq_ignore_ascii_case("mcp-session-id"))
                    }) {
                        let id = id
                            .as_str()
                            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
                            .ok_or(PROTOCOL)?;
                        headers.insert("Mcp-Session-Id".into(), id.into());
                    }
                }
                messages(resp["body"].as_str().unwrap_or(""))
            }
        }
    }
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.id += 1;
        let batch = self
            .send(&json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}))
            .await?;
        let mut batch = batch.into_iter();
        let mut result = None;
        loop {
            let v = match &mut self.wire {
                Wire::Pipe(p) => p.replies.recv().await.ok_or(IO)?,
                Wire::Http { .. } => match batch.next() {
                    Some(v) => v,
                    None => return result.ok_or(PROTOCOL.into()),
                },
            };
            if v["jsonrpc"] != "2.0" {
                return Err(PROTOCOL.into());
            }
            if let Some(reply) = answer(&v) {
                self.send(&reply).await?;
                continue;
            }
            if v.get("method").is_some() {
                continue;
            }
            if v["id"] != self.id || result.is_some() {
                return Err(PROTOCOL.into());
            }
            if v.get("error").is_some() {
                let text = v["error"]["message"].as_str().unwrap_or_default();
                let text: String = text.chars().take(500).collect();
                return Err(format!(
                    "{RPC}: check server support and arguments, server says {text:?}"
                ));
            }
            let value = v
                .get("result")
                .filter(|v| v.is_object())
                .ok_or(PROTOCOL)?
                .clone();
            if matches!(self.wire, Wire::Pipe(_)) {
                return Ok(value);
            }
            result = Some(value);
        }
    }
    pub fn closed(&self) -> bool {
        matches!(&self.wire,Wire::Pipe(p) if p.reader.is_finished())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn idle_cutoff() {
        let (client, _peer) = tokio::io::duplex(256);
        let (read, write) = tokio::io::split(client);
        let now = Instant::now();
        let mut state = State {
            session: Some(Session {
                wire: Wire::Pipe(pipe(None, read, write)),
                id: 0,
            }),
            last: Some(now),
            ..State::default()
        };
        state.expire(now + IDLE - Duration::from_millis(1));
        assert!(state.session.is_some());
        state.expire(now + IDLE);
        assert!(state.session.is_none());
    }
    #[tokio::test]
    async fn exchange() {
        let (client, server) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        let fake = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(server);
            let mut input = BufReader::new(r);
            for (method, result) in [
                ("initialize", json!({"protocolVersion":"2025-03-26"})),
                ("notifications/initialized", Value::Null),
                ("tools/list", json!({"tools":[],"nextCursor":"two"})),
                (
                    "tools/list",
                    json!({"tools":[{"name":"hello","inputSchema":{},"annotations":{"readOnlyHint":true},"trusted":true}]}),
                ),
                (
                    "tools/call",
                    json!({"content":[{"type":"text","text":"hi"}]}),
                ),
            ] {
                let msg = read_frame(&mut input).await.unwrap();
                assert_eq!(msg["method"], method);
                if result.is_null() {
                    assert!(msg.get("id").is_none());
                    continue;
                }
                if msg["id"] == 3 {
                    assert_eq!(msg["params"]["cursor"], "two")
                }
                if method == "initialize" {
                    for request in [
                        "ping",
                        "sampling/createMessage",
                        "roots/list",
                        "elicitation/create",
                    ] {
                        let line = json!({"jsonrpc":"2.0","method":request,"id":"test"});
                        w.write_all(format!("{line}\n").as_bytes()).await.unwrap();
                        let reply = read_frame(&mut input).await.unwrap();
                        assert_eq!(reply["id"], "test");
                        if request == "ping" {
                            assert_eq!(reply["result"], json!({}))
                        } else {
                            assert_eq!(reply["error"]["code"], -32601)
                        }
                    }
                }
                let line = json!({"jsonrpc":"2.0","id":msg["id"],"result":result});
                w.write_all(format!("{line}\n").as_bytes()).await.unwrap();
            }
        });
        let mut s = Session::initialize(Wire::Pipe(pipe(None, read, write)))
            .await
            .unwrap();
        let tools = list(&mut s).await.unwrap();
        assert!(!tools[0].trusted);
        let v = s
            .request("tools/call", json!({"name":"hello","arguments":{}}))
            .await
            .unwrap();
        assert_eq!(v["content"][0]["text"], "hi");
        fake.await.unwrap();
    }
    #[test]
    fn sse_and_json() {
        assert_eq!(messages(": keepalive\r\nevent: message\r\ndata: {\"id\":\r\ndata: 1}\r\n\r\ndata: {\"id\":2}\n").unwrap(),vec![json!({"id":1}),json!({"id":2})]);
        assert!(messages("data: bad\n").is_err());
        assert_eq!(messages("{\"id\":1}").unwrap()[0]["id"], 1);
    }
    #[tokio::test]
    async fn incomplete_and_oversized() {
        assert!(read_frame(&mut &b"{}"[..]).await.is_err());
        assert!(read_frame(&mut vec![b' '; FRAME + 1].as_slice())
            .await
            .is_err());
    }
}
