//! `agent` plugin binary — the multi-step goal loop over `ai`'s
//! `chat_completion` with kernel-routed tool dispatch.
//!
//! Serve-loop architecture (sync-client/calendar model): the loop task
//! exclusively owns the `VynkorClient` and is the single reader of the
//! connection, so no inbound frame is ever discarded. Goal handlers run as
//! spawned tasks that reach `database`/`ai`/catalogued tools through the
//! [`Rpc`] proxy channel; replies and fire-and-forget events flow back
//! through an outbound channel the loop drains. A goal run makes many
//! outbound round-trips, so without the proxy every mid-run user request
//! would be eaten by `send_action`'s discard-while-waiting.

use std::collections::HashMap;
use std::sync::Arc;

use agent_plugin::{
    command_ack_result, handle_action, CommandCall, Config, ProxyMsg, Rpc, RpcCall,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use vynkor_sdk::proto::{
    envelope, ActionRequest, ActionResponse, ActionStatus, Envelope, EventPublish, KernelCommand,
    PluginManifest, Pong,
};
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "agent";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 20] = [
    "goal_start",
    "goal_get",
    "goal_list",
    "goal_resume",
    "tools_list",
    "memory_forget",
    "memory_clear",
    "memory_list",
    "memory_add",
    "memory_edit",
    "memory_remove",
    "owner_set",
    "routine_list",
    "routine_delete",
    "routine_mine",
    "memory_forget_session",
    "goal_delete",
    "goal_cancel",
    "goal_prepare",
    "agent_status",
];

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: vec![
            "PERMISSION_STORAGE".into(),
            "PERMISSION_EVENT_PUBLISH".into(),
            "PERMISSION_NETWORK".into(),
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
    let (rpc_tx, mut rpc_rx) = mpsc::channel::<ProxyMsg>(64);
    let rpc = Rpc::new(rpc_tx);
    tokio::spawn(agent_plugin::selfcheck::run(rpc.clone()));
    {
        let rpc = rpc.clone();
        let timeout = config.db_timeout_ms;
        tokio::spawn(async move { agent_plugin::param_usage::load(&rpc, timeout).await });
    }
    tokio::spawn(agent_plugin::tool_index::prebuild(rpc.clone()));
    if agent_plugin::routines::enabled() {
        tokio::spawn(agent_plugin::routine_mining_loop(
            rpc.clone(),
            Arc::clone(&config),
        ));
    }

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
                        // agent declares no event subscriptions; ack
                        // defensively so nothing unexpected is retried.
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
                            match handle_action(rpc, &config, &req.caller_plugin_id, &req.action, &req.params_json)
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
                    Some(envelope::Payload::KernelCommandAck(ack)) => {
                        if let Some((command, reply)) = pending.remove(&ack.command_id) {
                            let _ = reply.send(command_ack_result(
                                ack.status,
                                ack.data_json,
                                format!("{command} failed: {}", ack.error),
                            ));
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
            Some(msg) = rpc_rx.recv() => {
                seq += 1;
                // Callers that timed out dropped their receiver; forget them
                // so a peer that never answers can't grow the map forever.
                pending.retain(|_, (_, reply)| !reply.is_closed());
                match msg {
                    ProxyMsg::Event { event_type, payload } => {
                        let _ = client.send("kernel", event_envelope(&event_type, &payload)).await;
                    }
                    ProxyMsg::Action(call) => {
                        let RpcCall { action, params_json, timeout_ms, reply } = call;
                        let action_id = format!("rpc-{seq}");
                        pending.insert(action_id.clone(), (action.clone(), reply));
                        // always by name: the kernel finds the provider, a phone's
                        // `<device>.<ability>` too. Sending straight to the device
                        // needs `ipc_targets` naming it, which no manifest can know
                        let env = Envelope {
                            payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                                action_id,
                                action,
                                params_json,
                                timeout_ms,
                                streaming: false,
                                ..Default::default()
                            })),
                            ..Default::default()
                        };
                        let _ = client.send("kernel", env).await;
                    }
                    ProxyMsg::Command(call) => {
                        let CommandCall { command_id, command, params_json, timeout_ms: _, reply } =
                            call;
                        pending.insert(command_id.clone(), (command.clone(), reply));
                        let env = Envelope {
                            payload: Some(envelope::Payload::KernelCommand(KernelCommand {
                                command_id,
                                command,
                                params_json,
                            })),
                            ..Default::default()
                        };
                        let _ = client.send("kernel", env).await;
                    }
                }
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
mod tests;

#[cfg(test)]
mod manifest_specs_tests;
