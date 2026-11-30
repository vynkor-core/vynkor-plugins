//! EWMH window managers on X11 via `wmctrl` (list/focus/close/state/move),
//! `xprop` (active window, per-window state) and `xdotool` (minimize — EWMH
//! has no "add hidden" request wmctrl can send). All argv-only.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::backend::Backend;
use crate::model::{validate_workspace, Window, WindowError};
use crate::runner::Runner;

pub struct X11 {
    runner: Arc<dyn Runner>,
}

fn backend_err(e: String) -> WindowError {
    WindowError::Backend(format!("x11: {e}"))
}

fn window_id(id: &str) -> Result<&str, WindowError> {
    let ok = id
        .strip_prefix("0x")
        .map(|h| !h.is_empty() && h.len() <= 8 && h.chars().all(|c| c.is_ascii_hexdigit()))
        .unwrap_or(false);
    if ok {
        Ok(id)
    } else {
        Err(WindowError::BadParams(format!(
            "'{id}' is not an X11 window id"
        )))
    }
}

fn hex_value(s: &str) -> Option<u64> {
    u64::from_str_radix(s.trim().strip_prefix("0x")?, 16).ok()
}

/// `wmctrl -lpx`: `<id> <desktop> <pid> <instance.Class> <host> <title…>`.
pub fn parse_wmctrl(raw: &str, active: Option<u64>) -> Vec<Window> {
    raw.lines()
        .filter_map(|line| {
            let mut rest = line.trim_start();
            let mut cols = Vec::with_capacity(5);
            for _ in 0..5 {
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                if end == 0 {
                    break;
                }
                cols.push(&rest[..end]);
                rest = rest[end..].trim_start();
            }
            if cols.len() < 4 {
                return None;
            }
            let id = cols[0].to_string();
            let desktop = cols[1].parse::<i64>().ok().filter(|d| *d >= 0);
            let class = cols[3];
            let app = class.split_once('.').map(|(_, c)| c).unwrap_or(class);
            Some(Window {
                focused: active.is_some() && hex_value(&id) == active,
                app: app.to_string(),
                title: rest.trim_end().to_string(),
                pid: cols[2].parse::<u32>().ok().filter(|p| *p > 0),
                workspace: desktop.map(|d| d.to_string()),
                floating: false,
                fullscreen: false,
                maximized: false,
                minimized: false,
                focus_rank: None,
                id,
            })
        })
        .collect()
}

/// `xprop -root _NET_ACTIVE_WINDOW` → `…: window id # 0x3a00003`.
pub fn parse_active(raw: &str) -> Option<u64> {
    let id = raw.rsplit('#').next()?.trim();
    hex_value(id.split(',').next()?.trim()).filter(|v| *v != 0)
}

/// Apply `_NET_WM_STATE` atoms from `xprop -id <id> _NET_WM_STATE`.
pub fn apply_state(w: &mut Window, raw: &str) {
    let has = |atom: &str| raw.contains(atom);
    w.fullscreen = has("_NET_WM_STATE_FULLSCREEN");
    w.maximized = has("_NET_WM_STATE_MAXIMIZED_VERT") && has("_NET_WM_STATE_MAXIMIZED_HORZ");
    w.minimized = has("_NET_WM_STATE_HIDDEN");
}

impl X11 {
    pub fn new(runner: Arc<dyn Runner>) -> Self {
        Self { runner }
    }

    async fn wmctrl(&self, args: &[&str]) -> Result<(), WindowError> {
        let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        self.runner
            .run("wmctrl", &argv)
            .await
            .map(|_| ())
            .map_err(backend_err)
    }

    async fn wm_state(&self, w: &Window, on: bool, props: &str) -> Result<(), WindowError> {
        let id = window_id(&w.id)?;
        let spec = format!("{},{props}", if on { "add" } else { "remove" });
        self.wmctrl(&["-i", "-r", id, "-b", &spec]).await
    }
}

#[async_trait]
impl Backend for X11 {
    fn name(&self) -> &'static str {
        "x11"
    }

    async fn list(&self) -> Result<Vec<Window>, WindowError> {
        let raw = self
            .runner
            .run("wmctrl", &["-l".into(), "-p".into(), "-x".into()])
            .await
            .map_err(backend_err)?;
        let active = self
            .runner
            .run("xprop", &["-root".into(), "_NET_ACTIVE_WINDOW".into()])
            .await
            .ok()
            .and_then(|out| parse_active(&out));
        let mut windows = parse_wmctrl(&raw, active);
        for w in &mut windows {
            // State is best-effort: without xprop the booleans stay false
            // and explicit on/off still works (wmctrl add/remove is
            // idempotent).
            if let Ok(out) = self
                .runner
                .run(
                    "xprop",
                    &["-id".into(), w.id.clone(), "_NET_WM_STATE".into()],
                )
                .await
            {
                apply_state(w, &out);
            }
        }
        Ok(windows)
    }

    async fn focus(&self, w: &Window) -> Result<(), WindowError> {
        self.wmctrl(&["-i", "-a", window_id(&w.id)?]).await
    }

    async fn close(&self, w: &Window) -> Result<(), WindowError> {
        self.wmctrl(&["-i", "-c", window_id(&w.id)?]).await
    }

    async fn minimize(&self, w: &Window) -> Result<(), WindowError> {
        let id = window_id(&w.id)?.to_string();
        self.runner
            .run("xdotool", &["windowminimize".into(), id])
            .await
            .map(|_| ())
            .map_err(backend_err)
    }

    async fn restore(&self, w: &Window) -> Result<(), WindowError> {
        // _NET_ACTIVE_WINDOW un-iconifies as part of activation.
        self.focus(w).await
    }

    async fn set_maximized(&self, w: &Window, on: bool) -> Result<(), WindowError> {
        self.wm_state(w, on, "maximized_vert,maximized_horz").await
    }

    async fn set_fullscreen(&self, w: &Window, on: bool) -> Result<(), WindowError> {
        self.wm_state(w, on, "fullscreen").await
    }

    async fn move_to_workspace(&self, w: &Window, workspace: &str) -> Result<(), WindowError> {
        let ws = validate_workspace(workspace)?;
        if ws.parse::<u32>().is_err() {
            return Err(WindowError::BadParams(
                "X11 desktops are numbered from 0; pass a number".into(),
            ));
        }
        self.wmctrl(&["-i", "-r", window_id(&w.id)?, "-t", &ws])
            .await
    }

    async fn details(&self) -> Value {
        let wm = self
            .runner
            .run("wmctrl", &["-m".into()])
            .await
            .ok()
            .and_then(|out| {
                out.lines()
                    .find_map(|l| l.strip_prefix("Name:").map(|n| n.trim().to_string()))
            });
        json!({ "window_manager": wm })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::fake::FakeRunner;

    const WMCTRL: &str = "0x03a00003  0 4242   Navigator.firefox     host Docs — Mozilla Firefox\n\
                          0x01200007 -1 0      xfce4-panel.Xfce4-panel  host xfce4-panel\n\
                          0x04400001  1 77     kitty.kitty           host \n";

    #[test]
    fn wmctrl_lines_parse_with_spaces_in_titles() {
        let w = parse_wmctrl(WMCTRL, Some(0x3a00003));
        assert_eq!(w.len(), 3);
        assert_eq!(w[0].app, "firefox");
        assert_eq!(w[0].title, "Docs — Mozilla Firefox");
        assert_eq!(w[0].pid, Some(4242));
        assert!(w[0].focused);
        assert_eq!(w[1].workspace, None, "sticky desktop -1");
        assert_eq!(w[1].pid, None);
        assert_eq!(w[2].title, "");
        assert_eq!(w[2].workspace.as_deref(), Some("1"));
    }

    #[test]
    fn active_and_state_parse() {
        assert_eq!(
            parse_active("_NET_ACTIVE_WINDOW(WINDOW): window id # 0x3a00003"),
            Some(0x3a00003)
        );
        assert_eq!(
            parse_active("_NET_ACTIVE_WINDOW(WINDOW): window id # 0x0"),
            None
        );
        let mut w = parse_wmctrl(WMCTRL, None).remove(0);
        apply_state(
            &mut w,
            "_NET_WM_STATE(ATOM) = _NET_WM_STATE_MAXIMIZED_VERT, _NET_WM_STATE_MAXIMIZED_HORZ, _NET_WM_STATE_HIDDEN",
        );
        assert!(w.maximized && w.minimized && !w.fullscreen);
    }

    #[tokio::test]
    async fn actions_map_to_wmctrl_and_xdotool_argv() {
        let fake = Arc::new(FakeRunner::default());
        let x = X11::new(fake.clone());
        let w = parse_wmctrl(WMCTRL, None).remove(0);
        x.set_maximized(&w, true).await.unwrap();
        x.set_fullscreen(&w, false).await.unwrap();
        x.minimize(&w).await.unwrap();
        x.move_to_workspace(&w, "2").await.unwrap();
        assert!(matches!(
            x.move_to_workspace(&w, "web").await,
            Err(WindowError::BadParams(_))
        ));
        assert_eq!(
            fake.calls(),
            vec![
                "wmctrl -i -r 0x03a00003 -b add,maximized_vert,maximized_horz",
                "wmctrl -i -r 0x03a00003 -b remove,fullscreen",
                "xdotool windowminimize 0x03a00003",
                "wmctrl -i -r 0x03a00003 -t 2",
            ]
        );
    }

    #[test]
    fn window_ids_are_validated() {
        assert!(window_id("0x03a00003").is_ok());
        assert!(window_id("-c").is_err());
        assert!(window_id("0x123456789").is_err());
    }
}
