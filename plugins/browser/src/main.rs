//! `browser` plugin binary.
//!
//! - default: kernel plugin — serves the bridge socket and answers
//!   `browser_*` actions through the connected extension;
//! - `--install-native-host [--browser NAME] [--extension-id ID]…`: register
//!   the `browser-native-host` sitting next to this binary with the user's
//!   browsers, then exit.

use std::sync::Arc;

use browser_plugin::bridge::Bridge;
use browser_plugin::request::{self, Request};
use browser_plugin::{install, socket_path};
use serde_json::{json, Value};
use vynkor_sdk::concurrent::{response_envelope, serve_concurrent};
use vynkor_sdk::proto::{ActionRequest, Envelope, PluginManifest};
use vynkor_sdk::{ConcurrentHandler, VynkorClient, VynkorError};

const PLUGIN_ID: &str = "browser";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: vec!["PERMISSION_BROWSER".to_string()],
        actions: request::ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct App {
    bridge: Arc<Bridge>,
    socket: String,
    listen_error: Option<String>,
}

impl App {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        match request::parse(action, params)? {
            Request::Status => Ok(json!({
                "connected": self.bridge.connected(),
                "socket": self.socket,
                "listen_error": self.listen_error,
                "browser": self.bridge.hello().and_then(|h| h.get("browser").cloned()),
                "extension_version": self.bridge.hello().and_then(|h| h.get("extension_version").cloned()),
            })),
            Request::Op { op, args, timeout } => {
                if let Some(e) = &self.listen_error {
                    return Err(format!(
                        "ERR_BROWSER_NOT_CONNECTED: bridge socket unavailable: {e}"
                    ));
                }
                self.bridge.call(op, args, timeout).await
            }
        }
    }
}

impl ConcurrentHandler for App {
    fn id(&self) -> &str {
        PLUGIN_ID
    }

    fn version(&self) -> &str {
        PLUGIN_VERSION
    }

    fn manifest(&self) -> PluginManifest {
        manifest()
    }

    async fn on_action(&self, req: ActionRequest) -> Vec<Envelope> {
        let r = self
            .handle(&req.action, &req.params_json)
            .await
            .map(|v| v.to_string().into_bytes());
        vec![response_envelope(req.action_id, r)]
    }
}

fn install_cmd(args: &[String]) -> Result<(), String> {
    let mut only = None;
    let mut extra = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--browser" => only = Some(it.next().ok_or("--browser needs a name")?.clone()),
            "--extension-id" => extra.push(it.next().ok_or("--extension-id needs an id")?.clone()),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let host = exe.with_file_name("browser-native-host");
    if !host.exists() {
        return Err(format!("{} not found next to this binary", host.display()));
    }
    let home = std::env::var("HOME").map_err(|_| "HOME is not set")?;
    for f in install::install(std::path::Path::new(&home), &host, &extra, only.as_deref())? {
        println!("wrote {}", f.display());
    }
    println!(
        "load the extension (plugins/browser/extension) and it will connect to {}",
        socket_path().display()
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--install-native-host") {
        if let Err(e) = install_cmd(&args[1..]) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    let path = socket_path();
    let bridge = Bridge::new();
    let listen_error = match bridge.clone().listen(&path).await {
        Ok(_) => {
            println!(
                "[{PLUGIN_ID}] waiting for the extension on {}",
                path.display()
            );
            None
        }
        Err(e) => {
            eprintln!("[{PLUGIN_ID}] {e}");
            Some(e)
        }
    };
    let app = Arc::new(App {
        bridge,
        socket: path.display().to_string(),
        listen_error,
    });
    let client = VynkorClient::connect_from_env().await?;
    let jwt = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    serve_concurrent(client, &jwt, app).await?;
    let _ = std::fs::remove_file(&path);
    println!("[{PLUGIN_ID}] shutting down");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixStream, UnixStream as Sock};
    use vynkor_sdk::concurrent::run_concurrent_loop;
    use vynkor_sdk::proto::{envelope, ActionStatus};

    #[test]
    fn shipped_manifest_matches() {
        let shipped: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let names: Vec<&str> = shipped["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, request::ACTIONS.to_vec());
        assert_eq!(shipped["version"], PLUGIN_VERSION);
        assert_eq!(shipped["permissions"], json!(["PERMISSION_BROWSER"]));
    }

    async fn call(
        kernel: &mut VynkorClient,
        id: &str,
        action: &str,
        params: Value,
    ) -> Result<Value, String> {
        let env = Envelope {
            payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                action_id: id.into(),
                action: action.into(),
                params_json: params.to_string().into_bytes(),
                ..Default::default()
            })),
            ..Default::default()
        };
        kernel.send(PLUGIN_ID, env).await.unwrap();
        loop {
            let env = tokio::time::timeout(Duration::from_secs(5), kernel.recv())
                .await
                .unwrap()
                .unwrap();
            if let Some(envelope::Payload::ActionResponse(r)) = env.payload {
                if r.action_id == id {
                    return if r.status == ActionStatus::ActionOk as i32 {
                        Ok(serde_json::from_slice(&r.data_json).unwrap())
                    } else {
                        Err(r.error)
                    };
                }
            }
        }
    }

    /// Kernel → plugin → socket → fake extension and back.
    #[tokio::test]
    async fn e2e_action_reaches_the_extension() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.sock");
        let bridge = Bridge::new();
        bridge.clone().listen(&path).await.unwrap();
        let app = Arc::new(App {
            bridge: bridge.clone(),
            socket: path.display().to_string(),
            listen_error: None,
        });
        let (p, k) = UnixStream::pair().unwrap();
        let mut kernel = VynkorClient::from_stream(k, None);
        tokio::spawn(run_concurrent_loop(VynkorClient::from_stream(p, None), app));

        let err = call(&mut kernel, "1", "browser_tabs", json!({}))
            .await
            .unwrap_err();
        assert!(err.starts_with("ERR_BROWSER_NOT_CONNECTED"), "{err}");

        let ext = Sock::connect(&path).await.unwrap();
        tokio::spawn(async move {
            let (r, mut w) = ext.into_split();
            w.write_all(
                b"{\"type\":\"hello\",\"browser\":\"firefox\",\"extension_version\":\"0.1.0\"}\n",
            )
            .await
            .unwrap();
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&l).unwrap();
                assert_eq!(req["op"], "open");
                assert_eq!(req["args"]["url"], "https://example.org");
                let reply = json!({"id": req["id"], "ok": true, "result": {"tab": {"id": 9}}});
                w.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
        });
        for _ in 0..100 {
            if bridge.hello().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let s = call(&mut kernel, "2", "browser_status", json!({}))
            .await
            .unwrap();
        assert_eq!(s["connected"], true);
        assert_eq!(s["browser"], "firefox");
        let r = call(
            &mut kernel,
            "3",
            "browser_open",
            json!({"url": "https://example.org"}),
        )
        .await
        .unwrap();
        assert_eq!(r["tab"]["id"], 9);
        let e = call(
            &mut kernel,
            "4",
            "browser_open",
            json!({"url": "file:///etc/passwd"}),
        )
        .await
        .unwrap_err();
        assert!(e.starts_with("ERR_BROWSER_BAD_PARAMS"), "{e}");
    }
}
