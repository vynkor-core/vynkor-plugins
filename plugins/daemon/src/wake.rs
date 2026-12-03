//! `wake` listen mode: hands-free, wake-phrase driven (PLANS EXI-03).
//!
//! While the daemon is enabled it holds one continuous capture: a `wake`
//! listen stream on stt (`stt_listen_start {wake: true}`) fed by the mic.
//! stt transcribes each utterance itself and publishes `stt_command` when
//! one followed a wake phrase (`STT_PLUGIN_WAKE_PHRASES` on the stt side).
//! Each command becomes a turn: agent, then speech, like any other mode.
//!
//! The mic stays open while the answer is spoken; that is safe because stt
//! only reacts to utterances that start with the wake phrase (or the one
//! right after a bare wake phrase).

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{event_envelope, respond, ChangeEvent, Config, DaemonState, Rpc};

/// How often the worker checks enable/disable while idle.
const POLL: Duration = Duration::from_millis(250);

pub fn command_event(config: &Config) -> String {
    format!("plugin.{}.stt_command", config.stt_target)
}

pub fn wake_event(config: &Config) -> String {
    format!("plugin.{}.stt_wake_detected", config.stt_target)
}

async fn open(rpc: &Rpc, config: &Config) -> Result<String, String> {
    rpc.call(
        "stt_listen_start",
        json!({
            "stream_id": config.stream_id,
            "sample_rate_hz": config.sample_rate_hz,
            "num_channels": 1,
            "wake": true,
        }),
        config.timeout_ms,
    )
    .await?;
    let mic = rpc
        .call(
            "mic_start",
            json!({
                "target": config.stt_target,
                "stream_id": config.stream_id,
                "sample_rate_hz": config.sample_rate_hz,
                "num_channels": 1,
                "chunk_ms": config.chunk_ms,
            }),
            config.timeout_ms,
        )
        .await;
    match mic.map(|m| m["session_id"].as_str().map(str::to_string)) {
        Ok(Some(sid)) => Ok(sid),
        other => {
            let _ = rpc
                .call(
                    "stt_listen_stop",
                    json!({"stream_id": config.stream_id}),
                    config.timeout_ms,
                )
                .await;
            Err(match other {
                Err(e) => e,
                _ => "mic_start returned no session_id".into(),
            })
        }
    }
}

async fn close(rpc: &Rpc, config: &Config, session: &str) {
    let _ = rpc
        .call(
            "mic_stop",
            json!({"session_id": session}),
            config.timeout_ms,
        )
        .await;
    // Whatever is buffered is a fragment of silence; drop it.
    let _ = rpc
        .call(
            "stt_listen_stop",
            json!({"stream_id": config.stream_id}),
            config.timeout_ms,
        )
        .await;
}

/// The wake worker. `rx` is subscribed before the spawn.
pub async fn task(
    rpc: Rpc,
    state: std::sync::Arc<DaemonState>,
    config: Config,
    mut rx: tokio::sync::broadcast::Receiver<(String, Value)>,
    outbound: tokio::sync::mpsc::Sender<vynkor_sdk::proto::Envelope>,
) {
    let command = command_event(&config);
    let mut session: Option<String> = None;
    let mut backoff = Duration::from_secs(1);
    loop {
        match (state.enabled(), &session) {
            (true, None) => match open(&rpc, &config).await {
                Ok(sid) => {
                    eprintln!("[daemon] wake listening on stream {}", config.stream_id);
                    state.set_capturing(true);
                    session = Some(sid);
                    backoff = Duration::from_secs(1);
                }
                Err(e) => {
                    eprintln!("[daemon] wake listen failed, retrying in {backoff:?}: {e}");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            },
            (false, Some(sid)) => {
                close(&rpc, &config, sid).await;
                state.set_capturing(false);
                session = None;
            }
            _ => {}
        }
        let ev = match tokio::time::timeout(POLL, rx.recv()).await {
            Err(_) => continue,
            Ok(Ok(ev)) => ev,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(_)) => break,
        };
        let (etype, payload) = ev;
        if session.is_none()
            || etype != command
            || payload["stream_id"].as_u64() != Some(config.stream_id as u64)
        {
            continue;
        }
        let text = payload["text"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string();
        if text.is_empty() || !state.try_begin_turn() {
            // Busy answering: the command is dropped, not queued.
            continue;
        }
        let started = Instant::now();
        let memory_ctx = state.recent_context().unwrap_or_default();
        let result = respond(&rpc, &config, text.clone(), started, 0, &memory_ctx).await;
        state.remember_exchange(&text, &result);
        state.end_turn(&result);
        let ev = ChangeEvent {
            event_type: "turn.completed",
            payload: result,
        };
        let _ = outbound.send(event_envelope(&ev)).await;
    }
    if let Some(sid) = session {
        close(&rpc, &config, &sid).await;
    }
}
