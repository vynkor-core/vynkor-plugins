# calendar plugin

Event CRUD plus reminders as a thin schema layer over the
[`database`](../database/) plugin. Every event is one JSON document stored
under `event:<id>` in this plugin's own private `database` namespace; ids
come from an atomic counter (`db_incr` on `meta:next_id`). No local state —
restart-safe by construction.

Callers of the `event_*` actions need no permissions of their own. The
plugin itself holds `PERMISSION_STORAGE` (the kernel's T-19 anti-laundering
check requires the caller of a gated action to hold its permission — the
gated party here is `calendar` calling `db_*`), `PERMISSION_EVENT_PUBLISH`
(`changed`/`due` events), and `PERMISSION_NOTIFY` (best-effort reminder
delivery through the [`notify`](../notify/) plugin's gated `notify_send`).

## Actions

| Action | Params | Result |
|---|---|---|
| `event_create` | `{title, description?, location?, reminders_ms?, start_ms, end_ms?, all_day?, remind_before_ms?, tags?[], rrule?}` | `{id, event}` |
| `event_get` | `{id}` | `{found, event?}` |
| `event_list` | `{from_ms?, to_ms?, tag?, limit?, offset?}` | `{events: [...], total}` |
| `event_update` | `{id, title?, description?, location?, reminders_ms?, start_ms?, end_ms?, all_day?, remind_before_ms?, tags?, rrule?}` | `{updated, event}` |
| `event_delete` | `{id}` | `{deleted}` |
| `event_upcoming` | `{limit?, horizon_days?, tag?}` | `{events: [...]}` |
| `calendar_ics_import` | `{ics_base64}` | `{imported, updated, parsed, window_days, event_ids}` |
| `calendar_ics_export` | `{}` | `{ics_base64}` |
| `calendar_status` | `{}` | `{ok, version}` — health check for `vyn status` |

## Google Calendar

The optional Google tools read and write the selected calendar live through
Google Calendar API v3. They use Google event IDs, including IDs for
individual occurrences in a recurring series. Google events stay in Google
Calendar. The local `event_*` actions and local reminder scanner continue
to use the local database.

| Action | What it does |
|---|---|
| `google_calendar_status` | Report enabled mode and the default calendar |
| `google_calendar_list` | List calendar IDs, names, time zones and access roles |
| `google_event_list` | Find events overlapping a requested range with optional text search, paging and recurring occurrences |
| `google_event_get` | Read an event and its current ETag |
| `google_calendar_free_busy` | Find common free slots across up to 10 calendars in a window of up to 31 days |
| `google_event_create` | Create an event with confirmation |
| `google_event_update` | Edit or move an event with confirmation and a matching ETag |
| `google_event_delete` | Delete an event with confirmation and a matching ETag |

### Connect the account

1. Enable **Google Calendar API** in a Google Cloud project, set up the
   OAuth consent screen, and download the OAuth client JSON for a
   **Desktop app**. Add the Google account as a test user if the project
   is in testing mode.
2. With the credentials and data directory of your `secrets` plugin
   configured for `secrets-provision`, run this from the repository and
   approve the account in your browser. Add `--write` to request permission
   to edit events. The setup command puts the credentials in the calendar
   vault via stdin.

   ```sh
   python3 scripts/calendar-google-connect.py --client-json /path/to/google-client.json
   ```

3. Enable the integration in the `calendar` drop-in with
   `CALENDAR_PLUGIN_GOOGLE_ENABLED=1`. Use
   `CALENDAR_PLUGIN_GOOGLE_WRITE=1` only if write access was granted.
   `CALENDAR_PLUGIN_GOOGLE_DEFAULT_CALENDAR` defaults to `primary`.
   If the network plugin uses a host allowlist, include
   `www.googleapis.com` and `oauth2.googleapis.com`.
   Restart `secrets` after provisioning and restart `calendar` after
   editing its drop-in.
4. Append `google_calendar_list,google_event_list,google_event_get,google_calendar_free_busy`
   to the agent's existing `AGENT_PLUGIN_ALLOWED_ACTIONS`. For editing,
   also append `google_event_create,google_event_update,google_event_delete`.
   Restart `agent` to apply the drop-in. Google event details returned
   by these tools can appear in the agent's conversation and model context.
   For availability alone, allow only `google_calendar_free_busy`.

For example, ask the agent to find a 45-minute window tomorrow from
09:00 to 18:00 in Asia/Tashkent. The equivalent action is
`google_calendar_free_busy` with the following parameters:

```json
{
  "range": {
    "from": "2026-12-23T09:00:00+05:00",
    "to": "2026-12-23T18:00:00+05:00"
  },
  "min_minutes": 45
}
```

Pass `calendar_ids` to intersect availability across calendars. A
permission or lookup error for any selected calendar fails the action
instead of treating it as free. Return times are UTC. Use a timestamp
with an explicit offset for timed events and an exclusive end date for
all-day events. Read the event again if Google rejects an outdated ETag.

See [Google Desktop OAuth](https://developers.google.com/identity/protocols/oauth2/native-app),
[FreeBusy](https://developers.google.com/workspace/calendar/api/v3/reference/freebusy/query)
and [conditional Calendar writes](https://developers.google.com/workspace/calendar/api/guides/version-resources).

## Local event format

An event document:

```json
{
  "id": "1",
  "title": "Dentist",
  "description": "checkup",
  "start_ms": 1755700000000,
  "end_ms": 1755703600000,
  "all_day": false,
  "remind_before_ms": 900000,
  "reminder_fired": false,
  "tags": ["health"],
  "created_at_ms": 1755600000000,
  "updated_at_ms": 1755600000000
}
```

```json
// event_create — title required non-empty; start_ms positive unix-ms (UTC);
// end_ms >= start_ms when present
{ "title": "Dentist", "start_ms": 1755700000000, "end_ms": 1755703600000,
  "remind_before_ms": 900000, "tags": ["health"] }
→ { "id": "1", "event": { ... } }

// event_list — sorted by start_ms ascending (numeric-id tie-break);
// from_ms/to_ms filter inclusively on start_ms; total counts after
// filtering, before pagination
{ "from_ms": 1755700000000, "to_ms": 1755786400000, "limit": 50 }
→ { "events": [ ... ], "total": 1 }

// event_list — recurring events (rrule) are expanded into their occurrences
// inside the window (default now-1d..now+90d), ids "<id>#<start_ms>"

// event_upcoming — next events from now, soonest first, recurring ones
// expanded; limit 1..100 (default 10), horizon_days 1..366 (default 30)
{ "limit": 5 }
→ { "events": [ ... ] }

// event_update — partial patch; changing start_ms/end_ms/remind_before_ms/
// rrule resets the reminder so the new schedule reminds again;
// "rrule": null makes the event one-shot again
{ "id": "1", "start_ms": 1755703600000 }
→ { "updated": true, "event": { ... } }

// event_delete — idempotent
{ "id": "1" }
→ { "deleted": true }
```

Reading a missing event is `{"found": false}`, deleting a missing one is
`{"deleted": false}` — neither is an error. Updating a missing event IS an
error (`ACTION_ERROR`, "event not found").

## ICS import / export (v0.2)

`calendar_ics_import {ics_base64}` decodes and parses a VCALENDAR payload
and upserts VEVENTs keyed by their `UID` (stored as `ics_uid`) — re-importing
the same calendar updates in place instead of duplicating. An event is taken
when it has an occurrence inside `[now - 1d, now + 90d]`. A recurring event is
stored once with its rule, cancelled dates and time zone, so it keeps repeating
past the window; an occurrence moved to another time becomes an event of its
own. VALARM relative triggers (`TRIGGER:-PT15M`) become `remind_before_ms`;
LOCATION maps to the location field, up to 512 characters. `TZID` may be an
IANA name or a Windows name as Outlook writes it; a time without a zone, or
with an unknown one, is the computer's local time. Payload cap ~6 MiB,
hard cap 500 documents per import.

`calendar_ics_export {}` returns every stored event as one base64-encoded
VCALENDAR (UTC times; all-day events use `VALUE=DATE`; reminders emit a
DISPLAY VALARM). Round-trips through the importer.

## Reminder model

- **Opt-in:** only events with a lead in `reminders_ms` or `remind_before_ms` participate
  (`0` = fire exactly at `start_ms`; cap 10 years).
- **Scan loop:** every `CALENDAR_PLUGIN_SCAN_SECS` (default 30; `0`
  disables scanning entirely). The first tick fires immediately, doubling as
  the startup catch-up.
- **At-most-once:** a due reminder is marked `reminder_fired` BEFORE the
  notification goes out. A crash between mark and publish loses one
  notification; the reverse order would re-fire forever.
- **Late firing:** reminders that came due while the plugin was down fire
  once on the next scan with `late: true`. With
  `CALENDAR_PLUGIN_MAX_LATE_MS` set, reminders later than that past their
  start are marked handled quietly (no `due` event, no notification).
- **Recurring events:** one reminder per lead per occurrence, tracked in `handled` and the legacy
  `last_reminded_ms`. After downtime only the most recent missed occurrence
  reminds; occurrences already past when the series is created or
  rescheduled never do.
- **No overlap, no stale writes:** scans run one after another, and each
  reminder re-reads its event before marking it, so a scan never overwrites
  a concurrent `event_update` or brings back a deleted event.
- **Reschedule resets:** updating `start_ms`/`end_ms`/`remind_before_ms`/
  `rrule` clears `reminder_fired` — the new schedule deserves a new notification.

## Events

Every mutation publishes a best-effort `plugin.calendar.changed` event:

```json
{"op": "created", "id": "1"}
```

Every fired reminder publishes `plugin.calendar.due`:

```json
{"event_id": "1", "title": "Dentist", "start_ms": 1755700000000,
 "remind_at_ms": 1755699100000, "late": false, "recurring": false}
```

For a recurring event `start_ms` is the occurrence's start.

## notify integration

With `CALENDAR_PLUGIN_NOTIFY=true` (default), each fired reminder also calls
the `notify` plugin's `notify_send` with `{"title": "Calendar", "message":
"<title> starts ..."}`. Best-effort: a failed delivery is logged and never
fails the scan or any action response. The `notify` plugin must be
registered and running for this path; without it the `due` events still
publish.

## Concurrency architecture

Served by the shared `vynkor-plugin-runtime` (`plugins/_shared`): its loop
owns the `VynkorClient` and is the single reader of the connection, answers
pings, runs every action in its own task and routes our `database` /
`notify_send` calls back by `action_id`. The reminder scan is one background
task running scans back to back on the `CALENDAR_PLUGIN_SCAN_SECS` interval,
so a slow scan delays the next one instead of overlapping it.

## Validation limits

| Field | Cap |
|---|---|
| `title` | 512 bytes, non-empty |
| `description` | 4096 bytes |
| `tags` | ≤32 unique, each ≤64 bytes; trimmed, empties dropped, deduped preserving order |
| `limit` | 1..=500, default 100 |
| `remind_before_ms` | 0..=315,360,000,000 (10 years) |

Listing loads all event docs into memory (`db_keys` prefix scan +
`db_batch_get`) and filters/sorts in-process — comfortable at personal scale;
see `ROADMAP.md`.

## Testing

`cargo test` — unit tests cover request parsing/validation and the pure
reminder-selection logic (including the saturating overflow guard); e2e
tests drive the real serve loop against a fake kernel over
`UnixStream::pair` (registration handshake, in-memory KV answering `db_*`
calls, a `notify_send` recorder, event recording), including a live-scan
test (`SCAN_SECS=1`) verifying at-most-once firing, notification delivery
and the fired-flag reset on reschedule. No live kernel needed.

## Status

v0.2. Depends on the `database` plugin being registered and running;
`notify` is needed only when `CALENDAR_PLUGIN_NOTIFY=true`.

## Local events and subscriptions (0.3.2)

Set `location` (up to 512 characters) to round-trip ICS LOCATION separately
from DESCRIPTION. Set `reminders_ms` to e.g. `[86400000, 900000, 0]` for a day
before, 15 minutes before and at the start. An empty array clears these leads.
The old `remind_before_ms` shares the limit of five distinct times.

- `calendar_subscribe {"url":"webcal://example.org/team.ics","name":"Team"}`
  returns an ID. Use public links only. Webcal uses HTTPS through network.
- `calendar_subscriptions {}` lists IDs and names.
- `calendar_refresh {}` returns the refreshed count and failed IDs.
  Refresh runs at startup and every `CALENDAR_PLUGIN_SUBSCRIPTION_HOURS`
  hours (default 12). Each successful snapshot replaces the previous one.
- `calendar_unsubscribe {"id":"1"}` removes that feed.

Each link allows 5 MiB and 5000 VEVENTs. Lists and upcoming events show
the name in `source`. Treat remote text as data. Snapshots retain RRULE and
EXDATE, using the same UTC interpretation as import. Subscribed events are
read-only and excluded from personal reminders and export.
