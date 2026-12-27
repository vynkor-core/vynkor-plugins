# Scope

The beta stores a personal ledger in one database value so imports and edits
take one write. The default database value limit is 1 MiB. Partitioning larger
histories needs a migration and a way to commit multi-part imports together.

Trash cleanup runs on access to avoid a background worker. Rate history and
bank reconciliation are out of scope because the provider supplies current
reference prices only.
