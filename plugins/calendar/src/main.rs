//! `calendar` plugin — event CRUD over the `database` plugin plus reminders,
//! gated by nothing of its own beyond what it calls (`PERMISSION_STORAGE`,
//! `PERMISSION_EVENT_PUBLISH`, `PERMISSION_NOTIFY`). See README.md.
//!
//! Served by `vynkor-plugin-runtime`: its loop owns the connection, answers
//! pings, runs each action in its own task and routes our `database` /
//! `notify_send` calls back by `action_id`. The reminder scan is one
//! background task that runs scans one after another, so two scans never
//! overlap (an overlapping pair could fire the same reminder twice).
//!
//! The first scan runs immediately, which doubles as the startup catch-up:
//! reminders that came due while the plugin was down fire once with
//! `late: true` (or are skipped past `CALENDAR_PLUGIN_MAX_LATE_MS`).

use std::sync::Arc;

use async_trait::async_trait;
use calendar_plugin::google::GoogleCalendar;
use calendar_plugin::{handle_action, scan_due, store, Config, Rpc};
use serde_json::Value;
use vynkor_plugin_runtime::{Kernel, Registration};
use vynkor_sdk::proto::PluginManifest;
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "calendar";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 21] = [
    "event_create",
    "event_get",
    "event_list",
    "event_update",
    "event_delete",
    "event_upcoming",
    "calendar_ics_import",
    "calendar_ics_export",
    "calendar_status",
    "google_calendar_status",
    "google_calendar_list",
    "google_event_list",
    "google_event_get",
    "google_calendar_free_busy",
    "google_event_create",
    "google_event_update",
    "google_event_delete",
    "calendar_subscribe",
    "calendar_subscriptions",
    "calendar_unsubscribe",
    "calendar_refresh",
];

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: vec![
            "PERMISSION_STORAGE".into(),
            "PERMISSION_EVENT_PUBLISH".into(),
            "PERMISSION_NOTIFY".into(),
            "PERMISSION_NETWORK".into(),
            "PERMISSION_SECRETS".into(),
        ],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct Handler {
    kernel: Kernel,
    config: Arc<Config>,
    google: GoogleCalendar,
}

#[async_trait]
impl vynkor_plugin_runtime::Handler for Handler {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        let rpc = Rpc::new(self.kernel.clone());
        if action.starts_with("google_") {
            return self.google.handle(&rpc, action, params).await;
        }
        let result = handle_action(rpc.clone(), &self.config, action, params)
            .await
            .map_err(|e| {
                if e.starts_with("ERR_CALENDAR_") {
                    e
                } else {
                    format!("ERR_CALENDAR_ACTION check the request and retry: {e}")
                }
            })?;
        if let Some(ev) = result.event {
            rpc.publish(ev.event_type, &ev.payload);
        }
        Ok(result.data)
    }
}

/// Reminder scans, strictly one at a time.
async fn scan_loop(kernel: Kernel, config: Arc<Config>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(config.scan_secs));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        match scan_due(Rpc::new(kernel.clone()), &config, store::now_ms()).await {
            Ok(o) if o.fired > 0 || o.skipped > 0 => println!(
                "[{PLUGIN_ID}] fired {} reminder(s), skipped {} stale",
                o.fired, o.skipped
            ),
            Ok(_) => {}
            Err(e) => eprintln!("[{PLUGIN_ID}] reminder scan failed: {e}"),
        }
    }
}

async fn serve(
    client: VynkorClient,
    config: Config,
    google: GoogleCalendar,
) -> Result<(), VynkorError> {
    let reg = Registration {
        plugin_id: PLUGIN_ID,
        version: PLUGIN_VERSION,
        manifest: manifest(),
    };
    let config = Arc::new(config);
    let served = vynkor_plugin_runtime::serve(client, reg, |kernel| {
        println!("[{PLUGIN_ID}] registered with kernel");
        tokio::spawn(calendar_plugin::subscriptions::run(Rpc::new(
            kernel.clone(),
        )));
        if config.scan_secs > 0 {
            println!("[{PLUGIN_ID}] reminder scan every {}s", config.scan_secs);
            tokio::spawn(scan_loop(kernel.clone(), Arc::clone(&config)));
        }
        Arc::new(Handler {
            kernel: kernel.clone(),
            config: Arc::clone(&config),
            google,
        })
    })
    .await?;
    println!("[{PLUGIN_ID}] shutting down");
    served.exit()
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let config = Config::from_env();
    let client = VynkorClient::connect_from_env().await?;
    serve(client, config, GoogleCalendar::from_env()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{mpsc, oneshot};
    use vynkor_sdk::proto::{envelope, ActionRequest, ActionStatus, Envelope, Pong};

    fn unix_millis() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
    use std::collections::{BTreeMap, HashMap as StdHashMap};
    use std::time::Duration;
    use tokio::net::UnixStream;
    use tokio::sync::Mutex;
    use vynkor_sdk::proto::{
        ActionResponse as ProtoActionResponse, EventPublishAck, EventPublishStatus,
        PluginRegisterAck,
    };

    type Published = Arc<Mutex<Vec<(String, Value)>>>;
    type Notified = Arc<Mutex<Vec<Value>>>;

    /// In-memory stand-in for the `database` plugin (same KV semantics the
    /// notes tests use) plus a `notify_send` recorder.
    #[derive(Default)]
    struct FakeDb {
        kv: BTreeMap<String, Value>,
    }

    impl FakeDb {
        fn handle(&mut self, action: &str, params: Value) -> Result<Value, String> {
            fn key(p: &Value) -> String {
                p.get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            }
            match action {
                "http_request" => {
                    assert_eq!(params["url"], "https://example.org/feed");
                    let n = self
                        .kv
                        .entry("requests".to_string())
                        .or_insert(serde_json::json!(0));
                    let count = n.as_i64().unwrap() + 1;
                    *n = serde_json::json!(count);
                    let body = match count {
 1 => "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:Team\nDTSTART:20260101T000000Z\nRRULE:FREQ=DAILY;COUNT=3\nEXDATE:20260102T000000Z\nEND:VEVENT\nEND:VCALENDAR",
 2=>"invalid",
 _=>"BEGIN:VCALENDAR\nEND:VCALENDAR",
};
                    Ok(serde_json::json!({"status":200,"body":body}))
                }
                "db_incr" => {
                    let k = key(&params);
                    let delta = params.get("delta").and_then(Value::as_i64).unwrap_or(1);
                    let cur = self.kv.get(&k).and_then(Value::as_i64).unwrap_or(0);
                    let next = cur + delta;
                    self.kv.insert(k, serde_json::json!(next));
                    Ok(serde_json::json!({"ok": true, "value": next}))
                }
                "db_set" => {
                    let k = key(&params);
                    self.kv
                        .insert(k, params.get("value").cloned().unwrap_or(Value::Null));
                    Ok(serde_json::json!({"ok": true}))
                }
                "db_get" => {
                    let k = key(&params);
                    match self.kv.get(&k) {
                        Some(v) => Ok(serde_json::json!({"found": true, "value": v})),
                        None => Ok(serde_json::json!({"found": false, "value": null})),
                    }
                }
                "db_keys" => {
                    let prefix = params.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let keys: Vec<&String> =
                        self.kv.keys().filter(|k| k.starts_with(prefix)).collect();
                    Ok(serde_json::json!({ "keys": keys }))
                }
                "db_batch_get" => {
                    let mut values = serde_json::Map::new();
                    if let Some(keys) = params.get("keys").and_then(Value::as_array) {
                        for k in keys {
                            if let Some(k) = k.as_str() {
                                values.insert(
                                    k.to_string(),
                                    self.kv.get(k).cloned().unwrap_or(Value::Null),
                                );
                            }
                        }
                    }
                    Ok(serde_json::json!({"values": values}))
                }
                "db_delete" => {
                    let k = key(&params);
                    Ok(serde_json::json!({"deleted": self.kv.remove(&k).is_some()}))
                }
                other => Err(format!("fake db: unknown action {other}")),
            }
        }
    }

    enum Cmd {
        Call {
            action: String,
            params: Value,
            reply: oneshot::Sender<Result<Value, String>>,
        },
    }

    struct Shim {
        tx: mpsc::Sender<Cmd>,
        published: Published,
        notified: Notified,
    }

    impl Shim {
        async fn call(&self, action: &str, params: Value) -> Result<Value, String> {
            let (reply_tx, reply_rx) = oneshot::channel();
            self.tx
                .send(Cmd::Call {
                    action: action.into(),
                    params,
                    reply: reply_tx,
                })
                .await
                .expect("shim loop died");
            tokio::time::timeout(Duration::from_secs(5), reply_rx)
                .await
                .expect("timed out waiting for plugin reply")
                .expect("shim dropped reply channel")
        }

        async fn published(&self) -> Vec<(String, Value)> {
            self.published.lock().await.clone()
        }

        async fn notified(&self) -> Vec<Value> {
            self.notified.lock().await.clone()
        }
    }

    /// Start the real `serve` loop against a fake kernel over a socket pair.
    /// The shim answers registration, database calls, event publishes and
    /// records `notify_send` deliveries.
    async fn start_plugin(config: Config) -> Shim {
        let (plugin_side, kernel_side) = UnixStream::pair().unwrap();
        let plugin_client = VynkorClient::from_stream(plugin_side, None);
        let kernel_client = VynkorClient::from_stream(kernel_side, None);
        tokio::spawn(async move {
            let _ = serve(
                plugin_client,
                config,
                GoogleCalendar::new(false, false, "primary".into()),
            )
            .await;
        });

        let (tx, rx) = mpsc::channel::<Cmd>(16);
        let published: Published = Arc::new(Mutex::new(Vec::new()));
        let notified: Notified = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn(run_shim(
            kernel_client,
            rx,
            published.clone(),
            notified.clone(),
        ));
        Shim {
            tx,
            published,
            notified,
        }
    }

    async fn run_shim(
        mut kernel: VynkorClient,
        mut rx: mpsc::Receiver<Cmd>,
        published: Published,
        notified: Notified,
    ) {
        let mut db = FakeDb::default();
        let mut pending: StdHashMap<String, oneshot::Sender<Result<Value, String>>> =
            StdHashMap::new();
        let mut seq: u64 = 0;

        // Registration handshake FIRST, before the command loop: the
        // plugin's register_full treats the very next inbound frame as the
        // ack, so a test command racing ahead of PluginRegister would kill
        // the plugin with "expected PluginRegisterAck". Commands queue in
        // the buffered `rx` until this completes.
        loop {
            let env = tokio::time::timeout(Duration::from_secs(5), kernel.recv())
                .await
                .expect("timed out waiting for plugin registration")
                .expect("plugin stream closed before registration");
            match env.payload {
                Some(envelope::Payload::PluginRegister(_)) => {
                    let _ = kernel
                        .send(
                            "calendar",
                            Envelope {
                                payload: Some(envelope::Payload::PluginRegisterAck(
                                    PluginRegisterAck {
                                        accepted: true,
                                        ..Default::default()
                                    },
                                )),
                                ..Default::default()
                            },
                        )
                        .await;
                    break;
                }
                _ => continue,
            }
        }

        loop {
            tokio::select! {
                env = kernel.recv() => {
                    let env = match env { Ok(e) => e, Err(_) => break };
                    match env.payload {
                        Some(envelope::Payload::ActionRequest(req)) => {
                            let params: Value = serde_json::from_slice(&req.params_json)
                                .unwrap_or(Value::Null);
                            let outcome = if req.action == "notify_send" {
                                notified.lock().await.push(params);
                                Ok(serde_json::json!({"id": "n1", "delivered": true}))
                            } else {
                                db.handle(&req.action, params)
                            };
                            let resp = match outcome {
                                Ok(v) => ProtoActionResponse {
                                    action_id: req.action_id,
                                    status: ActionStatus::ActionOk as i32,
                                    data_json: serde_json::to_vec(&v).unwrap(),
                                    error: String::new(),
                                },
                                Err(e) => ProtoActionResponse {
                                    action_id: req.action_id,
                                    status: ActionStatus::ActionError as i32,
                                    data_json: Vec::new(),
                                    error: e,
                                },
                            };
                            let _ = kernel.send("calendar", Envelope {
                                payload: Some(envelope::Payload::ActionResponse(resp)),
                                ..Default::default()
                            }).await;
                        }
                        Some(envelope::Payload::ActionResponse(resp)) => {
                            if let Some(tx) = pending.remove(&resp.action_id) {
                                let result = if resp.status == ActionStatus::ActionOk as i32 {
                                    serde_json::from_slice::<Value>(&resp.data_json)
                                        .map_err(|e| format!("malformed payload: {e}"))
                                } else {
                                    Err(resp.error)
                                };
                                let _ = tx.send(result);
                            }
                        }
                        Some(envelope::Payload::EventPublish(ev)) => {
                            published.lock().await.push((
                                ev.event_type.clone(),
                                serde_json::from_slice(&ev.payload_json).unwrap_or(Value::Null),
                            ));
                            let _ = kernel.send("calendar", Envelope {
                                payload: Some(envelope::Payload::EventPublishAck(EventPublishAck {
                                    event_id: format!("ev-{seq}"),
                                    status: EventPublishStatus::EventPublishOk as i32,
                                    error: String::new(),
                                })),
                                ..Default::default()
                            }).await;
                            seq += 1;
                        }
                        Some(envelope::Payload::Ping(ping)) => {
                            let _ = kernel.send("calendar", Envelope {
                                payload: Some(envelope::Payload::Pong(Pong {
                                    original_timestamp: ping.timestamp,
                                    server_timestamp: unix_millis(),
                                })),
                                ..Default::default()
                            }).await;
                        }
                        Some(envelope::Payload::PluginShutdown(_)) => break,
                        _ => {}
                    }
                }
                cmd = rx.recv() => {
                    match cmd {
                        Some(Cmd::Call { action, params, reply }) => {
                            seq += 1;
                            let action_id = format!("t-{seq}");
                            pending.insert(action_id.clone(), reply);
                            let env = Envelope {
                                payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                                    action_id,
                                    action,
                                    params_json: serde_json::to_vec(&params).unwrap(),
                                    timeout_ms: 0,
                                    streaming: false,
                                    caller_plugin_id: "tester".into(),
                                    target_plugin: String::new(),
                                })),
                                ..Default::default()
                            };
                            let _ = kernel.send("calendar", env).await;
                        }
                        None => break,
                    }
                }
            }
        }
    }

    /// The plugin sends responses before events and scans happen on their
    /// own timer, so assertions on background activity poll briefly instead
    /// of checking once.
    async fn wait_for_published(
        shim: &Shim,
        pred: impl Fn(&(String, Value)) -> bool,
    ) -> Option<(String, Value)> {
        for _ in 0..120 {
            let pubs = shim.published().await;
            if let Some(found) = pubs.iter().find(|p| pred(p)) {
                return Some(found.clone());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }

    async fn wait_for_notified(shim: &Shim, title_contains: &str) -> bool {
        for _ in 0..120 {
            let notes = shim.notified().await;
            if notes.iter().any(|n| {
                n.get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.contains(title_contains))
            }) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    fn scan_config() -> Config {
        Config {
            db_timeout_ms: 5000,
            scan_secs: 1,
            notify_enabled: true,
            max_late_ms: None,
        }
    }

    #[tokio::test]
    async fn snapshots_are_isolated() {
        use serde_json::json;
        let shim = start_plugin(Config::default()).await;
        shim.call(
            "event_create",
            json!({"title":"Mine","start_ms":1767225600000i64}),
        )
        .await
        .unwrap();
        assert!(shim
            .call(
                "calendar_subscribe",
                json!({"name":"A","url":"http://example.org/feed"})
            )
            .await
            .is_err());
        let sub = shim
            .call(
                "calendar_subscribe",
                json!({"name":"A","url":"webcal://example.org/feed"}),
            )
            .await
            .unwrap();
        let range = json!({"from_ms":1767225600000i64,"to_ms":1767484800000i64});
        assert_eq!(
            shim.call("calendar_refresh", json!({})).await.unwrap()["failed"],
            json!([sub["id"]])
        );
        let list = shim.call("event_list", range.clone()).await.unwrap();
        assert_eq!(list["total"], 3);
        assert_eq!(list["events"][2]["source"], "A");
        assert!(shim
            .call(
                "event_update",
                json!({"id":list["events"][2]["id"],"title":"bad"})
            )
            .await
            .is_err());
        shim.call("calendar_refresh", json!({})).await.unwrap();
        assert_eq!(shim.call("event_list", range).await.unwrap()["total"], 1);
        shim.call("calendar_unsubscribe", json!({"id":sub["id"]}))
            .await
            .unwrap();
        assert_eq!(
            shim.call("calendar_subscriptions", json!({}))
                .await
                .unwrap()["subscriptions"],
            json!([])
        );
        assert_eq!(
            shim.call("event_get", json!({"id":"1"})).await.unwrap()["event"]["title"],
            "Mine"
        );
    }
    const DAY: i64 = 86_400_000;

    #[tokio::test]
    async fn create_then_get_roundtrips() {
        let shim = start_plugin(Config::default()).await;

        let created = shim
            .call(
                "event_create",
                serde_json::json!({
                    "title": "Dentist",
                    "description": "checkup",
                    "start_ms": 1_000_000,
                    "end_ms": 1_800_000,
                    "tags": ["health"]
                }),
            )
            .await
            .unwrap();
        assert_eq!(created["id"], "1");
        assert_eq!(created["event"]["reminder_fired"], false);

        let got = shim
            .call("event_get", serde_json::json!({"id": "1"}))
            .await
            .unwrap();
        assert_eq!(got["found"], true);
        assert_eq!(got["event"]["title"], "Dentist");
        assert_eq!(got["event"]["end_ms"], 1_800_000);

        let missing = shim
            .call("event_get", serde_json::json!({"id": "9"}))
            .await
            .unwrap();
        assert_eq!(missing["found"], false);
    }

    #[tokio::test]
    async fn list_sorts_by_start_and_filters_range_and_tag() {
        let shim = start_plugin(Config::default()).await;
        for (title, start, tags) in [
            ("late", 5_000, vec!["work"]),
            ("early", 1_000, vec!["home"]),
            ("mid", 3_000, vec!["work", "urgent"]),
        ] {
            shim.call(
                "event_create",
                serde_json::json!({"title": title, "start_ms": start, "tags": tags}),
            )
            .await
            .unwrap();
        }

        let all = shim
            .call("event_list", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(all["total"], 3);
        let titles: Vec<&str> = all["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, vec!["early", "mid", "late"]);

        let ranged = shim
            .call(
                "event_list",
                serde_json::json!({"from_ms": 1_000, "to_ms": 3_000}),
            )
            .await
            .unwrap();
        assert_eq!(ranged["total"], 2);

        let work = shim
            .call("event_list", serde_json::json!({"tag": "work"}))
            .await
            .unwrap();
        assert_eq!(work["total"], 2);

        let page = shim
            .call("event_list", serde_json::json!({"limit": 1, "offset": 1}))
            .await
            .unwrap();
        assert_eq!(page["total"], 3);
        assert_eq!(page["events"].as_array().unwrap().len(), 1);
        assert_eq!(page["events"][0]["title"], "mid");
    }

    #[tokio::test]
    async fn update_resets_reminder_fired_and_revalidates_end() {
        let shim = start_plugin(scan_config()).await;
        let now = store::now_ms();

        // Already-due reminder so the scan marks it fired.
        let created = shim
            .call(
                "event_create",
                serde_json::json!({
                    "title": "Sync",
                    "start_ms": now + 500,
                    "remind_before_ms": 1_000
                }),
            )
            .await
            .unwrap();
        let id = created["id"].as_str().unwrap().to_string();

        let fired = wait_for_published(&shim, |(t, p)| {
            t == "due" && p.get("event_id").and_then(Value::as_str) == Some("1")
        })
        .await;
        assert!(
            fired.is_some(),
            "expected a due event within the scan window"
        );

        let got = shim
            .call("event_get", serde_json::json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(got["event"]["reminder_fired"], true);

        // Moving the event resets the fired flag; the new time reminds again.
        let updated = shim
            .call(
                "event_update",
                serde_json::json!({"id": id, "start_ms": now + 3_600_000}),
            )
            .await
            .unwrap();
        assert_eq!(updated["updated"], true);
        assert_eq!(updated["event"]["reminder_fired"], false);

        // Resulting end < start is rejected against the patched document.
        let err = shim
            .call(
                "event_update",
                serde_json::json!({"id": id, "end_ms": now + 60_000}),
            )
            .await
            .unwrap_err();
        assert!(err.contains("end_ms"), "error was: {err}");

        let err = shim
            .call(
                "event_update",
                serde_json::json!({"id": "99", "title": "x"}),
            )
            .await
            .unwrap_err();
        assert!(err.contains("event not found"), "error was: {err}");
    }

    #[tokio::test]
    async fn delete_is_idempotent_and_publishes_changed() {
        let shim = start_plugin(Config::default()).await;
        let created = shim
            .call(
                "event_create",
                serde_json::json!({"title": "bye", "start_ms": 1_000}),
            )
            .await
            .unwrap();
        let id = created["id"].as_str().unwrap().to_string();

        let first = shim
            .call("event_delete", serde_json::json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(first["deleted"], true);

        let second = shim
            .call("event_delete", serde_json::json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(second["deleted"], false);

        let deleted = wait_for_published(&shim, |(t, p)| {
            t == "changed"
                && p.get("op").and_then(Value::as_str) == Some("deleted")
                && p.get("id").and_then(Value::as_str) == Some("1")
        })
        .await;
        assert!(deleted.is_some(), "changed(deleted) event missing");
    }

    #[tokio::test]
    async fn validation_errors_surface_as_action_errors() {
        let shim = start_plugin(Config::default()).await;

        // Absent title fails at parse time with a shape-naming error;
        // whitespace-only title reaches the explicit validation.
        let err = shim
            .call("event_create", serde_json::json!({"start_ms": 100}))
            .await
            .unwrap_err();
        assert!(err.contains("title"), "error was: {err}");

        let err = shim
            .call(
                "event_create",
                serde_json::json!({"title": "  ", "start_ms": 100}),
            )
            .await
            .unwrap_err();
        assert!(err.contains("non-empty title"), "error was: {err}");

        let err = shim
            .call(
                "event_create",
                serde_json::json!({"title": "t", "start_ms": 200, "end_ms": 100}),
            )
            .await
            .unwrap_err();
        assert!(err.contains("end_ms"), "error was: {err}");

        let err = shim
            .call("event_update", serde_json::json!({"id": "1"}))
            .await
            .unwrap_err();
        assert!(err.contains("at least one of"), "error was: {err}");

        let err = shim
            .call("event_list", serde_json::json!({"limit": 0}))
            .await
            .unwrap_err();
        assert!(err.contains("limit"), "error was: {err}");
    }

    #[tokio::test]
    async fn unknown_action_is_action_error() {
        let shim = start_plugin(Config::default()).await;
        let err = shim
            .call("event_frobnicate", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("unknown action"), "error was: {err}");
    }

    #[tokio::test]
    async fn reminder_scan_fires_once_notifies_and_marks_fired() {
        let shim = start_plugin(scan_config()).await;
        let now = store::now_ms();

        // remind_at = start - lead = now - 1000 → due immediately, not late.
        let created = shim
            .call(
                "event_create",
                serde_json::json!({
                    "title": "Standup",
                    "start_ms": now + 2_000,
                    "remind_before_ms": 3_000
                }),
            )
            .await
            .unwrap();
        assert_eq!(created["id"], "1");

        let due = wait_for_published(&shim, |(t, p)| {
            t == "due" && p.get("event_id").and_then(Value::as_str) == Some("1")
        })
        .await
        .expect("expected a due event within the scan window");
        assert_eq!(due.1["late"], false);
        assert_eq!(due.1["title"], "Standup");

        assert!(
            wait_for_notified(&shim, "Standup").await,
            "expected a notify_send delivery mentioning Standup"
        );

        let got = shim
            .call("event_get", serde_json::json!({"id": "1"}))
            .await
            .unwrap();
        assert_eq!(got["event"]["reminder_fired"], true);

        // Give the scanner more than one extra tick, then confirm at-most-once.
        tokio::time::sleep(Duration::from_millis(1_600)).await;
        let due_count = shim
            .published()
            .await
            .into_iter()
            .filter(|(t, p)| t == "due" && p["event_id"] == "1")
            .count();
        assert_eq!(due_count, 1, "reminder must not re-fire after being marked");
    }

    #[tokio::test]
    async fn old_daily_event_still_lists_in_the_current_window() {
        let shim = start_plugin(Config::default()).await;
        let now = store::now_ms();
        // Started 100 days ago: the first 50 occurrences are all in the past.
        let start = now - 100 * DAY;
        shim.call(
            "event_create",
            serde_json::json!({"title": "Pills", "start_ms": start, "rrule": "FREQ=DAILY"}),
        )
        .await
        .unwrap();
        let list = shim
            .call(
                "event_list",
                serde_json::json!({"from_ms": now, "to_ms": now + 3 * DAY - 1}),
            )
            .await
            .unwrap();
        assert_eq!(list["total"], 3, "{list}");
        for e in list["events"].as_array().unwrap() {
            let s = e["start_ms"].as_i64().unwrap();
            assert!(s >= now && s < now + 3 * DAY, "{e}");
        }
        // Outside the window: nothing, not the stale master.
        let past = shim
            .call(
                "event_list",
                serde_json::json!({"from_ms": start - 10 * DAY, "to_ms": start - DAY}),
            )
            .await
            .unwrap();
        assert_eq!(past["total"], 0, "{past}");
    }

    #[tokio::test]
    async fn upcoming_merges_one_shot_and_recurring_events() {
        let shim = start_plugin(Config::default()).await;
        let now = store::now_ms();
        for body in [
            serde_json::json!({"title": "Past", "start_ms": now - DAY}),
            serde_json::json!({"title": "Soon", "start_ms": now + 3_600_000}),
            serde_json::json!({"title": "Later", "start_ms": now + 10 * DAY}),
            serde_json::json!({"title": "Weekly", "start_ms": now - 7 * DAY + 7_200_000,
                               "rrule": "FREQ=WEEKLY"}),
        ] {
            shim.call("event_create", body).await.unwrap();
        }
        let up = shim
            .call("event_upcoming", serde_json::json!({"limit": 3}))
            .await
            .unwrap();
        let titles: Vec<&str> = up["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, vec!["Soon", "Weekly", "Weekly"], "{up}");
        let short = shim
            .call("event_upcoming", serde_json::json!({"horizon_days": 1}))
            .await
            .unwrap();
        let titles: Vec<&str> = short["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, vec!["Soon", "Weekly"], "{short}");
    }

    #[tokio::test]
    async fn recurring_reminder_fires_for_the_next_occurrence_not_old_ones() {
        let shim = start_plugin(scan_config()).await;
        let now = store::now_ms();
        // Daily since 5 days ago; today's occurrence is 30 s away and its
        // 60 s reminder is due now. Earlier occurrences predate the event
        // and must not fire as "missed".
        let start = now - 5 * DAY + 30_000;
        shim.call(
            "event_create",
            serde_json::json!({"title": "Meds", "start_ms": start, "rrule": "FREQ=DAILY",
                               "remind_before_ms": 60_000}),
        )
        .await
        .unwrap();
        let due = wait_for_published(&shim, |(t, _)| t == "due")
            .await
            .expect("expected a due event");
        assert_eq!(due.1["late"], false, "{due:?}");
        let occ = due.1["start_ms"].as_i64().unwrap();
        assert!((occ - (now + 30_000)).abs() < 1_000, "{due:?}");

        tokio::time::sleep(Duration::from_millis(1_600)).await;
        let count = shim
            .published()
            .await
            .into_iter()
            .filter(|(t, _)| t == "due")
            .count();
        assert_eq!(count, 1, "one reminder per occurrence");
        let got = shim
            .call("event_get", serde_json::json!({"id": "1"}))
            .await
            .unwrap();
        assert_eq!(got["event"]["last_reminded_ms"], occ);
    }

    #[tokio::test]
    async fn reminder_older_than_max_late_is_skipped_quietly() {
        let mut config = scan_config();
        config.max_late_ms = Some(60_000);
        let shim = start_plugin(config).await;
        let now = store::now_ms();
        shim.call(
            "event_create",
            serde_json::json!({"title": "Yesterday", "start_ms": now - 7_200_000,
                               "remind_before_ms": 600_000}),
        )
        .await
        .unwrap();
        // Wait until the scan has marked it.
        let mut fired = false;
        for _ in 0..60 {
            let got = shim
                .call("event_get", serde_json::json!({"id": "1"}))
                .await
                .unwrap();
            if got["event"]["reminder_fired"] == true {
                fired = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(fired, "stale reminder must be marked so it never fires");
        assert!(shim.published().await.iter().all(|(t, _)| t != "due"));
        assert!(shim.notified().await.is_empty());
    }

    #[tokio::test]
    async fn update_with_null_rrule_clears_recurrence() {
        let shim = start_plugin(Config::default()).await;
        shim.call(
            "event_create",
            serde_json::json!({"title": "Gym", "start_ms": 1_000_000, "rrule": "FREQ=WEEKLY"}),
        )
        .await
        .unwrap();
        let upd = shim
            .call(
                "event_update",
                serde_json::json!({"id": "1", "rrule": null}),
            )
            .await
            .unwrap();
        assert_eq!(upd["event"]["rrule"], Value::Null, "{upd}");
    }

    #[tokio::test]
    async fn ics_export_keeps_rrule() {
        let shim = start_plugin(Config::default()).await;
        shim.call(
            "event_create",
            serde_json::json!({"title": "Gym", "start_ms": 1_000_000,
                               "rrule": "FREQ=WEEKLY;BYDAY=MO"}),
        )
        .await
        .unwrap();
        let out = shim
            .call("calendar_ics_export", serde_json::json!({}))
            .await
            .unwrap();
        use base64::Engine as _;
        let text = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(out["ics_base64"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        assert!(text.contains("RRULE:FREQ=WEEKLY;BYDAY=MO\r\n"), "{text}");
    }

    #[tokio::test]
    async fn ics_import_keeps_a_series_whole() {
        use base64::Engine as _;
        use calendar_plugin::ics::{self, MS_PER_DAY};
        let shim = start_plugin(Config::default()).await;
        // A daily meeting that began long before the import window.
        let first = store::now_ms() / MS_PER_DAY * MS_PER_DAY - 200 * MS_PER_DAY + 3_600_000;
        let ics = format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:s@x\r\nSUMMARY:Standup\r\nDTSTART:{}\r\n\
             RRULE:FREQ=DAILY\r\nEXDATE:{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
            ics::fmt_dt(first, false),
            ics::fmt_dt(first + 203 * MS_PER_DAY, false),
        );
        let ics = serde_json::json!({"ics_base64": base64::engine::general_purpose::STANDARD.encode(ics)});
        let done = shim.call("calendar_ics_import", ics.clone()).await.unwrap();
        assert_eq!(
            (&done["imported"], &done["updated"]),
            (&1.into(), &0.into())
        );
        let range = serde_json::json!({
            "from_ms": first + 201 * MS_PER_DAY, "to_ms": first + 205 * MS_PER_DAY
        });
        let list = shim.call("event_list", range.clone()).await.unwrap();
        assert_eq!(list["total"], 4, "five days less the cancelled one");
        // Importing again changes nothing.
        let again = shim.call("calendar_ics_import", ics).await.unwrap();
        assert_eq!(
            (&again["imported"], &again["updated"]),
            (&0.into(), &1.into())
        );
        assert_eq!(shim.call("event_list", range).await.unwrap()["total"], 4);
    }

    #[tokio::test]
    async fn ics_import_export_roundtrip() {
        use base64::Engine as _;
        use calendar_plugin::ics::{fmt_dt, MS_PER_DAY};

        let shim = start_plugin(Config::default()).await;

        // A VEVENT inside the import window ([now-1d, now+90d]) so the
        // importer materializes it; LOCATION remains separate.
        let start_ms = store::now_ms() + 2 * MS_PER_DAY;
        let end_ms = start_ms + 3_600_000;
        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//EN\r\n\
             BEGIN:VEVENT\r\nUID:roundtrip-1@example.com\r\n\
             DTSTART:{}\r\nDTEND:{}\r\n\
             SUMMARY:Team Standup\r\n\
             DESCRIPTION:Daily sync with the team\r\n\
             LOCATION:Room 42\r\n\
             END:VEVENT\r\nEND:VCALENDAR\r\n",
            fmt_dt(start_ms, false),
            fmt_dt(end_ms, false),
        );
        let ics_b64 = base64::engine::general_purpose::STANDARD.encode(ics.as_bytes());

        let imported = shim
            .call(
                "calendar_ics_import",
                serde_json::json!({"ics_base64": ics_b64}),
            )
            .await
            .unwrap();
        assert_eq!(imported["imported"], 1);
        assert_eq!(imported["updated"], 0);
        assert_eq!(imported["parsed"], 1);

        let list = shim
            .call("event_list", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(list["total"], 1);
        assert_eq!(list["events"][0]["title"], "Team Standup");
        assert_eq!(list["events"][0]["ics_uid"], "roundtrip-1@example.com");

        let exported = shim
            .call("calendar_ics_export", serde_json::json!({}))
            .await
            .unwrap();
        let exported_b64 = exported["ics_base64"].as_str().unwrap();
        let exported_ics = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(exported_b64)
                .unwrap(),
        )
        .unwrap();

        assert!(
            exported_ics.contains("SUMMARY:Team Standup"),
            "exported: {exported_ics}"
        );
        assert!(exported_ics.contains("UID:roundtrip-1@example.com"));
        assert!(exported_ics.contains("Daily sync with the team"));
        assert!(
            exported_ics.contains("LOCATION:Room 42"),
            "location missing from export"
        );
    }
}

#[cfg(test)]
mod manifest_specs_tests {
    use serde_json::Value;

    // Regression guard: an action that reaches the model with an empty
    // description gets dropped by the agent's embedding filter. This reads
    // the shipped plugin.json directly (not action_specs(), which relies on
    // current_exe() and is meaningless in a dev-build test binary).
    #[test]
    fn shipped_manifest_documents_every_declared_action() {
        let parsed: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let declared = parsed["actions"].as_array().unwrap().len();
        let names: Vec<&str> = parsed["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            super::ACTIONS,
            "plugin.json and ACTIONS must list the same actions"
        );
        let specs = vynkor_plugin_manifest::specs_from_manifest(&parsed);
        assert_eq!(
            specs.len(),
            declared,
            "every declared action must produce a spec"
        );
        let undocumented: Vec<&str> = specs
            .iter()
            .filter(|s| s.description.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        assert!(
            undocumented.is_empty(),
            "actions missing a description: {undocumented:?}"
        );
    }
}

#[cfg(test)]
mod google_tests;
