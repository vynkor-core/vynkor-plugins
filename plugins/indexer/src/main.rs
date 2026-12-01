//! `indexer` plugin binary — keeps chosen folders searchable by meaning.
//!
//! Single-reader serve loop: the loop owns the `VynkorClient`; the engine
//! and the scan timer reach `vector-db` through an RPC channel the loop
//! turns into outbound `ActionRequest`s.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use indexer_plugin::config::Config;
use indexer_plugin::engine::Indexer;
use indexer_plugin::kernel::Kernel;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use vynkor_sdk::proto::{
    envelope, ActionRequest, ActionResponse, ActionStatus, Envelope, PluginManifest, Pong,
};
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "indexer";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 3] = ["index_search", "index_status", "index_rescan"];

fn manifest() -> PluginManifest {
    PluginManifest {
        // FILES_READ: reads the configured roots. STORAGE: vector-db's
        // actions are gated on it (caller and provider).
        permissions: vec!["PERMISSION_FILES_READ".into(), "PERMISSION_STORAGE".into()],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct RpcCall {
    action: String,
    params: Value,
    timeout_ms: u32,
    reply: oneshot::Sender<Result<Value, String>>,
}

struct RpcKernel {
    tx: mpsc::Sender<RpcCall>,
}

#[async_trait]
impl Kernel for RpcKernel {
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(RpcCall {
                action: action.into(),
                params,
                timeout_ms,
                reply,
            })
            .await
            .map_err(|_| format!("{action}: plugin shutting down"))?;
        match tokio::time::timeout(Duration::from_millis(u64::from(timeout_ms) + 2_000), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(format!("{action}: plugin shutting down")),
            Err(_) => Err(format!("{action} timed out after {timeout_ms} ms")),
        }
    }
}

/// First scan shortly after boot (vector-db and ai may still be starting),
/// then every interval.
async fn background(engine: Arc<Indexer>) {
    if engine.config().roots.is_empty() {
        return;
    }
    tokio::time::sleep(Duration::from_secs(15)).await;
    let every = engine.config().interval_s;
    loop {
        match engine.scan(false).await {
            Ok(r) => println!(
                "[{PLUGIN_ID}] scan: {} indexed, {} unchanged, {} removed, {} failed in {} ms{}",
                r.indexed,
                r.unchanged,
                r.removed,
                r.failed,
                r.duration_ms,
                r.stopped.map(|s| format!(" ({s})")).unwrap_or_default()
            ),
            Err(e) => eprintln!("[{PLUGIN_ID}] scan: {e}"),
        }
        if every == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_secs(every)).await;
    }
}

async fn handle_action(
    engine: &Arc<Indexer>,
    action: &str,
    params_json: &[u8],
) -> Result<Value, String> {
    let params: Value = if params_json.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(params_json)
            .map_err(|e| format!("ERR_INDEXER_BAD_PARAMS: invalid JSON: {e}"))?
    };
    match action {
        "index_search" => {
            let query = params["query"]
                .as_str()
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .ok_or("ERR_INDEXER_BAD_PARAMS: query is required")?;
            if query.chars().count() > 2000 {
                return Err("ERR_INDEXER_BAD_PARAMS: query longer than 2000 characters".into());
            }
            let top_k = match &params["top_k"] {
                Value::Null => 5,
                v => v
                    .as_u64()
                    .filter(|k| (1..=25).contains(k))
                    .ok_or("ERR_INDEXER_BAD_PARAMS: top_k must be 1..25")?
                    as usize,
            };
            let prefix = match &params["path_prefix"] {
                Value::Null => None,
                Value::String(s) if s.starts_with('/') => Some(s.as_str()),
                _ => {
                    return Err(
                        "ERR_INDEXER_BAD_PARAMS: path_prefix must be an absolute path".into(),
                    )
                }
            };
            engine.search(query, top_k, prefix).await
        }
        "index_status" => Ok(engine.status()),
        "index_rescan" => {
            let full = match &params["full"] {
                Value::Null => false,
                Value::Bool(b) => *b,
                _ => return Err("ERR_INDEXER_BAD_PARAMS: full must be a boolean".into()),
            };
            if engine.config().roots.is_empty() {
                return Err(
                    "ERR_INDEXER_NOT_CONFIGURED: set INDEXER_PLUGIN_ROOTS to the folders to index"
                        .into(),
                );
            }
            if engine.status()["scanning"] == true {
                return Err("ERR_INDEXER_BUSY: a scan is already running".into());
            }
            // Scans can take minutes (embedding); run in the background.
            let e = engine.clone();
            tokio::spawn(async move {
                if let Err(err) = e.scan(full).await {
                    eprintln!("[{PLUGIN_ID}] rescan: {err}");
                }
            });
            Ok(json!({ "started": true, "full": full }))
        }
        other => Err(format!("unknown action: {other}")),
    }
}

fn response(action_id: String, result: Result<Value, String>) -> Envelope {
    let (status, data_json, error) = match result {
        Ok(v) => (
            ActionStatus::ActionOk,
            v.to_string().into_bytes(),
            String::new(),
        ),
        Err(e) => (ActionStatus::ActionError, Vec::new(), e),
    };
    Envelope {
        payload: Some(envelope::Payload::ActionResponse(ActionResponse {
            action_id,
            status: status as i32,
            data_json,
            error,
        })),
        ..Default::default()
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn serve(mut client: VynkorClient, cfg: Config) -> Result<(), VynkorError> {
    let jwt_token = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    let ack = client
        .register_full(PLUGIN_ID, PLUGIN_VERSION, manifest(), &jwt_token)
        .await?;
    if !ack.accepted {
        return Err(VynkorError::PermissionDenied(format!(
            "registration rejected: {}",
            ack.reject_reason
        )));
    }
    println!("[{PLUGIN_ID}] registered with kernel");
    if cfg.roots.is_empty() {
        eprintln!("[{PLUGIN_ID}] not configured: set INDEXER_PLUGIN_ROOTS");
    }

    let (rpc_tx, mut rpc_rx) = mpsc::channel::<RpcCall>(64);
    let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
    let state_path = std::env::var("VYN_DATA_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .map(|d| std::path::Path::new(&d).join("index.json"));
    let engine = Arc::new(Indexer::new(
        Arc::new(RpcKernel { tx: rpc_tx }),
        cfg,
        state_path,
    ));
    let bg = tokio::spawn(background(engine.clone()));

    let mut pending: HashMap<String, (String, oneshot::Sender<Result<Value, String>>)> =
        HashMap::new();
    let mut seq: u64 = 0;
    loop {
        tokio::select! {
            env = client.recv() => {
                let Ok(env) = env else { break };
                match env.payload {
                    Some(envelope::Payload::Ping(p)) => {
                        let pong = Envelope {
                            payload: Some(envelope::Payload::Pong(Pong { original_timestamp: p.timestamp, server_timestamp: unix_millis() })),
                            ..Default::default()
                        };
                        let _ = client.send("kernel", pong).await;
                    }
                    Some(envelope::Payload::PluginShutdown(_)) => break,
                    Some(envelope::Payload::Event(e)) => { let _ = client.ack_event(&e.event_id).await; }
                    Some(envelope::Payload::ActionRequest(req)) => {
                        let engine = engine.clone();
                        let out = out_tx.clone();
                        tokio::spawn(async move {
                            let r = handle_action(&engine, &req.action, &req.params_json).await;
                            let _ = out.send(response(req.action_id, r)).await;
                        });
                    }
                    Some(envelope::Payload::ActionResponse(resp)) => {
                        if let Some((action, reply)) = pending.remove(&resp.action_id) {
                            let r = if resp.status == ActionStatus::ActionOk as i32 {
                                serde_json::from_slice::<Value>(&resp.data_json).map_err(|e| format!("{action}: malformed reply: {e}"))
                            } else {
                                Err(format!("{action} failed: {}", resp.error))
                            };
                            let _ = reply.send(r);
                        }
                    }
                    _ => {}
                }
            }
            Some(env) = out_rx.recv() => { let _ = client.send("kernel", env).await; }
            Some(call) = rpc_rx.recv() => {
                seq += 1;
                let action_id = format!("rpc-{seq}");
                pending.retain(|_, (_, tx)| !tx.is_closed());
                pending.insert(action_id.clone(), (call.action.clone(), call.reply));
                let env = Envelope {
                    payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                        action_id,
                        action: call.action,
                        params_json: call.params.to_string().into_bytes(),
                        timeout_ms: call.timeout_ms,
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                let _ = client.send("kernel", env).await;
            }
        }
    }
    bg.abort();
    println!("[{PLUGIN_ID}] shutting down");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let (cfg, warnings) = Config::from_env();
    for w in warnings {
        eprintln!("[{PLUGIN_ID}] config: {w}");
    }
    let client = VynkorClient::connect_from_env().await?;
    serve(client, cfg).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;
    use vynkor_sdk::proto::PluginRegisterAck;

    #[test]
    fn shipped_manifest_matches() {
        let shipped: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let names: Vec<&str> = shipped["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ACTIONS.to_vec());
        assert_eq!(shipped["version"], PLUGIN_VERSION);
        assert_eq!(shipped["plugin_id"], PLUGIN_ID);
    }

    /// Registration, then a search that round-trips vec_query through the
    /// RPC channel.
    #[tokio::test]
    async fn e2e_search_goes_through_the_kernel() {
        let (plugin_side, kernel_side) = UnixStream::pair().unwrap();
        let plugin = VynkorClient::from_stream(plugin_side, None);
        let mut kernel = VynkorClient::from_stream(kernel_side, None);
        let cfg = Config {
            roots: vec![],
            ..Config::default()
        };
        tokio::spawn(serve(plugin, cfg));
        let mut reply = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while reply.is_none() && tokio::time::Instant::now() < deadline {
            let env = tokio::time::timeout(Duration::from_secs(5), kernel.recv())
                .await
                .unwrap()
                .unwrap();
            match env.payload {
                Some(envelope::Payload::PluginRegister(reg)) => {
                    assert_eq!(reg.plugin_id, PLUGIN_ID);
                    let ack = Envelope {
                        payload: Some(envelope::Payload::PluginRegisterAck(PluginRegisterAck {
                            accepted: true,
                            ..Default::default()
                        })),
                        ..Default::default()
                    };
                    kernel.send(PLUGIN_ID, ack).await.unwrap();
                    let req = Envelope {
                        payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                            action_id: "t1".into(),
                            action: "index_search".into(),
                            params_json: br#"{"query": "beets", "top_k": 2}"#.to_vec(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    };
                    kernel.send(PLUGIN_ID, req).await.unwrap();
                }
                Some(envelope::Payload::ActionRequest(req)) => {
                    assert_eq!(req.action, "vec_query");
                    let p: Value = serde_json::from_slice(&req.params_json).unwrap();
                    assert_eq!(p["collection"], "files");
                    let data = json!({"results": [{"id": "x:0", "score": 0.9, "text": "Soup\n\nbeets",
                        "metadata": {"path": "/d/soup.md", "chunk": 0, "title": "Soup"}}]});
                    kernel
                        .send(PLUGIN_ID, response(req.action_id, Ok(data)))
                        .await
                        .unwrap();
                }
                Some(envelope::Payload::ActionResponse(resp)) if resp.action_id == "t1" => {
                    assert_eq!(resp.status, ActionStatus::ActionOk as i32, "{}", resp.error);
                    reply = Some(serde_json::from_slice::<Value>(&resp.data_json).unwrap());
                }
                _ => {}
            }
        }
        let r = reply.expect("no search reply");
        assert_eq!(r["results"][0]["path"], "/d/soup.md");
        assert_eq!(r["results"][0]["text"], "beets");
    }
}
