//! `notes` plugin — note CRUD over the `database` plugin, gated by nothing
//! of its own (callers need no storage permission; this plugin is the one
//! holding `PERMISSION_STORAGE`). See README.md.
//!
//! Serve-loop architecture (sync-client model): the loop task exclusively
//! owns the `VynkorClient` and is the single reader of the connection, so no
//! inbound frame is ever discarded. Each inbound `ActionRequest` is handled
//! in a spawned task that reaches `database` through the [`Rpc`] proxy
//! channel; replies and fire-and-forget change events flow back through an
//! outbound channel the loop drains. Notes is not hot-path, but even here
//! the proxy matters: `send_action`'s discard-while-waiting would otherwise
//! eat kernel pings arriving during a slow database round-trip.

use std::collections::HashMap;
use std::sync::Arc;

use contacts_plugin::{handle_action, Config, Rpc, RpcCall};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use vynkor_sdk::proto::{
    envelope, ActionRequest, ActionResponse, ActionStatus, Envelope, EventPublish, PluginManifest,
    Pong,
};
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "contacts";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 11] = [
    "contact_create",
    "contact_get",
    "contact_list",
    "contact_update",
    "contact_delete",
    "contact_restore",
    "contact_resolve",
    "contact_birthdays",
    "contact_import_vcf",
    "contact_export_vcf",
    "contacts_status",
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

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn action_response(
    action_id: String,
    status: ActionStatus,
    data_json: Vec<u8>,
    error: String,
) -> Envelope {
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

fn event_envelope(event_type: &str, payload: &Value) -> Envelope {
    Envelope {
        payload: Some(envelope::Payload::EventPublish(EventPublish {
            event_type: event_type.to_string(),
            payload_json: payload.to_string().into_bytes(),
        })),
        ..Default::default()
    }
}

async fn serve(mut client: VynkorClient, config: Config) -> Result<(), VynkorError> {
    let jwt_token = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    let ack = client
        .register_full(PLUGIN_ID, PLUGIN_VERSION, manifest(), &jwt_token)
        .await?;
    if !ack.accepted {
        return Err(VynkorError::PermissionDenied(format!(
            "registration rejected: {}",
            ack.reject_reason
        )));
    }
    println!("[{PLUGIN_ID}] registered with kernel");

    let config = Arc::new(config);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Envelope>(64);
    let (rpc_tx, mut rpc_rx) = mpsc::channel::<RpcCall>(64);
    let rpc = Rpc::new(rpc_tx);

    let mut pending: HashMap<String, (String, oneshot::Sender<Result<Value, String>>)> =
        HashMap::new();
    let mut seq: u64 = 0;

    loop {
        tokio::select! {
            env = client.recv() => {
                let env = match env {
                    Ok(env) => env,
                    Err(_) => break, // disconnect / EOF
                };
                match env.payload {
                    Some(envelope::Payload::Ping(ping)) => {
                        let pong = Envelope {
                            payload: Some(envelope::Payload::Pong(Pong {
                                original_timestamp: ping.timestamp,
                                server_timestamp: unix_millis(),
                            })),
                            ..Default::default()
                        };
                        let _ = client.send("kernel", pong).await;
                    }
                    Some(envelope::Payload::PluginShutdown(_)) => break,
                    Some(envelope::Payload::Event(event)) => {
                        // contacts declares no event subscriptions; ack defensively
                        // so the kernel doesn't retry anything unexpectedly
                        // delivered.
                        let _ = client.ack_event(&event.event_id).await;
                    }
                    Some(envelope::Payload::EventPublishAck(_)) => {
                        // Ack for our own fire-and-forget publishes.
                    }
                    Some(envelope::Payload::ActionRequest(req)) => {
                        let rpc = rpc.clone();
                        let out = outbound_tx.clone();
                        let config = Arc::clone(&config);
                        tokio::spawn(async move {
                            match handle_action(rpc, &config, &req.action, &req.params_json)
                                .await
                            {
                                Ok(result) => {
                                    // Response first — the caller's reply never
                                    // waits on the best-effort publish after it.
                                    let _ = out
                                        .send(action_response(
                                            req.action_id,
                                            ActionStatus::ActionOk,
                                            result.data,
                                            String::new(),
                                        ))
                                        .await;
                                    if let Some(ev) = result.event {
                                        let _ = out
                                            .send(event_envelope(ev.event_type, &ev.payload))
                                            .await;
                                    }
                                }
                                Err(error) => {
                                    let _ = out
                                        .send(action_response(
                                            req.action_id,
                                            ActionStatus::ActionError,
                                            Vec::new(),
                                            error,
                                        ))
                                        .await;
                                }
                            }
                        });
                    }
                    Some(envelope::Payload::ActionResponse(resp)) => {
                        if let Some((action, reply)) = pending.remove(&resp.action_id) {
                            let result = if resp.status == ActionStatus::ActionOk as i32 {
                                serde_json::from_slice::<Value>(&resp.data_json)
                                    .map_err(|e| format!("malformed payload: {e}"))
                            } else {
                                Err(format!("{action} failed: {}", resp.error))
                            };
                            let _ = reply.send(result);
                        }
                    }
                    other => {
                        println!("[{PLUGIN_ID}] unhandled message: {other:?}");
                    }
                }
            }
            Some(env) = outbound_rx.recv() => {
                let _ = client.send("kernel", env).await;
            }
            Some(call) = rpc_rx.recv() => {
                seq += 1;
                let action_id = format!("rpc-{seq}");
                pending.insert(action_id.clone(), (call.action.clone(), call.reply));
                let env = Envelope {
                    payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                        action_id,
                        action: call.action,
                        params_json: call.params_json,
                        timeout_ms: call.timeout_ms,
                        streaming: false,
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                let _ = client.send("kernel", env).await;
            }
        }
    }

    println!("[{PLUGIN_ID}] shutting down");
    Ok(())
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
    use std::collections::{BTreeMap, HashMap as StdHashMap};
    use std::time::Duration;
    use tokio::net::UnixStream;
    use tokio::sync::Mutex;
    use vynkor_sdk::proto::{
        ActionResponse as ProtoActionResponse, EventPublishAck, EventPublishStatus,
        PluginRegisterAck,
    };

    type Published = Arc<Mutex<Vec<(String, Value)>>>;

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
    }

    #[tokio::test]
    async fn import_update_trash_and_restore() {
        use serde_json::json;
        let (tx, mut rx) = mpsc::channel::<RpcCall>(8);
        let rpc = Rpc::new(tx);
        let fake = tokio::spawn(async move {
            let mut db = FakeDb::default();
            while let Some(call) = rx.recv().await {
                let p: Value = serde_json::from_slice(&call.params_json).unwrap();
                if call.action == "db_set" && p["key"] == "contact:1" {
                    if p["value"]["deleted_at_ms"].is_number() {
                        assert_eq!(p["ttl_ms"], contacts_plugin::store::RETENTION)
                    } else {
                        assert!(p["ttl_ms"].is_null())
                    }
                }
                call.reply.send(db.handle(&call.action, p)).unwrap();
            }
        });
        let run = |action: &'static str, p: Value| {
            let r = rpc.clone();
            async move {
                let result = handle_action(
                    r,
                    &Config::default(),
                    action,
                    &serde_json::to_vec(&p).unwrap(),
                )
                .await
                .unwrap();
                serde_json::from_slice::<Value>(&result.data).unwrap()
            }
        };
        let cards="BEGIN:VCARD\nVERSION:3.0\nFN:Anna\nEMAIL:a@b.co\nEMAIL;TYPE=work:w@b.co\nTEL:+123\nTEL;TYPE=cell:+1 (45) 67\nEND:VCARD\nBEGIN:VCARD\nVERSION:4.0\nFN:Duplicate\nTEL:145-67\nEND:VCARD";
        assert_eq!(
            run("contact_import_vcf", json!({"data":cards})).await,
            json!({"imported":1,"skipped":1,"failed":0})
        );
        let duplicate = "BEGIN:VCARD\nVERSION:3.0\nFN:Other\nEMAIL:W@B.CO\nEND:VCARD";
        assert_eq!(
            run("contact_import_vcf", json!({"data":duplicate})).await["skipped"],
            1
        );
        let id = json!({"id":"1"});
        run(
            "contact_update",
            json!({"id":"1","telegram":"@anna","birthday":"--02-29"}),
        )
        .await;
        assert_eq!(
            run("contact_delete", id.clone()).await,
            json!({"deleted":true})
        );
        assert_eq!(
            run("contact_delete", id.clone()).await,
            json!({"deleted":false})
        );
        assert_eq!(
            run("contact_list", json!({"trashed":true})).await["total"],
            1
        );
        assert_eq!(run("contact_get", id.clone()).await["found"], false);
        assert_eq!(run("contact_export_vcf", json!({})).await["count"], 0);
        assert_eq!(run("contact_restore", id.clone()).await["restored"], true);
        let c = run("contact_get", id).await;
        assert_eq!(c["contact"]["telegram"], "@anna");
        assert_eq!(c["contact"]["emails"][0]["label"], "work");
        drop(rpc);
        fake.await.unwrap();
    }

    async fn start_plugin(config: Config) -> Shim {
        let (plugin_side, kernel_side) = UnixStream::pair().unwrap();
        let plugin_client = VynkorClient::from_stream(plugin_side, None);
        let kernel_client = VynkorClient::from_stream(kernel_side, None);
        tokio::spawn(async move {
            serve(plugin_client, config)
                .await
                .expect("fake kernel session");
        });

        let (tx, rx) = mpsc::channel::<Cmd>(16);
        let published: Published = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn(run_shim(kernel_client, rx, published.clone()));
        Shim { tx, published }
    }

    async fn run_shim(mut kernel: VynkorClient, mut rx: mpsc::Receiver<Cmd>, published: Published) {
        let mut db = FakeDb::default();
        let mut pending: StdHashMap<String, oneshot::Sender<Result<Value, String>>> =
            StdHashMap::new();
        let mut seq: u64 = 0;

        loop {
            let env = tokio::time::timeout(Duration::from_secs(5), kernel.recv())
                .await
                .expect("timed out waiting for plugin registration")
                .expect("plugin stream closed before registration");
            match env.payload {
                Some(envelope::Payload::PluginRegister(_)) => {
                    let _ = kernel
                        .send(
                            "contacts",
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
                            let _ = kernel.send("contacts", Envelope {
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
                            let _ = kernel.send("contacts", Envelope {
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
                            let _ = kernel.send("contacts", Envelope {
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
                            let _ = kernel.send("contacts", env).await;
                        }
                        None => break,
                    }
                }
            }
        }
    }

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

    #[tokio::test]
    async fn create_then_get_roundtrips() {
        let shim = start_plugin(Config::default()).await;

        let created = shim
            .call(
                "contact_create",
                serde_json::json!({"name": "Alice", "email": "alice@example.com", "tags": [" friend "]}),
            )
            .await
            .unwrap();
        assert_eq!(created["id"], "1");
        assert_eq!(created["contact"]["name"], "Alice");
        assert_eq!(created["contact"]["email"], "alice@example.com");
        assert_eq!(created["contact"]["tags"][0], "friend");

        let got = shim
            .call("contact_get", serde_json::json!({"id": "1"}))
            .await
            .unwrap();
        assert_eq!(got["found"], true);
        assert_eq!(got["contact"]["name"], "Alice");

        assert!(
            wait_for_published(&shim, "created", "1").await,
            "changed event missing"
        );
    }

    #[tokio::test]
    async fn create_assigns_monotonic_ids() {
        let shim = start_plugin(Config::default()).await;
        let a = shim
            .call("contact_create", serde_json::json!({"name": "A"}))
            .await
            .unwrap();
        let b = shim
            .call("contact_create", serde_json::json!({"name": "B"}))
            .await
            .unwrap();
        assert_eq!(a["id"], "1");
        assert_eq!(b["id"], "2");
    }

    #[tokio::test]
    async fn list_sorts_filters_paginates() {
        let shim = start_plugin(Config::default()).await;
        for (name, tags) in [
            ("Alice", vec!["work"]),
            ("Bob", vec!["home"]),
            ("Charlie", vec!["work", "urgent"]),
        ] {
            shim.call(
                "contact_create",
                serde_json::json!({"name": name, "tags": tags}),
            )
            .await
            .unwrap();
        }

        let all = shim
            .call("contact_list", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(all["total"], 3);
        let names: Vec<&str> = all["contacts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Charlie", "Bob", "Alice"]);

        let work = shim
            .call("contact_list", serde_json::json!({"tag": "work"}))
            .await
            .unwrap();
        assert_eq!(work["total"], 2);

        let query = shim
            .call("contact_list", serde_json::json!({"query": "ali"}))
            .await
            .unwrap();
        assert_eq!(query["total"], 1);
        assert_eq!(query["contacts"][0]["name"], "Alice");

        let page = shim
            .call("contact_list", serde_json::json!({"limit": 1, "offset": 1}))
            .await
            .unwrap();
        assert_eq!(page["total"], 3);
        assert_eq!(page["contacts"].as_array().unwrap().len(), 1);
        assert_eq!(page["contacts"][0]["name"], "Bob");
    }

    #[tokio::test]
    async fn update_patches_fields() {
        let shim = start_plugin(Config::default()).await;
        let created = shim
            .call(
                "contact_create",
                serde_json::json!({"name": "Dave", "email": "d@x.cc"}),
            )
            .await
            .unwrap();

        let updated = shim
            .call(
                "contact_update",
                serde_json::json!({"id": created["id"], "phone": "+123"}),
            )
            .await
            .unwrap();
        assert_eq!(updated["updated"], true);
        assert_eq!(updated["contact"]["name"], "Dave");
        assert_eq!(updated["contact"]["phone"], "+123");

        let got = shim
            .call("contact_get", serde_json::json!({"id": created["id"]}))
            .await
            .unwrap();
        assert_eq!(got["contact"]["phone"], "+123");

        assert!(
            wait_for_published(&shim, "updated", "1").await,
            "changed event missing"
        );
    }

    #[tokio::test]
    async fn update_missing_is_error() {
        let shim = start_plugin(Config::default()).await;
        let err = shim
            .call(
                "contact_update",
                serde_json::json!({"id": "99", "name": "X"}),
            )
            .await
            .unwrap_err();
        assert!(err.contains("contact not found"), "error was: {err}");
    }

    #[tokio::test]
    async fn delete_is_idempotent() {
        let shim = start_plugin(Config::default()).await;
        let created = shim
            .call("contact_create", serde_json::json!({"name": "Eve"}))
            .await
            .unwrap();
        let id = created["id"].as_str().unwrap().to_string();

        let first = shim
            .call("contact_delete", serde_json::json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(first["deleted"], true);

        let second = shim
            .call("contact_delete", serde_json::json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(second["deleted"], false);

        assert!(
            wait_for_published(&shim, "deleted", "1").await,
            "delete event missing"
        );
    }

    #[tokio::test]
    async fn validation_errors() {
        let shim = start_plugin(Config::default()).await;

        let err = shim
            .call("contact_create", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("name"), "error was: {err}");

        let err = shim
            .call(
                "contact_create",
                serde_json::json!({"name":"Bob","email":"bad"}),
            )
            .await
            .unwrap_err();
        assert!(err.contains("email"), "error was: {err}");

        let err = shim
            .call("contact_list", serde_json::json!({"limit": 0}))
            .await
            .unwrap_err();
        assert!(err.contains("limit"), "error was: {err}");

        let err = shim
            .call("contact_update", serde_json::json!({"id": "1"}))
            .await
            .unwrap_err();
        assert!(err.contains("at least one"), "error was: {err}");
    }

    #[tokio::test]
    async fn unknown_action() {
        let shim = start_plugin(Config::default()).await;
        let err = shim
            .call("contact_frobnicate", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("unknown action"), "error was: {err}");
    }
}

#[cfg(test)]
mod manifest_specs_tests {
    use serde_json::Value;

    // Regression guard: an action that reaches the model with an empty
    // description gets dropped by the agent's embedding filter, and one
    // with no risk label falls through to the agent's name-shaped
    // inference instead of this plugin's own judgement.
    //
    // Reads the shipped plugin.json directly, not action_specs(): that
    // resolves the manifest via current_exe(), which in a dev-build test
    // binary finds nothing and returns an empty list — it cannot tell
    // correct wiring from no wiring at all.
    #[test]
    fn shipped_manifest_documents_and_risk_rates_every_declared_action() {
        let parsed: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let specs = vynkor_plugin_manifest::specs_from_manifest(&parsed);
        assert_eq!(
            specs.len(),
            parsed["actions"].as_array().unwrap().len(),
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
        let unrisked: Vec<&str> = specs
            .iter()
            .filter(|s| s.risk == vynkor_sdk::proto::ActionRisk::Unknown as i32)
            .map(|s| s.name.as_str())
            .collect();
        assert!(
            unrisked.is_empty(),
            "actions missing a risk label: {unrisked:?}"
        );
    }
}
