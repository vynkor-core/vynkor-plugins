//! Live listening on top of the listen buffers: interim transcripts and
//! wake phrases.
//!
//! The serve loop must never block on decoding (chunks keep arriving), so
//! [`spawn_decoder`] runs a worker that takes [`Job`]s, decodes them one at
//! a time on the blocking pool with the local sherpa engine, and sends
//! [`Decoded`] results back. The loop feeds every result to [`Live`], which
//! turns it into events to publish:
//!
//! | event (namespaced `plugin.<id>.`) | payload |
//! |---|---|
//! | `stt_text_partial` | `{stream_id, text}` — interim transcript of a `partial_ms` stream; only when the text changed |
//! | `stt_wake_detected` | `{stream_id, phrase, text}` — an utterance on a `wake` stream opened with a wake phrase |
//! | `stt_command` | `{stream_id, text}` — what to do: the rest of the wake utterance, or the next utterance within `STT_PLUGIN_WAKE_ARMED_MS` |
//!
//! Wake state per stream: idle until a wake phrase; a phrase with nothing
//! after it arms the stream, and the next utterance inside the armed window
//! is the command. Utterances without a wake phrase while idle are dropped
//! unheard (nothing is published).

use std::collections::HashMap;

use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::wake;

pub const PARTIAL_EVENT_TYPE: &str = "stt_text_partial";
pub const WAKE_EVENT_TYPE: &str = "stt_wake_detected";
pub const COMMAND_EVENT_TYPE: &str = "stt_command";

pub const DEFAULT_PARTIAL_MS: u32 = 800;
pub const DEFAULT_WAKE_ARMED_MS: u64 = 8_000;

/// Operator configuration (`STT_PLUGIN_WAKE_*`, `STT_PLUGIN_PARTIAL_MS`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveConfig {
    /// Normalized wake phrases; empty = `wake` streams are refused.
    pub wake_phrases: Vec<String>,
    /// How long a bare wake phrase waits for the command.
    pub wake_armed_ms: u64,
    /// Interim transcript cadence for `partial: true` streams.
    pub partial_ms: u32,
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            wake_phrases: Vec::new(),
            wake_armed_ms: DEFAULT_WAKE_ARMED_MS,
            partial_ms: DEFAULT_PARTIAL_MS,
        }
    }
}

impl LiveConfig {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut c = Self::default();
        if let Some(raw) = get("STT_PLUGIN_WAKE_PHRASES") {
            c.wake_phrases = wake::parse_phrases(&raw);
        }
        if let Some(n) = get("STT_PLUGIN_WAKE_ARMED_MS").and_then(|v| v.trim().parse::<u64>().ok())
        {
            c.wake_armed_ms = n.clamp(1_000, 60_000);
        }
        if let Some(n) = get("STT_PLUGIN_PARTIAL_MS").and_then(|v| v.trim().parse::<u32>().ok()) {
            c.partial_ms = n.clamp(200, 10_000);
        }
        c
    }

    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Partial,
    Utterance,
}

#[derive(Debug)]
pub struct Job {
    pub kind: JobKind,
    pub stream_id: u32,
    pub pcm: Vec<i16>,
    pub rate_hz: u32,
    pub language: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    pub kind: JobKind,
    pub stream_id: u32,
    pub text: Result<String, String>,
}

/// Decode function: mono samples, rate, language → text.
pub type DecodeFn = fn(&[i16], u32, Option<&str>) -> Result<String, String>;

/// The local sherpa engine as a [`DecodeFn`].
pub fn sherpa_decode(pcm: &[i16], rate: u32, lang: Option<&str>) -> Result<String, String> {
    crate::provider::sherpa::transcribe_pcm(pcm, rate, lang).map(|r| r.text)
}

/// Start the decode worker. Jobs are decoded in order, one at a time.
pub fn spawn_decoder(
    decode: DecodeFn,
) -> (mpsc::UnboundedSender<Job>, mpsc::UnboundedReceiver<Decoded>) {
    let (job_tx, mut job_rx) = mpsc::unbounded_channel::<Job>();
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Decoded>();
    tokio::spawn(async move {
        while let Some(job) = job_rx.recv().await {
            let (kind, stream_id) = (job.kind, job.stream_id);
            let text = tokio::task::spawn_blocking(move || {
                decode(&job.pcm, job.rate_hz, job.language.as_deref())
            })
            .await
            .unwrap_or_else(|e| Err(format!("decode task failed: {e}")));
            if out_tx
                .send(Decoded {
                    kind,
                    stream_id,
                    text,
                })
                .is_err()
            {
                break;
            }
        }
    });
    (job_tx, out_rx)
}

#[derive(Debug, Default)]
struct StreamLive {
    /// Armed until this time (ms): the next utterance is the command.
    armed_until: Option<u64>,
    last_partial: String,
}

/// Per-stream live state; owned by the serve loop.
#[derive(Debug, Default)]
pub struct Live {
    pub config: LiveConfig,
    streams: HashMap<u32, StreamLive>,
}

impl Live {
    pub fn new(config: LiveConfig) -> Self {
        Self {
            config,
            streams: HashMap::new(),
        }
    }

    /// A stream started or stopped: forget its state.
    pub fn reset(&mut self, stream_id: u32) {
        self.streams.remove(&stream_id);
    }

    /// Events for one decoded job. `still_listening`: the stream was not
    /// stopped while the job decoded (stale partials are dropped; a wake
    /// utterance is still answered, the user said it).
    pub fn on_decoded(
        &mut self,
        d: Decoded,
        still_listening: bool,
        now_ms: u64,
    ) -> Vec<(&'static str, Value)> {
        let text = match d.text {
            Ok(t) => t.trim().to_string(),
            Err(e) => {
                eprintln!("[stt] live decode of stream {} failed: {e}", d.stream_id);
                return Vec::new();
            }
        };
        let st = self.streams.entry(d.stream_id).or_default();
        match d.kind {
            JobKind::Partial => {
                if !still_listening || text.is_empty() || text == st.last_partial {
                    return Vec::new();
                }
                st.last_partial = text.clone();
                vec![(
                    PARTIAL_EVENT_TYPE,
                    json!({"stream_id": d.stream_id, "text": text}),
                )]
            }
            JobKind::Utterance => {
                if text.is_empty() {
                    return Vec::new();
                }
                let armed = st.armed_until.take().is_some_and(|t| now_ms <= t);
                let command = |t: &str| {
                    (
                        COMMAND_EVENT_TYPE,
                        json!({"stream_id": d.stream_id, "text": t}),
                    )
                };
                match wake::find(&text, &self.config.wake_phrases) {
                    Some(m) => {
                        let mut out = vec![(
                            WAKE_EVENT_TYPE,
                            json!({"stream_id": d.stream_id, "phrase": m.phrase, "text": text}),
                        )];
                        if m.rest.is_empty() {
                            st.armed_until = Some(now_ms + self.config.wake_armed_ms);
                        } else {
                            out.push(command(&m.rest));
                        }
                        out
                    }
                    None if armed => vec![command(&text)],
                    None => Vec::new(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live() -> Live {
        Live::new(LiveConfig {
            wake_phrases: wake::parse_phrases("эй вин"),
            wake_armed_ms: 5_000,
            partial_ms: 800,
        })
    }

    fn utt(text: &str) -> Decoded {
        Decoded {
            kind: JobKind::Utterance,
            stream_id: 3,
            text: Ok(text.into()),
        }
    }

    fn types(ev: &[(&'static str, Value)]) -> Vec<&'static str> {
        ev.iter().map(|(t, _)| *t).collect()
    }

    #[test]
    fn wake_with_command_in_one_breath() {
        let mut l = live();
        let ev = l.on_decoded(utt("Эй, вин, включи свет."), true, 0);
        assert_eq!(types(&ev), [WAKE_EVENT_TYPE, COMMAND_EVENT_TYPE]);
        assert_eq!(ev[0].1["phrase"], "эй вин");
        assert_eq!(ev[1].1, json!({"stream_id": 3, "text": "включи свет"}));
        // not armed afterwards
        assert!(l.on_decoded(utt("какая погода"), true, 100).is_empty());
    }

    #[test]
    fn bare_wake_arms_for_the_next_utterance_only_within_the_window() {
        let mut l = live();
        assert_eq!(
            types(&l.on_decoded(utt("эй вин"), true, 0)),
            [WAKE_EVENT_TYPE]
        );
        let ev = l.on_decoded(utt("какая погода"), true, 4_000);
        assert_eq!(
            ev,
            vec![(
                COMMAND_EVENT_TYPE,
                json!({"stream_id": 3, "text": "какая погода"})
            )]
        );
        assert!(
            l.on_decoded(utt("и завтра"), true, 4_500).is_empty(),
            "one command per wake"
        );

        assert_eq!(
            types(&l.on_decoded(utt("эй вин"), true, 10_000)),
            [WAKE_EVENT_TYPE]
        );
        assert!(
            l.on_decoded(utt("поздно"), true, 15_001).is_empty(),
            "armed window expired"
        );
    }

    #[test]
    fn speech_without_wake_and_empty_or_failed_decodes_publish_nothing() {
        let mut l = live();
        assert!(l.on_decoded(utt("просто разговор"), true, 0).is_empty());
        assert!(l.on_decoded(utt("   "), true, 0).is_empty());
        let failed = Decoded {
            kind: JobKind::Utterance,
            stream_id: 3,
            text: Err("no model".into()),
        };
        assert!(l.on_decoded(failed, true, 0).is_empty());
    }

    #[test]
    fn partials_skip_repeats_and_stopped_streams() {
        let mut l = live();
        let p = |t: &str| Decoded {
            kind: JobKind::Partial,
            stream_id: 9,
            text: Ok(t.into()),
        };
        assert_eq!(
            types(&l.on_decoded(p("привет"), true, 0)),
            [PARTIAL_EVENT_TYPE]
        );
        assert!(l.on_decoded(p("привет"), true, 0).is_empty());
        assert_eq!(
            l.on_decoded(p("привет мир"), true, 0)[0].1["text"],
            "привет мир"
        );
        assert!(l.on_decoded(p("привет мир и"), false, 0).is_empty());
    }

    #[test]
    fn config_from_env_clamps() {
        let c = LiveConfig::from_lookup(|k| match k {
            "STT_PLUGIN_WAKE_PHRASES" => Some("Эй Вин, Hey Vyn".into()),
            "STT_PLUGIN_WAKE_ARMED_MS" => Some("10".into()),
            "STT_PLUGIN_PARTIAL_MS" => Some("999999".into()),
            _ => None,
        });
        assert_eq!(c.wake_phrases, ["эй вин", "hey vyn"]);
        assert_eq!((c.wake_armed_ms, c.partial_ms), (1_000, 10_000));
    }

    #[tokio::test]
    async fn decoder_runs_jobs_in_order() {
        fn fake(pcm: &[i16], _: u32, _: Option<&str>) -> Result<String, String> {
            Ok(format!("{} samples", pcm.len()))
        }
        let (tx, mut rx) = spawn_decoder(fake);
        for n in [1usize, 2, 3] {
            tx.send(Job {
                kind: JobKind::Utterance,
                stream_id: 1,
                pcm: vec![0; n],
                rate_hz: 16_000,
                language: None,
            })
            .unwrap();
        }
        for n in [1, 2, 3] {
            assert_eq!(
                rx.recv().await.unwrap().text.unwrap(),
                format!("{n} samples")
            );
        }
    }

    /// Real model, real speech: `STT_TEST_WAVS` = comma-separated mono WAVs
    /// spoken as one conversation (e.g. "эй вин, какая погода", "эй вин",
    /// "включи свет", "просто разговор"), with `STT_PLUGIN_LOCAL_MODEL_*`
    /// pointing at a sherpa model. Prints every event; run with
    /// `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_model_wake_conversation() {
        let wavs = std::env::var("STT_TEST_WAVS").expect("STT_TEST_WAVS");
        let phrases = std::env::var("STT_PLUGIN_WAKE_PHRASES").unwrap_or("эй вин".into());
        let mut l = Live::new(LiveConfig {
            wake_phrases: wake::parse_phrases(&phrases),
            ..LiveConfig::default()
        });
        let cfg = crate::vad::VadConfig::default();
        let mut events = Vec::new();
        let mut rate = 0;
        let feed =
            |pcm: &[i16], rate: u32, l: &mut Live, events: &mut Vec<(&'static str, Value)>| {
                let chunk = (rate / 10) as usize;
                for c in pcm.chunks(chunk) {
                    let bytes: Vec<u8> = c.iter().flat_map(|s| s.to_le_bytes()).collect();
                    let o = crate::listen::push(31, rate, 1, &bytes, &cfg).unwrap();
                    if let Some(u) = o.utterance {
                        let d = Decoded {
                            kind: JobKind::Utterance,
                            stream_id: 31,
                            text: sherpa_decode(&u, rate, None),
                        };
                        println!(
                            "utterance {:.2}s -> {:?}",
                            u.len() as f32 / rate as f32,
                            d.text
                        );
                        events.extend(l.on_decoded(d, true, 0));
                    }
                }
            };
        for (n, path) in wavs.split(',').enumerate() {
            let raw = std::fs::read(path).unwrap();
            let (pcm, r, _) = crate::provider::sherpa::parse_wav(&raw).unwrap();
            if n == 0 {
                rate = r;
                crate::listen::start_with(
                    31,
                    rate,
                    1,
                    None,
                    crate::listen::StreamOptions {
                        partial_ms: 0,
                        wake: true,
                    },
                )
                .unwrap();
            }
            assert_eq!(r, rate);
            feed(
                &vec![0i16; rate as usize * 8 / 5],
                rate,
                &mut l,
                &mut events,
            );
            feed(&pcm, rate, &mut l, &mut events);
        }
        feed(&vec![0i16; 2 * rate as usize], rate, &mut l, &mut events);
        crate::listen::discard(31).unwrap();
        for e in &events {
            println!("{} {}", e.0, e.1);
        }
    }
}
