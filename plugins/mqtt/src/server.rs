//! The serve loop, on `vynkor-plugin-runtime`.
//!
//! Action requests run in their own tasks and take the plugin lock one at a
//! time (actions stay sequential), so pings and replies keep flowing while
//! a device command waits on its device. Alongside run:
//!
//! - the event forwarder: rate-limited events from the consumer, streams
//!   and staleness ticker go out as fire-and-forget `EventPublish`;
//! - auto-connect on start, and the staleness / persistence ticker.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use vynkor_sdk::{VynkorClient, VynkorError};

use crate::events::{Event, EventSink};
use crate::kernel::Rpc;
use crate::{actions, credentials, history, manifest, unix_secs, MqttPlugin, Registry, PLUGIN_ID};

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
    if let Ok(tls) = std::env::var("MQTT_PLUGIN_TLS") {
        params["tls"] = match tls.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" => true.into(),
            "0" | "false" | "off" => false.into(),
            _ => {
                tracing::warn!("MQTT auto-connect skipped: invalid MQTT_PLUGIN_TLS");
                return;
            }
        };
    }
    for (key, env) in [
        ("ca_cert_path", "MQTT_PLUGIN_CA_CERT_PATH"),
        ("client_cert_path", "MQTT_PLUGIN_CLIENT_CERT_PATH"),
        ("client_key_path", "MQTT_PLUGIN_CLIENT_KEY_PATH"),
    ] {
        if let Ok(path) = std::env::var(env) {
            params[key] = path.into();
        }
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
    registry: Arc<std::sync::Mutex<Registry>>,
    events: EventSink,
    path: Option<PathBuf>,
    history: Option<(PathBuf, u64)>,
) {
    let stale = stale_secs();
    let mut tick = tokio::time::interval(TICK);
    tick.tick().await;
    loop {
        tick.tick().await;
        {
            let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
            if stale > 0 {
                events.emit_all(reg.mark_stale(unix_secs(), stale));
            }
            if let (true, Some(p)) = (reg.dirty, &path) {
                if let Err(e) = reg.save(p) {
                    tracing::warn!("saving device registry failed: {e}");
                }
            }
        }
        flush_history(&registry, history.as_ref());
    }
}

fn flush_history(registry: &std::sync::Mutex<Registry>, storage: Option<&(PathBuf, u64)>) {
    let Some((path, days)) = storage else { return };
    let snapshot = registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .telemetry
        .snapshot(*days);
    if let Some(snapshot) = snapshot {
        match snapshot.write(path) {
            Ok(()) => {
                registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .telemetry
                    .saved = snapshot.generation
            }
            Err(e) => tracing::warn!("saving telemetry history failed: {e}"),
        }
    }
}

fn history_storage(device_path: Option<&Path>) -> Option<(PathBuf, u64)> {
    let days = std::env::var(history::RETENTION_ENV)
        .ok()
        .and_then(|days| days.trim().parse::<u64>().ok())
        .filter(|days| *days <= 365)
        .unwrap_or(history::DEFAULT_RETENTION_DAYS);
    device_path
        .filter(|_| days > 0)
        .map(|path| (path.with_file_name("telemetry.json"), days))
}

/// Register, then serve until the kernel shuts us down or disconnects.
struct MqttHandler(Arc<Mutex<MqttPlugin>>);

#[async_trait::async_trait]
impl vynkor_plugin_runtime::Handler for MqttHandler {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        let mut p = self.0.lock().await;
        crate::handle_action(action, params, &mut p)
            .await
            .map_err(|e| e.to_string())
    }
}

/// Forwards rate-limited events from the [`EventSink`] to the kernel.
async fn forward_events(mut rx: mpsc::Receiver<Event>, kernel: vynkor_plugin_runtime::Kernel) {
    while let Some(e) = rx.recv().await {
        if !kernel.publish(e.kind, &e.payload) {
            tracing::debug!(kind = e.kind, "event dropped: outbound queue full");
        }
    }
}

pub async fn serve(client: VynkorClient, mut plugin: MqttPlugin) -> Result<(), VynkorError> {
    let (ev_tx, ev_rx) = mpsc::channel::<Event>(256);
    plugin.events = EventSink::new(ev_tx, EventSink::rate_from_env());

    let path = crate::registry_path();
    let history = history_storage(path.as_deref());
    if let Some(p) = &path {
        match plugin.registry().load(p) {
            Ok(n) if n > 0 => tracing::info!(devices = n, "device registry restored"),
            Ok(_) => {}
            Err(e) => tracing::warn!("device registry not restored: {e}"),
        }
    }
    if let Some((path, days)) = &history {
        match plugin.registry().telemetry.restore(path, *days) {
            Ok(n) if n > 0 => tracing::info!(points = n, "telemetry history restored"),
            Ok(_) => {}
            Err(e) => tracing::warn!("telemetry history not restored: {e}"),
        }
    }
    let registry = plugin.registry.clone();
    let events = plugin.events.clone();
    let reg = vynkor_plugin_runtime::Registration {
        plugin_id: PLUGIN_ID,
        version: crate::PLUGIN_VERSION,
        manifest: manifest(),
    };
    let mut tasks = Vec::new();
    let served = vynkor_plugin_runtime::serve(client, reg, |kernel| {
        tracing::info!("registered with kernel");
        let rpc = Rpc::new(kernel.clone());
        plugin.rpc = Some(rpc.clone());
        let plugin = Arc::new(Mutex::new(plugin));
        tasks.push(tokio::spawn(forward_events(ev_rx, kernel)));
        tasks.push(tokio::spawn(auto_connect(plugin.clone(), rpc)));
        tasks.push(tokio::spawn(maintenance(
            registry.clone(),
            events,
            path.clone(),
            history.clone(),
        )));
        Arc::new(MqttHandler(plugin))
    })
    .await?;
    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        let _ = task.await;
    }
    if let Ok(mut plugin) =
        tokio::time::timeout(Duration::from_secs(2), served.handler.0.lock()).await
    {
        plugin.disconnect().await;
    }
    if let Some(path) = &path {
        let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
        if reg.dirty {
            let _ = reg.save(path);
        }
    }
    flush_history(&registry, history.as_ref());
    tracing::info!("shutting down");
    served.exit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;
    use vynkor_plugin_runtime::response;
    use vynkor_sdk::proto::{
        envelope, ActionRequest, ActionStatus, Envelope, Ping, PluginRegisterAck,
    };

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
