# vynkor-plugins

Plugins for the [Vynkor](https://github.com/vynkor-core/vynkor) plugin
kernel.

## Naming: vynkor

Vynkor is being renamed **vynkor** ("vynkor core" contracted) — the kernel
and every sibling repo, eventually. **New code and docs in this repo use
`vynkor`**; keep "Vynkor" only when referring to the historical name or a
rename in progress. The `vyn` binary name stays `vyn`. Stable identifiers —
`plugin_id` slugs, binary names, env-var names (`*_PLUGIN_*`), permission
strings — are protocol/config surfaces and keep their current spellings
even when prose says vynkor.

## Plugins

| Plugin | Path | Permissions | Description |
|---|---|---|---|
| `ping-pong` | `examples/ping-pong-rs/` | none | Minimal example plugin that responds to ping actions. |
| `network` | `plugins/network/` | `PERMISSION_NETWORK` | Outbound HTTP for plugins/kernel via one `http_request` action. HTTP-only v1 (no WebSocket). See `plugins/network/README.md`. |
| `ai` | `plugins/ai/` | `PERMISSION_NETWORK`, `PERMISSION_SECRETS` | Provider-agnostic LLM chat completion (`chat_completion`: text/vision content blocks, native `tools`→`tool_calls` passthrough, provider-rate-limit retries) + embedding (`embedding`) for anthropic + openai-compatible providers (Ollama `nomic-embed-text` 768 via `network`). Routes through `network`'s gated `http_request`, so declares `network` itself (T-19). See `plugins/ai/README.md`. |
| `database` | `plugins/database/` | `PERMISSION_STORAGE` | Per-caller-namespaced KV + raw SQL storage over SQLite, five `db_*` actions. See `plugins/database/README.md`. |
| `tts` | `plugins/tts/` | `PERMISSION_NETWORK`, `PERMISSION_AUDIO_STREAM` | **Legacy — use `speech`.** Text-to-speech via `tts_synthesize` + `tts_voices` + `tts_speak`: in-process local ONNX engine (sherpa: Kokoro/Piper, fully offline) + elevenlabs and OpenAI-compatible servers (not OpenAI itself) routed through `network`'s gated `http_request` (declares `network`, T-19); `tts_speak` streams Opus `AudioStreamChunk`s to a peer (D-12). See `plugins/tts/README.md`. |
| `stt` | `plugins/stt/` | `PERMISSION_NETWORK`, `PERMISSION_AUDIO_STREAM`, `PERMISSION_EVENT_PUBLISH` | **Legacy — use `speech`.** Speech-to-text via `stt_transcribe` + `stt_models` + `stt_listen_start`/`stt_listen_stop`: in-process local ONNX engine (sherpa: zipformer/whisper, fully offline) + cloud provider (openai audio API) routed through `network`'s gated `http_request` (declares `network`, T-19); the listen actions stream PCM in, publish a `stt_text` event (D-12) and — with `STT_PLUGIN_VAD=on` — energy-VAD speech boundaries (`stt_speech_started`/`stt_speech_ended`) that the daemon's vad mode endpoints turns on. See `plugins/stt/README.md`. |
| `secrets` | `plugins/secrets/` | `PERMISSION_SECRETS` | Encrypted credential/API-key vault (`secret_get`/`secret_set`/`secret_delete`/`secret_list`), ChaCha20-Poly1305 per-caller `.vault` files, master key via `SECRETS_PLUGIN_MASTER_KEY`. `ai`/`tts`/`stt` resolve provider keys vault-first with env-var fallback. See `plugins/secrets/README.md`. |
| `gated-write` | `reference/gated-write/` | — | Reference impl of the D-09 confirmation gate: risky file write split into `request_write` (any caller, `requires_confirmation`) + `confirm_write` (allowlisted callers only), writes confined to a data dir. See `reference/gated-write/README.md`. |
| `sync` | `plugins/sync/` | `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH` | Host-side sync state primitive (D-13): versioned SQLite KV + `sync_get_snapshot`/`sync_get`/`sync_set`/`sync_del`, publishes `sync.delta` events on every mutation. |
| `sync-client` | `plugins/sync-client/` | `PERMISSION_SCHEDULER`, `PERMISSION_IPC_SEND` | Client-side mirror + heartbeat scheduler (D-13): subscribes to `sync.delta`, pulls `sync_get_snapshot` on (re)connect, pushes heartbeats via `sync_set` on a timer. |
| `notify` | `plugins/notify/` | `PERMISSION_NOTIFY`, `PERMISSION_NETWORK` | Desktop/system notifications via host binaries — `notify-send` (libnotify), `wall`, `espeak`; argv-only spawn, never a shell. v0.3: `push_send` — ntfy/Gotify push routed through `network`'s gated `http_request` (host allowlist `NOTIFY_PLUGIN_PUSH_SERVERS`). v0.2: `speak: true` озвучка через `tts`-плагин + `silent: true` inbox (`notify_list`/`notify_mark_read`/`notify_delete`). See `plugins/notify/README.md`. |
| `notes` | `plugins/notes/` | `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH` | Note CRUD as a thin schema layer over `database` (`note:<id>` JSON docs, atomic id counter, tag filter/pagination), publishes `plugin.notes.changed`. Callers need no storage permission — `notes` holds it (T-19). See `plugins/notes/README.md`. |
| `calendar` | `plugins/calendar/` | `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH`, `PERMISSION_NOTIFY` | Event CRUD + opt-in reminders (`remind_before_ms`): timer scan fires once at-most (`late` flag after downtime), publishes `plugin.calendar.changed`/`.due`, best-effort `notify_send`; rescheduling resets the fired flag. See `plugins/calendar/README.md`. |
| `media` | `plugins/media/` | — | Local MPRIS media playback control: 19 actions — `play/pause/play_pause/next/prev/stop/seek/seek_relative/volume/status/list_players/shuffle/loop/raise/quit` over the session D-Bus via `zbus`, plus per-app audio streams (`media_streams`, `media_stream_volume/mute/move`); capability guards, watcher, active-player resolution. See `plugins/media/README.md`. |
| `clipboard` | `plugins/clipboard/` | `PERMISSION_CLIPBOARD`, `PERMISSION_STORAGE` | Text clipboard + history (EXI-06): `clipboard_read/write/providers` via host binaries + `clipboard_history {query?,limit,offset}` / `clipboard_clear` ring 1000 over `database`, spawn→append history best-effort. See `plugins/clipboard/README.md`. |
| `launcher` | `plugins/launcher/` | `PERMISSION_LAUNCH` | Launch apps/games by name — desktop `.desktop` (`Terminal`/`Path` aware, `gtk-launch`→`gio`→`Exec`, `Terminal=true` wraps via `tmux`/`kitty`/`alacritty`/`ghostty`) + Steam (`libraryfolders.vdf`/`appmanifest_*.acf` → `steam://rungameid`) + terminal providers `tmux`/`kitty`/`alacritty`/`ghostty` (direct `htop`→`tmux new-window` etc.); in-memory cache 60s, argv-only. See `plugins/launcher/README.md`. |
| `system` | `plugins/system/` | `PERMISSION_SYSTEM` | Local host queries + simple reversible controls: `sys_info`/`sys_battery`/`sys_procs`/`sys_volume[_set/_mute]`/`sys_brightness[_set]`/`sys_lock`/`sys_power_profile[_set]`. Backend detection with graceful `ERR_SYS_NOT_SUPPORTED`; Linux: UPower, wpctl→pactl, sysfs→brightnessctl (brightness clamps to non-blanking floor), ScreenSaver→loginctl, power-profiles-daemon; macOS: pmset/osascript/CGSession. Offline (`sandbox: false` for D-Bus/spawns). See `plugins/system/README.md`. |
| `scheduler` | `plugins/scheduler/` | `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH` | Once/cron schedules over `database`: `schedule_set/get/list/delete`. Cron supports fixed `tz_offset_min` + IANA `tz` (EXI-07, DST-aware via `chrono-tz`), missed occurrences skipped, at-most-once. See `plugins/scheduler/README.md`. |
| `sound` | `plugins/sound/` | `PERMISSION_AUDIO` | Audio output primitive — the single owner of the speakers: `sound_play` (file or inline base64, volume/device) spawns a host player argv-only and returns immediately; `sound_stop`/`sound_status` manage background clips. Chains: wav → `pw-cat --playback`/`paplay`/`aplay`, non-wav → `ffplay`; replace-on-play, idempotent stop, lazy reap. Fully offline. See `plugins/sound/README.md`. |
| `mic` | `plugins/mic/` | `PERMISSION_AUDIO`, `PERMISSION_AUDIO_STREAM`, `PERMISSION_IPC_SEND` | Microphone capture primitive — the single owner of the mic, mirror of `sound`: `mic_start` spawns a host recorder argv-only (`pw-cat --record`→`parec`→`arecord`) and streams raw s16le PCM to a named peer as `AudioStreamChunk`s (D-12 machinery, `tts_speak` in reverse); `mic_stop` (idempotent, flushes `end_of_stream` to the peer)/`mic_status`. Replace-on-start, lazy reap, device/rate/channels/chunk params, T-04 target allowlist via `MIC_PLUGIN_IPC_TARGETS`. Fully offline. See `plugins/mic/README.md`, `USAGE.md`. |
| `vector-db` | `plugins/vector-db/` | `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH` | Embedding upsert/similarity search (`vec_upsert`/`vec_upsert_batch`/`vec_query`/`vec_get`/`vec_delete`/`vec_list`/`vec_stats`), per-caller SQLite, brute-force cosine, Ollama via `ai` (`nomic-embed-text` 768, `all-minilm:33m` 384). See `plugins/vector-db/README.md`, `USAGE.md`. |
| `agent` | `plugins/agent/` | `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH` (+ operator JWT grant for dispatched actions) | Multi-step goal loop over `ai`'s `chat_completion`: native tool-use passthrough (`tools` param → structured `tool_calls`, text protocol as permanent fallback), tool specs auto-discovered from registered plugins' manifests (kernel read-only `list_plugins`/`get_manifest`, no admin needed) gated by an operator allowlist; confirmation-marked tools halt until `goal_resume {approve}`; per-tool `cooldown_ms`/`max_per_goal` quotas (AGT-09); goals persist as `goal:<id>` docs in `database`. See `plugins/agent/README.md`. |
| `daemon` | `plugins/daemon/` | `PERMISSION_AUDIO`, `PERMISSION_EVENT_PUBLISH` | Headless always-on voice client to `agent` — no business logic of its own: `daemon_turn` runs one listen→think→speak cycle (`mic_start{target:"stt"}` → endpoint per mode → `stt_listen_stop` transcript → `goal_start` → `tts_synthesize` → `sound_play`), three listen modes (`window`: fixed capture window; `vad`: ends on stt's speech-ended event for hands-free conversation, needs `STT_PLUGIN_VAD=on`; `ptt`: hold the hotkey plugin's binding to talk), `daemon_say`/`daemon_ask` speak without listening; opt-in background loop (`daemon_enable`, off at boot), one turn at a time (single busy slot), publishes `turn.completed`/`state.changed`, subscribes to stt/hotkey events. Permissions are caller-side only (T-19: gated `mic_start`/`sound_play`). See `plugins/daemon/README.md`, `USAGE.md`. |
| `hotkey` | `plugins/hotkey/` | `PERMISSION_SYSTEM`, `PERMISSION_EVENT_PUBLISH` | Global key combos → kernel events: `hotkey_bind`/`hotkey_unbind`/`hotkey_list` (+lean `hotkey_status`) with operator-spelling triggers (`Ctrl+Shift+Space`) normalized to the XDG form; backends `portal` (XDG GlobalShortcuts over zbus — Wayland-native press/release via Activated/Deactivated, live rebind) and `manual` (no OS integration; `hotkey_inject {binding, state}` is the event source for compositor exec binds/tests); publishes `hotkey_pressed`/`hotkey_released` `{"binding": id}` — the daemon's ptt mode keys on these. No evdev reading. Dedicated `PERMISSION_HOTKEY` lands with the next wire bump. See `plugins/hotkey/README.md`, `USAGE.md`. |
| `email` | `plugins/email/` | `PERMISSION_SECRETS` | SMTP sending + IMAP listing: `email_send` (via `lettre`) and `email_list`; passwords resolve vault-first through `secrets`. See `plugins/email/README.md`. |
| `automations` | `plugins/automations/` | `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH` | Declarative rules engine (CAP-01): rules as JSON docs over `database`, triggers are kernel events from an operator-declared subscription set, dispatch is a kernel-routed action call under its own grants (T-19); JSON-pointer conditions, cooldowns marked before dispatch (at-most-once), `requires_confirmation` holds and publishes until approved. Cron pairing via `scheduler`'s fired event. See `plugins/automations/README.md`. |
| `speech` | `plugins/speech/` | `PERMISSION_NETWORK`, `PERMISSION_SECRETS`, `PERMISSION_AUDIO_STREAM`, `PERMISSION_IPC_SEND`, `PERMISSION_EVENT_PUBLISH` | `tts` + `stt` merged into one process/binary (MRG-01): engines copied verbatim into path-dep sub-crates — every `tts_*`/`stt_*` action, `stt_text`/VAD event and `TTS_PLUGIN_*`/`STT_PLUGIN_*` env knob unchanged. Replaces the standalone `tts`/`stt` (legacy): the layouts are exclusive, since the kernel refuses to route an action declared by two plugins. See `plugins/speech/README.md`. |
| `filesystem` | `plugins/filesystem/` | `PERMISSION_FILES_READ`, `PERMISSION_FILES_WRITE` | Sandboxed FS (EXI-05): `fs_list/read/write` + `fs_delete {to_trash}` (freedesktop Trash), `fs_mkdir`, `fs_rename`, `fs_move` — all allowlist-checked, symlink-safe. See `plugins/filesystem/README.md`. |
| `search` | `plugins/search/` | `PERMISSION_NETWORK`, `PERMISSION_SECRETS` | Web search via one `web_search` action, routed through `network`'s gated `http_request` (same model as `ai`) with vault-first provider keys. See `plugins/search/README.md`. |
| `weather` | `plugins/weather/` | `PERMISSION_NETWORK` | Open-Meteo current + forecast (INT-08): `weather_now` / `weather_forecast` via `network`, no key, fully outbound; optional home location (`WEATHER_PLUGIN_DEFAULT_LAT/LON`) so calls need no coordinates. See `plugins/weather/README.md`. |
| `contacts` | `plugins/contacts/` | `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH` | Contact store (INT-12): `contact_create/get/list/update/delete` with tags/query, thin schema over `database`. See `plugins/contacts/README.md`. |
| `tasks` | `plugins/tasks/` | `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH` | Task store (INT-19): `task_create/get/list/update/done/delete`, lists/status/tags, `plugin.tasks.changed`. See `plugins/tasks/README.md`. |
| `metrics` | `plugins/metrics/` | `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH` | Host metrics (CAP-03): periodic `/proc`/`statvfs`/`power_supply` samples into `database`, `metrics_query/latest/stats/status` + `sample` events. See `plugins/metrics/README.md`. |
| `uptime` | `plugins/uptime/` | `PERMISSION_STORAGE`, `PERMISSION_NETWORK`, `PERMISSION_EVENT_PUBLISH` | Health monitor (INT-15): `uptime_add/remove/list/check/history/status`, periodic `http_request` checks, `check_failed` events. |
| `rss` | `plugins/rss/` | `PERMISSION_STORAGE`, `PERMISSION_NETWORK` | RSS reader (INT-05): `rss_add/remove/list/fetch/fetch_all/articles/mark_read/status`, feed + article docs in `database`, dedup by link, polling via `network`. See `plugins/rss/README.md`. |
| `library` | `plugins/library/` | `PERMISSION_STORAGE`, `PERMISSION_FILES_READ`, `PERMISSION_EVENT_PUBLISH` | Local media library index (CAP-09): `library_scan/search/get/random/recent/stats`, allowlist-root WalkDir scan (`LIBRARY_PLUGIN_ALLOWED_ROOTS`), `library:<id>` docs in `database`, `MAX_SCAN_FILES` guard. See `plugins/library/README.md`. |
| `github` | `plugins/github/` | `PERMISSION_NETWORK`, `PERMISSION_SECRETS` | GitHub outbound (INT-06): `gh_list_issues/gh_create_issue/gh_list_prs/gh_list_runs` via `network` http_request, vault-first PAT (`secret_get` → env fallback, `GITHUB_PLUGIN_ALLOWED_PAT_ENVS` allowlist). See `plugins/github/README.md`. |
| `capture` | `plugins/capture/` | `PERMISSION_SCREEN` | Screen capture (CAP-02): `capture_screenshot` (full or region), `capture_record_start/stop`, local tesseract `capture_ocr`, `capture_status`; host binaries argv-only, fully offline. See `plugins/capture/README.md`. |
| `mqtt` | `plugins/mqtt/` | `network`, `secrets` | MQTT client + device registry (INT-09): connect/publish/subscribe and VDP device list/info/command/telemetry/OTA for ESP/Tasmota/ESPHome/Zigbee2MQTT (`docs/mqtt/PROTOCOL.md`). Broker config is per `mqtt_connect` call for now. See `plugins/mqtt/README.md`. |
| `telegram` | `plugins/telegram/` | `PERMISSION_NETWORK`, `PERMISSION_STORAGE`, `PERMISSION_SECRETS`, `PERMISSION_EVENT_PUBLISH` | MTProto **user-account** client (Grammers, N accounts, antiban): dialogs, history, search, send/edit/delete/forward, reactions, pins, media, voice; `plugin.telegram.new_message` events. The agent's delegate in your chats. See `plugins/telegram/README.md`. |

Writing a new plugin? Start with [`docs/PLUGIN_AUTHORING.md`](docs/PLUGIN_AUTHORING.md) —
the single-reader loop / RPC-proxy pattern, kernel routing facts (T-19/T-04),
and the fake-kernel test harness. For how all shipped plugins behave on a
real secured kernel (2026-08-22 audit: results, resource profile, open
defects), see [`docs/LIVE_KERNEL_AUDIT_2026-08-22.md`](docs/LIVE_KERNEL_AUDIT_2026-08-22.md).

## Playbooks

Ready-made compositions — sleep timer, smart alarm, focus mode, voice DJ,
uptime alerts, RSS digest, hotkey shortcuts, scheduled goals — built from
shipped plugins with no extra code: [`docs/playbooks/`](docs/playbooks/README.md).

## Roadmap

Cross-plugin plan and status: [`ROADMAP.md`](ROADMAP.md) (shipped/planned
plugins) and [`PLANS.md`](PLANS.md) (ideas with priority and a status
column). Each plugin's own backlog is in `plugins/<slug>/ROADMAP.md`.

## Registry

`registry.json` is a slug-keyed v2 map: a root `meta` block (`apiVersion`,
`lastUpdated`) plus a root `revoked` list, then one entry per plugin slug. Each
slug entry carries `name`, `description`, `category`, `tags`, `status`, and
`source_url`, plus a `versions` map whose semver keys hold per-version delivery
metadata — an absolute `archive_url` into the `dist/<slug>/versions/<version>/`
hierarchy, `sha256`, `signature`, and the kernel compatibility range.
Permissions are not stored in the registry (execution metadata lives in each
plugin's manifest). The `dist/` tree is hierarchical: `dist/<slug>/latest.json`
(newest registered version), `dist/<slug>/assets/`, and
`dist/<slug>/versions/<version>/` (binary + source zips, a `plugin.json` browse
copy, `checksum.sha256`, `signature.sig`). The store itself lives on
Cloudflare R2; `dist/` is build output and is not committed, and the
`registry.json` here mirrors the published one.

Releases are built in CI and signed on the maintainer machine
([`docs/RELEASING.md`](docs/RELEASING.md)): a `<slug>-v<semver>` tag or
`gh workflow run release.yml [-f plugins="a b"]` builds unsigned archives on
ubuntu-22.04 (so binaries start on older glibc), then
`scripts/sign-and-publish.sh --run <run id>` checks the build against the
live store, signs it, uploads to R2 and opens the registry PR. No signing
key or store credentials live in GitHub. Display metadata (name,
description, category, tags, status) for every plugin is in
[`scripts/registry-meta.json`](scripts/registry-meta.json);
`python3 scripts/check-registry.py` fails if a plugin has none.
After the registry PR is merged and the store serves it,
`scripts/store-smoke.sh [slug…]` installs each plugin from the live store in
a clean ubuntu:22.04 container with the latest released `vyn` and `vynm`
and calls its `<slug>_status` (FND-11).
