//! Dictation (PLANS CAP-08): speech typed into whatever window has focus.
//!
//! Same capture path as a voice turn (`stt_listen_start` + `mic_start`, then
//! `mic_stop` + `stt_listen_stop`), but the transcript goes to `input`'s
//! `input_type` instead of the agent, and nothing is spoken back.
//!
//! - hold-to-talk: [`task`] waits for the dictation hotkey binding, captures
//!   while it is held, types on release;
//! - `daemon_dictate`: [`window`] captures for a fixed time, then types.
//!
//! Dictation shares the daemon's single busy slot with voice turns: one mic
//! user at a time. It does not depend on the voice loop being enabled.

use std::time::Instant;

use serde_json::{json, Value};

use crate::{
    event_envelope, finish_capture, ptt_listen, start_capture, ChangeEvent, Config, DaemonState,
    Rpc, EV_HOTKEY_PRESSED,
};

/// Event published after every dictation (`plugin.daemon.dictation.completed`).
pub const EVENT: &str = "dictation.completed";
/// `input_type` accepts at most this many chars per call.
pub const MAX_TYPE_CHARS: usize = 2000;

/// Split `text` into pieces of at most `max` chars, at whitespace where
/// possible, keeping every char (spaces included) so the typed result is
/// exactly `text`.
pub fn chunks(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.chars().count() > max {
        let cut = rest
            .char_indices()
            .nth(max)
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        // Prefer the last whitespace inside the window (cut after it).
        let at = rest[..cut]
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map(|(i, c)| i + c.len_utf8())
            .filter(|&i| i > 0)
            .unwrap_or(cut);
        out.push(rest[..at].to_string());
        rest = &rest[at..];
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

/// Type `text` into the focused window. Returns the chars typed.
pub async fn type_text(rpc: &Rpc, config: &Config, text: &str) -> Result<usize, String> {
    let mut typed = 0;
    for piece in chunks(text, MAX_TYPE_CHARS) {
        rpc.call("input_type", json!({ "text": piece }), config.timeout_ms)
            .await?;
        typed += piece.chars().count();
    }
    Ok(typed)
}

/// Transcript → typed text: trimmed, and empty means nothing was said.
fn result(
    transcript: Result<String, String>,
    typed: Option<Result<usize, String>>,
    started: Instant,
) -> Value {
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match (transcript, typed) {
        (Err(e), _) => {
            json!({"status": "error", "text": "", "chars": 0, "elapsed_ms": elapsed_ms, "error": e})
        }
        (Ok(t), None) => {
            json!({"status": "empty", "text": t, "chars": 0, "elapsed_ms": elapsed_ms})
        }
        (Ok(t), Some(Ok(n))) => {
            json!({"status": "typed", "text": t, "chars": n, "elapsed_ms": elapsed_ms})
        }
        (Ok(t), Some(Err(e))) => {
            json!({"status": "error", "text": t, "chars": 0, "elapsed_ms": elapsed_ms, "error": e})
        }
    }
}

async fn type_transcript(
    rpc: &Rpc,
    config: &Config,
    transcript: Result<String, String>,
    started: Instant,
) -> Value {
    match transcript {
        Ok(t) => {
            let t = t.trim().to_string();
            if t.is_empty() {
                return result(Ok(t), None, started);
            }
            let typed = type_text(rpc, config, &t).await;
            result(Ok(t), Some(typed), started)
        }
        Err(e) => result(Err(e), None, started),
    }
}

/// `daemon_dictate`: capture for `listen_ms`, then type. The caller holds
/// the busy slot.
pub async fn window(rpc: &Rpc, config: &Config, state: &DaemonState, listen_ms: u64) -> Value {
    let started = Instant::now();
    let transcript = async {
        let session = start_capture(rpc, config).await?;
        state.set_capturing(true);
        tokio::time::sleep(std::time::Duration::from_millis(listen_ms)).await;
        let t = finish_capture(rpc, config, session).await;
        state.set_capturing(false);
        t
    }
    .await;
    type_transcript(rpc, config, transcript, started).await
}

/// Hold-to-dictate worker: on a press of `binding`, claim the busy slot,
/// capture until release (or `ptt_max_hold_ms`), type the transcript.
/// Exits when the bus closes.
///
/// Takes a receiver made with [`crate::Bus::subscribe`] *before* the task is
/// spawned, so no press is lost while the task starts.
pub async fn task(
    rpc: Rpc,
    state: std::sync::Arc<DaemonState>,
    config: Config,
    binding: String,
    mut rx: tokio::sync::broadcast::Receiver<(String, Value)>,
    outbound: tokio::sync::mpsc::Sender<vynkor_sdk::proto::Envelope>,
) {
    loop {
        let (etype, payload) = match rx.recv().await {
            Ok(ev) => ev,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => break,
        };
        if etype != EV_HOTKEY_PRESSED
            || payload.get("binding").and_then(Value::as_str) != Some(binding.as_str())
        {
            continue;
        }
        if !state.try_begin_turn() {
            // The mic is busy with a voice turn; drop the press.
            continue;
        }
        let started = Instant::now();
        state.set_capturing(true);
        let transcript = ptt_listen(&rpc, &config, &binding, &mut rx).await;
        state.set_capturing(false);
        let res = type_transcript(&rpc, &config, transcript, started).await;
        state.end_turn(&res);
        let ev = ChangeEvent {
            event_type: EVENT,
            payload: res,
        };
        let _ = outbound.send(event_envelope(&ev)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_keep_every_char_and_split_on_spaces() {
        assert_eq!(chunks("", 5), Vec::<String>::new());
        assert_eq!(chunks("short", 5), vec!["short"]);
        assert_eq!(
            chunks("hello world again", 8),
            vec!["hello ", "world ", "again"]
        );
        let long = "абвгдежзий";
        let joined: String = chunks(long, 4).concat();
        assert_eq!(joined, long);
        assert!(chunks(long, 4).iter().all(|c| c.chars().count() <= 4));
        let text = "word ".repeat(1000);
        let parts = chunks(&text, MAX_TYPE_CHARS);
        assert_eq!(parts.concat(), text);
        assert!(parts.iter().all(|p| p.chars().count() <= MAX_TYPE_CHARS));
    }
}
