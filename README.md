# Vynkor plugins

The official plugins of [Vynkor](https://vynkor.win), an assistant that runs on your own
computer, and the index of its plugin store.

[![CI](https://github.com/vynkor-core/vynkor-plugins/actions/workflows/ci.yml/badge.svg?branch=develop)](https://github.com/vynkor-core/vynkor-plugins/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue)](#license)

[Catalog with permissions and reviews](https://vynkor.win/marketplace) ·
[Kernel](https://github.com/vynkor-core/vynkor) ·
[Desktop app](https://github.com/vynkor-core/vynkor-desktop) ·
[Report a problem](https://github.com/vynkor-core/vynkor-plugins/issues)

## Install one

In the desktop app: **Store**. In a terminal, with the
[kernel](https://github.com/vynkor-core/vynkor#get-started):

```bash
vynm install weather
vyn restart
vyn call weather_now '{"lat": 52.52, "lon": 13.41}'
```

A plugin is a separate program. The kernel runs it in a sandbox and gives it only what its
`plugin.json` asks for and you accept. Settings go into `~/.config/vyn/plugins.d/<plugin>.yaml`;
every plugin's README lists them.

## Plugins

<!-- plugins:begin (scripts/readme-table.py) -->

### Assistant and voice

| Plugin | What it does |
|---|---|
| [`agent`](plugins/agent/) | Multi-step goal loop: plans a natural-language goal and calls other plugins' actions as tools, with long-term memory on vector-db. |
| [`ai`](plugins/ai/) | Provider-agnostic LLM chat completion, embeddings and vision (Anthropic, OpenAI-compatible, Ollama) routed through network. |
| [`daemon`](plugins/daemon/) | Headless always-on voice client: mic → stt → agent → tts → speakers, with VAD and push-to-talk modes. |
| [`mic`](plugins/mic/) | Microphone capture primitive streaming PCM frames to a target plugin. |
| [`reflex`](plugins/reflex/) *(experimental)* | Carries out short commands with a small model on this computer, without the internet or credits. Off until you turn it on. |
| [`sound`](plugins/sound/) | Audio output primitive — plays files or inline audio as the single owner of the speakers. |
| [`speech`](plugins/speech/) | Text-to-speech and speech-to-text in one process: local ONNX (Kokoro/Piper/Zipformer/Whisper) plus cloud providers. |

### Everyday

| Plugin | What it does |
|---|---|
| [`calendar`](plugins/calendar/) | Event CRUD with reminders, recurrence and ICS import/export, stored in database. |
| [`chats`](plugins/chats/) *(experimental)* | Shared conversation history for every device: sessions, turns, full-text search and revision-based sync. |
| [`contacts`](plugins/contacts/) | Contact store (name, email, phone, tags) as a thin schema over database. |
| [`email`](plugins/email/) | Send mail over SMTP and list IMAP mailboxes, with vault-first credentials. |
| [`github`](plugins/github/) | List and create issues, list pull requests and CI runs through the GitHub REST API. |
| [`maps`](plugins/maps/) *(beta)* | Find places, nearby services and driving routes with OpenStreetMap. |
| [`mcp`](plugins/mcp/) *(beta)* | Discover and call tools on operator-configured Model Context Protocol servers. |
| [`money`](plugins/money/) *(beta)* | Track expenses and budgets, look up reference exchange rates and convert currencies and everyday units. |
| [`mqtt`](plugins/mqtt/) | MQTT client with device registry, telemetry and OTA for Tasmota/ESPHome/Zigbee2MQTT-style devices. |
| [`notes`](plugins/notes/) | Note CRUD with search as a thin schema over database. |
| [`pdf`](plugins/pdf/) *(beta)* | Read, combine, split, compress and convert local documents. |
| [`rss`](plugins/rss/) | Subscribe to RSS/Atom feeds, fetch and query deduplicated articles. |
| [`search`](plugins/search/) | Web search through Brave or Tavily with vault-first API keys. |
| [`tasks`](plugins/tasks/) | To-do list with due dates, lists and tags as a thin schema over database. |
| [`telegram`](plugins/telegram/) | Telegram user-account client: dialogs, history, search, send/edit/forward, media and voice. |
| [`telegram-bot`](plugins/telegram-bot/) | Chat with the agent from Telegram: text and voice notes, confirmations as buttons. |
| [`timers`](plugins/timers/) *(beta)* | Set countdowns and local alarms, repeat on weekdays, snooze or stop ringing. |
| [`weather`](plugins/weather/) | Current weather and daily forecast from Open-Meteo — no API key. |

### Desktop and media

| Plugin | What it does |
|---|---|
| [`a11y`](plugins/a11y/) *(beta)* | Read and operate desktop application UIs through AT-SPI: find buttons and fields by name, read text, press and fill them with confirmation. |
| [`browser`](plugins/browser/) | Let the agent list, open and read tabs in your real browser through an extension. |
| [`capture`](plugins/capture/) | Screenshots, screen recording and local OCR over PipeWire and tesseract. |
| [`clipboard`](plugins/clipboard/) | Read and write the system clipboard (macOS/Wayland/X11) with history. |
| [`hotkey`](plugins/hotkey/) | Global key combos to kernel events via the XDG GlobalShortcuts portal — push-to-talk and shortcuts. |
| [`input`](plugins/input/) | Type text, press shortcuts and click for the agent (wtype/ydotool/xdotool), every keystroke confirmed. |
| [`launcher`](plugins/launcher/) | Launch desktop apps and Steam games by name. |
| [`library`](plugins/library/) | Index local music, photos and video under allowlisted roots for search and random picks. |
| [`media`](plugins/media/) | Control MPRIS players and per-app audio streams: play/pause/seek/volume/shuffle/loop. |
| [`window`](plugins/window/) | List, focus, minimize, maximize, fullscreen, close and move windows on Hyprland, sway and X11. |
| [`youtube`](plugins/youtube/) *(beta)* | Search YouTube, read captions and play videos in mpv or a browser. |

### Home and automations

| Plugin | What it does |
|---|---|
| [`automations`](plugins/automations/) | Declarative trigger → conditions → action rules over kernel events, with cooldowns and a confirmation gate. |
| [`home`](plugins/home/) *(beta)* | Switch lights, plugs, covers and locks on ESPHome/Tasmota over Wi-Fi, VDP firmware and Zigbee2MQTT through mqtt, and everything a Home Assistant server knows: devices, scenes and history. |
| [`phone`](plugins/phone/) *(experimental)* | Window-less camera (photo and live stream) on an Ubuntu Touch phone over ssh or locally, via a libhybris helper. |
| [`presence`](plugins/presence/) *(beta)* | Who is home from phones on the Wi-Fi: arrived/left events for automations, no root needed. |
| [`scheduler`](plugins/scheduler/) | One-shot and cron schedules (IANA time zones) that publish events or call actions. |

### System and data

| Plugin | What it does |
|---|---|
| [`backup`](plugins/backup/) *(beta)* | Create, verify and extract snapshots of assistant data for offline recovery. |
| [`cloud-sync`](plugins/cloud-sync/) | Encrypted backup and restore of sync state to WebDAV or S3-compatible storage. |
| [`connectivity`](plugins/connectivity/) | Wi-Fi through NetworkManager and Bluetooth through BlueZ: scan, connect, pair, toggle; Wi-Fi passwords stay in NetworkManager. |
| [`database`](plugins/database/) | Per-caller SQLite KV and SQL storage with TTLs, counters and change events. |
| [`docker`](plugins/docker/) *(beta)* | Check Docker or Podman containers, read logs and control selected services. |
| [`filesystem`](plugins/filesystem/) | Sandboxed file browse/read/write/move/delete behind an allowlist of roots. |
| [`indexer`](plugins/indexer/) *(beta)* | Semantic search over your own folders: notes, documents, PDFs and saved pages, re-embedded as they change. |
| [`metrics`](plugins/metrics/) | Periodic CPU/RAM/disk/battery samples with range queries for graphs. |
| [`network`](plugins/network/) | SSRF-guarded outbound HTTP for every other plugin, with compression, multipart, caching and cookies. |
| [`notify`](plugins/notify/) | Desktop notifications, spoken alerts, a silent inbox and ntfy/Gotify phone push. |
| [`secrets`](plugins/secrets/) | Encrypted per-caller credential and API-key vault (ChaCha20-Poly1305). |
| [`sync`](plugins/sync/) | Host-side versioned KV state that publishes a delta event on every change. |
| [`sync-client`](plugins/sync-client/) | Client-side mirror of the host sync store with a heartbeat. |
| [`system`](plugins/system/) | Host info and reversible controls: battery, processes, volume, brightness, lock, power profile. |
| [`uptime`](plugins/uptime/) | Periodic URL health checks with history and failure events for alerting. |
| [`vector-db`](plugins/vector-db/) | Per-caller embedding store with cosine similarity search. |

Kept for existing installs only: [`stt`](plugins/stt/), [`tts`](plugins/tts/).

<!-- plugins:end -->

Ready-made combinations, such as a sleep timer, a smart alarm, focus mode or an RSS digest:
[docs/playbooks](docs/playbooks/README.md).

## Write your own

```bash
vynm new my-plugin
```

[PLUGIN_AUTHORING.md](docs/PLUGIN_AUTHORING.md) explains the message loop, how calls are
routed and how to test against a fake kernel. The smallest complete plugin is
[examples/ping-pong-rs](examples/ping-pong-rs); a risky action that waits for the user's
confirmation is in [reference/gated-write](reference/gated-write).

## Work on this repository

Every plugin is a crate in `plugins/<slug>/` with its own `README.md`, `plugin.json` and tests.

```bash
cargo test -p weather-plugin
python3 scripts/check-registry.py
python3 scripts/readme-table.py       # after changing scripts/registry-meta.json
```

- Names, descriptions and categories: [scripts/registry-meta.json](scripts/registry-meta.json).
  The store and the list above are made from it.
- `registry.json` mirrors the published store and is written by the release. Do not edit it.
- Builds, signing and publishing: [docs/RELEASING.md](docs/RELEASING.md).
- macOS: [docs/MACOS_PLUGIN_PORTING.md](docs/MACOS_PLUGIN_PORTING.md).
- What is planned: [ROADMAP.md](ROADMAP.md), ideas in [PLANS.md](PLANS.md).

## License

MIT or Apache-2.0, at your option.
