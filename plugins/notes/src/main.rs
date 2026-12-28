//! `notes` plugin — note CRUD over the `database` plugin, gated by nothing
//! of its own (callers need no storage permission; this plugin is the one
//! holding `PERMISSION_STORAGE`). See README.md.
//!
//! Served by `vynkor-plugin-runtime`: its loop owns the connection, answers
//! pings, runs each action in its own task and routes our `database` calls
//! back by `action_id`. The handler only parses, runs the action and
//! publishes the best-effort change event.

use std::sync::Arc;

use async_trait::async_trait;
use notes_plugin::{handle_action, Config, Rpc};
use serde_json::Value;
use vynkor_plugin_runtime::{Kernel, Registration};
use vynkor_sdk::proto::PluginManifest;
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "notes";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 11] = [
    "note_create",
    "note_get",
    "note_list",
    "note_update",
    "note_delete",
    "note_tags",
    "note_append",
    "note_check",
    "note_restore",
    "note_export",
    "notes_status",
];

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: vec![
            "PERMISSION_STORAGE".into(),
            "PERMISSION_EVENT_PUBLISH".into(),
        ],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct Handler {
    rpc: Rpc,
    kernel: Kernel,
    config: Config,
}

#[async_trait]
impl vynkor_plugin_runtime::Handler for Handler {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        if action == "notes_status" {
            return Ok(serde_json::json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}));
        }
        let rpc = self.rpc.clone();
        let result = handle_action(rpc, &self.config, action, params).await?;
        if let Some(ev) = result.event {
            if !self.kernel.publish(ev.event_type, &ev.payload) {
                eprintln!("[{PLUGIN_ID}] change event dropped");
            }
        }
        Ok(result.data)
    }
}

async fn serve(client: VynkorClient, config: Config) -> Result<(), VynkorError> {
    let reg = Registration {
        plugin_id: PLUGIN_ID,
        version: PLUGIN_VERSION,
        manifest: manifest(),
    };
    let served = vynkor_plugin_runtime::serve(client, reg, |kernel| {
        println!("[{PLUGIN_ID}] registered with kernel");
        Arc::new(Handler {
            rpc: Rpc::new(kernel.clone()),
            kernel: kernel.clone(),
            config,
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
    serve(client, config).await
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

    /// In-memory stand-in for the `database` plugin: enough KV semantics for
    /// the notes contract (`db_incr`/`db_set`/`db_get`/`db_keys`/
    /// `db_batch_get`/`db_delete`). Exercises the real wire shapes end to
    /// end without a live kernel.
    #[derive(Default)]
    struct FakeDb {
        expires: BTreeMap<String, u64>,
        now: Arc<std::sync::atomic::AtomicU64>,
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
            let now = self.now.load(std::sync::atomic::Ordering::Relaxed);
            self.kv
                .retain(|k, _| self.expires.get(k).is_none_or(|t| *t > now));
            match action {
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
                    self.expires.remove(&k);
                    if let Some(ttl) = params["ttl_ms"].as_u64() {
                        self.expires.insert(k.clone(), now + ttl);
                    }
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
        now: Arc<std::sync::atomic::AtomicU64>,
        tx: mpsc::Sender<Cmd>,
        published: Published,
    }

    impl Shim {
        /// Invoke one of the plugin's actions through the fake kernel and
        /// await its reply. `Err` mirrors an `ACTION_ERROR`.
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
    }

    /// Start the real `serve` loop against a fake kernel over a socket pair.
    /// The shim answers registration, database calls and event publishes.
    async fn start_plugin(config: Config) -> Shim {
        let (plugin_side, kernel_side) = UnixStream::pair().unwrap();
        let plugin_client = VynkorClient::from_stream(plugin_side, None);
        let kernel_client = VynkorClient::from_stream(kernel_side, None);
        tokio::spawn(async move {
            if let Err(e) = serve(plugin_client, config).await {
                eprintln!("notes serve: {e}");
            }
        });

        let (tx, rx) = mpsc::channel::<Cmd>(16);
        let published: Published = Arc::new(Mutex::new(Vec::new()));
        let db = FakeDb::default();
        let now = db.now.clone();
        tokio::spawn(run_shim(kernel_client, rx, published.clone(), db));
        Shim { tx, published, now }
    }

    async fn run_shim(
        mut kernel: VynkorClient,
        mut rx: mpsc::Receiver<Cmd>,
        published: Published,
        mut db: FakeDb,
    ) {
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
                            "notes",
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
                            // Outbound database.* call from the plugin.
                            let params: Value =
                                serde_json::from_slice(&req.params_json).unwrap_or(Value::Null);
                            let resp = match db.handle(&req.action, params) {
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
                            let _ = kernel.send("notes", Envelope {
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
                            let _ = kernel.send("notes", Envelope {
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
                            let _ = kernel.send("notes", Envelope {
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
                            let _ = kernel.send("notes", env).await;
                        }
                        None => break,
                    }
                }
            }
        }
    }

    /// The plugin sends the response before the change-event envelope, so a
    /// just-finished `call` may race the recording — poll briefly instead of
    /// asserting immediately.
    async fn wait_for_published(shim: &Shim, op: &str, id: &str) -> bool {
        for _ in 0..40 {
            let pubs = shim.published().await;
            if pubs.iter().any(|(t, p)| {
                t == "changed"
                    && p.get("op").and_then(Value::as_str) == Some(op)
                    && p.get("id").and_then(Value::as_str) == Some(id)
            }) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    use serde_json::json;

    #[tokio::test]
    async fn simultaneous_appends_and_check() {
        let shim = start_plugin(Config::default()).await;
        let (a, b) = tokio::join!(
            shim.call(
                "note_append",
                json!({"title":"Список","text":"Milk\n\nTea","checklist":true})
            ),
            shim.call("note_append", json!({"title":"СПИСОК","text":"Bread"}))
        );
        assert_eq!(a.unwrap()["id"], b.unwrap()["id"]);
        let result = shim
            .call("note_check", json!({"id":"1","item":"MIL"}))
            .await
            .unwrap();
        let body = result["note"]["body"].as_str().unwrap();
        assert!(body == "Bread\n- [x] Milk\n- [ ] Tea" || body == "- [x] Milk\n- [ ] Tea\nBread");
        shim.call("note_create", json!({"title":"Список"}))
            .await
            .unwrap();
        assert!(shim
            .call("note_append", json!({"title":"список","text":"x"}))
            .await
            .unwrap_err()
            .contains("ERR_NOTES_TITLE"));
        assert!(shim
            .call("note_append", json!({"id":"99","text":"x"}))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn trash_expiry_and_export_pages() {
        let shim = start_plugin(Config::default()).await;
        for _ in 0..3 {
            shim.call("note_create", json!({"title":"../same","tags":["one"]}))
                .await
                .unwrap();
        }
        shim.call("note_update", json!({"id":"2","archived":true}))
            .await
            .unwrap();
        for id in ["1", "2"] {
            shim.call("note_delete", json!({"id":id})).await.unwrap();
        }
        assert_eq!(
            shim.call("note_list", json!({"trashed":true}))
                .await
                .unwrap()["total"],
            2
        );
        assert_eq!(
            shim.call("note_export", json!({}))
                .await
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let month = 2_592_000_000;
        shim.now
            .store(month - 1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            shim.call("note_restore", json!({"id":"2"})).await.unwrap()["restored"],
            true
        );
        shim.now.store(month, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            shim.call("note_restore", json!({"id":"1"})).await.unwrap()["restored"],
            false
        );
        assert_eq!(
            shim.call("note_list", json!({"trashed":true}))
                .await
                .unwrap()["total"],
            0
        );
        assert_eq!(
            shim.call("note_get", json!({"id":"2"})).await.unwrap()["note"]["archived"],
            true
        );
        for offset in 0..2 {
            let files = shim
                .call("note_export", json!({"offset":offset,"limit":1}))
                .await
                .unwrap();
            assert_eq!(files.as_array().unwrap().len(), 1);
            assert_eq!(files[0]["filename"], format!("{}-___same.md", offset + 2));
        }
    }

    #[tokio::test]
    async fn create_then_get_roundtrips() {
        let shim = start_plugin(Config::default()).await;

        let created = shim
            .call(
                "note_create",
                serde_json::json!({"title": "Shopping", "body": "milk", "tags": [" errands "]}),
            )
            .await
            .unwrap();
        assert_eq!(created["id"], "1");
        assert_eq!(created["note"]["title"], "Shopping");
        assert_eq!(created["note"]["tags"][0], "errands");

        let got = shim
            .call("note_get", serde_json::json!({"id": "1"}))
            .await
            .unwrap();
        assert_eq!(got["found"], true);
        assert_eq!(got["note"]["body"], "milk");
        assert!(got["note"]["created_at_ms"].is_i64());

        assert!(
            wait_for_published(&shim, "created", "1").await,
            "changed event missing"
        );
    }

    #[tokio::test]
    async fn create_assigns_monotonic_ids() {
        let shim = start_plugin(Config::default()).await;
        let a = shim
            .call("note_create", serde_json::json!({"body": "a"}))
            .await
            .unwrap();
        let b = shim
            .call("note_create", serde_json::json!({"body": "b"}))
            .await
            .unwrap();
        assert_eq!(a["id"], "1");
        assert_eq!(b["id"], "2");
    }

    #[tokio::test]
    async fn list_sorts_filters_paginates() {
        let shim = start_plugin(Config::default()).await;
        for (body, tags) in [
            ("first", vec!["work"]),
            ("second", vec!["home"]),
            ("third", vec!["work", "urgent"]),
        ] {
            shim.call(
                "note_create",
                serde_json::json!({"body": body, "tags": tags}),
            )
            .await
            .unwrap();
        }

        // Newest first (same-millisecond creates tie-break on id desc).
        let all = shim.call("note_list", serde_json::json!({})).await.unwrap();
        assert_eq!(all["total"], 3);
        let bodies: Vec<&str> = all["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["body"].as_str().unwrap())
            .collect();
        assert_eq!(bodies, vec!["third", "second", "first"]);

        let work = shim
            .call("note_list", serde_json::json!({"tag": "work"}))
            .await
            .unwrap();
        assert_eq!(work["total"], 2);

        let page = shim
            .call("note_list", serde_json::json!({"limit": 1, "offset": 1}))
            .await
            .unwrap();
        assert_eq!(page["total"], 3);
        assert_eq!(page["notes"].as_array().unwrap().len(), 1);
        assert_eq!(page["notes"][0]["body"], "second");
    }

    #[tokio::test]
    async fn pinned_first_archived_hidden_unless_asked() {
        let shim = start_plugin(Config::default()).await;
        let a = shim
            .call("note_create", serde_json::json!({"body": "plain"}))
            .await
            .unwrap();
        let b = shim
            .call(
                "note_create",
                serde_json::json!({"body": "pinned", "pinned": true}),
            )
            .await
            .unwrap();
        assert_eq!(b["note"]["pinned"], true);
        let c = shim
            .call("note_create", serde_json::json!({"body": "old stuff"}))
            .await
            .unwrap();
        let archived = shim
            .call(
                "note_update",
                serde_json::json!({"id": c["id"], "archived": true}),
            )
            .await
            .unwrap();
        assert_eq!(archived["note"]["archived"], true);

        let list = shim.call("note_list", serde_json::json!({})).await.unwrap();
        let bodies: Vec<&str> = list["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["body"].as_str().unwrap())
            .collect();
        assert_eq!(bodies, vec!["pinned", "plain"], "{list}");
        assert_eq!(list["total"], 2);

        let only_archived = shim
            .call("note_list", serde_json::json!({"archived": true}))
            .await
            .unwrap();
        assert_eq!(only_archived["total"], 1);
        assert_eq!(only_archived["notes"][0]["id"], c["id"]);

        // Unpin keeps everything else.
        let unpinned = shim
            .call(
                "note_update",
                serde_json::json!({"id": b["id"], "pinned": false}),
            )
            .await
            .unwrap();
        assert_eq!(unpinned["note"]["pinned"], false);
        assert_eq!(unpinned["note"]["body"], "pinned");
        let _ = a;
    }

    #[tokio::test]
    async fn list_query_matches_title_and_body_case_insensitively() {
        let shim = start_plugin(Config::default()).await;
        for (title, body) in [
            ("Groceries", "milk, eggs"),
            ("Ideas", "buy MILK frother"),
            ("Trip", "tickets"),
        ] {
            shim.call(
                "note_create",
                serde_json::json!({"title": title, "body": body}),
            )
            .await
            .unwrap();
        }
        let hits = shim
            .call("note_list", serde_json::json!({"query": "milk"}))
            .await
            .unwrap();
        assert_eq!(hits["total"], 2, "{hits}");
        let by_title = shim
            .call("note_list", serde_json::json!({"query": "trip"}))
            .await
            .unwrap();
        assert_eq!(by_title["total"], 1);
        assert!(shim
            .call("note_list", serde_json::json!({"query": "x".repeat(300)}))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn note_tags_counts_distinct_tags() {
        let shim = start_plugin(Config::default()).await;
        for tags in [vec!["work"], vec!["work", "urgent"], vec!["home"]] {
            shim.call(
                "note_create",
                serde_json::json!({"body": "x", "tags": tags}),
            )
            .await
            .unwrap();
        }
        let tags = shim.call("note_tags", serde_json::json!({})).await.unwrap();
        assert_eq!(
            tags["tags"],
            serde_json::json!([
                {"tag": "work", "count": 2},
                {"tag": "home", "count": 1},
                {"tag": "urgent", "count": 1}
            ])
        );
    }

    #[tokio::test]
    async fn update_patches_fields_and_bumps_updated_at() {
        let shim = start_plugin(Config::default()).await;
        let created = shim
            .call(
                "note_create",
                serde_json::json!({"title": "t", "body": "old"}),
            )
            .await
            .unwrap();

        let updated = shim
            .call(
                "note_update",
                serde_json::json!({"id": created["id"], "body": "new"}),
            )
            .await
            .unwrap();
        assert_eq!(updated["updated"], true);
        assert_eq!(
            updated["note"]["title"], "t",
            "untouched field must survive"
        );
        assert_eq!(updated["note"]["body"], "new");
        assert!(
            updated["note"]["updated_at_ms"].as_i64().unwrap()
                >= updated["note"]["created_at_ms"].as_i64().unwrap()
        );

        let got = shim
            .call("note_get", serde_json::json!({"id": created["id"]}))
            .await
            .unwrap();
        assert_eq!(got["note"]["body"], "new");

        assert!(
            wait_for_published(&shim, "updated", "1").await,
            "changed event missing"
        );
    }

    #[tokio::test]
    async fn update_missing_note_is_action_error() {
        let shim = start_plugin(Config::default()).await;
        let err = shim
            .call("note_update", serde_json::json!({"id": "99", "body": "x"}))
            .await
            .unwrap_err();
        assert!(err.contains("note not found"), "error was: {err}");
    }

    #[tokio::test]
    async fn delete_is_idempotent_and_publishes_only_real_deletes() {
        let shim = start_plugin(Config::default()).await;
        let created = shim
            .call("note_create", serde_json::json!({"body": "bye"}))
            .await
            .unwrap();
        let id = created["id"].as_str().unwrap().to_string();

        let first = shim
            .call("note_delete", serde_json::json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(first["deleted"], true);

        let second = shim
            .call("note_delete", serde_json::json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(second["deleted"], false);

        assert!(
            wait_for_published(&shim, "deleted", "1").await,
            "delete event missing"
        );
        // Exactly one deleted event for id 1 (no duplicate from the retry).
        let deletes = shim
            .published()
            .await
            .into_iter()
            .filter(|(t, p)| t == "changed" && p["op"] == "deleted" && p["id"] == "1")
            .count();
        assert_eq!(deletes, 1);
    }

    #[tokio::test]
    async fn validation_errors_surface_as_action_errors() {
        let shim = start_plugin(Config::default()).await;

        let err = shim
            .call("note_create", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("non-empty title or body"), "error was: {err}");

        let err = shim
            .call("note_list", serde_json::json!({"limit": 0}))
            .await
            .unwrap_err();
        assert!(err.contains("limit"), "error was: {err}");

        let err = shim
            .call("note_update", serde_json::json!({"id": "1"}))
            .await
            .unwrap_err();
        assert!(err.contains("at least one of"), "error was: {err}");
    }

    #[tokio::test]
    async fn unknown_action_is_action_error() {
        let shim = start_plugin(Config::default()).await;
        let err = shim
            .call("note_frobnicate", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("unknown action"), "error was: {err}");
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
