# cloud-sync plugin

The host ↔ remote half of the D-13 sync story. [`sync`](../sync/) keeps the
shared state on the host, and [`sync-client`](../sync-client/) mirrors it to
devices. `cloud-sync` copies a snapshot of it to storage you control and
restores it from there, for example onto a new machine.

| Backend | Remote | Auth |
|---|---|---|
| `webdav` | one file (Nextcloud, ownCloud, any WebDAV server); its folder must exist | Basic (`CLOUD_SYNC_PLUGIN_USERNAME` + password), or a Bearer token when no user is set |
| `s3` | one object on AWS S3, Cloudflare R2, MinIO, Backblaze B2 (S3 API) | AWS Signature V4; path-style by default |

All traffic goes through [`network`](../network/)'s gated `http_request`
(T-19). That plugin has to run with `sandbox: false`, the same as for every
other caller. A private or LAN endpoint, such as MinIO on your NAS, needs
its host in `NETWORK_PLUGIN_ALLOWED_HOSTS`.

## Semantics

- **Push** (`cloud_sync_push`): reads `sync_get_snapshot` and uploads the
  sealed snapshot. The first push creates the object only if absent.
  Replacing an existing object requires a matching strong ETag from a
  successful pull or push. On conflict, pull to merge missing keys and
  review the local state before retrying. `force` only skips the local
  unchanged-version check. With startup pull disabled, pull explicitly
  after restarting before replacing an existing object.
  The server must enforce conditional PUTs and return a strong ETag for
  existing objects.
- **Pull** (`cloud_sync_pull`): downloads the object and `sync_set`s every
  key the host does **not** have. Keys the host already has stay as they
  are, so the host wins on conflict. Nothing is ever deleted. On an empty
  host this restores everything.
- **Timer**: with `CLOUD_SYNC_PLUGIN_INTERVAL_S` set to 60 or more, the
  plugin pushes on that interval if the state changed. It also pulls once
  at startup unless `CLOUD_SYNC_PLUGIN_PULL_ON_START=0`.

## Encryption

Snapshots are sealed with ChaCha20-Poly1305 using a 32-byte key
(`CLOUD_SYNC_PLUGIN_ENCRYPTION_KEY`, 64 hex chars or base64). The header is
authenticated, so neither the format version nor the "encrypted" flag can
be flipped without detection. With no key, push and pull **refuse to run**.
Plaintext happens only with `CLOUD_SYNC_PLUGIN_ALLOW_PLAINTEXT=1`. A pull
that finds an unencrypted object while a key is configured is refused as
well.

Generate a key with `openssl rand -hex 32`. Every host that shares the
remote needs the same key.

## Credentials

`CLOUD_SYNC_PLUGIN_PASSWORD`, `CLOUD_SYNC_PLUGIN_S3_ACCESS_KEY_ID`,
`CLOUD_SYNC_PLUGIN_S3_SECRET_ACCESS_KEY` and
`CLOUD_SYNC_PLUGIN_ENCRYPTION_KEY` are handles. The plugin reads each one
from the [`secrets`](../secrets/) vault (`secret_get`, under the same name)
first and falls back to the env var. It re-reads them on every operation,
so rotating a vault entry needs no restart.

## Actions

| Action | Risk | |
|---|---|---|
| `cloud_sync_push` | medium | `{force?}` → `{pushed, version, keys, bytes, encrypted}` |
| `cloud_sync_pull` | medium | → `{pulled, added, added_keys, kept_local, remote_version}` |
| `cloud_sync_status` | low | configuration and the last push/pull times, versions and error; no network access |

Errors: `ERR_CLOUD_SYNC_NOT_CONFIGURED`, `ERR_CLOUD_SYNC_KEY`,
`ERR_CLOUD_SYNC_CONFLICT` (conditional upload rejected),
`ERR_CLOUD_SYNC_REMOTE` (HTTP status plus a hint: credentials, missing
folder, SSRF block), `ERR_CLOUD_SYNC_BLOB`, `ERR_CLOUD_SYNC_LOCAL`.

## Example (Nextcloud)

```yaml
env:
  - CLOUD_SYNC_PLUGIN_BACKEND=webdav
  - CLOUD_SYNC_PLUGIN_URL=https://cloud.example.org/remote.php/dav/files/me/vynkor/state.bin
  - CLOUD_SYNC_PLUGIN_USERNAME=me
  - CLOUD_SYNC_PLUGIN_INTERVAL_S=900
```
Store the app password and the encryption key with
`secret_set {name: "CLOUD_SYNC_PLUGIN_PASSWORD", ...}` and
`secret_set {name: "CLOUD_SYNC_PLUGIN_ENCRYPTION_KEY", ...}`.
