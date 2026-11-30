//! Backend-neutral window record and the plugin's error codes.

use serde::Serialize;

/// One top-level window as every backend reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Window {
    /// Backend-native id: Hyprland address (`0x55…`), sway `con_id`, X11
    /// window id (`0x03a00003`). Stable for the window's lifetime.
    pub id: String,
    /// Application id: Wayland `app_id` / Hyprland class / X11 WM_CLASS.
    pub app: String,
    pub title: String,
    pub pid: Option<u32>,
    pub workspace: Option<String>,
    pub focused: bool,
    pub floating: bool,
    pub fullscreen: bool,
    pub maximized: bool,
    pub minimized: bool,
    /// Lower = focused more recently. Used to break ties in fuzzy focus;
    /// not part of the wire shape.
    #[serde(skip)]
    pub focus_rank: Option<u32>,
}

impl Window {
    /// Short form used in ambiguity errors so the caller can retry by id.
    pub fn brief(&self) -> String {
        format!("{} ({}: {})", self.id, self.app, self.title)
    }
}

/// Tri-state for maximize/fullscreen: explicit target or flip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    On,
    Off,
    Toggle,
}

impl Toggle {
    pub fn parse(raw: Option<&str>) -> Result<Self, WindowError> {
        match raw.map(str::trim) {
            None | Some("toggle") => Ok(Self::Toggle),
            Some("on") => Ok(Self::On),
            Some("off") => Ok(Self::Off),
            Some(other) => Err(WindowError::BadParams(format!(
                "state must be on, off or toggle, got '{other}'"
            ))),
        }
    }

    /// Desired end state given the current one.
    pub fn target(self, current: bool) -> bool {
        match self {
            Self::On => true,
            Self::Off => false,
            Self::Toggle => !current,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowError {
    BadParams(String),
    NotFound(String),
    Ambiguous(String),
    NotSupported(String),
    NoBackend(String),
    Backend(String),
}

impl std::fmt::Display for WindowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (code, msg) = match self {
            Self::BadParams(m) => ("ERR_WINDOW_BAD_PARAMS", m),
            Self::NotFound(m) => ("ERR_WINDOW_NOT_FOUND", m),
            Self::Ambiguous(m) => ("ERR_WINDOW_AMBIGUOUS", m),
            Self::NotSupported(m) => ("ERR_WINDOW_NOT_SUPPORTED", m),
            Self::NoBackend(m) => ("ERR_WINDOW_NO_BACKEND", m),
            Self::Backend(m) => ("ERR_WINDOW_BACKEND", m),
        };
        write!(f, "{code}: {msg}")
    }
}

impl std::error::Error for WindowError {}

/// Workspace names reach compositor command strings (Hyprland Lua or
/// dispatch syntax, swaymsg, wmctrl), so only a conservative charset is
/// accepted: no quotes, commas, semicolons, brackets or whitespace.
pub fn validate_workspace(raw: &str) -> Result<String, WindowError> {
    let ws = raw.trim();
    let ok = !ws.is_empty()
        && ws.len() <= 64
        && ws
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.'));
    if ok {
        Ok(ws.to_string())
    } else {
        Err(WindowError::BadParams(format!(
            "workspace must be 1-64 chars of [A-Za-z0-9_-:.], got '{raw}'"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_parses_and_targets() {
        assert_eq!(Toggle::parse(None).unwrap(), Toggle::Toggle);
        assert!(Toggle::parse(Some("on")).unwrap().target(false));
        assert!(!Toggle::parse(Some("off")).unwrap().target(true));
        assert!(Toggle::Toggle.target(false));
        assert!(!Toggle::Toggle.target(true));
        assert!(Toggle::parse(Some("yes")).is_err());
    }

    #[test]
    fn workspace_names_reject_command_metacharacters() {
        assert_eq!(validate_workspace(" 3 ").unwrap(), "3");
        assert_eq!(
            validate_workspace("special:scratch").unwrap(),
            "special:scratch"
        );
        for bad in ["", "a b", "x\"y", "1,address:0x1", "a;b", "a)b", "é"] {
            assert!(validate_workspace(bad).is_err(), "{bad:?} accepted");
        }
        assert!(validate_workspace(&"a".repeat(65)).is_err());
    }

    #[test]
    fn errors_carry_their_code() {
        assert_eq!(
            WindowError::NotFound("x".into()).to_string(),
            "ERR_WINDOW_NOT_FOUND: x"
        );
    }
}
