//! Answer templates: a simple read goal ("какая погода?") answered from the
//! tool result with a fixed template, skipping the LLM step that would only
//! rephrase it.
//!
//! The operator lists templates in a JSON file named by
//! `AGENT_PLUGIN_ANSWER_TEMPLATES`: `{"weather_now": "Сейчас
//! {current.temperature_2m}°C, ощущается как {current.apparent_temperature}°C"}`.
//! `{a.b.0.c}` is a path into the tool's JSON result (object keys and array
//! indexes). A template fires only when
//!
//! - it is the goal's first tool call and it returned ok,
//! - the goal is short and asks one thing (no "и"/"and"/"потом" joins), so a
//!   second tool the model would still have called is not skipped,
//! - every placeholder resolves to a scalar.
//!
//! Anything else falls through to the normal LLM step. Unset = off.

use std::collections::BTreeMap;

use serde_json::Value;

pub const TEMPLATES_ENV: &str = "AGENT_PLUGIN_ANSWER_TEMPLATES";

/// Longest goal (in words) a template may answer.
const MAX_GOAL_WORDS: usize = 8;

/// Words that join two requests; a goal holding one is never templated.
const JOINERS: &[&str] = &[
    "и",
    "а",
    "также",
    "потом",
    "затем",
    "еще",
    "плюс",
    "and",
    "then",
    "also",
    "plus",
];

/// Templates from the operator's file; empty when unset or unusable.
pub fn load() -> BTreeMap<String, String> {
    let Some(path) = std::env::var(TEMPLATES_ENV)
        .ok()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    else {
        return BTreeMap::new();
    };
    match std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|raw| serde_json::from_str(&raw).map_err(|e| e.to_string()))
    {
        Ok(map) => map,
        Err(e) => {
            eprintln!("[agent] {TEMPLATES_ENV}={path}: {e}; answer templates off");
            BTreeMap::new()
        }
    }
}

/// Short and single-purpose: few words, no joining word.
pub fn simple_goal(goal: &str) -> bool {
    let normalized = crate::smalltalk::normalize(goal);
    let words: Vec<&str> = normalized.split_whitespace().collect();
    !words.is_empty() && words.len() <= MAX_GOAL_WORDS && !words.iter().any(|w| JOINERS.contains(w))
}

fn lookup<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |v, key| match v {
        Value::Object(m) => m.get(key),
        Value::Array(a) => key.parse::<usize>().ok().and_then(|i| a.get(i)),
        _ => None,
    })
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Bool(b) => Some(if *b { "да" } else { "нет" }.to_string()),
        Value::Number(n) => Some(match n.as_f64() {
            Some(f) if n.is_f64() => {
                let r = (f * 10.0).round() / 10.0;
                if r.fract() == 0.0 {
                    format!("{}", r as i64)
                } else {
                    format!("{r}")
                }
            }
            _ => n.to_string(),
        }),
        _ => None,
    }
}

/// Fill `template` from `result`; `None` if any placeholder is missing,
/// not a scalar, or a brace is left open.
pub fn render(template: &str, result: &Value) -> Option<String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find('}')?;
        let path = after[..end].trim();
        if path.is_empty() {
            return None;
        }
        out.push_str(&scalar(lookup(result, path)?)?);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    let out = out.trim().to_string();
    (!out.is_empty()).then_some(out)
}

/// The templated answer for this goal and tool result, if one applies.
pub fn answer(
    templates: &BTreeMap<String, String>,
    goal: &str,
    tool: &str,
    first_call: bool,
    result: &Value,
) -> Option<String> {
    if !first_call || !simple_goal(goal) {
        return None;
    }
    render(templates.get(tool)?, result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn weather() -> Value {
        json!({"current": {"temperature_2m": 5.1, "apparent_temperature": 2.449,
                            "relative_humidity_2m": 72, "is_day": false},
               "list": [{"name": "a"}]})
    }

    #[test]
    fn renders_paths_numbers_bools_and_indexes() {
        let t = "{current.temperature_2m}°C, ощущается {current.apparent_temperature}°C, \
                 влажность {current.relative_humidity_2m}%, день: {current.is_day}, {list.0.name}";
        assert_eq!(
            render(t, &weather()).unwrap(),
            "5.1°C, ощущается 2.4°C, влажность 72%, день: нет, a"
        );
    }

    #[test]
    fn missing_or_non_scalar_placeholders_refuse() {
        assert!(render("{current.nope}", &weather()).is_none());
        assert!(render("{current}", &weather()).is_none());
        assert!(render("{list.9.name}", &weather()).is_none());
        assert!(render("open {current.temperature_2m", &weather()).is_none());
        assert!(render("{}", &weather()).is_none());
    }

    #[test]
    fn only_short_single_purpose_goals() {
        assert!(simple_goal("Какая сейчас погода?"));
        assert!(!simple_goal("какая погода и что в календаре"));
        assert!(!simple_goal("weather and then my mail"));
        assert!(!simple_goal(
            "скажи мне пожалуйста какая сейчас погода будет у нас в городе"
        ));
        assert!(!simple_goal("  "));
    }

    #[test]
    fn answer_needs_first_call_and_a_template() {
        let mut t = BTreeMap::new();
        t.insert(
            "weather_now".to_string(),
            "{current.temperature_2m}°C".to_string(),
        );
        let w = weather();
        assert_eq!(
            answer(&t, "погода?", "weather_now", true, &w).as_deref(),
            Some("5.1°C")
        );
        assert!(answer(&t, "погода?", "weather_now", false, &w).is_none());
        assert!(answer(&t, "погода?", "sys_info", true, &w).is_none());
        assert!(answer(&t, "погода и почта", "weather_now", true, &w).is_none());
    }
}
