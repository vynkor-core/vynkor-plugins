# Changelog

## 0.2.0

- Fix: a chat with no known session (every chat after a plugin restart) continued the
  machine's latest chat session, i.e. the desktop's thread or another allowed chat's.
  Unknown chats now always open a new session, and the chat → session map is saved in
  `$VYN_DATA_DIR/sessions.json`.
- `/new` starts a fresh conversation.
- Voice replies: `TELEGRAM_BOT_PLUGIN_VOICE_REPLY` + `TELEGRAM_BOT_PLUGIN_VOICE` answer a
  voice note with a voice note (`tts_synthesize` → ffmpeg OGG/Opus → `sendVoice`).

## 0.1.0

- New plugin: Telegram Bot API client for the agent — text and voice notes in,
  answers out, confirmation gates as inline buttons, `tgbot_status`/`tgbot_send`.
