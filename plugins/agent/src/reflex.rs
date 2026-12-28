//! Short commands through the `reflex` plugin: a small local model picks the
//! command, this module checks it and carries it out without the LLM.
//!
//! `AGENT_PLUGIN_REFLEX`: `off` (default), `shadow` (only write down what
//! reflex would have done, the LLM answers as usual) or `on`.
//!
//! Reflex can only cost time, never a goal: if the plugin is missing, slow,
//! unsure, or names a call that is not allowed, the normal path runs.

use serde_json::{json, Map, Value};

use crate::engine;
use crate::store::{now_ms, Db, GoalDoc, Turn};
use crate::tools::{Catalog, ToolSpec};
use crate::Rpc;

pub const REFLEX_ENV: &str = "AGENT_PLUGIN_REFLEX";
/// The reflex plugin itself gives up after 1.5 s.
const TIMEOUT_MS: u32 = 2_000;

/// The only calls reflex may lead to. A list here and not only in the plugin:
/// the live catalog has tools that send messages without a confirmation flag.
const TOOLS: &[&str] = &[
    "sys_volume",
    "sys_volume_set",
    "sys_volume_mute",
    "sys_brightness",
    "sys_brightness_set",
    "sys_battery",
    "media_play",
    "media_pause",
    "media_next",
    "media_prev",
    "media_status",
    "media_seek_relative",
    "media_shuffle",
    "media_loop",
    "sys_info",
    "sys_power_profile_set",
    "metrics_latest",
    "weather_now",
    "wifi_status",
    "wifi_scan",
    "bt_power",
    "bt_devices",
    "notify_dnd",
    "notify_list",
    "task_list",
    "note_list",
    "rule_list",
    "schedule_list",
    // locks and gates need `home_set_confirmed`, which is not here
    "home_devices",
    "home_state",
    "home_set",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    Shadow,
    On,
}

pub fn mode() -> Mode {
    parse_mode(&std::env::var(REFLEX_ENV).unwrap_or_default())
}

fn parse_mode(raw: &str) -> Mode {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Mode::On,
        "shadow" => Mode::Shadow,
        _ => Mode::Off,
    }
}

/// `Ok(true)`: reflex completed the goal. `Ok(false)`: run the normal path;
/// calls already made stay in the transcript, so the LLM sees them.
pub async fn try_answer(
    db: &Db,
    rpc: &Rpc,
    catalog: &Catalog,
    doc: &mut GoalDoc,
    mode: Mode,
) -> Result<bool, String> {
    // "louder" said to the phone means the phone, not this computer.
    if mode == Mode::Off || !doc.transcript.is_empty() || !doc.device_tools.is_empty() {
        return Ok(false);
    }
    let decision = match rpc
        .call("reflex_route", json!({"text": doc.goal}), TIMEOUT_MS)
        .await
    {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[agent] reflex: {e}");
            return Ok(false);
        }
    };
    if mode == Mode::Shadow {
        engine::next_step(doc, "reflex", decision);
        return Ok(false);
    }
    if decision["decision"] != "act" {
        return Ok(false);
    }
    let Some(plan) = plan(&decision, catalog, doc) else {
        eprintln!("[agent] reflex: {} is not allowed here", decision["card"]);
        return Ok(false);
    };

    doc.transcript = vec![Turn::text("user", doc.goal.clone())];
    let mut last = Value::Null;
    for (spec, params) in plan {
        let Some(params) = fill(params, &last) else {
            return Ok(false);
        };
        *doc.tool_counts.entry(spec.name.clone()).or_insert(0) += 1;
        doc.tool_last_ms.insert(spec.name.clone(), now_ms());
        match engine::dispatch_observe_value(rpc, doc, spec.timeout_ms, &spec.name, params).await? {
            Some(v) => last = v,
            None => return Ok(false),
        }
    }
    // e.g. no Wi-Fi name to say: the LLM explains from the result
    let Some(reply) = answer(&decision, &last) else {
        return Ok(false);
    };
    engine::finish_canned(db, doc, reply, "reflex").await?;
    Ok(true)
}

/// How many names of a list are said aloud.
const NAMES: usize = 5;

/// The answer, or `None` when the result has nothing to fill it with.
fn answer(decision: &Value, last: &Value) -> Option<String> {
    match render(decision["reply"].as_str()?, last)? {
        Said::Text(t) => Some(t),
        Said::EmptyList => decision["empty"].as_str().map(str::to_string),
    }
}

#[derive(Debug, PartialEq)]
enum Said {
    Text(String),
    EmptyList,
}

/// `{a.b}` like in answer templates, `{list[].title}` for the names in a
/// list, `{state|on=lit|off=dark}` for a word per value.
fn render(template: &str, result: &Value) -> Option<Said> {
    let mut out = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('{') {
        let (field, tail) = after.split_once('}')?;
        out.push_str(before);
        if let Some((list, name)) = field.split_once("[].") {
            let list = result.pointer(&format!("/{}", list.replace('.', "/")))?;
            let list = list.as_array()?;
            if list.is_empty() {
                return Some(Said::EmptyList);
            }
            let names: Option<Vec<String>> = list
                .iter()
                .map(|x| crate::templates::render(&format!("{{{name}}}"), x))
                .collect();
            let names = names?;
            out.push_str(&names[..names.len().min(NAMES)].join(", "));
            if names.len() > NAMES {
                out.push_str(&format!(" (+{})", names.len() - NAMES));
            }
        } else if let Some((path, words)) = field.split_once('|') {
            let value = crate::templates::render(&format!("{{{path}}}"), result)?;
            let word = words
                .split('|')
                .filter_map(|w| w.split_once('='))
                .find(|(v, _)| *v == value)?;
            out.push_str(word.1);
        } else {
            out.push_str(&crate::templates::render(&format!("{{{field}}}"), result)?);
        }
        rest = tail;
    }
    out.push_str(rest);
    (!out.trim().is_empty()).then_some(Said::Text(out))
}

/// Every step checked before the first one runs, or nothing runs.
fn plan<'a>(
    decision: &'a Value,
    catalog: &'a Catalog,
    doc: &GoalDoc,
) -> Option<Vec<(&'a ToolSpec, &'a Map<String, Value>)>> {
    let steps = decision["steps"].as_array()?;
    steps
        .iter()
        .map(|step| {
            let spec = catalog.get(step["action"].as_str()?)?;
            let allowed = TOOLS.contains(&spec.name.as_str())
                && !spec.requires_confirmation
                && !matches!(spec.risk.to_ascii_lowercase().as_str(), "high" | "critical")
                && engine::check_quota(doc, spec).is_ok();
            allowed.then_some((spec, step["params"].as_object()?))
        })
        .collect()
}

/// `{"$last": "percent", "add": 10, "min": 0, "max": 100}` becomes that field
/// of the previous result plus `add`, kept in bounds.
fn fill(params: &Map<String, Value>, last: &Value) -> Option<Value> {
    let mut out = Map::new();
    for (name, v) in params {
        let v = match v.get("$last") {
            None => v.clone(),
            Some(field) => {
                let from = last.get(field.as_str()?)?.as_f64()?;
                let bound = |k: &str| v.get(k).and_then(Value::as_f64);
                let n = from + bound("add")?;
                json!(n.max(bound("min")?).min(bound("max")?).round() as i64)
            }
        };
        out.insert(name.clone(), v);
    }
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        assert_eq!(parse_mode(""), Mode::Off);
        assert_eq!(parse_mode("nonsense"), Mode::Off);
        assert_eq!(parse_mode(" Shadow "), Mode::Shadow);
        assert_eq!(parse_mode("on"), Mode::On);
    }

    #[test]
    fn answers_name_lists_and_states() {
        let text = |t: &str, v: Value| render(t, &v);
        let said = |s: &str| Some(Said::Text(s.to_string()));
        let tasks = |n: usize| {
            let list: Vec<Value> = (1..=n).map(|i| json!({"title": format!("t{i}")})).collect();
            json!({ "tasks": list })
        };
        let t = "Задачи: {tasks[].title}.";
        assert_eq!(text(t, tasks(2)), said("Задачи: t1, t2."));
        assert_eq!(text(t, tasks(7)), said("Задачи: t1, t2, t3, t4, t5 (+2)."));
        assert_eq!(text(t, tasks(0)), Some(Said::EmptyList));
        assert_eq!(text(t, json!({"tasks": [{"title": null}]})), None);
        let t = "Свет {state|on=включён|off=выключен}.";
        assert_eq!(text(t, json!({"state": "off"})), said("Свет выключен."));
        assert_eq!(text(t, json!({"state": null})), None);
        assert_eq!(text("Сейчас 09:05.", Value::Null), said("Сейчас 09:05."));
    }

    #[test]
    fn relative_values_stay_in_bounds() {
        let p = json!({"percent": {"$last": "percent", "add": 10, "min": 0, "max": 100}});
        let p = p.as_object().unwrap();
        assert_eq!(fill(p, &json!({"percent": 65})).unwrap()["percent"], 75);
        assert_eq!(fill(p, &json!({"percent": 97})).unwrap()["percent"], 100);
        assert_eq!(fill(p, &json!({})), None);
        let plain = json!({"mode": "on"});
        assert_eq!(
            fill(plain.as_object().unwrap(), &Value::Null).unwrap(),
            plain
        );
    }
}
