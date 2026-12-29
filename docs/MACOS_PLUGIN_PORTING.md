# macOS plugin porting plan

Source review on 2026-12-22 covers 50 plugin manifests, including 49 entries
in the existing registry and the unpublished `phone` plugin. The
[native preview](MACOS_PLUGIN_PREVIEW.md) started with ten P0 and three P1
candidates. The Mac runtime and installation checks are pending.

Since then the desktop plugins have native backends: `system`, `mic`,
`sound`, `capture`, `hotkey`, `input`, `window`, `a11y`, `media`,
`connectivity`, `metrics`, `presence` and `browser`. The "macOS" section of
each README says what works, what does not and which permission it needs.
They share `plugins/_shared/mac-native`. The Mac package set is now the whole
Linux store, except `speech`, `stt`, `tts`, `daemon` and `phone`. `scripts/check-macos.sh` lints and
tests every plugin on a Mac. The tables below still hold for the acceptance
checks, which need a person at a real Mac.

Keep plugin IDs, action schemas, events and stored data formats shared across platforms. Add macOS
implementations where a plugin touches the desktop or operating system.

## P0 — Install, chat and receive reminders on a Mac host

| Plugins | Work | Acceptance on a clean Mac |
| --- | --- | --- |
| `database`, `secrets`, `vector-db` | Verify native SQLite builds, the plugin data paths supplied by the kernel, file modes and existing formats. Keep the current vault and database formats. | Create data, restart, update and roll back a package. History, credentials and search data remain usable. |
| `network`, `ai`, `agent`, `chats` | Validate the existing HTTP/provider/chat chain, TLS certificate trust and provider errors under Finder launch. | Complete host setup in Desktop, send a chat, check history after reload and exercise an unavailable provider. |
| `scheduler`, `tasks`, `notify` | Verify the existing native notification helper and inbox, focus mode, and reminder delivery after restart or sleep. Track remote-client notification forwarding as a separate Desktop/host feature. | See the banner and inbox entry on the host, preserve the inbox on denial, and avoid duplicate or completed-task alerts. |

Use the signed registry for the current architecture in the Store. Confirm
install, update and rollback from Desktop. Verify that client mode reaches
the paired host and that local capabilities identify which machine runs
them. Review Mac package eligibility before adding entries. The kernel
currently runs plugins with the signed-in user's privileges on macOS,
including when their Linux configuration requests sandboxing. Show that
execution model in the Store before offering broader installation.

Mac host setup now reports missing base packages before attempting an
install. If desktop delivery fails, the Mac notification provider retains
the entry in the inbox and returns the delivery error. The Linux provider
keeps its existing delivery behavior.

## P1 — Everyday desktop actions and voice

| Plugin | Mac work | Acceptance |
| --- | --- | --- |
| `clipboard` | Native text reads and writes use NSPasteboard through the Desktop launcher. Detect macOS before checking Wayland and X11. Use UTF-8 and cap reads while draining stdout. Preserve history semantics. | Copy and paste between Vynkor and TextEdit with empty, Unicode and multiline input. A rich-only clipboard should read as empty. Check provider status, size limits and history. |
| `launcher` | Discover app bundles in system, shared and user Applications folders. Use bundle IDs, retain the configured allowlist, and open the discovered bundle through Launch Services. | Discover and open Notes and a user-installed app. Handle duplicate names and reject IDs outside the allowlist. |
| `system` | Exercise the existing macOS battery, volume, host-info and process paths. Verify lock on the supported OS versions because the current path depends on the system CGSession executable. Return unsupported for capabilities without a working backend, including brightness and power profiles. | Battery on a laptop, no-battery response on a desktop, volume and mute on multiple outputs, and actual session lock where supported. |
| `filesystem` | The native Trash operation uses the Desktop launcher after the existing path allowlist check. Check APFS case behavior, symlinks and aliases, protected folders and external volumes. | Browse and read an allowed folder, write a test file and recover it from Finder Trash. Reject a path outside the allowed roots and show a clear permission error. |
| `sound` | Add native AVAudio playback for files and the PCM stream path. Preserve stop, volume and format negotiation. Report unavailable capability for a requested device or format when unsupported. | Play speech through the default device, stop playback and switch output while idle. Check cancellation and device disconnects. |
| `mic` | Add native AVAudioEngine/Core Audio input behind the recorder interface. Adapt negotiated input to the existing PCM stream and end-of-stream contract. Arrange permission ownership and prompting through the signed app or its signed helper. | Grant, deny and revoke Microphone access. Test built-in and USB input, cancellation and a device change during a session. |
| `speech`, `stt`, `tts` | Package `speech` and its Sherpa dependencies for both architectures, preserving model paths and stream formats. Treat `stt` and `tts` as legacy compatibility for existing consumers and test them before shipping either. | On a clean Mac, download a voice model, transcribe a clip and play a reply offline using both supported architectures. Check upgrade with existing models. |
| `hotkey`, `daemon` | Connect the registered macOS shortcut to the plugin's press/release events while coordinating its ownership with Desktop. Move the daemon's Mac voice path to verified `speech` actions, retaining compatibility for existing configurations. Gate focused-app dictation on the `input` provider. | Hold and release to talk, release before speech and cancel mid-turn. Verify collisions, app quit and recovery from a missing release event. |
| `automations` | Validate rule preview and dispatch with Mac capabilities and existing time windows. Mark dependencies unavailable when the host cannot perform an action or lacks permission. | Preview and run a reminder or clipboard rule. Verify the same rule reports why it cannot run with the capability disabled. |
| `calendar`, `contacts`, `notes`, `weather` | Qualify the existing packages with their database/network dependencies. Treat Apple Calendar and Contacts sync as separate integrations. | Use the existing features in Desktop or via the registered actions and confirm persistence and dependency errors. |

Apple references for this wave include [NSWorkspace](https://developer.apple.com/documentation/appkit/nsworkspace)
and [AVAudioEngine](https://developer.apple.com/documentation/avfaudio/avaudioengine).

## P2 — Optional integrations

| Plugins | Work and release check |
| --- | --- |
| `metrics` | Replace Linux `/proc` and power-supply reads with macOS CPU, memory and battery sampling. Reuse the shared history, retention and threshold logic. Verify units, no-battery behavior and missing samples separately from zero. |
| `browser` | Implement browser-specific Native Messaging registration under Application Support with a private shared socket path used by both ends. Test Chrome-family and Firefox installation, browser restart, Store update and uninstall. Qualify signed extension distribution separately. |
| `capture` | Port screenshots and recording to ScreenCaptureKit with explicit screen-recording consent. Evaluate Vision as the native OCR backend. Check API availability at the minimum OS, multiple monitors, Retina scaling and recording cancellation. [ScreenCaptureKit documentation](https://developer.apple.com/documentation/screencapturekit) |
| `window`, `a11y`, `input` | Use macOS window metadata and Accessibility APIs for supported inspection and window actions. Add Core Graphics input for explicitly approved keyboard and pointer operations. Preserve confirmations and report denied permissions clearly. Test secure fields, multiple monitors, focus changes and actions the OS does not expose. [Apple Accessibility trust API](https://developer.apple.com/documentation/applicationservices/1459186-axisprocesstrustedwithoptions) |
| `media` | Specify supported playback controls per player, starting with one tested integration. Qualify any macOS Automation prompts and handle denial. Keep per-app mixer and stream routing unavailable until a supported implementation exists. |
| `connectivity`, `presence` | Start connectivity with Wi-Fi status via CoreWLAN and Bluetooth capabilities that can be verified with CoreBluetooth. Evaluate privileged/system-wide controls separately. Replace the Linux `ip neigh` probe in presence and verify other configured probe commands on macOS. [Core WLAN documentation](https://developer.apple.com/documentation/corewlan) |
| `home`, `mqtt` | Prefer VYN_DATA_DIR for persistent state where applicable and test migration from explicit or historical paths. Validate Home Assistant and MQTT connections and restored device configuration. |
| `indexer`, `library` | Verify document paths, PDF extraction when the external tool is absent, vector-db/database dependencies and permission failures. Decide whether Mac PDF extraction needs a bundled dependency or native provider. |
| `sync`, `sync-client`, `cloud-sync` | Verify SQLite and persistent paths, then run a two-device cycle with conflict/reconnect, including a Linux peer. Check real cloud endpoints and local-network access where relevant. |
| `email`, `github`, `rss`, `search`, `uptime`, `telegram-bot` | Qualify the existing packages with live or controlled service credentials and dependencies. Exercise failures for missing credentials, endpoint outages and malformed service responses. |
| `telegram` | Replace Linux-specific ownership detection in legacy session migration with a portable effective-UID check. Verify private modes, existing session reuse and reconnect. |
| `phone` | Keep as an unpublished lab plugin. Check the macOS SSH controller separately. The Linux-specific runtime setup belongs to the remote target; Android pairing through Desktop is a separate feature. |

## Release checks

1. Build and test packages on native Apple Silicon and Intel. Verify Mach-O
   architecture, linked libraries and the deployment target. Confirm whether
   the current macOS 13 target holds on real hardware.
2. On a clean signed Desktop installation, launch from Finder with no
   developer tools on PATH. Install from Store, call the actions, update,
   roll back and restart. Test native permissions when granted, denied and
   revoked, including after updating the signed app. Check client and host
   roles separately.
3. Add packages to the [architecture-specific release channels](MACOS_PLUGIN_PREVIEW.md)
   after their required dependency and runtime checks. Keep unverified
   actions visibly unavailable in the relevant provider status or UI.

## State on 2026-12-25

All 50 plugins compile for `aarch64-apple-darwin` with warnings as errors, tests
included. This was checked from Linux; nothing was linked or run on a Mac, so every
acceptance step above is still open. Mac builds are not published in the store.

- `indexer` reads PDFs with PDFKit when `pdftotext` is missing.
- `stt`, `speech` and `telegram-bot` need `ffmpeg` for voice notes. Desktop adds the
  Homebrew folders to `PATH`, so `brew install ffmpeg` is enough under Finder launch.
- `telegram` keeps voice notes in the user's temporary folder.
