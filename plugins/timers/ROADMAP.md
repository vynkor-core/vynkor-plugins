# Scope

- The process needs a running host. Waking suspended hardware requires platform-specific power management. A running process uses monotonic sleeps, so suspend or manual clock changes can delay delivery until the next wakeup.
- Events and notifications are best effort after the database write. Reliable replay would require delivery acknowledgements and deduplication.
- The schedule fits one database value for atomic updates. Large shared schedules and custom recurrence rules belong in scheduler or calendar.
