//! Key combos: `ctrl+shift+t`, `Return`, `alt+F4`, `super+space`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Super,
}

impl Modifier {
    fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => Some(Self::Ctrl),
            "shift" => Some(Self::Shift),
            "alt" => Some(Self::Alt),
            "super" | "logo" | "win" | "meta" | "cmd" => Some(Self::Super),
            _ => None,
        }
    }

    /// `wtype -M` names.
    pub fn wtype(self) -> &'static str {
        match self {
            Self::Ctrl => "ctrl",
            Self::Shift => "shift",
            Self::Alt => "alt",
            Self::Super => "logo",
        }
    }

    /// `xdotool key` names.
    pub fn xdotool(self) -> &'static str {
        match self {
            Self::Ctrl => "ctrl",
            Self::Shift => "shift",
            Self::Alt => "alt",
            Self::Super => "super",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Combo {
    pub modifiers: Vec<Modifier>,
    /// XKB keysym name (`Return`, `Tab`, `F5`, `Left`) or one character.
    pub key: String,
}

/// Friendly aliases → keysym names.
fn keysym(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "enter" | "return" => "Return".into(),
        "esc" | "escape" => "Escape".into(),
        "tab" => "Tab".into(),
        "space" => "space".into(),
        "backspace" => "BackSpace".into(),
        "delete" | "del" => "Delete".into(),
        "up" => "Up".into(),
        "down" => "Down".into(),
        "left" => "Left".into(),
        "right" => "Right".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "pageup" => "Prior".into(),
        "pagedown" => "Next".into(),
        _ => raw.to_string(),
    }
}

pub fn parse_combo(raw: &str) -> Result<Combo, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 64 {
        return Err("keys must be 1-64 chars, e.g. ctrl+c or Return".into());
    }
    // "ctrl++" means ctrl and the plus key.
    let (body, plus_key) = match raw.strip_suffix("++") {
        Some(b) => (b, true),
        None => (raw, false),
    };
    let mut parts: Vec<&str> = body.split('+').map(str::trim).collect();
    let key = if plus_key {
        "plus".to_string()
    } else {
        parts.pop().unwrap_or_default().to_string()
    };
    let mut modifiers = Vec::new();
    for p in parts {
        let m = Modifier::parse(p)
            .ok_or_else(|| format!("unknown modifier '{p}' (ctrl, shift, alt, super)"))?;
        if !modifiers.contains(&m) {
            modifiers.push(m);
        }
    }
    let key = keysym(&key);
    let single_char = key.chars().count() == 1 && !key.chars().next().unwrap().is_control();
    let name = !key.is_empty()
        && key.len() <= 32
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !(single_char || name) {
        return Err(format!(
            "'{key}' is not a key name (keysym like Return, F5, Left, or one character)"
        ));
    }
    Ok(Combo { modifiers, key })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos_parse() {
        let c = parse_combo("Ctrl+Shift+t").unwrap();
        assert_eq!(c.modifiers, vec![Modifier::Ctrl, Modifier::Shift]);
        assert_eq!(c.key, "t");
        assert_eq!(parse_combo("enter").unwrap().key, "Return");
        assert_eq!(
            parse_combo("super+space").unwrap().modifiers,
            vec![Modifier::Super]
        );
        assert_eq!(parse_combo("ctrl++").unwrap().key, "plus");
        assert_eq!(parse_combo("alt+F4").unwrap().key, "F4");
        assert_eq!(parse_combo("ctrl+ж").unwrap().key, "ж");
    }

    #[test]
    fn junk_is_rejected() {
        for bad in [
            "",
            "hyper+x",
            "ctrl+",
            "ctrl+a b",
            "ctrl+$(rm)",
            "x;y",
            &"a".repeat(65),
        ] {
            assert!(parse_combo(bad).is_err(), "{bad:?}");
        }
    }
}
