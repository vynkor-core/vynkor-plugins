# notify plugin roadmap

> Audit 2026-09-27. Cross-plugin priorities live in root `PLANS.md`; this
> file holds the plugin-level backlog. **STAT-01** (rename a bare `status`
> action to `<slug>_status`) applies wherever this plugin declares `status`.

## Shipped

- Persistent focus mode through `notify_dnd` with automatic expiry.
- `notify_feed` (0.1.4): connected phones and computers read new entries and show
  them as their own notifications.

## Next

- **Move speech playback to `sound`** — `speak: true` still resolves its own
  player; it should call `sound_play` so `sound` stays the single owner of
  the speakers (see `plugins/sound/ROADMAP.md`).
- **Actions/buttons** — `notify-send --action` → a
  `plugin.notify.action {id, action}` event for automations.
- **Inbox digest** — `notify_list {since_ms}` summary for the morning
  briefing.
