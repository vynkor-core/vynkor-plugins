//! `reflex` plugin binary: phrase in, decision out.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reflex_plugin::cards::Deck;
use reflex_plugin::fetch::Files;
use reflex_plugin::model::Model;
use reflex_plugin::route;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Mutex;
use vynkor_plugin_runtime::{Handler, Kernel, Registration};
use vynkor_sdk::proto::PluginManifest;
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "reflex";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 3] = ["reflex_route", "reflex_status", "reflex_fetch"];
/// Past this the big model is asked instead.
const ANSWER_LIMIT: Duration = Duration::from_millis(1500);
const HOME_LIMIT_MS: u32 = 500;
/// After a failed start, do not try again on every phrase.
const RETRY_AFTER: Duration = Duration::from_secs(60);

fn manifest() -> PluginManifest {
    PluginManifest {
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct Config {
    /// `None`: the downloaded one, else `llama-server` from PATH.
    server: Option<String>,
    /// `None`: the downloaded one.
    weights: Option<PathBuf>,
    threads: usize,
    sure: f64,
    /// `None`: keep the model in memory for good.
    idle: Option<Duration>,
}

impl Config {
    fn from_env() -> Self {
        let get = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        // hyperthreads only add heat
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get() / 2);
        let idle: u64 = get("REFLEX_PLUGIN_IDLE_MIN")
            .and_then(|v| v.parse().ok())
            .unwrap_or(10);
        Self {
            server: get("REFLEX_PLUGIN_SERVER"),
            weights: get("REFLEX_PLUGIN_MODEL").map(PathBuf::from),
            threads: get("REFLEX_PLUGIN_THREADS")
                .and_then(|v| v.parse().ok())
                .unwrap_or(cores)
                .clamp(1, 8),
            sure: get("REFLEX_PLUGIN_SURE")
                .and_then(|v| v.parse().ok())
                .filter(|s| (0.5..=1.0).contains(s))
                .unwrap_or(0.95),
            idle: (idle > 0).then(|| Duration::from_secs(idle.saturating_mul(60))),
        }
    }
}

struct State {
    model: Option<Model>,
    used: Instant,
    failed: Option<Instant>,
}

struct Reflex {
    cfg: Config,
    files: Files,
    deck: Deck,
    state: Mutex<State>,
    last_error: std::sync::Mutex<Option<String>>,
    act: AtomicU64,
    pass: AtomicU64,
    started: Instant,
}

impl Reflex {
    fn new(cfg: Config, files: Files) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            files,
            deck: Deck::load(),
            state: Mutex::new(State {
                model: None,
                used: Instant::now(),
                failed: None,
            }),
            last_error: std::sync::Mutex::new(None),
            act: AtomicU64::new(0),
            pass: AtomicU64::new(0),
            started: Instant::now(),
        })
    }

    fn note(&self, error: Option<String>) {
        if let Some(e) = &error {
            eprintln!("[{PLUGIN_ID}] {e}");
        }
        *self.last_error.lock().unwrap_or_else(|p| p.into_inner()) = error;
    }

    /// Loads the model unless it is loaded, loading, or failed just now.
    async fn warm(&self) {
        let Some(weights) = self.weights() else {
            return;
        };
        // held while loading: phrases meanwhile see the lock and pass
        let Ok(mut state) = self.state.try_lock() else {
            return;
        };
        if state.model.as_mut().is_some_and(Model::alive)
            || state.failed.is_some_and(|t| t.elapsed() < RETRY_AFTER)
        {
            return;
        }
        state.model = None;
        let system = self.deck.prompt();
        match Model::start(&self.server(), &weights, self.cfg.threads, &system).await {
            Ok(m) => {
                (state.model, state.failed, state.used) = (Some(m), None, Instant::now());
                self.note(None);
            }
            Err(e) => {
                state.failed = Some(Instant::now());
                self.note(Some(e));
            }
        }
    }

    fn weights(&self) -> Option<PathBuf> {
        self.cfg.weights.clone().or_else(|| self.files.model())
    }

    fn server(&self) -> String {
        let own = || Some(self.files.server()?.to_string_lossy().into_owned());
        let named = self.cfg.server.clone();
        named.or_else(own).unwrap_or("llama-server".into())
    }

    /// Starts the download; the answer is how it stands right now.
    fn fetch(self: &Arc<Self>) -> Result<Value, String> {
        // a model of one's own needs nothing from the net
        if self.cfg.weights.is_none() && self.files.begin()? {
            let me = self.clone();
            tokio::spawn(async move {
                let work = me.clone();
                let got = tokio::task::spawn_blocking(move || work.files.fetch()).await;
                match got {
                    Ok(Ok(())) => me.warm().await,
                    Ok(Err(e)) => eprintln!("[{PLUGIN_ID}] download: {e}"),
                    Err(e) => eprintln!("[{PLUGIN_ID}] download: {e}"),
                }
            });
        }
        Ok(self.files())
    }

    fn files(&self) -> Value {
        if self.cfg.weights.is_some() {
            return json!({"state": "ready"});
        }
        self.files.status()
    }

    async fn ask(&self, text: &str, kernel: &Kernel) -> Option<Result<Value, String>> {
        let mut state = self.state.lock().await;
        if !state.model.as_mut().is_some_and(Model::alive) {
            return None;
        }
        state.used = Instant::now();
        let pick = state.model.as_ref()?.pick(text).await;
        if pick.is_err() {
            state.model = None;
        }
        drop(state);
        let pick = match pick {
            Ok(p) => p,
            Err(e) => return Some(Err(e)),
        };
        let mut home = Value::Null;
        if pick.sure >= self.cfg.sure && route::wants_home(&self.deck, &pick) {
            // without the home plugin there are simply no devices
            home = kernel
                .call("home_devices", json!({}), HOME_LIMIT_MS)
                .await
                .unwrap_or_default();
        }
        Some(Ok(route::decide(
            &self.deck,
            text,
            &pick,
            self.cfg.sure,
            &home,
        )))
    }

    async fn route(self: &Arc<Self>, text: &str, kernel: &Kernel) -> Value {
        if let Some(why) = route::refuse(text) {
            return route::pass(&why);
        }
        if self.weights().is_none() {
            return route::pass("the model is not downloaded");
        }
        match tokio::time::timeout(ANSWER_LIMIT, self.ask(text, kernel)).await {
            Ok(Some(Ok(decision))) => decision,
            Ok(Some(Err(e))) => {
                self.note(Some(e));
                route::pass("model error")
            }
            Ok(None) => {
                let me = self.clone();
                tokio::spawn(async move { me.warm().await });
                route::pass("model is starting")
            }
            Err(_) => route::pass("too slow"),
        }
    }

    fn status(&self) -> Value {
        // a held lock means it is loading or answering
        let ready = self
            .state
            .try_lock()
            .map(|mut s| s.model.as_mut().is_some_and(Model::alive));
        let error = match self.weights() {
            None => Some("the model is not downloaded".to_string()),
            Some(_) => self
                .last_error
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        json!({
            "ok": error.is_none(),
            "version": PLUGIN_VERSION,
            "uptime_ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "model": match ready { Ok(true) => "loaded", Ok(false) => "unloaded", Err(_) => "busy" },
            "files": self.files(),
            "last_error": error,
            "counters": {
                "act": self.act.load(Ordering::Relaxed),
                "pass": self.pass.load(Ordering::Relaxed),
            },
        })
    }
}

/// Gives the memory back after a quiet while.
async fn unload_when_idle(me: Arc<Reflex>) {
    let Some(idle) = me.cfg.idle else { return };
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    loop {
        tick.tick().await;
        let mut state = me.state.lock().await;
        if state.used.elapsed() >= idle {
            state.model = None;
        }
    }
}

#[derive(Deserialize)]
struct RouteParams {
    text: String,
}

struct Service(Arc<Reflex>, Kernel);

#[async_trait]
impl Handler for Service {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        match action {
            "reflex_route" => {
                let p: RouteParams =
                    serde_json::from_slice(params).map_err(|e| format!("reflex_route: {e}"))?;
                let start = Instant::now();
                let mut out = self.0.route(&p.text, &self.1).await;
                out["ms"] = json!(u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX));
                let acted = out["decision"] == "act";
                let count = if acted { &self.0.act } else { &self.0.pass };
                count.fetch_add(1, Ordering::Relaxed);
                Ok(out)
            }
            "reflex_status" => Ok(self.0.status()),
            "reflex_fetch" => self.0.fetch(),
            other => Err(format!("unknown action: {other}")),
        }
    }
}

async fn serve(client: VynkorClient, reflex: Arc<Reflex>) -> Result<(), VynkorError> {
    let reg = Registration {
        plugin_id: PLUGIN_ID,
        version: PLUGIN_VERSION,
        manifest: manifest(),
    };
    let served = vynkor_plugin_runtime::serve(client, reg, |kernel| {
        println!("[{PLUGIN_ID}] registered");
        let me = reflex.clone();
        tokio::spawn(async move { me.warm().await });
        tokio::spawn(unload_when_idle(reflex.clone()));
        Arc::new(Service(reflex.clone(), kernel))
    })
    .await?;
    println!("[{PLUGIN_ID}] shutting down");
    served.exit()
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let client = VynkorClient::connect_from_env().await?;
    let mut stop = signal(SignalKind::terminate())?;
    let dir = std::env::var_os("VYN_DATA_DIR").filter(|d| !d.is_empty());
    let files = Files::new(dir.map(PathBuf::from));
    // Returning drops the model: llama-server stops, its directory goes.
    tokio::select! {
        served = serve(client, Reflex::new(Config::from_env(), files)) => served,
        _ = stop.recv() => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vynkor_plugin_runtime::testing;

    fn config(weights: Option<PathBuf>) -> Config {
        Config {
            server: Some("/nonexistent/llama-server".into()),
            weights,
            threads: 1,
            sure: 0.95,
            idle: None,
        }
    }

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

    #[tokio::test]
    async fn without_a_model_every_phrase_is_passed_on() {
        let (plugin, mut kernel) = testing::pair();
        tokio::spawn(serve(plugin, Reflex::new(config(None), Files::new(None))));
        assert_eq!(kernel.accept_registration().await.plugin_id, PLUGIN_ID);
        let r = kernel
            .call("reflex_route", json!({"text": "сделай громче"}), |_| None)
            .await
            .unwrap();
        assert_eq!(r["decision"], "pass");
        let s = kernel
            .call("reflex_status", json!({}), |_| None)
            .await
            .unwrap();
        assert_eq!(s["ok"], false);
        assert_eq!(s["counters"]["pass"], 1);
        assert_ne!(s["files"]["state"], "ready");
    }

    #[tokio::test]
    async fn a_server_that_cannot_start_never_blocks_a_phrase() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let me = Reflex::new(config(Some(file.path().into())), Files::new(None));
        me.warm().await;
        let error = me.status()["last_error"].to_string();
        assert!(error.contains("llama-server"), "{error}");
        let (plugin, mut kernel) = testing::pair();
        tokio::spawn(serve(plugin, me));
        kernel.accept_registration().await;
        let r = kernel
            .call("reflex_route", json!({"text": "сделай громче"}), |_| None)
            .await
            .unwrap();
        assert_eq!(r["decision"], "pass");
    }
}
