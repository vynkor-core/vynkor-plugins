//! `llama-server` as a child process, spoken to over a private Unix socket.
//!
//! The card list never changes, and this model cannot rewind its state, so
//! the state right after the list is saved once and put back before every
//! phrase. That is what makes an answer take a fraction of a second.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

const START_LIMIT: Duration = Duration::from_secs(60);
const REPLY_LIMIT: u64 = 4 << 20;
/// Stands for the phrase while the prompt is cut in two.
const MARK: &str = "@@";
const SAVED: &str = "core";
const DIR_PREFIX: &str = "vyn-reflex-";
const SOCKET: &str = "llama.sock";

/// The model's pick: the number it wrote and how sure it was.
#[derive(Debug, Clone, PartialEq)]
pub struct Pick {
    pub answer: String,
    pub sure: f64,
}

pub struct Model {
    child: Child,
    #[cfg(not(target_os = "linux"))]
    _guard: Option<Child>,
    socket: PathBuf,
    head: String,
    tail: String,
    /// Holds the socket and the saved state; removed with the model.
    _dir: TempDir,
}

/// Without `prctl` nothing ends the model when the plugin is killed: a small shell waits
/// for that. It goes away with the model.
#[cfg(any(not(target_os = "linux"), test))]
fn guard(plugin: u32, model: u32) -> std::io::Result<Child> {
    let wait = r#"while kill -0 "$1" 2>/dev/null; do sleep 1; done; kill -9 "$2""#;
    Command::new("/bin/sh")
        .args(["-c", wait, "sh", &plugin.to_string(), &model.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
}

impl Model {
    pub async fn start(
        server: &str,
        weights: &Path,
        threads: usize,
        system: &str,
    ) -> Result<Self, String> {
        if !weights.is_file() {
            return Err(format!("model file not found: {}", weights.display()));
        }
        remove_leftovers(&std::env::temp_dir());
        // 0700, so other users cannot reach the socket
        let dir = tempfile::Builder::new()
            .prefix(DIR_PREFIX)
            .tempdir()
            .map_err(|e| format!("temp dir: {e}"))?;
        let socket = dir.path().join(SOCKET);
        let mut cmd = Command::new(server);
        cmd.arg("--model")
            .arg(weights)
            .args(["--ctx-size", "2048", "--parallel", "1", "--cache-ram", "0"])
            .args(["--threads", &threads.to_string()])
            .arg("--slot-save-path")
            .arg(dir.path())
            .arg("--host")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(target_os = "linux")]
        // SAFETY: prctl is async-signal-safe and touches no memory of ours.
        unsafe {
            // the child must not outlive a killed plugin
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| format!("{server}: {e}"))?;
        #[cfg(not(target_os = "linux"))]
        let guard = child
            .id()
            .and_then(|pid| guard(std::process::id(), pid).ok());
        let mut model = Self {
            child,
            #[cfg(not(target_os = "linux"))]
            _guard: guard,
            socket,
            head: String::new(),
            tail: String::new(),
            _dir: dir,
        };
        tokio::time::timeout(START_LIMIT, model.prepare(system))
            .await
            .map_err(|_| "llama-server did not get ready in time".to_string())??;
        Ok(model)
    }

    async fn prepare(&mut self, system: &str) -> Result<(), String> {
        while self.get("/health").await.is_err() {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(format!("llama-server stopped at start: {status}"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let talk = json!({
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": format!("say: {MARK}")},
            ],
            "chat_template_kwargs": {"enable_thinking": false},
        });
        let whole = self.post("/apply-template", &talk).await?;
        let whole = whole["prompt"].as_str().ok_or("no prompt from template")?;
        let (head, tail) = whole.rsplit_once(MARK).ok_or("template lost the phrase")?;
        (self.head, self.tail) = (head.to_string(), tail.to_string());

        // Only tokens that no phrase can change may be saved.
        let (a, b) = (self.tokens("xx").await?, self.tokens("да").await?);
        let same = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
        self.post(
            "/completion",
            &json!({"prompt": a[..same], "n_predict": 0, "cache_prompt": true}),
        )
        .await?;
        self.post("/slots/0?action=save", &json!({"filename": SAVED}))
            .await?;
        Ok(())
    }

    async fn tokens(&self, phrase: &str) -> Result<Vec<Value>, String> {
        let text = format!("{}{phrase}{}", self.head, self.tail);
        let r = self
            .post(
                "/tokenize",
                &json!({"content": text, "parse_special": true}),
            )
            .await?;
        Ok(r["tokens"].as_array().ok_or("no tokens")?.clone())
    }

    pub async fn pick(&self, phrase: &str) -> Result<Pick, String> {
        // a phrase must not be able to write chat markup
        let phrase = phrase.replace(['<', '>', '|'], " ");
        self.post("/slots/0?action=restore", &json!({"filename": SAVED}))
            .await?;
        let r = self
            .post(
                "/completion",
                &json!({
                    "prompt": format!("{}{phrase}{}", self.head, self.tail),
                    "n_predict": 4, "temperature": 0, "n_probs": 1, "cache_prompt": true,
                }),
            )
            .await?;
        read_pick(&r).ok_or_else(|| "unexpected answer from llama-server".to_string())
    }

    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        http(&self.socket, "GET", path, "").await
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, String> {
        http(&self.socket, "POST", path, &body.to_string()).await
    }
}

/// A killed plugin leaves its directory (about 40 MB) behind. Nobody answers
/// on the socket in it any more, which tells it from one in use.
fn remove_leftovers(temp: &Path) {
    for entry in std::fs::read_dir(temp).into_iter().flatten().flatten() {
        if !entry.file_name().to_string_lossy().starts_with(DIR_PREFIX) {
            continue;
        }
        let dir = entry.path();
        let dead = std::os::unix::net::UnixStream::connect(dir.join(SOCKET))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused);
        if dead {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Without probabilities the answer cannot be trusted, so there is no pick.
fn read_pick(r: &Value) -> Option<Pick> {
    let probs = r["completion_probabilities"].as_array()?;
    if probs.is_empty() {
        return None;
    }
    let sum = probs
        .iter()
        .map(|p| p["logprob"].as_f64())
        .sum::<Option<f64>>()?;
    Some(Pick {
        answer: r["content"].as_str()?.trim().to_string(),
        sure: sum.exp(),
    })
}

/// One request per connection; llama-server answers with a plain body.
async fn http(socket: &Path, method: &str, path: &str, body: &str) -> Result<Value, String> {
    let fail = |e: std::io::Error| format!("llama-server: {e}");
    let mut s = UnixStream::connect(socket).await.map_err(fail)?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await.map_err(fail)?;
    s.write_all(body.as_bytes()).await.map_err(fail)?;
    let mut raw = Vec::new();
    s.take(REPLY_LIMIT)
        .read_to_end(&mut raw)
        .await
        .map_err(fail)?;
    let cut = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("llama-server: broken reply")?;
    let (head, body) = (String::from_utf8_lossy(&raw[..cut]), &raw[cut + 4..]);
    if head.split_whitespace().nth(1) != Some("200") {
        let line = head.lines().next().unwrap_or_default();
        return Err(format!("llama-server: {path}: {line}"));
    }
    serde_json::from_slice(body).map_err(|e| format!("llama-server: {path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_model_ends_with_a_killed_plugin() {
        let sleep = || Command::new("sleep").arg("60").kill_on_drop(true).spawn();
        let (mut plugin, mut model) = (sleep().unwrap(), sleep().unwrap());
        let _guard = guard(plugin.id().unwrap(), model.id().unwrap()).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(model.try_wait().unwrap().is_none(), "not while it lives");
        plugin.kill().await.unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), model.wait()).await;
        assert!(!ended.expect("the model stayed").unwrap().success());
    }

    #[test]
    fn sureness_is_the_product_of_every_token() {
        let half = 0.5f64.ln();
        let r = json!({"content": "12", "completion_probabilities":
            [{"logprob": half}, {"logprob": half}]});
        let p = read_pick(&r).unwrap();
        assert_eq!(p.answer, "12");
        assert!((p.sure - 0.25).abs() < 1e-9);
    }

    #[test]
    fn only_dead_directories_are_removed() {
        use std::os::unix::net::UnixListener;
        let temp = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let dir = temp.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            dir
        };
        let (dead, live) = (make("vyn-reflex-a"), make("vyn-reflex-b"));
        let (starting, other) = (make("vyn-reflex-c"), make("other"));
        drop(UnixListener::bind(dead.join(SOCKET)).unwrap());
        let _open = UnixListener::bind(live.join(SOCKET)).unwrap();
        drop(UnixListener::bind(other.join(SOCKET)).unwrap());
        remove_leftovers(temp.path());
        assert!(!dead.exists());
        assert!(live.exists() && starting.exists() && other.exists());
    }

    #[test]
    fn no_probabilities_means_no_pick() {
        assert_eq!(read_pick(&json!({"content": "3"})), None);
        assert_eq!(
            read_pick(&json!({"content": "3", "completion_probabilities": []})),
            None
        );
        assert_eq!(
            read_pick(&json!({"content": "3", "completion_probabilities": [{}]})),
            None
        );
    }
}
