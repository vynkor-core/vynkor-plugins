//! Published VDP JSON v1 device descriptors and typed property validation.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MAX_DESCRIPTOR_BYTES: usize = 8 * 1024;
pub(crate) const MAX_DESCRIPTORS: usize = 256;
const MAX_SAFE_INTEGER: i64 = (1_i64 << 53) - 1;

static PROFILES: LazyLock<BTreeMap<String, ProfileDefinition>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../docs/mqtt/vdp-v1/profiles.json"))
        .expect("bundled VDP profile catalog")
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub prefix: String,
}

#[derive(Deserialize)]
struct ProfileDefinition {
    properties: BTreeMap<String, ProfileProperty>,
    #[serde(default)]
    commands: Vec<String>,
}

#[derive(Deserialize)]
struct ProfileProperty {
    #[serde(rename = "type")]
    value_type: ValueType,
    access: Access,
    semantic: String,
    unit: Option<String>,
    minimum: Option<f64>,
    maximum: Option<f64>,
    #[serde(default)]
    choices: Vec<String>,
    #[serde(default)]
    optional: bool,
    #[serde(default)]
    telemetry_required: bool,
}

impl ProfileProperty {
    fn matches(&self, property: &Property) -> bool {
        self.value_type == property.value_type
            && self.access == property.access
            && Some(self.semantic.as_str()) == property.semantic.as_deref()
            && self.unit == property.unit
            && self
                .minimum
                .is_none_or(|value| Some(value) == property.minimum)
            && self
                .maximum
                .is_none_or(|value| Some(value) == property.maximum)
            && self.choices.len() == property.choices.len()
            && self
                .choices
                .iter()
                .all(|choice| property.choices.contains(choice))
            && (!self.telemetry_required || property.telemetry.is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Descriptor {
    pub v: u32,
    pub device_id: String,
    pub properties: Vec<Property>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<Profile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<Command>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub streams: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Command {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Property {
    pub name: String,
    #[serde(rename = "type")]
    pub value_type: ValueType,
    pub access: Access,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetryBinding>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryBinding {
    pub stream: String,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueType {
    Boolean,
    Integer,
    Number,
    String,
    Enum,
    Object,
    Array,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Read,
    ReadWrite,
}

impl Descriptor {
    pub(crate) fn parse(payload: &[u8], device_id: &str) -> Result<Self, String> {
        if payload.len() > MAX_DESCRIPTOR_BYTES {
            return Err("descriptor exceeds 8 KiB".into());
        }
        let descriptor: Self = serde_json::from_slice(payload).map_err(|e| e.to_string())?;
        descriptor.validate(device_id)?;
        Ok(descriptor)
    }

    pub(crate) fn validate(&self, device_id: &str) -> Result<(), String> {
        if self.v != 1 || self.device_id != device_id || !valid_name(device_id) {
            return Err("wrong VDP version or device identity".into());
        }
        unique(self.properties.iter().map(|p| p.name.as_str()), 64)?;
        unique(self.commands.iter().map(|c| c.name.as_str()), 32)?;
        unique(self.streams.iter().map(String::as_str), 16)?;
        for command in &self.commands {
            if command
                .description
                .as_deref()
                .is_some_and(|text| !short_text(text, 256))
            {
                return Err(format!("invalid description of {}", command.name));
            }
            if command
                .input_schema
                .as_ref()
                .is_some_and(|schema| schema["type"] != "object")
            {
                return Err(format!(
                    "input_schema for {} must describe an object",
                    command.name
                ));
            }
        }
        for property in &self.properties {
            property.validate()?;
            if let Some(binding) = &property.telemetry {
                if !self.streams.contains(&binding.stream) || !valid_pointer(&binding.path) {
                    return Err(format!("invalid telemetry binding for {}", property.name));
                }
            }
        }
        if self.advertises("toggle_property")
            && !self
                .properties
                .iter()
                .any(|p| p.value_type == ValueType::Boolean && p.access == Access::ReadWrite)
        {
            return Err("toggle_property requires a writable boolean property".into());
        }
        self.validate_profiles()
    }

    fn validate_profiles(&self) -> Result<(), String> {
        let mut seen = BTreeSet::new();
        if self.profiles.len() > 16 {
            return Err("too many VDP profiles".into());
        }
        for profile in &self.profiles {
            let Profile { id, prefix } = profile;
            if !valid_name(id) || !valid_name(prefix) || !seen.insert((id, prefix)) {
                return Err("invalid or duplicate VDP profile binding".into());
            }
            let Some(definition) = PROFILES.get(id) else {
                continue;
            };
            let mut writable = false;
            for (slot, rule) in &definition.properties {
                let name = format!("{prefix}.{slot}");
                match self.property(&name) {
                    Some(property) if rule.matches(property) => {
                        writable |= property.access == Access::ReadWrite;
                    }
                    None if rule.optional => {}
                    _ => {
                        return Err(format!(
                            "{id} at {prefix}: invalid or missing property {name}"
                        ))
                    }
                }
            }
            for operation in &definition.commands {
                let name = format!("{prefix}.{operation}");
                let command = self
                    .commands
                    .iter()
                    .find(|entry| entry.name == name)
                    .ok_or_else(|| format!("{id} at {prefix}: missing command {name}"))?;
                if command.input_schema.as_ref().is_some_and(|schema| {
                    schema != &serde_json::json!({"type": "object", "maxProperties": 0})
                }) {
                    return Err(format!("{id} at {prefix}: {name} must take no parameters"));
                }
            }
            if !self.advertises("get_property") || (writable && !self.advertises("set_property")) {
                return Err(format!(
                    "{id} at {prefix}: standard property commands are missing"
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn advertises(&self, command: &str) -> bool {
        self.commands.iter().any(|entry| entry.name == command)
    }

    pub(crate) fn is_profile_command(&self, command: &str) -> bool {
        let Some((prefix, operation)) = command.rsplit_once('.') else {
            return false;
        };
        self.profiles.iter().any(|profile| {
            profile.prefix == prefix
                && PROFILES.get(&profile.id).is_some_and(|definition| {
                    definition.commands.iter().any(|name| name == operation)
                })
        })
    }

    pub(crate) fn property(&self, name: &str) -> Option<&Property> {
        self.properties.iter().find(|p| p.name == name)
    }
}

impl Property {
    pub(crate) fn sample<'a>(&self, stream: &str, data: &'a Value) -> Option<&'a Value> {
        self.telemetry
            .as_ref()
            .filter(|binding| binding.stream == stream)
            .and_then(|binding| data.pointer(&binding.path))
            .filter(|value| self.accepts(value))
    }

    fn validate(&self) -> Result<(), String> {
        let numeric = matches!(self.value_type, ValueType::Integer | ValueType::Number);
        let bounds = self.minimum.is_some() || self.maximum.is_some();
        let range_ok = !bounds
            || (numeric
                && self
                    .minimum
                    .zip(self.maximum)
                    .is_none_or(|(lo, hi)| lo <= hi));
        let choices_ok = if self.value_type == ValueType::Enum {
            !self.choices.is_empty()
                && self.choices.len() <= 16
                && self.choices.iter().all(|c| short_text(c, 64))
                && self.choices.iter().collect::<BTreeSet<_>>().len() == self.choices.len()
        } else {
            self.choices.is_empty()
        };
        let metadata_ok = self.semantic.as_deref().is_none_or(valid_name)
            && self.unit.as_deref().is_none_or(|unit| short_text(unit, 32));
        if range_ok && choices_ok && metadata_ok {
            Ok(())
        } else {
            Err(format!("invalid constraints for {}", self.name))
        }
    }

    pub(crate) fn accepts(&self, value: &Value) -> bool {
        let valid_type = match self.value_type {
            ValueType::Boolean => value.is_boolean(),
            ValueType::Integer => value
                .as_i64()
                .is_some_and(|n| (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&n)),
            ValueType::Number => value.is_number(),
            ValueType::String => value.as_str().is_some_and(|s| s.len() <= 1024),
            ValueType::Enum => value
                .as_str()
                .is_some_and(|s| self.choices.iter().any(|c| c == s)),
            ValueType::Object => value.is_object(),
            ValueType::Array => value.is_array(),
        };
        valid_type
            && value.as_f64().is_none_or(|v| {
                self.minimum.is_none_or(|min| v >= min) && self.maximum.is_none_or(|max| v <= max)
            })
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

fn unique<'a>(names: impl Iterator<Item = &'a str>, max: usize) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !valid_name(name) || !seen.insert(name) || seen.len() > max {
            return Err("invalid, duplicate or too many descriptor names".into());
        }
    }
    Ok(())
}

fn short_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn valid_pointer(path: &str) -> bool {
    if !short_text(path, 192) || !path.starts_with('/') {
        return false;
    }
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const EXAMPLE: &[u8] =
        include_bytes!("../../../docs/mqtt/vdp-v1/examples/room-controller.json");

    #[test]
    fn example_exposes_mixed_properties_and_checks_their_types() {
        let descriptor = Descriptor::parse(EXAMPLE, "room-controller-72").unwrap();
        assert!(!descriptor
            .property("air.temperature")
            .unwrap()
            .accepts(&json!("20")));
        let speed = descriptor.property("fan.speed").unwrap();
        assert_eq!(speed.access, Access::ReadWrite);
        assert!(speed.accepts(&json!(2)));
        assert!(!speed.accepts(&json!(101)));
        assert!(!speed.accepts(&json!(2.5)));
        assert!(descriptor
            .property("fan.mode")
            .unwrap()
            .accepts(&json!("auto")));
        assert!(!descriptor
            .property("fan.mode")
            .unwrap()
            .accepts(&json!("turbo")));
    }

    #[test]
    fn descriptor_checks_identity_version_uniqueness_and_bindings() {
        assert!(Descriptor::parse(EXAMPLE, "different-device").is_err());
        let mut value: Value = serde_json::from_slice(EXAMPLE).unwrap();
        value["v"] = json!(2);
        assert!(Descriptor::parse(value.to_string().as_bytes(), "room-controller-72").is_err());
        value["v"] = json!(1);
        value["properties"][1]["name"] = value["properties"][0]["name"].clone();
        assert!(Descriptor::parse(value.to_string().as_bytes(), "room-controller-72").is_err());
        value["properties"][1]["name"] = json!("air.humidity");
        value["properties"][1]["telemetry"]["stream"] = json!("unknown");
        assert!(Descriptor::parse(value.to_string().as_bytes(), "room-controller-72").is_err());
    }
    #[test]
    fn known_profiles_require_the_catalog_contract() {
        let mut descriptor = Descriptor::parse(EXAMPLE, "room-controller-72").unwrap();
        assert_eq!(descriptor.profiles.len(), 8);
        assert!(descriptor.is_profile_command("shade.open"));
        assert!(!descriptor.is_profile_command("outlet.open"));

        let humidity = descriptor
            .properties
            .iter_mut()
            .find(|p| p.name == "air.humidity")
            .unwrap();
        humidity.unit = Some("Cel".into());
        assert!(descriptor
            .validate("room-controller-72")
            .unwrap_err()
            .contains("air.humidity"));
        let mut descriptor = Descriptor::parse(EXAMPLE, "room-controller-72").unwrap();
        descriptor
            .commands
            .retain(|command| command.name != "shade.stop");
        assert!(descriptor
            .validate("room-controller-72")
            .unwrap_err()
            .contains("shade.stop"));
    }

    #[test]
    fn unknown_profiles_preserve_generic_access_but_duplicate_bindings_fail() {
        let mut descriptor = Descriptor::parse(EXAMPLE, "room-controller-72").unwrap();
        let unknown = Profile {
            id: "vendor.thermostat.2".into(),
            prefix: "office.air".into(),
        };
        descriptor.profiles.push(unknown.clone());
        assert!(descriptor.validate("room-controller-72").is_ok());
        descriptor.profiles.push(unknown);
        assert!(descriptor
            .validate("room-controller-72")
            .unwrap_err()
            .contains("duplicate"));
    }
}
