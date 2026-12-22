//! Request parsing/validation for the `automations` actions.
//! House style: every violation names the offending field.

use serde::Deserialize;
use serde_json::Value;

use crate::store::{ActionSpec, Condition, RuleDoc, Trigger};

pub const MAX_NAME_BYTES: usize = 200;
pub const MAX_CONDITIONS: usize = 8;
pub const MAX_ACTIONS: usize = 8;
pub const MAX_IN_VALUES: usize = 32;
pub const MAX_PARAMS_BYTES: usize = 32 * 1024;

#[derive(Debug)]
pub enum AutomationRequest {
    /// Create (no id) or update (id present) one rule.
    RuleSet {
        doc: Box<RuleDoc>,
    },
    RuleGet {
        id: String,
    },
    RuleList,
    /// Delete; also used to retract a confirmation-pending rule.
    RuleDelete {
        id: String,
    },
    RuleEnable {
        id: String,
        enabled: bool,
    },
    RuleHistory {
        id: String,
    },
    /// Dry run of a stored rule (`id`) or an unsaved one (`rule`) against
    /// `payload`.
    RuleTest {
        target: TestTarget,
        payload: Value,
        event_type: Option<String>,
    },
}

#[derive(Debug)]
pub enum TestTarget {
    Stored(String),
    Draft(Box<RuleDoc>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetParams {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    trigger: Trigger,
    #[serde(default)]
    conditions: Vec<Condition>,
    #[serde(default)]
    any_conditions: Vec<Condition>,
    #[serde(default)]
    action: Option<ActionSpec>,
    #[serde(default)]
    actions: Vec<ActionSpec>,
    #[serde(default)]
    requires_confirmation: bool,
    #[serde(default)]
    cooldown_ms: u64,
    active_between: Option<crate::store::TimeWindow>,
}

fn default_true() -> bool {
    true
}

fn want_id(body: &Value) -> Result<String, String> {
    body.get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing required field: id".to_string())
}

fn validate_conditions(field: &str, conditions: &[Condition]) -> Result<(), String> {
    if conditions.len() > MAX_CONDITIONS {
        return Err(format!("params.{field} exceeds {MAX_CONDITIONS} entries"));
    }
    for c in conditions {
        if !c.path.starts_with('/') && !c.path.is_empty() {
            return Err(format!(
                "params.{field}.path {:?} must be a JSON pointer starting with '/'",
                c.path
            ));
        }
        if c.operator_count() != 1 {
            return Err(format!(
                "params.{field} for path {:?} needs exactly one of equals, not_equals, \
                 exists, gt, gte, lt, lte, in, contains",
                c.path
            ));
        }
        if c.equals.as_ref().is_some_and(Value::is_null) {
            return Err(format!(
                "params.{field}.equals must not be null for path {:?} — use exists",
                c.path
            ));
        }
        if let Some(set) = &c.one_of {
            if set.is_empty() || set.len() > MAX_IN_VALUES {
                return Err(format!(
                    "params.{field}.in for path {:?} must have 1..={MAX_IN_VALUES} values",
                    c.path
                ));
            }
        }
    }
    Ok(())
}

/// Validate the caller-supplied parts of a rule. Storage-owned fields
/// (`last_fired_ms`, `last_error`, `fire_count`, `history`, timestamps) are
/// managed by the engine.
fn validate(doc: &RuleDoc) -> Result<(), String> {
    if doc.name.len() > MAX_NAME_BYTES {
        return Err(format!("params.name exceeds {MAX_NAME_BYTES} bytes"));
    }
    let trigger_event = &doc.trigger.event_type;
    if trigger_event.is_empty() || trigger_event.len() > 200 {
        return Err("params.trigger.event_type must be 1..=200 chars".to_string());
    }
    if !trigger_event
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '*'))
    {
        return Err("params.trigger.event_type may only contain [A-Za-z0-9._-*]".to_string());
    }
    if trigger_event == "*" {
        return Err(
            "params.trigger.event_type \"*\" would fire on every event; name a type or a \
             family such as plugin.presence.*"
                .to_string(),
        );
    }
    validate_conditions("conditions", &doc.conditions)?;
    validate_conditions("any_conditions", &doc.any_conditions)?;
    if doc.actions.is_empty() || doc.actions.len() > MAX_ACTIONS {
        return Err(format!(
            "params.actions must have 1..={MAX_ACTIONS} entries (or give one params.action)"
        ));
    }
    for a in &doc.actions {
        if a.target_action.is_empty() || a.target_action.len() > 128 {
            return Err("params.actions.target_action must be 1..=128 chars".to_string());
        }
        if a.target_action.starts_with("rule_") {
            return Err(format!(
                "params.actions.target_action {:?}: a rule may not change rules",
                a.target_action
            ));
        }
        if !a.params_json.is_object() && !a.params_json.is_null() {
            return Err(format!(
                "params.actions.params_json for {:?} must be an object",
                a.target_action
            ));
        }
        if serde_json::to_vec(&a.params_json)
            .map(|v| v.len())
            .unwrap_or(usize::MAX)
            > MAX_PARAMS_BYTES
        {
            return Err(format!(
                "params.actions.params_json for {:?} exceeds 32 KiB",
                a.target_action
            ));
        }
    }
    Ok(())
}

/// Parse and validate a rule definition (`rule_set` params, or the `rule`
/// of `rule_test`).
pub fn parse_rule(body: Value) -> Result<RuleDoc, String> {
    let p: SetParams = serde_json::from_value(body).map_err(|e| {
        format!(
            "invalid rule, expected {{id?, name?, enabled?, trigger{{event_type}}, \
             conditions?[], any_conditions?[], action{{target_action, params_json}} or \
             actions[], requires_confirmation?, cooldown_ms?}}: {e}"
        )
    })?;
    if let Some(window) = &p.active_between {
        window.validate()?;
    }
    let mut actions = p.actions;
    match (p.action, actions.is_empty()) {
        (Some(a), true) => actions.push(a),
        (Some(_), false) => {
            return Err("params: give either action or actions, not both".to_string())
        }
        (None, _) => {}
    }
    for a in &mut actions {
        if a.params_json.is_null() {
            a.params_json = Value::Object(Default::default());
        }
    }
    let now = crate::store::now_ms();
    let doc = RuleDoc {
        id: p.id.unwrap_or_default(),
        name: p.name.trim().to_string(),
        enabled: p.enabled,
        trigger: p.trigger,
        conditions: p.conditions,
        any_conditions: p.any_conditions,
        actions,
        action: None,
        requires_confirmation: p.requires_confirmation,
        cooldown_ms: p.cooldown_ms,
        active_between: p.active_between,
        last_fired_ms: 0,
        last_error: String::new(),
        fire_count: 0,
        history: Vec::new(),
        created_at_ms: now,
        updated_at_ms: now,
    };
    validate(&doc)?;
    Ok(doc)
}

pub fn parse_request(action: &str, params_json: &[u8]) -> Result<AutomationRequest, String> {
    let body: Value = if params_json.iter().all(u8::is_ascii_whitespace) {
        Value::Object(Default::default())
    } else {
        serde_json::from_slice(params_json)
            .map_err(|e| format!("invalid JSON params for {action}: {e}"))?
    };
    match action {
        "rule_set" => Ok(AutomationRequest::RuleSet {
            doc: Box::new(parse_rule(body)?),
        }),
        "rule_get" => Ok(AutomationRequest::RuleGet {
            id: want_id(&body)?,
        }),
        "rule_list" => Ok(AutomationRequest::RuleList),
        "rule_delete" => Ok(AutomationRequest::RuleDelete {
            id: want_id(&body)?,
        }),
        "rule_enable" => Ok(AutomationRequest::RuleEnable {
            id: want_id(&body)?,
            enabled: body
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or("missing required field: enabled (boolean)")?,
        }),
        "rule_history" => Ok(AutomationRequest::RuleHistory {
            id: want_id(&body)?,
        }),
        "rule_test" => {
            let target = match (body.get("id"), body.get("rule")) {
                (Some(_), None) => TestTarget::Stored(want_id(&body)?),
                (None, Some(rule)) => TestTarget::Draft(Box::new(parse_rule(rule.clone())?)),
                _ => return Err("rule_test needs exactly one of id or rule".to_string()),
            };
            let event_type = match body.get("event_type") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                Some(_) => return Err("params.event_type must be a non-empty string".into()),
            };
            Ok(AutomationRequest::RuleTest {
                target,
                payload: body.get("payload").cloned().unwrap_or(Value::Null),
                event_type,
            })
        }
        other => Err(format!("unknown action: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base_rule(v: Value) -> Value {
        let mut merged = json!({
            "trigger": {"event_type": "plugin.calendar.due"},
            "action": {"target_action": "notify_send", "params_json": {"message": "m"}}
        });
        let (Some(a), Some(b)) = (merged.as_object_mut(), v.as_object()) else {
            unreachable!()
        };
        for (k, val) in b {
            if val.is_null() {
                a.remove(k);
            } else {
                a.insert(k.clone(), val.clone());
            }
        }
        merged
    }

    fn set(v: Value) -> Result<RuleDoc, String> {
        match parse_request("rule_set", &serde_json::to_vec(&base_rule(v)).unwrap())? {
            AutomationRequest::RuleSet { doc } => Ok(*doc),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn single_action_becomes_actions() {
        let doc = set(json!({})).unwrap();
        assert!(doc.id.is_empty() && doc.enabled && doc.conditions.is_empty());
        assert_eq!(doc.actions.len(), 1);
        assert!(doc.action.is_none());
    }

    #[test]
    fn multiple_actions() {
        let doc = set(json!({"action": null, "actions": [
            {"target_action": "home_set", "params_json": {"device": "lamp", "command": "off"}},
            {"target_action": "notify_send"}
        ]}))
        .unwrap();
        assert_eq!(doc.actions.len(), 2);
        assert_eq!(doc.actions[1].params_json, json!({}));
        let err = set(json!({"actions": [{"target_action": "x"}]})).unwrap_err();
        assert!(err.contains("not both"), "{err}");
        let err = set(json!({"action": null})).unwrap_err();
        assert!(err.contains("1..=8"), "{err}");
        let err = set(json!({"action": {"target_action": "rule_delete"}})).unwrap_err();
        assert!(err.contains("may not change rules"), "{err}");
    }

    #[test]
    fn trigger_rules() {
        assert!(set(json!({"trigger": {"event_type": "plugin.presence.*"}})).is_ok());
        let err = set(json!({"trigger": {"event_type": "*"}})).unwrap_err();
        assert!(err.contains("every event"), "{err}");
        let err = set(json!({"trigger": {"event_type": "bad type!"}})).unwrap_err();
        assert!(err.contains("event_type"), "{err}");
    }

    #[test]
    fn condition_rules() {
        assert!(set(json!({"conditions": [{"path": "/x", "gt": 3}],
                           "any_conditions": [{"path": "/w", "in": ["a", "b"]}]}))
        .is_ok());
        for (bad, want) in [
            (json!([{"path": "nopath", "equals": 1}]), "JSON pointer"),
            (json!([{"path": "/x", "equals": null}]), "use exists"),
            (json!([{"path": "/x"}]), "exactly one"),
            (json!([{"path": "/x", "gt": 1, "lt": 3}]), "exactly one"),
            (json!([{"path": "/x", "in": []}]), "1..=32"),
            (json!([{"path": "/x", "matches": "re"}]), "unknown field"),
        ] {
            let err = set(json!({ "conditions": bad })).unwrap_err();
            assert!(err.contains(want), "{want}: {err}");
        }
    }

    #[test]
    fn other_actions() {
        assert!(parse_request("rule_get", b"{}").unwrap_err().contains("id"));
        assert!(matches!(
            parse_request("rule_delete", br#"{"id":"7"}"#).unwrap(),
            AutomationRequest::RuleDelete { id } if id == "7"
        ));
        assert!(matches!(
            parse_request("rule_enable", br#"{"id":"7","enabled":false}"#).unwrap(),
            AutomationRequest::RuleEnable { enabled: false, .. }
        ));
        assert!(parse_request("rule_enable", br#"{"id":"7"}"#)
            .unwrap_err()
            .contains("enabled"));
        assert!(matches!(
            parse_request("rule_list", b"").unwrap(),
            AutomationRequest::RuleList
        ));
        let t = parse_request("rule_test", br#"{"id":"3","payload":{"a":1}}"#).unwrap();
        assert!(
            matches!(t, AutomationRequest::RuleTest { target: TestTarget::Stored(ref id), .. } if id == "3")
        );
        let draft = json!({"rule": base_rule(json!({})), "payload": {}});
        assert!(matches!(
            parse_request("rule_test", draft.to_string().as_bytes()).unwrap(),
            AutomationRequest::RuleTest {
                target: TestTarget::Draft(_),
                ..
            }
        ));
        assert!(parse_request("rule_test", br#"{"payload":{}}"#)
            .unwrap_err()
            .contains("exactly one"));
        assert!(parse_request("rule_frobnicate", b"{}")
            .unwrap_err()
            .contains("unknown action"));
    }
}
