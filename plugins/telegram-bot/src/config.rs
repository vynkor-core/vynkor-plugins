//! Operator configuration from `TELEGRAM_BOT_PLUGIN_*` env vars.

use std::collections::BTreeSet;

/// Handle of the bot token: looked up in the `secrets` vault first
/// (`secret_get {name: TOKEN_HANDLE}`), then as an env var of the same name.
pub const TOKEN_HANDLE: &str = "TELEGRAM_BOT_PLUGIN_TOKEN";
pub const ALLOWED_CHATS_ENV: &str = "TELEGRAM_BOT_PLUGIN_ALLOWED_CHATS";
pub const API_BASE_ENV: &str = "TELEGRAM_BOT_PLUGIN_API_BASE";
pub const POLL_TIMEOUT_ENV: &str = "TELEGRAM_BOT_PLUGIN_POLL_TIMEOUT_S";
pub const MAX_STEPS_ENV: &str = "TELEGRAM_BOT_PLUGIN_MAX_STEPS";
pub const GOAL_TIMEOUT_ENV: &str = "TELEGRAM_BOT_PLUGIN_GOAL_TIMEOUT_MS";
pub const STT_PROVIDER_ENV: &str = "TELEGRAM_BOT_PLUGIN_STT_PROVIDER";
pub const STT_KEY_ENV: &str = "TELEGRAM_BOT_PLUGIN_STT_API_KEY_ENV";
pub const STT_LANGUAGE_ENV: &str = "TELEGRAM_BOT_PLUGIN_STT_LANGUAGE";
pub const VOICE_REPLY_ENV: &str = "TELEGRAM_BOT_PLUGIN_VOICE_REPLY";
pub const VOICE_ENV: &str = "TELEGRAM_BOT_PLUGIN_VOICE";
pub const TTS_KEY_ENV: &str = "TELEGRAM_BOT_PLUGIN_TTS_API_KEY_ENV";

/// Answer voice notes with a voice note too (`tts_synthesize`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceReply {
    /// `tts` provider: sherpa, openai or elevenlabs.
    pub provider: String,
    pub voice: String,
    /// Handle of the cloud key; `None` for sherpa.
    pub api_key_env: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttProvider {
    /// Local sherpa; Telegram's OGG/Opus is converted to WAV with ffmpeg.
    Sherpa,
    /// OpenAI audio; takes OGG as-is.
    OpenAi { api_key_env: String },
    /// Voice notes are answered with a hint to type instead.
    Off,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Default-deny: only these chat ids may talk to the agent.
    pub allowed_chats: BTreeSet<i64>,
    pub api_base: String,
    pub poll_timeout_s: u32,
    pub max_steps: u32,
    pub goal_timeout_ms: u32,
    pub stt: SttProvider,
    pub stt_language: Option<String>,
    /// `None`: replies are text only.
    pub voice_reply: Option<VoiceReply>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            allowed_chats: BTreeSet::new(),
            api_base: "https://api.telegram.org".into(),
            poll_timeout_s: 25,
            max_steps: 6,
            goal_timeout_ms: 180_000,
            stt: SttProvider::Sherpa,
            stt_language: None,
            voice_reply: None,
        }
    }
}

/// Parse `"123, -100456"` into chat ids; any bad entry fails the whole
/// list so a typo can't silently drop a chat (or widen nothing).
pub fn parse_chats(raw: &str) -> Result<BTreeSet<i64>, String> {
    raw.split([',', ' ', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<i64>()
                .map_err(|_| format!("{ALLOWED_CHATS_ENV}: '{s}' is not a chat id"))
        })
        .collect()
}

impl Config {
    /// Read config through `get` (process env in production). Returns the
    /// config plus warnings for values that fell back to defaults.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let mut cfg = Self::default();
        let get = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        if let Some(raw) = get(ALLOWED_CHATS_ENV) {
            match parse_chats(&raw) {
                Ok(set) => cfg.allowed_chats = set,
                Err(e) => warnings.push(format!("{e}; no chat is allowed")),
            }
        }
        if let Some(base) = get(API_BASE_ENV) {
            if base.starts_with("https://") || base.starts_with("http://") {
                cfg.api_base = base.trim_end_matches('/').to_string();
            } else {
                warnings.push(format!(
                    "{API_BASE_ENV} must be an http(s) URL; using default"
                ));
            }
        }
        let num = |k: &str, lo: u32, hi: u32, warnings: &mut Vec<String>| -> Option<u32> {
            let raw = get(k)?;
            match raw.parse::<u32>() {
                Ok(n) if (lo..=hi).contains(&n) => Some(n),
                _ => {
                    warnings.push(format!("{k}={raw} out of range {lo}..={hi}; using default"));
                    None
                }
            }
        };
        if let Some(n) = num(POLL_TIMEOUT_ENV, 1, 50, &mut warnings) {
            cfg.poll_timeout_s = n;
        }
        if let Some(n) = num(MAX_STEPS_ENV, 1, 16, &mut warnings) {
            cfg.max_steps = n;
        }
        if let Some(n) = num(GOAL_TIMEOUT_ENV, 1_000, 900_000, &mut warnings) {
            cfg.goal_timeout_ms = n;
        }
        cfg.stt = match get(STT_PROVIDER_ENV).as_deref() {
            None | Some("sherpa") => SttProvider::Sherpa,
            Some("off") => SttProvider::Off,
            Some("openai") => match get(STT_KEY_ENV) {
                Some(handle) => SttProvider::OpenAi {
                    api_key_env: handle,
                },
                None => {
                    warnings.push(format!(
                        "{STT_PROVIDER_ENV}=openai needs {STT_KEY_ENV}; voice notes off"
                    ));
                    SttProvider::Off
                }
            },
            Some(other) => {
                warnings.push(format!(
                    "{STT_PROVIDER_ENV}='{other}' unknown (sherpa/openai/off); using sherpa"
                ));
                SttProvider::Sherpa
            }
        };
        cfg.stt_language = get(STT_LANGUAGE_ENV);
        cfg.voice_reply = match get(VOICE_REPLY_ENV).as_deref() {
            None | Some("off") => None,
            Some(p @ ("sherpa" | "openai" | "elevenlabs")) => {
                let key = get(TTS_KEY_ENV);
                match get(VOICE_ENV) {
                    None => {
                        warnings.push(format!(
                            "{VOICE_REPLY_ENV}={p} needs {VOICE_ENV}; voice replies off"
                        ));
                        None
                    }
                    Some(_) if p != "sherpa" && key.is_none() => {
                        warnings.push(format!(
                            "{VOICE_REPLY_ENV}={p} needs {TTS_KEY_ENV}; voice replies off"
                        ));
                        None
                    }
                    Some(voice) => Some(VoiceReply {
                        provider: p.to_string(),
                        voice,
                        api_key_env: key.filter(|_| p != "sherpa"),
                    }),
                }
            }
            Some(other) => {
                warnings.push(format!(
                    "{VOICE_REPLY_ENV}='{other}' unknown (off/sherpa/openai/elevenlabs); voice replies off"
                ));
                None
            }
        };
        (cfg, warnings)
    }

    pub fn from_env() -> (Self, Vec<String>) {
        Self::from_lookup(|k| std::env::var(k).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> (Config, Vec<String>) {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn defaults_deny_every_chat() {
        let (c, w) = cfg(&[]);
        assert!(c.allowed_chats.is_empty());
        assert!(w.is_empty());
        assert_eq!(c.stt, SttProvider::Sherpa);
    }

    #[test]
    fn chat_list_parses_and_a_typo_allows_nothing() {
        let (c, _) = cfg(&[(ALLOWED_CHATS_ENV, "123, -100456;789")]);
        assert_eq!(
            c.allowed_chats.into_iter().collect::<Vec<_>>(),
            vec![-100456, 123, 789]
        );
        let (c, w) = cfg(&[(ALLOWED_CHATS_ENV, "123,abc")]);
        assert!(c.allowed_chats.is_empty());
        assert!(w[0].contains("'abc'"), "{w:?}");
    }

    #[test]
    fn ranges_and_providers_fall_back_with_warnings() {
        let (c, w) = cfg(&[
            (POLL_TIMEOUT_ENV, "99"),
            (MAX_STEPS_ENV, "4"),
            (STT_PROVIDER_ENV, "openai"),
            (API_BASE_ENV, "ftp://x"),
        ]);
        assert_eq!(c.poll_timeout_s, 25);
        assert_eq!(c.max_steps, 4);
        assert_eq!(c.stt, SttProvider::Off, "openai without a key handle");
        assert_eq!(w.len(), 3, "{w:?}");
        let (c, _) = cfg(&[
            (STT_PROVIDER_ENV, "openai"),
            (STT_KEY_ENV, "OPENAI_API_KEY"),
        ]);
        assert_eq!(
            c.stt,
            SttProvider::OpenAi {
                api_key_env: "OPENAI_API_KEY".into()
            }
        );
    }

    #[test]
    fn voice_reply_needs_a_voice_and_cloud_needs_a_key() {
        let cfg = |pairs: &[(&str, &str)]| {
            let pairs: Vec<(String, String)> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            Config::from_lookup(move |k| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
        };
        assert_eq!(cfg(&[]).0.voice_reply, None);
        let (c, w) = cfg(&[(VOICE_REPLY_ENV, "sherpa")]);
        assert_eq!((c.voice_reply, w.len()), (None, 1));
        let (c, _) = cfg(&[
            (VOICE_REPLY_ENV, "sherpa"),
            (VOICE_ENV, "sid:3"),
            (TTS_KEY_ENV, "K"),
        ]);
        let v = c.voice_reply.unwrap();
        assert_eq!(
            (v.provider.as_str(), v.voice.as_str(), v.api_key_env),
            ("sherpa", "sid:3", None)
        );
        let (c, w) = cfg(&[(VOICE_REPLY_ENV, "openai"), (VOICE_ENV, "alloy")]);
        assert_eq!((c.voice_reply, w.len()), (None, 1));
        let (c, _) = cfg(&[
            (VOICE_REPLY_ENV, "openai"),
            (VOICE_ENV, "alloy"),
            (TTS_KEY_ENV, "OPENAI_KEY"),
        ]);
        assert_eq!(
            c.voice_reply.unwrap().api_key_env.as_deref(),
            Some("OPENAI_KEY")
        );
        let (c, w) = cfg(&[(VOICE_REPLY_ENV, "loud")]);
        assert_eq!((c.voice_reply, w.len()), (None, 1));
    }
}
