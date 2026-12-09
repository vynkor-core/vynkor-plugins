//! Start-up self-check: settings that point at something missing fail
//! quietly at run time (a memory profile that does not exist means facts
//! are never extracted; a broken templates file means templates are off).
//! This looks once shortly after start, logs every problem and keeps the
//! list for `agent_status` (`warnings`).

use std::sync::Mutex;

use serde_json::Value;

/// Env settings that name an `ai` agent profile.
pub const PROFILE_ENVS: &[&str] = &[
    "AGENT_PLUGIN_AI_AGENT_ID",
    "AGENT_PLUGIN_FALLBACK_AGENT_ID",
    "AGENT_PLUGIN_MEMORY_AGENT_ID",
    "AGENT_PLUGIN_ROUTINES_AGENT_ID",
    "AGENT_PLUGIN_SMALL_TALK_AGENT_ID",
];

/// Env settings that name a JSON file the agent reads.
pub const JSON_FILE_ENVS: &[&str] = &[
    "AGENT_PLUGIN_TOOLS_FILE",
    "AGENT_PLUGIN_EMBED_HINTS_FILE",
    "AGENT_PLUGIN_APPROVALS_FILE",
    crate::templates::TEMPLATES_ENV,
    crate::canned::REPLIES_ENV,
];

static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Problems found by the last check (empty before it ran or when clean).
pub fn warnings() -> Vec<String> {
    WARNINGS.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

fn set_warnings(w: Vec<String>) {
    *WARNINGS.lock().unwrap_or_else(|p| p.into_inner()) = w;
}

fn env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Profile settings whose id is not among `available`.
pub fn missing_profiles(set: &[(&str, String)], available: &[String]) -> Vec<String> {
    set.iter()
        .filter(|(_, id)| !available.iter().any(|a| a == id))
        .map(|(k, id)| {
            format!(
                "{k}={id}: no such ai profile (have: {})",
                available.join(", ")
            )
        })
        .collect()
}

/// Ids of the profiles in an `ai` `list_agents` reply (array of objects
/// with `id`, possibly wrapped as `{"agents": [...]}`).
pub fn profile_ids(reply: &Value) -> Vec<String> {
    let list = reply
        .as_array()
        .or_else(|| reply.get("agents").and_then(Value::as_array));
    list.map(|a| {
        a.iter()
            .filter_map(|x| x.get("id").and_then(Value::as_str).map(str::to_string))
            .collect()
    })
    .unwrap_or_default()
}

/// Files named in settings that are missing or not valid JSON; the prompts
/// directory when it is not a directory.
pub fn file_problems() -> Vec<String> {
    let mut out = Vec::new();
    for key in JSON_FILE_ENVS {
        let Some(path) = env(key) else { continue };
        match std::fs::read_to_string(&path) {
            Err(e) => out.push(format!("{key}={path}: {e}")),
            Ok(raw) => {
                if let Err(e) = serde_json::from_str::<Value>(&raw) {
                    out.push(format!("{key}={path}: not valid JSON ({e})"));
                }
            }
        }
    }
    if let Some(dir) = env("AGENT_PLUGIN_PROMPTS_DIR") {
        if !std::path::Path::new(&dir).is_dir() {
            out.push(format!("AGENT_PLUGIN_PROMPTS_DIR={dir}: not a directory"));
        }
    }
    out
}

/// Run the check: files at once, profiles once `ai` answers (it may start
/// after the agent; a few tries over ~1 min, then a warning that it could
/// not be checked).
pub async fn run(rpc: crate::Rpc) {
    let mut warnings = file_problems();
    let set: Vec<(&str, String)> = PROFILE_ENVS
        .iter()
        .filter_map(|k| env(k).map(|v| (*k, v)))
        .collect();
    if !set.is_empty() {
        let mut checked = false;
        for attempt in 0..6 {
            tokio::time::sleep(std::time::Duration::from_secs(if attempt == 0 {
                3
            } else {
                10
            }))
            .await;
            if let Ok(reply) = rpc.call("list_agents", serde_json::json!({}), 5_000).await {
                warnings.extend(missing_profiles(&set, &profile_ids(&reply)));
                checked = true;
                break;
            }
        }
        if !checked {
            warnings.push("ai list_agents did not answer: agent profiles not checked".into());
        }
    }
    for w in &warnings {
        eprintln!("[agent] self-check: {w}");
    }
    set_warnings(warnings);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_profiles_are_named_with_their_setting() {
        let set = vec![
            ("AGENT_PLUGIN_AI_AGENT_ID", "cf".to_string()),
            ("AGENT_PLUGIN_MEMORY_AGENT_ID", "memory".to_string()),
        ];
        let have = vec!["cf".to_string(), "local".to_string()];
        let w = missing_profiles(&set, &have);
        assert_eq!(w.len(), 1);
        assert!(
            w[0].starts_with("AGENT_PLUGIN_MEMORY_AGENT_ID=memory"),
            "{}",
            w[0]
        );
        assert!(w[0].contains("cf, local"));
    }

    #[test]
    fn profile_ids_read_both_reply_shapes() {
        let flat = json!([{"id": "a"}, {"id": "b"}, {"name": "no id"}]);
        assert_eq!(profile_ids(&flat), vec!["a", "b"]);
        let wrapped = json!({"agents": [{"id": "c"}]});
        assert_eq!(profile_ids(&wrapped), vec!["c"]);
        assert!(profile_ids(&json!({"x": 1})).is_empty());
    }
}
