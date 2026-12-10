//! Short-lived cache of open-meteo replies, keyed by request URL.
//!
//! open-meteo refreshes current conditions every 15 minutes, so asking
//! twice in a few minutes (a voice retry, an agent that checks then
//! answers, a dashboard block) only spends a network round-trip.

use std::collections::HashMap;

/// Seconds a reply stays fresh; `0` turns the cache off.
pub const CACHE_SECS_ENV: &str = "WEATHER_PLUGIN_CACHE_SECS";
pub const DEFAULT_CACHE_SECS: u64 = 600;
/// Distinct URLs kept at once (locations × kinds); oldest goes first.
const MAX_ENTRIES: usize = 64;

#[derive(Debug, Default)]
pub struct Cache {
    ttl_ms: u64,
    entries: HashMap<String, (u64, serde_json::Value)>,
}

impl Cache {
    pub fn new(ttl_secs: u64) -> Self {
        Self {
            ttl_ms: ttl_secs.saturating_mul(1000),
            entries: HashMap::new(),
        }
    }

    pub fn from_env() -> Self {
        let secs = std::env::var(CACHE_SECS_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_CACHE_SECS);
        Self::new(secs)
    }

    pub fn get(&self, url: &str, now_ms: u64) -> Option<serde_json::Value> {
        if self.ttl_ms == 0 {
            return None;
        }
        let (at, value) = self.entries.get(url)?;
        (now_ms.saturating_sub(*at) < self.ttl_ms).then(|| value.clone())
    }

    pub fn put(&mut self, url: &str, now_ms: u64, value: serde_json::Value) {
        if self.ttl_ms == 0 {
            return;
        }
        let ttl = self.ttl_ms;
        self.entries
            .retain(|_, (at, _)| now_ms.saturating_sub(*at) < ttl);
        if self.entries.len() >= MAX_ENTRIES && !self.entries.contains_key(url) {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(url.to_string(), (now_ms, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fresh_reply_is_served_until_ttl() {
        let mut c = Cache::new(600);
        c.put("u", 1_000, json!({"t": 1}));
        assert_eq!(c.get("u", 1_000 + 599_999), Some(json!({"t": 1})));
        assert_eq!(c.get("u", 1_000 + 600_000), None);
        assert_eq!(c.get("other", 1_000), None);
    }

    #[test]
    fn zero_ttl_disables() {
        let mut c = Cache::new(0);
        c.put("u", 0, json!(1));
        assert_eq!(c.get("u", 0), None);
    }

    #[test]
    fn evicts_oldest_when_full() {
        let mut c = Cache::new(600);
        for i in 0..MAX_ENTRIES as u64 {
            c.put(&format!("u{i}"), i, json!(i));
        }
        c.put("new", 100, json!("n"));
        assert_eq!(c.get("u0", 100), None);
        assert_eq!(c.get("u1", 100), Some(json!(1)));
        assert_eq!(c.get("new", 100), Some(json!("n")));
    }
}
