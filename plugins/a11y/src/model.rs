//! Node ids, AT-SPI states and errors.

use std::fmt;

/// One accessible object: the bus name of the application that owns it and
/// its object path. Rendered as one id string, `<bus><path>`, e.g.
/// `:1.42/org/a11y/atspi/accessible/12` — the path starts at the first `/`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NodeRef {
    pub bus: String,
    pub path: String,
}

impl NodeRef {
    pub fn new(bus: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            bus: bus.into(),
            path: path.into(),
        }
    }

    pub fn id(&self) -> String {
        format!("{}{}", self.bus, self.path)
    }

    /// Parse and validate an id from a caller.
    pub fn parse(id: &str) -> Result<Self, A11yError> {
        let bad =
            || A11yError::BadParams(format!("node id {id:?} is not '<bus name><object path>'"));
        let slash = id.find('/').ok_or_else(bad)?;
        let (bus, path) = id.split_at(slash);
        let unique = bus.strip_prefix(':').is_some_and(|r| {
            !r.is_empty()
                && r.split('.')
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        });
        let well_known = !bus.starts_with(':')
            && bus.contains('.')
            && bus.split('.').all(|p| {
                !p.is_empty()
                    && p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            });
        let path_ok = path.len() <= 255
            && (path == "/"
                || (!path.ends_with('/')
                    && path[1..].split('/').all(|seg| {
                        !seg.is_empty()
                            && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    })));
        if bus.len() > 255 || !(unique || well_known) || !path_ok {
            return Err(bad());
        }
        Ok(Self::new(bus, path))
    }
}

/// AT-SPI `StateType` values reported to callers (bit index in the
/// two-word state set).
pub const STATES: [(u32, &str); 14] = [
    (1, "active"),
    (4, "checked"),
    (7, "editable"),
    (8, "enabled"),
    (10, "expanded"),
    (11, "focusable"),
    (12, "focused"),
    (17, "multi_line"),
    (20, "pressed"),
    (23, "selected"),
    (24, "sensitive"),
    (25, "showing"),
    (30, "visible"),
    (43, "read_only"),
];

pub const STATE_DEFUNCT: u32 = 6;
pub const STATE_SHOWING: u32 = 25;
pub const STATE_MANAGES_DESCENDANTS: u32 = 31;

/// The AT-SPI state set as one 64-bit mask (word 0 = bits 0..31).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct States(pub u64);

impl States {
    pub fn from_words(words: &[u32]) -> Self {
        let lo = u64::from(words.first().copied().unwrap_or(0));
        let hi = u64::from(words.get(1).copied().unwrap_or(0));
        Self(lo | (hi << 32))
    }

    pub fn has(self, bit: u32) -> bool {
        bit < 64 && self.0 & (1 << bit) != 0
    }

    pub fn names(self) -> Vec<&'static str> {
        STATES
            .iter()
            .filter(|(b, _)| self.has(*b))
            .map(|(_, n)| *n)
            .collect()
    }
}

/// What one call learns about a node.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeInfo {
    pub name: String,
    pub description: String,
    pub role: String,
    pub states: States,
    pub interfaces: Vec<String>,
    pub child_count: i32,
}

impl NodeInfo {
    pub fn has_iface(&self, short: &str) -> bool {
        let full = format!("org.a11y.atspi.{short}");
        self.interfaces.contains(&full)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum A11yError {
    BadParams(String),
    /// The accessibility bus or registry is not reachable.
    Unavailable(String),
    /// The node is gone (window closed) or not accessible any more.
    Gone(String),
    /// The node doesn't implement what was asked (no Action/Text/…).
    Unsupported(String),
    NotFound(String),
    Ambiguous(String),
    Timeout(String),
    Failed(String),
}

impl fmt::Display for A11yError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (code, msg) = match self {
            Self::BadParams(m) => ("ERR_A11Y_BAD_PARAMS", m),
            Self::Unavailable(m) => ("ERR_A11Y_UNAVAILABLE", m),
            Self::Gone(m) => ("ERR_A11Y_GONE", m),
            Self::Unsupported(m) => ("ERR_A11Y_UNSUPPORTED", m),
            Self::NotFound(m) => ("ERR_A11Y_NOT_FOUND", m),
            Self::Ambiguous(m) => ("ERR_A11Y_AMBIGUOUS", m),
            Self::Timeout(m) => ("ERR_A11Y_TIMEOUT", m),
            Self::Failed(m) => ("ERR_A11Y_FAILED", m),
        };
        write!(f, "{code}: {msg}")
    }
}

impl std::error::Error for A11yError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_ids_round_trip_and_validate() {
        let n = NodeRef::parse(":1.42/org/a11y/atspi/accessible/12").unwrap();
        assert_eq!(n.bus, ":1.42");
        assert_eq!(n.path, "/org/a11y/atspi/accessible/12");
        assert_eq!(n.id(), ":1.42/org/a11y/atspi/accessible/12");
        assert!(NodeRef::parse("org.a11y.atspi.Registry/org/a11y/atspi/accessible/root").is_ok());
        for bad in [
            "",
            ":1.42",
            "/x",
            ":1.x/a",
            ":1.2/a/",
            ":1.2/a b",
            ":1.2//a",
            "evil/x",
            ":1.2/a;rm",
        ] {
            assert!(NodeRef::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn state_words() {
        let s = States::from_words(&[(1 << 12) | (1 << 25), 1 << (43 - 32)]);
        assert!(s.has(STATE_SHOWING));
        assert_eq!(s.names(), ["focused", "showing", "read_only"]);
        assert!(!s.has(64));
    }
}
