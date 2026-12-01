# telegram-bot plugin

Talk to the agent from your phone through your own Telegram bot. You can
send text or voice notes. When the agent wants to run an action that needs
confirmation, the bot asks with **Allow / Deny** buttons.

This is a thin client, the same kind as [`daemon`](../daemon/). It is not
the [`telegram`](../telegram/) plugin, which logs in as *your user
account*. This one is a separate bot that you create with @BotFather.

```
Telegram ──getUpdates──▶ telegram-bot ──goal_start──▶ agent ──▶ tools…
   ▲                         │  voice: getFile → ffmpeg → stt_transcribe
   └──────sendMessage────────┘  confirmation: inline buttons → goal_resume
```

## Setup

1. Create a bot with @BotFather and copy its token.
2. Store the token in the vault:
   `vyn-act secret_set '{"name":"TELEGRAM_BOT_PLUGIN_TOKEN","value":"<token>"}'`.
   An env var with the same name also works as a fallback.
3. Write to the bot. While your chat is not on the allowlist, the bot
   replies with your chat id.
4. Set `TELEGRAM_BOT_PLUGIN_ALLOWED_CHATS=<that id>` and restart the plugin.

The allowlist is default-deny. Chats that are not on it never reach the
agent. In private chats the bot tells the person their id. In groups it
says nothing.

## Behavior

- **Text** becomes a `goal_start` with `kind: "chat"` and `source: "telegram"`.
  Each Telegram chat keeps its own agent `session_id`, so follow-up
  questions continue the same conversation.
- **Voice notes**: the bot downloads the note, transcribes it and echoes
  the transcript back as `🎤 …`, then handles it like text.
  - `sherpa` (local, the default) needs `ffmpeg` to decode OGG/Opus to
    16 kHz WAV.
  - `openai` takes the OGG file as it is.
  - `off` asks you to type instead.
- **Confirmations**: a goal that stops with `needs_confirmation` shows up
  as buttons. A press calls `goal_resume` and then removes the keyboard,
  so the same confirmation can't be answered twice. Button presses from
  other chats are ignored, and so is forged `callback_data`.
- Long answers are split under Telegram's 4096-character limit.
- Each update runs in its own task, so a button press is handled even
  while a long goal is still running.
- The token is part of every Bot API URL. Every error is redacted before
  it is logged or sent to a chat.

## Actions

| Action | Risk | What it does |
|---|---|---|
| `tgbot_status` | low | whether it is polling, the @username, allowed-chat count, STT mode, counters, last error |
| `tgbot_send` | medium | send text to an **allowed** chat (lets the agent notify you) |

## Configuration

| Env | Default | |
|---|---|---|
| `TELEGRAM_BOT_PLUGIN_TOKEN` | — | env fallback; the vault entry with the same name wins |
| `TELEGRAM_BOT_PLUGIN_ALLOWED_CHATS` | empty (deny all) | comma-separated chat ids |
| `TELEGRAM_BOT_PLUGIN_STT_PROVIDER` | `sherpa` | `sherpa` / `openai` / `off` |
| `TELEGRAM_BOT_PLUGIN_STT_API_KEY_ENV` | — | key handle for `openai` |
| `TELEGRAM_BOT_PLUGIN_STT_LANGUAGE` | — | ISO-639-1 hint |
| `TELEGRAM_BOT_PLUGIN_MAX_STEPS` | 6 | step budget per message |
| `TELEGRAM_BOT_PLUGIN_GOAL_TIMEOUT_MS` | 180000 | |
| `TELEGRAM_BOT_PLUGIN_POLL_TIMEOUT_S` | 25 | long-poll timeout |
| `TELEGRAM_BOT_PLUGIN_API_BASE` | `https://api.telegram.org` | for a self-hosted Bot API server |

Permissions:
- `PERMISSION_NETWORK`: the plugin calls `network`'s gated `http_request`
  (T-19).
- `PERMISSION_SECRETS`: needed for `secret_get`.

Requires `network` and `agent`. Voice notes also need `speech` (or `stt`).
