# tasks plugin

To-do list as a thin schema over [`database`](../database/): every task is a
`task:<id>` JSON document in this plugin's own namespace, ids come from an
atomic counter. Callers need no storage permission — `tasks` holds it (T-19).

## Actions

| Action | Params | Result |
|---|---|---|
| `task_create` | `{title, notes?, list?, due_ms?, remind_before_ms?, tags?}` | `{id, task}` |
| `task_get` | `{id}` | `{found, task?}` |
| `task_list` | `{query?, list?, status?, tag?, limit?, offset?}` | `{tasks, total}` |
| `task_update` | `{id, title?, notes?, list?, due_ms?, remind_before_ms?, tags?, done?}` | `{updated, task}` |
| `task_done` | `{id, done?}` | `{done, task}` — `done: false` reopens |
| `task_delete` | `{id}` | `{deleted}` |
| `tasks_status` | — | `{version, uptime_ms, engine_ready, …}` |

`task_list`:

- `status` — `done`, `all`, or anything else (e.g. `pending`) for open tasks;
  omitted = all.
- `list` — exact list name (tasks default to the list `default`).
- `tag` — exact tag; `query` — case-insensitive substring over title + notes.
- Sorted by `updated_at_ms` descending; `limit` 1..500 (default 100).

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

`plugin.tasks.changed` `{op: created|updated|completed|reopened|deleted, id}`,
published best-effort after the response.
The reminder scanner publishes `plugin.tasks.due` with `id`, `title`, `due_ms`
and `notification` (`delivered`, `inbox`, or `failed`). Run the tasks
plugin continuously for reminders. Delivery uses the host's notify plugin.

## Config

| Env | Default | Meaning |
|---|---|---|
| `TASKS_PLUGIN_DB_TIMEOUT_MS` | `5000` | Database and notification IPC timeout |
| `TASKS_PLUGIN_REMINDER_SCAN_SECS` | `15` | Reminder scan interval (0 disables reminders) |

## Permissions

`PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH`, `PERMISSION_NOTIFY`.

## Testing

`cargo test --manifest-path plugins/tasks/Cargo.toml` — fake-kernel e2e over
`UnixStream::pair` (CRUD, status filters, `task_done`, limit validation) and
a manifest check that every declared action has a spec.
