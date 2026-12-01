//! Kernel action params → extension op. Validation happens here, before
//! anything reaches the browser; the extension re-checks URLs and ids.

use std::time::Duration;

use serde_json::{json, Map, Value};

pub const ACTIONS: [&str; 9] = [
    "browser_status",
    "browser_tabs",
    "browser_active_tab",
    "browser_open",
    "browser_navigate",
    "browser_activate",
    "browser_close_tab",
    "browser_page_text",
    "browser_screenshot",
];

pub const MAX_PAGE_CHARS: u64 = 200_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Status,
    Op {
        op: &'static str,
        args: Value,
        timeout: Duration,
    },
}

fn bad(msg: impl std::fmt::Display) -> String {
    format!("ERR_BROWSER_BAD_PARAMS: {msg}")
}

fn http_url(p: &Map<String, Value>) -> Result<String, String> {
    let url = p
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| bad("url is required"))?;
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) || url.len() > 8192 {
        return Err(bad("url must be an http(s) URL up to 8192 chars"));
    }
    Ok(url.to_string())
}

fn tab_id(p: &Map<String, Value>, required: bool) -> Result<Option<i64>, String> {
    match p.get("tab_id") {
        None | Some(Value::Null) if !required => Ok(None),
        Some(Value::Number(n)) if n.as_i64().is_some_and(|v| v >= 0) => Ok(n.as_i64()),
        _ if required => Err(bad("tab_id (non-negative integer) is required")),
        _ => Err(bad("tab_id must be a non-negative integer")),
    }
}

fn with_tab(mut args: Value, tab: Option<i64>) -> Value {
    if let Some(t) = tab {
        args["tab_id"] = json!(t);
    }
    args
}

pub fn parse(action: &str, params_json: &[u8]) -> Result<Request, String> {
    let v: Value = if params_json.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(params_json).map_err(|e| bad(format!("invalid JSON: {e}")))?
    };
    let p = v
        .as_object()
        .ok_or_else(|| bad("params must be an object"))?;
    let quick = Duration::from_secs(10);
    let (op, args, timeout) = match action {
        "browser_status" => return Ok(Request::Status),
        "browser_tabs" => ("tabs", json!({}), quick),
        "browser_active_tab" => ("active_tab", json!({}), quick),
        "browser_open" => {
            let background = match p.get("background") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(b)) => *b,
                _ => return Err(bad("background must be a boolean")),
            };
            (
                "open",
                json!({"url": http_url(p)?, "background": background}),
                quick,
            )
        }
        "browser_navigate" => (
            "navigate",
            with_tab(json!({"url": http_url(p)?}), tab_id(p, false)?),
            quick,
        ),
        "browser_activate" => ("activate", with_tab(json!({}), tab_id(p, true)?), quick),
        "browser_close_tab" => ("close_tab", with_tab(json!({}), tab_id(p, true)?), quick),
        "browser_page_text" => {
            let max = match p.get("max_chars") {
                None | Some(Value::Null) => 20_000,
                Some(Value::Number(n)) => {
                    n.as_u64()
                        .filter(|m| (1..=MAX_PAGE_CHARS).contains(m))
                        .ok_or_else(|| bad(format!("max_chars must be 1..={MAX_PAGE_CHARS}")))?
                }
                _ => return Err(bad("max_chars must be an integer")),
            };
            (
                "page_text",
                with_tab(json!({"max_chars": max}), tab_id(p, false)?),
                Duration::from_secs(20),
            )
        }
        "browser_screenshot" => (
            "screenshot",
            with_tab(json!({}), tab_id(p, false)?),
            Duration::from_secs(20),
        ),
        other => return Err(format!("unknown action: {other}")),
    };
    Ok(Request::Op { op, args, timeout })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(action: &str, p: Value) -> Result<(String, Value), String> {
        match parse(action, p.to_string().as_bytes())? {
            Request::Op { op, args, .. } => Ok((op.to_string(), args)),
            Request::Status => Ok(("status".into(), Value::Null)),
        }
    }

    #[test]
    fn urls_must_be_http() {
        assert_eq!(
            op("browser_open", json!({"url": "https://a.b"})).unwrap().1["url"],
            "https://a.b"
        );
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "chrome://settings",
            "",
        ] {
            assert!(op("browser_open", json!({"url": bad})).is_err(), "{bad}");
        }
        assert!(op("browser_navigate", json!({})).is_err());
    }

    #[test]
    fn tab_ids_and_defaults() {
        assert!(op("browser_close_tab", json!({}))
            .unwrap_err()
            .contains("required"));
        assert!(op("browser_activate", json!({"tab_id": -1})).is_err());
        assert_eq!(
            op("browser_activate", json!({"tab_id": 7})).unwrap().1["tab_id"],
            7
        );
        let (_, a) = op("browser_page_text", json!({})).unwrap();
        assert_eq!(a["max_chars"], 20_000);
        assert!(a.get("tab_id").is_none(), "defaults to the active tab");
        assert!(op("browser_page_text", json!({"max_chars": 0})).is_err());
        assert!(op("browser_page_text", json!({"tab_id": "3"})).is_err());
    }

    #[test]
    fn status_and_unknown() {
        assert_eq!(parse("browser_status", b"").unwrap(), Request::Status);
        assert!(parse("browser_eval", b"{}")
            .unwrap_err()
            .contains("unknown action"));
        assert!(parse("browser_tabs", b"[1]").is_err());
    }
}
