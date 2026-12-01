//! telegram plugin — full MTProto user-client (N-account)
//! Single-reader loop owns VynkorClient; workers use Rpc proxy.

use serde_json::Value;
use telegram_plugin::{handle_action, Config};
use tokio::sync::mpsc;
use vynkor_sdk::proto::{
    envelope, ActionResponse, ActionStatus, Envelope, EventPublish, Pong,
};
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "telegram";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 29] = [
    "telegram_status",
    "tg_list_dialogs",
    "tg_get_history",
    "tg_get_message",
    "tg_search",
    "tg_send_message",
    "tg_edit_message",
    "tg_delete_message",
    "tg_delete_messages",
    "tg_forward_message",
    "tg_forward_messages",
    "tg_add_reaction",
    "tg_pin_message",
    "tg_upload_media",
    "tg_download_media",
    "tg_send_voice",
    "tg_send_sticker",
    "tg_send_animation",
    "tg_get_chat_info",
    "tg_get_user",
    "tg_list_contacts",
    "tg_get_contact",
    "tg_list_unread",
    "tg_get_unread",
    "tg_mark_read",
    "tg_mark_all_read",
    "tg_send_action",
    "tg_set_typing",
    "tg_transcribe_voice",
];

fn manifest() -> vynkor_sdk::proto::PluginManifest {
    vynkor_sdk::proto::PluginManifest {
        permissions: vec![
            "PERMISSION_NETWORK".into(),
            "PERMISSION_STORAGE".into(),
            "PERMISSION_SECRETS".into(),
            "PERMISSION_EVENT_PUBLISH".into(),
        ],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: telegram_plugin::manifest::action_specs(),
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

async fn register(client: &mut VynkorClient) -> Result<(), VynkorError> {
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
    Ok(())
}

/// Read each account's api_hash from the `secrets` vault (`secret_get`,
/// name `TELEGRAM_PLUGIN_API_HASH_<ID>`). Runs right after registration,
/// before the serve loop owns the connection, so `send_action` can wait for
/// its reply directly. A missing `secrets` plugin just means env only.
async fn vault_hashes(client: &mut VynkorClient, config: &Config) -> std::collections::HashMap<String, String> {
    let mut found = std::collections::HashMap::new();
    for a in &config.accounts {
        let params = serde_json::json!({ "name": Config::api_hash_handle(&a.id) }).to_string();
        match client.send_action("secret_get", params.as_bytes(), 5_000).await {
            Ok(resp) if resp.status == ActionStatus::ActionOk as i32 => {
                let v: serde_json::Value = serde_json::from_slice(&resp.data_json).unwrap_or_default();
                if v["found"].as_bool() == Some(true) {
                    if let Some(h) = v["value"].as_str() {
                        found.insert(a.id.clone(), h.to_string());
                    }
                }
            }
            Ok(resp) => tracing::debug!(account = %a.id, error = %resp.error, "secret_get refused; using env"),
            Err(e) => tracing::debug!(account = %a.id, "secret_get unavailable ({e}); using env"),
        }
    }
    found
}

async fn serve(mut client: VynkorClient, config: Config, mut global_event_rx: mpsc::Receiver<telegram_plugin::EventToPublish>) -> Result<(), VynkorError> {
    tracing::info!(
        accounts = ?config.accounts.iter().map(|a| &a.id).collect::<Vec<_>>(),
        "registered"
    );

    let config = std::sync::Arc::new(config);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Envelope>(64);

    loop {
        tokio::select! {
            env = client.recv() => {
                let env = match env { Ok(e) => e, Err(_) => break };
                match env.payload {
                    Some(envelope::Payload::Ping(ping)) => {
                        let pong = Envelope { payload: Some(envelope::Payload::Pong(Pong {
                            original_timestamp: ping.timestamp,
                            server_timestamp: unix_millis(),
                        })), ..Default::default() };
                        let _ = client.send("kernel", pong).await;
                    }
                    Some(envelope::Payload::PluginShutdown(_)) => break,
                    Some(envelope::Payload::Event(e)) => { let _ = client.ack_event(&e.event_id).await; }
                    Some(envelope::Payload::EventPublishAck(_)) => {}
                    Some(envelope::Payload::ActionRequest(req)) => {
                        let out = outbound_tx.clone();
                        let cfg = std::sync::Arc::clone(&config);
                        tokio::spawn(async move {
                            match handle_action(&cfg, &req.action, &req.params_json).await {
                                Ok(res) => {
                                    let _ = out.send(action_response(req.action_id, ActionStatus::ActionOk, res.data, String::new())).await;
                                    if let Some(ev) = res.event {
                                        let _ = out.send(event_envelope(&ev.event_type, &ev.payload)).await;
                                    }
                                }
                                Err(e) => { let _ = out.send(action_response(req.action_id, ActionStatus::ActionError, Vec::new(), e)).await; }
                            }
                        });
                    }
                    Some(envelope::Payload::ActionResponse(_)) => {}
                    other => { tracing::warn!(?other, "unhandled envelope"); }
                }
            }
            Some(env) = outbound_rx.recv() => { let _ = client.send("kernel", env).await; }
            Some(ev) = global_event_rx.recv() => {
                let _ = outbound_tx.send(event_envelope(&ev.event_type, &ev.payload)).await;
            }
        }
    }
    tracing::info!("shutting down");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let mut config = Config::from_env();
    // Register first so the api_hash can come from the vault before any
    // account connects.
    let mut client = VynkorClient::connect_from_env().await?;
    register(&mut client).await?;
    let vault = vault_hashes(&mut client, &config).await;
    for id in config.apply_vault_hashes(&vault) {
        tracing::warn!(account = %id, "no api_hash in the vault or env; account skipped");
    }
    // The plugin is registered now, so the kernel's watchdog expects pongs
    // (deadline: interval + timeout, 40 s by default) while MTProto connects,
    // which can take longer on a blocked DC. Keep answering pings, and turn
    // early action calls away instead of leaving them to time out.
    let connected = {
        let connect = config.connect_all();
        tokio::pin!(connect);
        loop {
            tokio::select! {
                r = &mut connect => break r,
                env = client.recv() => match env {
                    Ok(env) => match env.payload {
                        Some(envelope::Payload::Ping(ping)) => {
                            let pong = Envelope { payload: Some(envelope::Payload::Pong(Pong {
                                original_timestamp: ping.timestamp,
                                server_timestamp: unix_millis(),
                            })), ..Default::default() };
                            let _ = client.send("kernel", pong).await;
                        }
                        Some(envelope::Payload::ActionRequest(req)) => {
                            let reply = action_response(
                                req.action_id,
                                ActionStatus::ActionError,
                                Vec::new(),
                                "ERR_TELEGRAM_STARTING: accounts are still connecting; retry in a few seconds".into(),
                            );
                            let _ = client.send("kernel", reply).await;
                        }
                        Some(envelope::Payload::Event(e)) => { let _ = client.ack_event(&e.event_id).await; }
                        Some(envelope::Payload::PluginShutdown(_)) => return Ok(()),
                        _ => {}
                    },
                    Err(e) => return Err(e),
                },
            }
        }
    };
    let updates_receivers = match connected {
        Ok(rx) => rx,
        Err(e) => {
            tracing::error!("failed to connect telegram accounts: {e}");
            Vec::new()
        }
    };

    let (global_event_tx, global_event_rx) = tokio::sync::mpsc::channel::<telegram_plugin::EventToPublish>(64);

    if let Some(pool) = &config.pool {
        for (account, updates_rx) in config.accounts.iter().zip(updates_receivers) {
            if let Some(client) = pool.get(&account.id) {
                let tx = global_event_tx.clone();
                telegram_plugin::events::spawn_live_listener(client, updates_rx, tx);
            }
        }
    }

    serve(client, config, global_event_rx).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn status_returns_accounts() {
        let cfg = Config {
            accounts: vec![],
            default_account: "default".into(),
            session_dir: "/tmp".into(),
            pool: None,
            start_instant: std::time::Instant::now(),
            metrics: std::sync::Arc::new(telegram_plugin::Metrics::default()),
        };
        let res = handle_action(&cfg, "telegram_status", b"{}").await.unwrap();
        let v: Value = serde_json::from_slice(&res.data).unwrap();
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn unknown_action_errors() {
        let cfg = Config {
            accounts: vec![],
            default_account: "default".into(),
            session_dir: "/tmp".into(),
            pool: None,
            start_instant: std::time::Instant::now(),
            metrics: std::sync::Arc::new(telegram_plugin::Metrics::default()),
        };
        let err = handle_action(&cfg, "bogus", b"{}").await.unwrap_err();
        assert!(err.contains("unknown action"));
    }
}
