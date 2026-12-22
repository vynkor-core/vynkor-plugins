//! The backend trait every compositor/WM adapter implements, plus startup
//! detection from the environment.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

#[cfg(not(target_os = "macos"))]
use crate::hypr::{Hyprland, UnixTransport};
use crate::model::{Window, WindowError};
#[cfg(not(target_os = "macos"))]
use crate::runner::RealRunner;
#[cfg(not(target_os = "macos"))]
use crate::sway::Sway;
#[cfg(not(target_os = "macos"))]
use crate::x11::X11;

/// Operator env var: `auto` (default), `hyprland`, `sway` or `x11`. macOS has
/// one backend and ignores it.
pub const BACKEND_ENV: &str = "WINDOW_PLUGIN_BACKEND";
/// Operator env var: per-request timeout in milliseconds (default 5000).
pub const TIMEOUT_MS_ENV: &str = "WINDOW_PLUGIN_TIMEOUT_MS";
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;

/// Window operations. Every mutating call receives the already-resolved
/// window so backends never re-query to find it.
#[async_trait]
pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;
    async fn list(&self) -> Result<Vec<Window>, WindowError>;
    async fn focus(&self, w: &Window) -> Result<(), WindowError>;
    async fn close(&self, w: &Window) -> Result<(), WindowError>;
    async fn minimize(&self, w: &Window) -> Result<(), WindowError>;
    async fn restore(&self, w: &Window) -> Result<(), WindowError>;
    /// Bring `w` to the wanted maximized state (the caller already folded
    /// toggle into a target using `w.maximized`).
    async fn set_maximized(&self, w: &Window, on: bool) -> Result<(), WindowError>;
    async fn set_fullscreen(&self, w: &Window, on: bool) -> Result<(), WindowError>;
    async fn move_to_workspace(&self, w: &Window, workspace: &str) -> Result<(), WindowError>;
    /// Backend-specific facts for `window_status`.
    async fn details(&self) -> Value;
}

/// What the environment says about the running session. Pure input to
/// [`choose`], so detection is testable without touching process env.
#[derive(Debug, Default, Clone)]
pub struct SessionEnv {
    pub hyprland_signature: Option<String>,
    pub hypr_socket_dir_exists: bool,
    pub swaysock: Option<String>,
    pub display: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Hyprland,
    Sway,
    X11,
}

/// Pick a backend kind from the operator choice and session facts.
pub fn choose(pref: &str, env: &SessionEnv) -> Result<Kind, WindowError> {
    match pref.trim().to_ascii_lowercase().as_str() {
        "hyprland" => return Ok(Kind::Hyprland),
        "sway" => return Ok(Kind::Sway),
        "x11" => return Ok(Kind::X11),
        "" | "auto" => {}
        other => {
            return Err(WindowError::BadParams(format!(
                "invalid {BACKEND_ENV} '{other}' (expected auto/hyprland/sway/x11)"
            )))
        }
    }
    if env.hyprland_signature.is_some() || env.hypr_socket_dir_exists {
        return Ok(Kind::Hyprland);
    }
    if env.swaysock.is_some() {
        return Ok(Kind::Sway);
    }
    if env.display.is_some() {
        return Ok(Kind::X11);
    }
    Err(WindowError::NoBackend(
        "no supported session: need Hyprland, sway (SWAYSOCK) or an X11 DISPLAY \
         (GNOME/KDE Wayland expose no window-control API to clients)"
            .into(),
    ))
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

pub fn runtime_dir() -> Option<PathBuf> {
    non_empty_env("XDG_RUNTIME_DIR").map(PathBuf::from)
}

pub fn session_env() -> SessionEnv {
    SessionEnv {
        hyprland_signature: non_empty_env("HYPRLAND_INSTANCE_SIGNATURE"),
        hypr_socket_dir_exists: runtime_dir()
            .map(|d| d.join("hypr"))
            .as_deref()
            .map(Path::is_dir)
            .unwrap_or(false),
        swaysock: non_empty_env("SWAYSOCK"),
        display: non_empty_env("DISPLAY"),
    }
}

pub fn timeout_from_env() -> Duration {
    let ms = non_empty_env(TIMEOUT_MS_ENV)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .unwrap_or(DEFAULT_TIMEOUT_MS);
    Duration::from_millis(ms)
}

/// The macOS backend always exists; a missing permission is reported by the
/// actions themselves.
#[cfg(target_os = "macos")]
pub fn from_env() -> Result<Arc<dyn Backend>, WindowError> {
    Ok(Arc::new(crate::macos::MacWindows::default()))
}

/// Build the live backend, or explain why there is none. A missing
/// backend is not fatal: the plugin stays registered and every action
/// answers `ERR_WINDOW_NO_BACKEND`.
#[cfg(not(target_os = "macos"))]
pub fn from_env() -> Result<Arc<dyn Backend>, WindowError> {
    let pref = non_empty_env(BACKEND_ENV).unwrap_or_else(|| "auto".into());
    let timeout = timeout_from_env();
    Ok(match choose(&pref, &session_env())? {
        Kind::Hyprland => Arc::new(Hyprland::new(Arc::new(UnixTransport { timeout }))),
        Kind::Sway => Arc::new(Sway::new(Arc::new(RealRunner { timeout }))),
        Kind::X11 => Arc::new(X11::new(Arc::new(RealRunner { timeout }))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_prefers_hyprland_then_sway_then_x11() {
        let mut env = SessionEnv {
            display: Some(":0".into()),
            swaysock: Some("/run/sway.sock".into()),
            hyprland_signature: Some("sig".into()),
            ..Default::default()
        };
        assert_eq!(choose("auto", &env).unwrap(), Kind::Hyprland);
        env.hyprland_signature = None;
        assert_eq!(choose("", &env).unwrap(), Kind::Sway);
        env.swaysock = None;
        assert_eq!(choose("auto", &env).unwrap(), Kind::X11);
        env.display = None;
        env.hypr_socket_dir_exists = true;
        assert_eq!(choose("auto", &env).unwrap(), Kind::Hyprland);
    }

    #[test]
    fn nothing_detected_is_no_backend_and_pins_override() {
        let env = SessionEnv::default();
        assert!(matches!(
            choose("auto", &env),
            Err(WindowError::NoBackend(_))
        ));
        assert_eq!(choose("SWAY", &env).unwrap(), Kind::Sway);
        assert!(matches!(
            choose("kwin", &env),
            Err(WindowError::BadParams(_))
        ));
    }
}
