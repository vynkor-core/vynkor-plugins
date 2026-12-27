# Backup

**Archives are not encrypted.** They can contain private messages, notes and credentials. Choose a dedicated private directory on a separate, preferably encrypted disk. A snapshot on the source disk cannot protect against disk failure. Mount the disk before starting Vynkor.

| Environment | Meaning |
| --- | --- |
| BACKUP_PLUGIN_SOURCES | Required comma-separated absolute data directories, in recovery order. No default access. |
| BACKUP_PLUGIN_DIR | Required absolute directory separate from every source in both directions. Its parent must exist. The plugin creates the directory if missing. Use mode 0700 for an existing nonempty directory. |
| BACKUP_PLUGIN_KEEP | Positive count of complete automatic snapshots to keep, default 14. The same number of incomplete ones is kept separately. Manual snapshots remain until explicitly deleted. |
| BACKUP_PLUGIN_EVERY_HOURS | Whole hours, default 24. Zero disables automatic runs. |

Use real directories for the roots. For example, set sources to `/srv/vynkor/notes,/srv/vynkor/tasks,/srv/vynkor/memory` and the destination to `/mnt/offsite/vynkor`. Restart after changing settings. The plugin checks at startup and once a minute. It takes one snapshot when due, including after downtime. It uses the latest automatic archive timestamp, so deleting all automatic archives makes the next check due. An incomplete run never removes a complete archive. After a failed run the next attempt waits an hour.

## Actions

- `backup_status {}` reports configuration health.
- `backup_create {"label":"Before upgrade"}` makes a manual snapshot. The label is optional. Check `ok`, `snapshot.incomplete` and `snapshot.failed`. Each attempt publishes `plugin.backup.finished` with `{"ok":true}` on complete success or false on failure.
- `backup_list {}` lists summaries newest first, flagging unreadable headers. Use the returned ID for the remaining actions.
- `backup_verify {"id":"manual-123"}` checks the archive, sizes and SHA-256 digests. An intact but incomplete snapshot returns false. Corruption raises an error. Checksums cannot authenticate a replaced archive.
- `backup_delete {"id":"manual-123"}` permanently removes one archive after confirmation. An absent archive returns `deleted: false`.
- `backup_extract {"id":"manual-123"}` verifies while writing into a new private directory under the backup directory. It reports skipped links and manual recovery instructions. It never writes to the sources.

## Recovery

Check the failed list and confirm the original locations independently. Stop Vynkor. Move current data aside, including SQLite sidecars. Copy the contents of each extracted `source-N` into the corresponding empty source directory, starting at zero in the snapshot's sources list. Review and recreate needed links by hand. Restart and check the data before removing the old copies. Remove extracted copies when finished.

## Format and limits

Each private tar.gz starts with a versioned manifest.json (16 MiB maximum). Paths are relative, files are 0600 and directories 0700. Link hashes cover the literal target. Non-UTF-8 names or targets count as failures. Sockets, devices and other special files are skipped. Regular files ending in -wal, -shm or -journal are excluded. SQLite magic triggers a read-only VACUUM INTO private staging storage. Each database has its own consistent snapshot. Other files are copied as read and can change during the run.

Allow roughly three times the input size for staging and compression. Free space is checked before staging and extraction. The archive is synced before atomic publication. A full disk or archive write error can prevent publication entirely. Keep source and destination trees under trusted local control. Concurrent replacement of directories by local processes is outside the safety model.
