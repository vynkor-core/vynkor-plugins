//! `cloud-sync` plugin binary — remote snapshot transport for `sync` state.
//!
//! Single-reader serve loop: the loop owns the `VynkorClient`; the engine
//! and the timer reach `sync`, `secrets` and `network` through an RPC
//! channel the loop turns into outbound `ActionRequest`s.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cloud_sync_plugin::config::Config;
use cloud_sync_plugin::engine::CloudSync;
use cloud_sync_plugin::kernel::Kernel;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use vynkor_sdk::proto::{
    envelope, ActionRequest, ActionResponse, ActionStatus, Envelope, PluginManifest, Pong,
};
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "cloud-sync";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 3] = ["cloud_sync_push", "cloud_sync_pull", "cloud_sync_status"];

fn manifest() -> PluginManifest {
    PluginManifest {
        // Caller of network's gated http_request and secrets' secret_get.
        permissions: vec!["PERMISSION_NETWORK".into(), "PERMISSION_SECRETS".into()],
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

/// Boot pull (retried while `sync` may still be starting), then the
/// push-if-changed timer.
async fn background(engine: Arc<CloudSync>) {
    if engine.config().backend.is_err() {
        return;
    }
    if engine.config().pull_on_start {
        for attempt in 1..=5u64 {
            tokio::time::sleep(Duration::from_secs(3 * attempt)).await;
            match engine.pull().await {
                Ok(r) => {
                    println!("[{PLUGIN_ID}] boot pull: {r}");
                    break;
                }
                Err(e) => eprintln!("[{PLUGIN_ID}] boot pull attempt {attempt} failed: {e}"),
            }
        }
    }
    let every = engine.config().interval_s;
    if every == 0 {
        return;
    }
    let mut tick = tokio::time::interval(Duration::from_secs(every));
    tick.tick().await;
    loop {
        tick.tick().await;
        match engine.push(false).await {
            Ok(r) if r["pushed"] == true => println!("[{PLUGIN_ID}] pushed v{}", r["version"]),
            Ok(_) => {}
            Err(e) => eprintln!("[{PLUGIN_ID}] timed push failed: {e}"),
        }
    }
}

async fn handle_action(
    engine: &CloudSync,
    action: &str,
    params_json: &[u8],
) -> Result<Value, String> {
    let params: Value = if params_json.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(params_json)
            .map_err(|e| format!("ERR_CLOUD_SYNC_BAD_PARAMS: invalid JSON: {e}"))?
    };
    match action {
        "cloud_sync_push" => {
            let force = match &params["force"] {
                Value::Null => false,
                Value::Bool(b) => *b,
                _ => return Err("ERR_CLOUD_SYNC_BAD_PARAMS: force must be a boolean".into()),
            };
            engine.push(force).await
        }
        "cloud_sync_pull" => engine.pull().await,
        "cloud_sync_status" => Ok(engine.status()),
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
    if let Err(e) = &cfg.backend {
        eprintln!("[{PLUGIN_ID}] not configured: {e}");
    }

    let (rpc_tx, mut rpc_rx) = mpsc::channel::<RpcCall>(64);
    let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
    let engine = Arc::new(CloudSync::new(Arc::new(RpcKernel { tx: rpc_tx }), cfg));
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

    /// Registration, then a push that round-trips through the RPC channel:
    /// sync_get_snapshot, secret_get (key + creds), http_request PUT.
    #[tokio::test]
    async fn e2e_push_goes_through_the_kernel() {
        let (plugin_side, kernel_side) = UnixStream::pair().unwrap();
        let plugin = VynkorClient::from_stream(plugin_side, None);
        let mut kernel = VynkorClient::from_stream(kernel_side, None);
        let cfg = Config {
            backend: Ok(cloud_sync_plugin::config::Backend::WebDav {
                url: "https://dav.x/s.bin".into(),
                username: None,
            }),
            interval_s: 0,
            pull_on_start: false,
            allow_plaintext: false,
        };
        tokio::spawn(serve(plugin, cfg));
        let mut put_seen = false;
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
                    let push = Envelope {
                        payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                            action_id: "t1".into(),
                            action: "cloud_sync_push".into(),
                            params_json: br#"{"force": true}"#.to_vec(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    };
                    kernel.send(PLUGIN_ID, push).await.unwrap();
                }
                Some(envelope::Payload::ActionRequest(req)) => {
                    let p: Value = serde_json::from_slice(&req.params_json).unwrap();
                    let data = match req.action.as_str() {
                        "sync_get_snapshot" => json!({"version": 5, "state": {"k": 1}}),
                        "secret_get" if p["name"] == "CLOUD_SYNC_PLUGIN_ENCRYPTION_KEY" => {
                            json!({"found": true, "value": "cd".repeat(32)})
                        }
                        "secret_get" => json!({"found": false}),
                        "http_request" => {
                            assert_eq!(p["method"], "PUT");
                            put_seen = true;
                            json!({"status": 201, "body": ""})
                        }
                        other => panic!("unexpected {other}"),
                    };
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
        let r = reply.expect("no push reply");
        assert!(put_seen);
        assert_eq!(r["version"], 5);
        assert_eq!(r["encrypted"], true);
    }
}
