//! The serve loop.
//!
//! One task owns the `VynkorClient`. Action requests run in spawned tasks
//! that take the plugin lock one at a time (actions stay sequential, as
//! before), so the loop keeps answering pings and routing replies while a
//! device command waits on its device. The same loop forwards:
//!
//! - events from the consumer / streams / staleness ticker as
//!   fire-and-forget `EventPublish` envelopes;
//! - [`Rpc`] calls (`secret_get`) as outbound `ActionRequest`s.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Mutex};
use vynkor_sdk::proto::{
    envelope, ActionRequest, ActionResponse, ActionStatus, Envelope, EventPublish, Pong,
};
use vynkor_sdk::{VynkorClient, VynkorError};

use crate::events::{Event, EventSink};
use crate::kernel::{Rpc, RpcCall};
use crate::{actions, credentials, manifest, unix_millis, unix_secs, MqttPlugin, PLUGIN_ID};

pub const STALE_ENV: &str = "MQTT_PLUGIN_STALE_SECS";
/// A device that sent nothing for this long is marked offline. VDP firmware
/// reports telemetry every 15 s by default; three minutes tolerates a few
/// lost messages and a reconnect.
pub const DEFAULT_STALE_SECS: u64 = 180;
const TICK: Duration = Duration::from_secs(15);

fn stale_secs() -> u64 {
    std::env::var(STALE_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_STALE_SECS)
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

fn event_envelope(e: Event) -> Envelope {
    Envelope {
        payload: Some(envelope::Payload::EventPublish(EventPublish {
            event_type: e.kind.to_string(),
            payload_json: e.payload.to_string().into_bytes(),
        })),
        ..Default::default()
    }
}

/// Startup auto-connect from `MQTT_PLUGIN_BROKER_*`, password vault-first.
async fn auto_connect(plugin: Arc<Mutex<MqttPlugin>>, rpc: Rpc) {
    let Ok(host) = std::env::var("MQTT_PLUGIN_BROKER_HOST") else {
        return;
    };
    let port = std::env::var("MQTT_PLUGIN_BROKER_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(1883);
    let mut params = json!({ "broker_host": host, "broker_port": port });
    if let Ok(username) = std::env::var("MQTT_PLUGIN_USERNAME") {
        params["username"] = username.into();
    }
    if let Some((password, source)) = credentials::resolve_password_rpc(&rpc).await {
        tracing::info!(source, "MQTT broker password resolved");
        params["password"] = password.into();
    }
    let mut p = plugin.lock().await;
    match actions::handle_connect(&mut p, params.to_string().as_bytes()).await {
        Ok(result) => tracing::info!(%result, "MQTT auto-connect on startup"),
        Err(error) => tracing::warn!(%error, "MQTT auto-connect failed"),
    }
}

/// Staleness and registry persistence.
async fn maintenance(
    registry: Arc<std::sync::Mutex<crate::Registry>>,
    events: EventSink,
    path: Option<std::path::PathBuf>,
) {
    let stale = stale_secs();
    let mut tick = tokio::time::interval(TICK);
    tick.tick().await;
    loop {
        tick.tick().await;
        let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
        if stale > 0 {
            let out = reg.mark_stale(unix_secs(), stale);
            events.emit_all(out);
        }
        if let (true, Some(p)) = (reg.dirty, &path) {
            if let Err(e) = reg.save(p) {
                tracing::warn!("saving device registry failed: {e}");
            }
        }
    }
}

/// Register, then serve until the kernel shuts us down or disconnects.
pub async fn serve(mut client: VynkorClient, mut plugin: MqttPlugin) -> Result<(), VynkorError> {
    let jwt_token = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    let ack = client
        .register_full(PLUGIN_ID, crate::PLUGIN_VERSION, manifest(), &jwt_token)
        .await?;
    if !ack.accepted {
        return Err(VynkorError::PermissionDenied(format!(
            "registration rejected: {}",
            ack.reject_reason
        )));
    }
    tracing::info!("registered with kernel");

    let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
    let (ev_tx, mut ev_rx) = mpsc::channel::<Event>(256);
    let (rpc_tx, mut rpc_rx) = mpsc::channel::<RpcCall>(64);
    let rpc = Rpc::new(rpc_tx);
    plugin.events = EventSink::new(ev_tx, EventSink::rate_from_env());
    plugin.rpc = Some(rpc.clone());

    let path = crate::registry_path();
    if let Some(p) = &path {
        match plugin.registry().load(p) {
            Ok(n) if n > 0 => tracing::info!(devices = n, "device registry restored"),
            Ok(_) => {}
            Err(e) => tracing::warn!("device registry not restored: {e}"),
        }
    }
    let registry = plugin.registry.clone();
    let events = plugin.events.clone();
    let plugin = Arc::new(Mutex::new(plugin));

    let connect = tokio::spawn(auto_connect(plugin.clone(), rpc));
    let ticker = tokio::spawn(maintenance(registry.clone(), events, path.clone()));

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
                            payload: Some(envelope::Payload::Pong(Pong {
                                original_timestamp: p.timestamp,
                                server_timestamp: unix_millis(),
                            })),
                            ..Default::default()
                        };
                        let _ = client.send("kernel", pong).await;
                    }
                    Some(envelope::Payload::PluginShutdown(_)) => break,
                    Some(envelope::Payload::Event(e)) => {
                        let _ = client.ack_event(&e.event_id).await;
                    }
                    Some(envelope::Payload::EventPublishAck(_)) => {}
                    Some(envelope::Payload::ActionRequest(req)) => {
                        let plugin = plugin.clone();
                        let out = out_tx.clone();
                        tokio::spawn(async move {
                            let mut p = plugin.lock().await;
                            let r = crate::handle_action(&req.action, &req.params_json, &mut p)
                                .await
                                .map_err(|e| e.to_string());
                            drop(p);
                            let _ = out.send(response(req.action_id, r)).await;
                        });
                    }
                    Some(envelope::Payload::ActionResponse(resp)) => {
                        if let Some((action, reply)) = pending.remove(&resp.action_id) {
                            let r = if resp.status == ActionStatus::ActionOk as i32 {
                                serde_json::from_slice::<Value>(&resp.data_json)
                                    .map_err(|e| format!("{action}: malformed reply: {e}"))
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
            Some(ev) = ev_rx.recv() => { let _ = client.send("kernel", event_envelope(ev)).await; }
            Some(call) = rpc_rx.recv() => {
                seq += 1;
                let action_id = format!("mqtt-rpc-{seq}");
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
    connect.abort();
    ticker.abort();
    if let Some(p) = &path {
        let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
        if reg.dirty {
            let _ = reg.save(p);
        }
    }
    if let Ok(mut p) = tokio::time::timeout(Duration::from_secs(2), plugin.lock()).await {
        if let Some(c) = p.client.take() {
            c.disconnect().await;
        }
    }
    tracing::info!("shutting down");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;
    use vynkor_sdk::proto::{Ping, PluginRegisterAck};

    /// mqtt_connect with password_secret round-trips secret_get through the
    /// loop, and pings are answered while that action waits on the vault.
    #[tokio::test]
    async fn rpc_vault_and_pings_while_an_action_waits() {
        let (plugin_side, kernel_side) = UnixStream::pair().unwrap();
        let plugin = VynkorClient::from_stream(plugin_side, None);
        let mut kernel = VynkorClient::from_stream(kernel_side, None);
        tokio::spawn(serve(plugin, MqttPlugin::new()));
        let mut held: Option<String> = None;
        let mut pong = false;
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
                    let perms = reg.manifest.unwrap().permissions;
                    assert!(perms.contains(&"PERMISSION_EVENT_PUBLISH".to_string()));
                    assert!(perms.contains(&"PERMISSION_NETWORK".to_string()));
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
                            action_id: "c1".into(),
                            action: "mqtt_connect".into(),
                            params_json: br#"{"broker_host":"127.0.0.1","broker_port":1,"password_secret":"MQTT_PLUGIN_HOME"}"#.to_vec(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    };
                    kernel.send(PLUGIN_ID, req).await.unwrap();
                }
                Some(envelope::Payload::ActionRequest(req)) => {
                    assert_eq!(req.action, "secret_get");
                    let p: Value = serde_json::from_slice(&req.params_json).unwrap();
                    assert_eq!(p["name"], "MQTT_PLUGIN_HOME");
                    // Hold the answer; the loop must still answer a ping.
                    held = Some(req.action_id);
                    let ping = Envelope {
                        payload: Some(envelope::Payload::Ping(Ping { timestamp: 7 })),
                        ..Default::default()
                    };
                    kernel.send(PLUGIN_ID, ping).await.unwrap();
                }
                Some(envelope::Payload::Pong(p)) => {
                    assert_eq!(p.original_timestamp, 7);
                    pong = true;
                    let id = held.take().expect("secret_get pending");
                    kernel
                        .send(PLUGIN_ID, response(id, Ok(json!({"found": false}))))
                        .await
                        .unwrap();
                }
                Some(envelope::Payload::ActionResponse(resp)) if resp.action_id == "c1" => {
                    reply = Some(resp);
                }
                _ => {}
            }
        }
        assert!(pong, "ping answered while the action waited");
        let r = reply.expect("connect reply");
        assert_eq!(r.status, ActionStatus::ActionError as i32);
        assert!(
            r.error.contains("vault has no MQTT_PLUGIN_HOME"),
            "{}",
            r.error
        );
    }
}
