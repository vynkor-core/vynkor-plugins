pub mod actions;
pub mod client;
pub mod credentials;
pub mod error;
pub mod events;
pub mod kernel;
pub mod policy;
pub mod server;
pub mod stream;
#[cfg(test)]
pub(crate) mod test_support;

use crate::client::{MqttClient, MqttMessage};
use crate::events::{Event, EventSink};
use crate::kernel::Rpc;
use crate::policy::CommandPolicy;
use crate::stream::StreamManager;
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;
use tokio::sync::mpsc;
use vynkor_sdk::proto::PluginManifest;

pub const PLUGIN_ID: &str = "mqtt";
pub const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const ACTIONS: &[&str] = &[
    "mqtt_connect",
    "mqtt_disconnect",
    "mqtt_publish",
    "mqtt_subscribe",
    "mqtt_unsubscribe",
    "mqtt_status",
    "mqtt_last_message",
    "mqtt_device_list",
    "mqtt_device_info",
    "mqtt_device_command",
    "mqtt_device_command_confirmed",
    "mqtt_device_telemetry",
    "mqtt_ota_update",
];

/// Topics whose last message is kept for `mqtt_last_message`.
pub const MAX_LAST_TOPICS: usize = 512;
/// Larger payloads are remembered as `truncated` without their bytes.
pub const MAX_LAST_PAYLOAD: usize = 16 * 1024;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub device_type: String,
    pub online: bool,
    pub last_seen: u64,
    pub firmware: Option<String>,
    pub ip: Option<String>,
    pub wifi_rssi: Option<i32>,
    pub uptime_s: Option<u32>,
    pub supported_commands: Vec<String>,
    pub pins: Vec<PinInfo>,
}

impl DeviceInfo {
    fn blank(device_id: &str, device_type: &str) -> Self {
        Self {
            device_id: device_id.to_string(),
            device_type: device_type.into(),
            online: false,
            last_seen: 0,
            firmware: None,
            ip: None,
            wifi_rssi: None,
            uptime_s: None,
            supported_commands: vec![],
            pins: vec![],
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PinInfo {
    pub name: String,
    pub pin_type: String,
    pub writable: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TelemetryPoint {
    pub device_id: String,
    pub timestamp: u64,
    pub stream: String,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct LastMessage {
    pub payload: Option<Vec<u8>>,
    pub size: usize,
    pub received_at_ms: u64,
}

/// `utf8` when the payload is printable text, else `base64`.
pub fn encode_payload(bytes: &[u8]) -> (String, &'static str) {
    match std::str::from_utf8(bytes) {
        Ok(s)
            if !s
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) =>
        {
            (s.to_string(), "utf8")
        }
        _ => (
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes),
            "base64",
        ),
    }
}

pub(crate) fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// What the plugin has learned from the broker. Written by the consumer
/// task, read by actions.
#[derive(Default)]
pub(crate) struct Registry {
    pub(crate) devices: HashMap<String, DeviceInfo>,
    pub(crate) telemetry: Vec<TelemetryPoint>,
    pub(crate) messages_received: u64,
    pub(crate) last: HashMap<String, LastMessage>,
    /// Devices changed since the last save.
    pub(crate) dirty: bool,
}

pub struct MqttPlugin {
    pub(crate) client: Option<MqttClient>,
    pub(crate) stream_manager: StreamManager,
    pub(crate) start_instant: Instant,
    pub(crate) messages_sent: u64,
    pub(crate) registry: Arc<Mutex<Registry>>,
    pub(crate) command_policy: CommandPolicy,
    pub(crate) events: EventSink,
    /// Calls to other plugins (`secret_get`); None outside the serve loop.
    pub(crate) rpc: Option<Rpc>,
}

impl MqttPlugin {
    pub fn new() -> Self {
        Self {
            client: None,
            stream_manager: StreamManager::new(),
            start_instant: Instant::now(),
            messages_sent: 0,
            registry: Arc::new(Mutex::new(Registry::default())),
            command_policy: CommandPolicy::from_env(),
            events: EventSink::disabled(),
            rpc: None,
        }
    }

    pub(crate) fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Consume broker messages as they arrive, independently of actions.
    ///
    /// The task ends when the client's event loop does (disconnect, replace,
    /// permanent refusal), because that drops the sending side.
    pub(crate) fn start_consumer(&self, mut messages: mpsc::Receiver<MqttMessage>) {
        let registry = self.registry.clone();
        let streams = self.stream_manager.clone();
        let events = self.events.clone();
        tokio::spawn(async move {
            while let Some(msg) = messages.recv().await {
                let out = registry
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .process(&msg);
                events.emit_all(out);
                streams.dispatch_sync(&msg);
            }
        });
    }
}

/// `$VYN_DATA_DIR/devices.json`, where the device registry survives
/// restarts.
pub fn registry_path() -> Option<PathBuf> {
    std::env::var("VYN_DATA_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .map(|d| Path::new(&d).join("devices.json"))
}

impl Registry {
    fn remember(&mut self, msg: &MqttMessage, now_ms: u64) {
        let size = msg.payload.len();
        let entry = LastMessage {
            payload: (size <= MAX_LAST_PAYLOAD).then(|| msg.payload.clone()),
            size,
            received_at_ms: now_ms,
        };
        if !self.last.contains_key(&msg.topic) && self.last.len() >= MAX_LAST_TOPICS {
            if let Some(oldest) = self
                .last
                .iter()
                .min_by_key(|(_, m)| m.received_at_ms)
                .map(|(t, _)| t.clone())
            {
                self.last.remove(&oldest);
            }
        }
        self.last.insert(msg.topic.clone(), entry);
    }

    fn status_event(dev: &DeviceInfo, reason: &str) -> Event {
        Event {
            kind: "device_status",
            payload: json!({
                "device_id": dev.device_id,
                "online": dev.online,
                "device_type": dev.device_type,
                "reason": reason,
            }),
        }
    }

    /// Update from one message; returns the events it causes.
    pub(crate) fn process(&mut self, msg: &MqttMessage) -> Vec<Event> {
        self.messages_received += 1;
        self.remember(msg, unix_millis());
        let mut out = Vec::new();
        let topic = &msg.topic;
        let parts: Vec<&str> = topic.split('/').collect();
        if parts.len() < 3 || parts[0] != "vynkor" {
            return out;
        }

        let device_id = parts[1].to_string();
        let msg_type = parts[2];

        let json: serde_json::Value = match serde_json::from_slice(&msg.payload) {
            Ok(v) => v,
            Err(_) => return out,
        };

        let now = unix_secs();
        match msg_type {
            "status" => {
                let online = json["online"].as_bool().unwrap_or(false);
                let known = self.devices.get(&device_id).map(|d| d.online);
                self.dirty = true;

                let entry = self
                    .devices
                    .entry(device_id.clone())
                    .or_insert_with(|| DeviceInfo::blank(&device_id, "unknown"));

                entry.online = online;
                entry.last_seen = now;
                if let Some(kind) = json["device_type"].as_str() {
                    entry.device_type = kind.to_string();
                }
                // Firmware may be reported either pre-formatted or split.
                if let Some(fw) = json["firmware"].as_str() {
                    entry.firmware = Some(fw.to_string());
                } else if let Some(name) = json["firmware_name"].as_str() {
                    entry.firmware = Some(match json["firmware_version"].as_str() {
                        Some(version) => format!("{name} {version}"),
                        None => name.to_string(),
                    });
                }
                if let Some(ip) = json["ip_address"].as_str() {
                    entry.ip = Some(ip.to_string());
                }
                if let Some(rssi) = json["wifi_rssi"].as_i64() {
                    entry.wifi_rssi = Some(rssi as i32);
                }
                if let Some(uptime) = json["uptime_s"].as_u64() {
                    entry.uptime_s = Some(uptime as u32);
                }
                if let Some(cmds) = json["supported_commands"].as_array() {
                    entry.supported_commands = cmds
                        .iter()
                        .filter_map(|c| c.as_str().map(String::from))
                        .collect();
                }
                if let Some(pins) = json["pins"].as_array() {
                    entry.pins = pins
                        .iter()
                        .filter_map(|p| {
                            Some(PinInfo {
                                name: p["name"].as_str()?.to_string(),
                                pin_type: p["pin_type"].as_str().unwrap_or("gpio").to_string(),
                                writable: p["writable"].as_bool().unwrap_or(true),
                            })
                        })
                        .collect();
                }
                tracing::info!(
                    device_id = %device_id,
                    online,
                    pins = entry.pins.len(),
                    "device status observed"
                );
                if known != Some(online) {
                    out.push(Self::status_event(entry, "status"));
                }
            }
            "telemetry" => {
                // Flat form is what devices send; the nested one is kept for
                // older firmware that wrapped payload in a "telemetry" object.
                let stream = json["stream"]
                    .as_str()
                    .or_else(|| json["telemetry"]["stream"].as_str())
                    .unwrap_or("default")
                    .to_string();
                let data = if json["data"].is_null() {
                    json["telemetry"]["data"].clone()
                } else {
                    json["data"].clone()
                };
                let timestamp = json["timestamp"].as_u64().unwrap_or(now);

                out.push(Event {
                    kind: "telemetry",
                    payload: json!({
                        "device_id": device_id,
                        "stream": stream,
                        "data": data,
                        "timestamp": timestamp,
                    }),
                });
                self.telemetry.push(TelemetryPoint {
                    device_id: device_id.clone(),
                    timestamp,
                    stream,
                    data,
                });

                if self.telemetry.len() > 10000 {
                    self.telemetry.drain(..1000);
                }

                let entry = self
                    .devices
                    .entry(device_id.clone())
                    .or_insert_with(|| DeviceInfo::blank(&device_id, "sensor"));
                entry.last_seen = now;
                if !entry.online {
                    entry.online = true;
                    self.dirty = true;
                    out.push(Self::status_event(entry, "telemetry"));
                }
            }
            "response" => {
                tracing::debug!("Device response on {topic}");
            }
            _ => {}
        }
        out
    }

    /// Mark devices silent for longer than `stale_secs` offline.
    pub(crate) fn mark_stale(&mut self, now: u64, stale_secs: u64) -> Vec<Event> {
        let mut out = Vec::new();
        for dev in self.devices.values_mut() {
            if dev.online && dev.last_seen.saturating_add(stale_secs) < now {
                dev.online = false;
                self.dirty = true;
                tracing::info!(device_id = %dev.device_id, "device stale, marked offline");
                out.push(Self::status_event(dev, "stale"));
            }
        }
        out
    }

    /// Restore devices saved by [`Registry::save`]; all start offline until
    /// they report again.
    pub(crate) fn load(&mut self, path: &Path) -> Result<usize, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let saved: Vec<DeviceInfo> =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let n = saved.len();
        for mut d in saved {
            d.online = false;
            self.devices.entry(d.device_id.clone()).or_insert(d);
        }
        Ok(n)
    }

    /// Write the device list atomically (0600) and clear `dirty`.
    pub(crate) fn save(&mut self, path: &Path) -> Result<(), String> {
        let mut list: Vec<&DeviceInfo> = self.devices.values().collect();
        list.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        let body = serde_json::to_vec_pretty(&list).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut f = opts
                .open(&tmp)
                .map_err(|e| format!("{}: {e}", tmp.display()))?;
            f.write_all(&body).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.dirty = false;
        Ok(())
    }
}

impl Default for MqttPlugin {
    fn default() -> Self {
        Self::new()
    }
}

pub fn manifest() -> PluginManifest {
    PluginManifest {
        // NETWORK: the kernel gates mqtt_connect/publish/subscribe/device
        // commands on `network` (plugin.json) and requires the provider to
        // hold that permission too. SECRETS for the broker password,
        // EVENT_PUBLISH for plugin.mqtt.* events.
        permissions: vec![
            "PERMISSION_NETWORK".into(),
            "PERMISSION_SECRETS".into(),
            "PERMISSION_EVENT_PUBLISH".into(),
        ],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

pub(crate) async fn handle_action(
    action: &str,
    params_json: &[u8],
    plugin: &mut MqttPlugin,
) -> Result<serde_json::Value, crate::error::MqttError> {
    match action {
        "mqtt_connect" => actions::handle_connect(plugin, params_json).await,
        "mqtt_disconnect" => actions::handle_disconnect(plugin, params_json).await,
        "mqtt_publish" => actions::handle_publish(plugin, params_json).await,
        "mqtt_subscribe" => actions::handle_subscribe(plugin, params_json).await,
        "mqtt_unsubscribe" => actions::handle_unsubscribe(plugin, params_json).await,
        "mqtt_status" => actions::handle_status(plugin, params_json).await,
        "mqtt_last_message" => actions::handle_last_message(plugin, params_json).await,
        "mqtt_device_list" => actions::handle_device_list(plugin, params_json).await,
        "mqtt_device_info" => actions::handle_device_info(plugin, params_json).await,
        "mqtt_device_command" => actions::handle_device_command(plugin, params_json, true).await,
        "mqtt_device_command_confirmed" => {
            actions::handle_device_command(plugin, params_json, false).await
        }
        "mqtt_device_telemetry" => actions::handle_device_telemetry(plugin, params_json).await,
        "mqtt_ota_update" => actions::handle_ota_update(plugin, params_json).await,
        _ => Err(crate::error::MqttError::NotFound(format!(
            "unknown action: {action}"
        ))),
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    fn msg(topic: &str, payload: &str) -> MqttMessage {
        MqttMessage {
            topic: topic.into(),
            payload: payload.as_bytes().to_vec(),
            qos: rumqttc::QoS::AtMostOnce,
        }
    }

    #[test]
    fn status_events_only_on_change() {
        let mut r = Registry::default();
        let e = r.process(&msg("vynkor/esp1/status", r#"{"online":true}"#));
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].kind, "device_status");
        assert_eq!(e[0].payload["online"], true);
        assert_eq!(e[0].payload["reason"], "status");
        assert!(r
            .process(&msg("vynkor/esp1/status", r#"{"online":true}"#))
            .is_empty());
        let e = r.process(&msg("vynkor/esp1/status", r#"{"online":false}"#));
        assert_eq!(e[0].payload["online"], false);
        assert!(r.dirty);
    }

    #[test]
    fn telemetry_event_and_back_online() {
        let mut r = Registry::default();
        r.process(&msg("vynkor/esp1/status", r#"{"online":false}"#));
        let e = r.process(&msg(
            "vynkor/esp1/telemetry",
            r#"{"stream":"temp","data":{"c":21.5},"timestamp":10}"#,
        ));
        let kinds: Vec<&str> = e.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, ["telemetry", "device_status"]);
        assert_eq!(e[0].payload["data"]["c"], 21.5);
        assert_eq!(e[1].payload["reason"], "telemetry");
    }

    #[test]
    fn stale_devices_go_offline_once() {
        let mut r = Registry::default();
        r.process(&msg("vynkor/esp1/status", r#"{"online":true}"#));
        let seen = r.devices["esp1"].last_seen;
        assert!(r.mark_stale(seen + 100, 180).is_empty());
        let e = r.mark_stale(seen + 181, 180);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].payload["reason"], "stale");
        assert!(!r.devices["esp1"].online);
        assert!(r.mark_stale(seen + 500, 180).is_empty());
    }

    #[test]
    fn last_message_cache_caps_size_and_topics() {
        let mut r = Registry::default();
        r.process(&msg("zigbee2mqtt/lamp", r#"{"state":"ON"}"#));
        assert_eq!(
            r.last["zigbee2mqtt/lamp"].payload.as_deref(),
            Some(br#"{"state":"ON"}"#.as_slice())
        );
        let big = "x".repeat(MAX_LAST_PAYLOAD + 1);
        r.process(&msg("big", &big));
        assert!(r.last["big"].payload.is_none());
        assert_eq!(r.last["big"].size, MAX_LAST_PAYLOAD + 1);
        for i in 0..MAX_LAST_TOPICS + 10 {
            r.process(&msg(&format!("t/{i}"), "1"));
        }
        assert_eq!(r.last.len(), MAX_LAST_TOPICS);
    }

    #[test]
    fn save_and_load_round_trip_offline() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mqtt-reg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("devices.json");
        let mut r = Registry::default();
        r.process(&msg(
            "vynkor/esp1/status",
            r#"{"online":true,"firmware":"fw 1","pins":[{"name":"led"}]}"#,
        ));
        r.save(&path).unwrap();
        assert!(!r.dirty);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let mut back = Registry::default();
        assert_eq!(back.load(&path).unwrap(), 1);
        let d = &back.devices["esp1"];
        assert!(!d.online, "restored devices start offline");
        assert_eq!(d.firmware.as_deref(), Some("fw 1"));
        assert_eq!(d.pins[0].name, "led");
        assert_eq!(Registry::default().load(&dir.join("none.json")).unwrap(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn payload_encoding() {
        assert_eq!(
            encode_payload(b"{\"a\":1}\n"),
            ("{\"a\":1}\n".into(), "utf8")
        );
        assert_eq!(encode_payload(&[0, 1, 2]), ("AAEC".into(), "base64"));
    }
}

#[cfg(test)]
mod manifest_specs_tests {
    use serde_json::Value;

    // Regression guard: an action that reaches the model with an empty
    // description gets dropped by the agent's embedding filter, and one
    // with no risk label falls through to the agent's name-shaped
    // inference instead of this plugin's own judgement.
    //
    // Reads the shipped plugin.json directly, not action_specs(): that
    // resolves the manifest via current_exe(), which in a dev-build test
    // binary finds nothing and returns an empty list — it cannot tell
    // correct wiring from no wiring at all.
    #[test]
    fn shipped_actions_match_the_code() {
        let parsed: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let names: Vec<&str> = parsed["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, super::ACTIONS);
        assert_eq!(parsed["version"], super::PLUGIN_VERSION);
    }

    #[test]
    fn shipped_manifest_documents_and_risk_rates_every_declared_action() {
        let parsed: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let specs = vynkor_plugin_manifest::specs_from_manifest(&parsed);
        assert_eq!(
            specs.len(),
            parsed["actions"].as_array().unwrap().len(),
            "every declared action must produce a spec"
        );
        let undocumented: Vec<&str> = specs
            .iter()
            .filter(|s| s.description.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        assert!(
            undocumented.is_empty(),
            "actions missing a description: {undocumented:?}"
        );
        let unrisked: Vec<&str> = specs
            .iter()
            .filter(|s| s.risk == vynkor_sdk::proto::ActionRisk::Unknown as i32)
            .map(|s| s.name.as_str())
            .collect();
        assert!(
            unrisked.is_empty(),
            "actions missing a risk label: {unrisked:?}"
        );
    }
}
