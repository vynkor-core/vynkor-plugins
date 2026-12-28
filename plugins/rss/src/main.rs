use rss_plugin::{handle_action, Config, Rpc, RpcCall};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use vynkor_sdk::proto::{
    envelope, ActionRequest, ActionResponse, ActionStatus, Envelope, PluginManifest, Pong,
};
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "rss";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 10] = [
    "rss_add",
    "rss_remove",
    "rss_list",
    "rss_fetch",
    "rss_fetch_all",
    "rss_articles",
    "rss_mark_read",
    "rss_status",
    "rss_import_opml",
    "rss_export_opml",
];

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: vec!["PERMISSION_STORAGE".into(), "PERMISSION_NETWORK".into()],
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

async fn serve(mut client: VynkorClient, config: Config) -> Result<(), VynkorError> {
    let jwt = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    let ack = client
        .register_full(PLUGIN_ID, PLUGIN_VERSION, manifest(), &jwt)
        .await?;
    if !ack.accepted {
        return Err(VynkorError::PermissionDenied(format!(
            "rejected: {}",
            ack.reject_reason
        )));
    }
    println!("[{PLUGIN_ID}] registered");
    let start = std::time::Instant::now();
    let config = Arc::new(config);
    let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
    let (rpc_tx, mut rpc_rx) = mpsc::channel::<RpcCall>(64);
    let mut rpc = Rpc::new(rpc_tx);
    let (events, mut notifications) = mpsc::channel::<Value>(64);
    rpc.events = Some(events);
    let background = tokio::spawn(rss_plugin::background(rpc.clone(), config.clone()));
    let mut pending: HashMap<String, (String, oneshot::Sender<Result<Value, String>>)> =
        HashMap::new();
    let mut seq: u64 = 0;
    loop {
        tokio::select! {
            env = client.recv() => {
                let env = match env { Ok(e)=>e, Err(_)=>break };
                match env.payload {
                    Some(envelope::Payload::Ping(p)) => { let pong = Envelope { payload: Some(envelope::Payload::Pong(Pong { original_timestamp: p.timestamp, server_timestamp: unix_millis() })), ..Default::default() }; let _ = client.send("kernel", pong).await; }
                    Some(envelope::Payload::PluginShutdown(_)) => break,
                    Some(envelope::Payload::Event(e)) => { let _ = client.ack_event(&e.event_id).await; }
                    Some(envelope::Payload::EventPublishAck(_)) => {}
                    Some(envelope::Payload::ActionRequest(req)) => {
                        let rpc = rpc.clone(); let out = out_tx.clone(); let cfg = Arc::clone(&config);
                        tokio::spawn(async move {
                            match handle_action(rpc, &cfg, &req.action, &req.params_json, start).await {
                                Ok(res) => { let _ = out.send(action_response(req.action_id, ActionStatus::ActionOk, res.data, String::new())).await; if let Some((t,p)) = res.event { let _ = out.send(Envelope { payload: Some(envelope::Payload::EventPublish(vynkor_sdk::proto::EventPublish { event_type: t, payload_json: p.to_string().into_bytes() })), ..Default::default() }).await; } }
                                Err(e) => { let _ = out.send(action_response(req.action_id, ActionStatus::ActionError, Vec::new(), e)).await; }
                            }
                        });
                    }
                    Some(envelope::Payload::ActionResponse(resp)) => {
                        if let Some((action, reply)) = pending.remove(&resp.action_id) {
                            let result = if resp.status==ActionStatus::ActionOk as i32 { serde_json::from_slice::<Value>(&resp.data_json).map_err(|e| format!("malformed: {e}")) } else { Err(format!("{action} failed: {}", resp.error)) };
                            let _ = reply.send(result);
                        }
                    }
                    _ => {}
                }
            }
            Some(payload) = notifications.recv() => {
                let event = vynkor_sdk::proto::EventPublish {
                    event_type: "plugin.rss.new_articles".into(),
                    payload_json: payload.to_string().into_bytes(),
                };
                let _ = client.send("kernel", Envelope {
                    payload: Some(envelope::Payload::EventPublish(event)),
                    ..Default::default()
                }).await;
            }
            Some(env) = out_rx.recv() => { let _ = client.send("kernel", env).await; }
            Some(call) = rpc_rx.recv() => {
                seq+=1; let action_id = format!("rpc-{seq}"); pending.insert(action_id.clone(), (call.action.clone(), call.reply));
                let env = Envelope { payload: Some(envelope::Payload::ActionRequest(ActionRequest { action_id, action: call.action, params_json: call.params_json, timeout_ms: call.timeout_ms, streaming: false, ..Default::default() })), ..Default::default() };
                let _ = client.send("kernel", env).await;
            }
        }
    }
    background.abort();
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

    use vynkor_sdk::proto::{
        ActionResponse as ProtoActionResponse, EventPublishAck, EventPublishStatus,
        PluginRegisterAck,
    };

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
                    let d = params.get("delta").and_then(Value::as_i64).unwrap_or(1);
                    let cur = self.kv.get(&k).and_then(Value::as_i64).unwrap_or(0);
                    let nxt = cur + d;
                    self.kv.insert(k, serde_json::json!(nxt));
                    Ok(serde_json::json!({"ok":true,"value":nxt}))
                }
                "db_set" => {
                    let k = key(&params);
                    self.kv
                        .insert(k, params.get("value").cloned().unwrap_or(Value::Null));
                    Ok(serde_json::json!({"ok":true}))
                }
                "db_get" => {
                    let k = key(&params);
                    match self.kv.get(&k) {
                        Some(v) => Ok(serde_json::json!({"found":true,"value":v})),
                        None => Ok(serde_json::json!({"found":false,"value":null})),
                    }
                }
                "db_keys" => {
                    let prefix = params.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let keys: Vec<&String> =
                        self.kv.keys().filter(|k| k.starts_with(prefix)).collect();
                    Ok(serde_json::json!({"keys":keys}))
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
                    Ok(serde_json::json!({"values":values}))
                }
                "db_delete" => {
                    let k = key(&params);
                    Ok(serde_json::json!({"deleted":self.kv.remove(&k).is_some()}))
                }
                "http_request" => Ok(
                    serde_json::json!({"status":200,"body": r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Test</title><item><title>Hello</title><link>https://example.com/1</link><pubDate>Mon, 01 Jan 2024 00:00:00 +0000</pubDate></item></channel></rss>"#, "body_encoding":"utf8"}),
                ),
                other => Err(format!("unknown {other}")),
            }
        }
    }
    #[tokio::test]
    async fn a_dead_feed_does_not_stop_the_others() {
        let (tx, mut rx) = mpsc::channel::<RpcCall>(16);
        let rpc = Rpc::new(tx);
        tokio::spawn(async move {
            let mut db = FakeDb::default();
            while let Some(call) = rx.recv().await {
                let p: Value = serde_json::from_slice(&call.params_json).unwrap();
                let dead = p["url"].as_str().is_some_and(|u| u.contains("dead"));
                let result = if dead {
                    Ok(serde_json::json!({"status":503,"body":""}))
                } else {
                    db.handle(&call.action, p)
                };
                call.reply.send(result).unwrap();
            }
        });
        let run = |action: &'static str, params: Value| {
            let rpc = rpc.clone();
            async move {
                let p = params.to_string();
                let start = std::time::Instant::now();
                let r = handle_action(rpc, &Config::default(), action, p.as_bytes(), start).await;
                serde_json::from_slice::<Value>(&r.unwrap().data).unwrap()
            }
        };
        let opml = "<opml><body><outline xmlUrl='https://dead/'/><outline xmlUrl='https://live/'/></body></opml>";
        run("rss_import_opml", serde_json::json!({"data": opml})).await;
        let done = run("rss_fetch_all", serde_json::json!({})).await;
        assert_eq!((&done["new"], &done["feeds"]), (&1.into(), &2.into()));
        assert_eq!(done["failed"].as_array().unwrap().len(), 1);
        assert_eq!(done["failed"][0]["id"], "1");
    }
    #[tokio::test]
    async fn import_refresh_and_prune() {
        let (tx, mut rx) = mpsc::channel::<RpcCall>(16);
        let mut rpc = Rpc::new(tx);
        let (events, mut notifications) = mpsc::channel(8);
        rpc.events = Some(events);
        let worker = tokio::spawn(async move {
            let mut db = FakeDb::default();
            let mut calls = 0;
            while let Some(call) = rx.recv().await {
                let p: Value = serde_json::from_slice(&call.params_json).unwrap();
                let result = if call.action == "http_request" {
                    calls += 1;
                    if calls > 1 {
                        assert_eq!(p["headers"]["If-None-Match"], "v1");
                        assert_eq!(p["headers"]["If-Modified-Since"], "date");
                    }
                    Ok(match calls {
                        2 => serde_json::json!({"status":503,"body":"private"}),
                        3 => serde_json::json!({"status":304}),
                        _ => {
                            let extra = if calls > 3 {
                                "<item><link>third</link></item>"
                            } else {
                                ""
                            };
                            serde_json::json!({"status":200,"headers":{"ETag":"v1","last-modified":"date"},"body":format!("<rss version='2.0'><channel><title>News</title><link>https://site.test/</link>{extra}<item><link>first</link></item><item><link>second</link></item></channel></rss>")})
                        }
                    })
                } else {
                    db.handle(&call.action, p)
                };
                call.reply.send(result).unwrap();
            }
            calls
        });
        let cfg = Config {
            keep: Some(2),
            ..Default::default()
        };
        let start = std::time::Instant::now();
        macro_rules! invoke {
            ($name:expr,$p:expr) => {{
                let r = handle_action(
                    rpc.clone(),
                    &cfg,
                    $name,
                    &serde_json::to_vec(&$p).unwrap(),
                    start,
                )
                .await
                .unwrap();
                serde_json::from_slice::<Value>(&r.data).unwrap()
            }};
        }
        use serde_json::json;
        let data="<opml><body><outline text='Tech'><outline xmlUrl='https://x'/><outline xmlUrl='https://x/'/></outline></body></opml>";
        assert_eq!(
            invoke!("rss_import_opml", json!({"data":data})),
            json!({"imported":1,"skipped":1})
        );
        assert_eq!(
            invoke!("rss_import_opml", json!({"data":data}))["imported"],
            0
        );
        assert!(invoke!("rss_export_opml", json!({}))["data"]
            .as_str()
            .unwrap()
            .contains("Tech"));
        let id = json!({"id":"1"});
        assert_eq!(invoke!("rss_fetch", id)["new"], 2);
        assert!(notifications.try_recv().is_err());
        invoke!("rss_mark_read", id);
        let err = handle_action(rpc.clone(), &cfg, "rss_fetch", br#"{"id":"1"}"#, start)
            .await
            .unwrap_err();
        assert!(err.starts_with("ERR_RSS_HTTP") && !err.contains("private"));
        let listed = invoke!("rss_list", json!({}));
        assert_eq!(listed["feeds"][0]["last_error"], err);
        assert_eq!(listed["feeds"][0]["unread_count"], 1);
        assert_eq!(invoke!("rss_fetch", id)["new"], 0);
        assert!(invoke!("rss_list", json!({}))["feeds"][0]["last_error"].is_null());
        assert_eq!(invoke!("rss_fetch", id)["new"], 1);
        assert_eq!(
            notifications.try_recv().unwrap(),
            json!({"feed_id":"1","title":"News","count":1})
        );
        assert_eq!(invoke!("rss_fetch", id)["new"], 0);
        let articles = invoke!("rss_articles", json!({"tag":"Tech","since_ms":0}));
        assert_eq!(articles["total"], 2);
        assert!(articles["articles"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["read"] == false));
        assert_eq!(invoke!("rss_articles", json!({"tag":"Other"}))["total"], 0);
        assert_eq!(
            invoke!("rss_articles", json!({"since_ms":i64::MAX}))["total"],
            0
        );
        drop(rpc);
        assert_eq!(worker.await.unwrap(), 5);
    }
    #[tokio::test]
    async fn every_article_is_kept_unless_a_limit_is_set() {
        use serde_json::json;
        let (tx, mut rx) = mpsc::channel::<RpcCall>(16);
        let rpc = Rpc::new(tx);
        // the articles the site shows now, and what the plugin asked the database
        let shown = Arc::new(std::sync::Mutex::new(0..0));
        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (site, log) = (shown.clone(), asked.clone());
        tokio::spawn(async move {
            let mut db = FakeDb::default();
            while let Some(call) = rx.recv().await {
                let p: Value = serde_json::from_slice(&call.params_json).unwrap();
                log.lock()
                    .unwrap()
                    .push(format!("{} {}", call.action, p["prefix"]));
                let result = if call.action == "http_request" {
                    let items: String = site
                        .lock()
                        .unwrap()
                        .clone()
                        .map(|n| format!("<item><link>https://x/{n}</link></item>"))
                        .collect();
                    Ok(
                        json!({"status":200,"body":format!("<rss version='2.0'><channel><title>N</title>{items}</channel></rss>")}),
                    )
                } else if call.action == "test_dump" {
                    Ok(json!(db.kv.keys().collect::<Vec<_>>()))
                } else {
                    db.handle(&call.action, p)
                };
                call.reply.send(result).unwrap();
            }
        });
        let all = Config::default();
        assert_eq!(all.keep, None);
        let two = Config {
            keep: Some(2),
            ..Default::default()
        };
        let run = |cfg: &Config, action: &'static str, params: Value| {
            let (rpc, cfg) = (rpc.clone(), cfg.clone());
            async move {
                let p = params.to_string();
                let start = std::time::Instant::now();
                let r = handle_action(rpc, &cfg, action, p.as_bytes(), start).await;
                serde_json::from_slice::<Value>(&r.unwrap().data).unwrap()
            }
        };
        let id = json!({"id":"1"});
        *shown.lock().unwrap() = 0..600;
        run(&all, "rss_add", json!({"url":"https://x/feed"})).await;
        *shown.lock().unwrap() = 590..1200;
        assert_eq!(run(&all, "rss_fetch", id.clone()).await["new"], 600);
        assert_eq!(
            run(&all, "rss_articles", json!({"limit":1})).await["total"],
            1200
        );

        // a check does not read the archive, and an old article that comes
        // back to the feed is not new
        asked.lock().unwrap().clear();
        *shown.lock().unwrap() = 3..6;
        assert_eq!(run(&all, "rss_fetch", id.clone()).await["new"], 0);
        let calls = asked.lock().unwrap().join("\n");
        assert!(!calls.contains("article:"), "{calls}");

        // a limit prunes, and taking it away again loses and repeats nothing
        *shown.lock().unwrap() = 1200..1203;
        run(&two, "rss_fetch", id.clone()).await;
        let total = |v: Value| v["total"].as_u64().unwrap();
        assert_eq!(total(run(&two, "rss_articles", json!({})).await), 2);
        assert_eq!(run(&all, "rss_fetch", id.clone()).await["new"], 0);
        *shown.lock().unwrap() = 1200..1210;
        assert_eq!(run(&all, "rss_fetch", id.clone()).await["new"], 7);
        assert_eq!(total(run(&all, "rss_articles", json!({})).await), 9);

        run(&all, "rss_remove", id).await;
        let left = rpc.call("test_dump", json!({}), 1000).await.unwrap();
        let left = left.to_string();
        assert!(
            !left.contains("seen:") && !left.contains("article:"),
            "{left}"
        );
    }
    #[tokio::test]
    async fn import_is_checked_even_when_periodic_refresh_is_off() {
        use serde_json::json;
        let (tx, mut rx) = mpsc::channel::<RpcCall>(16);
        let rpc = Rpc::new(tx);
        let (done, mut checked) = mpsc::channel(1);
        let worker = tokio::spawn(async move {
            let mut db = FakeDb::default();
            while let Some(call) = rx.recv().await {
                let params: Value = serde_json::from_slice(&call.params_json).unwrap();
                let result = db.handle(&call.action, params.clone());
                let _ = call.reply.send(result);
                if call.action == "db_set" && params["value"]["last_fetch_ms"].is_number() {
                    done.send(params["value"].clone()).await.unwrap();
                }
            }
        });
        let cfg = Arc::new(Config {
            refresh_minutes: 0,
            ..Default::default()
        });
        let task = tokio::spawn(rss_plugin::background(rpc.clone(), cfg.clone()));
        handle_action(
            rpc,
            &cfg,
            "rss_import_opml",
            &serde_json::to_vec(
                &json!({"data":"<opml><body><outline xmlUrl='https://x'/></body></opml>"}),
            )
            .unwrap(),
            std::time::Instant::now(),
        )
        .await
        .unwrap();
        let feed = tokio::time::timeout(Duration::from_secs(2), checked.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(feed["pending"], false);
        assert_eq!(feed["title"], "Test");
        task.abort();
        worker.await.unwrap();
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
    }
    impl Shim {
        async fn call(&self, action: &str, params: Value) -> Result<Value, String> {
            let (tx, rx) = oneshot::channel();
            self.tx
                .send(Cmd::Call {
                    action: action.into(),
                    params,
                    reply: tx,
                })
                .await
                .expect("shim died");
            tokio::time::timeout(Duration::from_secs(5), rx)
                .await
                .expect("timeout")
                .expect("dropped")
        }
    }
    async fn start_plugin(cfg: Config) -> Shim {
        let (ps, ks) = UnixStream::pair().unwrap();
        let pc = VynkorClient::from_stream(ps, None);
        let kc = VynkorClient::from_stream(ks, None);
        tokio::spawn(async move {
            serve(pc, cfg).await.expect("rss test server");
        });
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(run_shim(kc, rx));
        Shim { tx }
    }
    async fn run_shim(mut kernel: VynkorClient, mut rx: mpsc::Receiver<Cmd>) {
        let mut db = FakeDb::default();
        let mut pending: StdHashMap<String, oneshot::Sender<Result<Value, String>>> =
            StdHashMap::new();
        let mut seq: u64 = 0;
        loop {
            let env = tokio::time::timeout(Duration::from_secs(5), kernel.recv())
                .await
                .expect("timeout")
                .expect("closed");
            if let Some(envelope::Payload::PluginRegister(_)) = env.payload {
                let _ = kernel
                    .send(
                        "rss",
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
        }
        loop {
            tokio::select! {
                env = kernel.recv() => {
                    let env=match env {Ok(e)=>e, Err(_)=>break};
                    match env.payload {
                        Some(envelope::Payload::ActionRequest(req)) => {
                            let params: Value=serde_json::from_slice(&req.params_json).unwrap_or(Value::Null);
                            let resp=match db.handle(&req.action, params) {
                                Ok(v)=>ProtoActionResponse { action_id: req.action_id, status: ActionStatus::ActionOk as i32, data_json: serde_json::to_vec(&v).unwrap(), error: String::new() },
                                Err(e)=>ProtoActionResponse { action_id: req.action_id, status: ActionStatus::ActionError as i32, data_json: Vec::new(), error: e },
                            };
                            let _=kernel.send("rss", Envelope { payload: Some(envelope::Payload::ActionResponse(resp)), ..Default::default() }).await;
                        }
                        Some(envelope::Payload::ActionResponse(r)) => { if let Some(tx)=pending.remove(&r.action_id) { let res=if r.status==ActionStatus::ActionOk as i32 { serde_json::from_slice(&r.data_json).map_err(|e| e.to_string()) } else { Err(r.error) }; let _=tx.send(res); } }
                        Some(envelope::Payload::EventPublish(ev)) => { let _=kernel.send("rss", Envelope { payload: Some(envelope::Payload::EventPublishAck(EventPublishAck { event_id: format!("ev-{seq}"), status: EventPublishStatus::EventPublishOk as i32, error: String::new() })), ..Default::default() }).await; seq+=1; let _=ev; }
                        Some(envelope::Payload::Ping(p)) => { let _=kernel.send("rss", Envelope { payload: Some(envelope::Payload::Pong(Pong { original_timestamp: p.timestamp, server_timestamp: unix_millis() })), ..Default::default() }).await; }
                        _=>{}
                    }
                }
                cmd = rx.recv() => {
                    match cmd {
                        Some(Cmd::Call { action, params, reply }) => { seq+=1; let id=format!("t-{seq}"); pending.insert(id.clone(), reply); let env=Envelope { payload: Some(envelope::Payload::ActionRequest(ActionRequest { action_id: id, action, params_json: serde_json::to_vec(&params).unwrap(), timeout_ms:0, streaming:false, ..Default::default() })), ..Default::default() }; let _=kernel.send("rss", env).await; }
                        None=>break,
                    }
                }
            }
        }
    }
    fn test_cfg() -> Config {
        Config {
            db_timeout_ms: 5000,
            fetch_timeout_ms: 5000,
            ..Default::default()
        }
    }
    #[tokio::test]
    async fn add_list_remove() {
        let shim = start_plugin(test_cfg()).await;
        let added = shim
            .call(
                "rss_add",
                serde_json::json!({"url":"https://example.com/feed.xml"}),
            )
            .await
            .unwrap();
        assert_eq!(added["feed"]["url"], "https://example.com/feed.xml");
        let list = shim.call("rss_list", serde_json::json!({})).await.unwrap();
        assert_eq!(list["feeds"].as_array().unwrap().len(), 1);
        let id = added["id"].as_str().unwrap();
        let rem = shim
            .call("rss_remove", serde_json::json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(rem["removed"], true);
    }
    #[tokio::test]
    async fn fetch_and_articles() {
        let shim = start_plugin(test_cfg()).await;
        let added = shim
            .call(
                "rss_add",
                serde_json::json!({"url":"https://example.com/feed.xml"}),
            )
            .await
            .unwrap();
        let id = added["id"].as_str().unwrap();
        let res = shim
            .call("rss_fetch", serde_json::json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(res["fetched"], 1);
        assert_eq!(res["new"], 0, "rss_add has stored it already");
        let arts = shim
            .call("rss_articles", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(arts["total"], 1);
        assert_eq!(arts["articles"][0]["title"], "Hello");
        // second fetch should not duplicate
        let res2 = shim
            .call("rss_fetch", serde_json::json!({"id": id}))
            .await
            .unwrap();
        assert_eq!(res2["new"], 0);
    }
    #[tokio::test]
    async fn articles_query_and_mark_read() {
        let shim = start_plugin(test_cfg()).await;
        let added = shim
            .call(
                "rss_add",
                serde_json::json!({"url":"https://example.com/feed.xml"}),
            )
            .await
            .unwrap();
        let id = added["id"].as_str().unwrap();
        shim.call("rss_fetch", serde_json::json!({"id": id}))
            .await
            .unwrap();
        let arts = shim
            .call("rss_articles", serde_json::json!({"query":"Hello"}))
            .await
            .unwrap();
        assert_eq!(arts["total"], 1);
        let aid = arts["articles"][0]["id"].as_str().unwrap();
        let upd = shim
            .call(
                "rss_mark_read",
                serde_json::json!({"id": aid, "read": true}),
            )
            .await
            .unwrap();
        assert_eq!(upd["updated"], true);
        let unread = shim
            .call("rss_articles", serde_json::json!({"unread_only": true}))
            .await
            .unwrap();
        assert_eq!(unread["total"], 0);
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
