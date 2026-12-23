//! Per-transport command and state translation.
//!
//! - ESPHome `web_server` REST: `GET /<domain>/<id>` for state,
//!   `POST /<domain>/<id>/<verb>` to act (Wi-Fi, direct).
//! - Tasmota: `GET /cm?cmnd=Power<n> <On|Off|Toggle>` / `Dimmer <pct>`
//!   (Wi-Fi, direct; web password from the vault).
//! - VDP firmware: typed property reads and allowlisted writes via MQTT.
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

pub(crate) const MQTT_TIMEOUT_MS: u32 = 8_000;
/// How long a Zigbee device gets to report its state after a get/set.
const Z2M_WAIT: Duration = Duration::from_secs(3);
/// Poll interval without events, and the slower fallback poll with them.
const Z2M_POLL: Duration = Duration::from_millis(150);
const Z2M_POLL_WITH_EVENTS: Duration = Duration::from_millis(600);
const MQTT_MESSAGE_EVENT: &str = "plugin.mqtt.message";
const SECRET_TIMEOUT_MS: u32 = 5_000;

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
    SetSpeed,
    SetMode,
    SetPosition,
}

impl Command {
    pub const ALL: [&'static str; 12] = [
        "on",
        "off",
        "toggle",
        "open",
        "close",
        "stop",
        "lock",
        "unlock",
        "press",
        "set_speed",
        "set_mode",
        "set_position",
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
            "set_speed" => Self::SetSpeed,
            "set_mode" => Self::SetMode,
            "set_position" => Self::SetPosition,
            other => {
                return Err(format!(
                    "ERR_HOME_BAD_PARAMS: command '{other}' is not one of {}",
                    Self::ALL.join(", ")
                ))
            }
        })
    }

    pub(crate) fn profile_slot(self) -> Option<&'static str> {
        match self {
            Self::SetSpeed => Some("speed"),
            Self::SetMode => Some("mode"),
            Self::SetPosition => Some("target_position"),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        Self::ALL[self as usize]
    }
}

/// What the caller asked for, already range-checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetRequest {
    pub command: Command,
    /// 0..=100; only with `on` on a dimmable device.
    pub brightness: Option<u8>,
    pub setting: Option<ProfileValue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileValue {
    Percent(u8),
    Manual,
    Auto,
}

impl ProfileValue {
    pub(crate) fn parse(command: Command, value: &Value) -> Result<Option<Self>, String> {
        let setting = match command {
            Command::SetSpeed | Command::SetPosition => {
                let percent = value
                    .as_u64()
                    .filter(|value| *value <= 100)
                    .ok_or("ERR_HOME_BAD_PARAMS: value must be an integer from 0 to 100")?;
                Self::Percent(percent as u8)
            }
            Command::SetMode => match value.as_str() {
                Some("manual") => Self::Manual,
                Some("auto") => Self::Auto,
                _ => return Err("ERR_HOME_BAD_PARAMS: value must be manual or auto".into()),
            },
            _ if value.is_null() => return Ok(None),
            _ => return Err("ERR_HOME_BAD_PARAMS: this command does not take value".into()),
        };
        Ok(Some(setting))
    }

    fn json(self) -> Value {
        match self {
            Self::Percent(value) => json!(value),
            Self::Manual => json!("manual"),
            Self::Auto => json!("auto"),
        }
    }
}

/// Commands each device accepts.
pub fn supported(dev: &Device) -> Vec<Command> {
    use Command::*;
    if matches!(dev.kind, Kind::Vdp { .. })
        && dev.vdp_profile.is_none()
        && !matches!(dev.device_type.as_str(), "switch" | "light" | "fan")
    {
        return vec![];
    }
    match dev.vdp_profile.as_ref().map(|profile| profile.id.as_str()) {
        Some("vdp.fan.1") => return vec![On, Off, Toggle, SetSpeed, SetMode],
        Some("vdp.cover.1") => return vec![Open, Close, Stop, SetPosition],
        _ => {}
    }
    match dev.device_type.as_str() {
        "switch" | "light" | "fan" => vec![On, Off, Toggle],
        "cover" => vec![Open, Close, Stop],
        "lock" => vec![Lock, Unlock],
        "button" => vec![Press],
        _ => vec![],
    }
}

pub fn dimmable(dev: &Device) -> bool {
    match &dev.kind {
        Kind::Esphome { domain, .. } => domain == "light",
        _ => !dev.read_only() && dev.dimmable,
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
    if req.command.profile_slot().is_some() != req.setting.is_some() {
        return Err("ERR_HOME_BAD_PARAMS: a profile setting requires a value".into());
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
            Kind::Vdp {
                device_id,
                property,
            } => {
                if let Some(profile) = &dev.vdp_profile {
                    let capabilities = self.check_vdp_profile(device_id, profile).await?;
                    let value = self.vdp_get(device_id, property).await?;
                    let mut state = vdp_state(dev, &value, None);
                    for slot in profile.extra_members() {
                        let member = profile.member(slot);
                        if advertises_property(&capabilities, &member) {
                            state[*slot] = self.vdp_get(device_id, &member).await?;
                        }
                    }
                    if matches!(dev.device_type.as_str(), "switch" | "light" | "fan") {
                        state["atomic_toggle"] =
                            json!(advertises_command(&capabilities, "toggle_property"));
                    }
                    return Ok(state);
                }
                let scale = if dimmable(dev) {
                    let descriptor = self.vdp_property_descriptor(device_id, property).await?;
                    Some(vdp_scale(&descriptor)?)
                } else {
                    None
                };
                let value = self.vdp_get(device_id, property).await?;
                Ok(vdp_state(dev, &value, scale))
            }
            Kind::Zigbee2mqtt {
                base_topic,
                friendly_name,
            } => {
                let property = dev.state_property.as_deref().unwrap_or("state");
                let result = self.z2m_exchange(base_topic, friendly_name, "get", json!({ (property): "" }))
                    .await??
                    .map(|v| z2m_state(dev, &v))
                    .ok_or_else(|| {
                        format!("ERR_HOME_UNREACHABLE: {friendly_name} did not answer zigbee2mqtt /get within 3 s")
                    })?;
                if dev.read_only() && result["value"].is_null() {
                    return Err("ERR_HOME_DEVICE: sensor has no reading yet".into());
                }
                Ok(result)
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
                    _ => {
                        return Err(
                            "ERR_HOME_UNSUPPORTED: this command requires a VDP profile".into()
                        )
                    }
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
            Kind::Vdp {
                device_id,
                property,
            } => {
                if let Some(profile) = &dev.vdp_profile {
                    let capabilities = self.check_vdp_profile(device_id, profile).await?;
                    if let (Some(slot), Some(setting)) = (req.command.profile_slot(), req.setting) {
                        let member = profile.member(slot);
                        if !advertises_property(&capabilities, &member) {
                            return Err(format!(
                                "ERR_HOME_UNSUPPORTED: the device does not advertise {member}"
                            ));
                        }
                        let actual = self.vdp_write(device_id, &member, setting.json()).await?;
                        let mut result = json!({"state":null});
                        result[slot] = actual;
                        if req.command == Command::SetPosition {
                            result["accepted"] = json!(true);
                        }
                        return Ok(result);
                    }
                    if req.command == Command::Toggle
                        && advertises_command(&capabilities, "toggle_property")
                    {
                        let reply = self
                            .vdp_command(device_id, "toggle_property", json!({"name":property}))
                            .await?;
                        let mut state =
                            vdp_state(dev, vdp_result(device_id, property, &reply)?, None);
                        state["atomic_toggle"] = json!(true);
                        return Ok(state);
                    }
                    if profile.id == "vdp.cover.1" {
                        let response = self
                            .vdp_command(
                                device_id,
                                &profile.member(req.command.as_str()),
                                json!({}),
                            )
                            .await?;
                        vdp_data(device_id, req.command.as_str(), &response)?;
                        return Ok(
                            json!({"state":null,"accepted":true,"note":"command accepted; query state for the current position"}),
                        );
                    }
                    let on = match req.command {
                        Command::On => true,
                        Command::Off => false,
                        Command::Toggle => !self
                            .vdp_get(device_id, property)
                            .await?
                            .as_bool()
                            .ok_or("ERR_HOME_DEVICE: invalid power state")?,
                        _ => {
                            return Err(
                                "ERR_HOME_UNSUPPORTED: this profile requires on, off or toggle"
                                    .into(),
                            )
                        }
                    };
                    let mut brightness = None;
                    if let Some(level) = req.brightness {
                        brightness = Some(
                            self.vdp_write(device_id, &profile.member("brightness"), json!(level))
                                .await?,
                        );
                    }
                    let value = self
                        .vdp_write(device_id, property, json!(on))
                        .await
                        .map_err(|err| {
                            if brightness.is_some() {
                                format!("brightness was set, but power update failed: {err}")
                            } else {
                                err
                            }
                        })?;
                    let mut state = vdp_state(dev, &value, None);
                    if req.command == Command::Toggle {
                        state["atomic_toggle"] = json!(false);
                    }
                    if let Some(value) = brightness {
                        state["brightness"] = value;
                    }
                    return Ok(state);
                }
                let scale = if dimmable(dev) {
                    let descriptor = self.vdp_property_descriptor(device_id, property).await?;
                    Some(vdp_scale(&descriptor)?)
                } else {
                    None
                };
                let on = match req.command {
                    Command::On => true,
                    Command::Off => false,
                    Command::Toggle => {
                        let current = self.vdp_get(device_id, property).await?;
                        match scale {
                            Some(_) => current.as_f64().map(|value| value == 0.0),
                            None => current.as_bool().map(|value| !value),
                        }
                        .ok_or("ERR_HOME_DEVICE: VDP property cannot be toggled")?
                    }
                    _ => {
                        return Err(
                            "ERR_HOME_UNSUPPORTED: VDP property expects on, off or toggle".into(),
                        )
                    }
                };
                let value = match scale {
                    Some(max) if on => json!(pct_to(req.brightness.unwrap_or(100), max)),
                    Some(_) => json!(0),
                    None => json!(on),
                };
                let response = self.kernel.call(
                    "mqtt_device_command",
                    json!({"device_id": device_id, "command":"set_property", "params":{"name":property,"value":value}}),
                    MQTT_TIMEOUT_MS,
                ).await.map_err(mqtt_err)?;
                let value = vdp_result(device_id, property, &response)?;
                Ok(vdp_state(dev, value, scale))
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
                        let mut out = z2m_state(dev, &v);
                        out["sent"] = payload;
                        Ok(out)
                    }
                    Ok(None) => Ok(json!({
                        "state": null,
                        "sent": payload,
                        "note": "sent to zigbee2mqtt; no matching live state report within 3 s",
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
        let since = unix_millis();
        let expected_state = payload["state"]
            .as_str()
            .filter(|state| matches!(*state, "ON" | "OFF") && payload["brightness"] != 0);
        let read_property = (suffix == "get")
            .then(|| payload.as_object().and_then(|fields| fields.keys().next()))
            .flatten();
        let accept = |msg: &Value| {
            fresh_z2m_state(msg, since, expected_state)
                .filter(|state| read_property.is_none_or(|property| !state[property].is_null()))
        };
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
                    if let Some(v) = z2m_report(&e, &state_topic).and_then(&accept) {
                        return Ok(Ok(Some(v)));
                    }
                }
            }
            let m = match self
                .kernel
                .call(
                    "mqtt_last_message",
                    json!({ "topic": state_topic, "newer_than_ms": since.saturating_sub(1) }),
                    MQTT_TIMEOUT_MS,
                )
                .await
            {
                Ok(m) => m,
                Err(e) => {
                    return Ok(Err(format!(
                    "ERR_HOME_MQTT: reading live state needs mqtt 0.2.3+ (mqtt_last_message): {e}"
                )))
                }
            };
            if m["found"] == true {
                if let Some(v) = accept(&m) {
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
                                Ok(e) => if let Some(v) = z2m_report(&e, &state_topic).and_then(&accept) {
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

    async fn check_vdp_profile(
        &self,
        device_id: &str,
        profile: &crate::registry::VdpProfile,
    ) -> Result<Value, String> {
        let info = self
            .kernel
            .call(
                "mqtt_device_info",
                json!({"device_id": device_id}),
                MQTT_TIMEOUT_MS,
            )
            .await
            .map_err(mqtt_err)?;
        if info["device_id"] == device_id
            && info["online"] == true
            && info["capabilities"]["profiles"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|binding| binding["id"] == profile.id && binding["prefix"] == profile.prefix)
        {
            Ok(info["capabilities"].clone())
        } else {
            Err("ERR_HOME_DEVICE: selected VDP profile is offline or no longer advertised".into())
        }
    }

    async fn vdp_command(
        &self,
        device_id: &str,
        command: &str,
        params: Value,
    ) -> Result<Value, String> {
        self.kernel
            .call(
                "mqtt_device_command",
                json!({"device_id":device_id,"command":command,"params":params}),
                MQTT_TIMEOUT_MS,
            )
            .await
            .map_err(mqtt_err)
    }

    async fn vdp_write(
        &self,
        device_id: &str,
        property: &str,
        value: Value,
    ) -> Result<Value, String> {
        let reply = self
            .vdp_command(
                device_id,
                "set_property",
                json!({"name":property,"value":value}),
            )
            .await?;
        Ok(vdp_result(device_id, property, &reply)?.clone())
    }

    async fn vdp_get(&self, device_id: &str, property: &str) -> Result<Value, String> {
        let response = self
            .kernel
            .call(
                "mqtt_property_get",
                json!({"device_id": device_id, "name": property}),
                MQTT_TIMEOUT_MS,
            )
            .await
            .map_err(mqtt_err)?;
        Ok(vdp_result(device_id, property, &response)?.clone())
    }

    async fn vdp_property_descriptor(
        &self,
        device_id: &str,
        property: &str,
    ) -> Result<Value, String> {
        let info = self
            .kernel
            .call(
                "mqtt_device_info",
                json!({"device_id":device_id}),
                MQTT_TIMEOUT_MS,
            )
            .await
            .map_err(mqtt_err)?;
        info["capabilities"]["properties"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["name"] == property)
            .cloned()
            .ok_or_else(|| format!("ERR_HOME_DEVICE: {device_id} has no VDP property {property}"))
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

fn advertises_property(capabilities: &Value, name: &str) -> bool {
    capabilities["properties"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|property| property["name"] == name)
}

fn advertises_command(capabilities: &Value, name: &str) -> bool {
    capabilities["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|command| command["name"] == name)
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
pub(crate) fn utf8_json(m: &Value) -> Option<Value> {
    m["payload"]
        .as_str()
        .filter(|_| m["encoding"] == "utf8")
        .and_then(|p| serde_json::from_str::<Value>(p).ok())
}

/// The device report in an mqtt `message` event for exactly `topic`.
fn z2m_report<'a>(e: &'a crate::kernel::Event, topic: &str) -> Option<&'a Value> {
    (e.event_type == MQTT_MESSAGE_EVENT && e.payload["topic"] == topic).then_some(&e.payload)
}

fn fresh_z2m_state(msg: &Value, since: u64, expected_state: Option<&str>) -> Option<Value> {
    if msg["retained"] != false || msg["received_at_ms"].as_u64()? < since {
        return None;
    }
    let report = utf8_json(msg)?;
    if !report.is_object()
        || !expected_state.is_none_or(|expected| {
            report["state"]
                .as_str()
                .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
        })
    {
        return None;
    }
    Some(report)
}

pub(crate) fn z2m_state(dev: &Device, v: &Value) -> Value {
    if let Some(property) = &dev.state_property {
        return json!({ "state": null, "value": v[property] });
    }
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

fn vdp_result<'a>(
    device_id: &str,
    property: &str,
    response: &'a Value,
) -> Result<&'a Value, String> {
    vdp_data(device_id, property, response)?
        .get("value")
        .ok_or_else(|| format!("ERR_HOME_DEVICE: {device_id} returned no value for {property}"))
}

fn vdp_data<'a>(
    device_id: &str,
    operation: &str,
    response: &'a Value,
) -> Result<&'a Value, String> {
    if response["success"] == true {
        return Ok(&response["data"]);
    }
    Err(format!(
        "ERR_HOME_DEVICE: {device_id} {operation}: {}",
        response["error_message"]
            .as_str()
            .or_else(|| response["error"].as_str())
            .unwrap_or("failed")
    ))
}

pub(crate) fn vdp_scale(descriptor: &Value) -> Result<u32, String> {
    use serde_json::Value::Number;
    let maximum = match &descriptor["maximum"] {
        Number(value) => value
            .as_f64()
            .filter(|value| (1.0..=f64::from(u32::MAX)).contains(value) && value.fract() == 0.0)
            .map(|value| value as u32),
        _ => None,
    };
    maximum.filter(|_| descriptor["type"] == "integer" && descriptor["minimum"].as_f64() == Some(0.0))
        .ok_or_else(|| "ERR_HOME_UNSUPPORTED: a dimmable VDP entity requires integer bounds from 0 to its maximum".into())
}

pub(crate) fn vdp_state(dev: &Device, value: &Value, scale: Option<u32>) -> Value {
    if dev.device_type == "cover" {
        return json!({"state":null,"position":value});
    }
    if dev.read_only() || !value.is_boolean() && !dev.dimmable {
        return json!({"state": null, "value": value});
    }
    let level = value
        .as_f64()
        .or_else(|| value.as_bool().map(|on| f64::from(u8::from(on))));
    let Some(level) = level else {
        return json!({"state": null, "value": value});
    };
    let mut result = json!({"state": if level > 0.0 {"on"} else {"off"}, "raw": value});
    if let Some(max) = scale {
        result["brightness"] = json!(to_pct(level, f64::from(max)));
    }
    result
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
        setting: None,
    };

    #[tokio::test]
    async fn atomic_toggle_errors_do_not_trigger_a_second_write() {
        let k = FakeKernel::default();
        k.reply(
            "mqtt_device_info",
            Ok(json!({
                "device_id":"esp","online":true,"capabilities":{
                    "profiles":[{"id":"vdp.switch.1","prefix":"relay"}],
                    "commands":[{"name":"toggle_property"}]
                }
            })),
        );
        k.reply(
            "mqtt_device_command",
            Ok(json!({"success":false,"error":"timeout"})),
        );
        let device = dev(
            r#"{"id":"relay","kind":"vdp","device_id":"esp","property":"relay.power",
            "profile":{"id":"vdp.switch.1","prefix":"relay"}}"#,
        );
        let request = SetRequest {
            command: Command::Toggle,
            ..ON
        };
        let error = be(&k).set(&device, request).await.unwrap_err();
        assert!(error.contains("timeout"));
        let calls = k.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].0, "mqtt_device_command");
        assert_eq!(calls[1].1["command"], "toggle_property");
    }

    #[tokio::test]
    async fn absent_optional_vdp_setting_is_not_written() {
        let k = FakeKernel::default();
        k.reply(
            "mqtt_device_info",
            Ok(json!({
                "device_id":"esp","online":true,"capabilities":{
                    "profiles":[{"id":"vdp.fan.1","prefix":"fan"}],
                    "properties":[{"name":"fan.power"},{"name":"fan.speed"}]
                }
            })),
        );
        let device = dev(
            r#"{"id":"fan","kind":"vdp","device_id":"esp","property":"fan.power",
            "profile":{"id":"vdp.fan.1","prefix":"fan"}}"#,
        );
        let request = SetRequest {
            command: Command::SetMode,
            setting: Some(ProfileValue::Auto),
            ..ON
        };
        let error = be(&k).set(&device, request).await.unwrap_err();
        assert!(error.contains("does not advertise fan.mode"));
        assert_eq!(k.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn command_checks() {
        let light = dev(r#"{"id":"l","kind":"esphome","host":"10.0.0.2","entity":"light/k"}"#);
        let sensor = dev(r#"{"id":"s","kind":"esphome","host":"10.0.0.2","entity":"sensor/t"}"#);
        let cover = dev(r#"{"id":"c","kind":"esphome","host":"10.0.0.2","entity":"cover/g"}"#);
        let plug = dev(r#"{"id":"p","kind":"tasmota","host":"10.0.0.3"}"#);
        let dim = |c| SetRequest {
            command: c,
            brightness: Some(40),
            setting: None,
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
                    setting: None,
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
                    setting: None,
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
    async fn vdp_uses_property_and_advertised_dimming_scale() {
        let k = FakeKernel::default();
        k.reply(
            "mqtt_device_info",
            Ok(json!({"capabilities":{"properties":[
                {"name":"led_d1","type":"integer","minimum":0,"maximum":200}
            ]}})),
        );
        k.reply(
            "mqtt_device_command",
            Ok(json!({"success":true,"data":{"value":100}})),
        );
        let d = dev(
            r#"{"id":"v","kind":"vdp","device_id":"uesp12e-001","property":"led_d1","dimmable":true}"#,
        );
        let out = be(&k)
            .set(
                &d,
                SetRequest {
                    command: Command::On,
                    brightness: Some(50),
                    setting: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(out["state"], "on");
        assert_eq!(out["brightness"], 50);
        k.reply(
            "mqtt_device_command",
            Ok(json!({"success":true,"data":{"value":0}})),
        );
        assert_eq!(
            be(&k)
                .set(
                    &d,
                    SetRequest {
                        command: Command::Off,
                        brightness: None,
                        setting: None,
                    }
                )
                .await
                .unwrap()["brightness"],
            0
        );
        let calls = k.calls.lock().unwrap();
        let writes: Vec<_> = calls
            .iter()
            .filter(|(name, _)| name == "mqtt_device_command")
            .map(|(_, args)| args)
            .collect();
        assert_eq!(writes[0]["command"], "set_property");
        assert_eq!(writes[0]["params"], json!({"name":"led_d1","value":100}));
        assert_eq!(writes[1]["params"], json!({"name":"led_d1","value":0}));
    }

    #[tokio::test]
    async fn zigbee2mqtt_set_and_get_read_the_state_back() {
        let k = FakeKernel::default();
        k.reply("mqtt_subscribe", Ok(json!({"subscribed": true})));
        k.reply("mqtt_publish", Ok(json!({"published": true})));
        k.reply(
            "mqtt_last_message",
            Ok(json!({"found": true, "retained": false, "received_at_ms": unix_millis() + 5000, "encoding": "utf8",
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
                    setting: None,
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
                                "retained": false, "received_at_ms": unix_millis() + 5000,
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
                                    "retained": false, "received_at_ms": unix_millis(),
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

    #[test]
    fn zigbee_state_checks_freshness_on_both_paths() {
        let payload = |retained, received_at, state| {
            json!({
                "retained": retained,
                "received_at_ms": received_at,
                "encoding": "utf8",
                "payload": json!({"state": state}).to_string(),
            })
        };
        assert!(fresh_z2m_state(&payload(true, 20, "OFF"), 10, None).is_none());
        assert!(fresh_z2m_state(&payload(false, 9, "ON"), 10, None).is_none());
        assert!(fresh_z2m_state(&payload(false, 20, "OFF"), 10, Some("ON")).is_none());
        assert_eq!(
            fresh_z2m_state(&payload(false, 20, "ON"), 10, Some("ON")),
            Some(json!({"state":"ON"}))
        );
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
        assert!(out["note"]
            .as_str()
            .unwrap()
            .contains("no matching live state report"));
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
