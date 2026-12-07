//! `stt` plugin — speech-to-text for other plugins.
//!
//! Same shape as `tts` (see plugins/tts/src/main.rs): doesn't use the
//! SDK's `Plugin::run`/`serve` loop because `Plugin::on_message` only gets
//! `&mut self`, not `&mut VynkorClient`, and the kernel rejects a second
//! connection under the same `plugin_id`. So this plugin drives its own
//! loop, near-identical to the SDK's `serve()`, calling the handlers with
//! the loop's own `&mut VynkorClient` in hand. Sequential, one request at
//! a time — same model `network`, `ai`, `tts`, and `ping-pong-rs` already
//! use.
//!
//! The cloud provider (`openai`) routes its multipart upload through the
//! `network` plugin's `http_request` action. The local provider (`sherpa`)
//! transcribes in-process and never touches the network. See ROADMAP.md
//! for the design rationale.

use stt_plugin::handler;
use stt_plugin::live::{sherpa_decode, spawn_decoder, Job, JobKind, Live, LiveConfig};
use stt_plugin::vad::{VadConfig, SPEECH_ENDED_EVENT_TYPE, SPEECH_STARTED_EVENT_TYPE};
use vynkor_sdk::proto::{
    envelope, ActionResponse, ActionStatus, AudioCodec, Envelope, PluginManifest, Pong,
};
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "stt";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

fn manifest() -> PluginManifest {
    PluginManifest {
        // `network`: the cloud provider invokes `network`'s gated
        // `http_request`, and T-19 requires callers of a gated action to hold
        // its permission too (matches plugin.json `permissions`; Manifest v2
        // per-action model).
        // `secrets`: the cloud provider resolves its API key through the
        // `secrets` plugin's gated `secret_get` action first (env var is
        // only the fallback), so stt must hold PERMISSION_SECRETS too.
        // `audio_stream`: the listen path receives `AudioStreamChunk` PCM
        // from a mic peer (PERMISSION_AUDIO_STREAM, proto v1.6).
        // `event_publish`: `stt_listen_stop` publishes the transcript as an
        // `stt_text` event (PERMISSION_EVENT_PUBLISH).
        permissions: vec![
            "PERMISSION_NETWORK".into(),
            "PERMISSION_SECRETS".into(),
            "PERMISSION_AUDIO_STREAM".into(),
            "PERMISSION_EVENT_PUBLISH".into(),
        ],
        actions: vec![
            "stt_transcribe".to_string(),
            "stt_models".to_string(),
            "stt_listen_start".to_string(),
            "stt_listen_stop".to_string(),
            "stt_status".to_string(),
        ],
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

async fn handle_action_request(
    client: &mut VynkorClient,
    req: vynkor_sdk::proto::ActionRequest,
) -> Envelope {
    let reply = match req.action.as_str() {
        "stt_status" => ActionResponse {
            action_id: req.action_id,
            status: ActionStatus::ActionOk as i32,
            data_json: serde_json::to_vec(
                &serde_json::json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}),
            )
            .unwrap_or_default(),
            error: String::new(),
        },
        "stt_transcribe" => match handler::handle_stt_transcribe(client, &req.params_json).await {
            Ok(data_json) => ActionResponse {
                action_id: req.action_id,
                status: ActionStatus::ActionOk as i32,
                data_json,
                error: String::new(),
            },
            Err(error) => ActionResponse {
                action_id: req.action_id,
                status: ActionStatus::ActionError as i32,
                data_json: Vec::new(),
                error,
            },
        },
        "stt_models" => match handler::handle_stt_models(client, &req.params_json).await {
            Ok(data_json) => ActionResponse {
                action_id: req.action_id,
                status: ActionStatus::ActionOk as i32,
                data_json,
                error: String::new(),
            },
            Err(error) => ActionResponse {
                action_id: req.action_id,
                status: ActionStatus::ActionError as i32,
                data_json: Vec::new(),
                error,
            },
        },
        "stt_listen_start" => {
            match handler::handle_stt_listen_start(client, &req.params_json).await {
                Ok(data_json) => ActionResponse {
                    action_id: req.action_id,
                    status: ActionStatus::ActionOk as i32,
                    data_json,
                    error: String::new(),
                },
                Err(error) => ActionResponse {
                    action_id: req.action_id,
                    status: ActionStatus::ActionError as i32,
                    data_json: Vec::new(),
                    error,
                },
            }
        }
        "stt_listen_stop" => {
            match handler::handle_stt_listen_stop(client, &req.params_json).await {
                Ok(data_json) => ActionResponse {
                    action_id: req.action_id,
                    status: ActionStatus::ActionOk as i32,
                    data_json,
                    error: String::new(),
                },
                Err(error) => ActionResponse {
                    action_id: req.action_id,
                    status: ActionStatus::ActionError as i32,
                    data_json: Vec::new(),
                    error,
                },
            }
        }
        other => ActionResponse {
            action_id: req.action_id,
            status: ActionStatus::ActionNotFound as i32,
            data_json: Vec::new(),
            error: format!("unknown action: {other}"),
        },
    };
    Envelope {
        payload: Some(envelope::Payload::ActionResponse(reply)),
        ..Default::default()
    }
}

async fn serve(mut client: VynkorClient) -> Result<(), VynkorError> {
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

    let vad_cfg = VadConfig::from_env();
    if vad_cfg.enabled {
        println!(
            "[{PLUGIN_ID}] voice-activity detection on (rms {}, silence {} ms, min speech {} ms)",
            vad_cfg.rms_threshold, vad_cfg.silence_ms, vad_cfg.min_speech_ms
        );
    }

    let mut live = Live::new(LiveConfig::from_env());
    if !live.config.wake_phrases.is_empty() {
        println!(
            "[{PLUGIN_ID}] wake phrases: {}",
            live.config.wake_phrases.join(", ")
        );
    }
    let (jobs, mut decoded) = spawn_decoder(sherpa_decode);

    loop {
        // `recv` is cancel-safe (vynkor-sdk 0.0.7), so racing it against
        // finished decodes loses no frame.
        let env = tokio::select! {
            env = client.recv() => match env {
                Ok(env) => env,
                Err(_) => break, // disconnect / EOF
            },
            Some(d) = decoded.recv() => {
                let still = match d.kind {
                    JobKind::Partial => stt_plugin::listen::partial_done(d.stream_id),
                    JobKind::Utterance => true,
                };
                for (event_type, payload) in live.on_decoded(d, still, unix_millis()) {
                    publish(&mut client, event_type, &payload).await;
                }
                continue;
            }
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
                // stt declares no event subscriptions; ack defensively so
                // the kernel doesn't retry anything unexpectedly delivered.
                let _ = client.ack_event(&event.event_id).await;
            }
            Some(envelope::Payload::AudioStreamChunk(chunk)) => {
                // D-12 listen path: accumulate PCM from a mic peer; the
                // transcript is produced by the stt_listen_stop action.
                // With the VAD enabled, speech boundaries also go out as
                // best-effort events for orchestrators like `daemon`.
                if chunk.codec != AudioCodec::PcmS16le as i32 {
                    println!(
                        "[{PLUGIN_ID}] ignoring audio stream {} codec {} (expected PCM_S16LE)",
                        chunk.stream_id, chunk.codec
                    );
                    continue;
                }
                match stt_plugin::listen::push(
                    chunk.stream_id,
                    chunk.sample_rate,
                    chunk.channels.max(1) as u16,
                    &chunk.data,
                    &vad_cfg,
                ) {
                    Ok(outcome) => {
                        publish_vad(&mut client, chunk.stream_id, outcome.vad).await;
                        queue_live(&jobs, chunk.stream_id, outcome);
                    }
                    Err(e) => println!("[{PLUGIN_ID}] {e}"),
                }
            }
            Some(envelope::Payload::ActionRequest(req)) => {
                if req.action == "stt_listen_start" || req.action == "stt_listen_stop" {
                    // A new or stopped stream starts with no wake/partial state.
                    let sid = serde_json::from_slice::<serde_json::Value>(&req.params_json)
                        .ok()
                        .and_then(|v| v["stream_id"].as_u64())
                        .map(|n| n as u32)
                        .unwrap_or(stt_plugin::request::LISTEN_DEFAULT_STREAM_ID);
                    live.reset(sid);
                }
                let resp = handle_action_request(&mut client, req).await;
                let _ = client.send("kernel", resp).await;
            }
            other => {
                println!("[{PLUGIN_ID}] unhandled message: {other:?}");
            }
        }
    }

    println!("[{PLUGIN_ID}] shutting down");
    Ok(())
}

/// Hand a chunk's partial snapshot or finished wake utterance to the
/// decoder.
fn queue_live(
    jobs: &tokio::sync::mpsc::UnboundedSender<Job>,
    stream_id: u32,
    outcome: stt_plugin::listen::ChunkOutcome,
) {
    let Some((_, rate_hz, language)) = stt_plugin::listen::stream_info(stream_id) else {
        return;
    };
    for (kind, pcm) in [
        (JobKind::Partial, outcome.partial),
        (JobKind::Utterance, outcome.utterance),
    ] {
        if let Some(pcm) = pcm.filter(|p| !p.is_empty()) {
            let _ = jobs.send(Job {
                kind,
                stream_id,
                pcm,
                rate_hz,
                language: language.clone(),
            });
        }
    }
}

async fn publish(client: &mut VynkorClient, event_type: &str, payload: &serde_json::Value) {
    if let Err(e) = client
        .publish_event(event_type, payload.to_string().as_bytes(), 5000)
        .await
    {
        eprintln!("[{PLUGIN_ID}] failed to publish {event_type}: {e}");
    }
}

async fn publish_vad(
    client: &mut VynkorClient,
    stream_id: u32,
    outcome: stt_plugin::listen::ChunkVad,
) {
    if outcome.speech_started {
        let payload = serde_json::json!({ "stream_id": stream_id });
        if let Err(e) = client
            .publish_event(
                SPEECH_STARTED_EVENT_TYPE,
                payload.to_string().as_bytes(),
                5000,
            )
            .await
        {
            eprintln!("[{PLUGIN_ID}] failed to publish {SPEECH_STARTED_EVENT_TYPE}: {e}");
        }
    }
    if let Some(speech_ms) = outcome.speech_ended_ms {
        let payload = serde_json::json!({ "stream_id": stream_id, "speech_ms": speech_ms });
        if let Err(e) = client
            .publish_event(
                SPEECH_ENDED_EVENT_TYPE,
                payload.to_string().as_bytes(),
                5000,
            )
            .await
        {
            eprintln!("[{PLUGIN_ID}] failed to publish {SPEECH_ENDED_EVENT_TYPE}: {e}");
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let socket_path = std::env::var("VYN_SOCKET_PATH")
        .unwrap_or_else(|_| vynkor_wire::socket::default_socket_path());
    let secret = std::env::var("VYN_JWT_SECRET")
        .ok()
        .filter(|s| !s.is_empty());
    let client = match secret {
        Some(s) => VynkorClient::connect_with_secret(&socket_path, s.as_bytes()).await?,
        None => VynkorClient::connect(&socket_path).await?,
    };
    serve(client).await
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
