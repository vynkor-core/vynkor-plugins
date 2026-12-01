//! `presence` plugin binary — who is home, from phones on the LAN.
//!
//! Served by `vynkor-plugin-runtime`. Tracker events go out as
//! `plugin.presence.arrived/left/home_occupied/home_empty`; a ticker probes
//! every device each interval.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use presence_plugin::config::Config;
use presence_plugin::probe::{self, Lan, RealLan};
use presence_plugin::tracker::{Event, Tracker};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use vynkor_plugin_runtime::{Handler, Kernel, Registration};
use vynkor_sdk::proto::PluginManifest;
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "presence";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 2] = ["presence_status", "presence_check"];

fn manifest() -> PluginManifest {
    PluginManifest {
        // NETWORK: it probes LAN hosts; EVENT_PUBLISH: arrived/left events.
        permissions: vec![
            "PERMISSION_NETWORK".into(),
            "PERMISSION_EVENT_PUBLISH".into(),
        ],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct Engine {
    cfg: Config,
    lan: Arc<dyn Lan>,
    tracker: Mutex<Tracker>,
    /// Serializes probe rounds (ticker vs presence_check).
    probing: Mutex<()>,
    last_error: std::sync::Mutex<Option<String>>,
    last_check_ms: std::sync::atomic::AtomicU64,
    /// Last IP each MAC was seen at (see `probe::seen`'s hint).
    last_ip: Mutex<std::collections::HashMap<String, std::net::IpAddr>>,
}

impl Engine {
    /// Probe every device, feed the tracker, return its events.
    async fn check(&self) -> Vec<Event> {
        let _guard = self.probing.lock().await;
        let mut results = Vec::new();
        let mut error = None;
        if let Ok(table) = self.lan.neighbors().await {
            let mut cache = self.last_ip.lock().await;
            for n in table {
                if let Some(mac) = n.mac {
                    cache.insert(mac, n.ip);
                }
            }
        }
        for d in &self.cfg.devices {
            let hint = match &d.mac {
                Some(m) => self.last_ip.lock().await.get(m).copied(),
                None => None,
            };
            match probe::seen(self.lan.as_ref(), d, hint).await {
                Ok(ip) => results.push((d.person.clone(), d.name.clone(), ip)),
                Err(e) => {
                    error = Some(e);
                    results.push((d.person.clone(), d.name.clone(), None));
                }
            }
        }
        *self.last_error.lock().unwrap_or_else(|p| p.into_inner()) = error;
        self.last_check_ms
            .store(now_ms(), std::sync::atomic::Ordering::Relaxed);
        self.tracker.lock().await.update(&results, now_ms())
    }

    async fn snapshot(&self) -> Value {
        let mut s = self.tracker.lock().await.snapshot();
        s["configured"] = json!(!self.cfg.devices.is_empty());
        s["interval_s"] = json!(self.cfg.interval_s);
        s["away_after_s"] = json!(self.cfg.away_after_s);
        let last = self
            .last_check_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        s["last_check_ms"] = if last == 0 { Value::Null } else { json!(last) };
        s["error"] = json!(*self.last_error.lock().unwrap_or_else(|p| p.into_inner()));
        s
    }
}

fn publish(kernel: &Kernel, events: Vec<Event>, log: bool) {
    for e in events {
        if log {
            println!("[{PLUGIN_ID}] {} {}", e.kind, e.payload);
        }
        if !kernel.publish(e.kind, &e.payload) {
            eprintln!("[{PLUGIN_ID}] event dropped: {}", e.kind);
        }
    }
}

struct Presence {
    engine: Arc<Engine>,
    kernel: Kernel,
}

#[async_trait]
impl Handler for Presence {
    async fn handle(&self, action: &str, _params: &[u8]) -> Result<Value, String> {
        match action {
            "presence_status" => Ok(self.engine.snapshot().await),
            "presence_check" => {
                if self.engine.cfg.devices.is_empty() {
                    return Err("ERR_PRESENCE_NOT_CONFIGURED: set PRESENCE_PLUGIN_DEVICES".into());
                }
                publish(&self.kernel, self.engine.check().await, false);
                Ok(self.engine.snapshot().await)
            }
            other => Err(format!("unknown action: {other}")),
        }
    }
}

/// Probes every device each interval and publishes what changed.
async fn ticker(engine: Arc<Engine>, kernel: Kernel) {
    if engine.cfg.devices.is_empty() {
        return;
    }
    let mut tick = tokio::time::interval(Duration::from_secs(engine.cfg.interval_s));
    loop {
        tick.tick().await;
        publish(&kernel, engine.check().await, true);
    }
}

async fn serve(client: VynkorClient, engine: Arc<Engine>) -> Result<(), VynkorError> {
    let reg = Registration {
        plugin_id: PLUGIN_ID,
        version: PLUGIN_VERSION,
        manifest: manifest(),
    };
    let served = vynkor_plugin_runtime::serve(client, reg, |kernel| {
        println!(
            "[{PLUGIN_ID}] registered, {} device(s)",
            engine.cfg.devices.len()
        );
        tokio::spawn(ticker(engine.clone(), kernel.clone()));
        Arc::new(Presence { engine, kernel })
    })
    .await?;
    println!("[{PLUGIN_ID}] shutting down");
    served.exit()
}

fn engine(cfg: Config, lan: Arc<dyn Lan>) -> Arc<Engine> {
    let tracker = Tracker::new(&cfg.devices, cfg.away_after_s, now_ms());
    Arc::new(Engine {
        cfg,
        lan,
        tracker: Mutex::new(tracker),
        probing: Mutex::new(()),
        last_error: std::sync::Mutex::new(None),
        last_check_ms: std::sync::atomic::AtomicU64::new(0),
        last_ip: Mutex::new(std::collections::HashMap::new()),
    })
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let (cfg, warnings) = Config::from_env();
    for w in warnings {
        eprintln!("[{PLUGIN_ID}] config: {w}");
    }
    let client = VynkorClient::connect_from_env().await?;
    serve(client, engine(cfg, Arc::new(RealLan))).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use presence_plugin::config::parse_devices;
    use vynkor_plugin_runtime::testing;

    #[test]
    fn shipped_manifest_matches() {
        let shipped: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let names: Vec<&str> = shipped["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ACTIONS.to_vec());
        assert_eq!(shipped["version"], PLUGIN_VERSION);
        assert_eq!(shipped["permissions"], json!(manifest().permissions));
    }

    /// presence_check against a LAN where 127.0.0.1 "is the phone" (some
    /// port refuses = alive): the snapshot reports the person home.
    #[tokio::test]
    async fn e2e_check_over_the_wire() {
        let devices = parse_devices(r#"[{"person":"Ann","ip":"10.0.0.2"}]"#).unwrap();
        struct Lo;
        #[async_trait::async_trait]
        impl Lan for Lo {
            async fn tcp_alive(&self, _ip: std::net::IpAddr) -> bool {
                true
            }
            async fn neighbors(&self) -> Result<Vec<probe::Neigh>, String> {
                Ok(vec![])
            }
        }
        let cfg = Config {
            devices,
            interval_s: 3600,
            away_after_s: 600,
        };
        let (plugin, mut kernel) = testing::pair();
        tokio::spawn(serve(plugin, engine(cfg, Arc::new(Lo))));
        assert_eq!(kernel.accept_registration().await.plugin_id, PLUGIN_ID);
        let r = kernel
            .call("presence_check", json!({}), |_| None)
            .await
            .unwrap();
        assert_eq!(r["anyone_home"], true);
        assert_eq!(r["people"][0]["state"], "home");
        assert_eq!(r["people"][0]["devices"][0]["ip"], "10.0.0.2");
    }
}
