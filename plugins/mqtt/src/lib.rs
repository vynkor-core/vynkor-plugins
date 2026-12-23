pub mod actions;
pub mod client;
pub mod credentials;
pub mod error;
pub mod events;
mod history;
pub mod kernel;
pub mod policy;
pub mod server;
pub mod stream;
#[cfg(test)]
pub(crate) mod test_support;
pub mod vdp;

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
    "mqtt_property_get",
    "mqtt_property_set",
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
    /// Rediscovered from the current broker's retained descriptors.
    #[serde(skip)]
    pub capabilities: Option<vdp::Descriptor>,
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
            capabilities: None,
        }
    }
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
    pub retained: bool,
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
    pub(crate) telemetry: history::History,
    pub(crate) messages_received: u64,
    pub(crate) last: HashMap<String, LastMessage>,
    /// Devices changed since the last save.
    pub(crate) dirty: bool,
}

pub struct MqttPlugin {
    pub(crate) client: Option<MqttClient>,
    consumer: Option<tokio::task::JoinHandle<()>>,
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
            consumer: None,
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
    pub(crate) fn start_consumer(&mut self, mut messages: mpsc::Receiver<MqttMessage>) {
        let registry = self.registry.clone();
        let streams = self.stream_manager.clone();
        let events = self.events.clone();
        self.consumer = Some(tokio::spawn(async move {
            while let Some(msg) = messages.recv().await {
                let out = registry
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .process(&msg);
                events.emit_all(out);
                streams.dispatch_sync(&msg);
            }
        }));
    }

    async fn disconnect(&mut self) {
        if let Some(client) = self.client.take() {
            client.disconnect().await;
        }
        if let Some(mut consumer) = self.consumer.take() {
            if tokio::time::timeout(std::time::Duration::from_secs(2), &mut consumer)
                .await
                .is_err()
            {
                consumer.abort();
                let _ = consumer.await;
            }
        }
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
    fn remember(&mut self, msg: &MqttMessage) {
        let size = msg.payload.len();
        let entry = LastMessage {
            payload: (size <= MAX_LAST_PAYLOAD).then(|| msg.payload.clone()),
            size,
            received_at_ms: msg.received_at_ms,
            retained: msg.retained,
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
        self.remember(msg);
        let mut out = Vec::new();
        let topic = &msg.topic;
        let parts: Vec<&str> = topic.split('/').collect();
        if parts.len() != 3 || parts[0] != "vynkor" || !vdp::valid_name(parts[1]) {
            return out;
        }

        let device_id = parts[1].to_string();
        let msg_type = parts[2];
        if msg_type == "capabilities" {
            if let Some(event) = self.update_descriptor(&device_id, &msg.payload) {
                out.push(event);
            }
            return out;
        }

        let json: serde_json::Value = match serde_json::from_slice(&msg.payload) {
            Ok(v) => v,
            Err(_) => return out,
        };

        if json["v"].as_u64() != Some(1)
            || json
                .get("device_id")
                .is_some_and(|id| id.as_str() != Some(&device_id))
        {
            return out;
        }
        let now = unix_secs();
        match msg_type {
            "status" => {
                let Some(online) = json["online"].as_bool() else {
                    return out;
                };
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
                if let Some(name) = json["firmware_name"].as_str() {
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
                tracing::info!(
                    device_id = %device_id,
                    online,
                    "device status observed"
                );
                if known != Some(online) {
                    out.push(Self::status_event(entry, "status"));
                }
            }
            "telemetry" => {
                let Some(stream) = json["stream"].as_str().filter(|s| vdp::valid_name(s)) else {
                    return out;
                };
                let Some(data) = json.get("data").filter(|data| data.is_object()) else {
                    return out;
                };
                let descriptor = self
                    .devices
                    .get(&device_id)
                    .and_then(|dev| dev.capabilities.as_ref());
                let properties = descriptor
                    .into_iter()
                    .flat_map(|d| &d.properties)
                    .filter_map(|p| {
                        p.sample(stream, data).map(|value| {
                            (
                                p.name.clone(),
                                json!({
                                    "value": value, "type": p.value_type,
                                    "minimum": p.minimum, "maximum": p.maximum,
                                }),
                            )
                        })
                    })
                    .collect::<serde_json::Map<_, _>>();
                let timestamp = json["timestamp"].as_u64().unwrap_or(now);

                out.push(Event {
                    kind: "telemetry",
                    payload: json!({
                        "device_id": device_id,
                        "stream": stream,
                        "data": data,
                        "properties": properties,
                        "timestamp": timestamp,
                        "received_at_ms": msg.received_at_ms,
                    }),
                });
                self.telemetry.push(
                    TelemetryPoint {
                        device_id: device_id.clone(),
                        timestamp,
                        stream: stream.to_owned(),
                        data: data.clone(),
                    },
                    now,
                );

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

    fn update_descriptor(&mut self, device_id: &str, payload: &[u8]) -> Option<Event> {
        let available = !payload.is_empty();
        if available {
            let descriptor = match vdp::Descriptor::parse(payload, device_id) {
                Ok(descriptor) => descriptor,
                Err(error) => {
                    tracing::debug!(%device_id, %error, "ignored invalid VDP descriptor");
                    return None;
                }
            };
            let current = self
                .devices
                .get(device_id)
                .and_then(|d| d.capabilities.as_ref());
            if current == Some(&descriptor)
                || (current.is_none()
                    && self
                        .devices
                        .values()
                        .filter(|d| d.capabilities.is_some())
                        .count()
                        >= vdp::MAX_DESCRIPTORS)
            {
                return None;
            }
            self.devices
                .entry(device_id.into())
                .or_insert_with(|| DeviceInfo::blank(device_id, "unknown"))
                .capabilities = Some(descriptor);
        } else {
            self.devices.get_mut(device_id)?.capabilities.take()?;
        }
        Some(Event {
            kind: "capabilities_changed",
            payload: json!({"device_id":device_id,"available":available}),
        })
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
        "mqtt_property_get" => actions::handle_property(plugin, params_json, false).await,
        "mqtt_property_set" => actions::handle_property(plugin, params_json, true).await,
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
            retained: false,
            received_at_ms: crate::unix_millis(),
        }
    }

    #[test]
    fn retained_descriptor_discovery_update_and_removal() {
        let mut registry = Registry::default();
        let topic = "vynkor/room-controller-72/capabilities";
        let fixture = include_str!("../../../docs/mqtt/vdp-v1/examples/room-controller.json");
        let event = registry.process(&msg(topic, fixture));
        assert_eq!(event[0].kind, "capabilities_changed");
        assert!(!registry.devices["room-controller-72"].online);
        assert!(registry.process(&msg(topic, fixture)).is_empty());
        assert!(registry.process(&msg(topic, r#"{"v":2}"#)).is_empty());
        assert!(registry.devices["room-controller-72"]
            .capabilities
            .is_some());
        let event = registry.process(&msg(topic, ""));
        assert_eq!(event[0].payload["available"], false);
        assert!(registry.devices["room-controller-72"]
            .capabilities
            .is_none());
    }

    #[test]
    fn status_events_only_on_change() {
        let mut r = Registry::default();
        let e = r.process(&msg("vynkor/esp1/status", r#"{"v":1,"online":true}"#));
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].kind, "device_status");
        assert_eq!(e[0].payload["online"], true);
        assert_eq!(e[0].payload["reason"], "status");
        assert!(r
            .process(&msg("vynkor/esp1/status", r#"{"v":1,"online":true}"#))
            .is_empty());
        let e = r.process(&msg("vynkor/esp1/status", r#"{"v":1,"online":false}"#));
        assert_eq!(e[0].payload["online"], false);
        assert!(r.dirty);
    }

    #[test]
    fn telemetry_event_and_back_online() {
        let mut r = Registry::default();
        r.process(&msg("vynkor/esp1/status", r#"{"v":1,"online":false}"#));
        let e = r.process(&msg(
            "vynkor/esp1/telemetry",
            r#"{"v":1,"stream":"temp","data":{"c":21.5},"timestamp":10}"#,
        ));
        let kinds: Vec<&str> = e.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, ["telemetry", "device_status"]);
        assert_eq!(e[0].payload["data"]["c"], 21.5);
        assert_eq!(e[1].payload["reason"], "telemetry");
    }

    #[test]
    fn stale_devices_go_offline_once() {
        let mut r = Registry::default();
        r.process(&msg("vynkor/esp1/status", r#"{"v":1,"online":true}"#));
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
            r#"{"v":1,"online":true,"firmware_name":"fw","firmware_version":"1"}"#,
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
