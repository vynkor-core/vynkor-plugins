//! Update handling: allowlist, text/voice → agent goal → reply, and
//! confirmation gates as inline buttons.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine;
use serde_json::{json, Value};

use crate::api::{ApiError, BotApi};
use crate::config::{Config, SttProvider, ALLOWED_CHATS_ENV};
use crate::kernel::Kernel;

const STT_TIMEOUT_MS: u32 = 90_000;
const RPC_TIMEOUT_MS: u32 = 15_000;
const TTS_TIMEOUT_MS: u32 = 60_000;
/// `tts_synthesize` takes at most this many chars.
const MAX_TTS_CHARS: usize = 4000;
/// A session id `chats` has never issued: `chat_session_resolve` opens a
/// new session for it. Sent for a chat with no known session, so a chat
/// never lands in the machine's latest chat session (someone else's thread,
/// or the desktop's) after a restart or `/new`.
pub const FRESH_SESSION: &str = "new";

/// OGG/Opus → WAV for local STT. Real impl spawns ffmpeg ([`crate::audio`]).
#[async_trait]
pub trait Transcoder: Send + Sync {
    async fn ogg_to_wav(&self, ogg: &[u8]) -> Result<Vec<u8>, String>;
    async fn to_voice_ogg(&self, audio: &[u8]) -> Result<Vec<u8>, String>;
}

pub struct Ffmpeg;

#[async_trait]
impl Transcoder for Ffmpeg {
    async fn ogg_to_wav(&self, ogg: &[u8]) -> Result<Vec<u8>, String> {
        crate::audio::ogg_to_wav(ogg).await
    }

    async fn to_voice_ogg(&self, audio: &[u8]) -> Result<Vec<u8>, String> {
        crate::audio::to_voice_ogg(audio).await
    }
}

#[derive(Debug, Default, Clone)]
struct State {
    /// Telegram chat → agent `chats` session, so each chat keeps its thread.
    sessions: HashMap<i64, String>,
    offset: i64,
    username: Option<String>,
    last_error: Option<String>,
    messages: u64,
    voice_notes: u64,
    goals: u64,
    rejected: u64,
}

pub struct Bot {
    kernel: Arc<dyn Kernel>,
    cfg: Config,
    token: String,
    transcoder: Arc<dyn Transcoder>,
    state: Mutex<State>,
    /// Where the chat → session map survives restarts (`sessions.json` in
    /// the plugin's data dir); `None` keeps it in memory only.
    store: Option<PathBuf>,
}

fn load_sessions(path: &Path) -> HashMap<i64, String> {
    let Ok(raw) = std::fs::read(path) else {
        return HashMap::new();
    };
    let map: HashMap<String, String> = serde_json::from_slice(&raw).unwrap_or_default();
    map.into_iter()
        .filter_map(|(k, v)| Some((k.parse().ok()?, v)))
        .filter(|(_, v): &(i64, String)| valid_session_id(v))
        .collect()
}

fn save_sessions(path: &Path, sessions: &HashMap<i64, String>) -> std::io::Result<()> {
    let map: std::collections::BTreeMap<String, &String> =
        sessions.iter().map(|(k, v)| (k.to_string(), v)).collect();
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&map)?)?;
    std::fs::rename(&tmp, path)
}

/// Goal ids land in `callback_data` (≤ 64 bytes) and come back from the
/// user's client; only accept the agent's id charset.
fn valid_goal_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 60
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `chats` session ids: the agent accepts `[0-9A-Za-z_-]{1,64}`.
fn valid_session_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl Bot {
    pub fn new(
        kernel: Arc<dyn Kernel>,
        cfg: Config,
        token: String,
        transcoder: Arc<dyn Transcoder>,
    ) -> Self {
        Self {
            kernel,
            cfg,
            token,
            transcoder,
            state: Mutex::new(State::default()),
            store: None,
        }
    }

    /// Keep the chat → session map in `path` (loaded now, saved on change).
    pub fn with_session_store(mut self, path: PathBuf) -> Self {
        self.state.get_mut().unwrap().sessions = load_sessions(&path);
        self.store = Some(path);
        self
    }

    fn set_session(&self, chat_id: i64, session: Option<&str>) {
        let mut st = self.state.lock().unwrap();
        let changed = match session {
            Some(sid) => st.sessions.insert(chat_id, sid.to_string()).as_deref() != Some(sid),
            None => st.sessions.remove(&chat_id).is_some(),
        };
        if let (true, Some(path)) = (changed, &self.store) {
            if let Err(e) = save_sessions(path, &st.sessions) {
                st.last_error = Some(format!("saving chat sessions: {e}"));
            }
        }
    }

    pub fn api(&self) -> BotApi<'_> {
        BotApi::new(self.kernel.as_ref(), &self.cfg.api_base, &self.token)
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    fn note_error(&self, e: &str) {
        self.state.lock().unwrap().last_error = Some(e.to_string());
    }

    /// `getMe`; remembers the username for status.
    pub async fn hello(&self) -> Result<String, ApiError> {
        let me = self.api().get_me().await?;
        let name = me["username"].as_str().unwrap_or_default().to_string();
        self.state.lock().unwrap().username = Some(name.clone());
        Ok(name)
    }

    /// One long poll. Advances the offset past everything returned, so an
    /// update that crashes its handler is never redelivered in a loop.
    pub async fn fetch(&self) -> Result<Vec<Value>, ApiError> {
        let offset = self.state.lock().unwrap().offset;
        let updates = self
            .api()
            .get_updates(offset, self.cfg.poll_timeout_s)
            .await?;
        if let Some(max) = updates.iter().filter_map(|u| u["update_id"].as_i64()).max() {
            let mut st = self.state.lock().unwrap();
            st.offset = st.offset.max(max + 1);
        }
        Ok(updates)
    }

    pub fn status(&self, polling: bool) -> Value {
        let st = self.state.lock().unwrap();
        json!({
            "polling": polling,
            "username": st.username,
            "allowed_chats": self.cfg.allowed_chats.len(),
            "stt": match &self.cfg.stt {
                SttProvider::Sherpa => "sherpa",
                SttProvider::OpenAi { .. } => "openai",
                SttProvider::Off => "off",
            },
            "messages": st.messages,
            "voice_notes": st.voice_notes,
            "goals": st.goals,
            "rejected": st.rejected,
            "last_error": st.last_error,
        })
    }

    pub fn is_allowed(&self, chat_id: i64) -> bool {
        self.cfg.allowed_chats.contains(&chat_id)
    }

    /// Handle one update end to end. Errors are reported into the chat (when
    /// it is allowed) and kept as `last_error`; nothing propagates.
    pub async fn handle_update(&self, update: &Value) {
        if let Some(msg) = update.get("message") {
            self.on_message(msg).await;
        } else if let Some(cq) = update.get("callback_query") {
            self.on_callback(cq).await;
        }
    }

    async fn on_message(&self, msg: &Value) {
        let Some(chat_id) = msg["chat"]["id"].as_i64() else {
            return;
        };
        if !self.is_allowed(chat_id) {
            self.state.lock().unwrap().rejected += 1;
            // Answer only in private chats: tells the owner which id to
            // allow, without the bot chattering in groups it was added to.
            if msg["chat"]["type"].as_str() == Some("private") {
                let _ = self
                    .api()
                    .send_text(
                        chat_id,
                        &format!(
                            "This bot is private. Your chat id is {chat_id}; add it to \
                             {ALLOWED_CHATS_ENV} to talk to it."
                        ),
                        None,
                    )
                    .await;
            }
            return;
        }
        self.state.lock().unwrap().messages += 1;

        let prompt = if let Some(text) = msg["text"].as_str() {
            let text = text.trim();
            if text == "/start" || text == "/help" {
                self.reply(
                    chat_id,
                    "Send me a message or a voice note and I'll hand it to the agent. \
                     /new starts a fresh conversation.",
                )
                .await;
                return;
            }
            if text == "/new" {
                self.set_session(chat_id, None);
                self.reply(chat_id, "Started a new conversation.").await;
                return;
            }
            (text.to_string(), false)
        } else if let Some(file_id) = msg["voice"]["file_id"]
            .as_str()
            .or(msg["audio"]["file_id"].as_str())
        {
            self.state.lock().unwrap().voice_notes += 1;
            match self.transcribe(chat_id, file_id).await {
                Ok(Some(text)) => (text, true),
                Ok(None) => return,
                Err(e) => return self.fail(chat_id, &e).await,
            }
        } else {
            self.reply(chat_id, "I understand text and voice notes.")
                .await;
            return;
        };
        let (prompt, voice) = prompt;
        if prompt.is_empty() {
            return;
        }
        self.run_goal(chat_id, &prompt, voice).await;
    }

    /// Voice note → transcript. `Ok(None)` = already answered (STT off,
    /// silence), nothing more to do.
    async fn transcribe(&self, chat_id: i64, file_id: &str) -> Result<Option<String>, String> {
        let (provider, api_key_env) = match &self.cfg.stt {
            SttProvider::Off => {
                self.reply(chat_id, "Voice notes are turned off; please type instead.")
                    .await;
                return Ok(None);
            }
            SttProvider::Sherpa => ("sherpa", None),
            SttProvider::OpenAi { api_key_env } => ("openai", Some(api_key_env.clone())),
        };
        self.api().typing(chat_id).await;
        let ogg = self
            .api()
            .download(file_id)
            .await
            .map_err(|e| e.to_string())?;
        let (audio, format) = if provider == "sherpa" {
            (self.transcoder.ogg_to_wav(&ogg).await?, "wav")
        } else {
            (ogg, "ogg")
        };
        let mut params = json!({
            "provider": provider,
            "audio_base64": base64::engine::general_purpose::STANDARD.encode(&audio),
            "format": format,
            "timeout_ms": 60_000,
        });
        if let Some(handle) = api_key_env {
            params["api_key_env"] = json!(handle);
        }
        if let Some(lang) = &self.cfg.stt_language {
            params["language"] = json!(lang);
        }
        let out = self
            .kernel
            .call("stt_transcribe", params, STT_TIMEOUT_MS)
            .await
            .map_err(|e| format!("transcription failed: {e}"))?;
        let text = out["text"].as_str().unwrap_or_default().trim().to_string();
        if text.is_empty() {
            self.reply(chat_id, "I couldn't make out any words in that voice note.")
                .await;
            return Ok(None);
        }
        self.reply(chat_id, &format!("🎤 {text}")).await;
        Ok(Some(text))
    }

    async fn run_goal(&self, chat_id: i64, prompt: &str, voice: bool) {
        self.api().typing(chat_id).await;
        let mut params = json!({
            "goal": prompt,
            "kind": "chat",
            "source": "telegram",
            "max_steps": self.cfg.max_steps,
        });
        let sid = self.state.lock().unwrap().sessions.get(&chat_id).cloned();
        params["session_id"] = json!(sid.as_deref().unwrap_or(FRESH_SESSION));
        self.state.lock().unwrap().goals += 1;
        match self
            .kernel
            .call("goal_start", params, self.cfg.goal_timeout_ms)
            .await
        {
            Ok(goal) => self.report_goal(chat_id, &goal, voice).await,
            Err(e) => self.fail(chat_id, &format!("agent unavailable: {e}")).await,
        }
    }

    /// `voice`: the request was a voice note, so a completed answer is also
    /// spoken back when voice replies are on.
    async fn report_goal(&self, chat_id: i64, goal: &Value, voice: bool) {
        if let Some(sid) = goal["session_id"]
            .as_str()
            .filter(|s| valid_session_id(s) && *s != FRESH_SESSION)
        {
            self.set_session(chat_id, Some(sid));
        }
        let id = goal["id"].as_str().unwrap_or_default();
        let answer = goal["final_answer"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match goal["status"].as_str().unwrap_or_default() {
            "completed" => {
                self.reply(chat_id, answer.unwrap_or("Done.")).await;
                if let (true, Some(text)) = (voice, answer) {
                    self.speak(chat_id, text).await;
                }
            }
            "needs_confirmation" if valid_goal_id(id) => {
                let tool = match goal["pending_tool"].as_str() {
                    Some(t) => t.to_string(),
                    // goal_resume's reply has no pending_tool; ask goal_get.
                    None => self
                        .kernel
                        .call("goal_get", json!({"id": id}), RPC_TIMEOUT_MS)
                        .await
                        .ok()
                        .and_then(|g| g["goal"]["pending_tool"].as_str().map(str::to_string))
                        .unwrap_or_else(|| "an action".into()),
                };
                let target = goal["approval_step"]
                    .as_u64()
                    .map_or_else(|| id.to_string(), |step| format!("{id}:{step}"));
                let keyboard = json!({"inline_keyboard": [[
                    {"text": "✅ Allow", "callback_data": format!("y:{target}")},
                    {"text": "❌ Deny", "callback_data": format!("n:{target}")},
                ]]});
                let text = format!("The agent wants to run {tool}. Allow it?");
                if let Err(e) = self.api().send_text(chat_id, &text, Some(keyboard)).await {
                    self.note_error(&e.message);
                }
            }
            "declined" => self.reply(chat_id, "Declined; nothing was run.").await,
            "max_steps_reached" => {
                self.reply(
                    chat_id,
                    answer.unwrap_or("I ran out of steps before finishing."),
                )
                .await
            }
            other => {
                let err = goal["error"].as_str().unwrap_or(other);
                self.fail(chat_id, &format!("the goal ended with {other}: {err}"))
                    .await
            }
        }
    }

    async fn on_callback(&self, cq: &Value) {
        let cq_id = cq["id"].as_str().unwrap_or_default();
        let chat_id = cq["message"]["chat"]["id"].as_i64();
        let message_id = cq["message"]["message_id"].as_i64();
        let (Some(chat_id), Some(message_id)) = (chat_id, message_id) else {
            self.api()
                .answer_callback(cq_id, "This button expired.")
                .await;
            return;
        };
        if !self.is_allowed(chat_id) {
            self.state.lock().unwrap().rejected += 1;
            self.api().answer_callback(cq_id, "Not allowed.").await;
            return;
        }
        let data = cq["data"].as_str().unwrap_or_default();
        let parsed = data.split_once(':').and_then(|(decision, target)| {
            let approve = match decision {
                "y" => true,
                "n" => false,
                _ => return None,
            };
            let (id, step) = match target.split_once(':') {
                Some((id, raw)) => (id, Some(raw.parse::<u32>().ok().filter(|n| *n > 0)?)),
                None => (target, None),
            };
            valid_goal_id(id).then_some((approve, id, step))
        });
        let (approve, goal_id, approval_step) = match parsed {
            Some(value) => value,
            _ => {
                self.api().answer_callback(cq_id, "Unknown button.").await;
                return;
            }
        };
        self.api()
            .answer_callback(cq_id, if approve { "Allowed" } else { "Denied" })
            .await;
        self.api().clear_keyboard(chat_id, message_id).await;
        self.api().typing(chat_id).await;
        match self
            .kernel
            .call(
                "goal_resume",
                json!({"id": goal_id, "approve": approve, "approval_step": approval_step}),
                self.cfg.goal_timeout_ms,
            )
            .await
        {
            Ok(goal) => self.report_goal(chat_id, &goal, false).await,
            Err(e) => {
                self.fail(chat_id, &format!("could not resume the goal: {e}"))
                    .await
            }
        }
    }

    /// Voice reply after the text one: `tts_synthesize` → OGG/Opus →
    /// `sendVoice`. Failures are only noted; the text answer is already out.
    async fn speak(&self, chat_id: i64, text: &str) {
        let Some(v) = &self.cfg.voice_reply else {
            return;
        };
        let text: String = text.chars().take(MAX_TTS_CHARS).collect();
        let mut params = json!({"provider": v.provider, "voice": v.voice, "text": text});
        if let Some(key) = &v.api_key_env {
            params["api_key_env"] = json!(key);
        }
        let result = async {
            let out = self
                .kernel
                .call("tts_synthesize", params, TTS_TIMEOUT_MS)
                .await
                .map_err(|e| format!("tts_synthesize: {e}"))?;
            let audio = base64::engine::general_purpose::STANDARD
                .decode(out["audio_base64"].as_str().unwrap_or_default())
                .map_err(|e| format!("tts_synthesize returned bad base64: {e}"))?;
            let ogg = self.transcoder.to_voice_ogg(&audio).await?;
            self.api()
                .send_voice(chat_id, &ogg)
                .await
                .map_err(|e| e.message)
        }
        .await;
        if let Err(e) = result {
            self.note_error(&format!("voice reply: {}", self.api().redact(&e)));
        }
    }

    async fn reply(&self, chat_id: i64, text: &str) {
        if let Err(e) = self.api().send_text(chat_id, text, None).await {
            self.note_error(&e.message);
        }
    }

    async fn fail(&self, chat_id: i64, err: &str) {
        let err = self.api().redact(err);
        self.note_error(&err);
        self.reply(chat_id, &format!("⚠️ {err}")).await;
    }

    /// `tgbot_send`: proactive message to an allowed chat.
    pub async fn send(&self, chat_id: i64, text: &str) -> Result<(), String> {
        if !self.is_allowed(chat_id) {
            return Err(format!(
                "ERR_TGBOT_CHAT_NOT_ALLOWED: chat {chat_id} is not in {ALLOWED_CHATS_ENV}"
            ));
        }
        self.api()
            .send_text(chat_id, text, None)
            .await
            .map_err(|e| format!("ERR_TGBOT_API: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::fake::FakeKernel;

    struct StubWav;

    #[async_trait]
    impl Transcoder for StubWav {
        async fn ogg_to_wav(&self, ogg: &[u8]) -> Result<Vec<u8>, String> {
            assert_eq!(ogg, b"OggS");
            Ok(b"RIFF".to_vec())
        }

        async fn to_voice_ogg(&self, audio: &[u8]) -> Result<Vec<u8>, String> {
            assert_eq!(audio, b"WAVE-AUDIO");
            Ok(b"OggS-voice".to_vec())
        }
    }

    fn bot(k: Arc<FakeKernel>, stt: SttProvider) -> Bot {
        let cfg = Config {
            allowed_chats: [42].into_iter().collect(),
            stt,
            ..Config::default()
        };
        Bot::new(k, cfg, "123:SECRET".into(), Arc::new(StubWav))
    }

    fn text_update(chat: i64, text: &str) -> Value {
        json!({"update_id": 1, "message": {"message_id": 5, "chat": {"id": chat, "type": "private"}, "text": text}})
    }

    fn sent_texts(k: &FakeKernel) -> Vec<String> {
        k.api_bodies("sendMessage")
            .iter()
            .map(|b| b["text"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    #[tokio::test]
    async fn text_runs_a_chat_goal_and_keeps_the_session() {
        let k = Arc::new(FakeKernel::default());
        k.on("goal_start", |p| {
            Ok(json!({"id": "g1", "status": "completed", "final_answer": format!("echo: {}", p["goal"]), "session_id": "s-9"}))
        });
        let b = bot(k.clone(), SttProvider::Sherpa);
        b.handle_update(&text_update(42, "what's the weather"))
            .await;
        b.handle_update(&text_update(42, "and tomorrow?")).await;
        let calls = k.calls_of("goal_start");
        assert_eq!(calls[0]["kind"], "chat");
        assert_eq!(calls[0]["source"], "telegram");
        assert_eq!(
            calls[0]["session_id"], FRESH_SESSION,
            "an unknown chat never inherits the machine's latest session"
        );
        assert_eq!(
            calls[1]["session_id"], "s-9",
            "second turn continues the thread"
        );
        assert_eq!(
            sent_texts(&k),
            vec!["echo: \"what's the weather\"", "echo: \"and tomorrow?\""]
        );
    }

    #[tokio::test]
    async fn sessions_survive_a_restart_and_new_starts_over() {
        let dir = std::env::temp_dir().join(format!("tgbot-sessions-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.json");
        let _ = std::fs::remove_file(&path);
        let k = Arc::new(FakeKernel::default());
        k.on("goal_start", |p| {
            let sid = if p["session_id"] == FRESH_SESSION {
                "s-new"
            } else {
                p["session_id"].as_str().unwrap()
            };
            Ok(json!({"id": "g", "status": "completed", "final_answer": "ok", "session_id": sid}))
        });

        let b = bot(k.clone(), SttProvider::Sherpa).with_session_store(path.clone());
        b.handle_update(&text_update(42, "hi")).await;
        drop(b);
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, json!({"42": "s-new"}));

        // restart: the chat picks up its own thread
        let b = bot(k.clone(), SttProvider::Sherpa).with_session_store(path.clone());
        b.handle_update(&text_update(42, "again")).await;
        assert_eq!(k.calls_of("goal_start")[1]["session_id"], "s-new");

        b.handle_update(&text_update(42, "/new")).await;
        assert_eq!(
            sent_texts(&k).last().unwrap(),
            "Started a new conversation."
        );
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, json!({}));
        b.handle_update(&text_update(42, "fresh")).await;
        assert_eq!(k.calls_of("goal_start")[2]["session_id"], FRESH_SESSION);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn voice_note_gets_a_voice_reply_when_enabled_and_text_does_not() {
        let k = Arc::new(FakeKernel::default());
        k.on_api(
            "getFile",
            json!({"file_path": "voice/a.oga", "file_size": 4}),
        );
        k.on("download", |_| {
            Ok(json!({"status": 200, "body": "OggS", "body_encoding": "utf8"}))
        });
        k.on("stt_transcribe", |_| Ok(json!({"text": "what time is it"})));
        k.on("goal_start", |_| {
            Ok(json!({"id": "g", "status": "completed", "final_answer": "Noon."}))
        });
        k.on("tts_synthesize", |p| {
            assert_eq!(p["provider"], "sherpa");
            assert_eq!(p["voice"], "sid:3");
            assert_eq!(p["text"], "Noon.");
            assert!(p.get("api_key_env").is_none());
            Ok(json!({"format": "wav", "audio_base64": "V0FWRS1BVURJTw=="}))
        });
        k.on_api("sendVoice", json!({}));
        let cfg = Config {
            allowed_chats: [42].into_iter().collect(),
            voice_reply: Some(crate::config::VoiceReply {
                provider: "sherpa".into(),
                voice: "sid:3".into(),
                api_key_env: None,
            }),
            ..Config::default()
        };
        let b = Bot::new(k.clone(), cfg, "123:SECRET".into(), Arc::new(StubWav));
        let upd = json!({"update_id": 3, "message": {"chat": {"id": 42, "type": "private"}, "voice": {"file_id": "F"}}});
        b.handle_update(&upd).await;
        assert_eq!(sent_texts(&k).last().unwrap(), "Noon.");
        let sent = k.calls_of("api:sendVoice");
        assert_eq!(sent.len(), 1);
        let parts = sent[0]["multipart"].as_array().unwrap();
        assert_eq!(parts[0], json!({"name": "chat_id", "value": "42"}));
        assert_eq!(parts[1]["name"], "voice");
        assert_eq!(parts[1]["content_type"], "audio/ogg");
        assert_eq!(parts[1]["file_base64"], "T2dnUy12b2ljZQ==");

        b.handle_update(&text_update(42, "and now?")).await;
        assert_eq!(
            k.calls_of("api:sendVoice").len(),
            1,
            "typed questions get text only"
        );
        assert_eq!(k.calls_of("tts_synthesize").len(), 1);
    }

    #[tokio::test]
    async fn a_failed_voice_reply_keeps_the_text_and_notes_the_error() {
        let k = Arc::new(FakeKernel::default());
        k.on_api(
            "getFile",
            json!({"file_path": "voice/a.oga", "file_size": 4}),
        );
        k.on("download", |_| {
            Ok(json!({"status": 200, "body": "OggS", "body_encoding": "utf8"}))
        });
        k.on("stt_transcribe", |_| Ok(json!({"text": "hi"})));
        k.on("goal_start", |_| {
            Ok(json!({"id": "g", "status": "completed", "final_answer": "Hello."}))
        });
        k.on("tts_synthesize", |_| {
            Err("no model at https://api.telegram.org/bot123:SECRET/x".into())
        });
        let cfg = Config {
            allowed_chats: [42].into_iter().collect(),
            voice_reply: Some(crate::config::VoiceReply {
                provider: "sherpa".into(),
                voice: "v".into(),
                api_key_env: None,
            }),
            ..Config::default()
        };
        let b = Bot::new(k.clone(), cfg, "123:SECRET".into(), Arc::new(StubWav));
        let upd = json!({"update_id": 3, "message": {"chat": {"id": 42, "type": "private"}, "voice": {"file_id": "F"}}});
        b.handle_update(&upd).await;
        assert_eq!(sent_texts(&k).last().unwrap(), "Hello.");
        let err = b.status(true)["last_error"].as_str().unwrap().to_string();
        assert!(err.starts_with("voice reply:"), "{err}");
        assert!(!err.contains("SECRET"), "{err}");
    }

    #[tokio::test]
    async fn strangers_get_their_chat_id_only_in_private_and_never_reach_the_agent() {
        let k = Arc::new(FakeKernel::default());
        let b = bot(k.clone(), SttProvider::Sherpa);
        b.handle_update(&text_update(7, "hi")).await;
        let mut group = text_update(-100, "hi all");
        group["message"]["chat"]["type"] = json!("group");
        b.handle_update(&group).await;
        assert!(k.calls_of("goal_start").is_empty());
        let texts = sent_texts(&k);
        assert_eq!(texts.len(), 1, "silent in groups: {texts:?}");
        assert!(texts[0].contains("Your chat id is 7"));
        assert_eq!(b.status(true)["rejected"], 2);
    }

    #[tokio::test]
    async fn confirmation_becomes_buttons_and_the_callback_resumes() {
        let k = Arc::new(FakeKernel::default());
        k.on("goal_start", |_| Ok(json!({"id": "01JABC", "status": "needs_confirmation", "pending_tool": "window_close"})));
        k.on("goal_resume", |p| {
            assert_eq!(p["approve"], true);
            Ok(json!({"id": "01JABC", "status": "completed", "final_answer": "Closed it."}))
        });
        let b = bot(k.clone(), SttProvider::Sherpa);
        b.handle_update(&text_update(42, "close telegram")).await;
        let ask = k.api_bodies("sendMessage").pop().unwrap();
        assert!(ask["text"].as_str().unwrap().contains("window_close"));
        assert_eq!(
            ask["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
            "y:01JABC"
        );

        let cb = json!({"update_id": 2, "callback_query": {
            "id": "cb1", "data": "y:01JABC",
            "message": {"message_id": 77, "chat": {"id": 42, "type": "private"}}}});
        b.handle_update(&cb).await;
        assert_eq!(k.api_bodies("editMessageReplyMarkup")[0]["message_id"], 77);
        assert_eq!(sent_texts(&k).last().unwrap(), "Closed it.");
    }

    #[tokio::test]
    async fn callbacks_from_other_chats_or_forged_data_do_nothing() {
        let k = Arc::new(FakeKernel::default());
        let b = bot(k.clone(), SttProvider::Sherpa);
        for (chat, data) in [(7, "y:01JABC"), (42, "y:../x"), (42, "x:01JABC")] {
            let cb = json!({"callback_query": {"id": "c", "data": data,
                "message": {"message_id": 1, "chat": {"id": chat}}}});
            b.handle_update(&cb).await;
        }
        assert!(k.calls_of("goal_resume").is_empty());
        assert_eq!(k.api_bodies("answerCallbackQuery").len(), 3);
    }

    #[tokio::test]
    async fn voice_note_is_converted_transcribed_echoed_then_answered() {
        let k = Arc::new(FakeKernel::default());
        k.on_api(
            "getFile",
            json!({"file_path": "voice/a.oga", "file_size": 4}),
        );
        k.on("download", |_| {
            Ok(json!({"status": 200, "body": "OggS", "body_encoding": "utf8"}))
        });
        k.on("stt_transcribe", |p| {
            assert_eq!(p["provider"], "sherpa");
            assert_eq!(p["format"], "wav");
            assert_eq!(p["audio_base64"], "UklGRg==");
            Ok(json!({"text": "turn on the lights"}))
        });
        k.on("goal_start", |p| Ok(json!({"id": "g", "status": "completed", "final_answer": format!("ok {}", p["goal"])})));
        let b = bot(k.clone(), SttProvider::Sherpa);
        let upd = json!({"update_id": 3, "message": {"chat": {"id": 42, "type": "private"}, "voice": {"file_id": "F"}}});
        b.handle_update(&upd).await;
        assert_eq!(
            sent_texts(&k),
            vec!["🎤 turn on the lights", "ok \"turn on the lights\""]
        );
    }

    #[tokio::test]
    async fn openai_stt_gets_the_ogg_as_is_and_off_declines() {
        let k = Arc::new(FakeKernel::default());
        k.on_api("getFile", json!({"file_path": "voice/a.oga"}));
        k.on("download", |_| {
            Ok(json!({"status": 200, "body": "OggS", "body_encoding": "utf8"}))
        });
        k.on("stt_transcribe", |p| {
            assert_eq!(p["format"], "ogg");
            assert_eq!(p["api_key_env"], "OPENAI_API_KEY");
            Ok(json!({"text": ""}))
        });
        let b = bot(
            k.clone(),
            SttProvider::OpenAi {
                api_key_env: "OPENAI_API_KEY".into(),
            },
        );
        let upd = json!({"message": {"chat": {"id": 42}, "voice": {"file_id": "F"}}});
        b.handle_update(&upd).await;
        assert!(sent_texts(&k)[0].contains("couldn't make out"));
        assert!(k.calls_of("goal_start").is_empty());

        let k2 = Arc::new(FakeKernel::default());
        bot(k2.clone(), SttProvider::Off).handle_update(&upd).await;
        assert!(sent_texts(&k2)[0].contains("turned off"));
        assert!(k2.calls_of("download").is_empty());
    }

    #[tokio::test]
    async fn agent_errors_are_reported_without_the_token() {
        let k = Arc::new(FakeKernel::default());
        k.on("goal_start", |_| {
            Err("boom at https://api.telegram.org/bot123:SECRET/x".into())
        });
        let b = bot(k.clone(), SttProvider::Sherpa);
        b.handle_update(&text_update(42, "hi")).await;
        let t = sent_texts(&k);
        assert!(t[0].starts_with("⚠️ agent unavailable"), "{t:?}");
        assert!(!t[0].contains("SECRET"));
        assert!(!b.status(true)["last_error"]
            .as_str()
            .unwrap()
            .contains("SECRET"));
    }

    #[tokio::test]
    async fn fetch_advances_the_offset_past_every_update() {
        let k = Arc::new(FakeKernel::default());
        k.updates
            .lock()
            .unwrap()
            .push_back(json!([{"update_id": 10}, {"update_id": 12}]));
        let b = bot(k.clone(), SttProvider::Sherpa);
        assert_eq!(b.fetch().await.unwrap().len(), 2);
        b.fetch().await.unwrap();
        let polls = k.api_bodies("getUpdates");
        assert_eq!(polls[0]["offset"], 0);
        assert_eq!(polls[1]["offset"], 13);
    }

    #[tokio::test]
    async fn send_is_limited_to_allowed_chats() {
        let k = Arc::new(FakeKernel::default());
        let b = bot(k.clone(), SttProvider::Sherpa);
        assert!(b
            .send(7, "x")
            .await
            .unwrap_err()
            .starts_with("ERR_TGBOT_CHAT_NOT_ALLOWED"));
        b.send(42, "reminder").await.unwrap();
        assert_eq!(sent_texts(&k), vec!["reminder"]);
    }
}
