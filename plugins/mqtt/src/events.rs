//! Kernel events (`plugin.mqtt.<kind>`), fire-and-forget.
//!
//! The consumer task, subscription streams and the staleness ticker hand
//! events to an [`EventSink`]; the serve loop turns them into
//! `EventPublish` envelopes. Publishing never waits: a token bucket caps
//! the rate (a chatty Zigbee network must not flood the bus) and a full
//! channel drops the event. Both count into `dropped`, which
//! `mqtt_status` reports.
//!
//! Kinds:
//! - `device_status` — `{device_id, online, reason}`, only on a change
//!   (`reason`: `status`, `telemetry` or `stale`);
//! - `telemetry` — `{device_id, stream, data, timestamp}`;
//! - `message` — `{topic, payload, encoding, subscription, retained, received_at_ms}` for messages
//!   on topics subscribed with `stream: true`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;
use tokio::sync::mpsc;

/// Default sustained rate and burst.
pub const DEFAULT_RATE_PER_SEC: f64 = 20.0;
pub const DEFAULT_BURST: f64 = 100.0;
pub const RATE_ENV: &str = "MQTT_PLUGIN_EVENTS_PER_SEC";

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub kind: &'static str,
    pub payload: Value,
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

#[derive(Clone)]
pub struct EventSink {
    tx: Option<mpsc::Sender<Event>>,
    bucket: Arc<Mutex<Bucket>>,
    rate: f64,
    burst: f64,
    pub(crate) sent: Arc<AtomicU64>,
    pub(crate) dropped: Arc<AtomicU64>,
}

impl EventSink {
    /// A sink that discards everything (tests, no kernel).
    pub fn disabled() -> Self {
        Self::build(None, DEFAULT_RATE_PER_SEC)
    }

    pub fn new(tx: mpsc::Sender<Event>, rate_per_sec: f64) -> Self {
        Self::build(Some(tx), rate_per_sec)
    }

    /// Rate from `MQTT_PLUGIN_EVENTS_PER_SEC` (0 turns events off).
    pub fn rate_from_env() -> f64 {
        std::env::var(RATE_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|r| r.is_finite() && *r >= 0.0)
            .unwrap_or(DEFAULT_RATE_PER_SEC)
    }

    fn build(tx: Option<mpsc::Sender<Event>>, rate: f64) -> Self {
        let burst = if rate == 0.0 {
            0.0
        } else {
            DEFAULT_BURST.max(rate)
        };
        Self {
            tx,
            bucket: Arc::new(Mutex::new(Bucket {
                tokens: burst,
                last: Instant::now(),
            })),
            rate,
            burst,
            sent: Arc::new(AtomicU64::new(0)),
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn enabled(&self) -> bool {
        self.tx.is_some() && self.rate > 0.0
    }

    fn take_token(&self) -> bool {
        let mut b = self.bucket.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let refill = now.duration_since(b.last).as_secs_f64() * self.rate;
        b.tokens = (b.tokens + refill).min(self.burst);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Queue one event; never blocks. Returns whether it was queued.
    pub fn emit(&self, kind: &'static str, payload: Value) -> bool {
        let Some(tx) = &self.tx else {
            return false;
        };
        if !self.take_token() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        match tx.try_send(Event { kind, payload }) {
            Ok(()) => {
                self.sent.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(_) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub fn emit_all(&self, events: Vec<Event>) {
        for e in events {
            self.emit(e.kind, e.payload);
        }
    }

    pub fn counters(&self) -> (u64, u64) {
        (
            self.sent.load(Ordering::Relaxed),
            self.dropped.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn disabled_sink_drops_silently() {
        let s = EventSink::disabled();
        assert!(!s.enabled());
        assert!(!s.emit("x", json!({})));
        assert_eq!(s.counters(), (0, 0));
    }

    #[test]
    fn rate_limit_and_full_channel_count_as_dropped() {
        let (tx, mut rx) = mpsc::channel(1000);
        let s = EventSink::new(tx, 1.0);
        let sent = (0..150).filter(|_| s.emit("t", json!(1))).count();
        assert_eq!(sent, 100, "burst");
        assert_eq!(s.counters(), (100, 50));
        assert_eq!(rx.try_recv().unwrap().kind, "t");

        let (tx, _rx) = mpsc::channel(2);
        let s = EventSink::new(tx, 1000.0);
        let sent = (0..5).filter(|_| s.emit("t", json!(1))).count();
        assert_eq!((sent, s.counters().1), (2, 3));
    }

    #[test]
    fn zero_rate_is_off() {
        let (tx, _rx) = mpsc::channel(10);
        let s = EventSink::new(tx, 0.0);
        assert!(!s.enabled());
        assert!(!s.emit("t", json!(1)));
    }
}
