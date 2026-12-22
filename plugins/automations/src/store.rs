//! Rule types and their storage over the `database` plugin — same
//! thin-schema contract as `notes`/`calendar`: kernel-routed actions only,
//! private namespace stamped by the kernel's `caller_plugin_id`.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Kernel;

/// Counter key backing rule ids (atomic via `db_incr`).
pub const NEXT_ID_KEY: &str = "meta:next_id";
/// Key prefix for rule documents: `rule:<id>` → JSON [`RuleDoc`].
pub const KEY_PREFIX: &str = "rule:";
pub const MAX_RULES: usize = 200;
/// Fires kept per rule for `rule_history`.
pub const MAX_HISTORY: usize = 10;

/// One check against the event payload: a JSON pointer plus exactly one
/// operator. Stored rules from 0.1 (`{path, equals}`) read unchanged.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    /// JSON pointer into the event payload, e.g. `/battery_level` (`""` =
    /// whole payload).
    pub path: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub equals: Option<Value>,
    /// Holds when the value differs — a missing value counts as different.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub not_equals: Option<Value>,
    /// `true`: the path is present (even as null); `false`: it is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exists: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gt: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gte: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lt: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lte: Option<f64>,
    /// The value equals one of these.
    #[serde(default, rename = "in", skip_serializing_if = "Option::is_none")]
    pub one_of: Option<Vec<Value>>,
    /// A string value contains this text, or an array value contains this
    /// string as an element.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
}

/// A field that is present is `Some`, even when it is `null` — so
/// `"equals": null` is caught by validation instead of reading as absent.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

impl Condition {
    /// How many operators are set (valid conditions have exactly one).
    pub fn operator_count(&self) -> usize {
        [
            self.equals.is_some(),
            self.not_equals.is_some(),
            self.exists.is_some(),
            self.gt.is_some(),
            self.gte.is_some(),
            self.lt.is_some(),
            self.lte.is_some(),
            self.one_of.is_some(),
            self.contains.is_some(),
        ]
        .iter()
        .filter(|b| **b)
        .count()
    }

    pub fn holds(&self, payload: &Value) -> bool {
        let actual = if self.path.is_empty() {
            Some(payload)
        } else {
            payload.pointer(&self.path)
        };
        let num = || actual.and_then(Value::as_f64);
        if let Some(v) = &self.equals {
            return actual == Some(v);
        }
        if let Some(v) = &self.not_equals {
            return actual != Some(v);
        }
        if let Some(want) = self.exists {
            return actual.is_some() == want;
        }
        if let Some(x) = self.gt {
            return num().is_some_and(|n| n > x);
        }
        if let Some(x) = self.gte {
            return num().is_some_and(|n| n >= x);
        }
        if let Some(x) = self.lt {
            return num().is_some_and(|n| n < x);
        }
        if let Some(x) = self.lte {
            return num().is_some_and(|n| n <= x);
        }
        if let Some(set) = &self.one_of {
            return actual.is_some_and(|a| set.contains(a));
        }
        if let Some(needle) = &self.contains {
            return match actual {
                Some(Value::String(s)) => s.contains(needle.as_str()),
                Some(Value::Array(items)) => {
                    items.iter().any(|i| i.as_str() == Some(needle.as_str()))
                }
                _ => false,
            };
        }
        false
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trigger {
    /// Kernel event type as delivered, e.g. `plugin.calendar.due`, or a
    /// pattern with `*` (`plugin.presence.*`). Must be covered by the
    /// operator's `AUTOMATIONS_PLUGIN_EVENT_TYPES`.
    pub event_type: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionSpec {
    /// Kernel-routed action to dispatch when the rule fires.
    pub target_action: String,
    /// Params for the target action; string values may hold
    /// `{{/json/pointer}}` placeholders (see `template`).
    #[serde(default)]
    pub params_json: Value,
}

/// One fire, newest last in [`RuleDoc::history`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FireRecord {
    pub at_ms: i64,
    pub event_type: String,
    /// `dispatched`, `held` (requires_confirmation) or `failed`.
    pub outcome: String,
    /// Actions that completed before a failure (all of them on success).
    #[serde(default)]
    pub actions_done: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// An inclusive start and exclusive end in local wall-clock time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeWindow {
    pub start: String,
    pub end: String,
    pub timezone: String,
}

impl TimeWindow {
    fn parsed(&self) -> Result<(chrono::NaiveTime, chrono::NaiveTime, chrono_tz::Tz), String> {
        let parse = |value: &str| {
            if value.len() != 5 {
                return Err("active_between times must use HH:MM".into());
            }
            chrono::NaiveTime::parse_from_str(value, "%H:%M")
                .map_err(|_| "active_between times must use HH:MM".to_string())
        };
        let start = parse(&self.start)?;
        let end = parse(&self.end)?;
        if start == end {
            return Err("active_between start and end must differ".into());
        }
        let zone = self
            .timezone
            .parse()
            .map_err(|_| "active_between requires an IANA timezone")?;
        Ok((start, end, zone))
    }

    pub fn validate(&self) -> Result<(), String> {
        self.parsed().map(|_| ())
    }

    fn contains(&self, now_ms: i64) -> bool {
        let (Ok((start, end, zone)), Some(now)) = (
            self.parsed(),
            chrono::DateTime::from_timestamp_millis(now_ms),
        ) else {
            return false;
        };
        let local = now.with_timezone(&zone).time();
        if start < end {
            (start..end).contains(&local)
        } else {
            local >= start || local < end
        }
    }
}

/// One automation rule. Stored under `rule:<id>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleDoc {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub enabled: bool,
    pub trigger: Trigger,
    /// All must hold (AND). Empty = always.
    #[serde(default)]
    pub conditions: Vec<Condition>,
    /// When non-empty, at least one must hold (OR), on top of `conditions`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub any_conditions: Vec<Condition>,
    /// Dispatched in order; the first failure stops the rest.
    #[serde(default)]
    pub actions: Vec<ActionSpec>,
    /// 0.1 rules stored a single action here; [`RuleDoc::normalize`] moves
    /// it into `actions` on read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ActionSpec>,
    /// When set, the rule never auto-dispatches; it publishes a
    /// `needs_confirmation` event instead and the operator re-enables it via
    /// `rule_set` after review.
    #[serde(default)]
    pub requires_confirmation: bool,
    /// Minimum ms between fires (`0` = fire on every matching event).
    #[serde(default)]
    pub cooldown_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_between: Option<TimeWindow>,
    #[serde(default)]
    pub last_fired_ms: i64,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub fire_count: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<FireRecord>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl RuleDoc {
    /// Fold the 0.1 single `action` into `actions`.
    pub fn normalize(mut self) -> Self {
        if let Some(a) = self.action.take() {
            if self.actions.is_empty() {
                self.actions.push(a);
            }
        }
        self
    }

    /// `conditions` all hold and, if any are given, one of `any_conditions`.
    pub fn conditions_hold(&self, payload: &Value) -> bool {
        self.conditions.iter().all(|c| c.holds(payload))
            && (self.any_conditions.is_empty()
                || self.any_conditions.iter().any(|c| c.holds(payload)))
    }

    pub fn time_window_ok(&self, now_ms: i64) -> bool {
        self.active_between
            .as_ref()
            .is_none_or(|window| window.contains(now_ms))
    }

    /// Cooldown satisfied relative to `now_ms`?
    pub fn cooldown_ok(&self, now_ms: i64) -> bool {
        self.cooldown_ms == 0 || now_ms - self.last_fired_ms >= self.cooldown_ms as i64
    }

    pub fn matches_event(&self, event_type: &str) -> bool {
        crate::pattern::matches(&self.trigger.event_type, event_type)
    }

    pub fn record(&mut self, fire: FireRecord) {
        self.history.push(fire);
        let extra = self.history.len().saturating_sub(MAX_HISTORY);
        self.history.drain(..extra);
    }
}

pub struct Db {
    kernel: Arc<dyn Kernel>,
    timeout_ms: u32,
}

impl Db {
    pub fn new(kernel: Arc<dyn Kernel>, timeout_ms: u32) -> Self {
        Self { kernel, timeout_ms }
    }

    async fn call(&self, action: &str, params: Value) -> Result<Value, String> {
        self.kernel.call(action, params, self.timeout_ms).await
    }

    pub async fn next_id(&self) -> Result<u64, String> {
        let v = self
            .call("db_incr", serde_json::json!({"key": NEXT_ID_KEY}))
            .await?;
        v.get("value")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("database.db_incr returned unexpected payload: {v}"))
    }

    pub async fn put(&self, rule: &RuleDoc) -> Result<(), String> {
        let key = format!("{KEY_PREFIX}{}", rule.id);
        let v = self
            .call("db_set", serde_json::json!({"key": key, "value": rule}))
            .await?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(format!("database.db_set returned unexpected payload: {v}"));
        }
        Ok(())
    }

    pub async fn list(&self) -> Result<Vec<RuleDoc>, String> {
        let v = self
            .call("db_keys", serde_json::json!({"prefix": KEY_PREFIX}))
            .await?;
        let keys: Vec<String> = v
            .get("keys")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("database.db_keys returned unexpected payload: {v}"))?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let v = self
            .call("db_batch_get", serde_json::json!({"keys": keys}))
            .await?;
        let values = v
            .get("values")
            .and_then(Value::as_object)
            .ok_or_else(|| format!("database.db_batch_get returned unexpected payload: {v}"))?;
        Ok(values
            .values()
            .filter_map(|value| serde_json::from_value::<RuleDoc>(value.clone()).ok())
            .map(RuleDoc::normalize)
            .collect())
    }

    pub async fn delete(&self, id: &str) -> Result<bool, String> {
        let v = self
            .call(
                "db_delete",
                serde_json::json!({"key": format!("{KEY_PREFIX}{id}")}),
            )
            .await?;
        v.get("deleted")
            .and_then(Value::as_bool)
            .ok_or_else(|| format!("database.db_delete returned unexpected payload: {v}"))
    }
}

/// Current unix time in milliseconds (same saturating pattern as calendar).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cond(v: Value) -> Condition {
        serde_json::from_value(v).unwrap()
    }

    fn rule_with(conditions: Vec<Condition>, cooldown_ms: u64, last_fired_ms: i64) -> RuleDoc {
        let mut r = serde_json::from_value::<RuleDoc>(json!({
            "id": "1", "name": "t", "enabled": true,
            "trigger": {"event_type": "plugin.test.fired"},
            "actions": [{"target_action": "notify_send", "params_json": {}}],
            "cooldown_ms": cooldown_ms, "last_fired_ms": last_fired_ms,
            "created_at_ms": 0, "updated_at_ms": 0
        }))
        .unwrap();
        r.conditions = conditions;
        r
    }

    #[test]
    fn equality_and_presence() {
        let p = json!({"state": "on", "level": 12, "nothing": null, "tags": ["a", "b"]});
        assert!(cond(json!({"path": "/state", "equals": "on"})).holds(&p));
        assert!(!cond(json!({"path": "/state", "equals": "off"})).holds(&p));
        assert!(cond(json!({"path": "/state", "not_equals": "off"})).holds(&p));
        assert!(cond(json!({"path": "/missing", "not_equals": "x"})).holds(&p));
        assert!(cond(json!({"path": "/nothing", "exists": true})).holds(&p));
        assert!(cond(json!({"path": "/missing", "exists": false})).holds(&p));
        assert!(!cond(json!({"path": "/state", "exists": false})).holds(&p));
        assert!(cond(json!({"path": "", "equals": p.clone()})).holds(&p));
        // type mismatch never equal
        assert!(!cond(json!({"path": "/level", "equals": "12"})).holds(&p));
    }

    #[test]
    fn numbers_sets_and_contains() {
        let p = json!({"level": 12, "temp": 21.5, "name": "kitchen lamp", "tags": ["a", "b"]});
        assert!(cond(json!({"path": "/level", "gt": 10})).holds(&p));
        assert!(!cond(json!({"path": "/level", "gt": 12})).holds(&p));
        assert!(cond(json!({"path": "/level", "gte": 12})).holds(&p));
        assert!(cond(json!({"path": "/temp", "lt": 22})).holds(&p));
        assert!(cond(json!({"path": "/temp", "lte": 21.5})).holds(&p));
        assert!(
            !cond(json!({"path": "/name", "lt": 5})).holds(&p),
            "not a number"
        );
        assert!(!cond(json!({"path": "/missing", "gt": 0})).holds(&p));
        assert!(cond(json!({"path": "/level", "in": [1, 12]})).holds(&p));
        assert!(!cond(json!({"path": "/level", "in": ["12"]})).holds(&p));
        assert!(cond(json!({"path": "/name", "contains": "lamp"})).holds(&p));
        assert!(cond(json!({"path": "/tags", "contains": "b"})).holds(&p));
        assert!(!cond(json!({"path": "/tags", "contains": "c"})).holds(&p));
    }

    #[test]
    fn and_plus_or_groups() {
        let mut r = rule_with(vec![cond(json!({"path": "/home", "equals": true}))], 0, 0);
        r.any_conditions = vec![
            cond(json!({"path": "/who", "equals": "ann"})),
            cond(json!({"path": "/who", "equals": "bob"})),
        ];
        assert!(r.conditions_hold(&json!({"home": true, "who": "bob"})));
        assert!(!r.conditions_hold(&json!({"home": true, "who": "eve"})));
        assert!(!r.conditions_hold(&json!({"home": false, "who": "ann"})));
        r.any_conditions.clear();
        assert!(r.conditions_hold(&json!({"home": true})));
    }

    #[test]
    fn cooldown() {
        assert!(rule_with(vec![], 0, 1_000).cooldown_ok(1_000));
        let r = rule_with(vec![], 500, 1_000);
        assert!(!r.cooldown_ok(1_499));
        assert!(r.cooldown_ok(1_500));
        assert!(rule_with(vec![], 60_000, 0).cooldown_ok(60_000));
    }

    #[test]
    fn v01_rules_read_and_normalize() {
        let stored = json!({
            "id": "4", "name": "old", "enabled": true,
            "trigger": {"event_type": "plugin.calendar.due"},
            "conditions": [{"path": "/x", "equals": 1}],
            "action": {"target_action": "notify_send", "params_json": {"m": "hi"}},
            "requires_confirmation": false, "cooldown_ms": 0, "last_fired_ms": 0,
            "last_error": "", "fire_count": 3, "created_at_ms": 1, "updated_at_ms": 2
        });
        let r = serde_json::from_value::<RuleDoc>(stored)
            .unwrap()
            .normalize();
        assert_eq!(r.actions.len(), 1);
        assert_eq!(r.actions[0].target_action, "notify_send");
        assert!(r.action.is_none());
        assert!(r.conditions_hold(&json!({"x": 1})));
        let out = serde_json::to_value(&r).unwrap();
        assert!(out.get("action").is_none(), "written back in the new shape");
        assert_eq!(out["conditions"][0], json!({"path": "/x", "equals": 1}));
    }

    #[test]
    fn history_is_capped() {
        let mut r = rule_with(vec![], 0, 0);
        for i in 0..15 {
            r.record(FireRecord {
                at_ms: i,
                event_type: "e".into(),
                outcome: "dispatched".into(),
                actions_done: 1,
                error: String::new(),
            });
        }
        assert_eq!(r.history.len(), MAX_HISTORY);
        assert_eq!(r.history[0].at_ms, 5);
    }
}

#[test]
fn active_window_uses_local_time_and_wraps_midnight() {
    let window = TimeWindow {
        start: "22:00".into(),
        end: "07:00".into(),
        timezone: "Asia/Tashkent".into(),
    };
    let midnight = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
    let time = |hours: i64| midnight.timestamp_millis() + hours * 3_600_000;
    assert!(window.contains(time(17)));
    assert!(window.contains(time(23)));
    assert!(!window.contains(time(26)));
    assert!(!window.contains(time(16)));
    assert!(TimeWindow {
        timezone: "Invalid/Zone".into(),
        ..window.clone()
    }
    .validate()
    .is_err());
    assert!(TimeWindow {
        start: "07:00".into(),
        ..window
    }
    .validate()
    .is_err());
}
