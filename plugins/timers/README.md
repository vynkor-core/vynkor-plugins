# Timers and alarms

Use a timer for a duration and an alarm for a local clock time. All changes take effect without a confirmation round trip.

| Action | Example input | Result |
| --- | --- | --- |
| `timer_set` | `{"seconds":600,"label":"Tea"}` | Starts a countdown of 1–604800 whole seconds. |
| `alarm_set` | `{"time":"07:30","days":["mon","tue","wed","thu","fri"]}` | Repeats weekly. For a single occurrence replace days with a future local date such as `"date":"2030-04-12"`, or omit both for the next such time. |
| `timer_list` | `{}` | Returns `timers` in deadline order. |
| `timer_snooze` | `{"minutes":10}` | Rings again in 1–120 minutes, default 9. |
| `timer_stop` | `{}` | Returns the stopped id. Weekly alarms keep their schedule. |
| `timer_cancel` | `{"id":2}` or `{"all":true}` | Removes entries including repeats and returns the cancelled count. |
| `timers_status` | `{}` | Reports version, readiness and zone. |

Set and snooze return the same fields as each list entry. These are numeric `id`, `kind` (timer or alarm), `label` (optional on creation, up to 512 UTF-8 bytes), `fires_at_ms` (Unix milliseconds), `local_time` (RFC 3339), `remaining_seconds` rounded up and `ringing`. Stop and snooze require an id when several entries ring together.

## Operation

The system zone is read at startup. Set `TIMERS_PLUGIN_TIMEZONE` to an IANA name such as `Asia/Tashkent` to override it. During a DST gap the alarm uses the first valid minute after the gap. During a fold it uses only the earlier occurrence.

The required `database` plugin stores the schedule, id counter and ringing deadlines in a single private document. Changes wake the worker to recalculate its next deadline. The wall clock is read at least every 15 seconds, so entries due while the computer slept fire soon after it wakes. Entries up to five minutes late still ring. Later ones send a missed notification, then one-shots expire and weekly alarms move to their next occurrence. An already ringing entry resumes only for the remainder of its original window.

Each firing publishes `plugin.timers.fired` with the entry fields and a `missed` flag. Optional `notify` and `sound` providers work independently. Without a running `sound` plugin set and snooze still work, and their reply carries a `warning` that nothing will be heard. Ringing entries share a generated 250 ms WAV tone played once per second until stopped or `TIMERS_PLUGIN_RING_SECS` expires (positive whole seconds, default 60). A clip already playing can finish. The sound provider may replace other playback.
