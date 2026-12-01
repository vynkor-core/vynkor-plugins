# telegram plugin roadmap

> Audit 2026-09-27. Cross-plugin priorities live in root `PLANS.md`; this
> file holds the plugin-level backlog. **STAT-01** (rename a bare `status`
> action to `<slug>_status`) applies wherever this plugin declares `status`.

The original P0 plan is in `PLANS.md` (historical).

## Done

- **Safer session default** (0.1.1): `$VYN_DATA_DIR/telegram` / XDG default, 0700 dir, 0600 files, `~` expansion, open dirs refused, one-time copy from `/tmp`.

## Next

- **Vault-first credentials** — `api_hash` (and optionally the session
  itself) via `secrets`' `secret_get`; the plugin already declares
  `PERMISSION_SECRETS` but reads env only.
- **Bot client** (`telegram-bot`, root `ROADMAP.md` Planned) is a separate
  plugin: two-way chat with `agent` through the Bot API, not this
  user-account client.
