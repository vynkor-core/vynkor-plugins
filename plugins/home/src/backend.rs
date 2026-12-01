//! Per-transport command and state translation.
//!
//! - ESPHome `web_server` REST: `GET /<domain>/<id>` for state,
//!   `POST /<domain>/<id>/<verb>` to act (Wi-Fi, direct).
//! - Tasmota: `GET /cm?cmnd=Power<n> <On|Off|Toggle>` / `Dimmer <pct>`
//!   (Wi-Fi, direct; web password from the vault).
//! - VDP firmware: `mqtt_device_command` `set_pin`/`toggle_pin`/`get_pin`/
//!   `set_pwm` — still subject to `mqtt`'s own command allowlist.
//! - Zigbee2MQTT: `mqtt_publish` to `<base>/<friendly_name>/set` or `/get`,
//!   then the device's report on `<base>/<friendly_name>`: taken from the
//!   `plugin.mqtt.message` event, with `mqtt_last_message` polled as a
//!   fallback (events dropped by mqtt's rate limit, or no events at all).

use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::kernel::Kernel;
use crate::lan::{self, AddrPolicy};
use crate::registry::{Device, Kind};

const MQTT_TIMEOUT_MS: u32 = 8_000;
/// How long a Zigbee device gets to report its state after a get/set.
const Z2M_WAIT: Duration = Duration::from_secs(3);
/// Poll interval without events, and the slower fallback poll with them.
const Z2M_POLL: Duration = Duration::from_millis(150);
const Z2M_POLL_WITH_EVENTS: Duration = Duration::from_millis(600);
const MQTT_MESSAGE_EVENT: &str = "plugin.mqtt.message";
const SECRET_TIMEOUT_MS: u32 = 5_000;
/// ESP8266 PWM full scale (VDP firmware `set_pwm`).
const VDP_PWM_MAX: u32 = 1023;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    On,
    Off,
    Toggle,
    Open,
    Close,
    Stop,
    Lock,
    Unlock,
    Press,
}

impl Command {
    pub const ALL: [&'static str; 9] = [
        "on", "off", "toggle", "open", "close", "stop", "lock", "unlock", "press",
    ];

    pub fn parse(s: &str) -> Result<Self, String> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "on" => Self::On,
            "off" => Self::Off,
            "toggle" => Self::Toggle,
            "open" => Self::Open,
            "close" => Self::Close,
            "stop" => Self::Stop,
            "lock" => Self::Lock,
            "unlock" => Self::Unlock,
            "press" => Self::Press,
            other => {
                return Err(format!(
                    "ERR_HOME_BAD_PARAMS: command '{other}' is not one of {}",
                    Self::ALL.join(", ")
                ))
            }
        })
    }

    fn as_str(self) -> &'static str {
        Self::ALL[self as usize]
    }
}

/// What the caller asked for, already range-checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetRequest {
    pub command: Command,
    /// 0..=100; only with `on` on a dimmable device.
    pub brightness: Option<u8>,
}

/// Commands each device accepts.
pub fn supported(dev: &Device) -> Vec<Command> {
    use Command::*;
    match &dev.kind {
        Kind::Esphome { domain, .. } => match domain.as_str() {
            "switch" | "light" | "fan" => vec![On, Off, Toggle],
            "cover" => vec![Open, Close, Stop],
            "lock" => vec![Lock, Unlock],
            "button" => vec![Press],
            _ => vec![],
        },
        _ => vec![On, Off, Toggle],
    }
}

pub fn dimmable(dev: &Device) -> bool {
    match &dev.kind {
        Kind::Esphome { domain, .. } => domain == "light",
        _ => dev.dimmable,
    }
}

/// Reject a command the device can't take before touching the network.
pub fn check(dev: &Device, req: &SetRequest) -> Result<(), String> {
    let ok = supported(dev);
    if !ok.contains(&req.command) {
        return Err(format!(
            "ERR_HOME_UNSUPPORTED: {} ({}) takes {}",
            dev.id,
            dev.kind.name(),
            if ok.is_empty() {
                "no commands (read-only)".to_string()
            } else {
                ok.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(", ")
            }
        ));
    }
    if req.brightness.is_some() && (req.command != Command::On || !dimmable(dev)) {
        return Err(format!(
            "ERR_HOME_UNSUPPORTED: brightness needs command 'on' on a dimmable device; {} is {}",
            dev.id,
            if dimmable(dev) {
                "dimmable"
            } else {
                "not dimmable"
            }
        ));
    }
    Ok(())
}

pub struct Backends<'a> {
    pub kernel: &'a dyn Kernel,
    pub policy: AddrPolicy,
    pub timeout: Duration,
}

impl Backends<'_> {
    pub async fn state(&self, dev: &Device) -> Result<Value, String> {
        match &dev.kind {
            Kind::Esphome {
                host,
                port,
                domain,
                object_id,
            } => {
                let path = format!("/{domain}/{}", lan::encode(object_id));
                let r = self.http("GET", host, *port, &path).await?;
                Ok(esphome_state(domain, &r))
            }
            Kind::Tasmota { relay, .. } => {
                let mut out = self.tasmota(dev, &format!("Power{relay}")).await?;
                if dev.dimmable {
                    let d = self.tasmota(dev, "Dimmer").await?;
                    if let Some(b) = d.get("brightness") {
                        out["brightness"] = b.clone();
                    }
                }
                Ok(out)
            }
            Kind::Vdp { device_id, pin } => {
                let data = self
                    .vdp(device_id, "get_pin", json!({ "name": pin }))
                    .await?;
                Ok(vdp_state(dev, &data))
            }
            Kind::Zigbee2mqtt {
                base_topic,
                friendly_name,
            } => {
                self.z2m_exchange(base_topic, friendly_name, "get", json!({ "state": "" }))
                    .await??
                    .map(|v| z2m_state(&v))
                    .ok_or_else(|| {
                        format!("ERR_HOME_UNREACHABLE: {friendly_name} did not answer zigbee2mqtt /get within 3 s")
                    })
            }
        }
    }

    pub async fn set(&self, dev: &Device, req: SetRequest) -> Result<Value, String> {
        check(dev, &req)?;
        match &dev.kind {
            Kind::Esphome {
                host,
                port,
                domain,
                object_id,
            } => {
                let verb = match req.command {
                    Command::On => "turn_on",
                    Command::Off => "turn_off",
                    Command::Toggle => "toggle",
                    Command::Open => "open",
                    Command::Close => "close",
                    Command::Stop => "stop",
                    Command::Lock => "lock",
                    Command::Unlock => "unlock",
                    Command::Press => "press",
                };
                let mut path = format!("/{domain}/{}/{verb}", lan::encode(object_id));
                if let Some(b) = req.brightness {
                    path.push_str(&format!("?brightness={}", pct_to(b, 255)));
                }
                self.http("POST", host, *port, &path).await?;
                if domain == "button" {
                    return Ok(json!({ "state": "pressed" }));
                }
                self.state(dev).await
            }
            Kind::Tasmota { relay, .. } => {
                if let Some(b) = req.brightness {
                    // Dimmer also switches the channel on.
                    let mut out = self.tasmota(dev, &format!("Dimmer {b}")).await?;
                    if out["state"].is_null() {
                        out["state"] = json!("on");
                    }
                    return Ok(out);
                }
                let verb = match req.command {
                    Command::On => "On",
                    Command::Off => "Off",
                    _ => "Toggle",
                };
                self.tasmota(dev, &format!("Power{relay} {verb}")).await
            }
            Kind::Vdp { device_id, pin } => {
                let data = match (req.command, req.brightness) {
                    (Command::On, Some(b)) => {
                        let v = pct_to(b, VDP_PWM_MAX);
                        self.vdp(device_id, "set_pwm", json!({ "name": pin, "value": v }))
                            .await?
                    }
                    (Command::Toggle, _) => {
                        self.vdp(device_id, "toggle_pin", json!({ "name": pin }))
                            .await?
                    }
                    (c, _) => {
                        let v = u32::from(c == Command::On);
                        self.vdp(device_id, "set_pin", json!({ "name": pin, "value": v }))
                            .await?
                    }
                };
                Ok(vdp_state(dev, &data))
            }
            Kind::Zigbee2mqtt {
                base_topic,
                friendly_name,
            } => {
                let mut payload = json!({
                    "state": match req.command { Command::On => "ON", Command::Off => "OFF", _ => "TOGGLE" }
                });
                if let Some(b) = req.brightness {
                    payload["brightness"] = json!(pct_to(b, 254));
                }
                match self
                    .z2m_exchange(base_topic, friendly_name, "set", payload.clone())
                    .await?
                {
                    Ok(Some(v)) => {
                        let mut out = z2m_state(&v);
                        out["sent"] = payload;
                        Ok(out)
                    }
                    Ok(None) => Ok(json!({
                        "state": null,
                        "sent": payload,
                        "note": "sent to zigbee2mqtt; no state report within 3 s",
                    })),
                    // The command went out; only the read-back failed.
                    Err(e) => Ok(json!({ "state": null, "sent": payload, "note": e })),
                }
            }
        }
    }

    /// Publish `<base>/<name>/<suffix>` and wait for the device's state
    /// report on `<base>/<name>` newer than the publish. `Ok(None)` when
    /// none arrives in time.
    async fn z2m_exchange(
        &self,
        base: &str,
        name: &str,
        suffix: &str,
        payload: Value,
    ) -> Result<Result<Option<Value>, String>, String> {
        let state_topic = format!("{base}/{name}");
        // stream: true — the report then also arrives as an event, and a
        // stream another plugin set up on this topic is not silenced.
        self.kernel
            .call(
                "mqtt_subscribe",
                json!({ "topic": state_topic, "qos": 0, "stream": true }),
                MQTT_TIMEOUT_MS,
            )
            .await
            .map_err(mqtt_err)?;
        // Listen before publishing so a fast report is not missed.
        let mut events = self.kernel.events();
        let since = unix_millis().saturating_sub(1);
        let r = self
            .kernel
            .call(
                "mqtt_publish",
                json!({
                    "topic": format!("{state_topic}/{suffix}"),
                    "payload": payload.to_string(),
                    "qos": 1,
                }),
                MQTT_TIMEOUT_MS,
            )
            .await
            .map_err(mqtt_err)?;
        if r["published"] != true {
            return Err(format!(
                "ERR_HOME_DEVICE: mqtt_publish did not publish: {r}"
            ));
        }
        let deadline = tokio::time::Instant::now() + Z2M_WAIT;
        let poll = if events.is_some() {
            Z2M_POLL_WITH_EVENTS
        } else {
            Z2M_POLL
        };
        loop {
            // Drain what already arrived, then the cache.
            if let Some(rx) = events.as_mut() {
                while let Ok(e) = rx.try_recv() {
                    if let Some(v) = report(&e, &state_topic) {
                        return Ok(Ok(Some(v)));
                    }
                }
            }
            let m = match self
                .kernel
                .call(
                    "mqtt_last_message",
                    json!({ "topic": state_topic, "newer_than_ms": since }),
                    MQTT_TIMEOUT_MS,
                )
                .await
            {
                Ok(m) => m,
                Err(e) => {
                    return Ok(Err(format!(
                    "ERR_HOME_MQTT: reading state back needs mqtt 0.2.0+ (mqtt_last_message): {e}"
                )))
                }
            };
            if m["found"] == true {
                if let Some(v) = utf8_json(&m) {
                    return Ok(Ok(Some(v)));
                }
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(Ok(None));
            }
            let wake = (now + poll).min(deadline);
            match events.as_mut() {
                Some(rx) => {
                    let until = tokio::time::sleep_until(wake);
                    tokio::pin!(until);
                    loop {
                        tokio::select! {
                            _ = &mut until => break,
                            e = rx.recv() => match e {
                                Ok(e) => if let Some(v) = report(&e, &state_topic) {
                                    return Ok(Ok(Some(v)));
                                },
                                // Fell behind: the next poll covers it.
                                Err(broadcast::error::RecvError::Lagged(_)) => {}
                                Err(broadcast::error::RecvError::Closed) => {
                                    events = None;
                                    break;
                                }
                            },
                        }
                    }
                }
                None => tokio::time::sleep_until(wake).await,
            }
        }
    }

    async fn http(
        &self,
        method: &str,
        host: &str,
        port: u16,
        path: &str,
    ) -> Result<lan::HttpResponse, String> {
        let r = lan::request(method, host, port, path, self.timeout, self.policy)
            .await
            .map_err(|e| format!("ERR_HOME_UNREACHABLE: {e}"))?;
        match r.status {
            200..=299 => Ok(r),
            401 | 403 => Err(format!("ERR_HOME_AUTH: {host} answered {}", r.status)),
            404 => Err(format!(
                "ERR_HOME_DEVICE: {host} has no {path} (check the entity)"
            )),
            s => Err(format!(
                "ERR_HOME_DEVICE: {host} answered {s}: {}",
                clip(&r.body)
            )),
        }
    }

    /// One Tasmota console command; returns normalized `state`/`brightness`.
    async fn tasmota(&self, dev: &Device, cmnd: &str) -> Result<Value, String> {
        let Kind::Tasmota {
            host,
            port,
            relay,
            user,
            password_secret,
        } = &dev.kind
        else {
            unreachable!("tasmota() on a non-tasmota device");
        };
        let mut path = format!("/cm?cmnd={}", lan::encode(cmnd));
        if let Some(name) = password_secret {
            let pw = self.secret(name).await?;
            path.push_str(&format!(
                "&user={}&password={}",
                lan::encode(user),
                lan::encode(&pw)
            ));
        }
        let r = self.http("GET", host, *port, &path).await?;
        let v: Value = serde_json::from_str(&r.body)
            .map_err(|_| format!("ERR_HOME_DEVICE: {host} sent non-JSON: {}", clip(&r.body)))?;
        if v.get("WARNING").is_some() {
            return Err(format!(
                "ERR_HOME_AUTH: {host} wants a web password (set password_secret): {}",
                v["WARNING"]
            ));
        }
        if v.get("Command").and_then(Value::as_str) == Some("Unknown") {
            return Err(format!("ERR_HOME_DEVICE: {host} rejected '{cmnd}'"));
        }
        let power = v
            .get(format!("POWER{relay}"))
            .or_else(|| (*relay == 1).then(|| v.get("POWER")).flatten())
            .and_then(Value::as_str)
            .map(|s| s.to_ascii_lowercase());
        let mut out = json!({ "state": power });
        if let Some(d) = v.get("Dimmer").and_then(Value::as_u64) {
            out["brightness"] = json!(d);
        }
        Ok(out)
    }

    async fn vdp(&self, device_id: &str, command: &str, params: Value) -> Result<Value, String> {
        let r = self
            .kernel
            .call(
                "mqtt_device_command",
                json!({ "device_id": device_id, "command": command, "params": params, "timeout_ms": 5000 }),
                MQTT_TIMEOUT_MS,
            )
            .await
            .map_err(mqtt_err)?;
        if r["success"] != true {
            return Err(format!(
                "ERR_HOME_DEVICE: {device_id} {command}: {}",
                r["error_message"].as_str().unwrap_or("failed")
            ));
        }
        Ok(r["data"].clone())
    }

    async fn secret(&self, name: &str) -> Result<String, String> {
        let r = self
            .kernel
            .call("secret_get", json!({ "name": name }), SECRET_TIMEOUT_MS)
            .await
            .map_err(|e| format!("ERR_HOME_AUTH: secret_get {name}: {e}"))?;
        match r["value"].as_str() {
            Some(v) if r["found"] == true && !v.is_empty() => Ok(v.to_string()),
            _ => Err(format!("ERR_HOME_AUTH: vault has no {name}")),
        }
    }
}

fn mqtt_err(e: String) -> String {
    format!("ERR_HOME_MQTT: {e} (is the mqtt plugin running and connected?)")
}

fn pct_to(pct: u8, max: u32) -> u32 {
    (u32::from(pct.min(100)) * max + 50) / 100
}

fn to_pct(v: f64, max: f64) -> u64 {
    ((v / max) * 100.0).round().clamp(0.0, 100.0) as u64
}

fn clip(s: &str) -> String {
    s.chars().take(160).collect()
}

fn esphome_state(domain: &str, r: &lan::HttpResponse) -> Value {
    let v: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
    let state = v["state"].as_str().map(|s| s.to_ascii_lowercase());
    let mut out = json!({ "state": state });
    match domain {
        "light" => {
            if let Some(b) = v["brightness"].as_f64() {
                out["brightness"] = json!(to_pct(b, 255.0));
            }
        }
        "sensor" => {
            out["value"] = v["value"].clone();
            out["display"] = v["state"].clone();
            out["state"] = Value::Null;
        }
        "cover" => {
            if let Some(p) = v["value"].as_f64().or(v["position"].as_f64()) {
                out["position"] = json!(to_pct(p, 1.0));
            }
        }
        _ => {}
    }
    out
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Zigbee2MQTT state JSON → `{state, brightness?}` (plus sensor-ish
/// fields some devices report, kept under `attributes`).
/// A `{payload, encoding: "utf8"}` message whose payload is JSON.
fn utf8_json(m: &Value) -> Option<Value> {
    m["payload"]
        .as_str()
        .filter(|_| m["encoding"] == "utf8")
        .and_then(|p| serde_json::from_str::<Value>(p).ok())
}

/// The device report in an mqtt `message` event for exactly `topic`.
fn report(e: &crate::kernel::Event, topic: &str) -> Option<Value> {
    (e.event_type == MQTT_MESSAGE_EVENT && e.payload["topic"] == topic)
        .then(|| utf8_json(&e.payload))
        .flatten()
}

fn z2m_state(v: &Value) -> Value {
    let mut out = json!({ "state": v["state"].as_str().map(|s| s.to_ascii_lowercase()) });
    if let Some(b) = v["brightness"].as_f64() {
        out["brightness"] = json!(to_pct(b, 254.0));
    }
    let attrs: serde_json::Map<String, Value> = v
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(k, _)| !matches!(k.as_str(), "state" | "brightness"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    if !attrs.is_empty() {
        out["attributes"] = Value::Object(attrs);
    }
    out
}

fn vdp_state(dev: &Device, data: &Value) -> Value {
    let raw = data["value"].as_f64().unwrap_or(0.0);
    let mut out = json!({ "state": if raw > 0.0 { "on" } else { "off" }, "raw": data["value"] });
    if dev.dimmable && raw > 1.0 {
        out["brightness"] = json!(to_pct(raw, f64::from(VDP_PWM_MAX)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::fake::FakeKernel;
    use crate::lan::test_server::{json as resp, loopback_ok, serve};
    use crate::registry::Registry;

    fn dev(entry: &str) -> Device {
        Registry::parse(&format!(r#"{{"devices":[{entry}]}}"#))
            .unwrap()
            .devices
            .remove(0)
    }

    fn with_port(mut d: Device, p: u16) -> Device {
        match &mut d.kind {
            Kind::Esphome { host, port, .. } | Kind::Tasmota { host, port, .. } => {
                *host = "127.0.0.1".into();
                *port = p;
            }
            _ => {}
        }
        d
    }

    fn be(k: &FakeKernel) -> Backends<'_> {
        Backends {
            kernel: k,
            policy: loopback_ok,
            timeout: Duration::from_secs(2),
        }
    }

    const ON: SetRequest = SetRequest {
        command: Command::On,
        brightness: None,
    };

    #[test]
    fn command_checks() {
        let light = dev(r#"{"id":"l","kind":"esphome","host":"10.0.0.2","entity":"light/k"}"#);
        let sensor = dev(r#"{"id":"s","kind":"esphome","host":"10.0.0.2","entity":"sensor/t"}"#);
        let cover = dev(r#"{"id":"c","kind":"esphome","host":"10.0.0.2","entity":"cover/g"}"#);
        let plug = dev(r#"{"id":"p","kind":"tasmota","host":"10.0.0.3"}"#);
        let dim = |c| SetRequest {
            command: c,
            brightness: Some(40),
        };
        assert!(check(&light, &dim(Command::On)).is_ok());
        assert!(check(&light, &dim(Command::Toggle))
            .unwrap_err()
            .contains("brightness"));
        assert!(check(&sensor, &ON).unwrap_err().contains("read-only"));
        assert!(check(&cover, &ON)
            .unwrap_err()
            .contains("open, close, stop"));
        assert!(check(&plug, &dim(Command::On))
            .unwrap_err()
            .contains("not dimmable"));
        assert_eq!(Command::parse(" Unlock ").unwrap(), Command::Unlock);
        assert!(Command::parse("explode").is_err());
        assert_eq!(
            (pct_to(100, 255), pct_to(50, 255), pct_to(0, 254)),
            (255, 128, 0)
        );
    }

    #[tokio::test]
    async fn esphome_light_on_with_brightness_then_reads_state() {
        let (port, seen) = serve(vec![
            resp(200, ""),
            resp(200, r#"{"id":"light-k","state":"ON","brightness":102}"#),
        ])
        .await;
        let d = with_port(
            dev(r#"{"id":"l","kind":"esphome","host":"10.0.0.2","entity":"light/k"}"#),
            port,
        );
        let k = FakeKernel::default();
        let out = be(&k)
            .set(
                &d,
                SetRequest {
                    command: Command::On,
                    brightness: Some(40),
                },
            )
            .await
            .unwrap();
        assert_eq!(out, json!({"state": "on", "brightness": 40}));
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "POST /light/k/turn_on?brightness=102 HTTP/1.1",
                "GET /light/k HTTP/1.1"
            ]
        );
    }

    #[tokio::test]
    async fn esphome_sensor_and_errors() {
        let (port, _) = serve(vec![
            resp(200, r#"{"id":"sensor-t","value":21.5,"state":"21.5 °C"}"#),
            resp(404, ""),
        ])
        .await;
        let d = with_port(
            dev(r#"{"id":"s","kind":"esphome","host":"10.0.0.2","entity":"sensor/t"}"#),
            port,
        );
        let k = FakeKernel::default();
        let out = be(&k).state(&d).await.unwrap();
        assert_eq!(
            out,
            json!({"state": null, "value": 21.5, "display": "21.5 °C"})
        );
        let e = be(&k).state(&d).await.unwrap_err();
        assert!(
            e.starts_with("ERR_HOME_DEVICE") && e.contains("check the entity"),
            "{e}"
        );
    }

    #[tokio::test]
    async fn tasmota_power_dimmer_and_password() {
        let (port, seen) = serve(vec![
            resp(200, r#"{"POWER2":"ON"}"#),
            resp(200, r#"{"POWER":"ON","Dimmer":30}"#),
            resp(
                200,
                r#"{"WARNING":"Need user=<username>&password=<password>"}"#,
            ),
        ])
        .await;
        let k = FakeKernel::default();
        k.reply("secret_get", Ok(json!({"found": true, "value": "p&w d"})));
        let relay2 = with_port(
            dev(
                r#"{"id":"p","kind":"tasmota","host":"10.0.0.3","relay":2,"password_secret":"HOME_PLUGIN_TASMOTA"}"#,
            ),
            port,
        );
        assert_eq!(be(&k).set(&relay2, ON).await.unwrap()["state"], "on");
        let dim = with_port(
            dev(r#"{"id":"d","kind":"tasmota","host":"10.0.0.3","dimmable":true}"#),
            port,
        );
        let out = be(&k)
            .set(
                &dim,
                SetRequest {
                    command: Command::On,
                    brightness: Some(30),
                },
            )
            .await
            .unwrap();
        assert_eq!(out, json!({"state": "on", "brightness": 30}));
        let e = be(&k).set(&dim, ON).await.unwrap_err();
        assert!(e.starts_with("ERR_HOME_AUTH"), "{e}");
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen[0],
            "GET /cm?cmnd=Power2%20On&user=admin&password=p%26w%20d HTTP/1.1"
        );
        assert_eq!(seen[1], "GET /cm?cmnd=Dimmer%2030 HTTP/1.1");
        assert_eq!(
            k.calls.lock().unwrap()[0].1,
            json!({"name": "HOME_PLUGIN_TASMOTA"})
        );
    }

    #[tokio::test]
    async fn tasmota_missing_vault_entry_never_hits_the_device() {
        let k = FakeKernel::default();
        k.reply("secret_get", Ok(json!({"found": false})));
        let d = dev(
            r#"{"id":"p","kind":"tasmota","host":"10.0.0.3","password_secret":"HOME_PLUGIN_X"}"#,
        );
        let e = be(&k).set(&d, ON).await.unwrap_err();
        assert_eq!(e, "ERR_HOME_AUTH: vault has no HOME_PLUGIN_X");
    }

    #[tokio::test]
    async fn vdp_goes_through_mqtt_device_command() {
        let k = FakeKernel::default();
        k.reply(
            "mqtt_device_command",
            Ok(json!({"success": true, "data": {"name": "led_d1", "value": 512}})),
        );
        let d = dev(
            r#"{"id":"v","kind":"vdp","device_id":"uesp12e-001","pin":"led_d1","dimmable":true}"#,
        );
        let out = be(&k)
            .set(
                &d,
                SetRequest {
                    command: Command::On,
                    brightness: Some(50),
                },
            )
            .await
            .unwrap();
        assert_eq!(out["state"], "on");
        assert_eq!(out["brightness"], 50);
        be(&k)
            .set(
                &d,
                SetRequest {
                    command: Command::Off,
                    brightness: None,
                },
            )
            .await
            .unwrap();
        {
            let calls = k.calls.lock().unwrap();
            assert_eq!(calls[0].1["command"], "set_pwm");
            assert_eq!(
                calls[0].1["params"],
                json!({"name": "led_d1", "value": 512})
            );
            assert_eq!(calls[1].1["command"], "set_pin");
            assert_eq!(calls[1].1["params"], json!({"name": "led_d1", "value": 0}));
        }
        k.reply(
            "mqtt_device_command",
            Ok(json!({"success": false, "error_message": "command not allowed"})),
        );
        let e = be(&k).set(&d, ON).await.unwrap_err();
        assert!(e.contains("command not allowed"), "{e}");
        k.reply(
            "mqtt_device_command",
            Err("no plugin handles mqtt_device_command".into()),
        );
        assert!(be(&k)
            .state(&d)
            .await
            .unwrap_err()
            .starts_with("ERR_HOME_MQTT"));
    }

    #[tokio::test]
    async fn zigbee2mqtt_set_and_get_read_the_state_back() {
        let k = FakeKernel::default();
        k.reply("mqtt_subscribe", Ok(json!({"subscribed": true})));
        k.reply("mqtt_publish", Ok(json!({"published": true})));
        k.reply(
            "mqtt_last_message",
            Ok(json!({"found": true, "encoding": "utf8",
                      "payload": r#"{"state":"ON","brightness":127,"linkquality":80}"#})),
        );
        let d =
            dev(r#"{"id":"z","kind":"zigbee2mqtt","friendly_name":"living/lamp","dimmable":true}"#);
        let out = be(&k)
            .set(
                &d,
                SetRequest {
                    command: Command::On,
                    brightness: Some(100),
                },
            )
            .await
            .unwrap();
        assert_eq!(out["state"], "on");
        assert_eq!(out["brightness"], 50);
        assert_eq!(out["attributes"], json!({"linkquality": 80}));
        assert_eq!(out["sent"], json!({"state": "ON", "brightness": 254}));
        let calls = k.calls.lock().unwrap().clone();
        assert_eq!(calls[0].0, "mqtt_subscribe");
        assert_eq!(
            calls[0].1,
            json!({"topic": "zigbee2mqtt/living/lamp", "qos": 0, "stream": true})
        );
        assert_eq!(calls[1].0, "mqtt_publish");
        assert_eq!(calls[1].1["topic"], "zigbee2mqtt/living/lamp/set");
        let since = calls[2].1["newer_than_ms"].as_u64().unwrap();
        assert!(since > 0);
        assert_eq!(calls[2].1["topic"], "zigbee2mqtt/living/lamp");

        let st = be(&k).state(&d).await.unwrap();
        assert_eq!(st["state"], "on");
        assert_eq!(
            k.calls.lock().unwrap()[4].1["topic"],
            "zigbee2mqtt/living/lamp/get"
        );
    }

    /// With events, the report is taken from `plugin.mqtt.message` — no
    /// last-message poll needed when it is already there; reports for
    /// other topics are ignored.
    #[tokio::test]
    async fn zigbee2mqtt_reads_the_report_from_the_event() {
        use crate::kernel::Event;
        let k = FakeKernel::with_bus();
        k.reply("mqtt_subscribe", Ok(json!({"subscribed": true})));
        k.reply("mqtt_publish", Ok(json!({"published": true})));
        k.reply("mqtt_last_message", Ok(json!({"found": false})));
        // Another device's report first, then ours — both right after publish.
        let bus = k.bus.clone().unwrap();
        k.emit_after(
            "mqtt_publish",
            Event {
                event_type: "plugin.mqtt.message".into(),
                payload: json!({"topic": "zigbee2mqtt/other", "encoding": "utf8",
                                "payload": r#"{"state":"OFF"}"#}),
            },
        );
        let d = dev(r#"{"id":"z","kind":"zigbee2mqtt","friendly_name":"lamp"}"#);
        let task = {
            let bus = bus.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = bus.send(std::sync::Arc::new(Event {
                    event_type: "plugin.mqtt.message".into(),
                    payload: json!({"topic": "zigbee2mqtt/lamp", "encoding": "utf8",
                                    "payload": r#"{"state":"ON"}"#}),
                }));
            })
        };
        let started = std::time::Instant::now();
        let st = be(&k).state(&d).await.unwrap();
        task.await.unwrap();
        assert_eq!(st["state"], "on");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );
        let polls = k
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0 == "mqtt_last_message")
            .count();
        assert_eq!(polls, 1, "one cache check, then the event");
    }

    #[tokio::test(start_paused = true)]
    async fn zigbee2mqtt_silence_is_a_note_on_set_and_an_error_on_get() {
        let k = FakeKernel::default();
        k.reply("mqtt_subscribe", Ok(json!({"subscribed": true})));
        k.reply("mqtt_publish", Ok(json!({"published": true})));
        k.reply("mqtt_last_message", Ok(json!({"found": false})));
        let d = dev(r#"{"id":"z","kind":"zigbee2mqtt","friendly_name":"lamp"}"#);
        let out = be(&k).set(&d, ON).await.unwrap();
        assert!(out["state"].is_null());
        assert!(out["note"].as_str().unwrap().contains("no state report"));
        let e = be(&k).state(&d).await.unwrap_err();
        assert!(e.starts_with("ERR_HOME_UNREACHABLE"), "{e}");
        k.reply(
            "mqtt_subscribe",
            Err("no plugin handles mqtt_subscribe".into()),
        );
        assert!(be(&k)
            .state(&d)
            .await
            .unwrap_err()
            .starts_with("ERR_HOME_MQTT"));
    }
}
