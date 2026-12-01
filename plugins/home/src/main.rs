//! `home` plugin binary — home devices over Wi-Fi (ESPHome, Tasmota) and,
//! through the `mqtt` plugin, VDP firmware and Zigbee2MQTT.
//!
//! Single-reader serve loop: the loop owns the `VynkorClient`; the engine
//! reaches `mqtt` and `secrets` through an RPC channel the loop turns into
//! outbound `ActionRequest`s.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use home_plugin::engine::Home;
use home_plugin::kernel::Kernel;
use home_plugin::registry;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use vynkor_sdk::proto::{
    envelope, ActionRequest, ActionResponse, ActionStatus, Envelope, PluginManifest, Pong,
};
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "home";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 5] = [
    "home_devices",
    "home_state",
    "home_set",
    "home_set_confirmed",
    "home_status",
];

fn manifest() -> PluginManifest {
    PluginManifest {
        // Home devices; NETWORK because the kernel gates the mqtt actions
        // VDP/Zigbee go through on it; secret_get for Tasmota passwords.
        permissions: vec![
            "PERMISSION_HOME".into(),
            "PERMISSION_NETWORK".into(),
            "PERMISSION_SECRETS".into(),
        ],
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

fn parse_params(raw: &[u8]) -> Result<Value, String> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(raw).map_err(|e| format!("ERR_HOME_BAD_PARAMS: invalid JSON: {e}"))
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

async fn serve(
    mut client: VynkorClient,
    path: Option<std::path::PathBuf>,
) -> Result<(), VynkorError> {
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

    let (rpc_tx, mut rpc_rx) = mpsc::channel::<RpcCall>(64);
    let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
    let engine = Arc::new(Home::new(Arc::new(RpcKernel { tx: rpc_tx }), path));
    println!("[{PLUGIN_ID}] {}", engine.status());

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
                            let r = match parse_params(&req.params_json) {
                                Ok(p) => engine.handle(&req.action, &p).await,
                                Err(e) => Err(e),
                            };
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
    println!("[{PLUGIN_ID}] shutting down");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let path = registry::default_path(|k| std::env::var(k).ok());
    let client = VynkorClient::connect_from_env().await?;
    serve(client, path).await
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

    /// Registration, then a home_set on a VDP device that round-trips
    /// mqtt_device_command through the RPC channel.
    #[tokio::test]
    async fn e2e_set_goes_through_the_kernel() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("home-main-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("devices.json");
        std::fs::write(
            &file,
            r#"{"devices":[{"id":"desk","kind":"vdp","device_id":"esp1","pin":"led"}]}"#,
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (plugin_side, kernel_side) = UnixStream::pair().unwrap();
        let plugin = VynkorClient::from_stream(plugin_side, None);
        let mut kernel = VynkorClient::from_stream(kernel_side, None);
        tokio::spawn(serve(plugin, Some(file)));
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
                    let set = Envelope {
                        payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                            action_id: "t1".into(),
                            action: "home_set".into(),
                            params_json: br#"{"device": "desk", "command": "on"}"#.to_vec(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    };
                    kernel.send(PLUGIN_ID, set).await.unwrap();
                }
                Some(envelope::Payload::ActionRequest(req)) => {
                    assert_eq!(req.action, "mqtt_device_command");
                    let p: Value = serde_json::from_slice(&req.params_json).unwrap();
                    assert_eq!(p["params"], json!({"name": "led", "value": 1}));
                    let data = json!({"success": true, "data": {"value": 1}});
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
        std::fs::remove_dir_all(&dir).unwrap();
        let r = reply.expect("no set reply");
        assert_eq!(r["state"], "on");
        assert_eq!(r["device"], "desk");
    }
}
