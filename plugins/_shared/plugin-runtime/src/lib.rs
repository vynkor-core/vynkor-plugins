//! Shared serve loop for plugins that need more than the SDK's `Plugin`
//! trait gives: actions handled concurrently, calls to other plugins from
//! inside an action or a background task, and events published or received
//! at any time.
//!
//! The loop owns the `VynkorClient` (one reader, one writer). Everything
//! else talks to it through a cloneable [`Kernel`] handle:
//!
//! ```ignore
//! let reg = Registration { plugin_id: "x", version: "0.1.0", manifest: manifest() };
//! let client = VynkorClient::connect_from_env().await?;
//! vynkor_plugin_runtime::serve(client, reg, |kernel| {
//!     tokio::spawn(background(kernel.clone()));
//!     Arc::new(MyHandler::new(kernel))
//! })
//! .await?
//! .exit()
//! ```
//!
//! Pings are answered, events are acknowledged, and `ActionResponse`s for
//! calls made through [`Kernel::call`] are routed back by `action_id`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot};
use vynkor_sdk::proto::{
    envelope, ActionRequest, ActionResponse, ActionStatus, CommandStatus, Envelope, EventPublish,
    KernelCommand, KernelCommandAck, PluginManifest, Pong, Subscribe,
};
use vynkor_sdk::{VynkorClient, VynkorError};

pub mod testing;

/// What a plugin registers as.
pub struct Registration {
    pub plugin_id: &'static str,
    pub version: &'static str,
    pub manifest: PluginManifest,
}

/// Handles the plugin's own actions. Each request runs in its own task, so
/// a slow action never blocks pings or other actions.
#[async_trait]
pub trait Handler: Send + Sync + 'static {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String>;
}

/// An event delivered by the kernel to this plugin.
#[derive(Debug, Clone)]
pub struct Event {
    /// Full type as delivered, e.g. `plugin.mqtt.message`.
    pub event_type: String,
    /// Parsed payload; `Null` when it was not JSON.
    pub payload: Value,
}

enum Out {
    Call {
        action: String,
        params: Value,
        timeout_ms: u32,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Command {
        command: String,
        params: Value,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    Envelope(Box<Envelope>),
}

/// Cloneable handle to the serve loop.
#[derive(Clone)]
pub struct Kernel {
    out: mpsc::Sender<Out>,
    events: broadcast::Sender<Arc<Event>>,
}

const OUT_QUEUE: usize = 256;
const EVENT_QUEUE: usize = 256;

impl Kernel {
    /// Calls another plugin's action through the kernel and waits for the
    /// reply. Errors are plain strings ready to pass on to the caller.
    pub async fn call(
        &self,
        action: &str,
        params: Value,
        timeout_ms: u32,
    ) -> Result<Value, String> {
        let (reply, rx) = oneshot::channel();
        self.out
            .send(Out::Call {
                action: action.into(),
                params,
                timeout_ms,
                reply,
            })
            .await
            .map_err(|_| format!("{action}: plugin shutting down"))?;
        // The kernel enforces timeout_ms itself; the margin covers its reply.
        match tokio::time::timeout(Duration::from_millis(u64::from(timeout_ms) + 2_000), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(format!("{action}: plugin shutting down")),
            Err(_) => Err(format!("{action} timed out after {timeout_ms} ms")),
        }
    }

    /// Asks the kernel itself (`list_plugins`, `get_manifest`).
    pub async fn command(
        &self,
        command: &str,
        params: Value,
        timeout_ms: u32,
    ) -> Result<Value, String> {
        let (reply, rx) = oneshot::channel();
        self.out
            .send(Out::Command {
                command: command.into(),
                params,
                reply,
            })
            .await
            .map_err(|_| format!("{command}: plugin shutting down"))?;
        match tokio::time::timeout(Duration::from_millis(timeout_ms.into()), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(format!("{command}: plugin shutting down")),
            Err(_) => Err(format!("{command} timed out after {timeout_ms} ms")),
        }
    }

    /// Publishes an event (fire-and-forget; the kernel namespaces it as
    /// `plugin.<id>.<event_type>`). Returns false when the outbound queue
    /// is full or the loop has stopped — the event is dropped, never
    /// awaited, so a burst cannot stall the caller.
    pub fn publish(&self, event_type: &str, payload: &Value) -> bool {
        let env = Envelope {
            payload: Some(envelope::Payload::EventPublish(EventPublish {
                event_type: event_type.into(),
                payload_json: payload.to_string().into_bytes(),
            })),
            ..Default::default()
        };
        self.out.try_send(Out::Envelope(Box::new(env))).is_ok()
    }

    /// Asks the kernel to deliver these event types to this plugin
    /// (exact types, or `"*"`). Receive them with [`Kernel::events`].
    pub async fn subscribe(&self, event_types: Vec<String>) -> bool {
        let env = Envelope {
            payload: Some(envelope::Payload::Subscribe(Subscribe {
                event_types,
                since: String::new(),
            })),
            ..Default::default()
        };
        self.out.send(Out::Envelope(Box::new(env))).await.is_ok()
    }

    /// Every event delivered to this plugin from now on. A receiver that
    /// falls more than 256 events behind skips the oldest.
    pub fn events(&self) -> broadcast::Receiver<Arc<Event>> {
        self.events.subscribe()
    }
}

/// Parses action params; empty or whitespace-only input is `{}`.
pub fn parse_params(bytes: &[u8]) -> Result<Value, String> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON params: {e}"))
}

/// Builds the `ActionResponse` envelope for a handler result.
pub fn response(action_id: String, result: Result<Value, String>) -> Envelope {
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

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn reply_result(action: &str, resp: &ActionResponse) -> Result<Value, String> {
    if resp.status == ActionStatus::ActionOk as i32 {
        if resp.data_json.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&resp.data_json)
            .map_err(|e| format!("{action}: malformed reply: {e}"))
    } else if resp.error.is_empty() {
        Err(format!("{action} failed (status {})", resp.status))
    } else {
        Err(format!("{action} failed: {}", resp.error))
    }
}

/// How [`serve`] ended. Flush state through `handler`, then return
/// [`Served::exit`] from `main`.
pub struct Served<H> {
    pub handler: Arc<H>,
    /// `None` after a `PluginShutdown`; the read error when the connection
    /// dropped without one.
    pub disconnected: Option<VynkorError>,
}

impl<H> Served<H> {
    /// `Ok` only for a requested shutdown. A dropped connection is an
    /// error so the process exits non-zero and the supervisor restarts it
    /// (a clean exit 0 reads as a deliberate stop and stays dead).
    pub fn exit(self) -> Result<(), VynkorError> {
        match self.disconnected {
            None => Ok(()),
            Some(e) => Err(e),
        }
    }
}

fn command_result(ack: &KernelCommandAck) -> Result<Value, String> {
    if ack.status != CommandStatus::CommandOk as i32 {
        return Err(if ack.error.is_empty() {
            format!("the kernel refused (status {})", ack.status)
        } else {
            ack.error.clone()
        });
    }
    serde_json::from_slice(&ack.data_json).map_err(|e| format!("unreadable kernel answer: {e}"))
}

/// Registers, builds the handler with `setup` (which may spawn background
/// tasks holding the [`Kernel`]), then serves until the kernel shuts the
/// plugin down or the connection drops.
pub async fn serve<H, F>(
    mut client: VynkorClient,
    reg: Registration,
    setup: F,
) -> Result<Served<H>, VynkorError>
where
    H: Handler,
    F: FnOnce(Kernel) -> Arc<H>,
{
    let jwt_token = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    let ack = client
        .register_full(reg.plugin_id, reg.version, reg.manifest, &jwt_token)
        .await?;
    if !ack.accepted {
        return Err(VynkorError::PermissionDenied(format!(
            "registration rejected: {}",
            ack.reject_reason
        )));
    }

    let (out_tx, mut out_rx) = mpsc::channel::<Out>(OUT_QUEUE);
    let (events_tx, _) = broadcast::channel(EVENT_QUEUE);
    let kernel = Kernel {
        out: out_tx.clone(),
        events: events_tx.clone(),
    };
    let handler = setup(kernel);

    let mut pending: HashMap<String, (String, oneshot::Sender<Result<Value, String>>)> =
        HashMap::new();
    let mut commands: HashMap<String, oneshot::Sender<Result<Value, String>>> = HashMap::new();
    let mut seq: u64 = 0;
    let disconnected = loop {
        tokio::select! {
            env = client.recv() => {
                let env = match env {
                    Ok(env) => env,
                    Err(e) => break Some(e),
                };
                match env.payload {
                    Some(envelope::Payload::Ping(p)) => {
                        let pong = Envelope {
                            payload: Some(envelope::Payload::Pong(Pong {
                                original_timestamp: p.timestamp,
                                server_timestamp: unix_millis(),
                            })),
                            ..Default::default()
                        };
                        let _ = client.send("kernel", pong).await;
                    }
                    Some(envelope::Payload::PluginShutdown(_)) => break None,
                    Some(envelope::Payload::Event(e)) => {
                        let _ = client.ack_event(&e.event_id).await;
                        let payload = serde_json::from_slice(&e.payload_json).unwrap_or(Value::Null);
                        // No receivers is fine: nobody is waiting for events.
                        let _ = events_tx.send(Arc::new(Event { event_type: e.event_type, payload }));
                    }
                    Some(envelope::Payload::ActionRequest(req)) => {
                        let handler = handler.clone();
                        let out = out_tx.clone();
                        tokio::spawn(async move {
                            let r = handler.handle(&req.action, &req.params_json).await;
                            let _ = out.send(Out::Envelope(Box::new(response(req.action_id, r)))).await;
                        });
                    }
                    Some(envelope::Payload::ActionResponse(resp)) => {
                        if let Some((action, reply)) = pending.remove(&resp.action_id) {
                            let _ = reply.send(reply_result(&action, &resp));
                        }
                    }
                    Some(envelope::Payload::KernelCommandAck(ack)) => {
                        if let Some(reply) = commands.remove(&ack.command_id) {
                            let _ = reply.send(command_result(&ack));
                        }
                    }
                    _ => {}
                }
            }
            Some(out) = out_rx.recv() => match out {
                Out::Envelope(env) => { let _ = client.send("kernel", *env).await; }
                Out::Command { command, params, reply } => {
                    seq += 1;
                    let command_id = format!("{}-cmd-{seq}", reg.plugin_id);
                    commands.retain(|_, tx| !tx.is_closed());
                    let env = Envelope {
                        payload: Some(envelope::Payload::KernelCommand(KernelCommand {
                            command_id: command_id.clone(),
                            command,
                            params_json: params.to_string().into_bytes(),
                        })),
                        ..Default::default()
                    };
                    commands.insert(command_id, reply);
                    let _ = client.send("kernel", env).await;
                }
                Out::Call { action, params, timeout_ms, reply } => {
                    seq += 1;
                    let action_id = format!("{}-rpc-{seq}", reg.plugin_id);
                    pending.retain(|_, (_, tx)| !tx.is_closed());
                    let env = Envelope {
                        payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                            action_id: action_id.clone(),
                            action: action.clone(),
                            params_json: params.to_string().into_bytes(),
                            timeout_ms,
                            ..Default::default()
                        })),
                        ..Default::default()
                    };
                    pending.insert(action_id, (action, reply));
                    let _ = client.send("kernel", env).await;
                }
            },
        }
    };
    if let Some(e) = &disconnected {
        eprintln!("[{}] kernel connection lost: {e}", reg.plugin_id);
    }
    Ok(Served {
        handler,
        disconnected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Peer;
    use vynkor_sdk::proto::Event as WireEvent;

    struct Echo {
        kernel: Kernel,
    }

    #[async_trait]
    impl Handler for Echo {
        async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
            let p = parse_params(params)?;
            match action {
                "echo" => Ok(p),
                "relay" => self.kernel.call("other_action", p, 1_000).await,
                "plugins" => self.kernel.command("list_plugins", p, 1_000).await,
                "announce" => Ok(json!(self.kernel.publish("said", &p))),
                "wait_event" => {
                    let mut rx = self.kernel.events();
                    self.kernel.subscribe(vec!["plugin.x.ping".into()]).await;
                    let e = rx.recv().await.map_err(|e| e.to_string())?;
                    Ok(json!({"type": e.event_type, "payload": e.payload}))
                }
                _ => Err(format!("unknown action: {action}")),
            }
        }
    }

    fn reg() -> Registration {
        Registration {
            plugin_id: "echo",
            version: "0.0.1",
            manifest: PluginManifest::default(),
        }
    }

    async fn start() -> Peer {
        let (plugin, mut peer) = testing::pair();
        tokio::spawn(serve(plugin, reg(), |kernel| Arc::new(Echo { kernel })));
        let r = peer.accept_registration().await;
        assert_eq!(r.plugin_id, "echo");
        peer
    }

    #[tokio::test]
    async fn answers_actions_and_pings() {
        let mut peer = start().await;
        let r = peer.call("echo", json!({"a": 1}), |_| None).await;
        assert_eq!(r, Ok(json!({"a": 1})));
        let r = peer.call("nope", json!({}), |_| None).await;
        assert_eq!(r, Err("unknown action: nope".into()));
        let rtt = peer.ping().await;
        assert!(rtt.is_some());
    }

    #[tokio::test]
    async fn routes_calls_to_other_plugins() {
        let mut peer = start().await;
        let r = peer
            .call("relay", json!({"q": 2}), |req| {
                assert_eq!(req.action, "other_action");
                assert!(req.action_id.starts_with("echo-rpc-"));
                Some(Ok(
                    json!({"got": serde_json::from_slice::<Value>(&req.params_json).unwrap()}),
                ))
            })
            .await;
        assert_eq!(r, Ok(json!({"got": {"q": 2}})));
        let r = peer
            .call("relay", json!({}), |_| Some(Err("denied".into())))
            .await;
        assert_eq!(r, Err("other_action failed: denied".into()));
    }

    #[tokio::test]
    async fn asks_the_kernel() {
        let mut peer = start().await;
        for (status, want) in [
            (CommandStatus::CommandOk, Ok(json!([{"plugin_id": "x"}]))),
            (
                CommandStatus::CommandPermissionDenied,
                Err("not for you".to_string()),
            ),
        ] {
            peer.request("p1", "plugins", json!({})).await;
            let r = loop {
                match peer.next().await.payload {
                    Some(envelope::Payload::KernelCommand(c)) => {
                        assert_eq!(c.command, "list_plugins");
                        let ack = KernelCommandAck {
                            command_id: c.command_id,
                            status: status as i32,
                            error: "not for you".into(),
                            data_json: br#"[{"plugin_id":"x"}]"#.to_vec(),
                        };
                        peer.send(Envelope {
                            payload: Some(envelope::Payload::KernelCommandAck(ack)),
                            ..Default::default()
                        })
                        .await;
                    }
                    Some(envelope::Payload::ActionResponse(r)) => break r,
                    _ => {}
                }
            };
            match want {
                Ok(v) => assert_eq!(serde_json::from_slice::<Value>(&r.data_json).unwrap(), v),
                Err(e) => assert!(r.error.contains(&e), "{}", r.error),
            }
        }
    }

    #[tokio::test]
    async fn publishes_events() {
        let mut peer = start().await;
        let r = peer.call("announce", json!({"n": 3}), |_| None).await;
        assert_eq!(r, Ok(json!(true)));
        let seen = peer.take_other();
        let p = seen
            .iter()
            .find_map(|e| match &e.payload {
                Some(envelope::Payload::EventPublish(p)) => Some(p.clone()),
                _ => None,
            })
            .expect("no EventPublish");
        assert_eq!(p.event_type, "said");
        assert_eq!(
            serde_json::from_slice::<Value>(&p.payload_json).unwrap(),
            json!({"n": 3})
        );
    }

    #[tokio::test]
    async fn delivers_subscribed_events_and_acks_them() {
        let mut peer = start().await;
        peer.request("w1", "wait_event", json!({})).await;
        // The handler subscribes before waiting; deliver once it has.
        loop {
            let env = peer.next().await;
            if let Some(envelope::Payload::Subscribe(s)) = env.payload {
                assert_eq!(s.event_types, vec!["plugin.x.ping".to_string()]);
                break;
            }
        }
        peer.send(Envelope {
            payload: Some(envelope::Payload::Event(WireEvent {
                event_id: "e1".into(),
                event_type: "plugin.x.ping".into(),
                payload_json: br#"{"k": "v"}"#.to_vec(),
                retry_count: 0,
                cursor: String::new(),
            })),
            ..Default::default()
        })
        .await;
        let mut acked = false;
        let r = loop {
            let env = peer.next().await;
            match env.payload {
                Some(envelope::Payload::EventAck(a)) => {
                    assert_eq!(a.event_id, "e1");
                    acked = true;
                }
                Some(envelope::Payload::ActionResponse(r)) if r.action_id == "w1" => break r,
                _ => {}
            }
        };
        assert!(acked, "event not acknowledged before the reply");
        let v: Value = serde_json::from_slice(&r.data_json).unwrap();
        assert_eq!(v, json!({"type": "plugin.x.ping", "payload": {"k": "v"}}));
    }

    #[tokio::test]
    async fn returns_handler_on_shutdown() {
        let (plugin, mut peer) = testing::pair();
        let task = tokio::spawn(serve(plugin, reg(), |kernel| Arc::new(Echo { kernel })));
        peer.accept_registration().await;
        peer.shutdown().await;
        let served = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // Calls after shutdown fail fast instead of hanging.
        let r = served.handler.kernel.call("x", json!({}), 100).await;
        assert!(r.unwrap_err().contains("shutting down"));
        assert!(served.exit().is_ok(), "requested shutdown exits 0");
    }

    #[tokio::test]
    async fn a_dropped_connection_is_an_error() {
        let (plugin, mut peer) = testing::pair();
        let task = tokio::spawn(serve(plugin, reg(), |kernel| Arc::new(Echo { kernel })));
        peer.accept_registration().await;
        drop(peer);
        let served = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(served.exit().is_err(), "disconnect must not exit 0");
    }
}
