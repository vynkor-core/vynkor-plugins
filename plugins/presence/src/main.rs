//! `presence` plugin binary — who is home, from phones on the LAN.
//!
//! One loop owns the `VynkorClient`: it answers pings, runs actions in
//! tasks and forwards tracker events as fire-and-forget `EventPublish`
//! (`plugin.presence.arrived/left/home_occupied/home_empty`). A ticker
//! probes every device each interval.

use std::sync::Arc;
use std::time::Duration;

use presence_plugin::config::Config;
use presence_plugin::probe::{self, Lan, RealLan};
use presence_plugin::tracker::{Event, Tracker};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use vynkor_sdk::proto::{
    envelope, ActionResponse, ActionStatus, Envelope, EventPublish, PluginManifest, Pong,
};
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

fn response(action_id: String, result: Result<Value, String>) -> Envelope {
    let (status, data_json, error) = match result {
        Ok(v) => (
            ActionStatus::ActionOk,
            v.to_string().into_bytes(),
            String::new(),
        ),
        Err(e) => (ActionStatus::ActionError, Vec::new(), e),
    };
    Envelope {
        payload: Some(envelope::Payload::ActionResponse(ActionResponse {
            action_id,
            status: status as i32,
            data_json,
            error,
        })),
        ..Default::default()
    }
}

async fn handle(
    engine: &Engine,
    action: &str,
    events: &mpsc::Sender<Event>,
) -> Result<Value, String> {
    match action {
        "presence_status" => Ok(engine.snapshot().await),
        "presence_check" => {
            if engine.cfg.devices.is_empty() {
                return Err("ERR_PRESENCE_NOT_CONFIGURED: set PRESENCE_PLUGIN_DEVICES".into());
            }
            for e in engine.check().await {
                let _ = events.try_send(e);
            }
            Ok(engine.snapshot().await)
        }
        other => Err(format!("unknown action: {other}")),
    }
}

async fn serve(mut client: VynkorClient, engine: Arc<Engine>) -> Result<(), VynkorError> {
    let jwt = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    let ack = client
        .register_full(PLUGIN_ID, PLUGIN_VERSION, manifest(), &jwt)
        .await?;
    if !ack.accepted {
        return Err(VynkorError::PermissionDenied(format!(
            "registration rejected: {}",
            ack.reject_reason
        )));
    }
    println!(
        "[{PLUGIN_ID}] registered, {} device(s)",
        engine.cfg.devices.len()
    );
    let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
    let (ev_tx, mut ev_rx) = mpsc::channel::<Event>(64);

    let ticker = {
        let engine = engine.clone();
        let ev = ev_tx.clone();
        tokio::spawn(async move {
            if engine.cfg.devices.is_empty() {
                return;
            }
            let mut tick = tokio::time::interval(Duration::from_secs(engine.cfg.interval_s));
            loop {
                tick.tick().await;
                for e in engine.check().await {
                    println!("[{PLUGIN_ID}] {} {}", e.kind, e.payload);
                    let _ = ev.try_send(e);
                }
            }
        })
    };

    loop {
        tokio::select! {
            env = client.recv() => {
                let Ok(env) = env else { break };
                match env.payload {
                    Some(envelope::Payload::Ping(p)) => {
                        let pong = Envelope {
                            payload: Some(envelope::Payload::Pong(Pong { original_timestamp: p.timestamp, server_timestamp: now_ms() })),
                            ..Default::default()
                        };
                        let _ = client.send("kernel", pong).await;
                    }
                    Some(envelope::Payload::PluginShutdown(_)) => break,
                    Some(envelope::Payload::Event(e)) => { let _ = client.ack_event(&e.event_id).await; }
                    Some(envelope::Payload::ActionRequest(req)) => {
                        let engine = engine.clone();
                        let out = out_tx.clone();
                        let ev = ev_tx.clone();
                        tokio::spawn(async move {
                            let r = handle(&engine, &req.action, &ev).await;
                            let _ = out.send(response(req.action_id, r)).await;
                        });
                    }
                    _ => {}
                }
            }
            Some(env) = out_rx.recv() => { let _ = client.send("kernel", env).await; }
            Some(e) = ev_rx.recv() => {
                let env = Envelope {
                    payload: Some(envelope::Payload::EventPublish(EventPublish {
                        event_type: e.kind.to_string(),
                        payload_json: e.payload.to_string().into_bytes(),
                    })),
                    ..Default::default()
                };
                let _ = client.send("kernel", env).await;
            }
        }
    }
    ticker.abort();
    println!("[{PLUGIN_ID}] shutting down");
    Ok(())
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
    use tokio::net::UnixStream;
    use vynkor_sdk::proto::{ActionRequest, PluginRegisterAck};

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
        let (plugin_side, kernel_side) = UnixStream::pair().unwrap();
        let plugin = VynkorClient::from_stream(plugin_side, None);
        let mut kernel = VynkorClient::from_stream(kernel_side, None);
        tokio::spawn(serve(plugin, engine(cfg, Arc::new(Lo))));
        let mut reply = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while reply.is_none() && tokio::time::Instant::now() < deadline {
            let env = tokio::time::timeout(Duration::from_secs(5), kernel.recv())
                .await
                .unwrap()
                .unwrap();
            match env.payload {
                Some(envelope::Payload::PluginRegister(reg)) => {
                    assert_eq!(reg.plugin_id, PLUGIN_ID);
                    let ack = Envelope {
                        payload: Some(envelope::Payload::PluginRegisterAck(PluginRegisterAck {
                            accepted: true,
                            ..Default::default()
                        })),
                        ..Default::default()
                    };
                    kernel.send(PLUGIN_ID, ack).await.unwrap();
                    let req = Envelope {
                        payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                            action_id: "t1".into(),
                            action: "presence_check".into(),
                            params_json: b"{}".to_vec(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    };
                    kernel.send(PLUGIN_ID, req).await.unwrap();
                }
                Some(envelope::Payload::ActionResponse(resp)) if resp.action_id == "t1" => {
                    assert_eq!(resp.status, ActionStatus::ActionOk as i32, "{}", resp.error);
                    reply = Some(serde_json::from_slice::<Value>(&resp.data_json).unwrap());
                }
                _ => {}
            }
        }
        let r = reply.expect("no reply");
        assert_eq!(r["anyone_home"], true);
        assert_eq!(r["people"][0]["state"], "home");
        assert_eq!(r["people"][0]["devices"][0]["ip"], "10.0.0.2");
    }
}
