//! Learned parameter pruning: optional parameters the model has never
//! passed to a tool, over enough calls, are left out of the schema the model
//! sees. Dispatch still validates against the full schema, so a pruned
//! parameter the model does pass is accepted as before.
//!
//! Usage (per tool: calls, and how often each parameter appeared) is kept
//! in memory and saved to the `database` plugin under [`USAGE_KEY`] every
//! [`SAVE_EVERY`] calls, loaded once at start.
//! `AGENT_PLUGIN_PARAM_PRUNE_MIN_CALLS` sets how many calls of a tool are
//! needed before its unused parameters go (default 20, 0 = off).

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MIN_CALLS_ENV: &str = "AGENT_PLUGIN_PARAM_PRUNE_MIN_CALLS";
pub const DEFAULT_MIN_CALLS: u64 = 20;
pub const USAGE_KEY: &str = "agent:param_usage";
const SAVE_EVERY: u64 = 10;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolUse {
    pub calls: u64,
    #[serde(default)]
    pub params: BTreeMap<String, u64>,
}

#[derive(Debug, Default)]
struct State {
    tools: BTreeMap<String, ToolUse>,
    unsaved: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

pub fn min_calls() -> u64 {
    std::env::var(MIN_CALLS_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MIN_CALLS)
}

/// Load saved usage (best effort: a failure starts from empty).
pub async fn load(rpc: &crate::Rpc, timeout_ms: u32) {
    let tools: BTreeMap<String, ToolUse> = match rpc
        .call("db_get", json!({"key": USAGE_KEY}), timeout_ms)
        .await
    {
        Ok(v) if v.get("found").and_then(Value::as_bool) == Some(true) => {
            serde_json::from_value(v.get("value").cloned().unwrap_or(Value::Null))
                .unwrap_or_default()
        }
        Ok(_) => BTreeMap::new(),
        Err(e) => {
            eprintln!("[agent] param usage: load failed: {e}");
            BTreeMap::new()
        }
    };
    let mut g = STATE.lock().unwrap_or_else(|p| p.into_inner());
    let state = g.get_or_insert_with(State::default);
    // calls made before the load finished are kept on top of the saved ones
    for (name, saved) in tools {
        let cur = state.tools.entry(name).or_default();
        cur.calls += saved.calls;
        for (p, n) in saved.params {
            *cur.params.entry(p).or_default() += n;
        }
    }
}

/// Count one dispatched call. Returns the snapshot to save when it is time.
pub fn record(tool: &str, params: &Value) -> Option<BTreeMap<String, ToolUse>> {
    let mut g = STATE.lock().unwrap_or_else(|p| p.into_inner());
    let state = g.get_or_insert_with(State::default);
    let u = state.tools.entry(tool.to_string()).or_default();
    u.calls += 1;
    if let Some(obj) = params.as_object() {
        for k in obj.keys() {
            *u.params.entry(k.clone()).or_default() += 1;
        }
    }
    state.unsaved += 1;
    if state.unsaved >= SAVE_EVERY {
        state.unsaved = 0;
        Some(state.tools.clone())
    } else {
        None
    }
}

/// Save a snapshot from [`record`] in the background.
pub fn save(rpc: &crate::Rpc, timeout_ms: u32, snapshot: BTreeMap<String, ToolUse>) {
    let rpc = rpc.clone();
    tokio::spawn(async move {
        if let Err(e) = rpc
            .call(
                "db_set",
                json!({"key": USAGE_KEY, "value": snapshot}),
                timeout_ms,
            )
            .await
        {
            eprintln!("[agent] param usage: save failed: {e}");
        }
    });
}

pub fn usage_of(tool: &str) -> Option<ToolUse> {
    STATE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .and_then(|s| s.tools.get(tool).cloned())
}

/// `schema` without the optional top-level properties `usage` says were
/// never passed, once the tool has `min_calls` calls. Required ones always
/// stay; nothing changes below the threshold or when `min_calls` is 0.
pub fn prune(schema: &Value, usage: Option<&ToolUse>, min_calls: u64) -> Value {
    let Some(u) = usage else {
        return schema.clone();
    };
    if min_calls == 0 || u.calls < min_calls {
        return schema.clone();
    }
    let mut out = schema.clone();
    let required: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if let Some(props) = out.get_mut("properties").and_then(Value::as_object_mut) {
        props.retain(|k, _| required.contains(k) || u.params.get(k).copied().unwrap_or(0) > 0);
    }
    out
}

/// Apply [`prune`] to every tool of a catalog the model will see.
pub fn prune_catalog(mut catalog: crate::tools::Catalog) -> crate::tools::Catalog {
    let min = min_calls();
    if min == 0 {
        return catalog;
    }
    for t in &mut catalog.tools {
        if t.parameters.is_object() {
            t.parameters = prune(&t.parameters, usage_of(&t.name).as_ref(), min);
        }
    }
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        json!({"type": "object",
               "properties": {"peer": {}, "text": {}, "no_typing": {}, "reply_to": {}},
               "required": ["peer", "text"]})
    }

    fn use_of(calls: u64, params: &[(&str, u64)]) -> ToolUse {
        ToolUse {
            calls,
            params: params.iter().map(|(k, n)| (k.to_string(), *n)).collect(),
        }
    }

    #[test]
    fn unused_optional_params_go_after_enough_calls() {
        let u = use_of(25, &[("peer", 25), ("text", 25), ("reply_to", 2)]);
        let out = prune(&schema(), Some(&u), 20);
        let keys: Vec<&String> = out["properties"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["peer", "reply_to", "text"]);
        assert_eq!(out["required"], schema()["required"]);
    }

    #[test]
    fn required_stay_and_thresholds_hold() {
        let never = use_of(50, &[]);
        let out = prune(&schema(), Some(&never), 20);
        let keys: Vec<&String> = out["properties"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["peer", "text"], "required kept even if never seen");
        let few = use_of(5, &[]);
        assert_eq!(
            prune(&schema(), Some(&few), 20),
            schema(),
            "below threshold"
        );
        assert_eq!(prune(&schema(), Some(&never), 0), schema(), "off");
        assert_eq!(prune(&schema(), None, 20), schema(), "no usage yet");
    }

    #[test]
    fn record_counts_keys_and_asks_to_save_every_tenth_call() {
        let mut saves = 0;
        for _ in 0..SAVE_EVERY {
            if record("t_record_test", &json!({"a": 1})).is_some() {
                saves += 1;
            }
        }
        assert_eq!(saves, 1);
        let u = usage_of("t_record_test").unwrap();
        assert_eq!(u.calls, SAVE_EVERY);
        assert_eq!(u.params.get("a").copied(), Some(SAVE_EVERY));
    }
}
