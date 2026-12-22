//! Session detection, tool discovery and argv per tool.

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::keys::Combo;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session {
    Wayland,
    X11,
    MacOs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Wtype,
    Xdotool,
    Ydotool,
    /// Core Graphics events, posted by this process; nothing is spawned.
    Quartz,
}

impl Tool {
    pub fn bin(self) -> &'static str {
        match self {
            Self::Wtype => "wtype",
            Self::Xdotool => "xdotool",
            Self::Ydotool => "ydotool",
            Self::Quartz => "quartz",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn parse(s: Option<&str>) -> Result<Self, String> {
        match s.unwrap_or("left") {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "middle" => Ok(Self::Middle),
            o => Err(format!("button must be left, right or middle, got '{o}'")),
        }
    }
}

/// One spawn: argv plus optional stdin bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub tool: Tool,
    pub args: Vec<String>,
    pub stdin: Option<String>,
}

#[async_trait]
pub trait Runner: Send + Sync {
    async fn run(&self, inv: &Invocation) -> Result<(), String>;
    fn has(&self, tool: Tool) -> bool;
}

pub struct RealRunner {
    pub timeout: Duration,
}

/// `$PATH` lookup without spawning.
pub fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

#[async_trait]
impl Runner for RealRunner {
    async fn run(&self, inv: &Invocation) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        if inv.tool == Tool::Quartz {
            let inv = inv.clone();
            return tokio::task::spawn_blocking(move || crate::macos::perform(&inv))
                .await
                .map_err(|e| format!("quartz: {e}"))?;
        }
        let bin = inv.tool.bin();
        let mut child = Command::new(bin)
            .args(&inv.args)
            .stdin(if inv.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot run {bin}: {e}"))?;
        if let Some(text) = &inv.stdin {
            let mut stdin = child.stdin.take().expect("piped");
            stdin
                .write_all(text.as_bytes())
                .await
                .map_err(|e| format!("{bin} stdin: {e}"))?;
        }
        let out = tokio::time::timeout(self.timeout, child.wait_with_output())
            .await
            .map_err(|_| format!("{bin} timed out"))?
            .map_err(|e| format!("{bin}: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{bin} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    fn has(&self, tool: Tool) -> bool {
        #[cfg(target_os = "macos")]
        if tool == Tool::Quartz {
            return vynkor_mac_native::permission::accessibility(false);
        }
        on_path(tool.bin())
    }
}

/// The session this plugin runs in. macOS has one kind.
pub fn current_session() -> Option<Session> {
    if cfg!(target_os = "macos") {
        return Some(Session::MacOs);
    }
    let env = |k: &str| std::env::var(k).ok();
    detect_session(env("WAYLAND_DISPLAY").as_deref(), env("DISPLAY").as_deref())
}

pub fn detect_session(wayland: Option<&str>, display: Option<&str>) -> Option<Session> {
    if wayland.is_some_and(|s| !s.is_empty()) {
        Some(Session::Wayland)
    } else if display.is_some_and(|s| !s.is_empty()) {
        Some(Session::X11)
    } else {
        None
    }
}

pub fn keyboard_tool(session: Session) -> Tool {
    match session {
        Session::Wayland => Tool::Wtype,
        Session::X11 => Tool::Xdotool,
        Session::MacOs => Tool::Quartz,
    }
}

pub fn pointer_tool(session: Session) -> Tool {
    match session {
        Session::Wayland => Tool::Ydotool,
        Session::X11 => Tool::Xdotool,
        Session::MacOs => Tool::Quartz,
    }
}

/// Text goes through stdin: `wtype -` / `xdotool type --file -`.
pub fn type_text(tool: Tool, text: &str) -> Invocation {
    let args: Vec<&str> = match tool {
        Tool::Wtype => vec!["-"],
        Tool::Quartz => vec!["type"],
        _ => vec!["type", "--clearmodifiers", "--delay", "12", "--file", "-"],
    };
    Invocation {
        tool,
        args: args.into_iter().map(String::from).collect(),
        stdin: Some(text.to_string()),
    }
}

pub fn key(tool: Tool, c: &Combo) -> Invocation {
    let args = match tool {
        Tool::Wtype => {
            let mut a = Vec::new();
            for m in &c.modifiers {
                a.extend(["-M".to_string(), m.wtype().to_string()]);
            }
            a.extend(["-k".to_string(), c.key.clone()]);
            for m in c.modifiers.iter().rev() {
                a.extend(["-m".to_string(), m.wtype().to_string()]);
            }
            a
        }
        Tool::Quartz => {
            let mut a = vec!["key".to_string(), c.key.clone()];
            a.extend(c.modifiers.iter().map(|m| m.xdotool().to_string()));
            a
        }
        _ => {
            let mut parts: Vec<&str> = c.modifiers.iter().map(|m| m.xdotool()).collect();
            parts.push(&c.key);
            vec!["key".into(), "--clearmodifiers".into(), parts.join("+")]
        }
    };
    Invocation {
        tool,
        args,
        stdin: None,
    }
}

pub fn click(tool: Tool, b: Button) -> Invocation {
    let args = match tool {
        // ydotool click: button code | 0x40 down | 0x80 up.
        Tool::Ydotool => vec![
            "click".to_string(),
            match b {
                Button::Left => "0xC0",
                Button::Right => "0xC1",
                Button::Middle => "0xC2",
            }
            .to_string(),
        ],
        Tool::Quartz => vec![
            "click".to_string(),
            match b {
                Button::Left => "left",
                Button::Right => "right",
                Button::Middle => "middle",
            }
            .to_string(),
        ],
        _ => vec![
            "click".to_string(),
            match b {
                Button::Left => "1",
                Button::Middle => "2",
                Button::Right => "3",
            }
            .to_string(),
        ],
    };
    Invocation {
        tool,
        args,
        stdin: None,
    }
}

pub fn move_to(tool: Tool, x: i32, y: i32, relative: bool) -> Invocation {
    let args = match (tool, relative) {
        (Tool::Ydotool, false) => vec![
            "mousemove".into(),
            "--absolute".into(),
            "-x".into(),
            x.to_string(),
            "-y".into(),
            y.to_string(),
        ],
        (Tool::Ydotool, true) => vec![
            "mousemove".into(),
            "-x".into(),
            x.to_string(),
            "-y".into(),
            y.to_string(),
        ],
        (Tool::Quartz, _) => vec![
            if relative { "move-by" } else { "move" }.into(),
            x.to_string(),
            y.to_string(),
        ],
        (_, false) => vec!["mousemove".into(), x.to_string(), y.to_string()],
        (_, true) => vec![
            "mousemove_relative".into(),
            "--".into(),
            x.to_string(),
            y.to_string(),
        ],
    };
    Invocation {
        tool,
        args,
        stdin: None,
    }
}

/// Positive `steps` scroll down.
pub fn scroll(tool: Tool, steps: i32) -> Invocation {
    let args = match tool {
        Tool::Ydotool => vec![
            "mousemove".into(),
            "--wheel".into(),
            "-x".into(),
            "0".into(),
            "-y".into(),
            (-steps).to_string(),
        ],
        Tool::Quartz => vec!["scroll".into(), steps.to_string()],
        _ => vec![
            "click".into(),
            "--repeat".into(),
            steps.unsigned_abs().to_string(),
            if steps > 0 { "5" } else { "4" }.into(),
        ],
    };
    Invocation {
        tool,
        args,
        stdin: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::parse_combo;

    #[test]
    fn argv_per_tool() {
        let c = parse_combo("ctrl+shift+t").unwrap();
        assert_eq!(
            key(Tool::Wtype, &c).args,
            vec!["-M", "ctrl", "-M", "shift", "-k", "t", "-m", "shift", "-m", "ctrl"]
        );
        assert_eq!(
            key(Tool::Xdotool, &c).args,
            vec!["key", "--clearmodifiers", "ctrl+shift+t"]
        );
        assert_eq!(
            key(Tool::Quartz, &c).args,
            vec!["key", "t", "ctrl", "shift"]
        );
        assert_eq!(scroll(Tool::Quartz, 3).args, vec!["scroll", "3"]);
        let t = type_text(Tool::Wtype, "-rf; $(x)");
        assert_eq!(t.args, vec!["-"]);
        assert_eq!(t.stdin.as_deref(), Some("-rf; $(x)"), "text never on argv");
        assert_eq!(click(Tool::Xdotool, Button::Right).args, vec!["click", "3"]);
        assert_eq!(
            click(Tool::Ydotool, Button::Left).args,
            vec!["click", "0xC0"]
        );
        assert_eq!(
            move_to(Tool::Xdotool, -5, 3, true).args,
            vec!["mousemove_relative", "--", "-5", "3"]
        );
        assert_eq!(
            scroll(Tool::Xdotool, -2).args,
            vec!["click", "--repeat", "2", "4"]
        );
    }

    #[test]
    fn sessions() {
        assert_eq!(
            detect_session(Some("wayland-1"), Some(":0")),
            Some(Session::Wayland)
        );
        assert_eq!(detect_session(None, Some(":0")), Some(Session::X11));
        assert_eq!(detect_session(Some(""), None), None);
    }
}
