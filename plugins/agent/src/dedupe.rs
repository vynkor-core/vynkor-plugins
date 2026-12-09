//! Double-submit guard: the same goal text from the same caller and session
//! within a few seconds (a double tap, voice and a suggestion chip at once)
//! joins the goal already started instead of running a second one.
//!
//! In memory only: a restart forgets it, which is fine for a window of
//! seconds. `AGENT_PLUGIN_DEDUPE_MS` sets the window (default 5000, 0 = off).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const DEDUPE_ENV: &str = "AGENT_PLUGIN_DEDUPE_MS";
pub const DEFAULT_WINDOW_MS: i64 = 5_000;

pub fn window_ms() -> i64 {
    std::env::var(DEDUPE_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|n| *n >= 0)
        .unwrap_or(DEFAULT_WINDOW_MS)
}

/// Key of a submission: who sent it, in which conversation, and what.
/// Empty for an empty goal, which never dedupes.
pub fn key(caller: &str, session: Option<&str>, source: Option<&str>, goal: &str) -> String {
    let goal = crate::smalltalk::normalize(goal);
    if goal.is_empty() {
        return String::new();
    }
    format!(
        "{caller}\u{1f}{}\u{1f}{}\u{1f}{}",
        session.unwrap_or(""),
        source.unwrap_or(""),
        goal
    )
}

#[derive(Debug, Clone, Default)]
pub struct Recent(Arc<Mutex<HashMap<String, (String, i64)>>>);

impl Recent {
    /// The goal id a duplicate should join, or `None` after recording
    /// `goal_id` as the latest submission for `key`. Entries older than the
    /// window are dropped on every call, so the map stays tiny.
    pub fn claim(&self, key: &str, goal_id: &str, now_ms: i64, window_ms: i64) -> Option<String> {
        if window_ms <= 0 || key.is_empty() {
            return None;
        }
        let mut map = self.0.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|_, (_, at)| now_ms - *at < window_ms);
        if let Some((id, _)) = map.get(key) {
            return Some(id.clone());
        }
        map.insert(key.to_string(), (goal_id.to_string(), now_ms));
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_submission_within_the_window_joins_the_first() {
        let r = Recent::default();
        let k = key("desktop", Some("s1"), None, "Какая погода?");
        assert_eq!(r.claim(&k, "1", 1_000, 5_000), None);
        assert_eq!(r.claim(&k, "2", 3_000, 5_000).as_deref(), Some("1"));
        // past the window it is a new goal again
        assert_eq!(r.claim(&k, "3", 7_000, 5_000), None);
    }

    #[test]
    fn different_text_session_or_caller_never_join() {
        let r = Recent::default();
        assert_eq!(
            r.claim(&key("a", Some("s"), None, "погода"), "1", 0, 5_000),
            None
        );
        assert_eq!(
            r.claim(&key("a", Some("s"), None, "почта"), "2", 1, 5_000),
            None
        );
        assert_eq!(
            r.claim(&key("a", Some("t"), None, "погода"), "3", 2, 5_000),
            None
        );
        assert_eq!(
            r.claim(&key("b", Some("s"), None, "погода"), "4", 3, 5_000),
            None
        );
    }

    #[test]
    fn normalization_and_off_switch() {
        let r = Recent::default();
        assert_eq!(
            r.claim(&key("a", None, None, "Погода!"), "1", 0, 5_000),
            None
        );
        assert_eq!(
            r.claim(&key("a", None, None, "погода"), "2", 1, 5_000)
                .as_deref(),
            Some("1")
        );
        assert_eq!(r.claim(&key("a", None, None, " !! "), "3", 2, 5_000), None);
        assert_eq!(r.claim(&key("a", None, None, ""), "4", 3, 5_000), None);
        let off = Recent::default();
        let k = key("a", None, None, "x");
        assert_eq!(off.claim(&k, "1", 0, 0), None);
        assert_eq!(off.claim(&k, "2", 1, 0), None);
    }
}
