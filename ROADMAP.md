# vynkor-plugins roadmap

> **Naming:** Vynkor is being renamed **vynkor** ("vynkor core") — the
> kernel and all sibling repos, eventually. New code and docs written from
> now on use **vynkor**; "Vynkor" remains only for the historical name or
> in-flight renames. Stable identifiers (`plugin_id` slugs, binary names,
> `*_PLUGIN_*` env vars, permission strings) keep their current spellings —
> they are protocol/config surfaces, not prose. The `vyn` binary stays
> `vyn`. This file itself will be reworded with the rename.

Plugin ideas beyond what's shipped, and the order/dependencies between them.
Each plugin gets its own `plugins/<name>/ROADMAP.md` once work starts (see
`plugins/ai/ROADMAP.md`, `plugins/network/ROADMAP.md` for the pattern) — this
file is the cross-plugin picture only.

The [macOS plugin porting plan](docs/MACOS_PLUGIN_PORTING.md) tracks the
native work and release checks for each plugin.

## Shipped

| Plugin | Path | Depends on | Notes |
|---|---|---|---|
| `ping-pong-rs` | `examples/ping-pong-rs/` | — | example plugin, no real capability |
| `network` | `plugins/network/` | — | outbound HTTP, `PERMISSION_NETWORK`, SSRF-guarded. v0.4: gzip/brotli/deflate/zstd, `multipart` bodies, `network_stats`, `cache_ttl_ms`, `use_cookies` |
| `ai` | `plugins/ai/` | `network` | LLM chat completion (anthropic/openai-compatible), declares `network` — caller of `network`'s gated `http_request` (T-19) |
| `database` | `plugins/database/` | — | KV/SQL storage primitive, `PERMISSION_STORAGE`, per-caller SQLite file isolation. v0.3: `db_incr`/`db_keys`/`db_append`/`db_patch`, KV TTL (`ttl_ms`), `db.changed` change events |
| `tts` | `plugins/tts/` | `network` (cloud providers) | **legacy — superseded by `speech`, kept for existing installs.** text-to-speech — local ONNX (sherpa: Kokoro/Piper) in-process + elevenlabs and OpenAI-compatible servers via `network` (OpenAI itself removed in 0.1.5: its speech models shut down on 2027-01-06), declares `network` (caller of gated `http_request`). **D-12:** `tts_speak` streams Opus `AudioStreamChunk`s to a peer (`PERMISSION_AUDIO_STREAM`). Formats batch: `opus`/`aac`/`flac` for openai-compatible, `ulaw_8000` for elevenlabs, local mp3 encode (LAME) for sherpa |
| `stt` | `plugins/stt/` | `network` (cloud provider) | **legacy — superseded by `speech`, kept for existing installs.** speech-to-text — local ONNX (sherpa: zipformer/whisper) in-process + openai audio via `network`, declares `network` (caller of gated `http_request`). **D-12:** `stt_listen_start`/`stt_listen_stop` stream PCM in and publish a `stt_text` event (`PERMISSION_AUDIO_STREAM`, `PERMISSION_EVENT_PUBLISH`) |
| `secrets` | `plugins/secrets/` | — | encrypted credential/API-key vault (`secret_get`/`secret_set`/`secret_delete`/`secret_list`), ChaCha20-Poly1305 per-caller `.vault` files, master key via `SECRETS_PLUGIN_MASTER_KEY`, `PERMISSION_SECRETS` (proto v1.4) |
| `gated-write` | `reference/gated-write/` | — | reference impl of the D-09 confirmation gate: risky file write split into `request_write` (any caller, `requires_confirmation`) + `confirm_write` (allowlisted callers only), writes confined to a data dir |
| `notify` | `plugins/notify/` | — | desktop/system notifications via host binaries — `notify-send` (libnotify), `wall`, `espeak`; argv-only spawn, never a shell (`PERMISSION_NOTIFY`). v0.2: `speak: true` озвучка через `tts`-плагин (`tts_synthesize` + локальный плеер), `silent: true` + inbox (`notify_list`/`notify_mark_read`/`notify_delete`) — скрытые уведомления, которые будущий `agent` сможет просматривать |
| `sync` | `plugins/sync/` | — | host-side sync state primitive (D-13): versioned SQLite KV + `sync_get_snapshot`/`sync_get`/`sync_set`/`sync_del`, publishes `sync.delta` events on every mutation (`PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH`) |
| `sync-client` | `plugins/sync-client/` | `sync` | client-side mirror + heartbeat scheduler (D-13): subscribes to `sync.delta`, pulls `sync_get_snapshot` on (re)connect to catch up, pushes its heartbeat into host state via `sync_set` on a timer (`PERMISSION_SCHEDULER`, `PERMISSION_IPC_SEND`) |
| `notes` | `plugins/notes/` | `database` | note CRUD as a thin schema layer over `database`'s KV (`note:<id>` JSON docs, atomic id counter), publishes `plugin.notes.changed`; callers need no storage permission — `notes` holds it (T-19) |
| `calendar` | `plugins/calendar/` | `database`, `notify` | event CRUD + reminders: opt-in `remind_before_ms`, timer scan fires once at-most (`late` flag after downtime), publishes `plugin.calendar.changed`/`.due`, best-effort `notify_send`; rescheduling resets the fired flag |
| `media` | `plugins/media/` | — | local MPRIS playback control (`play/pause/next/prev/stop/seek/seek_relative/volume/status/list_players/shuffle/loop`), capability guards (`CanPlay`/…→`ERR_MEDIA_NOT_SUPPORTED`), background `PropertiesChanged`/`Seeked` watcher feeding the position cache; zbus session bus, `permissions: []`. v0.0.3: 13 actions, 42 tests |
| `clipboard` | `plugins/clipboard/` | — | text clipboard read/write via host binaries — `wl-paste`/`wl-copy` (Wayland), `xclip`/`xsel` (X11); argv-only spawn, never a shell; size cap + per-spawn timeout (`PERMISSION_CLIPBOARD`, proto v1.4) |
| `filesystem` | `plugins/filesystem/` | — | sandboxed file read/write + read-only browse (`fs_list`/`fs_read`/`fs_write`) behind a default-deny allowlist of absolute roots (`FILES_PLUGIN_ALLOWED_ROOTS`); deepest-existing-ancestor canonicalize blocks `..` traversal and symlink escapes; write refuses symlink/dir/root targets (`PERMISSION_FILES_READ`/`WRITE`). v0.1.0: 33 tests |
| `search` | `plugins/search/` | `network`, `secrets` | web search (`web_search`) via brave/tavily adapters routed through `network`'s gated `http_request` (T-19 caller), keys vault-first via `secrets`, `SEARCH_PLUGIN_ALLOWED_KEY_ENVS` default-deny allowlist; normalized `{query, results[{title,url,snippet}]}`. v0.1.0: 34 tests incl. fake-kernel end-to-end |
| `system` | `plugins/system/` | — | local host queries + reversible controls — `sys_info`/`sys_battery`/`sys_procs`/`sys_volume[_set/_mute]`/`sys_brightness[_set]`/`sys_lock`/`sys_power_profile[_set]` behind one `PERMISSION_SYSTEM`; backend traits + startup detection, absent capability → `ERR_SYS_NOT_SUPPORTED` naming it. Linux: UPower DisplayDevice, wpctl→pactl, sysfs write→brightnessctl fallback (0 clamps to non-blanking step), ScreenSaver→loginctl chain, ppd both name/path generations; macOS: pmset/osascript/CGSession via non-gated pure parsers. v0.3.0: 45 unit + 4 fake-kernel e2e tests |
| `scheduler` | `plugins/scheduler/` | `database` | once/cron schedules persisted as `sched:<id>` JSON docs over `database` (`PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH`). Scan loop like calendar's (`SCHEDULER_PLUGIN_SCAN_SECS`, first tick = startup catch-up): one-shots resolve `delay_ms` at set time and mark fired BEFORE dispatch (at-most-once, `late: true` after downtime); cron (5/6-field, fixed UTC offset) anchors to its last scheduled fire — missed occurrences skipped. Fire kinds: best-effort `plugin.scheduler.fired` event or kernel-routed action call (gated targets fail into `last_error` unless the operator grants the permission — T-19 holds, no laundering) |
| `sound` | `plugins/sound/` | — | audio output primitive — the single owner of the speakers: `sound_play` (file or inline base64 + format, volume/device) spawns a host player argv-only and returns immediately; `sound_stop` (idempotent, by id or all) / `sound_status`. Chains: wav → `pw-cat --playback` → `paplay` → `aplay`, non-wav → `ffplay`; capability-aware auto filtering (volume drops aplay, device drops ffplay), operator pin via `SOUND_PLUGIN_PLAYER`; replace-on-play; inline audio via capped temp files cleaned on reap; lazy reap, no watcher task. Fully offline (`PERMISSION_AUDIO`, existing enum 5). `notify`'s `speak:true` player migrates here later (see `plugins/sound/ROADMAP.md`) |
| `vector-db` | `plugins/vector-db/` | — | embedding upsert/similarity search (`vec_upsert`/`vec_upsert_batch`/`vec_query`/`vec_get`/`vec_delete`/`vec_list`/`vec_stats`), per-caller SQLite, brute-force cosine, L2-norm, Ollama via `ai` (`nomic-embed-text` 768, `all-minilm:33m` 384), `PERMISSION_STORAGE`+`EVENT_PUBLISH`. v0.1.0: 29 tests incl. deadlock, batch, fallback `error` (см. `plugins/vector-db/README.md`, `USAGE.md`) |
| `daemon` | `plugins/daemon/` | `agent`, `mic`, `stt`, `tts`, `sound` (+`hotkey` for ptt, +`input` for dictation) | headless always-on voice client — the first thin client to `agent` (Kairo): `daemon_turn` runs one listen→think→speak cycle (`stt_listen_start` + `mic_start{target:"stt"}` → endpoint per mode → `mic_stop` flushes EOS → transcript → `goal_start` → `tts_synthesize` → `sound_play`); three listen modes (`window` fixed capture / `vad` ends on stt's speech-ended event — hands-free conversation, needs `STT_PLUGIN_VAD=on` / `ptt` hold-the-hotkey via the hotkey plugin, stuck-key auto-release), `daemon_say`/`daemon_ask` speak without listening; opt-in background loop (`daemon_enable`, off at boot), single busy slot (`ERR_DAEMON_BUSY` on overlap — the mic has one owner), publishes `plugin.daemon.turn.completed`/`.state.changed`, subscribes to stt/hotkey events. Holds only caller permissions (T-19: gated `mic_start`/`sound_play` → `PERMISSION_AUDIO`; publishes need `PERMISSION_EVENT_PUBLISH`). v0.2.0: 29 tests incl. fake-kernel e2e with event injection (см. `plugins/daemon/README.md`, `USAGE.md`); **dictation** (CAP-08, v0.2.0): hold `DAEMON_PLUGIN_DICTATE_BINDING` → transcript typed into the focused window via `input_type`, or `daemon_dictate {listen_ms}` |
| `hotkey` | `plugins/hotkey/` | `mic`/`stt`/`daemon` consumers subscribe to its events | global key combos → kernel events, the push-to-talk source for the daemon's ptt mode: `hotkey_bind`/`hotkey_unbind`/`hotkey_list`/`hotkey_status` + `hotkey_inject` (manual backend event source); operator-spelling triggers (`Ctrl+Shift+Space`) normalize to XDG portal form at bind time; backends `portal` (XDG GlobalShortcuts over zbus 4, same session-bus stack as `media`, Activated/Deactivated = press/release, live rebind per bind/unbind) and `manual` (no OS integration — compositor exec binds/tests call `hotkey_inject`); publishes `plugin.hotkey.hotkey_pressed/.hotkey_released` `{"binding": id}`. No evdev reading (keylogger surface). v0.1.0: 16 tests incl. fake-kernel e2e over UnixStream::pair (см. `plugins/hotkey/README.md`, `USAGE.md`) |
| `automations` | `plugins/automations/` | `database` | declarative `trigger(event) → [conditions] → action` rules engine (CAP-01); cron pairing via subscribing to `plugin.scheduler.fired`; confirmation-hold semantics like gated-write's D-09 spirit (`PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH`) |
| `speech` | `plugins/speech/` | — | `tts`+`stt` merged into one binary (MRG-01) via verbatim path-dep sub-crates; identical actions/events/env. Deployed 2026-09-19: `speech` is now the *installed* registration on this machine — standalone `stt`/`tts` were disabled (`plugins.d/{stt,tts}.yaml.disabled`, binaries backed up, not deleted) because all three declare the same action names (`stt_transcribe`, `tts_speak`, ...) and the kernel's behavior under a duplicate-action-name registration is unverified. Previously-open bug (local sherpa inference hanging under the kernel supervisor) **no longer reproduces**, verified live 2026-09-23: 3 `tts_synthesize` calls via `vyn-act` against the deployed plugin all completed (cold 2.26s with model load, warm 295ms/109ms), no livelock. See `plugins/speech/ROADMAP.md` for the repro history and the caveat that this machine's `speech.yaml` runs `sandbox: false` (spawned with no `__shim` wrapper at all) — not re-verified under `sandbox: true` |
| `weather` | `plugins/weather/` | `network` | Open-Meteo current + forecast (INT-08): `weather_now`/`weather_forecast` via `network` gated `http_request`, no key, `PERMISSION_NETWORK`, 9 tests |
| `contacts` | `plugins/contacts/` | `database` | Contact store (INT-12): `contact_create/get/list/update/delete` thin schema `contact:<id>` over `database`, `PERMISSION_STORAGE`+`EVENT_PUBLISH`, 13 tests |
| `tasks` | `plugins/tasks/` | `database` | Task store (INT-19): `task_create/get/list/update/done/delete` thin schema `task:<id>`, `PERMISSION_STORAGE`+`EVENT_PUBLISH`, 10 tests |
| `metrics` | `plugins/metrics/` | — | Host metrics (CAP-03): periodic `/proc`/`statvfs`/`power_supply` samples into `database`, `metrics_query/latest/stats/status` + `sample` events, `PERMISSION_STORAGE` |
| `uptime` | `plugins/uptime/` | `database`, `network` | Health monitor (INT-15): `uptime_add/remove/list/check/history/status` periodic `http_request` checks, `PERMISSION_STORAGE`+`NETWORK` |
| `rss` | `plugins/rss/` | `database`, `network` | Feed reader (INT-05): `rss_add/remove/list/fetch/fetch_all/articles/mark_read/status` `feed:<id>`/`article:<id>` over `database`, dedup by link, `PERMISSION_STORAGE`+`NETWORK` |
| `library` | `plugins/library/` | `database` | Media library index (CAP-09): `library_scan/search/get/random/recent/stats` WalkDir `library:<id>` over `database`, allowlist `LIBRARY_PLUGIN_ALLOWED_ROOTS`, `PERMISSION_STORAGE`+`FILES_READ` |
| `github` | `plugins/github/` | `network`, `secrets` | GitHub outbound (INT-06): `gh_list_issues/gh_create_issue/gh_list_prs/gh_list_runs` via `network` `http_request`, vault-first PAT `GITHUB_PLUGIN_ALLOWED_PAT_ENVS`, `PERMISSION_NETWORK`+`SECRETS` |
| `email` | `plugins/email/` | `secrets` (mailbox creds) | SMTP send + IMAP inbox (v0.2.0, installed): `email_send` over its own `lettre` SMTP socket (CC/BCC/Reply-To, attachments, transient-4xx retry) and IMAP `email_list` (newest first, `unseen_only`, decoded headers + body snippet) / `email_read` (text body, attachment metadata, read-only unless `mark_seen`) / `email_move` (UID MOVE or UIDPLUS fallback, confirmation) / `email_flag` (INT-07). **Not** routed through `network`'s `http_request` (SMTP/IMAP ≠ HTTP), so `sandbox: false`, no `PERMISSION_NETWORK`. Vault-first creds via `secrets`' `secret_get` (`PERMISSION_SECRETS`, T-19), `EMAIL_PLUGIN_ALLOWED_CRED_ENVS` required default-deny allowlist; stubbable offline (`EMAIL_PLUGIN_SMTP_STUB`/`IMAP_STUB`). Agent triage recipe in its README |
| `agent` | `plugins/agent/` | `ai`, `database`, `vector-db` | multi-step goal loop (v0.1.4): `ai` chat + tool-call dispatch to other plugins' actions over the read-only `list_plugins`/`get_manifest` kernel commands; native `tools` passthrough with text-protocol fallback, per-tool `cooldown_ms`/`max_per_goal`, vector-db long-term memory (`memory_*`), goals persisted in `database` |
| `launcher` | `plugins/launcher/` | — | launch apps/games by name (v0.1.5): `.desktop` apps + Steam (`libraryfolders.vdf`/`appmanifest_*.acf` → `steam://rungameid/<id>`), fuzzy match, `launch`/`launch_list`/`launch_providers`, `PERMISSION_LAUNCH` |
| `mic` | `plugins/mic/` | — | microphone capture primitive — single owner of the mic, mirror of `sound`: `mic_start`/`mic_stop`/`mic_status` stream PCM as `AudioStreamChunk`s (D-12) to a target plugin; `pw-cat --record`→`parec`→`arecord`, argv-only (`PERMISSION_AUDIO`, `AUDIO_STREAM`, `IPC_SEND`) |
| `capture` | `plugins/capture/` | — | screenshot, screen recording and local tesseract OCR (CAP-02, v0.1.0): `capture_screenshot`/`capture_record_start`/`capture_record_stop`/`capture_ocr`/`capture_status`, host binaries argv-only, `PERMISSION_SCREEN`. Webcam deferred (needs `PERMISSION_CAMERA`) |
| `mqtt` | `plugins/mqtt/` | — | MQTT client + device registry (INT-09, v0.2.0): connect (TLS/mTLS, vault `password_secret`)/publish/subscribe/`mqtt_last_message`, VDP device list/info/command/telemetry and OTA (`docs/mqtt/PROTOCOL.md`) for ESP/Tasmota/ESPHome/Zigbee2MQTT. Publishes `plugin.mqtt.device_status/.telemetry/.message` (rate-limited), marks silent devices offline, persists the registry. `PERMISSION_NETWORK`+`SECRETS`+`EVENT_PUBLISH`, `sandbox: false` |
| `telegram` | `plugins/telegram/` | `agent` (consumer) | MTProto **user-account** client (Grammers, N accounts): dialogs, history, search, send/edit/delete/forward, reactions, pins, media up/download, voice/stickers — the agent's delegate in your chats. The *bot* client is the separate `telegram-bot` plugin |
| `window` | `plugins/window/` | — | window control (v0.1.0): `window_list/active/focus/close/minimize/restore/maximize/fullscreen/move_workspace/status`. Backends: Hyprland over its IPC socket (Lua dispatch on 0.55+ Lua configs, classic otherwise, probed per call), sway via `swaymsg`, X11 via `wmctrl`/`xprop`/`xdotool`; argv-only, every interpolated value validated. Close needs an explicit, unambiguous target and confirmation; maximize/fullscreen verified against the compositor. `PERMISSION_SYSTEM`, works under `sandbox: true` (live on Hyprland 0.57.2) |
| `connectivity` | `plugins/connectivity/` | — | Wi-Fi through NetworkManager + Bluetooth through BlueZ, both over D-Bus (v0.1.0, merges the unreleased `wifi` and `bluetooth`, PLANS MRG-02): `connectivity_status`, `wifi_status/scan/known/connect/disconnect/forget/radio`, `bt_status/devices/scan/connect/disconnect/pair/forget/power`. NM keeps the credentials — saved profiles or open/OWE networks only, never a passphrase (`ERR_WIFI_NEEDS_SECRET` otherwise); devices by address or unambiguous name, battery via Battery1; disconnect/forget/radio/pair gated with confirmation. Each backend optional. `PERMISSION_WIFI`+`BLUETOOTH` (protocol 1.8) |
| `telegram-bot` | `plugins/telegram-bot/` | `network`, `agent` (+`speech` for voice, `secrets` for the token) | Telegram **Bot API** client for `agent` (v0.2.0): long-poll `getUpdates` over `network`'s gated `http_request`, default-deny chat allowlist, token vault-first. Text and voice notes (OGG → ffmpeg → `stt_transcribe`, or OpenAI as-is) → `goal_start` (`kind: chat`, one session per chat, persisted in `$VYN_DATA_DIR`, unknown chats always fresh; `/new`); `needs_confirmation` → inline Allow/Deny → `goal_resume`. voice replies (`tts_synthesize` → OGG/Opus → `sendVoice`, opt-in); `tgbot_status`/`tgbot_send`; token redacted from every error. `PERMISSION_NETWORK`+`SECRETS` |
| `cloud-sync` | `plugins/cloud-sync/` | `sync`, `network` (+`secrets`) | remote snapshot transport for D-13 `sync` state (v0.1.0): WebDAV file or S3-compatible object (SigV4, pinned to the AWS doc vector) via `network`'s gated `http_request`; ChaCha20-Poly1305 sealing by default (plaintext only on explicit opt-in), creds + key vault-first. `cloud_sync_push` (skip-if-unchanged / force), `cloud_sync_pull` (adds keys the host lacks — host wins, never deletes), `cloud_sync_status`; push-if-changed timer + pull on start. `PERMISSION_NETWORK`+`SECRETS` |
| `input` | `plugins/input/` | — | synthetic keyboard/pointer (v0.1.0): `input_status/type/key/click/move/scroll`. Wayland keyboard via `wtype`, pointer via `ydotool`; X11 both via `xdotool`; argv-only, typed text through stdin. type/key/click are high-risk with confirmation (they act on whatever has focus). `PERMISSION_INPUT` (protocol 1.8, needs a kernel on it) |
| `browser` | `plugins/browser/` | — | read/control the user's real browser (v0.1.0): MV3 extension (Chromium-family + Firefox) ⇄ `browser-native-host` (native messaging, relay only) ⇄ per-user unix socket ⇄ the kernel-spawned plugin. `browser_status/tabs/active_tab/open/navigate/activate/close_tab/page_text/screenshot`; http(s)-only navigation, incognito never exposed, close gated with confirmation; `browser --install-native-host` registers the host. `PERMISSION_BROWSER`, sandboxed; live-tested with Chromium |
| `home` | `plugins/home/` | `mqtt` (VDP/Zigbee2MQTT only), `secrets` | one home device registry (v0.1.1): `home_devices/state/set/set_confirmed/status` over an operator device file (ids, rooms, aliases). Wi-Fi devices directly — ESPHome `web_server` REST and Tasmota `cm?cmnd=` HTTP, LAN-only (private literals or `.local`/`.lan`/`.home.arpa` names, resolved addresses re-checked); VDP firmware via `mqtt_device_command` (mqtt's allowlist still applies) and Zigbee via Zigbee2MQTT (`mqtt_publish` set/get, state read back with `mqtt_last_message`). Locks and operator-marked `sensitive` devices only through the confirmed action. `PERMISSION_HOME`+`NETWORK` (the mqtt actions are network-gated), `sandbox: false` (own LAN sockets; `network` blocks private ranges by design) |
| `presence` | `plugins/presence/` | `automations` (consumer of its events) | who is home from phones on the LAN (v0.1.0): `presence_status/check`; TCP probe (handshake or RST) + kernel neighbour table, MAC-matched, last-IP hint per MAC; away only after `PRESENCE_PLUGIN_AWAY_AFTER_S` of silence, startup never fires. Events `plugin.presence.arrived/left/home_occupied/home_empty`. `PERMISSION_NETWORK`+`EVENT_PUBLISH`, `sandbox: false` |
| `indexer` | `plugins/indexer/` | `vector-db` (→ `ai` embeddings) | semantic search over chosen folders (v0.1.0): `index_search/status/rescan`. Periodic walk (no symlinks, excluded dirs), re-embeds only changed files (mtime/size), drops deleted ones; md/txt/rst/org/html, PDF via `pdftotext`; paragraph-aware 1200-char chunks with overlap into its own `vector-db` collection; state in `$VYN_DATA_DIR/index.json`, embedding outage stops the scan for a retry. `PERMISSION_FILES_READ`+`STORAGE` |
| `a11y` | `plugins/a11y/` | — | application UIs through the AT-SPI bus (v0.1.0): `a11y_status/enable/apps/tree/find/read/focus/do/set_text`. Elements by name/role (app or window title), text and values read back, actions and text replacement high-risk with confirmation; walks bounded by depth/nodes/8 s deadline, 2 s per D-Bus call. `PERMISSION_SYSTEM`, works under `sandbox: true` (live on GTK 4) |
| `timers` | `plugins/timers/` | `database` | timers and alarms that survive restarts (v0.1.0) |
| `maps` | `plugins/maps/` | `network` | places, routes and nearby search on OpenStreetMap, no key (v0.1.0) |
| `backup` | `plugins/backup/` | — | scheduled and manual snapshots of Vynkor data with verification (v0.1.0) |
| `mcp` | `plugins/mcp/` | — | tools of external MCP servers (v0.1.0) |
| `money` | `plugins/money/` | `database`; uses `network` | expenses, budgets, CSV import and export, reference exchange rates and unit conversion (v0.1.0) |
| `youtube` | `plugins/youtube/` | `yt-dlp`, `mpv` on the computer | search, captions, playing in mpv or the browser (v0.1.0) |
| `pdf` | `plugins/pdf/` | Poppler, Ghostscript, LibreOffice on the computer | read, merge, split, compress and convert documents inside `PDF_PLUGIN_ALLOWED_ROOTS` (v0.1.0) |
| `docker` | `plugins/docker/` | Docker or Podman CLI | containers, logs, start, confirmed stop and restart (v0.1.0) |

## Planned

Dependency order — each row can start once everything in "depends on" ships.

| Plugin | Purpose | Depends on | Permissions |
|---|---|---|---|
| `capture` (webcam) | V4L2 webcam frame + recording on top of the shipped screen capture | new wire value | `PERMISSION_CAMERA` (new, enum 23) |
| `hotkey` (rest) | dedicated `PERMISSION_HOTKEY` (enum 24, same wire bump as 20–23 — installer-probe gap rule; meanwhile `PERMISSION_SYSTEM` + `EVENT_PUBLISH`) and an X11 `XGrabKey` backend | wire bump | `PERMISSION_HOTKEY` (new, enum 24) |
| `webclient` | browser chat UI + mic voice input/TTS playback, talks to kernel WS API | `agent` (Kairo), `stt`, `tts` | none itself — client only, auth via kernel JWT |

`notes` and `calendar` shipped as exactly that — thin schema + validation on
top of `database`, same relationship `ai` has to `network`. Calendar's v1
reminder scan is an internal timer loop; migrating firing to the future
`scheduler` plugin stays an open option (`plugins/calendar/ROADMAP.md`).

Under the Manifest v2 data-driven permission model (§3), any plugin that
invokes `network`'s gated `http_request` — the shipped
`ai`/`tts`/`stt`/`search` and the planned `email` — declares
`PERMISSION_NETWORK` itself: T-19 requires the *caller* of a gated action to
hold its permission,
and the per-action `permission` in `network`'s manifest makes that check
data-driven ("any caller without the permission is denied").

`secrets` shipped (0.1.0) — `ai`/`tts`/`stt` now resolve provider API keys
**vault-first**: `secret_get` against their own per-caller vault keyed by the
env-var-style handle (`api_key_env`), with the plaintext config env var as
fallback — the vault wins when both exist. `network` keeps no keys (it is the
transport; callers attach them). The allowlist
(`AI_PLUGIN_ALLOWED_KEY_ENVS` etc.) still gates which handles a caller may
reference.

`agent` ships last: it's the integration point for everything else, so it's
the plugin most likely to change shape once the others exist and their real
action surfaces are known.

`webclient`/`daemon`/`telegram-bot` are all thin clients to `agent` — no business
logic of their own, just UI surface (browser, headless mic/speaker, bot chat)
over the same kernel WS API. Separate plugins because their lifecycle
differs: `webclient` opened on demand, `daemon` runs always-on in
background, `telegram-bot` is driven by bot API polling/webhook — different
supervisor/resource-limit config per README's "separate processes" model.
`telegram-bot` is a client, not a `notify` channel — it's two-way (replies,
voice notes in), `notify` stays one-way alert delivery only.

**Sketched, unnamed:** a fourth client that gives `agent` (Kairo) a visible
body — an animated on-screen companion. A small always-on-top Wayland
creature rendered on a `wlr-layer-shell` overlay surface (sprite rig,
data-driven JSON animation clips): speech bubbles, emotes, idle behavior,
reactions to system state; user interaction flows back through it (text
prompt, click/drag). Like the other clients it talks to `agent`, but
unlike them it also *embodies* it: body control (`say`/`emote`/`walk_to`/
`vanish`/`sleep` — exact action names TBD) is served as ordinary manifest
actions, so the agent drives its own avatar through the standard tool-call
loop instead of prompt-side stage directions, and `telegram`/`webclient`
can puppet the body too. Senses and effectors are never reimplemented
in-process — voice is `stt`/`tts`, attention is `window` + `capture`,
media is `media`, app launching is `launcher` — the same split earlier
X11-hack prototypes did by hand, now behind permissions. Implementation
sketch: a `vynkor-sdk-rust` plugin process hosting the Wayland renderer
itself (software sprite rasterizer; precedent for touching the desktop
session from a plugin process is `media` on session D-Bus); if supervisor
coupling to a GUI-bearing process proves annoying, split into a headless
body plugin plus a thin renderer client later. Works unmodified on any
layer-shell compositor (Hyprland, niri, sway/wlroots); compositor-specific
bits stay out of the protocol — global hotkeys are compositor binds
calling a local ctl socket, not a plugin capability. Depends on `ai` at
MVP (chat without the goal loop), upgrades to `agent` when it ships; the
full experience wants `stt`/`tts`, then `window`/`capture`. Permissions:
none of its own beyond what it calls, same model as the other clients.
No table row or directory until the name is decided.

Considered and skipped: `contacts` (fold into `database` as a schema
convention, not its own CRUD/permission), `translate` (`ai` chat completion
already does this via prompt, no dedicated plugin needed), `image`
(image *generation* and *vision* are just more provider calls — vision is
`chat_completion` with base64 image content blocks, same providers, same
vault-first keys, same gated `http_request` routing — so both move into
`ai`'s plan, see `plugins/ai/ROADMAP.md`; local OCR belongs to whoever
holds the pixels, so `capture` runs tesseract over its own frames,
argv-only like `clipboard`/`notify`. A standalone OCR-of-arbitrary-images
plugin stays YAGNI until a real consumer exists — e.g. an agent reading
photos/receipts — and would then be a tiny tesseract-spawn plugin, not a
network+secrets one), `sms` (external
per-message cost for uncertain payoff — `telegram`/`notify` cover the
notification-to-phone case already), `shell` (arbitrary command exec breaks
the narrow-permission-per-plugin model every other plugin follows —
`filesystem`'s read-only `fs_list`/`fs_read` actions cover the "just let it
browse files" use case without an exec surface).

`home` speaks to devices over Wi-Fi (ESPHome/Tasmota HTTP) and, through
`mqtt`, to VDP firmware and Zigbee (Zigbee2MQTT, state read back through
`mqtt_last_message`). Next: ESPHome web_server auth, and Thread/Matter
through a Matter controller (`python-matter-server` WebSocket) once a
border router is in the home.

`browser` is an extension, not CDP-driven — works against the user's real
browser/profile/logged-in sessions, no `--remote-debugging-port` launch
flag, permissions surfaced through the browser's own extension-permission
UI. Extensions can't open a UDS socket directly, so the plugin has two
halves: a native-messaging host (stdio, spawned by the browser, this is the
real `vynkor-sdk-rust` plugin talking to the kernel) and the extension
itself (JS, `tabs`/`scripting` permissions) relaying over
`chrome.runtime.connectNative`.

## Concurrency model for hot-path plugins

**Shipped** (SDK `vynkor-sdk` 0.1.4, `feat/concurrent-serve-loop`).

The kernel protocol already supports multiple in-flight `ActionRequest`s per
plugin connection — `action_id` is the correlation key end-to-end (see
`ActionRequest`/`ActionResponse` in `wire/proto/vynkor_protocol.proto`), the
pending-action registry tracks them independently
(`src/ipc/protocol.rs:568-577`), and there's already a per-caller concurrency
cap (R6-03). Responses do not need to come back in request order. No kernel
or wire-protocol change was ever needed — this section is now purely a
plugin-implementation pattern, and the pattern lives in the SDK.

The SDK's default `Plugin::serve()` loop is sequential
(`recv().await` → `on_message().await` → reply → next `recv()`), which is
fine for low-volume, network-bound plugins (`ai`, `tts`, `stt`) but wrong
for storage-class plugins called far more often. The SDK now ships a
concurrent message loop as a first-class facility (`vynkor-sdk/src/concurrent.rs`,
replacing the hand-rolled copies that `database` and `network` used to each
maintain):

- `ConcurrentHandler` trait (`id`/`version`/`manifest`/`on_init`/`accept`/
  `on_action`/`on_event`/`on_message`/`on_shutdown`) — implemented by the
  plugin, invoked through `&self` from many concurrently running tasks, so
  the plugin shares interior state (pools, caches) behind `Arc`.
- `serve_concurrent(client, jwt, handler)` — registers, runs `on_init`, then
  drives the loop to shutdown; plugin `main` functions no longer need their
  own `PLUGIN_ID`/`PLUGIN_VERSION` constants.
- `run_concurrent_loop(client, handler)` — the loop itself, for tests
  against a pre-registered client (`UnixStream::pair`).
- `response_envelope(action_id, result)` — the one shared
  `ActionResponse`/`ACTION_ERROR` builder both plugins had duplicated.
- The loop: one task owns the `VynkorClient` exclusively and
  `tokio::select!`s between `client.recv()` and an mpsc channel of completed
  responses; each inbound `ActionRequest` is `tokio::spawn`ed, so requests
  run concurrently and replies may come back out of order (kernel matches on
  `action_id`). The client is never behind a lock, so a replying handler
  can't deadlock against the loop parked in `recv()`. A panicking handler is
  caught by a double-spawn and becomes an `ACTION_ERROR` response instead of
  a silently dropped reply.
- Optional `accept(&req)` pre-spawn gate: run in the loop task to reject an
  over-cap request without spawning a task at all (`network`'s per-caller
  in-flight cap uses it; the authoritative reservation re-checks inside
  `on_action`, since a slot may have been taken between gate and
  acquisition).

`database` and `network` are migrated onto the SDK loop (their hand-rolled
`run_loop`/`spawn_handler`/`response_envelope` copies are deleted); all their
existing tests — including the deadlock-regression and per-caller-cap tests —
pass unchanged. `vector-db` and anything else on the hot path get the pattern for free by
implementing `ConcurrentHandler`. `notes`/`calendar`/`scheduler` don't
implement it — they're CRUD wrappers that call `database`
through a channel-fronted RPC proxy so their serve loop remains the single
reader of the connection (`send_action`'s discard-while-waiting would
otherwise eat inbound frames during handler or timer-driven outbound calls).
Rust only for these — no Python/C++
SDK versions of `database` or `vector-db`; hot-path plugins stay in the SDK
with the async pool story.

## Kernel-side changes needed (vynkor repo, not this one)

Most of the above needs **no** kernel change — `PERMISSION_NETWORK`,
`PERMISSION_FILES_READ`/`WRITE`, `PERMISSION_SYSTEM`, `PERMISSION_AUDIO`,
`PERMISSION_NOTIFY`, `PERMISSION_SCHEDULER`, `PERMISSION_BROWSER`,
`PERMISSION_IPC_SEND` already exist in
`wire/proto/vynkor_protocol.proto:107-124` and cover `filesystem`, `system`/
`window`, `notify`, `scheduler`, `browser` respectively. `stt`/`tts` shipped
with **zero** kernel changes (no declared permissions — local ONNX runs
in-process, cloud providers route through `network`).

What's actually new, in `vynkor`:

- **Proto enum addition — protocol v1.4.** **Shipped** (wire housekeeping,
  `vynkor-wire` 0.2.1): 5 new `PermissionType` values **15–19** defined
  (`PERMISSION_STORAGE = 14` shipped with `database`; 7 and old
  `PERMISSION_AI` are `reserved`, don't reuse):

  | Value | Permission | Plugin |
  |---|---|---|
  | 15 | `PERMISSION_SECRETS` | `secrets` |
  | 16 | `PERMISSION_CLIPBOARD` | `clipboard` |
  | 17 | `PERMISSION_LAUNCH` | `launcher` |
  | 18 | `PERMISSION_SCREEN` | `screenshot` |
  | 19 | `PERMISSION_HOME` | `home` |

  Values are **contiguous (15–19)** — the installer's
  `known_permissions()` probe (`vynkor/src/marketplace/installer.rs:25`)
  walks enum codes and stops after 4 consecutive misses, so a gap ≥4 would
  silently reject installs of any plugin declaring a later value. The
  `// v 1.4` header bump landed in the same change. The kernel's own `M9`
  (zero-value enum renumber, wire-breaking) **missed** this bump and landed
  on protocol **v1.5** (`vynkor-wire` 0.2.2, 2026-08-13): `ActionStatus`/
  `CommandStatus` now have `*_UNKNOWN = 0` so a missed `set_status()` fails
  loudly instead of faking OK.

  **Next batch (not yet defined in proto)** — when the new plugins land,
  values continue contiguously at **20–24**, same installer-probe
  constraint: `PERMISSION_WIFI` = 20 (`connectivity`),
  `PERMISSION_BLUETOOTH` = 21 (`connectivity`), `PERMISSION_INPUT` = 22
  (`input`), `PERMISSION_CAMERA` = 23 (`capture`), `PERMISSION_HOTKEY` =
  24 (`hotkey`). One wire bump covers all five; land them together or
  keep the gap rule in mind if split.
  `metrics`, and the extended `system` need no new values — they reuse
  existing ones (`sound` already shipped that way on `PERMISSION_AUDIO`).
- **Regenerate `vynkor-wire` prost types.** **Shipped** — the generated
  `PermissionType` (prost, build-time from the proto) includes the new
  values; `known_permissions()` (kernel `R8-01`) and the JWT `permissions`
  claims (free-form strings) adopt them automatically, no kernel Rust
  source change needed. `vyn plugin install` now accepts manifests
  declaring the new permissions (e.g. `PERMISSION_SECRETS`).
- **Proto-copy sync — all three copies on v1.4.** **Shipped** — the kernel
  repo vendors no proto (`src/proto.rs` is
  `pub use vynkor_wire::proto::vynkor;`), so the crate is the single source
  of protocol truth for kernel + SDK-rust. The R8-05 byte-identity test
  (`tests/unit/test_proto_sync.rs`) guards the remaining copies:
  - `vynkor-wire/proto/vynkor_protocol.proto` — the source of regeneration;
  - `vynkor-sdk-python/proto/...` + `vynkor-sdk-cpp/proto/...` — synced to
    v1.4 (previously on v1.2/v1.3); the Python binding
    (`vynkor-sdk-python/vynkor/vynkor_protocol_pb2.py`) was regenerated via
    `scripts/gen_proto_python.py` and the R8-05 marker check extended to
    the five new permission values.
  `pub const PROTOCOL_VERSION` was added to `vynkor-wire` alongside — it
  mirrors the proto header comment (now `"1.5"` / `// v 1.5`). Long-term:
  vendor the .proto as an asset inside the vynkor-wire crate and have SDK
  build scripts generate from the *installed package* — removes vendoring
  entirely, so the SDKs can't drift even in principle.
  (`scripts/gen_proto_python.py` was repaired earlier — it regenerates the
  Python binding from `../vynkor-wire/proto/` and works.)
- **`src/auth/permissions.rs::required_permission_for_action`** — only
  needs an entry if a new plugin's action is *providable through another
  plugin* (the anti-laundering pattern that exists for `http_request` →
  `PermissionNetwork` today). None of the planned plugins expose a
  primitive like that, so no additions expected — evaluate per-plugin as
  each one lands, not a bulk change now.
- **Read-only discovery commands for the agent — shipped (2026-08).**
  `list_plugins` (new `CommandHandler` arm: registered plugins with their
  actions) joined the existing `get_manifest`, and both are exempt from the
  `PERMISSION_KERNEL_ADMIN` gate alongside `health_check`
  (`READONLY_COMMANDS` in `vynkor/src/ipc/protocol.rs`). This is what lets
  the `agent` plugin pull tool specs from registered manifests without
  holding admin. Read-only by construction and the data is public
  distribution metadata (it ships in registry.json); every mutating command
  stays admin-gated.
- **`daemon`'s always-on lifecycle** — resolved by the kernel's R10-01/R10-04
  (2026-08): a plugin in `plugins.d/` is auto-spawned at boot and `vyn plugin
  enable|disable <slug>` toggles that. `daemon` needs no kernel change — just
  a drop-in file; no open question remains.

No new Envelope payloads, IPC, framing, or orchestrator changes needed:
every planned plugin fits the existing `ActionRequest`/`Event`/
`EventPublish`/IPC/streaming/`AudioStreamChunk` + WebSocket surfaces.

## Infrastructure Evolution: Plugin Distribution & Registry

A single distribution format for plugins, built so the format itself never
needs a breaking change (additive fields, lenient parsing) and the artifact
host is swappable (relative URLs). **Normative schema:** `vynkor/docs/
PLUGIN_REGISTRY_SCHEMA.md` (kernel repo) — this file is the plan, that doc is
the contract. `scripts/package.sh` is the one tool that writes both sides and
must stay in sync with the schema.

### Roles (delivery vs execution separation)

- **`plugin.json`** (manifest) — *execution*: what runs, what it can do.
  Lives inside the archive; the in-archive copy is authoritative.
- **`registry.json`** — *delivery index*: what's available, where, per-version
  sha256/signature. The machine source of truth the kernel reads.
- **`dist/`** — *artifact store*: co-located per-version files for humans,
  ops, and at-rest audit. **Not consumed by the kernel.** `package.sh`
  generates the registry entry and the dist files from one computation, so
  the two representations cannot drift.

### 1. Distribution Store (`dist/`) — hierarchical

```
dist/{slug}/
├── latest.json                    # {"version": "0.2.0"} — host-agnostic pointer
├── assets/                        # version-agnostic: icon.png, setup.md, dependencies.json
└── versions/{version}/
    ├── {slug}-{version}.zip       # binary archive
    ├── {slug}-{version}-src.zip   # source archive (audit)
    ├── plugin.json                # manifest of this version (browse without downloading)
    ├── checksum.sha256
    └── signature.sig
```

- **Version isolation**: one folder per release → retention, rollback,
  partial mirroring, per-folder CDN cache control, per-plugin storage
  management on a self-hosted VPS.
- **`latest.json` instead of a symlink**: GitHub raw / static CDNs do not
  follow symlinks. The kernel does not depend on it either — it resolves
  latest as semver-max over the registry `versions` map **among entries with
  `status: stable` (or absent status), falling back to any version when no
  stable exists** (zero drift). `latest.json` is for humans/ops/mirroring.
- **`assets/`** (not `resources/`) to avoid confusion with the manifest's
  `files` field. `dependencies.json` here lists *system* packages for the
  kernel's optional auto-check — distinct from the registry's plugin
  `dependencies`.
- The per-version `plugin.json`/`checksum.sha256`/`signature.sig` are for
  manual verification and browsing; the registry carries the same values
  (same computation, two outputs).
- **The browse-copy `plugin.json` is NOT covered by the entry signature**
  (only the zip's sha256 is signed). The kernel must never read it — the
  authoritative manifest is the one inside the zip, which IS covered via the
  signed zip hash. Browse copy is humans-only.

### 2. Registry Evolution (`registry.json`)

Array → object map keyed by slug. The kernel parser already accepts this form
and the R10-03 cache is ready:

```json
{
  "meta": { "apiVersion": 2, "lastUpdated": "2026-08-13" },
  "revoked": ["evil@1.0.0"],
  "ai": {
    "name": "AI",
    "description": "Provider-agnostic LLM chat completion.",
    "category": "ai",
    "tags": ["llm"],
    "status": "stable",
    "source_url": "https://github.com/vynkor-core/vynkor-plugins/tree/develop/plugins/ai",
    "versions": {
      "0.1.0": {
        "archive_url": "dist/ai/versions/0.1.0/ai-0.1.0.zip",
        "sha256": "<hex>",
        "signature": "<hex>",
        "min_kernel_version": "0.1.0",
        "max_kernel_version": "*",
        "dependencies": { "network": ">=0.1.0" }
      }
    }
  }
}
```

- **`archive_url`** — the registry ships **absolute** URLs
  (`https://raw.githubusercontent.com/...` today); the kernel's R10-03 parser
  also accepts **relative** ones resolved against the registry's own base URL.
  Moving the store GitHub → own VPS → Cloudflare R2, or pointing at a
  community marketplace, is a one-line `registry_url` change in config.yaml.
  Nothing gets re-published.
- **No permissions in the registry** — execution metadata lives in the
  manifest (inside the archive); duplicating it in the registry would only
  drift. `vyn plugin search` surfaces name/description/category instead.
- **`status`** (`stable`/`beta`/`deprecated`/`hidden`/`revoked`) — only
  `revoked` is kernel-enforced (R10-03): the root `revoked: ["slug",
  "slug@version"]` list folds into entries, `vyn install` refuses, entries
  stay listed with a `[revoked]` marker, and revocation outlives the cache
  TTL. Default at slug level; an optional `versions[].status` overrides it
  per version (e.g. `0.1.0` stable, `0.2.0` beta).
- **`dependencies: { "slug": ">=semver" }`** — install-time, transitive:
  `vyn install` resolves and installs prerequisites first, refuses on version
  mismatch. **Kernel-enforced** — a plugin whose deps aren't installed is not
  installable. Load-time ordering stays the manifest's existing `requires`
  (already enforced: missing deps / cycles refuse the plugin).
  **Range syntax is deliberately limited to `>=x.y.z` or exact `x.y.z`** —
  no caret/tilde/AND-OR. The resolver stays a simple recursive walk with
  cycle detection (same shape as `requires`); a full npm-style resolver is
  out of scope for the dumb kernel.
- **`meta`** — lastUpdated + apiVersion for cache invalidation (R10-03
  echoes it into `registry-cache.json`, accepts `apiVersion`/`api_version`).
- **One active registry per install** — `registry_url` + `marketplace_public_key`
  config.yaml overrides already exist. A community marketplace is another URL
  + key the operator chooses to pin (entries must verify against that key).
  Multi-registry aggregation/search is future work and not blocked by the
  format.

### 3. Manifest Optimization (`plugin.json`)

- **Clean-up**: remove delivery data (`archive_url`, `sha256`) from the
  manifest — it lives in the registry now.
- **Per-action specification**: `actions` become objects, not strings:
  `[{ "name": "http_request", "permission": "network", "input": {...}, "output": {...} }]`.
  The per-action `permission` makes the kernel's anti-laundering check
  (`required_permission_for_action`, today hardcoded for `http_request` →
  `PERMISSION_NETWORK`) **data-driven**: any caller without the permission is
  denied, whatever the action. Input/output schemas serve Vynkor Web and the
  future `agent` tool dispatch. The declared `permissions` set stays as-is —
  kernel Steps 3/4 (unknown permission, config-grant cross-check) unchanged.
- **`config_schema`** — JSON Schema (draft-07 subset), not a custom format.
  Vynkor Web auto-generates settings forms; the plugin validates its own
  config. The kernel does not validate (dumb core).
- **`files`** (renamed from `resources`) — explicit list of files extracted
  from the archive into the plugin's working directory. Doubles as the
  **extraction allowlist**: the installer extracts only the declared files
  and ignores the rest (tighter than "extract everything" on top of the
  zip-bomb limits). Renamed to avoid confusion with `dist/{slug}/assets/`.
- **No `api_level`** — decided against. The kernel is a dumb router; its
  plugin-visible contract is the wire format + the permission enum, both of
  which live in `vynkor-wire` (below). Compatibility is fully covered by:
  `kernel_compatibility_range` (semver — the gate), the installer's
  `known_permissions()` probe (new permissions are adopted automatically when
  the kernel bumps its vynkor-wire dependency), and additive/lenient manifest
  parsing (unknown fields ignored). A separate api_level axis would need a
  mapping table maintained forever — YAGNI. If a plugin-visible kernel
  behavior ever genuinely needs gating, add one optional manifest field then.

### 4. Protocol single source (`vynkor-wire`)

The kernel already consumes every protocol type from the crate: `src/proto.rs`
is `pub use vynkor_wire::proto::vynkor;` and `known_permissions()` probes the
generated `PermissionType`. A protocol/permission change is therefore already
"bump vynkor-wire → kernel + SDK-rust adopt via the dependency." Remaining work:

- ~~Add `pub const PROTOCOL_VERSION` to vynkor-wire~~ — **done** (0.2.1,
  `"1.4"`); it now mirrors the proto header comment.
- ~~Sync the vendored copies + fix `gen_proto_python.py`~~ — **done**:
  `vynkor-sdk-python/proto` and `vynkor-sdk-cpp/proto` are on v1.4 (they
  were on v1.2/v1.3), the Python binding was regenerated, and the R8-05
  byte-identity test + pb2 marker check guard them (markers extended to the
  new permission values). `gen_proto_python.py` was repaired earlier and
  verified working.
- Long-term: vendor the .proto as an asset inside the vynkor-wire crate and
  have SDK build scripts generate from the *installed package* — removes
  vendoring entirely, so the SDKs cannot drift even in principle.

### 5. Signing

Trust model (T-11): Ed25519 over the **S1 canonical message**
`{slug}:{version}:{sha256}:{status}:{archive_url}:{min_kernel_version}:{max_kernel_version}`
— the whole delivery surface is bound, so a compromised serving channel can't
flip `revoked → stable`, redirect `archive_url`, or loosen the compat bounds
without breaking the signature. Verified against the pinned maintainer public
key (`official_source()` in vynkor-manager). The canonical form lives in
`vynkor-manager/src/registry.rs::signed_message`; `scripts/package.sh`
signs it at packaging time (key from env/file, never committed) and
`scripts/resign.py` re-signs published entries without rebuilding archives
(`--check` verifies existing signatures against the pin). Host migration
never touches keys — only `registry_url`.

### Sequencing

1. **Registry v2 + dist/ hierarchy + package.sh** — map form, relative URLs,
   `dependencies`, new dist layout, signing step. Kernel is already tolerant;
   one PR in this repo. **Shipped** (PR #5).
2. **wire housekeeping** — `PROTOCOL_VERSION` const, sync SDK copies to v1.4,
   fix `gen_proto_python.py`. **Shipped** — wire is at protocol **v1.5**
   (5 new `PermissionType` values 15–19 landed in v1.4, status-enum renumber
   M9 in v1.5) with `vynkor_wire::PROTOCOL_VERSION`;
   `vynkor-sdk-python` + `vynkor-sdk-cpp` vendored copies and the Python `pb2`
   binding synced (R8-05 byte-identity + marker checks pass); Rust
   `vynkor-sdk` restored to the published 0.1.2 API surface (streaming methods
   had gone missing from the repo) and bumped to 0.1.3. **Both crates are
   published** (2026-08-13) — `vynkor-wire` **0.2.2**, `vynkor-sdk` **0.1.3** —
   and the kernel's `[patch.crates-io]` git overrides are **dropped**
   (`gen_proto_python.py` had already been repaired in an earlier PR —
   verified working, no change needed).
3. **Manifest v2** — per-action permissions + `config_schema`; touches every
   plugin, kernel load-time checks, and Vynkor Web. **Shipped for plugins +
   kernel** (all 6 manifests are v2, kernel parses object-form `actions`,
   enforces `files` extraction allowlist, and the anti-laundering check is
   data-driven from per-action `permission`). Vynkor Web consuming
   `input`/`output`/`config_schema` for form generation is still open.


- No plugin-to-plugin direct calls — everything routes through the kernel,
  same as `ai` → `network` today.
- No new kernel-level scheduling/timer primitive — `scheduler` is an
  ordinary plugin publishing to the event bus / firing actions on a timer,
  matching the "zero-AI/zero-scheduling in kernel core" precedent already
  set for `ai` (`plugins/ai/ROADMAP.md`, "Non-goals" section).
- `vector-db` stays a separate plugin from `database`, not a mode of it —
  different backend, different access pattern (similarity search vs
  relational/KV), same reasoning that kept `ai` from reinventing `network`'s
  HTTP client.
