//! Hyprland over its request socket (`$XDG_RUNTIME_DIR/hypr/<sig>/.socket.sock`).
//!
//! Talking to the socket directly (what `hyprctl` does) needs no host
//! binary. One request per connection: write the command, read to EOF.
//!
//! Hyprland 0.55+ can run a Lua config, and then `dispatch` takes a Lua
//! expression (`hl.dsp.focus({ window = "address:0x…" })`) instead of the
//! classic `focuswindow address:0x…`. The mode is probed before every
//! mutation with `eval return 1`, which a Lua-mode compositor answers `ok`
//! and a classic one answers `unknown request`. Every value interpolated
//! into a command is validated first (hex address, restricted workspace
//! charset), so neither syntax can be injected into.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::backend::{runtime_dir, Backend};
use crate::model::{validate_workspace, Window, WindowError};

/// Workspace minimized windows are parked on (Hyprland has no minimize).
pub const MINIMIZED_WORKSPACE: &str = "special:minimized";
const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

#[async_trait]
pub trait Transport: Send + Sync {
    async fn request(&self, msg: &str) -> Result<String, String>;
    fn describe(&self) -> String {
        String::new()
    }
}

pub struct UnixTransport {
    pub timeout: Duration,
}

/// Socket for the running instance: the signature from the environment,
/// else the most recently started instance under `$XDG_RUNTIME_DIR/hypr`
/// (the kernel may have been started outside the compositor's env).
pub fn socket_path(signature: Option<&str>, runtime: Option<&Path>) -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(rt) = runtime {
        roots.push(rt.join("hypr"));
    }
    // Hyprland < 0.40 kept its sockets here.
    roots.push(PathBuf::from("/tmp/hypr"));
    socket_path_in(signature, &roots)
}

fn socket_path_in(signature: Option<&str>, roots: &[PathBuf]) -> Option<PathBuf> {
    if let Some(sig) = signature {
        return roots
            .iter()
            .map(|r| r.join(sig).join(".socket.sock"))
            .find(|p| p.exists());
    }
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let sock = entry.path().join(".socket.sock");
            if !sock.exists() {
                continue;
            }
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
                best = Some((mtime, sock));
            }
        }
    }
    best.map(|(_, p)| p)
}

impl UnixTransport {
    fn path(&self) -> Result<PathBuf, String> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .ok()
            .filter(|s| !s.trim().is_empty());
        socket_path(sig.as_deref(), runtime_dir().as_deref())
            .ok_or_else(|| "no Hyprland request socket found (is Hyprland running?)".to_string())
    }
}

#[async_trait]
impl Transport for UnixTransport {
    async fn request(&self, msg: &str) -> Result<String, String> {
        let path = self.path()?;
        let work = async {
            let mut stream = UnixStream::connect(&path)
                .await
                .map_err(|e| format!("connect {}: {e}", path.display()))?;
            stream
                .write_all(msg.as_bytes())
                .await
                .map_err(|e| format!("write: {e}"))?;
            let mut buf = Vec::new();
            let mut chunk = [0u8; 16 * 1024];
            loop {
                let n = stream
                    .read(&mut chunk)
                    .await
                    .map_err(|e| format!("read: {e}"))?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_REPLY_BYTES {
                    return Err("reply exceeds 8 MiB".to_string());
                }
            }
            Ok(String::from_utf8_lossy(&buf).into_owned())
        };
        tokio::time::timeout(self.timeout, work)
            .await
            .map_err(|_| {
                format!(
                    "Hyprland socket timed out after {} ms",
                    self.timeout.as_millis()
                )
            })?
    }

    fn describe(&self) -> String {
        self.path()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    }
}

pub struct Hyprland {
    transport: Arc<dyn Transport>,
}

fn backend_err(e: String) -> WindowError {
    WindowError::Backend(format!("hyprland: {e}"))
}

fn parse_json(raw: &str, what: &str) -> Result<Value, WindowError> {
    serde_json::from_str(raw)
        .map_err(|e| backend_err(format!("bad {what} JSON ({e}): {}", truncate(raw))))
}

fn truncate(s: &str) -> String {
    let t = s.trim();
    if t.len() > 200 {
        format!(
            "{}…",
            &t[..t.char_indices().nth(200).map(|(i, _)| i).unwrap_or(t.len())]
        )
    } else {
        t.to_string()
    }
}

/// Hyprland window addresses are hex pointers. Anything else never reaches
/// a command string.
pub fn validate_address(id: &str) -> Result<&str, WindowError> {
    let ok = id
        .strip_prefix("0x")
        .map(|h| !h.is_empty() && h.len() <= 16 && h.chars().all(|c| c.is_ascii_hexdigit()))
        .unwrap_or(false);
    if ok {
        Ok(id)
    } else {
        Err(WindowError::BadParams(format!(
            "'{id}' is not a Hyprland window address"
        )))
    }
}

/// `j/clients` (+ the active window's address) → windows.
pub fn parse_clients(clients: &Value, active_address: Option<&str>) -> Vec<Window> {
    let Some(list) = clients.as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter(|c| c.get("mapped").and_then(Value::as_bool).unwrap_or(true))
        .filter_map(|c| {
            let id = c.get("address")?.as_str()?.to_string();
            let workspace = c
                .get("workspace")
                .and_then(|w| w.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string);
            // 0.4x+: integer bitmask (1 = maximized, 2 = fullscreen).
            // Older: bool plus fullscreenMode (1 = maximized).
            let (fullscreen, maximized) = match c.get("fullscreen") {
                Some(Value::Number(n)) => {
                    let bits = n.as_u64().unwrap_or(0);
                    (bits & 2 != 0, bits & 1 != 0 && bits & 2 == 0)
                }
                Some(Value::Bool(true)) => {
                    let mode = c.get("fullscreenMode").and_then(Value::as_u64).unwrap_or(0);
                    (mode != 1, mode == 1)
                }
                _ => (false, false),
            };
            Some(Window {
                focused: active_address == Some(id.as_str()),
                app: c
                    .get("class")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                title: c
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                pid: c
                    .get("pid")
                    .and_then(Value::as_i64)
                    .filter(|p| *p > 0)
                    .map(|p| p as u32),
                minimized: workspace.as_deref() == Some(MINIMIZED_WORKSPACE),
                workspace,
                floating: c.get("floating").and_then(Value::as_bool).unwrap_or(false),
                fullscreen,
                maximized,
                focus_rank: c
                    .get("focusHistoryID")
                    .and_then(Value::as_i64)
                    .filter(|r| *r >= 0)
                    .map(|r| r as u32),
                id,
            })
        })
        .collect()
}

/// Dispatch command builders. `lua` selects the Hyprland 0.55+ Lua syntax.
pub mod cmd {
    fn target(addr: &str) -> String {
        format!("window = \"address:{addr}\"")
    }

    pub fn focus(lua: bool, addr: &str) -> String {
        if lua {
            format!("dispatch hl.dsp.focus({{ {} }})", target(addr))
        } else {
            format!("dispatch focuswindow address:{addr}")
        }
    }

    pub fn close(lua: bool, addr: &str) -> String {
        if lua {
            format!("dispatch hl.dsp.window.close({{ {} }})", target(addr))
        } else {
            format!("dispatch closewindow address:{addr}")
        }
    }

    /// Move without following. `ws` must already be validated.
    pub fn move_silent(lua: bool, addr: &str, ws: &str) -> String {
        if lua {
            format!(
                "dispatch hl.dsp.window.move({{ workspace = \"{ws}\", follow = false, {} }})",
                target(addr)
            )
        } else {
            let ws = if ws.parse::<i64>().is_ok()
                || ws.starts_with("special:")
                || ws.starts_with("name:")
            {
                ws.to_string()
            } else {
                format!("name:{ws}")
            };
            format!("dispatch movetoworkspacesilent {ws},address:{addr}")
        }
    }

    /// Toggle maximized (`maximized = true`) or real fullscreen. The Lua
    /// dispatcher takes the window; the classic one acts on the focused
    /// window, so the caller focuses first in that mode.
    pub fn fullscreen_toggle(lua: bool, addr: &str, maximized: bool) -> String {
        if lua {
            if maximized {
                format!(
                    "dispatch hl.dsp.window.fullscreen({{ mode = \"maximized\", {} }})",
                    target(addr)
                )
            } else {
                format!("dispatch hl.dsp.window.fullscreen({{ {} }})", target(addr))
            }
        } else {
            format!("dispatch fullscreen {}", if maximized { 1 } else { 0 })
        }
    }
}

impl Hyprland {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self { transport }
    }

    async fn req(&self, msg: &str) -> Result<String, WindowError> {
        self.transport.request(msg).await.map_err(backend_err)
    }

    /// `true` when the compositor runs a Lua config.
    pub async fn lua_mode(&self) -> Result<bool, WindowError> {
        Ok(self.req("eval return 1").await?.trim() == "ok")
    }

    async fn dispatch(&self, command: &str) -> Result<(), WindowError> {
        let reply = self.req(command).await?;
        if reply.trim() == "ok" {
            Ok(())
        } else {
            Err(backend_err(truncate(&reply)))
        }
    }

    async fn active_workspace(&self) -> Result<String, WindowError> {
        let ws = parse_json(&self.req("j/activeworkspace").await?, "activeworkspace")?;
        let name = ws
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| backend_err("active workspace has no name".into()))?;
        validate_workspace(name)
            .map_err(|_| backend_err(format!("active workspace '{name}' has an unsupported name")))
    }

    async fn toggle_fullscreen(&self, w: &Window, maximized: bool) -> Result<(), WindowError> {
        let addr = validate_address(&w.id)?;
        let lua = self.lua_mode().await?;
        if !lua {
            self.dispatch(&cmd::focus(false, addr)).await?;
        }
        self.dispatch(&cmd::fullscreen_toggle(lua, addr, maximized))
            .await
    }
}

#[async_trait]
impl Backend for Hyprland {
    fn name(&self) -> &'static str {
        "hyprland"
    }

    async fn list(&self) -> Result<Vec<Window>, WindowError> {
        let clients = parse_json(&self.req("j/clients").await?, "clients")?;
        let active = parse_json(&self.req("j/activewindow").await?, "activewindow")?;
        let active_addr = active.get("address").and_then(Value::as_str);
        Ok(parse_clients(&clients, active_addr))
    }

    async fn focus(&self, w: &Window) -> Result<(), WindowError> {
        if w.minimized {
            return self.restore(w).await;
        }
        let lua = self.lua_mode().await?;
        self.dispatch(&cmd::focus(lua, validate_address(&w.id)?))
            .await
    }

    async fn close(&self, w: &Window) -> Result<(), WindowError> {
        let lua = self.lua_mode().await?;
        self.dispatch(&cmd::close(lua, validate_address(&w.id)?))
            .await
    }

    async fn minimize(&self, w: &Window) -> Result<(), WindowError> {
        let lua = self.lua_mode().await?;
        self.dispatch(&cmd::move_silent(
            lua,
            validate_address(&w.id)?,
            MINIMIZED_WORKSPACE,
        ))
        .await
    }

    async fn restore(&self, w: &Window) -> Result<(), WindowError> {
        let addr = validate_address(&w.id)?;
        let lua = self.lua_mode().await?;
        if w.minimized {
            let ws = self.active_workspace().await?;
            self.dispatch(&cmd::move_silent(lua, addr, &ws)).await?;
        }
        self.dispatch(&cmd::focus(lua, addr)).await
    }

    async fn set_maximized(&self, w: &Window, on: bool) -> Result<(), WindowError> {
        if w.maximized == on {
            return Ok(());
        }
        // From fullscreen, the maximized dispatcher switches straight to
        // maximized; to leave maximized it toggles back to normal.
        self.toggle_fullscreen(w, true).await
    }

    async fn set_fullscreen(&self, w: &Window, on: bool) -> Result<(), WindowError> {
        if w.fullscreen == on {
            return Ok(());
        }
        self.toggle_fullscreen(w, false).await
    }

    async fn move_to_workspace(&self, w: &Window, workspace: &str) -> Result<(), WindowError> {
        let ws = validate_workspace(workspace)?;
        let lua = self.lua_mode().await?;
        self.dispatch(&cmd::move_silent(lua, validate_address(&w.id)?, &ws))
            .await
    }

    async fn details(&self) -> Value {
        let version = match self.req("j/version").await {
            Ok(raw) => serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.get("version").or_else(|| v.get("tag")).cloned())
                .unwrap_or(Value::Null),
            Err(_) => Value::Null,
        };
        let lua = self.lua_mode().await.ok();
        json!({
            "socket": self.transport.describe(),
            "compositor_version": version,
            "lua_dispatch": lua,
        })
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Mutex;

    /// Scripted Hyprland socket: canned replies per request prefix; every
    /// request is recorded.
    pub struct FakeHypr {
        pub lua: bool,
        pub clients: Mutex<String>,
        pub active: Mutex<String>,
        pub dispatch_reply: Mutex<String>,
        pub sent: Mutex<Vec<String>>,
    }

    impl FakeHypr {
        pub fn new(lua: bool, clients: &str, active: &str) -> Self {
            Self {
                lua,
                clients: Mutex::new(clients.into()),
                active: Mutex::new(active.into()),
                dispatch_reply: Mutex::new("ok".into()),
                sent: Mutex::new(Vec::new()),
            }
        }

        pub fn dispatches(&self) -> Vec<String> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.starts_with("dispatch "))
                .cloned()
                .collect()
        }
    }

    #[async_trait]
    impl Transport for FakeHypr {
        async fn request(&self, msg: &str) -> Result<String, String> {
            self.sent.lock().unwrap().push(msg.to_string());
            Ok(match msg {
                "eval return 1" => if self.lua { "ok" } else { "unknown request" }.to_string(),
                "j/clients" => self.clients.lock().unwrap().clone(),
                "j/activewindow" => self.active.lock().unwrap().clone(),
                "j/activeworkspace" => r#"{"id": 3, "name": "3"}"#.to_string(),
                "j/version" => r#"{"version": "0.57.2"}"#.to_string(),
                m if m.starts_with("dispatch ") => self.dispatch_reply.lock().unwrap().clone(),
                _ => "unknown request".to_string(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeHypr;
    use super::*;

    /// Trimmed from a live Hyprland 0.57.2 `j/clients` reply.
    pub const CLIENTS: &str = r#"[
      {"address": "0x5566079bab20", "mapped": true, "hidden": false,
       "workspace": {"address": "special:vyntest", "type": "special", "name": "3"},
       "floating": false, "class": "kitty", "title": "vim notes.md", "pid": 3137780,
       "fullscreen": 0, "fullscreenClient": 0, "focusHistoryID": 0},
      {"address": "0x55660aa00010", "mapped": true,
       "workspace": {"id": 2, "name": "2"}, "floating": true, "class": "firefox",
       "title": "Docs", "pid": 42, "fullscreen": 1, "focusHistoryID": 1},
      {"address": "0x55660aa00020", "mapped": true,
       "workspace": {"id": -98, "name": "special:minimized"}, "class": "telegram",
       "title": "Chats", "pid": 43, "fullscreen": 2, "focusHistoryID": 2},
      {"address": "0x55660aa00030", "mapped": false, "workspace": {"name": "1"},
       "class": "ghost", "title": "", "pid": -1, "fullscreen": 0}
    ]"#;
    const ACTIVE: &str = r#"{"address": "0x5566079bab20"}"#;

    #[test]
    fn clients_parse_state_bits_and_skip_unmapped() {
        let v: Value = serde_json::from_str(CLIENTS).unwrap();
        let w = parse_clients(&v, Some("0x5566079bab20"));
        assert_eq!(w.len(), 3, "unmapped window dropped");
        assert!(w[0].focused && !w[0].fullscreen && !w[0].maximized);
        assert_eq!(w[0].pid, Some(3137780));
        assert_eq!(w[0].focus_rank, Some(0));
        assert!(w[1].maximized && !w[1].fullscreen && w[1].floating);
        assert!(w[2].fullscreen && w[2].minimized);
    }

    #[test]
    fn legacy_bool_fullscreen_reads_mode() {
        let v = serde_json::json!([
            {"address": "0x1", "fullscreen": true, "fullscreenMode": 1, "class": "a", "title": ""},
            {"address": "0x2", "fullscreen": true, "fullscreenMode": 0, "class": "b", "title": ""}
        ]);
        let w = parse_clients(&v, None);
        assert!(w[0].maximized && !w[0].fullscreen);
        assert!(w[1].fullscreen && !w[1].maximized);
    }

    #[test]
    fn addresses_must_be_hex() {
        assert!(validate_address("0x5566079bab20").is_ok());
        for bad in [
            "5566",
            "0x",
            "0xZZ",
            "0x1\" }) hl.exec_cmd(\"rm",
            "0x11111111111111111",
        ] {
            assert!(validate_address(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn command_syntax_per_mode() {
        let a = "0xabc";
        assert_eq!(
            cmd::focus(true, a),
            r#"dispatch hl.dsp.focus({ window = "address:0xabc" })"#
        );
        assert_eq!(cmd::focus(false, a), "dispatch focuswindow address:0xabc");
        assert_eq!(cmd::close(false, a), "dispatch closewindow address:0xabc");
        assert_eq!(
            cmd::move_silent(true, a, "special:minimized"),
            r#"dispatch hl.dsp.window.move({ workspace = "special:minimized", follow = false, window = "address:0xabc" })"#
        );
        assert_eq!(
            cmd::move_silent(false, a, "4"),
            "dispatch movetoworkspacesilent 4,address:0xabc"
        );
        assert_eq!(
            cmd::move_silent(false, a, "web"),
            "dispatch movetoworkspacesilent name:web,address:0xabc"
        );
        assert_eq!(
            cmd::fullscreen_toggle(true, a, true),
            r#"dispatch hl.dsp.window.fullscreen({ mode = "maximized", window = "address:0xabc" })"#
        );
        assert_eq!(
            cmd::fullscreen_toggle(false, a, true),
            "dispatch fullscreen 1"
        );
    }

    #[tokio::test]
    async fn list_marks_the_active_window() {
        let fake = Arc::new(FakeHypr::new(true, CLIENTS, ACTIVE));
        let h = Hyprland::new(fake);
        let w = h.list().await.unwrap();
        assert_eq!(w.iter().filter(|w| w.focused).count(), 1);
        assert_eq!(w.iter().find(|w| w.focused).unwrap().app, "kitty");
    }

    #[tokio::test]
    async fn restore_moves_minimized_to_the_active_workspace_then_focuses() {
        let fake = Arc::new(FakeHypr::new(true, CLIENTS, ACTIVE));
        let h = Hyprland::new(fake.clone());
        let w = h.list().await.unwrap();
        h.focus(&w[2]).await.unwrap();
        let d = fake.dispatches();
        assert_eq!(d.len(), 2, "{d:?}");
        assert!(d[0].contains("workspace = \"3\""), "{d:?}");
        assert!(d[1].starts_with("dispatch hl.dsp.focus"), "{d:?}");
    }

    #[tokio::test]
    async fn legacy_fullscreen_focuses_first_and_noop_when_already_there() {
        let fake = Arc::new(FakeHypr::new(false, CLIENTS, ACTIVE));
        let h = Hyprland::new(fake.clone());
        let w = h.list().await.unwrap();
        h.set_maximized(&w[1], true).await.unwrap();
        assert!(
            fake.dispatches().is_empty(),
            "already maximized: no dispatch"
        );
        h.set_maximized(&w[0], true).await.unwrap();
        assert_eq!(
            fake.dispatches(),
            vec![
                "dispatch focuswindow address:0x5566079bab20",
                "dispatch fullscreen 1"
            ]
        );
    }

    #[tokio::test]
    async fn compositor_errors_surface_verbatim() {
        let fake = Arc::new(FakeHypr::new(true, CLIENTS, ACTIVE));
        *fake.dispatch_reply.lock().unwrap() = "warning: hl.focus: window not found".into();
        let h = Hyprland::new(fake);
        let w = h.list().await.unwrap();
        let err = h.focus(&w[0]).await.unwrap_err().to_string();
        assert!(
            err.starts_with("ERR_WINDOW_BACKEND") && err.contains("window not found"),
            "{err}"
        );
    }

    #[test]
    fn socket_path_prefers_signature_then_newest_instance() {
        let dir = std::env::temp_dir().join(format!("window-hypr-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sig in ["old", "new"] {
            let d = dir.join("hypr").join(sig);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(".socket.sock"), b"").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let roots = [dir.join("hypr")];
        assert_eq!(
            socket_path_in(Some("old"), &roots).unwrap(),
            dir.join("hypr/old/.socket.sock")
        );
        assert_eq!(
            socket_path_in(None, &roots).unwrap(),
            dir.join("hypr/new/.socket.sock")
        );
        assert!(socket_path_in(Some("missing"), &roots).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
