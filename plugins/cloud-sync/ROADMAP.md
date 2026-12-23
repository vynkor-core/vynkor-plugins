# cloud-sync — roadmap

## Shipped (0.1.0)

- WebDAV and S3-compatible (SigV4) backends over `network`.
- Encrypted snapshots by default (ChaCha20-Poly1305, authenticated header).
- Push-if-changed timer, pull on start.
- Pull merge where the host wins on conflict and nothing is deleted.
- Credentials and the key read vault-first.

## Implemented (unreleased)

- Conditional PUT rejects a stale or unknown remote revision. Verified
  with two isolated kernels sharing a local WsgiDAV server, including
  pull and retry after a rejected write.

## Open

- **Event-driven push.** Subscribe to `sync.delta` and debounce, instead
  of (or as well as) the timer.
- **Versioned history.** Keep N timestamped objects next to the latest one
  so a bad push can be rolled back. Expose this as `cloud_sync_restore
  {version}`, which replaces local keys (high risk, confirmation).
- **rsync.net / SFTP.** Needs a non-HTTP transport, which means a
  different plugin shape than one that only calls `network`.
- **Live check against real S3.** Verify upload, pull, and concurrent
  writes against an S3 or R2 bucket.
