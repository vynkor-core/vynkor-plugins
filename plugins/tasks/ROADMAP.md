# tasks plugin roadmap

> Audit 2026-09-27. Cross-plugin priorities live in root `PLANS.md`; this
> file holds the plugin-level backlog. **STAT-01** (rename a bare `status`
> action to `<slug>_status`) applies wherever this plugin declares `status`.

## Implemented in 0.1.4

- Calendar repeats, priority and deadline filters, and 30-day trash.

- Due reminders use the stored task deadline and notify inbox. Native Android
  delivery and notification actions remain open.

## Next

- Complex recurrence rules and occurrence history remain out of scope to keep one record per task.
- **Subtasks / checklist items.**
- **Google Tasks sync** (INT-19 remainder) — after the shared OAuth crate
  (ARCH-02).
