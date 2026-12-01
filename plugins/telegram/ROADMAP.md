# telegram plugin roadmap

> Audit 2026-09-27. Cross-plugin priorities live in root `PLANS.md`; this
> file holds the plugin-level backlog. **STAT-01** (rename a bare `status`
> action to `<slug>_status`) applies wherever this plugin declares `status`.

The original P0 plan is in `PLANS.md` (historical).

## Done

- **Vault-first api_hash** (0.1.2): `secret_get TELEGRAM_PLUGIN_API_HASH_<ID>` after registration, env fallback; watchdog pongs while accounts connect.
- **Safer session default** (0.1.1): `$VYN_DATA_DIR/telegram` / XDG default, 0700 dir, 0600 files, `~` expansion, open dirs refused, one-time copy from `/tmp`.

## Next

- **Bot client** (`telegram-bot`, root `ROADMAP.md` Planned) is a separate
  plugin: two-way chat with `agent` through the Bot API, not this
  user-account client.
