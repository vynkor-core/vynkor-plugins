# macOS plugin preview

See the [macOS plugin porting plan](MACOS_PLUGIN_PORTING.md) for the full
inventory, implementation order and acceptance checks.

The manual **macOS plugin preview** workflow builds two separate artifacts.
Each artifact contains its own `registry.json` and `dist/` tree. The
Linux registry and version paths stay unchanged.

| Area | Preview candidates | Checks still required |
| --- | --- | --- |
| Local AI and chats | secrets, database, network, ai, vector-db, agent, chats | Install the base set, configure an AI provider, send a chat, restart, check the history and update a plugin. |
| Tasks and reminders | scheduler, tasks, notify | Create and move a reminder, quit and reopen before it fires, check both notification permission and inbox. Test completion before the deadline. |
| First desktop providers | clipboard, launcher, filesystem | Use Desktop launched from Finder. Copy multiline text from TextEdit, launch an app by bundle ID, then move an allowlisted file to Trash and restore it from Finder. |
| Voice and desktop tools | system, metrics, sound, mic, hotkey, window, a11y, capture, input, connectivity, presence, media, browser | The "macOS" section of each README lists the limits. Grant, refuse and revoke each permission from Desktop, then call the actions. |
| Reflex | reflex | Apple Silicon only. Download the model from Settings, turn it on, say "make it louder", kill the plugin and check that `llama-server` is gone within a second or two. |
| The rest of the store | Every other plugin, except `speech`, `stt`, `tts` and `daemon` | They compile for Apple Silicon and have no Mac code of their own. Call one action of each before signing. |

## Release layout

The release workflow produces unsigned candidates. After testing the
extracted binaries on each architecture, use the existing `sign-release.py`
maintainer procedure independently for each architecture. Compare each
candidate against the live registry for that same target. First-time
channels start with an empty live registry. Keep revocations consistent
across active release channels.

| Target | Registry and archive prefix |
| --- | --- |
| Apple Silicon | `macos/aarch64/registry.json` with `macos/aarch64/dist/` |
| Intel | `macos/x86_64/registry.json` with `macos/x86_64/dist/` |
| Current Linux release | `registry.json` with `dist/` |

Publish artifacts in the target prefix first and update that prefix's
registry last. Archive URLs stay relative to each registry. The workflow
neither signs nor publishes anything. For each architecture, download its
artifact and run, always with `--target` (without it the scripts write the
Linux store):

```sh
scripts/sign-and-publish.sh --dir <artifact dir> --target macos/aarch64 --dry-run
scripts/sign-and-publish.sh --dir <artifact dir> --target macos/aarch64
```

## Scope

The archive check confirms the native Mac architecture and executable
format before installation. It complements the existing archive signature
and digest verification. Device-specific hardware behavior still needs
validation on a real Mac. The notification provider targets the current
desktop session. It does not mirror host reminders to a separate Mac
client.
