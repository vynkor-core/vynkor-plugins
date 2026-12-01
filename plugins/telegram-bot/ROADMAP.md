# telegram-bot — roadmap

## Shipped (0.1.0)

- Long-poll Bot API client over `network`. Default-deny chat allowlist,
  token read vault-first.
- Text and voice notes go to `goal_start`, with one agent session per chat.
- Confirmation gates as inline buttons that call `goal_resume`.
- `tgbot_status`, `tgbot_send`.

## Open

- **Voice replies.** Answer a voice note with a voice note:
  `tts_synthesize`, then ffmpeg to OGG/Opus, then `sendVoice` (multipart
  through `network`).
- **Events.** Publish `plugin.telegram-bot.message` so automations can
  react to inbound messages.
- **Photos.** Pass images to the agent once `ai` vision is wired into
  `goal_start`.
- **/new command.** Start a fresh agent session for the chat. This needs a
  "new session" knob in `chats`/`agent`. Without a session id, the agent
  goes back to the device's existing chat session.
- **Live verification with a real bot token.** CI uses a scripted Bot API.
  Locally, the voice chain (OGG → ffmpeg → sherpa zipformer-ru) and
  sandboxed registration were checked against kernel 0.1.3.
