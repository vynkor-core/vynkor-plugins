# calendar plugin roadmap

v0.1 scope lives in `README.md`; this file tracks what's deliberately
deferred and what comes next.

## Implemented (v0.1)

- Event CRUD over `database`'s KV: `event:<id>` JSON documents, atomic id
  counter, chronological listing with inclusive start-time range filter /
  tag filter / pagination.
- Opt-in reminders (`remind_before_ms`): timer scan, at-most-once firing
  (mark-before-publish), `late` flag after downtime, fired-flag reset on
  reschedule.
- `plugin.calendar.changed` + `plugin.calendar.due` events; best-effort
  `notify_send` delivery.
- Channel-fronted RPC proxy so the serve loop stays the single reader of the
  connection (timer-driven scans must not eat user requests mid-flight).
  Replaced in v0.2 by the shared `vynkor-plugin-runtime`.

## Implemented (v0.2)

- Recurrence (`rrule`, RFC 5545 RRULE via the `rrule` crate) stored on the
  event as virtual occurrences: expanded inside the requested window
  (`recur.rs`), one reminder per occurrence (`last_reminded_ms`), RRULE kept
  on ICS export, `rrule: null` clears it.
- `event_upcoming` (next N across a horizon).
- `CALENDAR_PLUGIN_MAX_LATE_MS` lateness cutoff.
- Reminder scans never overlap and re-read each event before marking it.

## Implemented (v0.3)

- Live Google Calendar queries, cross-calendar availability, Google event
  CRUD with version checks, and desktop OAuth setup.
- Background two-way sync into the local calendar and local reminders
  for Google events remain open.

## Non-goals (v1)

- **No timezone conversion helpers.** Times are UTC unix-ms only; rendering
  and tz math belong to clients (web UI / agent prompts).
- **No scheduler-plugin integration yet.** The scan loop is internal and
  self-contained. When the planned `scheduler` plugin ships, firing could
  migrate to it (one-shot schedule per reminder) — revisit then; until that
  decision, nothing here depends on it.

## Near-term ideas

- ICS import/export actions for interop — **shipped (v0.2, 2026-08-26)**.
- `upcoming` convenience action — **shipped (v0.2)** as `event_upcoming`.
- ICS import stores recurring events as expanded instances (one document
  per occurrence in the import window); storing the RRULE instead would
  keep imported series going past the window.
- Digest mode: one grouped notification per scan instead of one per reminder.

## Implemented in 0.3.2

Local locations, multiple reminder leads and read-only ICS subscriptions.
Authenticated feeds and write-back remain out of scope because they require
credential management and a conflict policy.
