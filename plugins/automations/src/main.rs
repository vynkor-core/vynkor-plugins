//! `automations` plugin (CAP-01) — a declarative rules engine over the
//! existing primitives: rules are JSON documents in `database`, triggers are
//! kernel event deliveries, dispatch is a kernel-routed action call.
//!
//! Thin by construction: cron-style triggers come from pairing with the
//! `scheduler` plugin (subscribe to `plugin.scheduler.fired` and match on its
//! payload). Served by `vynkor-plugin-runtime`; the engine lives in
//! `automations_plugin::engine`.

use std::sync::Arc;

use async_trait::async_trait;
use automations_plugin::approval::{self, full_name, Approved, BASE};
use automations_plugin::engine::{Engine, DB_TIMEOUT_MS};
use automations_plugin::{request, Kernel};
use serde_json::Value;
use vynkor_plugin_runtime::Registration;
use vynkor_sdk::proto::PluginManifest;
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "automations";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 8] = [
    "rule_set",
    "rule_get",
    "rule_list",
    "rule_delete",
    "rule_enable",
    "rule_history",
    "rule_test",
    "automations_status",
];

/// What the plugin registers with: its own permissions ([`BASE`]: notify is
/// there because without it the most common rule of all, «tell me when ...»,
/// is refused) and `AUTOMATIONS_PLUGIN_GRANTS`. The latter counts only on a
/// kernel without auth; elsewhere the token decides, and the operator adds
/// permissions to it with `extra_permissions` of the drop-in.
fn granted_permissions() -> Vec<String> {
    let mut perms: Vec<String> = BASE.map(String::from).into();
    for p in std::env::var("AUTOMATIONS_PLUGIN_GRANTS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(full_name)
    {
        if !perms.contains(&p) {
            perms.push(p);
        }
    }
    perms
}

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: granted_permissions(),
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

/// Operator-declared event streams that may drive rules (types or
/// patterns such as `plugin.presence.*`). Default-deny.
fn subscribed_event_types() -> Vec<String> {
    std::env::var("AUTOMATIONS_PLUGIN_EVENT_TYPES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

struct RuntimeKernel(vynkor_plugin_runtime::Kernel);

#[async_trait]
impl Kernel for RuntimeKernel {
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String> {
        self.0.call(action, params, timeout_ms).await
    }

    async fn action_permissions(&self) -> Result<Option<approval::Needs>, String> {
        let list = self
            .0
            .command("list_plugins", serde_json::json!({}), DB_TIMEOUT_MS)
            .await?;
        Ok(approval::from_plugins(&list))
    }

    fn publish(&self, kind: &str, payload: &Value) {
        if !self.0.publish(kind, payload) {
            eprintln!("[{PLUGIN_ID}] event dropped: {kind}");
        }
    }
}

struct Handler(Arc<Engine>);

#[async_trait]
impl vynkor_plugin_runtime::Handler for Handler {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        if action == "automations_status" {
            return Ok(serde_json::json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}));
        }
        self.0.handle(request::parse_request(action, params)?).await
    }
}

/// Subscribe, then feed every delivered event to the engine (one task per
/// event, so a slow dispatch never delays the next event).
async fn listen(kernel: vynkor_plugin_runtime::Kernel, engine: Arc<Engine>) {
    let mut events = kernel.events();
    if !engine.subscribed().is_empty() {
        kernel.subscribe(engine.subscribed().to_vec()).await;
    }
    loop {
        match events.recv().await {
            Ok(e) => {
                let engine = engine.clone();
                tokio::spawn(async move {
                    engine.on_event(&e.event_type, &e.payload).await;
                });
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                eprintln!("[{PLUGIN_ID}] fell behind: {n} event(s) skipped");
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

async fn serve(client: VynkorClient) -> Result<(), VynkorError> {
    let subscribed = subscribed_event_types();
    let reg = Registration {
        plugin_id: PLUGIN_ID,
        version: PLUGIN_VERSION,
        manifest: manifest(),
    };
    let served = vynkor_plugin_runtime::serve(client, reg, |kernel| {
        println!(
            "[{PLUGIN_ID}] registered; event types {subscribed:?}; permissions {:?}",
            granted_permissions()
        );
        let approved = std::env::var("AUTOMATIONS_PLUGIN_APPROVED").unwrap_or_default();
        let engine = Arc::new(
            Engine::new(Arc::new(RuntimeKernel(kernel.clone())), subscribed)
                .with_approved(Approved::parse(&approved)),
        );
        tokio::spawn(listen(kernel, engine.clone()));
        Arc::new(Handler(engine))
    })
    .await?;
    println!("[{PLUGIN_ID}] shutting down");
    served.exit()
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let client = VynkorClient::connect_from_env().await?;
    serve(client).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vynkor_plugin_runtime::testing;
    use vynkor_sdk::proto::{envelope, Envelope, Event};

    #[test]
    fn grants_extend_the_manifest() {
        std::env::set_var(
            "AUTOMATIONS_PLUGIN_GRANTS",
            "network, PERMISSION_HOME,network",
        );
        assert_eq!(
            granted_permissions(),
            [
                "PERMISSION_STORAGE",
                "PERMISSION_EVENT_PUBLISH",
                "PERMISSION_NOTIFY",
                "PERMISSION_NETWORK",
                "PERMISSION_HOME"
            ]
        );
        std::env::remove_var("AUTOMATIONS_PLUGIN_GRANTS");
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
        // the kernel mints the token from this list, so what only the code
        // declares is not granted
        assert_eq!(
            shipped["permissions"],
            json!([
                "PERMISSION_STORAGE",
                "PERMISSION_EVENT_PUBLISH",
                "PERMISSION_NOTIFY"
            ])
        );
        let specs = vynkor_plugin_manifest::specs_from_manifest(&shipped);
        assert_eq!(specs.len(), ACTIONS.len());
        assert!(specs.iter().all(|s| !s.description.is_empty()
            && s.risk != vynkor_sdk::proto::ActionRisk::Unknown as i32));
    }

    /// Over the wire: a rule is stored through `database`, a delivered event
    /// fires it, and the dispatch goes back through the kernel.
    #[tokio::test]
    async fn e2e_event_fires_a_rule() {
        std::env::set_var("AUTOMATIONS_PLUGIN_EVENT_TYPES", "plugin.presence.*");
        let (plugin, mut kernel) = testing::pair();
        tokio::spawn(serve(plugin));
        kernel.accept_registration().await;
        let db = std::sync::Mutex::new(serde_json::Map::new());
        let answer = |req: &vynkor_sdk::proto::ActionRequest| {
            let p: Value = serde_json::from_slice(&req.params_json).unwrap();
            let mut db = db.lock().unwrap();
            Some(Ok(match req.action.as_str() {
                "db_keys" => json!({"keys": db.keys().cloned().collect::<Vec<_>>()}),
                "db_batch_get" => json!({"values": db.clone()}),
                "db_incr" => json!({"value": 1}),
                "db_set" => {
                    db.insert(p["key"].as_str().unwrap().into(), p["value"].clone());
                    json!({"ok": true})
                }
                "notify_send" => json!({"sent": true}),
                other => panic!("unexpected {other}"),
            }))
        };
        let r = kernel
            .call(
                "rule_set",
                json!({"trigger": {"event_type": "plugin.presence.arrived"},
                       "action": {"target_action": "notify_send",
                                  "params_json": {"message": "{{/person}} home"}}}),
                answer,
            )
            .await
            .unwrap();
        assert_eq!(r["id"], "1");
        kernel
            .send(Envelope {
                payload: Some(envelope::Payload::Event(Event {
                    event_id: "e1".into(),
                    event_type: "plugin.presence.arrived".into(),
                    payload_json: br#"{"person":"Ann"}"#.to_vec(),
                    retry_count: 0,
                    cursor: String::new(),
                })),
                ..Default::default()
            })
            .await;
        // The dispatch arrives as an ActionRequest; answer it.
        let mut seen = None;
        for _ in 0..20 {
            let env = kernel.next().await;
            match env.payload {
                Some(envelope::Payload::KernelCommand(c)) => {
                    kernel.answer_command(c.command_id, json!([])).await;
                }
                Some(envelope::Payload::ActionRequest(req)) if req.action == "notify_send" => {
                    seen = Some(serde_json::from_slice::<Value>(&req.params_json).unwrap());
                    kernel
                        .send(vynkor_plugin_runtime::response(
                            req.action_id,
                            Ok(json!({"sent": true})),
                        ))
                        .await;
                    break;
                }
                Some(envelope::Payload::ActionRequest(req)) => {
                    kernel
                        .send(vynkor_plugin_runtime::response(
                            req.action_id,
                            Ok(json!({"ok": true})),
                        ))
                        .await;
                }
                _ => {}
            }
        }
        assert_eq!(seen, Some(json!({"message": "Ann home"})));
    }
}
