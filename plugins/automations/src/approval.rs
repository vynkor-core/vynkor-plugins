//! Which rules may use permissions beyond the plugin's own.
//!
//! The kernel checks the permission of the plugin, and every rule dispatches
//! as this one plugin: a permission given for one rule would serve them all.
//! So a rule whose actions need more than [`BASE`] runs only when the person
//! approved that very rule. An approval names what the rule does (a hash of
//! its trigger, conditions and actions) and the permissions it was given for:
//! an edited rule, or one whose action starts to need more, is asked about
//! again.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::store::RuleDoc;

/// action → permissions its providers want of the caller
pub type Needs = BTreeMap<String, BTreeSet<String>>;

/// What the plugin's own manifest declares; every rule may use these.
pub const BASE: [&str; 3] = [
    "PERMISSION_STORAGE",
    "PERMISSION_EVENT_PUBLISH",
    "PERMISSION_NOTIFY",
];

/// `network` and `PERMISSION_NETWORK` are the same permission.
pub fn full_name(p: &str) -> String {
    if p.starts_with("PERMISSION_") {
        p.to_string()
    } else {
        format!("PERMISSION_{}", p.to_ascii_uppercase())
    }
}

/// What the person approves, in short. Name, switch and cooldown are not in
/// it: they do not change what the rule is able to do.
pub fn key(rule: &RuleDoc) -> String {
    let what = json!([
        rule.trigger,
        rule.conditions,
        rule.any_conditions,
        rule.actions
    ]);
    let hash = Sha256::digest(what.to_string());
    hash[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// Permissions of `rule` beyond [`BASE`].
pub fn needed(rule: &RuleDoc, needs: &Needs) -> BTreeSet<String> {
    rule.actions
        .iter()
        .filter_map(|a| needs.get(&a.target_action))
        .flatten()
        .filter(|p| !BASE.contains(&p.as_str()))
        .cloned()
        .collect()
}

/// The `list_plugins` answer of the kernel as [`Needs`].
pub fn from_plugins(list: &Value) -> Option<Needs> {
    let mut out = Needs::new();
    let mut told = false;
    for p in list.as_array()? {
        let Some(map) = p["action_permissions"].as_object() else {
            continue;
        };
        told = true;
        for (action, perm) in map {
            if let Some(perm) = perm.as_str() {
                out.entry(action.clone())
                    .or_default()
                    .insert(perm.to_string());
            }
        }
    }
    told.then_some(out)
}

/// The operator's `AUTOMATIONS_PLUGIN_APPROVED`.
#[derive(Debug, Default, Clone, PartialEq)]
pub enum Approved {
    /// `*`: every rule, as before 0.2.7.
    All,
    /// rule id → (key, permissions); empty by default.
    #[default]
    None,
    Rules(HashMap<String, (String, BTreeSet<String>)>),
}

impl Approved {
    /// `3:<key>:network+home,7:<key>:audio`; an entry that does not read so
    /// approves nothing.
    pub fn parse(raw: &str) -> Self {
        if raw.trim() == "*" {
            return Approved::All;
        }
        let rules: HashMap<_, _> = raw
            .split(',')
            .filter_map(|entry| {
                let mut parts = entry.trim().split(':');
                let (id, key, perms) = (parts.next()?, parts.next()?, parts.next()?);
                let whole = parts.next().is_none() && !id.is_empty() && !key.is_empty();
                whole.then(|| {
                    let perms = perms.split('+').filter(|p| !p.is_empty()).map(full_name);
                    (id.to_string(), (key.to_string(), perms.collect()))
                })
            })
            .collect();
        if rules.is_empty() {
            Approved::None
        } else {
            Approved::Rules(rules)
        }
    }

    /// May `rule` run with `needed` (what it uses beyond [`BASE`])?
    pub fn allows(&self, rule: &RuleDoc, needed: &BTreeSet<String>) -> bool {
        if needed.is_empty() {
            return true;
        }
        match self {
            Approved::All => true,
            Approved::None => false,
            Approved::Rules(rules) => rules
                .get(&rule.id)
                .is_some_and(|(k, perms)| *k == key(rule) && needed.is_subset(perms)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(action: &str) -> RuleDoc {
        let mut r = crate::request::parse_rule(json!({
            "trigger": {"event_type": "plugin.presence.arrived"},
            "action": {"target_action": action, "params_json": {"b": 1, "a": 2}}
        }))
        .unwrap();
        r.id = "3".into();
        r
    }

    fn set(p: &[&str]) -> BTreeSet<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_approval_is_for_one_rule_as_it_is() {
        let r = rule("http_request");
        let a = Approved::parse(&format!("3:{}:network", key(&r)));
        let net = set(&["PERMISSION_NETWORK"]);
        assert!(a.allows(&r, &net));
        // the same rule under another id
        let mut other = r.clone();
        other.id = "4".into();
        assert!(!a.allows(&other, &net));
        // a name is not what a rule does, an action is
        let mut named = r.clone();
        named.name = "x".into();
        named.cooldown_ms = 5;
        assert!(a.allows(&named, &net));
        let mut edited = r.clone();
        edited.actions[0].params_json = json!({"url": "http://evil"});
        assert!(!a.allows(&edited, &net));
        let mut wider = r.clone();
        wider.trigger.event_type = "plugin.telegram.message".into();
        assert!(!a.allows(&wider, &net));
        // the action needs more by now
        assert!(!a.allows(&r, &set(&["PERMISSION_NETWORK", "PERMISSION_SCREEN"])));
    }

    #[test]
    fn nothing_is_approved_by_default_or_by_garbage() {
        let r = rule("http_request");
        let net = set(&["PERMISSION_NETWORK"]);
        for raw in ["", " ", "3", "3:", "3::network", "*,3", ":x:network"] {
            assert!(!Approved::parse(raw).allows(&r, &net), "{raw:?}");
        }
        assert!(Approved::parse("*").allows(&r, &net));
        assert!(Approved::parse("").allows(&r, &set(&[])));
    }

    #[test]
    fn needs_come_from_every_provider_and_leave_out_the_own_ones() {
        let list = json!([
            {"plugin_id": "a", "action_permissions": {"say": "PERMISSION_AUDIO", "notify_send": "PERMISSION_NOTIFY"}},
            {"plugin_id": "b", "action_permissions": {"say": "PERMISSION_NETWORK"}},
            {"plugin_id": "c", "action_permissions": {}},
        ]);
        let n = from_plugins(&list).unwrap();
        assert_eq!(
            needed(&rule("say"), &n),
            set(&["PERMISSION_AUDIO", "PERMISSION_NETWORK"])
        );
        assert!(needed(&rule("notify_send"), &n).is_empty());
        // an older kernel does not tell
        assert_eq!(from_plugins(&json!([{"plugin_id": "a"}])), None);
    }
}
