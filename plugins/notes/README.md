# notes plugin

Note CRUD as a thin schema layer over the [`database`](../database/) plugin.
Every note is one JSON document stored under `note:<id>` in this plugin's own
private `database` namespace; ids come from an atomic counter (`db_incr` on
`meta:next_id`). No local state — restart-safe by construction.

Callers need **no storage permission**: `notes` is the plugin holding
`PERMISSION_STORAGE`. The kernel's T-19 anti-laundering check requires the
caller of a gated action to hold its permission, so the storage permission
lives here — and the `note_*` actions carry no per-action permission of their
own. Agents and clients get structured CRUD without raw storage access.

## Actions

| Action | Params | Result |
|---|---|---|
| `note_create` | `{title?, body?, tags?[], pinned?}` | `{id, note}` |
| `note_get` | `{id}` | `{found, note?}` |
| `note_list` | `{tag?, query?, archived?, trashed?, limit?, offset?}` | `{notes: [...], total}` |
| `note_update` | `{id, title?, body?, tags?, pinned?, archived?}` | `{updated, note}` |
| `note_append` | `{id or title, text, checklist?}` | `{id, note}` |
| `note_check` | `{id or title, item, done?}` | `{updated, note}` |
| `note_restore` | `{id}` | `{restored}` |
| `note_export` | `{limit?, offset?}` | `[{filename, markdown}]` |
| `note_delete` | `{id}` | `{deleted}` |
| `note_tags` | `{}` | `{tags: [{tag, count}]}` |
| `notes_status` | `{}` | `{ok, version}` — health check for `vyn status` |

At least one of `title`/`body` must be non-empty on create; an update may not
leave both empty. A note document:

```json
{
  "id": "1",
  "title": "Shopping",
  "body": "milk, eggs",
  "tags": ["errands"],
  "pinned": false,
  "archived": false,
  "created_at_ms": 1755700000000,
  "updated_at_ms": 1755700000000
}
```

```json
// note_create
{ "title": "Shopping", "body": "milk, eggs", "tags": [" errands "] }
→ { "id": "1", "note": { ... } }

// note_list — pinned first, then newest (updated_at_ms desc, numeric-id desc
// tie-break); archived notes only with "archived": true; query is a
// case-insensitive substring of title or body (≤256 bytes); total counts
// after filtering, before pagination
{ "tag": "errands", "query": "milk", "limit": 50, "offset": 0 }
→ { "notes": [ ... ], "total": 1 }

// note_update — archive (hide from the default list) or pin
{ "id": "1", "archived": true }

// note_tags — every tag with its note count, most used first
{}
→ { "tags": [ { "tag": "errands", "count": 3 }, { "tag": "work", "count": 1 } ] }

// note_update — partial patch; absent fields survive
{ "id": "1", "body": "milk, eggs, bread" }
→ { "updated": true, "note": { ... } }

// note_delete — idempotent
{ "id": "1" }
→ { "deleted": true }
```

Reading a missing note is `{"found": false}`, deleting a missing one is
`{"deleted": false}` — neither is an error. Updating a missing note IS an
error (`ACTION_ERROR`, "note not found").

## Lists and checkboxes

Give exactly one id or exact case-insensitive title. Titles include archived
notes. Duplicate titles require an id. Only append creates a missing title.
Append starts a new line and checks the final body size before saving.

- `note_append {"title":"Shopping","text":"milk\neggs","checklist":true}`
  adds each nonblank line as an unchecked item such as `- [ ] milk`.
- `note_check {"title":"shopping","item":"MIL"}` changes it to `- [x] milk`.
  Set `done:false` to uncheck. Matching uses a case-insensitive substring of
  the item text. Multiple matches are listed in the error and nothing changes.

## Trash and Markdown export

Delete moves a note to trash. Only `note_list {"trashed":true}` shows trash,
including previously archived notes. Restore preserves the id, archive and
pin flags and clears the database expiry. It returns `restored:false` for a
missing, expired or live id. The database expires trash after 30 days and
sweeps expired records on access. Schema version 1 treats old notes as live.

Export returns active and archived notes in ascending numeric id order.
Each filename begins with the unique id and contains up to 48 sanitized
title characters and a .md extension. Each document includes YAML front
matter with quoted tags, an optional title heading and the original body.
Use smaller pages for large notes. No files are written.

## Change events

Every mutation publishes a best-effort `plugin.notes.changed` event to the
kernel event bus, sent AFTER the action response (the same contract as
`database`'s change events):

```json
{"op": "created", "id": "1"}
```

`op` is `created` | `updated` | `deleted` | `restored`; deletes publish only when a note
was actually removed. Reads publish nothing.

## Validation limits

| Field | Cap |
|---|---|
| `title` | 512 bytes |
| `body` | 256 KiB — deliberate headroom under `database`'s default 1 MiB value cap, so oversized bodies are rejected here with a clear message |
| `tags` | ≤32 unique, each ≤64 bytes; trimmed, empties dropped, deduped preserving order |
| `limit` | 1..=500, default 100 |

Listing loads all note docs into memory (`db_keys` prefix scan +
`db_batch_get`) and filters/sorts in-process — comfortable at personal scale
(thousands of notes); see `ROADMAP.md` for the scale ceiling.

## Concurrency architecture

Served by the shared `vynkor-plugin-runtime` (`plugins/_shared`): its loop
owns the `VynkorClient` and is the single reader of the connection, answers
pings, runs every action in its own task and routes our `database` calls
back by `action_id`. Writes serialize within the plugin process, including title
lookup and creation, so concurrent appends retain both entries. Reads and
kernel pings can proceed during writes.

## Config

Config is read from the environment (the kernel's plugin supervisor
translates the `config.yaml` `env:` entry into these before spawning the
plugin). Copy `config.example.yaml` for the documented defaults.

| Env var | Default | Meaning |
|---|---|---|
| `NOTES_PLUGIN_DB_TIMEOUT_MS` | `5000` | timeout for each `database` IPC call |

## Testing

`cargo test` — unit tests cover request parsing/validation; end-to-end tests
drive the real serve loop against a fake kernel over `UnixStream::pair`
(registration handshake, an in-memory KV answering the `db_*` calls, event
recording). No live kernel or `database` binary needed.

## Status

v0.2.4. Depends on the `database` plugin being registered and running. The
manifest declares `PERMISSION_STORAGE` + `PERMISSION_EVENT_PUBLISH`.
