//! sway via `swaymsg` (argv-only). Minimize parks the window in the
//! scratchpad; sway has no maximize, so that action reports
//! `ERR_WINDOW_NOT_SUPPORTED`.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::backend::Backend;
use crate::model::{validate_workspace, Window, WindowError};
use crate::runner::Runner;

const SCRATCHPAD: &str = "__i3_scratch";

pub struct Sway {
    runner: Arc<dyn Runner>,
}

fn backend_err(e: String) -> WindowError {
    WindowError::Backend(format!("sway: {e}"))
}

fn con_id(id: &str) -> Result<&str, WindowError> {
    if !id.is_empty() && id.len() <= 20 && id.chars().all(|c| c.is_ascii_digit()) {
        Ok(id)
    } else {
        Err(WindowError::BadParams(format!(
            "'{id}' is not a sway con_id"
        )))
    }
}

/// Walk `swaymsg -t get_tree` collecting leaf views with their workspace.
pub fn parse_tree(tree: &Value) -> Vec<Window> {
    let mut out = Vec::new();
    walk(tree, None, &mut out);
    out
}

fn walk(node: &Value, workspace: Option<&str>, out: &mut Vec<Window>) {
    let kind = node.get("type").and_then(Value::as_str).unwrap_or_default();
    let ws_here = if kind == "workspace" {
        node.get("name").and_then(Value::as_str)
    } else {
        workspace
    };
    let children: Vec<&Value> = ["nodes", "floating_nodes"]
        .iter()
        .filter_map(|k| node.get(*k).and_then(Value::as_array))
        .flatten()
        .collect();
    let is_view =
        matches!(kind, "con" | "floating_con") && node.get("pid").is_some() && children.is_empty();
    if is_view {
        if let Some(id) = node.get("id").and_then(Value::as_u64) {
            let app = node
                .get("app_id")
                .and_then(Value::as_str)
                .or_else(|| {
                    node.get("window_properties")
                        .and_then(|p| p.get("class"))
                        .and_then(Value::as_str)
                })
                .unwrap_or_default();
            let minimized = ws_here == Some(SCRATCHPAD);
            out.push(Window {
                id: id.to_string(),
                app: app.to_string(),
                title: node
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                pid: node.get("pid").and_then(Value::as_u64).map(|p| p as u32),
                workspace: if minimized {
                    None
                } else {
                    ws_here.map(str::to_string)
                },
                focused: node
                    .get("focused")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                floating: kind == "floating_con",
                fullscreen: node
                    .get("fullscreen_mode")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    != 0,
                maximized: false,
                minimized,
                focus_rank: None,
            });
        }
        return;
    }
    for child in children {
        walk(child, ws_here, out);
    }
}

/// `swaymsg -r` prints `[{"success": bool, "error": "..."}]` per command.
fn check_reply(raw: &str) -> Result<(), WindowError> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return Ok(());
    };
    for item in items {
        if item.get("success").and_then(Value::as_bool) == Some(false) {
            let msg = item
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("command failed");
            return Err(backend_err(msg.to_string()));
        }
    }
    Ok(())
}

impl Sway {
    pub fn new(runner: Arc<dyn Runner>) -> Self {
        Self { runner }
    }

    async fn command(&self, id: &str, cmd: &str) -> Result<(), WindowError> {
        let full = format!("[con_id={}] {cmd}", con_id(id)?);
        let out = self
            .runner
            .run("swaymsg", &["-r".into(), "--".into(), full])
            .await
            .map_err(backend_err)?;
        check_reply(&out)
    }
}

#[async_trait]
impl Backend for Sway {
    fn name(&self) -> &'static str {
        "sway"
    }

    async fn list(&self) -> Result<Vec<Window>, WindowError> {
        let raw = self
            .runner
            .run("swaymsg", &["-r".into(), "-t".into(), "get_tree".into()])
            .await
            .map_err(backend_err)?;
        let tree: Value =
            serde_json::from_str(&raw).map_err(|e| backend_err(format!("bad tree JSON: {e}")))?;
        Ok(parse_tree(&tree))
    }

    async fn focus(&self, w: &Window) -> Result<(), WindowError> {
        if w.minimized {
            return self.restore(w).await;
        }
        self.command(&w.id, "focus").await
    }

    async fn close(&self, w: &Window) -> Result<(), WindowError> {
        self.command(&w.id, "kill").await
    }

    async fn minimize(&self, w: &Window) -> Result<(), WindowError> {
        self.command(&w.id, "move scratchpad").await
    }

    async fn restore(&self, w: &Window) -> Result<(), WindowError> {
        if w.minimized {
            self.command(&w.id, "scratchpad show, floating disable, focus")
                .await
        } else {
            self.command(&w.id, "focus").await
        }
    }

    async fn set_maximized(&self, _w: &Window, _on: bool) -> Result<(), WindowError> {
        Err(WindowError::NotSupported(
            "sway has no maximize; use window_fullscreen".into(),
        ))
    }

    async fn set_fullscreen(&self, w: &Window, on: bool) -> Result<(), WindowError> {
        self.command(
            &w.id,
            if on {
                "fullscreen enable"
            } else {
                "fullscreen disable"
            },
        )
        .await
    }

    async fn move_to_workspace(&self, w: &Window, workspace: &str) -> Result<(), WindowError> {
        let ws = validate_workspace(workspace)?;
        self.command(&w.id, &format!("move container to workspace {ws}"))
            .await
    }

    async fn details(&self) -> Value {
        let version = self
            .runner
            .run("swaymsg", &["-r".into(), "-t".into(), "get_version".into()])
            .await
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("human_readable").cloned())
            .unwrap_or(Value::Null);
        json!({ "compositor_version": version })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::fake::FakeRunner;

    const TREE: &str = r#"{"type": "root", "nodes": [
      {"type": "output", "name": "__i3", "nodes": [
        {"type": "workspace", "name": "__i3_scratch", "nodes": [], "floating_nodes": [
          {"type": "floating_con", "id": 40, "pid": 7, "app_id": "telegram", "name": "Chats",
           "nodes": [], "floating_nodes": [], "focused": false, "fullscreen_mode": 0}
        ]}
      ]},
      {"type": "output", "name": "eDP-1", "nodes": [
        {"type": "workspace", "name": "1", "nodes": [
          {"type": "con", "id": 10, "nodes": [
            {"type": "con", "id": 11, "pid": 100, "app_id": "kitty", "name": "vim",
             "nodes": [], "floating_nodes": [], "focused": true, "fullscreen_mode": 0},
            {"type": "con", "id": 12, "pid": 101, "app_id": null,
             "window_properties": {"class": "Firefox"}, "name": "Docs",
             "nodes": [], "floating_nodes": [], "focused": false, "fullscreen_mode": 1}
          ]}
        ], "floating_nodes": []}
      ]}
    ]}"#;

    #[test]
    fn tree_yields_leaf_views_with_workspace_and_state() {
        let w = parse_tree(&serde_json::from_str(TREE).unwrap());
        assert_eq!(w.len(), 3);
        let tg = w.iter().find(|w| w.id == "40").unwrap();
        assert!(tg.minimized && tg.floating && tg.workspace.is_none());
        let kitty = w.iter().find(|w| w.id == "11").unwrap();
        assert!(kitty.focused);
        assert_eq!(kitty.workspace.as_deref(), Some("1"));
        let ff = w.iter().find(|w| w.id == "12").unwrap();
        assert_eq!(ff.app, "Firefox", "xwayland falls back to WM class");
        assert!(ff.fullscreen);
    }

    #[tokio::test]
    async fn commands_are_scoped_by_con_id_and_failures_surface() {
        let fake = Arc::new(FakeRunner::default());
        fake.answer(
            "swaymsg -r -- [con_id=12] kill",
            Ok(r#"[{"success": false, "error": "nope"}]"#),
        );
        let s = Sway::new(fake.clone());
        let w = parse_tree(&serde_json::from_str(TREE).unwrap());
        let tg = w.iter().find(|w| w.id == "40").unwrap();
        s.focus(tg).await.unwrap();
        s.move_to_workspace(&w[1], "web").await.unwrap();
        let ff = w.iter().find(|w| w.id == "12").unwrap();
        let err = s.close(ff).await.unwrap_err().to_string();
        assert!(err.contains("nope"), "{err}");
        assert_eq!(
            fake.calls(),
            vec![
                "swaymsg -r -- [con_id=40] scratchpad show, floating disable, focus",
                "swaymsg -r -- [con_id=11] move container to workspace web",
                "swaymsg -r -- [con_id=12] kill",
            ]
        );
        assert!(matches!(
            s.set_maximized(ff, true).await,
            Err(WindowError::NotSupported(_))
        ));
    }

    #[test]
    fn con_id_rejects_criteria_injection() {
        assert!(con_id("12").is_ok());
        assert!(con_id("12] exec rm").is_err());
        assert!(con_id("").is_err());
    }
}
