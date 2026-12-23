//! Normalized observations for rules and the device catalog.
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::backend;
use crate::kernel::{Event, Kernel};
use crate::registry::{Device, Kind, Registry};

pub(crate) const MQTT_EVENTS: [&str; 3] = [
    "plugin.mqtt.message",
    "plugin.mqtt.device_status",
    "plugin.mqtt.telemetry",
];

#[derive(Default)]
pub(crate) struct Observations(Mutex<HashMap<String, Entry>>);

#[derive(Default)]
struct Entry {
    device: Option<Device>,
    state: Map<String, Value>,
    state_at_ms: u64,
    online: Option<bool>,
    availability_at_ms: u64,
}

impl Observations {
    pub(crate) fn info(&self, device: &Device, summary: &mut Value) {
        let cache = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let observed = cache
            .get(&device.id)
            .filter(|entry| entry.device.as_ref() == Some(device));
        summary["last_state"] = observed
            .filter(|entry| !entry.state.is_empty())
            .map_or(Value::Null, |entry| json!(entry.state));
        summary["online"] = json!(observed.and_then(|entry| entry.online));
        summary["state_observed_at_ms"] = json!(observed
            .filter(|e| !e.state.is_empty())
            .map(|e| e.state_at_ms));
    }

    pub(crate) fn state(
        &self,
        kernel: &dyn Kernel,
        device: &Device,
        report: &Value,
        source: &str,
        at_ms: u64,
        baseline_only: bool,
    ) {
        let observed: Map<String, Value> = [
            "state",
            "value",
            "brightness",
            "position",
            "speed",
            "mode",
            "motion",
            "target_position",
        ]
        .into_iter()
        .filter_map(|key| {
            report
                .get(key)
                .filter(|v| v.is_string() || v.is_number() || v.is_boolean())
                .map(|v| (key.into(), v.clone()))
        })
        .collect();
        if observed.is_empty() || report.get("note").is_some() || device.device_type == "button" {
            return;
        }
        let mut cache = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let entry = entry(&mut cache, device);
        if at_ms < entry.state_at_ms || (baseline_only && !entry.state.is_empty()) {
            return;
        }
        entry.state_at_ms = at_ms;
        let mut changes = Map::new();
        let known = !entry.state.is_empty();
        for (key, value) in observed {
            let previous = entry.state.insert(key.clone(), value.clone());
            if known && previous.as_ref() != Some(&value) {
                changes.insert(key, json!({"previous":previous,"value":value}));
            }
        }
        if !changes.is_empty() {
            send(
                kernel,
                "state_changed",
                device,
                source,
                at_ms,
                json!({
                    "state": entry.state, "changes": changes,
                }),
            );
        }
    }

    fn availability(
        &self,
        kernel: &dyn Kernel,
        device: &Device,
        online: bool,
        source: &str,
        at_ms: u64,
        baseline_only: bool,
    ) {
        let mut cache = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let entry = entry(&mut cache, device);
        if at_ms < entry.availability_at_ms || (baseline_only && entry.online.is_some()) {
            return;
        }
        entry.availability_at_ms = at_ms;
        if let Some(previous) = entry.online.replace(online) {
            if previous != online {
                send(
                    kernel,
                    "availability_changed",
                    device,
                    source,
                    at_ms,
                    json!({
                        "previous": previous, "online": online,
                    }),
                );
            }
        }
    }

    pub(crate) fn mqtt_event(&self, kernel: &dyn Kernel, registry: &Registry, event: &Event) {
        let payload = &event.payload;
        let at_ms = payload["received_at_ms"].as_u64().unwrap_or_else(now_ms);
        match event.event_type.as_str() {
            "plugin.mqtt.message" => {
                let Some(topic) = payload["topic"].as_str() else {
                    return;
                };
                let report = backend::utf8_json(payload);
                let retained = payload["retained"] != false;
                for device in &registry.devices {
                    let Some(topic_base) = device.zigbee_topic() else {
                        continue;
                    };
                    if topic == topic_base {
                        if let Some(report) = report.as_ref().filter(|v| v.is_object()) {
                            self.state(
                                kernel,
                                device,
                                &backend::z2m_state(device, report),
                                "zigbee2mqtt",
                                at_ms,
                                retained,
                            );
                        }
                    } else if topic.strip_suffix("/availability") == Some(topic_base.as_str()) {
                        let status = report
                            .as_ref()
                            .and_then(|v| v.as_str().or_else(|| v["state"].as_str()))
                            .or_else(|| {
                                (payload["encoding"] == "utf8")
                                    .then(|| payload["payload"].as_str())
                                    .flatten()
                            });
                        if let Some(online) = online(status) {
                            self.availability(
                                kernel,
                                device,
                                online,
                                "zigbee2mqtt",
                                at_ms,
                                retained,
                            );
                        }
                    }
                }
            }
            "plugin.mqtt.device_status" | "plugin.mqtt.telemetry" => {
                let reported_id = payload["device_id"].as_str();
                for device in &registry.devices {
                    let Kind::Vdp {
                        device_id,
                        property,
                    } = &device.kind
                    else {
                        continue;
                    };
                    if Some(device_id.as_str()) != reported_id {
                        continue;
                    }
                    if event.event_type == "plugin.mqtt.device_status" {
                        if let Some(online) = payload["online"].as_bool() {
                            self.availability(kernel, device, online, "vdp", at_ms, false);
                        }
                        continue;
                    }
                    let report = &payload["properties"][property];
                    let mut state = if let Some(value) = report.get("value") {
                        let scale = backend::dimmable(device)
                            .then(|| backend::vdp_scale(report).ok())
                            .flatten();
                        backend::vdp_state(device, value, scale)
                    } else {
                        json!({})
                    };
                    if let Some(profile) = &device.vdp_profile {
                        for slot in profile.extra_members() {
                            if let Some(value) =
                                payload["properties"][profile.member(slot)].get("value")
                            {
                                state[*slot] = value.clone();
                            }
                        }
                    }
                    self.state(kernel, device, &state, "vdp", at_ms, false);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn sync_devices(&self, registry: &Registry) {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .retain(|_, entry| {
                entry
                    .device
                    .as_ref()
                    .is_some_and(|device| registry.devices.contains(device))
            });
    }
}

fn online(status: Option<&str>) -> Option<bool> {
    match status {
        Some("online") => Some(true),
        Some("offline") => Some(false),
        _ => None,
    }
}

fn entry<'a>(cache: &'a mut HashMap<String, Entry>, device: &Device) -> &'a mut Entry {
    let entry = cache.entry(device.id.clone()).or_default();
    if entry.device.as_ref() != Some(device) {
        *entry = Entry {
            device: Some(device.clone()),
            ..Entry::default()
        };
    }
    entry
}

fn send(
    kernel: &dyn Kernel,
    event: &str,
    device: &Device,
    source: &str,
    at_ms: u64,
    mut payload: Value,
) {
    payload["device"] = json!(device.id);
    payload["name"] = json!(device.name);
    payload["room"] = json!(device.room);
    payload["device_type"] = json!(device.device_type);
    payload["source"] = json!(source);
    payload["observed_at_ms"] = json!(at_ms);
    kernel.publish(event, &payload);
}

pub(crate) fn zigbee_topics(registry: &Registry) -> BTreeSet<String> {
    registry
        .devices
        .iter()
        .filter_map(Device::zigbee_topic)
        .flat_map(|topic| [format!("{topic}/availability"), topic])
        .collect()
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::fake::FakeKernel;

    #[test]
    fn emits_only_fresh_observed_changes() {
        let registry = Registry::parse(r#"{"devices":[
          {"id":"desk","kind":"zigbee2mqtt","friendly_name":"desk","dimmable":true},
          {"id":"climate","kind":"vdp","device_id":"esp1","property":"dht.temperature","device_type":"sensor"}
        ]}"#).unwrap();
        let k = FakeKernel::default();
        let observer = Observations::default();
        let zigbee = |retained, ms, state| Event {
            event_type: "plugin.mqtt.message".into(),
            payload: json!({
                "topic":"zigbee2mqtt/desk", "encoding":"utf8", "retained":retained,
                "received_at_ms":ms, "payload":json!({"state":state}).to_string(),
            }),
        };
        for packet in [
            zigbee(true, 100, "OFF"),
            zigbee(false, 110, "ON"),
            zigbee(false, 120, "ON"),
            zigbee(false, 105, "OFF"),
            zigbee(true, 130, "OFF"),
        ] {
            observer.mqtt_event(&k, &registry, &packet);
        }
        let report = |temperature| Event {
            event_type: "plugin.mqtt.telemetry".into(),
            payload: json!({"device_id":"esp1","stream":"sensors",
                "properties":{"dht.temperature":{"value":temperature,"type":"number"}}}),
        };
        observer.mqtt_event(&k, &registry, &report(24));
        observer.mqtt_event(&k, &registry, &report(25));
        let status = |online| Event {
            event_type: "plugin.mqtt.device_status".into(),
            payload: json!({"device_id":"esp1","online":online}),
        };
        observer.mqtt_event(&k, &registry, &status(true));
        observer.mqtt_event(&k, &registry, &status(false));

        let published = k.published.lock().unwrap();
        assert_eq!(published.len(), 3);
        assert_eq!(published[0].0, "state_changed");
        assert_eq!(
            published[0].1["changes"]["state"],
            json!({"previous":"off","value":"on"})
        );
        assert_eq!(published[1].1["device"], "climate");
        assert_eq!(published[1].1["changes"]["value"]["value"], 25);
        assert_eq!(published[2].0, "availability_changed");
        assert_eq!(published[2].1["online"], false);
        let mut summary = json!({});
        observer.info(&registry.devices[0], &mut summary);
        assert_eq!(summary["last_state"]["state"], "on");
    }
}
