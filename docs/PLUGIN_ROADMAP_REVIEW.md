# Plugin roadmap review — 2026-12-22

Baseline 52db298. The index covers 43 plugin roadmaps. Section headings
indicate where to look for work. They are not proof of missing features.

## Implemented in this branch

| Plugin | Change | Deployment notes |
| --- | --- | --- |
| agent | Session-scoped IDs for repeated facts and unique recalled text | Old rows are retained. Paraphrases stay distinct. |
| scheduler | UTF-8 safe 256-byte error limit | Verify long dispatch errors in schedule details. |
| metrics | Optional time buckets | Queries still read all retained samples before grouping. |
| rss | Batch read/unread with bounded database reads | Writes are sequential. Retry the same state after a partial failure. |
| weather | Units, summaries and timezone encoding | Check live forecasts for the configured home location. |
| uptime | Windowed success rate and latency percentiles | Retention and sampling frequency affect results. |

## Remaining checks

- [Telegram plan](../plugins/telegram/PLANS.md) — handlers and listener exist. Fake-kernel and manual QA remain unverified. Original scope exclusions conflict with later media and editing features.
- [SDK disconnect report](AGENT_TOKEN_BACKLOG_2026-10-27.md) — the current concurrent loop propagates disconnect errors. Live supervisor recovery remains unverified.
- Speech inference needs the Sherpa runtime. Local socket tests need a host that permits socket operations.

## Roadmap index

- [agent](../plugins/agent/ROADMAP.md) — Planned, Audit 2026-09-27 — next
- [ai](../plugins/ai/ROADMAP.md) — Near-term (buildable now, no kernel changes), Requires kernel/protocol changes
- [automations](../plugins/automations/ROADMAP.md) — Next
- [browser](../plugins/browser/ROADMAP.md) — Open
- [calendar](../plugins/calendar/ROADMAP.md) — Near-term ideas
- [capture](../plugins/capture/ROADMAP.md) — Next
- [clipboard](../plugins/clipboard/ROADMAP.md) — Later (unscheduled)
- [cloud-sync](../plugins/cloud-sync/ROADMAP.md) — Open
- [connectivity](../plugins/connectivity/ROADMAP.md) — Open
- [contacts](../plugins/contacts/ROADMAP.md) — Next
- [daemon](../plugins/daemon/ROADMAP.md) — Open options
- [database](../plugins/database/ROADMAP.md) — Near-term follow-ups
- [email](../plugins/email/ROADMAP.md) — Next — inbound
- [filesystem](../plugins/filesystem/ROADMAP.md) — Near-term ideas, Future (unscheduled)
- [github](../plugins/github/ROADMAP.md) — Next
- [hotkey](../plugins/hotkey/ROADMAP.md) — Next
- [input](../plugins/input/ROADMAP.md) — Open
- [launcher](../plugins/launcher/ROADMAP.md) — Next, Audit 2026-09-27
- [library](../plugins/library/ROADMAP.md) — Next
- [media](../plugins/media/ROADMAP.md) — Unreleased — per-app streams (19 actions), branch feat/media-streams
- [metrics](../plugins/metrics/ROADMAP.md) — Next
- [mic](../plugins/mic/ROADMAP.md) — Open options
- [mqtt](../plugins/mqtt/ROADMAP.md) — Next
- [network](../plugins/network/ROADMAP.md) — Near-term (buildable now, no kernel changes), Requires kernel/protocol changes (see KERNEL_PROTOCOL_TODO.md, gitignored)
- [notes](../plugins/notes/ROADMAP.md) — Near-term ideas
- [notify](../plugins/notify/ROADMAP.md) — Next
- [phone](../plugins/phone/ROADMAP.md) — Next (each its own version, spec §Layer 3/4)
- [rss](../plugins/rss/ROADMAP.md) — Next
- [scheduler](../plugins/scheduler/ROADMAP.md) — Open options
- [search](../plugins/search/ROADMAP.md) — Near-term (buildable now, no kernel changes)
- [secrets](../plugins/secrets/ROADMAP.md) — Near-term (buildable now, no kernel changes), Requires kernel/protocol changes
- [sound](../plugins/sound/ROADMAP.md) — Next, Later (unscheduled)
- [speech](../plugins/speech/ROADMAP.md) — Next (EXI-03, audit 2026-09-27)
- [stt](../plugins/stt/ROADMAP.md) — Known bugs (live-kernel audit 2026-08-22)
- [system](../plugins/system/ROADMAP.md) — Implementation history
- [tasks](../plugins/tasks/ROADMAP.md) — Next
- [telegram](../plugins/telegram/ROADMAP.md) — Implementation history
- [telegram-bot](../plugins/telegram-bot/ROADMAP.md) — Open
- [tts](../plugins/tts/ROADMAP.md) — Known bugs (live-kernel audit 2026-08-22), Near-term (buildable now, no kernel changes), Requires kernel/protocol changes
- [uptime](../plugins/uptime/ROADMAP.md) — Next
- [vector-db](../plugins/vector-db/ROADMAP.md) — v0.3 — performance
- [weather](../plugins/weather/ROADMAP.md) — Next
- [window](../plugins/window/ROADMAP.md) — Open
