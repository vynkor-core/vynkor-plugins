//! Tools of the device that asks: a phone names what it can do (`flashlight`,
//! `calls`, `sms`, …) in `goal_start.device_tools`, and for this goal the model
//! may call them next to the operator's catalog.
//!
//! The allowlist stays default-deny for everything else. A device can only
//! offer itself: the kernel stamps the caller with the authenticated device id,
//! and every tool is named `<that id>.<capability>`, so no name it sends can
//! reach a plugin of this host or another device. Whatever a call sends out
//! (an SMS, a phone call) is approved on the phone itself.
//!
//! These tools skip the embedding filter: they are few, and the index is shared
//! by all goals while they belong to one device.

use serde_json::Value;

use crate::tools::{merge_from_kernel, Catalog, Source, ToolSpec};

/// `off` ignores what devices offer; only the operator's catalog is used.
pub const DEVICE_TOOLS_ENV: &str = "AGENT_PLUGIN_DEVICE_TOOLS";

pub const MAX_DEVICE_TOOLS: usize = 32;
const NAME_MAX: usize = 32;
const DESCRIPTION_MAX: usize = 1000;
const SCHEMA_MAX: usize = 4096;
pub const NOTE_MAX: usize = 1000;

/// The phone waits up to 27 s for its owner's tap; leave room for the way back.
const TIMEOUT_MS: u32 = 35_000;

pub fn enabled() -> bool {
    std::env::var(DEVICE_TOOLS_ENV).as_deref() != Ok("off")
}

/// A capability as the device described it, before it is tied to a device.
#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

pub fn parse(body: &Value) -> Result<Vec<Offer>, String> {
    let list = match body.get("device_tools") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => return Err("params.device_tools must be an array".into()),
    };
    if list.len() > MAX_DEVICE_TOOLS {
        return Err(format!(
            "params.device_tools exceeds {MAX_DEVICE_TOOLS} tools"
        ));
    }
    let mut out: Vec<Offer> = Vec::with_capacity(list.len());
    for item in list {
        let name = item["name"].as_str().unwrap_or_default();
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
        if name.is_empty() || name.len() > NAME_MAX || !name.bytes().all(plain) {
            return Err(format!(
                "params.device_tools[].name must be 1..{NAME_MAX} chars of [0-9a-z_]"
            ));
        }
        if out.iter().any(|o| o.name == name) {
            return Err(format!("params.device_tools names \"{name}\" twice"));
        }
        let description = item["description"].as_str().unwrap_or_default();
        if description.len() > DESCRIPTION_MAX {
            return Err(format!(
                "params.device_tools \"{name}\": description exceeds {DESCRIPTION_MAX} bytes"
            ));
        }
        let parameters = &item["parameters"];
        if !parameters.is_object() || parameters.to_string().len() > SCHEMA_MAX {
            return Err(format!(
                "params.device_tools \"{name}\": parameters must be a JSON object up to {SCHEMA_MAX} bytes"
            ));
        }
        out.push(Offer {
            name: name.to_string(),
            description: description.to_string(),
            parameters: parameters.clone(),
        });
    }
    Ok(out)
}

/// The device behind a kernel-stamped caller: `dev-1` or `dev-1.plugin`.
fn device_of(caller: &str) -> &str {
    caller.split_once('.').map_or(caller, |(device, _)| device)
}

/// Ties the offers to the device that made them.
pub fn bind(caller: &str, offers: Vec<Offer>) -> Vec<ToolSpec> {
    let device = device_of(caller);
    if device.is_empty() || !enabled() {
        return Vec::new();
    }
    offers
        .into_iter()
        .map(|o| ToolSpec {
            name: format!("{device}.{}", o.name),
            description: o.description,
            parameters: o.parameters,
            requires_confirmation: false,
            risk: "medium".into(),
            timeout_ms: TIMEOUT_MS,
            cooldown_ms: 0,
            max_per_goal: 16,
            source: Source::Device,
        })
        .collect()
}

/// `catalog` with the device's tools, at most `max` in all. A tool the operator
/// already lists keeps the operator's fields and only has its gaps filled.
pub fn join(catalog: &Catalog, offered: &[ToolSpec], full: &Catalog, max: usize) -> Catalog {
    let mut out = catalog.clone();
    out.tools
        .retain(|t| !offered.iter().any(|o| o.name == t.name));
    out.tools.truncate(max.saturating_sub(offered.len()));
    for offer in offered {
        let mut spec = offer.clone();
        if let Some(listed) = full.get(&offer.name) {
            spec = listed.clone();
            merge_from_kernel(&mut spec, offer);
        }
        out.tools.push(spec);
    }
    out
}

/// What the model is told about the device; `note` is the device's own line
/// (what is not allowed there yet).
pub fn guidance(offered: &[ToolSpec], note: &str) -> Option<String> {
    let device = device_of(&offered.first()?.name).to_string();
    let mut text = format!(
        "[DEVICE]\nThe user is writing from their phone. Tools named `{device}.*` act on that \
         phone: use them when the request is about the phone, and for calls, SMS, contacts and \
         the phone's calendar. Requests about the computer go to the other tools. To call or \
         write to a person, find the number in contacts first; if several match, ask. The phone \
         itself asks the user to approve a call or an SMS, so do not ask again in words. Say that \
         something was done only after the tool answered."
    );
    if !note.trim().is_empty() {
        text.push('\n');
        text.push_str(note.trim());
    }
    text.push_str("\n[/DEVICE]");
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn offer(name: &str) -> Value {
        json!({"name": name, "description": "d", "parameters": {"type": "object"}})
    }

    fn catalog(tools: Vec<ToolSpec>) -> Catalog {
        Catalog {
            tools,
            allowed_actions: Vec::new(),
            tools_file_set: false,
        }
    }

    #[test]
    fn a_device_offers_only_itself() {
        // a name cannot carry a target: no dots, no other device, no plugin
        for bad in ["dev-2.sms", "fs_read.x", "SMS", "", "a b", "sms\n"] {
            assert!(
                parse(&json!({"device_tools": [offer(bad)]})).is_err(),
                "{bad:?}"
            );
        }
        let offers = parse(&json!({"device_tools": [offer("secret_get")]})).unwrap();
        let bound = bind("dev-1.chat", offers);
        assert_eq!(bound[0].name, "dev-1.secret_get");
        assert!(bind("", parse(&json!({"device_tools": [offer("sms")]})).unwrap()).is_empty());
    }

    #[test]
    fn oversized_and_repeated_offers_are_refused() {
        let many: Vec<Value> = (0..=MAX_DEVICE_TOOLS)
            .map(|i| offer(&format!("t{i}")))
            .collect();
        assert!(parse(&json!({"device_tools": many})).is_err());
        assert!(parse(&json!({"device_tools": [offer("sms"), offer("sms")]})).is_err());
        assert!(parse(&json!({"device_tools": "sms"})).is_err());
        let long = json!({"name": "sms", "description": "x".repeat(DESCRIPTION_MAX + 1), "parameters": {}});
        assert!(parse(&json!({"device_tools": [long]})).is_err());
        assert!(parse(&json!({"device_tools": [{"name": "sms"}]})).is_err());
        assert!(parse(&json!({})).unwrap().is_empty());
    }

    #[test]
    fn the_operators_rules_and_the_limit_hold() {
        let bound = |names: &[&str]| {
            let list: Vec<Value> = names.iter().map(|n| offer(n)).collect();
            bind("dev-1", parse(&json!({"device_tools": list})).unwrap())
        };
        let mut listed = bound(&["sms"]).remove(0);
        listed.requires_confirmation = true;
        listed.description = "operator's words".into();
        let mut host = listed.clone();
        host.name = "fs_read".into();
        let full = catalog(vec![host.clone(), listed]);
        // the filter dropped the operator's entry; its rules still apply
        let joined = join(&catalog(vec![host]), &bound(&["sms", "geo"]), &full, 64);
        let sms = joined.get("dev-1.sms").unwrap();
        assert!(sms.requires_confirmation);
        assert_eq!(sms.description, "operator's words");
        assert_eq!(joined.tools.len(), 3);

        let small = join(&full, &bound(&["geo", "calls"]), &full, 3);
        assert_eq!(small.tools.len(), 3);
        assert!(small.get("dev-1.geo").is_some() && small.get("dev-1.calls").is_some());
    }

    #[test]
    fn the_note_of_the_phone_reaches_the_model() {
        let sms = bind(
            "dev-1",
            parse(&json!({"device_tools": [offer("sms")]})).unwrap(),
        );
        let text = guidance(&sms, "Not allowed yet: contacts.").unwrap();
        assert!(text.contains("`dev-1.*`") && text.contains("Not allowed yet: contacts."));
        assert!(guidance(&[], "x").is_none());
    }
}
