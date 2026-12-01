//! The `home_*` actions.
//!
//! `home_set` is the agent's everyday switch (lights, plugs, covers). It
//! refuses devices marked `sensitive` (and every lock): those go through
//! `home_set_confirmed`, whose manifest entry carries the confirmation gate.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::backend::{self, Backends, Command, SetRequest};
use crate::kernel::Kernel;
use crate::lan::{self, AddrPolicy};
use crate::registry::{Device, Registry};

pub struct Home {
    kernel: Arc<dyn Kernel>,
    path: Option<PathBuf>,
    policy: AddrPolicy,
    timeout: Duration,
}

impl Home {
    pub fn new(kernel: Arc<dyn Kernel>, path: Option<PathBuf>) -> Self {
        Self {
            kernel,
            path,
            policy: lan::is_lan_ip,
            timeout: lan::DEFAULT_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_policy(mut self, policy: AddrPolicy) -> Self {
        self.policy = policy;
        self
    }

    fn registry(&self) -> Result<Registry, String> {
        let path = self
            .path
            .as_ref()
            .ok_or("ERR_HOME_NOT_CONFIGURED: no device file path (set HOME_PLUGIN_DEVICES_FILE)")?;
        Registry::load(path).map_err(|e| format!("ERR_HOME_DEVICES_FILE: {e}"))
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
            "home_devices" => self.devices(params),
            "home_state" => self.state(params).await,
            "home_set" => self.set(params, false).await,
            "home_set_confirmed" => self.set(params, true).await,
            "home_status" => Ok(self.status()),
            other => Err(format!("unknown action: {other}")),
        }
    }

    fn devices(&self, p: &Value) -> Result<Value, String> {
        let room = opt_str(p, "room")?;
        let reg = self.registry()?;
        let list: Vec<Value> = reg
            .devices
            .iter()
            .filter(|d| match room {
                None => true,
                Some(r) => {
                    d.room.as_deref().map(str::to_lowercase) == Some(r.trim().to_lowercase())
                }
            })
            .map(|d| {
                let mut s = d.summary();
                s["dimmable"] = json!(backend::dimmable(d));
                s["commands"] = json!(backend::supported(d)
                    .iter()
                    .map(|c| format!("{c:?}").to_lowercase())
                    .collect::<Vec<_>>());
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
        Ok(json!({ "count": list.len(), "devices": list, "rooms": rooms }))
    }

    async fn state(&self, p: &Value) -> Result<Value, String> {
        let reg = self.registry()?;
        let dev = resolve(&reg, p)?;
        let st = self.backends().state(dev).await?;
        Ok(tagged(dev, st))
    }

    async fn set(&self, p: &Value, confirmed: bool) -> Result<Value, String> {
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
        let reg = self.registry()?;
        let dev = resolve(&reg, p)?;
        if dev.sensitive && !confirmed {
            return Err(format!(
                "ERR_HOME_NEEDS_CONFIRMATION: {} is marked sensitive; use home_set_confirmed",
                dev.id
            ));
        }
        let req = SetRequest {
            command,
            brightness,
        };
        let st = self.backends().set(dev, req).await?;
        let mut out = tagged(dev, st);
        out["command"] = json!(format!("{command:?}").to_lowercase());
        Ok(out)
    }

    pub fn status(&self) -> Value {
        let file = self.path.as_ref().map(|p| p.display().to_string());
        match self.registry() {
            Ok(reg) => {
                let mut kinds = serde_json::Map::new();
                for d in &reg.devices {
                    let n = kinds.entry(d.kind.name()).or_insert(json!(0));
                    *n = json!(n.as_u64().unwrap_or(0) + 1);
                }
                json!({ "devices_file": file, "ok": true, "devices": reg.devices.len(), "kinds": kinds })
            }
            Err(e) => json!({ "devices_file": file, "ok": false, "devices": 0, "error": e }),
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
    async fn set_and_state_through_the_registry() {
        let (h, k, dir) = home_with(
            r#"{"devices":[
              {"id":"desk","name":"Desk LED","room":"office","kind":"vdp","device_id":"esp1","pin":"led"},
              {"id":"lamp","name":"Lamp","room":"office","kind":"zigbee2mqtt","friendly_name":"lamp","sensitive":true}
            ]}"#,
        );
        k.reply(
            "mqtt_device_command",
            Ok(json!({"success": true, "data": {"value": 1}})),
        );
        k.reply("mqtt_publish", Ok(json!({"published": true})));
        k.reply("mqtt_subscribe", Ok(json!({"subscribed": true})));
        k.reply(
            "mqtt_last_message",
            Ok(json!({"found": true, "encoding": "utf8", "payload": r#"{"state":"OFF"}"#})),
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
            home_with(r#"{"devices":[{"id":"d","kind":"vdp","device_id":"e","pin":"p"}]}"#);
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
