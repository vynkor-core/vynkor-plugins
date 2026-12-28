# notes plugin roadmap

v0.1 scope lives in `README.md`; this file tracks what's deliberately
deferred and what comes next.

## Implemented (v0.1)

- CRUD over `database`'s KV: `note:<id>` JSON documents, atomic id counter,
  prefix-scan listing with tag filter / sort / pagination.
- Best-effort `plugin.notes.changed` events after every mutation.
- Validation caps (title/body/tags/limit) rejected loudly at parse time.
- Channel-fronted RPC proxy so the serve loop stays the single reader of the
  connection (no frame-discarding hazard). Replaced in v0.2 by the shared
  `vynkor-plugin-runtime`.

## Non-goals (v1)

- **No full-text/fuzzy search.** Tag filter, structured listing and a plain
  case-insensitive substring `query` (v0.2) only;
  semantic search belongs to the planned `vector-db`/`search` plugins, not
  to a CRUD wrapper.
- **No per-user namespaces.** Single-kernel-user model; `database` already
  isolates per caller, and `notes` has exactly one caller identity.
- **No attachments/binary payloads.** `body` is text; binaries would blow
  through the value-size caps and belong in object storage, not KV docs.

## Near-term ideas

- `note_tags` — **shipped (v0.2)**.
- Pinned/archived flags with list filtering — **shipped (v0.2)**.
- Concurrent append, Markdown checklists, 30-day trash and paged Markdown
  export shipped in v0.2.4.
- Import remains deferred until duplicate handling and metadata mapping
  have a defined contract.

## Scale ceiling

Listing, title lookup and export scan the collection in memory. Oversized
database batches split into smaller reads. Export pagination bounds the
returned page, while a secondary index would be needed to avoid full scans.
