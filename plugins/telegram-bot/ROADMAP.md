# telegram-bot — roadmap

## Shipped (0.1.0)

- Long-poll Bot API client over `network`. Default-deny chat allowlist,
  token read vault-first.
- Text and voice notes go to `goal_start`, with one agent session per chat.
- Confirmation gates as inline buttons that call `goal_resume`.
- `tgbot_status`, `tgbot_send`.

## Shipped (0.2.0)

- Chat → session map persisted; unknown chats always get a new session.
- `/new`.
- Voice replies: `tts_synthesize` → ffmpeg OGG/Opus → `sendVoice`
  (multipart through `network`).

## Open

- **Events.** Publish `plugin.telegram-bot.message` so automations can
  react to inbound messages.
- **Photos.** Pass images to the agent once `ai` vision is wired into
  `goal_start`.
- **Live verification with a real bot token.** CI uses a scripted Bot API.
  Locally, the voice chain (OGG → ffmpeg → sherpa zipformer-ru) and
  sandboxed registration were checked against kernel 0.1.3.
