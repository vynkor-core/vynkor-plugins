//! The `home_*` actions.
//!
//! `home_set` is the agent's everyday switch (lights, plugs, covers). It
//! refuses devices marked `sensitive` (and every lock): those go through
//! `home_set_confirmed`, whose manifest entry carries the confirmation gate.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::assistant::Bridge;
use crate::backend::{self, Backends, Command, ProfileValue, SetRequest};
use crate::kernel::{Event, Kernel};
use crate::lan::{self, AddrPolicy};
use crate::observations::{self, Observations};
use crate::onboarding;
use crate::registry::{Device, Registry};

pub const MQTT_EVENTS: [&str; 3] = observations::MQTT_EVENTS;

pub struct Home {
    kernel: Arc<dyn Kernel>,
    path: Option<PathBuf>,
    policy: AddrPolicy,
    timeout: Duration,
    assistant: Option<Bridge>,
    observations: Observations,
}

impl Home {
    pub fn new(kernel: Arc<dyn Kernel>, path: Option<PathBuf>) -> Self {
        Self {
            assistant: None,
            kernel,
            path,
            policy: lan::is_lan_ip,
            timeout: lan::DEFAULT_TIMEOUT,
            observations: Observations::default(),
        }
    }

    pub fn with_assistant(mut self, base: &str, secret: String, extra: &str) -> Self {
        self.assistant = (!base.trim().is_empty()).then(|| Bridge::new(base, secret, extra));
        self
    }

    #[cfg(test)]
    fn with_policy(mut self, policy: AddrPolicy) -> Self {
        self.policy = policy;
        self
    }

    fn registry(&self) -> Result<Registry, String> {
        if self.path.is_none() && self.assistant.is_some() {
            return Ok(Registry::default());
        }
        let path = self
            .path
            .as_ref()
            .ok_or("ERR_HOME_NOT_CONFIGURED: no device file path (set HOME_PLUGIN_DEVICES_FILE)")?;
        onboarding::load(path).map_err(|e| format!("ERR_HOME_DEVICES_FILE: {e}"))
    }

    fn backends(&self) -> Backends<'_> {
        Backends {
            kernel: self.kernel.as_ref(),
            policy: self.policy,
            timeout: self.timeout,
        }
    }

    pub async fn handle(&self, action: &str, params: &Value) -> Result<Value, String> {
        match action {
            "home_devices" => self.devices(params).await,
            "home_history" | "home_scenes" | "home_scene_run" | "home_automations" => {
                self.remote(action, params).await
            }
            "home_discover_vdp" => onboarding::discover(self.kernel.as_ref(), params).await,
            "home_import_vdp" => {
                let file = self
                    .path
                    .as_deref()
                    .ok_or("ERR_HOME_NOT_CONFIGURED: no device file path")?;
                onboarding::import(self.kernel.as_ref(), file, params).await
            }
            "home_state" => self.state(params).await,
            "home_telemetry" => self.telemetry(params).await,
            "home_set" => self.set(params, false).await,
            "home_set_confirmed" => self.set(params, true).await,
            "home_status" => Ok(self.status()),
            other => Err(format!("unknown action: {other}")),
        }
    }

    async fn remote(&self, action: &str, p: &Value) -> Result<Value, String> {
        self.assistant
            .as_ref()
            .ok_or("ERR_HOME_NOT_CONFIGURED: set HOME_ASSISTANT_PLUGIN_URL")?
            .handle(self.kernel.as_ref(), action, p)
            .await
    }

    async fn devices(&self, p: &Value) -> Result<Value, String> {
        let room = opt_str(p, "room")?;
        let device_type = opt_str(p, "device_type")?;
        let reg = self.registry()?;
        let merged = self.assistant.is_some()
            || ["domain", "query", "limit", "area"]
                .iter()
                .any(|k| p.get(k).is_some());
        let query = opt_str(p, "query")?.unwrap_or_default().to_lowercase();
        let domain = opt_str(p, "domain")?;
        let limit = match p.get("limit") {
            Some(n) => {
                n.as_u64()
                    .filter(|v| (1..=500).contains(v))
                    .ok_or("ERR_HOME_BAD_PARAMS: limit must be 1..500")? as usize
            }
            None => usize::MAX,
        };
        let mut list: Vec<Value> = reg
            .devices
            .iter()
            .filter(|d| p.get("area").is_none() && domain.is_none_or(|v| v == d.device_type))
            .filter(|d| d.id.to_lowercase().contains(&query) || d.name.to_lowercase().contains(&query))
            .filter(|d| device_type.is_none_or(|kind| d.device_type.eq_ignore_ascii_case(kind.trim())))
            .filter(|d| match room {
                None => true,
                Some(r) => {
                    d.room.as_deref().map(str::to_lowercase) == Some(r.trim().to_lowercase())
                }
            })
            .map(|d| {
                let mut s = d.summary();
                if merged {
                    s["source"] = json!("file");
                }
                s["dimmable"] = json!(backend::dimmable(d));
                let (optional, commands): (Vec<_>, Vec<_>) = backend::supported(d)
                    .into_iter().partition(|cmd| matches!(cmd, Command::SetMode | Command::SetPosition));
                let commands: Vec<_> = commands.into_iter().map(Command::as_str).collect();
                let optional: Vec<_> = optional.into_iter().map(Command::as_str).collect();
                s["commands"] = json!(commands);
                s["capabilities"] = json!({
                    "commands": commands,
                    "optional_commands": optional,
                    "brightness": backend::dimmable(d),
                    "position_read": d.device_type == "cover",
                    "sensor_value": d.read_only(),
                    "telemetry_history": d.vdp_property().is_some(),
                    "state_property": d.state_property,
                    "confirmation_required": d.sensitive,
                    "live_mqtt_reports": matches!(d.kind, crate::registry::Kind::Vdp { .. } | crate::registry::Kind::Zigbee2mqtt { .. }),
                });
                self.observations.info(d, &mut s);
                s
            })
            .collect();
        let mut rooms: Vec<&str> = reg
            .devices
            .iter()
            .filter_map(|d| d.room.as_deref())
            .collect();
        rooms.sort_unstable();
        rooms.dedup();
        let mut out = json!({"rooms":rooms});
        if let Some(bridge) = &self.assistant {
            bridge.validate_input("home_devices", p)?;
            match bridge.devices(self.kernel.as_ref(), p, &reg).await {
                Ok(remote) => list.extend(remote),
                Err(e) => out["errors"] = json!([e]),
            }
        }
        list.truncate(limit);
        out["count"] = json!(list.len());
        out["devices"] = Value::Array(list);
        Ok(out)
    }

    async fn state(&self, p: &Value) -> Result<Value, String> {
        let reg = self.registry()?;
        let dev = match resolve(&reg, p) {
            Err(e) if self.assistant.is_some() && e.starts_with("ERR_HOME_UNKNOWN_DEVICE:") => {
                return self.remote("home_state", p).await
            }
            result => result?,
        };
        let st = self.backends().state(dev).await?;
        self.observations.state(
            self.kernel.as_ref(),
            dev,
            &st,
            "read",
            observations::now_ms(),
            false,
        );
        Ok(tagged(dev, st))
    }

    async fn telemetry(&self, p: &Value) -> Result<Value, String> {
        let registry = self.registry()?;
        let device = resolve(&registry, p)?;
        let (device_id, property) = device
            .vdp_property()
            .ok_or("ERR_HOME_UNSUPPORTED: telemetry history is available for VDP devices")?;
        let mut params = json!({"device_id": device_id, "property": property});
        for name in ["since", "until", "limit"] {
            if let Some(value) = p.get(name) {
                params[name] = json!(value.as_u64().ok_or_else(|| format!(
                    "ERR_HOME_BAD_PARAMS: {name} must be an unsigned integer"
                ))?);
            }
        }
        let history = self
            .kernel
            .call("mqtt_device_telemetry", params, backend::MQTT_TIMEOUT_MS)
            .await
            .map_err(|e| format!("ERR_HOME_MQTT: {e}"))?;
        let scale = backend::dimmable(device)
            .then(|| backend::vdp_scale(&history["property"]).ok())
            .flatten();
        let samples = history["telemetry"]
            .as_array()
            .ok_or("ERR_HOME_MQTT: invalid telemetry response")?
            .iter()
            .filter_map(|sample| {
                let value = sample.get("value")?;
                let state = backend::vdp_state(device, value, scale);
                Some(json!({"timestamp":sample["timestamp"], "state":state}))
            })
            .collect::<Vec<_>>();
        Ok(tagged(
            device,
            json!({"samples":samples, "truncated":history["truncated"] == true}),
        ))
    }

    async fn set(&self, p: &Value, confirmed: bool) -> Result<Value, String> {
        let action = if confirmed {
            "home_set_confirmed"
        } else {
            "home_set"
        };
        if p.get("area").is_some() || p.get("domain").is_some() {
            if p.get("device").is_some()
                || p.get("room").is_some()
                || p.get("area").is_none()
                || p.get("domain").is_none()
            {
                return Err(
                    "ERR_HOME_BAD_PARAMS: use area and domain together without device or room"
                        .into(),
                );
            }
            return self.remote(action, p).await;
        }
        let parsed = (|| -> Result<_, String> {
            let command = Command::parse(
                opt_str(p, "command")?.ok_or("ERR_HOME_BAD_PARAMS: command is required")?,
            )?;
            let brightness = match p.get("brightness") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_u64()
                        .filter(|b| *b <= 100)
                        .ok_or("ERR_HOME_BAD_PARAMS: brightness must be an integer 0..100")?
                        as u8,
                ),
            };
            Ok((command, brightness))
        })();
        // File-only callers historically get command errors before file errors.
        if self.assistant.is_none() {
            if let Err(e) = &parsed {
                return Err(e.clone());
            }
        }
        let reg = self.registry()?;
        let dev = match resolve(&reg, p) {
            Err(e) if self.assistant.is_some() && e.starts_with("ERR_HOME_UNKNOWN_DEVICE:") => {
                return self.remote(action, p).await
            }
            result => result?,
        };
        for key in [
            "brightness_percent",
            "color",
            "color_temp_kelvin",
            "temperature",
            "hvac_mode",
            "position_percent",
            "volume_percent",
        ] {
            if p.get(key).is_some() {
                return Err(format!("ERR_HOME_UNSUPPORTED: {key} is unavailable for file devices, check home_devices"));
            }
        }
        let (command, brightness) = parsed?;
        if dev.sensitive && !confirmed {
            return Err(format!(
                "ERR_HOME_NEEDS_CONFIRMATION: {} is marked sensitive; use home_set_confirmed",
                dev.id
            ));
        }
        let req = SetRequest {
            command,
            brightness,
            setting: ProfileValue::parse(command, &p["value"])?,
        };
        let st = self.backends().set(dev, req).await?;
        self.observations.state(
            self.kernel.as_ref(),
            dev,
            &st,
            "command",
            observations::now_ms(),
            false,
        );
        let mut out = tagged(dev, st);
        out["command"] = json!(command.as_str());
        Ok(out)
    }

    pub fn status(&self) -> Value {
        let file = self.path.as_ref().map(|p| p.display().to_string());
        let mut status = match self.registry() {
            Ok(reg) => {
                let mut kinds = serde_json::Map::new();
                for d in &reg.devices {
                    let n = kinds.entry(d.kind.name()).or_insert(json!(0));
                    *n = json!(n.as_u64().unwrap_or(0) + 1);
                }
                json!({ "devices_file": file, "ok": true, "devices": reg.devices.len(), "kinds": kinds })
            }
            Err(e) => json!({ "devices_file": file, "ok": false, "devices": 0, "error": e }),
        };
        if let Some(bridge) = &self.assistant {
            status["home_assistant"] = bridge.status();
            status["ok"] = json!(status["ok"] == true && status["home_assistant"]["ok"] == true);
        }
        status
    }

    pub fn observe_mqtt(&self, event: &Event) {
        if MQTT_EVENTS.contains(&event.event_type.as_str()) {
            if let Ok(registry) = self.registry() {
                self.observations
                    .mqtt_event(self.kernel.as_ref(), &registry, event);
            }
        }
    }

    pub async fn refresh_mqtt_topics(&self) {
        let registry = self.registry().unwrap_or_default();
        self.observations.sync_devices(&registry);
        let topics = observations::zigbee_topics(&registry);
        if topics.is_empty() {
            return;
        }
        let Ok(status) = self.kernel.call("mqtt_status", json!({}), 1_500).await else {
            return;
        };
        if status["connected"] != true {
            return;
        }
        let Some(current) = status["streaming_topics"]
            .as_array()
            .or_else(|| status["subscriptions"].as_array())
        else {
            return;
        };
        for topic in &topics {
            if current.iter().any(|item| item.as_str() == Some(topic)) {
                continue;
            }
            let result = self
                .kernel
                .call(
                    "mqtt_subscribe",
                    json!({"topic":topic,"qos":0,"stream":true}),
                    1_500,
                )
                .await;
            if !result.is_ok_and(|reply| reply["subscribed"] == true) {
                break;
            }
        }
    }
}

fn opt_str<'a>(p: &'a Value, k: &str) -> Result<Option<&'a str>, String> {
    match p.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("ERR_HOME_BAD_PARAMS: {k} must be a string")),
    }
}

fn resolve<'a>(reg: &'a Registry, p: &Value) -> Result<&'a Device, String> {
    let q = opt_str(p, "device")?.ok_or("ERR_HOME_BAD_PARAMS: device is required")?;
    reg.resolve(q, opt_str(p, "room")?)
}

fn tagged(dev: &Device, mut st: Value) -> Value {
    st["device"] = json!(dev.id);
    st["name"] = json!(dev.name);
    st
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::fake::FakeKernel;
    use crate::lan::test_server::{json as resp, loopback_ok, serve};

    fn home_with(devices: &str) -> (Home, Arc<FakeKernel>, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "home-eng-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("devices.json");
        std::fs::write(&p, devices).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let k = Arc::new(FakeKernel::default());
        let h = Home::new(k.clone(), Some(p.clone())).with_policy(loopback_ok);
        (h, k, dir)
    }

    #[tokio::test]
    async fn file_precedence_and_partial_listing() {
        let (home, k, dir) = home_with(
            r#"{"devices":[{"id":"desk","name":"Desk lamp","kind":"vdp","device_id":"esp1","property":"led"}]}"#,
        );
        let plain = home.handle("home_devices", &json!({})).await.unwrap();
        assert!(plain["devices"][0].get("source").is_none());
        let home = home.with_assistant("https://ha.example", "TEST".into(), "");
        assert_eq!(home.status()["home_assistant"]["ok"], true);
        assert!(home
            .handle(
                "home_set",
                &json!({"device":"desk lamp","command":"on","color":"red"})
            )
            .await
            .unwrap_err()
            .starts_with("ERR_HOME_UNSUPPORTED"));
        assert!(k.calls.lock().unwrap().is_empty());
        k.reply(
            "mqtt_device_command",
            Ok(json!({"success":true,"data":{"value":true}})),
        );
        home.handle("home_set", &json!({"device":"desk","command":"on"}))
            .await
            .unwrap();
        assert!(k
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(a, _)| a.starts_with("mqtt_")));
        let list = home
            .handle("home_devices", &json!({"query":"LAMP","limit":1}))
            .await
            .unwrap();
        assert_eq!(list["devices"][0]["source"], "file");
        assert_eq!(list["errors"].as_array().unwrap().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn sensitive_devices_need_the_confirmed_action() {
        let (port, seen) = serve(vec![resp(200, ""), resp(200, r#"{"state":"UNLOCKED"}"#)]).await;
        let (h, _k, dir) = home_with(&format!(
            r#"{{"devices":[{{"id":"door","name":"Front door","kind":"esphome",
               "host":"127.0.0.1","port":{port},"entity":"lock/front"}}]}}"#
        ));
        // Loopback isn't a valid device host; the file parse rejects it.
        assert!(h.status()["error"]
            .as_str()
            .unwrap()
            .contains("not a LAN address"));
        std::fs::write(
            dir.join("devices.json"),
            r#"{"devices":[{"id":"door","name":"Front door","kind":"esphome","host":"door.local","entity":"lock/front"}]}"#,
        )
        .unwrap();
        let e = h
            .handle(
                "home_set",
                &json!({"device": "front door", "command": "unlock"}),
            )
            .await
            .unwrap_err();
        assert!(e.starts_with("ERR_HOME_NEEDS_CONFIRMATION"), "{e}");
        assert!(
            seen.lock().unwrap().is_empty(),
            "nothing reached the device"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn import_selects_an_online_profile_and_keeps_operator_registry() {
        let original =
            r#"{"devices":[{"id":"desk","kind":"vdp","device_id":"esp","property":"old"}]}"#;
        let (home, kernel, dir) = home_with(original);
        let binding = json!({"id":"vdp.light.1","prefix":"light"});
        kernel.reply(
            "mqtt_device_list",
            Ok(json!({"devices":[
                {"device_id":"esp","online":true,"profiles":[binding.clone()]},
                {"device_id":"offline","online":false,"profiles":[binding.clone()]}
            ]})),
        );
        let info = json!({"device_id":"esp","online":true,"capabilities":{"profiles":[binding]}});
        kernel.reply("mqtt_device_info", Ok(info.clone()));
        let discovered = home.handle("home_discover_vdp", &json!({})).await.unwrap();
        assert_eq!(discovered["candidates"].as_array().unwrap().len(), 1);

        let mut import =
            json!({"id":"desk","device_id":"esp","profile":"vdp.light.1","prefix":"light"});
        let err = home.handle("home_import_vdp", &import).await.unwrap_err();
        assert!(err.contains("operator's registry"));
        import["id"] = json!("new_light");
        assert_eq!(
            home.handle("home_import_vdp", &import).await.unwrap()["created"],
            true
        );
        assert_eq!(
            home.handle("home_import_vdp", &import).await.unwrap()["created"],
            false
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("devices.json")).unwrap(),
            original
        );
        let err = home
            .handle("home_set", &json!({"device":"new_light","command":"on"}))
            .await
            .unwrap_err();
        assert!(err.contains("ERR_HOME_NEEDS_CONFIRMATION"));

        kernel.reply(
            "mqtt_device_info",
            Ok(json!({"device_id":"esp","online":true,"capabilities":{"profiles":[]}})),
        );
        let err = home
            .handle(
                "home_set_confirmed",
                &json!({"device":"new_light","command":"on"}),
            )
            .await
            .unwrap_err();
        assert!(err.contains("no longer advertised"));
        assert!(kernel
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|(action, _)| action != "mqtt_device_command"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn set_and_state_through_the_registry() {
        let (h, k, dir) = home_with(
            r#"{"devices":[
              {"id":"desk","name":"Desk LED","room":"office","kind":"vdp","device_id":"esp1","property":"led"},
              {"id":"lamp","name":"Lamp","room":"office","kind":"zigbee2mqtt","friendly_name":"lamp","sensitive":true}
            ]}"#,
        );
        k.reply(
            "mqtt_device_command",
            Ok(json!({"success": true, "data": {"value": true}})),
        );
        k.reply(
            "mqtt_property_get",
            Ok(json!({"success":true,"data":{"value":true}})),
        );
        k.reply("mqtt_publish", Ok(json!({"published": true})));
        k.reply("mqtt_subscribe", Ok(json!({"subscribed": true})));
        k.reply(
            "mqtt_last_message",
            Ok(
                json!({"found": true, "retained": false, "received_at_ms": u64::MAX,
                "encoding": "utf8", "payload": r#"{"state":"OFF"}"#}),
            ),
        );
        let out = h
            .handle("home_set", &json!({"device": "desk led", "command": "ON"}))
            .await
            .unwrap();
        assert_eq!(out["device"], "desk");
        assert_eq!(out["state"], "on");
        assert_eq!(out["command"], "on");
        let st = h
            .handle("home_state", &json!({"device": "desk"}))
            .await
            .unwrap();
        assert_eq!(st["state"], "on");
        let out = h
            .handle(
                "home_set_confirmed",
                &json!({"device": "lamp", "room": "office", "command": "off"}),
            )
            .await
            .unwrap();
        assert_eq!(out["sent"], json!({"state": "OFF"}));
        assert_eq!(out["state"], "off");
        let list = h
            .handle("home_devices", &json!({"room": "OFFICE"}))
            .await
            .unwrap();
        assert_eq!(list["count"], 2);
        assert_eq!(list["rooms"], json!(["office"]));
        assert_eq!(
            list["devices"][0]["commands"],
            json!(["on", "off", "toggle"])
        );
        let st = h.status();
        assert_eq!(st["kinds"], json!({"vdp": 1, "zigbee2mqtt": 1}));
        std::fs::write(
            dir.join("devices.json"),
            r#"{"devices":[{"id":"l","kind":"esphome","host":"10.0.0.2","entity":"light/k"}]}"#,
        )
        .unwrap();
        let list = h.handle("home_devices", &json!({})).await.unwrap();
        assert_eq!(list["devices"][0]["dimmable"], true, "ESPHome lights dim");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn param_errors() {
        let (h, _k, dir) =
            home_with(r#"{"devices":[{"id":"d","kind":"vdp","device_id":"e","property":"p"}]}"#);
        for (p, want) in [
            (json!({"device": "d"}), "command is required"),
            (
                json!({"device": "d", "command": "on", "brightness": 101}),
                "brightness",
            ),
            (
                json!({"device": "d", "command": "on", "brightness": 50}),
                "not dimmable",
            ),
            (json!({"command": "on"}), "device is required"),
            (
                json!({"device": 5, "command": "on"}),
                "device must be a string",
            ),
            (
                json!({"device": "x", "command": "on"}),
                "ERR_HOME_UNKNOWN_DEVICE",
            ),
        ] {
            let e = h.handle("home_set", &p).await.unwrap_err();
            assert!(e.contains(want), "{p}: {e}");
        }
        let none = Home::new(Arc::new(FakeKernel::default()), None);
        assert!(none
            .handle("home_devices", &json!({}))
            .await
            .unwrap_err()
            .starts_with("ERR_HOME_NOT_CONFIGURED"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
