//! Action param parsing.

use serde_json::Value;

use crate::model::{validate_workspace, Toggle, WindowError};
use crate::resolve::Selector;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowRequest {
    List {
        query: Option<String>,
        include_minimized: bool,
    },
    Active,
    Focus(Selector),
    Close(Selector),
    Minimize(Selector),
    Restore(Selector),
    Maximize(Selector, Toggle),
    Fullscreen(Selector, Toggle),
    MoveWorkspace(Selector, String),
    Status,
}

pub const ACTIONS: [&str; 10] = [
    "window_list",
    "window_active",
    "window_focus",
    "window_close",
    "window_minimize",
    "window_restore",
    "window_maximize",
    "window_fullscreen",
    "window_move_workspace",
    "window_status",
];

fn bad(msg: impl Into<String>) -> WindowError {
    WindowError::BadParams(msg.into())
}

fn opt_str(p: &Value, key: &str) -> Result<Option<String>, WindowError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        // Numeric ids (sway con_id) arrive as numbers from some callers.
        Some(Value::Number(n)) if key == "id" => Ok(Some(n.to_string())),
        Some(_) => Err(bad(format!("{key} must be a string"))),
    }
}

/// `id` or `query`, never both. `default` applies when neither is given;
/// `None` makes the target mandatory.
fn selector(p: &Value, default: Option<Selector>) -> Result<Selector, WindowError> {
    match (opt_str(p, "id")?, opt_str(p, "query")?) {
        (Some(_), Some(_)) => Err(bad("pass id or query, not both")),
        (Some(id), None) => Ok(Selector::Id(id)),
        (None, Some(q)) => Ok(Selector::Query(q)),
        (None, None) => default.ok_or_else(|| bad("id or query is required")),
    }
}

pub fn parse(action: &str, params_json: &[u8]) -> Result<WindowRequest, WindowError> {
    let p: Value = if params_json.iter().all(u8::is_ascii_whitespace) {
        Value::Object(Default::default())
    } else {
        serde_json::from_slice(params_json).map_err(|e| bad(format!("invalid JSON: {e}")))?
    };
    if !p.is_object() {
        return Err(bad("params must be a JSON object"));
    }
    let state = || Toggle::parse(p.get("state").and_then(Value::as_str));
    Ok(match action {
        "window_list" => WindowRequest::List {
            query: opt_str(&p, "query")?,
            include_minimized: match p.get("include_minimized") {
                None | Some(Value::Null) => true,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err(bad("include_minimized must be a boolean")),
            },
        },
        "window_active" => WindowRequest::Active,
        "window_focus" => WindowRequest::Focus(selector(&p, None)?),
        // Never default a close to "whatever is focused right now".
        "window_close" => WindowRequest::Close(selector(&p, None)?),
        "window_minimize" => WindowRequest::Minimize(selector(&p, Some(Selector::Active))?),
        "window_restore" => WindowRequest::Restore(selector(&p, None)?),
        "window_maximize" => {
            if p.get("state")
                .is_some_and(|s| !s.is_string() && !s.is_null())
            {
                return Err(bad("state must be on, off or toggle"));
            }
            WindowRequest::Maximize(selector(&p, Some(Selector::Active))?, state()?)
        }
        "window_fullscreen" => {
            if p.get("state")
                .is_some_and(|s| !s.is_string() && !s.is_null())
            {
                return Err(bad("state must be on, off or toggle"));
            }
            WindowRequest::Fullscreen(selector(&p, Some(Selector::Active))?, state()?)
        }
        "window_move_workspace" => {
            let ws = match p.get("workspace") {
                Some(Value::String(s)) => validate_workspace(s)?,
                Some(Value::Number(n)) => validate_workspace(&n.to_string())?,
                _ => return Err(bad("workspace is required")),
            };
            WindowRequest::MoveWorkspace(selector(&p, Some(Selector::Active))?, ws)
        }
        "window_status" => WindowRequest::Status,
        other => return Err(bad(format!("unknown action: {other}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_json(action: &str, v: Value) -> Result<WindowRequest, WindowError> {
        parse(action, v.to_string().as_bytes())
    }

    #[test]
    fn selectors_and_defaults() {
        assert_eq!(
            parse_json("window_focus", serde_json::json!({"query": "firefox"})).unwrap(),
            WindowRequest::Focus(Selector::Query("firefox".into()))
        );
        assert_eq!(
            parse_json("window_maximize", serde_json::json!({})).unwrap(),
            WindowRequest::Maximize(Selector::Active, Toggle::Toggle)
        );
        assert_eq!(
            parse_json("window_focus", serde_json::json!({"id": 12})).unwrap(),
            WindowRequest::Focus(Selector::Id("12".into()))
        );
        assert!(parse_json("window_focus", serde_json::json!({})).is_err());
        assert!(parse_json("window_focus", serde_json::json!({"id": "1", "query": "x"})).is_err());
    }

    #[test]
    fn close_needs_an_explicit_target() {
        let err = parse_json("window_close", serde_json::json!({})).unwrap_err();
        assert!(err.to_string().contains("required"), "{err}");
    }

    #[test]
    fn empty_params_are_an_empty_object() {
        assert_eq!(parse("window_status", b"").unwrap(), WindowRequest::Status);
        assert!(matches!(
            parse("window_list", b"").unwrap(),
            WindowRequest::List {
                query: None,
                include_minimized: true
            }
        ));
        assert!(parse("window_list", b"[]").is_err());
    }

    #[test]
    fn move_validates_workspace_and_state_validates_values() {
        assert_eq!(
            parse_json("window_move_workspace", serde_json::json!({"workspace": 4})).unwrap(),
            WindowRequest::MoveWorkspace(Selector::Active, "4".into())
        );
        assert!(parse_json(
            "window_move_workspace",
            serde_json::json!({"workspace": "a,b"})
        )
        .is_err());
        assert!(parse_json("window_move_workspace", serde_json::json!({})).is_err());
        assert!(parse_json("window_fullscreen", serde_json::json!({"state": "maybe"})).is_err());
        assert!(parse_json("window_fullscreen", serde_json::json!({"state": true})).is_err());
    }
}
