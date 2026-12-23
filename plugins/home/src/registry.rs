//! The operator's device file.
//!
//! JSON, read on every call so edits apply without a restart:
//!
//! ```json
//! {"devices": [
//!   {"id": "kitchen_light", "name": "Kitchen light", "room": "kitchen",
//!    "aliases": ["свет на кухне"], "kind": "esphome",
//!    "host": "192.168.1.40", "entity": "light/kitchen", "dimmable": true},
//!   {"id": "heater", "name": "Heater", "kind": "tasmota",
//!    "host": "heater.local", "relay": 1, "sensitive": true,
//!    "password_secret": "HOME_PLUGIN_TASMOTA_HEATER"},
//!   {"id": "desk_led", "name": "Desk LED", "kind": "vdp",
//!    "device_id": "uesp12e-001", "property": "led_d1"},
//!   {"id": "lamp", "name": "Lamp", "kind": "zigbee2mqtt",
//!    "friendly_name": "living/lamp", "dimmable": true}
//! ]}
//! ```
//!
//! The file decides which LAN hosts this plugin may talk to, so it is
//! refused when anyone but its owner can write it.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::lan;

pub const DEVICES_FILE_ENV: &str = "HOME_PLUGIN_DEVICES_FILE";
pub const MAX_DEVICES: usize = 256;
const MAX_FILE_BYTES: u64 = 256 * 1024;

/// ESPHome REST domains this plugin drives.
pub const ESPHOME_DOMAINS: [&str; 8] = [
    "switch",
    "light",
    "fan",
    "cover",
    "lock",
    "button",
    "binary_sensor",
    "sensor",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// ESPHome `web_server` REST API over Wi-Fi.
    Esphome {
        host: String,
        port: u16,
        domain: String,
        object_id: String,
    },
    /// Tasmota HTTP `cm?cmnd=` API over Wi-Fi.
    Tasmota {
        host: String,
        port: u16,
        relay: u8,
        user: String,
        password_secret: Option<String>,
    },
    /// Vynkor Device Protocol firmware, through the MQTT capability descriptor.
    Vdp { device_id: String, property: String },
    /// A Zigbee device behind Zigbee2MQTT, through `mqtt_publish`.
    Zigbee2mqtt {
        base_topic: String,
        friendly_name: String,
    },
}

impl Kind {
    pub fn name(&self) -> &'static str {
        match self {
            Kind::Esphome { .. } => "esphome",
            Kind::Tasmota { .. } => "tasmota",
            Kind::Vdp { .. } => "vdp",
            Kind::Zigbee2mqtt { .. } => "zigbee2mqtt",
        }
    }

    /// Short transport label for listings.
    pub fn transport(&self) -> &'static str {
        match self {
            Kind::Esphome { .. } | Kind::Tasmota { .. } => "wifi-http",
            Kind::Vdp { .. } => "mqtt",
            Kind::Zigbee2mqtt { .. } => "zigbee",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VdpProfile {
    pub id: String,
    pub prefix: String,
}

impl VdpProfile {
    pub(crate) fn home_mapping(&self) -> Option<(&'static str, &'static str)> {
        Some(match self.id.as_str() {
            "vdp.temperature.1" => ("sensor", "temperature"),
            "vdp.humidity.1" => ("sensor", "humidity"),
            "vdp.illuminance.1" => ("sensor", "illuminance"),
            "vdp.contact.1" => ("binary_sensor", "contact"),
            "vdp.switch.1" => ("switch", "power"),
            "vdp.light.1" => ("light", "power"),
            "vdp.fan.1" => ("fan", "power"),
            "vdp.cover.1" => ("cover", "position"),
            _ => return None,
        })
    }

    pub(crate) fn extra_members(&self) -> &'static [&'static str] {
        match self.id.as_str() {
            "vdp.light.1" => &["brightness"],
            "vdp.fan.1" => &["speed", "mode"],
            "vdp.cover.1" => &["motion", "target_position"],
            _ => &[],
        }
    }

    pub(crate) fn member(&self, member: &str) -> String {
        format!("{}.{member}", self.prefix)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub room: Option<String>,
    pub aliases: Vec<String>,
    pub kind: Kind,
    pub dimmable: bool,
    pub device_type: String,
    pub state_property: Option<String>,
    pub(crate) vdp_profile: Option<VdpProfile>,
    /// Changing it needs `home_set_confirmed` (locks always are).
    pub sensitive: bool,
}

impl Device {
    pub fn read_only(&self) -> bool {
        matches!(self.device_type.as_str(), "sensor" | "binary_sensor")
    }

    pub fn zigbee_topic(&self) -> Option<String> {
        match &self.kind {
            Kind::Zigbee2mqtt {
                base_topic,
                friendly_name,
            } => Some(format!("{base_topic}/{friendly_name}")),
            _ => None,
        }
    }

    pub(crate) fn vdp_property(&self) -> Option<(&str, &str)> {
        match &self.kind {
            Kind::Vdp {
                device_id,
                property,
            } => Some((device_id, property)),
            _ => None,
        }
    }

    pub fn summary(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "room": self.room,
            "aliases": self.aliases,
            "kind": self.kind.name(),
            "device_type": self.device_type,
            "transport": self.kind.transport(),
            "dimmable": self.dimmable,
            "sensitive": self.sensitive,
            "read_only": self.read_only(),
            "profile": self.vdp_profile.as_ref().map(|p| json!({"id":p.id,"prefix":p.prefix})),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registry {
    pub devices: Vec<Device>,
}

/// Where the device file lives: env override, else `$VYN_DATA_DIR/home`,
/// else the XDG data dir.
pub fn default_path(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |k: &str| env(k).filter(|v| !v.trim().is_empty());
    if let Some(p) = set(DEVICES_FILE_ENV) {
        return Some(PathBuf::from(p));
    }
    if let Some(d) = set("VYN_DATA_DIR") {
        return Some(Path::new(&d).join("home/devices.json"));
    }
    if let Some(d) = set("XDG_DATA_HOME") {
        return Some(Path::new(&d).join("vyn/home/devices.json"));
    }
    set("HOME").map(|h| Path::new(&h).join(".local/share/vyn/home/devices.json"))
}

impl Registry {
    /// Read and validate the file. A missing file is an empty registry.
    pub fn load(path: &Path) -> Result<Self, String> {
        let Some(text) = Self::read_file(path)? else {
            return Ok(Self::default());
        };
        Self::parse(&text)
    }

    pub(crate) fn read_file(path: &Path) -> Result<Option<String>, String> {
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o022 != 0 {
                return Err(format!(
                    "{} is writable by group or others; chmod 600 it",
                    path.display()
                ));
            }
        }
        if meta.len() > MAX_FILE_BYTES {
            return Err(format!("{} is larger than 256 KiB", path.display()));
        }
        std::fs::read_to_string(path)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let root: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
        let list = root
            .get("devices")
            .and_then(Value::as_array)
            .ok_or("expected {\"devices\": [...]}")?;
        if list.len() > MAX_DEVICES {
            return Err(format!("more than {MAX_DEVICES} devices"));
        }
        let mut devices: Vec<Device> = Vec::with_capacity(list.len());
        for (i, d) in list.iter().enumerate() {
            let dev = parse_device(d).map_err(|e| format!("devices[{i}]: {e}"))?;
            if devices.iter().any(|o| o.id == dev.id) {
                return Err(format!("devices[{i}]: duplicate id '{}'", dev.id));
            }
            devices.push(dev);
        }
        Ok(Self { devices })
    }

    /// Find one device by id, name or alias (case-insensitive), optionally
    /// inside a room. Exact matches win over substring matches; more than
    /// one candidate is an error that names them.
    pub fn resolve(&self, query: &str, room: Option<&str>) -> Result<&Device, String> {
        let q = fold(query);
        if q.is_empty() {
            return Err("ERR_HOME_BAD_PARAMS: device is empty".into());
        }
        let in_room = |d: &&Device| match room {
            None => true,
            Some(r) => d.room.as_deref().map(fold) == Some(fold(r)),
        };
        if let Some(d) = self.devices.iter().filter(in_room).find(|d| d.id == query) {
            return Ok(d);
        }
        let names = |d: &Device| -> Vec<String> {
            std::iter::once(fold(&d.name))
                .chain(d.aliases.iter().map(|a| fold(a)))
                .collect()
        };
        let exact: Vec<&Device> = self
            .devices
            .iter()
            .filter(in_room)
            .filter(|d| names(d).contains(&q))
            .collect();
        if let Some(d) = pick(query, exact)? {
            return Ok(d);
        }
        let partial: Vec<&Device> = self
            .devices
            .iter()
            .filter(in_room)
            .filter(|d| names(d).iter().any(|n| n.contains(&q)))
            .collect();
        pick(query, partial)?
            .ok_or_else(|| format!("ERR_HOME_UNKNOWN_DEVICE: no device matches '{query}'"))
    }
}

fn pick<'a>(query: &str, c: Vec<&'a Device>) -> Result<Option<&'a Device>, String> {
    match c.len() {
        0 => Ok(None),
        1 => Ok(Some(c[0])),
        _ => Err(format!(
            "ERR_HOME_AMBIGUOUS: '{query}' matches {}; use an id or a room",
            c.iter()
                .map(|d| d.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn fold(s: &str) -> String {
    s.trim().to_lowercase()
}

fn is_ident(s: &str, extra: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || extra.contains(c))
}

fn str_field<'a>(o: &'a Map<String, Value>, k: &str) -> Result<Option<&'a str>, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("{k} must be a string")),
    }
}

fn need<'a>(o: &'a Map<String, Value>, k: &str) -> Result<&'a str, String> {
    str_field(o, k)?.ok_or_else(|| format!("{k} is required"))
}

fn bool_field(o: &Map<String, Value>, k: &str) -> Result<bool, String> {
    match o.get(k) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("{k} must be a boolean")),
    }
}

fn port_field(o: &Map<String, Value>) -> Result<u16, String> {
    match o.get("port") {
        None | Some(Value::Null) => Ok(80),
        Some(v) => v
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p != 0)
            .ok_or_else(|| "port must be 1..65535".into()),
    }
}

fn label(s: &str, what: &str) -> Result<String, String> {
    let t = s.trim();
    if t.is_empty() || t.chars().count() > 80 || t.chars().any(char::is_control) {
        return Err(format!("{what} must be 1..80 printable characters"));
    }
    Ok(t.to_string())
}

pub(crate) fn parse_device(v: &Value) -> Result<Device, String> {
    let o = v.as_object().ok_or("must be an object")?;
    let id = need(o, "id")?;
    if !is_ident(id, "", 64) || id.chars().any(|c| c.is_ascii_uppercase()) {
        return Err(format!("id '{id}' must be [a-z0-9_-], at most 64"));
    }
    let name = label(str_field(o, "name")?.unwrap_or(id), "name")?;
    let room = str_field(o, "room")?
        .map(|r| label(r, "room"))
        .transpose()?;
    let aliases = match o.get("aliases") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) if a.len() <= 16 => a
            .iter()
            .map(|x| {
                x.as_str()
                    .ok_or("aliases must be strings".to_string())
                    .and_then(|s| label(s, "alias"))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("aliases must be an array of at most 16 strings".into()),
    };
    let mut sensitive = bool_field(o, "sensitive")?;
    let dimmable = bool_field(o, "dimmable")?;
    let kind = match need(o, "kind")? {
        "esphome" => {
            let host = lan::validate_host(need(o, "host")?)?;
            let entity = need(o, "entity")?;
            let (domain, object_id) = entity
                .split_once('/')
                .ok_or("entity must be '<domain>/<object_id>'")?;
            if !ESPHOME_DOMAINS.contains(&domain) {
                return Err(format!(
                    "entity domain '{domain}' is not one of {}",
                    ESPHOME_DOMAINS.join(", ")
                ));
            }
            if !is_ident(object_id, "", 64) {
                return Err(format!(
                    "entity object_id '{object_id}' must be [A-Za-z0-9_-]"
                ));
            }
            if domain == "lock" {
                sensitive = true;
            }
            Kind::Esphome {
                host,
                port: port_field(o)?,
                domain: domain.into(),
                object_id: object_id.into(),
            }
        }
        "tasmota" => {
            let host = lan::validate_host(need(o, "host")?)?;
            let relay = match o.get("relay") {
                None | Some(Value::Null) => 1,
                Some(v) => v
                    .as_u64()
                    .filter(|r| (1..=32).contains(r))
                    .ok_or("relay must be 1..32")? as u8,
            };
            let user = str_field(o, "user")?.unwrap_or("admin");
            if !is_ident(user, ".", 32) {
                return Err("user must be [A-Za-z0-9_.-]".into());
            }
            let password_secret = str_field(o, "password_secret")?
                .map(|s| {
                    let ok = s.starts_with("HOME_PLUGIN_")
                        && s.len() <= 96
                        && s.chars()
                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
                    if ok {
                        Ok(s.to_string())
                    } else {
                        Err("password_secret must be a HOME_PLUGIN_[A-Z0-9_] vault name"
                            .to_string())
                    }
                })
                .transpose()?;
            Kind::Tasmota {
                host,
                port: port_field(o)?,
                relay,
                user: user.into(),
                password_secret,
            }
        }
        "vdp" => {
            let device_id = need(o, "device_id")?;
            let property = need(o, "property")?;
            for (field, value) in [("device_id", device_id), ("property", property)] {
                if value.len() > 64 || !value.split('.').all(|part| is_ident(part, "", 64)) {
                    return Err(format!(
                        "{field} must be a VDP identifier with nonempty dot-separated segments"
                    ));
                }
            }
            Kind::Vdp {
                device_id: device_id.into(),
                property: property.into(),
            }
        }
        "zigbee2mqtt" => {
            let base_topic = str_field(o, "base_topic")?.unwrap_or("zigbee2mqtt");
            let friendly_name = need(o, "friendly_name")?;
            for (what, t) in [("base_topic", base_topic), ("friendly_name", friendly_name)] {
                valid_topic_part(t).map_err(|e| format!("{what}: {e}"))?;
            }
            let last = friendly_name.rsplit('/').next().unwrap_or_default();
            if ["set", "get", "availability"].contains(&last) {
                return Err(format!("friendly_name must not end in '/{last}'"));
            }
            Kind::Zigbee2mqtt {
                base_topic: base_topic.into(),
                friendly_name: friendly_name.into(),
            }
        }
        other => {
            return Err(format!(
                "kind '{other}' is not one of esphome, tasmota, vdp, zigbee2mqtt"
            ))
        }
    };
    let vdp_profile = match o.get("profile") {
        None => None,
        Some(value) => {
            let profile = value.as_object().ok_or("profile must be an object")?;
            let binding = VdpProfile {
                id: need(profile, "id")?.into(),
                prefix: need(profile, "prefix")?.into(),
            };
            let (domain, slot) = binding.home_mapping().ok_or("unknown Home VDP profile")?;
            let Kind::Vdp { property, .. } = &kind else {
                return Err("profile requires kind vdp".into());
            };
            if *property != binding.member(slot) || dimmable != (domain == "light") {
                return Err("profile property or dimmable flag does not match the profile".into());
            }
            sensitive |= !matches!(domain, "sensor" | "binary_sensor");
            Some(binding)
        }
    };
    let mqtt = matches!(kind, Kind::Vdp { .. } | Kind::Zigbee2mqtt { .. });
    let default_type = match &kind {
        Kind::Vdp { .. } if vdp_profile.is_some() => {
            vdp_profile
                .as_ref()
                .and_then(VdpProfile::home_mapping)
                .unwrap()
                .0
        }
        Kind::Esphome { domain, .. } => domain,
        _ if dimmable => "light",
        _ => "switch",
    };
    let device_type = str_field(o, "device_type")?.unwrap_or(default_type);
    if device_type != default_type
        && !(vdp_profile.is_none()
            && mqtt
            && matches!(device_type, "switch" | "light" | "sensor" | "binary_sensor"))
    {
        return Err(
            "device_type must match the backend domain or name a supported MQTT profile".into(),
        );
    }
    let state_property = str_field(o, "state_property")?.map(str::to_owned);
    if state_property.is_some()
        && (!matches!(kind, Kind::Zigbee2mqtt { .. })
            || !matches!(device_type, "sensor" | "binary_sensor"))
    {
        return Err(
            "state_property is only supported for Zigbee2MQTT sensors; VDP uses property".into(),
        );
    }
    if state_property
        .as_deref()
        .is_some_and(|field| !is_ident(field, ".", 64))
    {
        return Err("state_property must be a field name of up to 64 characters".into());
    }
    if matches!(kind, Kind::Zigbee2mqtt { .. })
        && matches!(device_type, "sensor" | "binary_sensor")
        && state_property.is_none()
    {
        return Err("Zigbee2MQTT sensors require a state_property".into());
    }
    let device_type = device_type.to_owned();
    Ok(Device {
        id: id.into(),
        name,
        room,
        aliases,
        kind,
        dimmable,
        device_type,
        state_property,
        vdp_profile,
        sensitive,
    })
}

/// An MQTT topic fragment with no wildcards and no empty levels.
fn valid_topic_part(t: &str) -> Result<(), String> {
    if t.is_empty() || t.len() > 128 {
        return Err("must be 1..128 bytes".into());
    }
    if t.split('/').any(str::is_empty) {
        return Err("must not have empty levels".into());
    }
    if t.chars().any(|c| c == '#' || c == '+' || c.is_control()) {
        return Err("must not contain '#', '+' or control characters".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"devices": [
        {"id": "kitchen_light", "name": "Kitchen light", "room": "kitchen",
         "aliases": ["Свет на кухне"], "kind": "esphome",
         "host": "192.168.1.40", "entity": "light/kitchen", "dimmable": true},
        {"id": "hall_light", "name": "Hall light", "room": "hall", "kind": "tasmota",
         "host": "hall.local", "relay": 2},
        {"id": "front_lock", "name": "Front door", "kind": "esphome",
         "host": "10.0.0.9", "port": 8080, "entity": "lock/front"},
        {"id": "desk_led", "kind": "vdp", "device_id": "uesp12e-001", "property": "led_d1"},
        {"id": "lamp", "name": "Lamp", "room": "kitchen", "kind": "zigbee2mqtt",
         "friendly_name": "living/lamp"}
    ]}"#;

    #[test]
    fn parses_every_kind() {
        let r = Registry::parse(SAMPLE).unwrap();
        assert_eq!(r.devices.len(), 5);
        assert_eq!(
            r.devices[0].kind,
            Kind::Esphome {
                host: "192.168.1.40".into(),
                port: 80,
                domain: "light".into(),
                object_id: "kitchen".into()
            }
        );
        match &r.devices[1].kind {
            Kind::Tasmota { relay, user, .. } => assert_eq!((*relay, user.as_str()), (2, "admin")),
            k => panic!("{k:?}"),
        }
        assert!(r.devices[2].sensitive, "locks are always sensitive");
        assert_eq!(r.devices[3].name, "desk_led", "name defaults to id");
        match &r.devices[4].kind {
            Kind::Zigbee2mqtt { base_topic, .. } => assert_eq!(base_topic, "zigbee2mqtt"),
            k => panic!("{k:?}"),
        }
    }

    #[test]
    fn resolves_by_id_name_alias_and_room() {
        let r = Registry::parse(SAMPLE).unwrap();
        assert_eq!(r.resolve("hall_light", None).unwrap().id, "hall_light");
        assert_eq!(
            r.resolve("KITCHEN LIGHT", None).unwrap().id,
            "kitchen_light"
        );
        assert_eq!(
            r.resolve("свет на кухне", None).unwrap().id,
            "kitchen_light"
        );
        assert_eq!(r.resolve("door", None).unwrap().id, "front_lock");
        let amb = r.resolve("light", None).unwrap_err();
        assert!(amb.starts_with("ERR_HOME_AMBIGUOUS"), "{amb}");
        assert_eq!(r.resolve("light", Some("Hall")).unwrap().id, "hall_light");
        assert_eq!(r.resolve("lamp", Some("kitchen")).unwrap().id, "lamp");
        assert!(r
            .resolve("lamp", Some("hall"))
            .unwrap_err()
            .starts_with("ERR_HOME_UNKNOWN_DEVICE"));
    }

    #[test]
    fn exact_name_beats_substring() {
        let r = Registry::parse(
            r#"{"devices":[{"id":"a","name":"Lamp","kind":"vdp","device_id":"d","property":"p"},
                          {"id":"b","name":"Lamp two","kind":"vdp","device_id":"d","property":"q"}]}"#,
        )
        .unwrap();
        assert_eq!(r.resolve("lamp", None).unwrap().id, "a");
    }

    #[test]
    fn rejects_bad_entries() {
        let bad = [
            (
                r#"{"id":"A","kind":"vdp","device_id":"d","property":"p"}"#,
                "id",
            ),
            (
                r#"{"id":"x","kind":"esphome","host":"8.8.8.8","entity":"light/a"}"#,
                "LAN",
            ),
            (
                r#"{"id":"x","kind":"esphome","host":"10.0.0.1","entity":"climate/a"}"#,
                "domain",
            ),
            (
                r#"{"id":"x","kind":"esphome","host":"10.0.0.1","entity":"light/a b"}"#,
                "object_id",
            ),
            (
                r#"{"id":"x","kind":"esphome","host":"10.0.0.1","port":0,"entity":"light/a"}"#,
                "port",
            ),
            (
                r#"{"id":"x","kind":"tasmota","host":"10.0.0.1","relay":0}"#,
                "relay",
            ),
            (
                r#"{"id":"x","kind":"tasmota","host":"10.0.0.1","password_secret":"OTHER_KEY"}"#,
                "password_secret",
            ),
            (
                r#"{"id":"x","kind":"zigbee2mqtt","friendly_name":"a/#"}"#,
                "'#'",
            ),
            (
                r#"{"id":"x","kind":"zigbee2mqtt","friendly_name":"a//b"}"#,
                "empty levels",
            ),
            (
                r#"{"id":"x","kind":"zigbee2mqtt","friendly_name":"lamp/set"}"#,
                "/set",
            ),
            (r#"{"id":"x","kind":"zwave"}"#, "kind"),
        ];
        for (dev, want) in bad {
            let e = Registry::parse(&format!(r#"{{"devices":[{dev}]}}"#)).unwrap_err();
            assert!(e.contains(want), "{dev}: {e}");
        }
        let dup = r#"{"devices":[{"id":"a","kind":"vdp","device_id":"d","property":"p"},
                                 {"id":"a","kind":"vdp","device_id":"d","property":"q"}]}"#;
        assert!(Registry::parse(dup).unwrap_err().contains("duplicate"));
    }

    #[test]
    fn default_path_order() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(
            default_path(env(&[
                (DEVICES_FILE_ENV, "/x.json"),
                ("VYN_DATA_DIR", "/d")
            ])),
            Some("/x.json".into())
        );
        assert_eq!(
            default_path(env(&[("VYN_DATA_DIR", "/d"), ("HOME", "/h")])),
            Some("/d/home/devices.json".into())
        );
        assert_eq!(
            default_path(env(&[("HOME", "/h")])),
            Some("/h/.local/share/vyn/home/devices.json".into())
        );
    }

    #[test]
    fn load_refuses_writable_file_and_tolerates_missing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("home-reg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("devices.json");
        assert_eq!(Registry::load(&p).unwrap(), Registry::default());
        std::fs::write(&p, SAMPLE).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(Registry::load(&p).unwrap_err().contains("chmod 600"));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(Registry::load(&p).unwrap().devices.len(), 5);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
