//! Plain records the backend fills and the handler serializes.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccessPoint {
    /// Lossy UTF-8 of the SSID bytes; hidden networks are skipped.
    pub ssid: String,
    pub bssid: String,
    /// 0..=100.
    pub strength: u8,
    pub frequency_mhz: u32,
    /// `open`, `wep`, `wpa`, `wpa2`, `wpa3`, `enterprise`, `owe`.
    pub security: String,
    #[serde(skip)]
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SavedNetwork {
    pub ssid: String,
    /// NM profile name (often the SSID, not always).
    pub name: String,
    pub uuid: String,
    pub autoconnect: bool,
    /// Unix seconds NM last activated it; 0 = never.
    pub last_used: u64,
    #[serde(skip)]
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub radio_enabled: bool,
    /// The hardware (rfkill) switch; false means software can't turn it on.
    pub hardware_enabled: bool,
    pub interface: Option<String>,
    /// NM device state name: disconnected, connecting, connected, …
    pub state: String,
    pub ssid: Option<String>,
    pub strength: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WifiError {
    BadParams(String),
    NotFound(String),
    NoDevice(String),
    NeedsSecret(String),
    Backend(String),
}

impl std::fmt::Display for WifiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (code, m) = match self {
            Self::BadParams(m) => ("ERR_WIFI_BAD_PARAMS", m),
            Self::NotFound(m) => ("ERR_WIFI_NOT_FOUND", m),
            Self::NoDevice(m) => ("ERR_WIFI_NO_DEVICE", m),
            Self::NeedsSecret(m) => ("ERR_WIFI_NEEDS_SECRET", m),
            Self::Backend(m) => ("ERR_WIFI_BACKEND", m),
        };
        write!(f, "{code}: {m}")
    }
}

/// NM 802.11 AP flags → one security label.
pub fn security_label(flags: u32, wpa: u32, rsn: u32) -> String {
    const PRIVACY: u32 = 0x1;
    const KEY_MGMT_802_1X: u32 = 0x200;
    const KEY_MGMT_SAE: u32 = 0x400;
    const KEY_MGMT_OWE: u32 = 0x800;
    let label = if (wpa | rsn) & KEY_MGMT_802_1X != 0 {
        "enterprise"
    } else if rsn & KEY_MGMT_SAE != 0 {
        "wpa3"
    } else if rsn & KEY_MGMT_OWE != 0 {
        "owe"
    } else if rsn != 0 {
        "wpa2"
    } else if wpa != 0 {
        "wpa"
    } else if flags & PRIVACY != 0 {
        "wep"
    } else {
        "open"
    };
    label.to_string()
}

/// NM device state number → name.
pub fn device_state(n: u32) -> &'static str {
    match n {
        10 => "unmanaged",
        20 => "unavailable",
        30 => "disconnected",
        40..=90 => "connecting",
        100 => "connected",
        110 => "deactivating",
        120 => "failed",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_labels() {
        assert_eq!(security_label(0, 0, 0), "open");
        assert_eq!(security_label(1, 0, 0), "wep");
        assert_eq!(security_label(1, 0x100, 0), "wpa");
        assert_eq!(security_label(1, 0, 0x188), "wpa2");
        assert_eq!(security_label(1, 0, 0x400), "wpa3");
        assert_eq!(security_label(1, 0, 0x200), "enterprise");
        assert_eq!(security_label(0, 0, 0x800), "owe");
    }

    #[test]
    fn states() {
        assert_eq!(device_state(100), "connected");
        assert_eq!(device_state(70), "connecting");
        assert_eq!(device_state(30), "disconnected");
        assert_eq!(device_state(7), "unknown");
    }
}
