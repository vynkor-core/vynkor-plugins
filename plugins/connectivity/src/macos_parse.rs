//! What the macOS tools print. Compiled everywhere so that the tests run on
//! every system.

use serde_json::Value;

use crate::bluetooth::model::{Adapter, BtError, Device};

/// The device of the Wi-Fi port in `networksetup -listallhardwareports`.
pub fn wifi_device(text: &str) -> Option<String> {
    let mut lines = text.lines();
    lines.find(|l| {
        l.strip_prefix("Hardware Port: ")
            .is_some_and(|p| matches!(p.trim(), "Wi-Fi" | "AirPort"))
    })?;
    lines
        .next()?
        .strip_prefix("Device: ")
        .map(|d| d.trim().to_string())
}

/// `Wi-Fi Power (en0): On`
pub fn radio_on(text: &str) -> Option<bool> {
    match text.trim().rsplit(": ").next()? {
        "On" => Some(true),
        "Off" => Some(false),
        _ => None,
    }
}

/// `networksetup -listpreferredwirelessnetworks`: a title, then one
/// tab-indented name per line.
pub fn preferred_networks(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.strip_prefix('\t').or_else(|| l.strip_prefix("    ")))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Signal in dBm to the 0-100 scale NetworkManager uses.
pub fn strength(rssi: i64) -> u8 {
    (2 * (rssi + 100)).clamp(0, 100) as u8
}

/// Channel number and band (1: 2.4 GHz, 2: 5 GHz, 3: 6 GHz) to MHz.
pub fn frequency(channel: i64, band: i64) -> u32 {
    let mhz = match (band, channel) {
        (1, 14) => 2484,
        (1, c) => 2407 + 5 * c,
        (2, c) => 5000 + 5 * c,
        (3, c) => 5950 + 5 * c,
        _ => 0,
    };
    u32::try_from(mhz).unwrap_or(0)
}

/// `system_profiler SPBluetoothDataType -json`.
pub fn bluetooth(json: &[u8]) -> Result<(Adapter, Vec<Device>), BtError> {
    let v: Value = serde_json::from_slice(json)
        .map_err(|e| BtError::Backend(format!("system_profiler: {e}")))?;
    let root = &v["SPBluetoothDataType"][0];
    let controller = &root["controller_properties"];
    if !controller.is_object() {
        return Err(BtError::NoAdapter("this Mac has no Bluetooth".into()));
    }
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let adapter = Adapter {
        name: "Mac".into(),
        // a Mac without Bluetooth says "NULL"
        address: match text(&controller["controller_address"]) {
            a if a == "NULL" => String::new(),
            a => a,
        },
        powered: controller["controller_state"] == "attrib_on",
        discovering: false,
    };
    let mut devices = Vec::new();
    for (key, connected) in [("device_connected", true), ("device_not_connected", false)] {
        // every entry is an object with the device's name as its only key
        let entries = root[key].as_array().into_iter().flatten();
        for (name, d) in entries.filter_map(Value::as_object).flatten() {
            devices.push(Device {
                address: text(&d["device_address"]).to_uppercase(),
                name: name.clone(),
                kind: d["device_minorType"].as_str().map(str::to_lowercase),
                // only known devices are listed at all
                paired: true,
                trusted: true,
                connected,
                battery: battery(d),
                rssi: d["device_rssi"].as_str().and_then(|r| r.parse().ok()),
                path: String::new(),
            });
        }
    }
    Ok((adapter, devices))
}

/// Headphones report every side; the emptiest one is the answer to "how long
/// will it last". The case does not count.
fn battery(d: &Value) -> Option<u8> {
    [
        "device_batteryLevelMain",
        "device_batteryLevelLeft",
        "device_batteryLevelRight",
    ]
    .iter()
    .filter_map(|k| d[k].as_str()?.trim_end_matches('%').trim().parse().ok())
    .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networksetup_output() {
        let ports = "\nHardware Port: Ethernet\nDevice: en5\nEthernet Address: aa\n\n\
                     Hardware Port: Wi-Fi\nDevice: en0\nEthernet Address: bb\n";
        assert_eq!(wifi_device(ports).as_deref(), Some("en0"));
        assert_eq!(wifi_device("Hardware Port: Ethernet\nDevice: en5\n"), None);
        assert_eq!(radio_on("Wi-Fi Power (en0): On\n"), Some(true));
        assert_eq!(radio_on("Wi-Fi Power (en0): Off\n"), Some(false));
        assert_eq!(radio_on("en9 is not a Wi-Fi interface.\n"), None);
        assert_eq!(
            preferred_networks("Preferred networks on en0:\n\tHome\n\tMy: Café 5G\n"),
            ["Home", "My: Café 5G"]
        );
    }

    #[test]
    fn radio_numbers() {
        assert_eq!(strength(-50), 100);
        assert_eq!(strength(-75), 50);
        assert_eq!(strength(-110), 0);
        assert_eq!(frequency(1, 1), 2412);
        assert_eq!(frequency(14, 1), 2484);
        assert_eq!(frequency(36, 2), 5180);
        assert_eq!(frequency(5, 3), 5975);
        assert_eq!(frequency(36, 0), 0);
    }

    #[test]
    fn bluetooth_report() {
        let json = br#"{"SPBluetoothDataType":[{
            "controller_properties":{"controller_address":"AA:BB:CC:00:11:22",
                                     "controller_state":"attrib_on"},
            "device_connected":[{"AirPods":{"device_address":"01:02:03:04:05:06",
                "device_minorType":"Headphones","device_batteryLevelLeft":"80%",
                "device_batteryLevelRight":"74%","device_batteryLevelCase":"10%",
                "device_rssi":"-48"}}],
            "device_not_connected":[{"Magic Mouse":{"device_address":"0A:0B:0C:0D:0E:0F"}}]}]}"#;
        let (a, d) = bluetooth(json).unwrap();
        assert!(a.powered);
        assert_eq!(d.len(), 2);
        assert_eq!((d[0].name.as_str(), d[0].connected), ("AirPods", true));
        assert_eq!(d[0].battery, Some(74));
        assert_eq!(d[0].rssi, Some(-48));
        assert_eq!((d[1].name.as_str(), d[1].connected), ("Magic Mouse", false));
        assert!(matches!(
            bluetooth(br#"{"SPBluetoothDataType":[]}"#),
            Err(BtError::NoAdapter(_))
        ));
    }
}
