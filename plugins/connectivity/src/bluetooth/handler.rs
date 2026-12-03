//! Action logic over any [`Bt`].

use std::time::Duration;

use serde_json::{json, Value};

use crate::bluetooth::bluez::Bt;
use crate::bluetooth::model::{find, BtError, Device};

pub const ACTIONS: [&str; 8] = [
    "bt_status",
    "bt_devices",
    "bt_scan",
    "bt_connect",
    "bt_disconnect",
    "bt_pair",
    "bt_forget",
    "bt_power",
];

pub const MAX_SCAN_SECS: u64 = 30;

fn bad(m: impl Into<String>) -> BtError {
    BtError::BadParams(m.into())
}

fn target(p: &Value) -> Result<&str, BtError> {
    p["device"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| bad("device (address or name) is required"))
}

/// Re-read one device after a change so the reply shows real state.
async fn refreshed(bt: &dyn Bt, addr: &str, settle: Duration) -> Result<Option<Device>, BtError> {
    tokio::time::sleep(settle).await;
    Ok(bt.devices().await?.into_iter().find(|d| d.address == addr))
}

pub async fn handle(
    bt: &dyn Bt,
    action: &str,
    params: &[u8],
    settle: Duration,
) -> Result<Value, BtError> {
    let p: Value = if params.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(params).map_err(|e| bad(format!("invalid JSON: {e}")))?
    };
    if !p.is_object() {
        return Err(bad("params must be an object"));
    }
    match action {
        "bt_status" => {
            let a = bt.adapter().await?;
            let devices = bt.devices().await?;
            Ok(json!({
                "adapter": a,
                "paired": devices.iter().filter(|d| d.paired).count(),
                "connected": devices.iter().filter(|d| d.connected).map(|d| json!({"address": d.address, "name": d.name})).collect::<Vec<_>>(),
            }))
        }
        "bt_devices" => {
            let connected_only = p["connected_only"].as_bool().unwrap_or(false);
            let paired_only = p["paired_only"].as_bool().unwrap_or(true);
            let devices: Vec<Device> = bt
                .devices()
                .await?
                .into_iter()
                .filter(|d| !connected_only || d.connected)
                .filter(|d| !paired_only || d.paired || d.connected)
                .collect();
            Ok(json!({ "devices": devices }))
        }
        "bt_scan" => {
            let secs = match &p["seconds"] {
                Value::Null => 8,
                Value::Number(n) => n
                    .as_u64()
                    .filter(|s| (1..=MAX_SCAN_SECS).contains(s))
                    .ok_or_else(|| bad(format!("seconds must be 1..={MAX_SCAN_SECS}")))?,
                _ => return Err(bad("seconds must be an integer")),
            };
            if !bt.adapter().await?.powered {
                return Err(BtError::Backend(
                    "the adapter is powered off; bt_power on first".into(),
                ));
            }
            bt.discover(secs).await?;
            let mut found: Vec<Device> = bt
                .devices()
                .await?
                .into_iter()
                .filter(|d| !d.paired)
                .collect();
            found.sort_by_key(|d| std::cmp::Reverse(d.rssi.unwrap_or(i16::MIN)));
            Ok(json!({ "devices": found, "seconds": secs }))
        }
        "bt_connect" | "bt_disconnect" | "bt_pair" | "bt_forget" => {
            let devices = bt.devices().await?;
            let d = find(&devices, target(&p)?)?.clone();
            match action {
                "bt_connect" => {
                    if !d.connected {
                        bt.connect(&d).await?;
                    }
                }
                "bt_disconnect" => {
                    if d.connected {
                        bt.disconnect(&d).await?;
                    }
                }
                "bt_pair" => bt.pair(&d).await?,
                _ => {
                    bt.remove(&d).await?;
                    return Ok(json!({ "forgotten": true, "address": d.address, "name": d.name }));
                }
            }
            Ok(json!({ "ok": true, "device": refreshed(bt, &d.address, settle).await? }))
        }
        "bt_power" => {
            let a = bt.adapter().await?;
            let on = match p["state"].as_str() {
                Some("on") => true,
                Some("off") => false,
                Some("toggle") | None => !a.powered,
                Some(o) => return Err(bad(format!("state must be on, off or toggle, got '{o}'"))),
            };
            if on != a.powered {
                bt.set_powered(on).await?;
            }
            Ok(json!({ "powered": on }))
        }
        other => Err(bad(format!("unknown action: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bluetooth::model::Adapter;
    use async_trait::async_trait;
    use std::sync::Mutex;

    struct Fake {
        powered: Mutex<bool>,
        devices: Mutex<Vec<Device>>,
        calls: Mutex<Vec<String>>,
    }

    fn dev(addr: &str, name: &str, paired: bool, connected: bool, rssi: Option<i16>) -> Device {
        Device {
            address: addr.into(),
            name: name.into(),
            kind: Some("audio-headset".into()),
            paired,
            trusted: paired,
            connected,
            battery: connected.then_some(80),
            rssi,
            path: format!("/org/bluez/hci0/dev_{}", addr.replace(':', "_")),
        }
    }

    fn fake() -> Fake {
        Fake {
            powered: Mutex::new(true),
            devices: Mutex::new(vec![
                dev("AA:00:00:00:00:01", "Headphones", true, true, None),
                dev("AA:00:00:00:00:02", "Keyboard", true, false, None),
                dev("AA:00:00:00:00:03", "Speaker", false, false, Some(-70)),
                dev("AA:00:00:00:00:04", "Phone", false, false, Some(-40)),
            ]),
            calls: Mutex::new(Vec::new()),
        }
    }

    impl Fake {
        fn set(&self, addr: &str, f: impl Fn(&mut Device)) {
            if let Some(d) = self
                .devices
                .lock()
                .unwrap()
                .iter_mut()
                .find(|d| d.address == addr)
            {
                f(d)
            }
        }
    }

    #[async_trait]
    impl Bt for Fake {
        async fn adapter(&self) -> Result<Adapter, BtError> {
            Ok(Adapter {
                name: "laptop".into(),
                address: "00:11:22:33:44:55".into(),
                powered: *self.powered.lock().unwrap(),
                discovering: false,
            })
        }
        async fn devices(&self) -> Result<Vec<Device>, BtError> {
            Ok(self.devices.lock().unwrap().clone())
        }
        async fn discover(&self, secs: u64) -> Result<(), BtError> {
            self.calls.lock().unwrap().push(format!("discover {secs}"));
            Ok(())
        }
        async fn set_powered(&self, on: bool) -> Result<(), BtError> {
            self.calls.lock().unwrap().push(format!("power {on}"));
            *self.powered.lock().unwrap() = on;
            Ok(())
        }
        async fn connect(&self, d: &Device) -> Result<(), BtError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("connect {}", d.address));
            self.set(&d.address, |d| d.connected = true);
            Ok(())
        }
        async fn disconnect(&self, d: &Device) -> Result<(), BtError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("disconnect {}", d.address));
            self.set(&d.address, |d| d.connected = false);
            Ok(())
        }
        async fn pair(&self, d: &Device) -> Result<(), BtError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("pair {}", d.address));
            self.set(&d.address, |d| {
                d.paired = true;
                d.trusted = true
            });
            Ok(())
        }
        async fn remove(&self, d: &Device) -> Result<(), BtError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("remove {}", d.address));
            self.devices
                .lock()
                .unwrap()
                .retain(|x| x.address != d.address);
            Ok(())
        }
    }

    async fn call(f: &Fake, a: &str, p: Value) -> Result<Value, BtError> {
        handle(f, a, p.to_string().as_bytes(), Duration::ZERO).await
    }

    #[tokio::test]
    async fn status_and_device_filters() {
        let f = fake();
        let s = call(&f, "bt_status", json!({})).await.unwrap();
        assert_eq!(s["paired"], 2);
        assert_eq!(s["connected"][0]["name"], "Headphones");
        assert_eq!(
            call(&f, "bt_devices", json!({})).await.unwrap()["devices"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let c = call(&f, "bt_devices", json!({"connected_only": true}))
            .await
            .unwrap();
        assert_eq!(c["devices"][0]["battery"], 80);
        assert!(c["devices"][0].get("path").is_none());
        assert_eq!(
            call(&f, "bt_devices", json!({"paired_only": false}))
                .await
                .unwrap()["devices"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
    }

    #[tokio::test]
    async fn scan_lists_unpaired_strongest_first_and_needs_power() {
        let f = fake();
        let r = call(&f, "bt_scan", json!({"seconds": 3})).await.unwrap();
        let names: Vec<&str> = r["devices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Phone", "Speaker"]);
        assert_eq!(f.calls.lock().unwrap()[0], "discover 3");
        assert!(call(&f, "bt_scan", json!({"seconds": 99})).await.is_err());
        *f.powered.lock().unwrap() = false;
        assert!(call(&f, "bt_scan", json!({}))
            .await
            .unwrap_err()
            .to_string()
            .contains("powered off"));
    }

    #[tokio::test]
    async fn connect_pair_forget_by_name_or_address() {
        let f = fake();
        let r = call(&f, "bt_connect", json!({"device": "keyboard"}))
            .await
            .unwrap();
        assert_eq!(r["device"]["connected"], true);
        call(&f, "bt_connect", json!({"device": "Headphones"}))
            .await
            .unwrap();
        assert_eq!(
            f.calls.lock().unwrap().len(),
            1,
            "already connected: no call"
        );
        let r = call(&f, "bt_pair", json!({"device": "aa:00:00:00:00:03"}))
            .await
            .unwrap();
        assert_eq!(r["device"]["paired"], true);
        let r = call(&f, "bt_forget", json!({"device": "Speaker"}))
            .await
            .unwrap();
        assert_eq!(r["forgotten"], true);
        assert!(matches!(
            call(&f, "bt_forget", json!({"device": "Speaker"})).await,
            Err(BtError::NotFound(_))
        ));
        assert!(matches!(
            call(&f, "bt_connect", json!({})).await,
            Err(BtError::BadParams(_))
        ));
    }

    #[tokio::test]
    async fn power_toggles_and_is_idempotent() {
        let f = fake();
        assert_eq!(
            call(&f, "bt_power", json!({"state": "on"})).await.unwrap()["powered"],
            true
        );
        assert!(f.calls.lock().unwrap().is_empty());
        assert_eq!(
            call(&f, "bt_power", json!({})).await.unwrap()["powered"],
            false
        );
        assert!(call(&f, "bt_power", json!({"state": "maybe"}))
            .await
            .is_err());
    }
}
