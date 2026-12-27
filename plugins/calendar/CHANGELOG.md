# 0.3.2

- Added local location with ICS round-trip, persistent per-lead reminders,
  and read-only subscriptions with recurring events and EXDATE support.
- Imported and subscribed events respect `TZID`: they were read as UTC and
  showed up hours off. A recurring event keeps its local time through clock
  changes.
- Importing a recurring event keeps the whole series. Before, each occurrence
  overwrote the previous one and only the last stayed.
- Moved and cancelled occurrences no longer show at their old time.
