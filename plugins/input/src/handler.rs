//! Actions over a [`Runner`].

use serde_json::{json, Value};

use crate::backend::{self, Button, Runner, Session, Tool};
use crate::keys::parse_combo;

pub const ACTIONS: [&str; 6] = [
    "input_status",
    "input_type",
    "input_key",
    "input_click",
    "input_move",
    "input_scroll",
];

pub const MAX_TEXT_CHARS: usize = 2000;

fn bad(m: impl std::fmt::Display) -> String {
    format!("ERR_INPUT_BAD_PARAMS: {m}")
}

fn session(s: Option<Session>) -> Result<Session, String> {
    s.ok_or_else(|| {
        "ERR_INPUT_NO_SESSION: no WAYLAND_DISPLAY or DISPLAY in the plugin's environment"
            .to_string()
    })
}

/// The one thing that can be missing on a Mac.
pub const MAC_PERMISSION: &str = "macOS has not allowed Vynkor to control the keyboard and \
     pointer: open System Settings > Privacy & Security > Accessibility, switch Vynkor on and \
     try again";

fn require(r: &dyn Runner, tool: Tool, what: &str) -> Result<Tool, String> {
    if r.has(tool) {
        Ok(tool)
    } else {
        let hint = match tool {
            Tool::Wtype => "install wtype (needs a compositor with virtual-keyboard support: wlroots, Hyprland, niri)",
            Tool::Ydotool => "install ydotool and run ydotoold (uinput); Wayland has no other way to move the pointer",
            Tool::Xdotool => "install xdotool",
            Tool::Quartz => {
                return Err(format!("ERR_INPUT_NOT_SUPPORTED: {what}: {MAC_PERMISSION}"));
            }
        };
        Err(format!(
            "ERR_INPUT_NOT_SUPPORTED: {what} needs {}; {hint}",
            tool.bin()
        ))
    }
}

fn int(p: &Value, k: &str, lo: i64, hi: i64) -> Result<Option<i32>, String> {
    match &p[k] {
        Value::Null => Ok(None),
        Value::Number(n) => n
            .as_i64()
            .filter(|v| (lo..=hi).contains(v))
            .map(|v| Some(v as i32))
            .ok_or_else(|| bad(format!("{k} must be an integer in {lo}..={hi}"))),
        _ => Err(bad(format!("{k} must be an integer"))),
    }
}

pub async fn handle(
    r: &dyn Runner,
    sess: Option<Session>,
    action: &str,
    params: &[u8],
) -> Result<Value, String> {
    let p: Value = if params.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(params).map_err(|e| bad(format!("invalid JSON: {e}")))?
    };
    if !p.is_object() {
        return Err(bad("params must be an object"));
    }
    match action {
        "input_status" => {
            let s = sess.map(|s| match s {
                Session::Wayland => "wayland",
                Session::X11 => "x11",
                Session::MacOs => "macos",
            });
            let kb = sess
                .map(backend::keyboard_tool)
                .filter(|t| r.has(*t))
                .map(Tool::bin);
            let ptr = sess
                .map(backend::pointer_tool)
                .filter(|t| r.has(*t))
                .map(Tool::bin);
            let mut out = json!({ "session": s, "keyboard": kb, "pointer": ptr });
            if sess == Some(Session::MacOs) && kb.is_none() {
                out["reason"] = json!(MAC_PERMISSION);
            }
            Ok(out)
        }
        "input_type" => {
            let text = p["text"]
                .as_str()
                .filter(|t| !t.is_empty())
                .ok_or_else(|| bad("text is required"))?;
            let n = text.chars().count();
            if n > MAX_TEXT_CHARS {
                return Err(bad(format!("text is {n} chars, max {MAX_TEXT_CHARS}")));
            }
            let tool = require(r, backend::keyboard_tool(session(sess)?), "typing")?;
            r.run(&backend::type_text(tool, text))
                .await
                .map_err(|e| format!("ERR_INPUT_BACKEND: {e}"))?;
            Ok(json!({ "typed": n }))
        }
        "input_key" => {
            let raw = p["keys"]
                .as_str()
                .ok_or_else(|| bad("keys is required, e.g. ctrl+c"))?;
            let combo = parse_combo(raw).map_err(bad)?;
            let repeat = int(&p, "repeat", 1, 50)?.unwrap_or(1);
            let tool = require(r, backend::keyboard_tool(session(sess)?), "key presses")?;
            for _ in 0..repeat {
                r.run(&backend::key(tool, &combo))
                    .await
                    .map_err(|e| format!("ERR_INPUT_BACKEND: {e}"))?;
            }
            Ok(json!({ "pressed": raw.trim(), "repeat": repeat }))
        }
        "input_click" => {
            let button = Button::parse(p["button"].as_str()).map_err(bad)?;
            let x = int(&p, "x", 0, 32767)?;
            let y = int(&p, "y", 0, 32767)?;
            if x.is_some() != y.is_some() {
                return Err(bad("pass both x and y, or neither"));
            }
            let tool = require(r, backend::pointer_tool(session(sess)?), "clicking")?;
            if let (Some(x), Some(y)) = (x, y) {
                r.run(&backend::move_to(tool, x, y, false))
                    .await
                    .map_err(|e| format!("ERR_INPUT_BACKEND: {e}"))?;
            }
            r.run(&backend::click(tool, button))
                .await
                .map_err(|e| format!("ERR_INPUT_BACKEND: {e}"))?;
            Ok(json!({ "clicked": p["button"].as_str().unwrap_or("left"), "x": x, "y": y }))
        }
        "input_move" => {
            let relative = p["relative"].as_bool().unwrap_or(false);
            let (lo, hi) = if relative {
                (-32767, 32767)
            } else {
                (0, 32767)
            };
            let x = int(&p, "x", lo, hi)?.ok_or_else(|| bad("x is required"))?;
            let y = int(&p, "y", lo, hi)?.ok_or_else(|| bad("y is required"))?;
            let tool = require(
                r,
                backend::pointer_tool(session(sess)?),
                "moving the pointer",
            )?;
            r.run(&backend::move_to(tool, x, y, relative))
                .await
                .map_err(|e| format!("ERR_INPUT_BACKEND: {e}"))?;
            Ok(json!({ "x": x, "y": y, "relative": relative }))
        }
        "input_scroll" => {
            let steps = int(&p, "steps", -50, 50)?
                .filter(|s| *s != 0)
                .ok_or_else(|| {
                    bad("steps (non-zero, -50..50; positive scrolls down) is required")
                })?;
            let tool = require(r, backend::pointer_tool(session(sess)?), "scrolling")?;
            r.run(&backend::scroll(tool, steps))
                .await
                .map_err(|e| format!("ERR_INPUT_BACKEND: {e}"))?;
            Ok(json!({ "scrolled": steps }))
        }
        other => Err(bad(format!("unknown action: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Invocation;
    use async_trait::async_trait;
    use std::sync::Mutex;

    struct Fake {
        tools: Vec<Tool>,
        runs: Mutex<Vec<Invocation>>,
    }

    #[async_trait]
    impl Runner for Fake {
        async fn run(&self, inv: &Invocation) -> Result<(), String> {
            self.runs.lock().unwrap().push(inv.clone());
            Ok(())
        }
        fn has(&self, t: Tool) -> bool {
            self.tools.contains(&t)
        }
    }

    fn fake(tools: &[Tool]) -> Fake {
        Fake {
            tools: tools.to_vec(),
            runs: Mutex::new(Vec::new()),
        }
    }

    async fn call(f: &Fake, s: Option<Session>, a: &str, p: Value) -> Result<Value, String> {
        handle(f, s, a, p.to_string().as_bytes()).await
    }

    #[tokio::test]
    async fn wayland_keyboard_via_wtype_pointer_needs_ydotool() {
        let f = fake(&[Tool::Wtype]);
        let w = Some(Session::Wayland);
        assert_eq!(
            call(&f, w, "input_type", json!({"text": "héllo"}))
                .await
                .unwrap()["typed"],
            5
        );
        call(&f, w, "input_key", json!({"keys": "ctrl+l", "repeat": 2}))
            .await
            .unwrap();
        assert_eq!(f.runs.lock().unwrap().len(), 3);
        let e = call(&f, w, "input_click", json!({})).await.unwrap_err();
        assert!(
            e.starts_with("ERR_INPUT_NOT_SUPPORTED") && e.contains("ydotool"),
            "{e}"
        );
        let s = call(&f, w, "input_status", json!({})).await.unwrap();
        assert_eq!(
            s,
            json!({"session": "wayland", "keyboard": "wtype", "pointer": null})
        );
    }

    #[tokio::test]
    async fn x11_does_everything_with_xdotool() {
        let f = fake(&[Tool::Xdotool]);
        let x = Some(Session::X11);
        call(
            &f,
            x,
            "input_click",
            json!({"button": "right", "x": 10, "y": 20}),
        )
        .await
        .unwrap();
        call(
            &f,
            x,
            "input_move",
            json!({"x": -5, "y": 5, "relative": true}),
        )
        .await
        .unwrap();
        call(&f, x, "input_scroll", json!({"steps": 3}))
            .await
            .unwrap();
        let runs = f.runs.lock().unwrap();
        assert_eq!(runs[0].args, vec!["mousemove", "10", "20"]);
        assert_eq!(runs[1].args, vec!["click", "3"]);
        assert_eq!(runs[3].args, vec!["click", "--repeat", "3", "5"]);
    }

    #[tokio::test]
    async fn validation_happens_before_any_spawn() {
        let f = fake(&[Tool::Xdotool, Tool::Wtype, Tool::Ydotool]);
        let x = Some(Session::X11);
        for (a, p) in [
            ("input_type", json!({"text": ""})),
            ("input_type", json!({"text": "a".repeat(2001)})),
            ("input_key", json!({"keys": "hyper+x"})),
            ("input_key", json!({"keys": "a", "repeat": 99})),
            ("input_click", json!({"x": 5})),
            ("input_click", json!({"button": "side"})),
            ("input_move", json!({"x": -1, "y": 0})),
            ("input_scroll", json!({"steps": 0})),
        ] {
            let e = call(&f, x, a, p.clone()).await.unwrap_err();
            assert!(e.starts_with("ERR_INPUT_BAD_PARAMS"), "{a} {p}: {e}");
        }
        assert!(f.runs.lock().unwrap().is_empty());
        let e = call(&f, None, "input_type", json!({"text": "x"}))
            .await
            .unwrap_err();
        assert!(e.starts_with("ERR_INPUT_NO_SESSION"));
    }
}
