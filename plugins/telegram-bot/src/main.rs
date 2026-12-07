//! `telegram-bot` plugin binary — chat with the agent through a Telegram
//! bot (text and voice notes), confirmations as inline buttons.
//!
//! Single-reader serve loop (the clipboard/daemon pattern): the loop owns
//! the `VynkorClient`; the poller and update handlers reach other plugins
//! through an RPC channel the loop turns into outbound `ActionRequest`s, so
//! nothing else ever reads the socket.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use telegram_bot_plugin::bot::{Bot, Ffmpeg};
use telegram_bot_plugin::config::{Config, TOKEN_HANDLE};
use telegram_bot_plugin::kernel::Kernel;
use tokio::sync::{mpsc, oneshot};
use vynkor_sdk::proto::{
    envelope, ActionRequest, ActionResponse, ActionStatus, Envelope, PluginManifest, Pong,
};
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "telegram-bot";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 3] = ["tgbot_status", "tgbot_send", "telegram_bot_status"];

fn manifest() -> PluginManifest {
    PluginManifest {
        // Caller of network's gated http_request (T-19) and of secret_get
        // for the vault-first bot token.
        permissions: vec!["PERMISSION_NETWORK".into(), "PERMISSION_SECRETS".into()],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct RpcCall {
    action: String,
    params: Value,
    timeout_ms: u32,
    reply: oneshot::Sender<Result<Value, String>>,
}

/// [`Kernel`] over the serve loop's RPC channel.
struct RpcKernel {
    tx: mpsc::Sender<RpcCall>,
}

#[async_trait]
impl Kernel for RpcKernel {
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(RpcCall {
                action: action.to_string(),
                params,
                timeout_ms,
                reply,
            })
            .await
            .map_err(|_| format!("{action}: plugin shutting down"))?;
        match tokio::time::timeout(Duration::from_millis(u64::from(timeout_ms) + 2_000), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(format!("{action}: plugin shutting down")),
            Err(_) => Err(format!("{action} timed out after {timeout_ms} ms")),
        }
    }
}

/// What the action handlers can see of the poller.
#[derive(Default)]
struct Shared {
    bot: Mutex<Option<Arc<Bot>>>,
    polling: AtomicBool,
    setup_error: Mutex<Option<String>>,
}

impl Shared {
    fn bot(&self) -> Option<Arc<Bot>> {
        self.bot.lock().unwrap().clone()
    }

    fn set_error(&self, e: String) {
        eprintln!("[{PLUGIN_ID}] {e}");
        *self.setup_error.lock().unwrap() = Some(e);
    }
}

/// Vault first, then the env var of the same name.
async fn resolve_token(kernel: &dyn Kernel) -> Option<String> {
    match kernel
        .call("secret_get", json!({"name": TOKEN_HANDLE}), 10_000)
        .await
    {
        Ok(v) if v["found"].as_bool() == Some(true) => {
            if let Some(t) = v["value"].as_str().map(str::trim).filter(|t| !t.is_empty()) {
                return Some(t.to_string());
            }
        }
        Ok(_) => {}
        Err(e) => eprintln!("[{PLUGIN_ID}] secret_get unavailable ({e}); trying env"),
    }
    std::env::var(TOKEN_HANDLE)
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

async fn run_poller(kernel: Arc<dyn Kernel>, cfg: Config, shared: Arc<Shared>) {
    let Some(token) = resolve_token(kernel.as_ref()).await else {
        shared.set_error(format!(
            "no bot token: store it with secret_set {{name: \"{TOKEN_HANDLE}\"}} or set the env var"
        ));
        return;
    };
    if cfg.allowed_chats.is_empty() {
        eprintln!(
            "[{PLUGIN_ID}] no allowed chats yet; the bot will only tell people their chat id"
        );
    }
    let mut bot = Bot::new(kernel, cfg, token, Arc::new(Ffmpeg));
    // The kernel gives every plugin its own VYN_DATA_DIR; without one the
    // chat → session map lives in memory and a restart starts every chat
    // in a fresh session (never in someone else's).
    if let Some(dir) = std::env::var_os("VYN_DATA_DIR").filter(|d| !d.is_empty()) {
        bot = bot.with_session_store(std::path::PathBuf::from(dir).join("sessions.json"));
    }
    let bot = Arc::new(bot);
    *shared.bot.lock().unwrap() = Some(bot.clone());

    let mut backoff = Duration::from_secs(2);
    loop {
        match bot.hello().await {
            Ok(name) => {
                println!("[{PLUGIN_ID}] polling as @{name}");
                break;
            }
            Err(e) if e.unauthorized => {
                return shared.set_error(format!("Telegram rejected the bot token: {e}"));
            }
            Err(e) => {
                shared.set_error(format!("getMe failed, retrying: {e}"));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
    *shared.setup_error.lock().unwrap() = None;
    shared.polling.store(true, Ordering::SeqCst);
    backoff = Duration::from_secs(2);
    loop {
        match bot.fetch().await {
            Ok(updates) => {
                backoff = Duration::from_secs(2);
                for update in updates {
                    // A goal can run for minutes; the next update (e.g. the
                    // button press that answers it) must not wait behind it.
                    let bot = bot.clone();
                    tokio::spawn(async move { bot.handle_update(&update).await });
                }
            }
            Err(e) if e.unauthorized => {
                shared.polling.store(false, Ordering::SeqCst);
                return shared.set_error(format!("Telegram rejected the bot token: {e}"));
            }
            Err(e) => {
                let wait = e.retry_after_s.map(Duration::from_secs).unwrap_or(backoff);
                eprintln!(
                    "[{PLUGIN_ID}] getUpdates failed ({e}); retry in {}s",
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
}

async fn handle_action(shared: &Shared, action: &str, params_json: &[u8]) -> Result<Value, String> {
    let params: Value = if params_json.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(params_json)
            .map_err(|e| format!("ERR_TGBOT_BAD_PARAMS: invalid JSON: {e}"))?
    };
    match action {
        "tgbot_status" | "telegram_bot_status" => Ok(match shared.bot() {
            Some(bot) => {
                let mut s = bot.status(shared.polling.load(Ordering::SeqCst));
                s["error"] = json!(shared.setup_error.lock().unwrap().clone());
                s
            }
            None => json!({
                "polling": false,
                "error": shared.setup_error.lock().unwrap().clone(),
            }),
        }),
        "tgbot_send" => {
            let chat_id = match &params["chat_id"] {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            }
            .ok_or("ERR_TGBOT_BAD_PARAMS: chat_id (integer) is required")?;
            let text = params["text"]
                .as_str()
                .filter(|t| !t.trim().is_empty())
                .ok_or("ERR_TGBOT_BAD_PARAMS: text is required")?;
            if text.chars().count() > 16_000 {
                return Err("ERR_TGBOT_BAD_PARAMS: text is longer than 16000 chars".into());
            }
            let bot = shared
                .bot()
                .ok_or("ERR_TGBOT_NOT_READY: the bot has no token or is still starting")?;
            bot.send(chat_id, text).await?;
            Ok(json!({"sent": true, "chat_id": chat_id}))
        }
        other => Err(format!("unknown action: {other}")),
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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

async fn serve(mut client: VynkorClient, cfg: Config) -> Result<(), VynkorError> {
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

    let (rpc_tx, mut rpc_rx) = mpsc::channel::<RpcCall>(64);
    let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
    let shared = Arc::new(Shared::default());
    let kernel: Arc<dyn Kernel> = Arc::new(RpcKernel { tx: rpc_tx });
    let poller = tokio::spawn(run_poller(kernel, cfg, shared.clone()));

    let mut pending: HashMap<String, (String, oneshot::Sender<Result<Value, String>>)> =
        HashMap::new();
    let mut seq: u64 = 0;
    loop {
        tokio::select! {
            env = client.recv() => {
                let Ok(env) = env else { break };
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
                    Some(envelope::Payload::PluginShutdown(_)) => break,
                    Some(envelope::Payload::Event(e)) => {
                        let _ = client.ack_event(&e.event_id).await;
                    }
                    Some(envelope::Payload::ActionRequest(req)) => {
                        let shared = shared.clone();
                        let out = out_tx.clone();
                        tokio::spawn(async move {
                            let result = handle_action(&shared, &req.action, &req.params_json).await;
                            let _ = out.send(response(req.action_id, result)).await;
                        });
                    }
                    Some(envelope::Payload::ActionResponse(resp)) => {
                        if let Some((action, reply)) = pending.remove(&resp.action_id) {
                            let result = if resp.status == ActionStatus::ActionOk as i32 {
                                serde_json::from_slice::<Value>(&resp.data_json)
                                    .map_err(|e| format!("{action}: malformed reply: {e}"))
                            } else {
                                Err(format!("{action} failed: {}", resp.error))
                            };
                            let _ = reply.send(result);
                        }
                    }
                    _ => {}
                }
            }
            Some(env) = out_rx.recv() => {
                let _ = client.send("kernel", env).await;
            }
            Some(call) = rpc_rx.recv() => {
                seq += 1;
                let action_id = format!("rpc-{seq}");
                // Drop entries whose caller already gave up, so a stream of
                // timed-out calls can't grow the map forever.
                pending.retain(|_, (_, tx)| !tx.is_closed());
                pending.insert(action_id.clone(), (call.action.clone(), call.reply));
                let env = Envelope {
                    payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                        action_id,
                        action: call.action,
                        params_json: call.params.to_string().into_bytes(),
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
    poller.abort();
    println!("[{PLUGIN_ID}] shutting down");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let (cfg, warnings) = Config::from_env();
    for w in warnings {
        eprintln!("[{PLUGIN_ID}] config: {w}");
    }
    let client = VynkorClient::connect_from_env().await?;
    serve(client, cfg).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;
    use vynkor_sdk::proto::PluginRegisterAck;

    fn ok(action_id: &str, data: Value) -> Envelope {
        response(action_id.to_string(), Ok(data))
    }

    /// Fake kernel: acks registration, answers secret_get with a token and
    /// the Bot API (getMe, then empty long polls), and lets the test call
    /// the plugin's own actions.
    #[tokio::test]
    async fn e2e_registers_resolves_the_vault_token_and_reports_status() {
        let (plugin_side, kernel_side) = UnixStream::pair().unwrap();
        let plugin = VynkorClient::from_stream(plugin_side, None);
        let mut kernel = VynkorClient::from_stream(kernel_side, None);
        let cfg = Config {
            allowed_chats: [42].into_iter().collect(),
            poll_timeout_s: 1,
            ..Config::default()
        };
        tokio::spawn(serve(plugin, cfg));

        let mut status_reply = None;
        let mut asked_status = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while status_reply.is_none() && tokio::time::Instant::now() < deadline {
            let env = tokio::time::timeout(Duration::from_secs(5), kernel.recv())
                .await
                .expect("plugin went quiet")
                .unwrap();
            match env.payload {
                Some(envelope::Payload::PluginRegister(reg)) => {
                    assert_eq!(reg.plugin_id, PLUGIN_ID);
                    let m = reg.manifest.unwrap();
                    assert!(m.permissions.contains(&"PERMISSION_NETWORK".to_string()));
                    assert!(m.permissions.contains(&"PERMISSION_SECRETS".to_string()));
                    let ack = Envelope {
                        payload: Some(envelope::Payload::PluginRegisterAck(PluginRegisterAck {
                            accepted: true,
                            ..Default::default()
                        })),
                        ..Default::default()
                    };
                    kernel.send(PLUGIN_ID, ack).await.unwrap();
                }
                Some(envelope::Payload::ActionRequest(req)) => {
                    let params: Value = serde_json::from_slice(&req.params_json).unwrap();
                    let reply = match req.action.as_str() {
                        "secret_get" => {
                            assert_eq!(params["name"], TOKEN_HANDLE);
                            json!({"found": true, "value": "1:VAULT"})
                        }
                        "http_request" => {
                            let url = params["url"].as_str().unwrap();
                            assert!(url.contains("/bot1:VAULT/"), "vault token used: {url}");
                            let result = if url.ends_with("/getMe") {
                                json!({"username": "kairo_bot"})
                            } else {
                                json!([])
                            };
                            json!({"status": 200, "body": json!({"ok": true, "result": result}).to_string()})
                        }
                        other => panic!("unexpected call {other}"),
                    };
                    kernel
                        .send(PLUGIN_ID, ok(&req.action_id, reply))
                        .await
                        .unwrap();
                    if !asked_status
                        && params["url"]
                            .as_str()
                            .is_some_and(|u| u.ends_with("/getUpdates"))
                    {
                        asked_status = true;
                        let call = Envelope {
                            payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                                action_id: "t-status".into(),
                                action: "tgbot_status".into(),
                                params_json: b"{}".to_vec(),
                                ..Default::default()
                            })),
                            ..Default::default()
                        };
                        kernel.send(PLUGIN_ID, call).await.unwrap();
                    }
                }
                Some(envelope::Payload::ActionResponse(resp)) if resp.action_id == "t-status" => {
                    status_reply = Some(serde_json::from_slice::<Value>(&resp.data_json).unwrap());
                }
                _ => {}
            }
        }
        let status = status_reply.expect("no status reply");
        assert_eq!(status["polling"], true, "{status}");
        assert_eq!(status["username"], "kairo_bot");
        assert_eq!(status["allowed_chats"], 1);
        assert!(status["error"].is_null(), "{status}");
    }

    #[tokio::test]
    async fn send_validates_params_before_needing_a_bot() {
        let shared = Shared::default();
        let e = handle_action(&shared, "tgbot_send", br#"{"text": "x"}"#)
            .await
            .unwrap_err();
        assert!(e.contains("chat_id"), "{e}");
        let e = handle_action(&shared, "tgbot_send", br#"{"chat_id": "42", "text": " "}"#)
            .await
            .unwrap_err();
        assert!(e.contains("text"), "{e}");
        let e = handle_action(&shared, "tgbot_send", br#"{"chat_id": 42, "text": "hi"}"#)
            .await
            .unwrap_err();
        assert!(e.starts_with("ERR_TGBOT_NOT_READY"), "{e}");
        let s = handle_action(&shared, "tgbot_status", b"").await.unwrap();
        assert_eq!(s["polling"], false);
    }

    #[test]
    fn shipped_manifest_matches_actions_and_version() {
        let shipped: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let names: Vec<&str> = shipped["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ACTIONS.to_vec());
        assert_eq!(shipped["version"], PLUGIN_VERSION);
        assert_eq!(shipped["plugin_id"], PLUGIN_ID);
    }
}
