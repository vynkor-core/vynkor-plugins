# tasks plugin

To-do list as a thin schema over [`database`](../database/): every task is a
`task:<id>` JSON document in this plugin's own namespace, ids come from an
atomic counter. Callers need no storage permission — `tasks` holds it (T-19).

## Actions

| Action | Params | Result |
|---|---|---|
| `task_create` | `{title, notes?, list?, priority?, due_ms?, repeat?, remind_before_ms?, tags?}` | `{id, task}` |
| `task_get` | `{id}` | `{found, task?}` |
| `task_list` | `{query?, list?, status?, tag?, priority?, due_before_ms?, due_after_ms?, overdue?, trashed?, limit?, offset?}` | `{tasks, total}` |
| `task_update` | `{id, title?, notes?, list?, priority?, due_ms?, repeat?, remind_before_ms?, tags?, done?}` | `{updated, task}` |
| `task_done` | `{id, done?}` | `{done, task}` — `done: false` reopens |
| `task_delete` | `{id}` | `{deleted}` |
| `task_restore` | `{id}` | `{restored, task?}` |
| `tasks_status` | — | `{version, uptime_ms, engine_ready, …}` |

`task_list`:

- `status` accepts `pending`, `done`, or `all` (default).
- `priority` matches `low`, `normal` (the default for new and legacy tasks), or `high`.
- `due_after_ms` and `due_before_ms` are exclusive Unix millisecond bounds.
  Either excludes undated tasks. `overdue: true` selects open tasks due strictly
  before now. False excludes those tasks. Filters combine before pagination.
- `trashed: true` lists only deleted tasks. Deletion hides the task from
  normal reads, edits and reminders. Use `task_restore` with its original id
  within 30 days. Missing, expired or active ids return `restored: false`.
  Database expiry purges the record on the next access after 30 days.
  Restoring clears expiry and resumes any pending reminder.
- `list` — exact list name (tasks default to the list `default`).
- `tag` — exact tag; `query` — case-insensitive substring over title + notes.
- Sorted by `updated_at_ms` descending; `limit` 1..500 (default 100).

## Repeating tasks

Set `"repeat": {"every": "week", "interval": 2}` to repeat every two weeks.
Use day, week, month or year and an integer interval from 1 through 99.
A deadline is required. Set `repeat: null` to stop repeating before or while
clearing the deadline.

Both `task_done` and `task_update` with `done: true` return
`completed_occurrence: true` for repeats. The same task stays open with its
reminder rearmed for the first scheduled date after both now and the current
deadline. Missed occurrences are skipped. Changing the deadline or rule
starts a new schedule.

Local time is preserved. January 31 clamps to February 28 or 29 and returns
to March 31. A missing clock time moves forward by minutes until valid for
that occurrence only. An ambiguous time uses the earlier instant.

## Validation

- `title` required, ≤ 512 bytes; `notes` ≤ 4096; `list` ≤ 64.
- `tags` ≤ 32, each ≤ 64 bytes.
- Set `remind_before_ms` only with a deadline. Use `0` at the deadline. A
  deadline without a reminder stays informational. `task_update` accepts
  `remind_before_ms: null` to disable the reminder and `due_ms: null` to clear
  the deadline and reminder together.
- Moving the deadline rearms the reminder. Completing or deleting the task
  suppresses pending delivery. One attempt is recorded before dispatch, so a
  restart will not repeat it. If delivery fails, inspect `reminder_error`.
  A process crash between recording and sending can lose the notification.

## Events

`plugin.tasks.changed` `{op: created|updated|completed|reopened|deleted|restored, id}`,
published best-effort after the response.
The reminder scanner publishes `plugin.tasks.due` with `id`, `title`, `due_ms`
and `notification` (`delivered`, `inbox`, or `failed`). Run the tasks
plugin continuously for reminders. Delivery uses the host's notify plugin.

## Config

| Env | Default | Meaning |
|---|---|---|
| `TASKS_PLUGIN_TIMEZONE` | system | IANA time zone for repeats, e.g. `Europe/Berlin` |
| `TASKS_PLUGIN_DB_TIMEOUT_MS` | `5000` | Database and notification IPC timeout |
| `TASKS_PLUGIN_REMINDER_SCAN_SECS` | `15` | Reminder scan interval (0 disables reminders) |

## Permissions

`PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH`, `PERMISSION_NOTIFY`.

## Testing

`cargo test --manifest-path plugins/tasks/Cargo.toml` — fake-kernel e2e over
`UnixStream::pair` (CRUD, status filters, `task_done`, limit validation) and
a manifest check that every declared action has a spec.
