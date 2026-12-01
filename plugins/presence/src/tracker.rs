//! Per-person home/away.
//!
//! A person is home when any of their devices answered within
//! `away_after`; phones drop off Wi-Fi in power save, so "left" waits for
//! that much silence. Right after start a person is `unknown` until a
//! device answers or `away_after` passes — so a restart never fires
//! arrived/left, only real changes do.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde_json::{json, Value};

use crate::config::Device;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Unknown,
    Home,
    Away,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Unknown => "unknown",
            State::Home => "home",
            State::Away => "away",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct DeviceSeen {
    last_seen_ms: Option<u64>,
    last_ip: Option<IpAddr>,
}

#[derive(Debug, Clone)]
struct Person {
    state: State,
    since_ms: u64,
    devices: BTreeMap<String, DeviceSeen>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub kind: &'static str,
    pub payload: Value,
}

pub struct Tracker {
    people: BTreeMap<String, Person>,
    away_after_ms: u64,
    started_ms: u64,
}

impl Tracker {
    pub fn new(devices: &[Device], away_after_s: u64, now_ms: u64) -> Self {
        let mut people: BTreeMap<String, Person> = BTreeMap::new();
        for d in devices {
            people
                .entry(d.person.clone())
                .or_insert_with(|| Person {
                    state: State::Unknown,
                    since_ms: now_ms,
                    devices: BTreeMap::new(),
                })
                .devices
                .insert(d.name.clone(), DeviceSeen::default());
        }
        Self {
            people,
            away_after_ms: away_after_s * 1000,
            started_ms: now_ms,
        }
    }

    fn occupied(&self) -> Option<bool> {
        if self.people.values().any(|p| p.state == State::Home) {
            Some(true)
        } else if self.people.values().all(|p| p.state == State::Away) {
            Some(false)
        } else {
            None
        }
    }

    /// Feed one round of probe results (`(person, device) → seen at ip`).
    pub fn update(
        &mut self,
        results: &[(String, String, Option<IpAddr>)],
        now_ms: u64,
    ) -> Vec<Event> {
        let before = self.occupied();
        let mut out = Vec::new();
        for (person, device, ip) in results {
            if let (Some(p), Some(ip)) = (self.people.get_mut(person), ip) {
                if let Some(d) = p.devices.get_mut(device) {
                    d.last_seen_ms = Some(now_ms);
                    d.last_ip = Some(*ip);
                }
            }
        }
        for (name, p) in self.people.iter_mut() {
            let last = p.devices.values().filter_map(|d| d.last_seen_ms).max();
            let recent = last.is_some_and(|t| now_ms.saturating_sub(t) < self.away_after_ms);
            let next = if recent {
                State::Home
            } else if last.is_some() || now_ms.saturating_sub(self.started_ms) >= self.away_after_ms
            {
                State::Away
            } else {
                State::Unknown
            };
            if next == p.state {
                continue;
            }
            let prev = p.state;
            p.state = next;
            p.since_ms = now_ms;
            if prev == State::Unknown {
                continue;
            }
            match next {
                State::Home => {
                    let (device, seen) = p
                        .devices
                        .iter()
                        .max_by_key(|(_, d)| d.last_seen_ms)
                        .map(|(n, d)| (n.clone(), d.clone()))
                        .unwrap_or_default();
                    out.push(Event {
                        kind: "arrived",
                        payload: json!({ "person": name, "device": device, "ip": seen.last_ip.map(|i| i.to_string()), "at_ms": now_ms }),
                    });
                }
                State::Away => out.push(Event {
                    kind: "left",
                    payload: json!({ "person": name, "last_seen_ms": last, "at_ms": now_ms }),
                }),
                State::Unknown => {}
            }
        }
        let after = self.occupied();
        if let (Some(b), Some(a)) = (before, after) {
            if a != b {
                out.push(Event {
                    kind: if a { "home_occupied" } else { "home_empty" },
                    payload: json!({ "at_ms": now_ms }),
                });
            }
        }
        out
    }

    pub fn snapshot(&self) -> Value {
        let people: Vec<Value> = self
            .people
            .iter()
            .map(|(name, p)| {
                json!({
                    "person": name,
                    "state": p.state.as_str(),
                    "since_ms": p.since_ms,
                    "devices": p.devices.iter().map(|(n, d)| json!({
                        "name": n,
                        "last_seen_ms": d.last_seen_ms,
                        "ip": d.last_ip.map(|i| i.to_string()),
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        json!({
            "anyone_home": self.occupied(),
            "people": people,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devs() -> Vec<Device> {
        ["Ann", "Bob"]
            .iter()
            .map(|p| Device {
                person: p.to_string(),
                name: "phone".into(),
                mac: None,
                ip: Some("10.0.0.2".parse().unwrap()),
            })
            .collect()
    }

    fn r(person: &str, seen: bool) -> (String, String, Option<IpAddr>) {
        (
            person.into(),
            "phone".into(),
            seen.then(|| "10.0.0.2".parse().unwrap()),
        )
    }

    const MIN: u64 = 60_000;

    #[test]
    fn startup_is_silent_then_changes_fire() {
        let mut t = Tracker::new(&devs(), 600, 0);
        // Ann seen at start: unknown → home, no event.
        assert!(t.update(&[r("Ann", true), r("Bob", false)], 0).is_empty());
        assert_eq!(t.snapshot()["people"][0]["state"], "home");
        assert_eq!(t.snapshot()["people"][1]["state"], "unknown");
        // Bob silent for away_after: unknown → away, still silent.
        assert!(t
            .update(&[r("Ann", true), r("Bob", false)], 10 * MIN)
            .is_empty());
        assert_eq!(t.snapshot()["anyone_home"], true);
        // Bob arrives.
        let e = t.update(&[r("Ann", true), r("Bob", true)], 11 * MIN);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].kind, "arrived");
        assert_eq!(e[0].payload["person"], "Bob");
        assert_eq!(e[0].payload["ip"], "10.0.0.2");
    }

    #[test]
    fn leaving_waits_for_silence_and_last_one_empties_home() {
        let mut t = Tracker::new(&devs(), 600, 0);
        t.update(&[r("Ann", true), r("Bob", true)], 0);
        // a short Wi-Fi nap doesn't count
        assert!(t
            .update(&[r("Ann", false), r("Bob", true)], 5 * MIN)
            .is_empty());
        let e = t.update(&[r("Ann", false), r("Bob", true)], 11 * MIN);
        assert_eq!(e.iter().map(|e| e.kind).collect::<Vec<_>>(), ["left"]);
        let e = t.update(&[r("Ann", false), r("Bob", false)], 22 * MIN);
        assert_eq!(
            e.iter().map(|e| e.kind).collect::<Vec<_>>(),
            ["left", "home_empty"]
        );
        let e = t.update(&[r("Ann", true), r("Bob", false)], 23 * MIN);
        assert_eq!(
            e.iter().map(|e| e.kind).collect::<Vec<_>>(),
            ["arrived", "home_occupied"]
        );
        assert_eq!(t.snapshot()["anyone_home"], true);
    }
}
