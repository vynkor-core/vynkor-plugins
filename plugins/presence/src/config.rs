//! `PRESENCE_PLUGIN_DEVICES`: a JSON array of devices, each tied to a
//! person:
//!
//! ```json
//! [{"person": "maintainer", "name": "phone", "mac": "aa:bb:cc:dd:ee:ff", "ip": "192.168.31.50"}]
//! ```
//!
//! A MAC is the reliable key (DHCP may move the IP); the plugin finds the
//! device's current IP in the neighbour table. Phones with private
//! (randomized) Wi-Fi MACs keep one per network, so use the MAC the phone
//! shows for *this* Wi-Fi. `ip` alone works for a fixed DHCP lease.

use std::net::IpAddr;

use serde::Deserialize;

pub const DEVICES_ENV: &str = "PRESENCE_PLUGIN_DEVICES";
pub const INTERVAL_ENV: &str = "PRESENCE_PLUGIN_INTERVAL_S";
pub const AWAY_AFTER_ENV: &str = "PRESENCE_PLUGIN_AWAY_AFTER_S";
pub const DEFAULT_INTERVAL_S: u64 = 30;
pub const DEFAULT_AWAY_AFTER_S: u64 = 600;
pub const MAX_DEVICES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub person: String,
    pub name: String,
    /// Lowercase `aa:bb:cc:dd:ee:ff`.
    pub mac: Option<String>,
    pub ip: Option<IpAddr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub devices: Vec<Device>,
    pub interval_s: u64,
    pub away_after_s: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDevice {
    person: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    mac: Option<String>,
    #[serde(default)]
    ip: Option<String>,
}

pub fn normalize_mac(s: &str) -> Option<String> {
    let parts: Vec<&str> = s.trim().split([':', '-']).collect();
    if parts.len() != 6
        || !parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    Some(parts.join(":").to_ascii_lowercase())
}

fn lan_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_link_local(),
        IpAddr::V6(v) => {
            (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn label(s: &str, what: &str) -> Result<String, String> {
    let t = s.trim();
    if t.is_empty() || t.chars().count() > 64 || t.chars().any(char::is_control) {
        return Err(format!("{what} must be 1..64 printable characters"));
    }
    Ok(t.to_string())
}

pub fn parse_devices(json: &str) -> Result<Vec<Device>, String> {
    let raw: Vec<RawDevice> =
        serde_json::from_str(json).map_err(|e| format!("{DEVICES_ENV}: {e}"))?;
    if raw.len() > MAX_DEVICES {
        return Err(format!("{DEVICES_ENV}: more than {MAX_DEVICES} devices"));
    }
    let mut out = Vec::new();
    for (i, d) in raw.into_iter().enumerate() {
        let at = |e: String| format!("{DEVICES_ENV}[{i}]: {e}");
        let person = label(&d.person, "person").map_err(at)?;
        let name = label(d.name.as_deref().unwrap_or("phone"), "name").map_err(at)?;
        let mac = d
            .mac
            .as_deref()
            .map(|m| {
                normalize_mac(m).ok_or_else(|| at(format!("mac '{m}' is not aa:bb:cc:dd:ee:ff")))
            })
            .transpose()?;
        let ip =
            d.ip.as_deref()
                .map(|s| {
                    let ip: IpAddr = s
                        .trim()
                        .parse()
                        .map_err(|_| at(format!("ip '{s}' is not an IP address")))?;
                    if lan_ip(&ip) {
                        Ok(ip)
                    } else {
                        Err(at(format!("ip {ip} is not a LAN address")))
                    }
                })
                .transpose()?;
        if mac.is_none() && ip.is_none() {
            return Err(at("give mac and/or ip".into()));
        }
        if out
            .iter()
            .any(|o: &Device| o.person == person && o.name == name)
        {
            return Err(at(format!("duplicate device '{name}' for {person}")));
        }
        out.push(Device {
            person,
            name,
            mac,
            ip,
        });
    }
    Ok(out)
}

impl Config {
    pub fn from_env() -> (Self, Vec<String>) {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    pub fn from_env_with(env: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let get = |k: &str| env(k).filter(|v| !v.trim().is_empty());
        let devices = match get(DEVICES_ENV) {
            Some(j) => parse_devices(&j).unwrap_or_else(|e| {
                warnings.push(e);
                Vec::new()
            }),
            None => Vec::new(),
        };
        let num = |k: &str, default: u64, min: u64, warnings: &mut Vec<String>| match get(k) {
            None => default,
            Some(v) => match v.trim().parse::<u64>() {
                Ok(n) if n >= min => n,
                _ => {
                    warnings.push(format!(
                        "{k}: '{v}' must be a number >= {min}; using {default}"
                    ));
                    default
                }
            },
        };
        let interval_s = num(INTERVAL_ENV, DEFAULT_INTERVAL_S, 5, &mut warnings);
        let away_after_s = num(AWAY_AFTER_ENV, DEFAULT_AWAY_AFTER_S, 30, &mut warnings);
        (
            Self {
                devices,
                interval_s,
                away_after_s,
            },
            warnings,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_devices() {
        let d = parse_devices(
            r#"[{"person":"maintainer","mac":"AA-BB-CC-DD-EE-FF"},
                {"person":"maintainer","name":"watch","ip":"192.168.31.7"},
                {"person":"Guest","mac":"01:02:03:04:05:06","ip":"fd00::5"}]"#,
        )
        .unwrap();
        assert_eq!(d[0].mac.as_deref(), Some("aa:bb:cc:dd:ee:ff"));
        assert_eq!(d[0].name, "phone");
        assert_eq!(d[1].ip, Some("192.168.31.7".parse().unwrap()));
        for bad in [
            r#"[{"person":"x"}]"#,
            r#"[{"person":"x","mac":"zz:bb:cc:dd:ee:ff"}]"#,
            r#"[{"person":"x","ip":"8.8.8.8"}]"#,
            r#"[{"person":"","ip":"10.0.0.2"}]"#,
            r#"[{"person":"x","ip":"10.0.0.2","extra":1}]"#,
            r#"[{"person":"x","ip":"10.0.0.2"},{"person":"x","ip":"10.0.0.3"}]"#,
        ] {
            assert!(parse_devices(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn env_defaults_and_warnings() {
        let (c, w) = Config::from_env_with(|k| match k {
            DEVICES_ENV => Some("not json".into()),
            INTERVAL_ENV => Some("1".into()),
            _ => None,
        });
        assert!(c.devices.is_empty());
        assert_eq!(c.interval_s, DEFAULT_INTERVAL_S);
        assert_eq!(c.away_after_s, DEFAULT_AWAY_AFTER_S);
        assert_eq!(w.len(), 2);
    }
}
