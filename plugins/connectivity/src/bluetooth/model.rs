//! Records the backend fills and the handler serializes.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Adapter {
    pub name: String,
    pub address: String,
    pub powered: bool,
    pub discovering: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Device {
    pub address: String,
    /// Alias (user-set name) or BlueZ's name; may be empty for anonymous LE.
    pub name: String,
    /// BlueZ icon hint: audio-headset, input-keyboard, phone, …
    pub kind: Option<String>,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub battery: Option<u8>,
    pub rssi: Option<i16>,
    #[serde(skip)]
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtError {
    BadParams(String),
    NotFound(String),
    Ambiguous(String),
    NoAdapter(String),
    Backend(String),
}

impl std::fmt::Display for BtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (c, m) = match self {
            Self::BadParams(m) => ("ERR_BT_BAD_PARAMS", m),
            Self::NotFound(m) => ("ERR_BT_NOT_FOUND", m),
            Self::Ambiguous(m) => ("ERR_BT_AMBIGUOUS", m),
            Self::NoAdapter(m) => ("ERR_BT_NO_ADAPTER", m),
            Self::Backend(m) => ("ERR_BT_BACKEND", m),
        };
        write!(f, "{c}: {m}")
    }
}

/// `AA:BB:CC:DD:EE:FF` (case-insensitive) → upper-case, else `None`.
pub fn normalize_address(s: &str) -> Option<String> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        Some(s.trim().to_ascii_uppercase())
    } else {
        None
    }
}

/// Find one device by address, else by name (exact, then substring;
/// case-insensitive). Several name matches are ambiguous.
pub fn find<'a>(devices: &'a [Device], target: &str) -> Result<&'a Device, BtError> {
    if let Some(addr) = normalize_address(target) {
        return devices.iter().find(|d| d.address == addr).ok_or_else(|| {
            BtError::NotFound(format!("no device {addr} (scan first if it is new)"))
        });
    }
    let t = target.trim().to_lowercase();
    if t.is_empty() {
        return Err(BtError::BadParams("device is required".into()));
    }
    let exact: Vec<&Device> = devices
        .iter()
        .filter(|d| d.name.to_lowercase() == t)
        .collect();
    let hits = if exact.is_empty() {
        devices
            .iter()
            .filter(|d| d.name.to_lowercase().contains(&t))
            .collect()
    } else {
        exact
    };
    match hits.as_slice() {
        [] => Err(BtError::NotFound(format!("no device named '{target}'"))),
        [one] => Ok(one),
        many => Err(BtError::Ambiguous(format!(
            "'{target}' matches {} devices, pass the address: {}",
            many.len(),
            many.iter()
                .map(|d| format!("{} ({})", d.address, d.name))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(addr: &str, name: &str) -> Device {
        Device {
            address: addr.into(),
            name: name.into(),
            kind: None,
            paired: true,
            trusted: true,
            connected: false,
            battery: None,
            rssi: None,
            path: String::new(),
        }
    }

    #[test]
    fn addresses_and_names_resolve() {
        let d = vec![
            dev("AA:BB:CC:DD:EE:01", "WH-1000XM4"),
            dev("AA:BB:CC:DD:EE:02", "MX Keys"),
            dev("AA:BB:CC:DD:EE:03", "MX Master 3"),
        ];
        assert_eq!(find(&d, "aa:bb:cc:dd:ee:02").unwrap().name, "MX Keys");
        assert_eq!(find(&d, "wh-1000").unwrap().address, "AA:BB:CC:DD:EE:01");
        assert_eq!(
            find(&d, "mx keys").unwrap().address,
            "AA:BB:CC:DD:EE:02",
            "exact beats substring"
        );
        assert!(matches!(find(&d, "mx"), Err(BtError::Ambiguous(_))));
        assert!(matches!(
            find(&d, "AA:BB:CC:DD:EE:09"),
            Err(BtError::NotFound(_))
        ));
        assert!(matches!(find(&d, " "), Err(BtError::BadParams(_))));
        assert_eq!(
            normalize_address("aa:bb:cc:dd:ee:ff").unwrap(),
            "AA:BB:CC:DD:EE:FF"
        );
        assert!(normalize_address("aa:bb:cc:dd:ee").is_none());
    }
}
