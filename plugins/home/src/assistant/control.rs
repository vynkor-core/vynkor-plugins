use super::{State, BAD};
use serde_json::{json, Value};
use std::collections::HashSet;

// Only literal service paths may leave this module.
const SERVICES: &[(&str, &str, &str)] = &[
    ("light", "on", "light/turn_on"),
    ("light", "off", "light/turn_off"),
    ("light", "toggle", "light/toggle"),
    ("switch", "on", "switch/turn_on"),
    ("switch", "off", "switch/turn_off"),
    ("switch", "toggle", "switch/toggle"),
    ("fan", "on", "fan/turn_on"),
    ("fan", "off", "fan/turn_off"),
    ("fan", "toggle", "fan/toggle"),
    ("input_boolean", "on", "input_boolean/turn_on"),
    ("input_boolean", "off", "input_boolean/turn_off"),
    ("input_boolean", "toggle", "input_boolean/toggle"),
    ("humidifier", "on", "humidifier/turn_on"),
    ("humidifier", "off", "humidifier/turn_off"),
    ("media_player", "on", "media_player/turn_on"),
    ("media_player", "off", "media_player/turn_off"),
    ("media_player", "toggle", "media_player/toggle"),
    ("climate", "on", "climate/turn_on"),
    ("climate", "off", "climate/turn_off"),
    ("water_heater", "on", "water_heater/turn_on"),
    ("water_heater", "off", "water_heater/turn_off"),
    ("siren", "on", "siren/turn_on"),
    ("siren", "off", "siren/turn_off"),
    ("group", "on", "homeassistant/turn_on"),
    ("group", "off", "homeassistant/turn_off"),
    ("group", "toggle", "homeassistant/toggle"),
    ("cover", "open", "cover/open_cover"),
    ("cover", "close", "cover/close_cover"),
    ("cover", "stop", "cover/stop_cover"),
    ("cover", "set", "cover/set_cover_position"),
    ("valve", "open", "valve/open_valve"),
    ("valve", "close", "valve/close_valve"),
    ("valve", "stop", "valve/stop_valve"),
    ("valve", "set", "valve/set_valve_position"),
    ("light", "set", "light/turn_on"),
    ("media_player", "set", "media_player/volume_set"),
    ("climate", "set", "climate/set_temperature"),
    ("water_heater", "set", "water_heater/set_temperature"),
    ("button", "press", "button/press"),
    ("input_button", "press", "input_button/press"),
    ("lock", "lock", "lock/lock"),
    ("lock", "unlock", "lock/unlock"),
    ("lock", "on", "lock/lock"),
    ("lock", "off", "lock/unlock"),
    ("lock", "open", "lock/open"),
    ("lock", "close", "lock/lock"),
    (
        "alarm_control_panel",
        "on",
        "alarm_control_panel/alarm_arm_away",
    ),
    (
        "alarm_control_panel",
        "off",
        "alarm_control_panel/alarm_disarm",
    ),
    ("scene", "on", "scene/turn_on"),
    ("script", "on", "script/turn_on"),
];

pub fn actions(domain: &str) -> Vec<&'static str> {
    SERVICES
        .iter()
        .filter(|s| s.0 == domain)
        .map(|s| s.1)
        .collect()
}

pub fn sensitive(entity: &State, states: &[State], extra: &HashSet<String>) -> bool {
    let mut stack = vec![entity];
    let mut seen = HashSet::new();
    while let Some(s) = stack.pop() {
        if !seen.insert(s.entity_id.as_str()) {
            continue;
        }
        let d = s.domain();
        if matches!(
            d,
            "lock"
                | "alarm_control_panel"
                | "siren"
                | "valve"
                | "water_heater"
                | "scene"
                | "script"
        ) || (d == "cover"
            && matches!(
                s.attributes["device_class"].as_str(),
                Some("garage" | "gate" | "garage_door" | "door")
            ))
            || extra.contains(&s.entity_id)
            || extra.contains(d)
            || extra.contains(&s.name().to_lowercase())
        {
            return true;
        }
        if d == "group" || s.attributes.get("entity_id").is_some() {
            let Some(ids) = s.attributes["entity_id"]
                .as_array()
                .filter(|a| !a.is_empty())
            else {
                return true;
            };
            for id in ids {
                let Some(child) = states.iter().find(|c| id == &c.entity_id) else {
                    return true;
                };
                stack.push(child)
            }
        }
    }
    false
}

// Check every target before sending a single area request. Older integrations
// may omit these lists, in which case the domain service table still applies.
pub fn check_settings(target: &State, p: &Value) -> Result<(), String> {
    let attrs = &target.attributes;
    if let Some(modes) = attrs["supported_color_modes"].as_array() {
        for key in [
            "brightness",
            "brightness_percent",
            "color",
            "color_temp_kelvin",
        ] {
            if p.get(key).is_some()
                && !modes
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|mode| match key {
                        "color" => matches!(mode, "hs" | "xy" | "rgb" | "rgbw" | "rgbww"),
                        "color_temp_kelvin" => mode == "color_temp",
                        _ => !matches!(mode, "onoff" | "unknown"),
                    })
            {
                return Err(format!(
                    "ERR_HOME_UNSUPPORTED: {} does not support {key}, check home_devices",
                    target.entity_id
                ));
            }
        }
    }
    if let (Some(mode), Some(modes)) = (p.get("hvac_mode"), attrs["hvac_modes"].as_array()) {
        if !modes.contains(mode) {
            return Err(format!(
                "ERR_HOME_UNSUPPORTED: choose an hvac_mode listed for {}",
                target.entity_id
            ));
        }
    }
    Ok(())
}

pub fn service(domain: &str, p: &Value) -> Result<(&'static str, Value), String> {
    let action = p["command"].as_str().ok_or(BAD)?;
    let mut path = SERVICES
        .iter()
        .find(|s| s.0 == domain && s.1 == action)
        .map(|s| s.2)
        .ok_or("ERR_HOME_ASSISTANT_UNSUPPORTED: choose a listed device action")?;
    let mut data = json!({});
    for (k, v) in p.as_object().ok_or(BAD)? {
        let percent = || v.as_u64().filter(|n| *n <= 100).ok_or(BAD);
        match (domain, action, k.as_str()) {
            (_, _, "device" | "room" | "area" | "domain" | "command") => continue,
            ("light", "set" | "on", "brightness_percent" | "brightness") => {
                data["brightness_pct"] = json!(percent()?)
            }
            ("light", "set" | "on", "color") if p.get("color_temp_kelvin").is_none() => {
                let c = v.as_str().ok_or(BAD)?;
                if let Some(hex) = c.strip_prefix('#') {
                    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(BAD.into());
                    }
                    let n = u32::from_str_radix(hex, 16).map_err(|_| BAD)?;
                    data["rgb_color"] = json!([n >> 16, (n >> 8) & 255, n & 255])
                } else if !c.is_empty() && c.chars().all(char::is_alphabetic) {
                    data["color_name"] = v.clone()
                } else {
                    return Err(BAD.into());
                }
            }
            ("light", "set" | "on", "color_temp_kelvin")
                if matches!(v.as_u64(), Some(1000..=40000)) =>
            {
                data[k] = v.clone()
            }
            ("climate" | "water_heater", "set", "temperature") if v.is_number() => {
                data[k] = v.clone()
            }
            ("climate", "set", "hvac_mode")
                if matches!(
                    v.as_str(),
                    Some("off" | "heat" | "cool" | "heat_cool" | "auto" | "dry" | "fan_only")
                ) =>
            {
                if p.get("temperature").is_none() {
                    path = "climate/set_hvac_mode"
                }
                data[k] = v.clone()
            }
            ("cover" | "valve", "set", "position_percent") => data["position"] = json!(percent()?),
            ("media_player", "set", "volume_percent") => {
                data["volume_level"] = json!(percent()? as f64 / 100.0)
            }
            _ => {
                return Err(format!(
                    "ERR_HOME_UNSUPPORTED: check {k} for {domain} {action}"
                ))
            }
        }
    }
    if action == "set" && data == json!({}) {
        return Err(BAD.into());
    }
    Ok((path, data))
}
