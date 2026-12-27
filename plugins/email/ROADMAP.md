# email plugin roadmap

Goal: give any vynkor plugin one blessed path to send an SMTP email, with the
password in one place (the `secrets` vault) instead of every plugin rolling its
own SMTP client.

## Decision: own SMTP socket, secrets for the password

`email` opens its own SMTP connection via `lettre` — it does **not** route
through `network`'s `http_request`, because SMTP is not HTTP. For the
credential it is vault-first, identical to `search`/`ai`/`tts`/`stt`: it calls
the kernel-routed `secret_get` action (owned by the `secrets` plugin) via
`VynkorClient::send_action`, with the process environment as fallback. Because
`secret_get` is gated by `PERMISSION_SECRETS`, and the kernel's
anti-laundering check (T-19) requires the *caller* to hold a gated action's
permission as well as the provider, `email` declares `"permissions":
["secrets"]` (Manifest v2 per-action `permission` on `secret_get`).

`email` declares **no** `PERMISSION_NETWORK` — it does not call
`network`'s `http_request`, so it runs with `sandbox: false` (real egress).

## Naming

Plugin id: `email`. Binary: `email`. Env-var prefix `EMAIL_PLUGIN_*` keeps the
established spelling (the vynkor rename doesn't touch protocol/config
surfaces).

## v0.1 (shipped, stays 0.1.0)

- Two actions, `email_send` + `email_list`:
  - `email_send`: fields `to` (required), `from`/`subject`/`body`/`is_html`,
    `credentials_env` (required, allowlisted via
    `EMAIL_PLUGIN_ALLOWED_CRED_ENVS`), `smtp_host`/`smtp_port`/`smtp_user`,
    `timeout_ms`. Vault-first via `src/key_resolve.rs`, `lettre` 0.11
    `AsyncSmtpTransport::relay`, `EMAIL_PLUGIN_SMTP_STUB=true` stub.
  - `email_list`: fields `imap_host`/`imap_port`/`imap_user`/`credentials_env`/`mailbox`/`limit`/`timeout_ms`. Same vault-first allowlist. Stub mode (`EMAIL_PLUGIN_IMAP_STUB=true` or `SMTP_STUB`) returns fake `emails[]` offline; real IMAP path (TLS `LOGIN`/`SELECT`/`FETCH`) is wired and returns `stubbed:false` when stub is off (requires `imap`/`native-tls` live host).
- Strict parse-time validation: `to` must contain `@`+`.` after, `subject` 1-200, `body` ≤10000, `mailbox` 1-100 no traversal, `limit` 1-50, ports non-zero.
- Testing: `request.rs` unit tests (validation + allowlist, 30 tests) and a fake-kernel `UnixStream::pair` integration test driving both handlers end to end (9 tests).

## v0.2 (in progress)

- **Reply-To / CC / BCC** — shipped. `email_send` accepts optional `cc`
  (array), `bcc` (array), `reply_to` (single address), each validated with
  the same `is_valid_email` check as `to`/`from`. `cc` becomes an ordinary
  `Cc:` header (visible to all recipients); `bcc` is added as an
  envelope-only recipient via `lettre`'s `.bcc()` — it is never written to
  any header of the sent message, verified by a test that asserts the
  address does not appear in the formatted output at all.
- **Attachments** — shipped. `email_send` accepts an optional `attachments`
  array (`filename`, optional `content_type`, `content_base64`), max 10 per
  call, 10 MiB decoded per file, 25 MiB decoded total. Sending switches the
  built message from a single-part body to `lettre`'s `MultiPart::mixed`
  (`Attachment::new(filename).body(bytes, mime)` per file); no attachments
  keeps the original single-part path unchanged.
- **Retry/backoff** — shipped, SMTP-response-only. `email_send` retries a
  failed `mailer.send` up to `RETRY_MAX_ATTEMPTS` (3) total attempts with
  exponential backoff capped at 2s, but only when
  `lettre::transport::smtp::Error::is_transient()` is true — i.e. an actual
  SMTP 4xx response (421 "service not available", 450 "mailbox busy", ...).
  A connection-level failure (DNS, TCP timeout, refused) is not an SMTP
  response and is not retried — retrying a dead connection can't fix it and
  only delays the caller past `timeout_ms`. Verified live: a call against an
  RFC 5737 TEST-NET-3 host (`203.0.113.1`, guaranteed non-routable) failed
  after exactly 1 attempt with a connection-timeout error, not a retry loop.
- **Sent log** — a `database`-backed outbox so callers can query what was
  sent (`email_list` reads IMAP mailboxes, not this plugin's own sends).
  Deferred until a caller needs it.
- **Provider abstraction** — optional: a trait over `lettre` vs a
  `network`-routed HTTP email API (Resend/Postmark/SendGrid), mirroring
  `search`'s provider adapters, if an HTTP-only deployment is needed.

## Non-goals / follow-ups

- **No POP3, no push (IDLE) yet** — inbound is on-demand IMAP listing only.
- **No templating** — the caller builds the subject/body; `email` transmits
  them verbatim.
- **No secret logging** — the resolved password is never logged, cached to
  disk, or embedded in any error string; the stub response carries only
  non-secret debug fields.
- **No kernel special-casing for "email"** — an ordinary plugin like any other.

## v0.2.0 — inbound (INT-07)

- `email_read {uid}`: decoded headers, text body (HTML converted),
  attachment metadata; 4 MiB fetch cap, `max_chars` text cap; read-only
  unless `mark_seen`.
- `email_move {uid|uids, to_mailbox}`: UID MOVE, else UIDPLUS
  COPY+STORE+UID EXPUNGE, else refused; confirmation required.
- `email_flag {uid|uids, seen?, flagged?}`.
- `email_list`: newest first, `unseen_only`, RFC 2047-decoded subjects
  (were raw `=?UTF-8?B?…?=`), a real body snippet (was the subject again),
  `seen`/`flagged`, `from_name`, `message_id`; EXAMINE + PEEK so listing
  never marks mail read.
- Triage recipe for the agent in the README.

## Shipped — 0.2.5

- `email_list` combines server-side sender, subject, full-text, date,
  unread and starred filters in one IMAP search.

## Shipped — 0.2.6

Folder discovery, confined downloads, threaded drafts and replies, and five
provider presets. Larger messages need streaming MIME support to bound memory.
Outlook awaits OAuth token handling. Only the configured address is excluded
from reply-all because aliases cannot be inferred reliably.

## Next — inbound

- **Mailbox profiles** — `EMAIL_PLUGIN_ACCOUNTS` with per-account
  host/port/user, so callers stop passing `imap_host`/`smtp_host` on every
  call (the agent currently has to know them).
- **New-mail event** — periodic `UNSEEN` poll publishing
  `plugin.email.received {uid, from, subject}` so `automations` can react
  (INT-14, INT-22 build on this).
- **STARTTLS** on port 143; today a non-993 port is plain TCP.
- Mailbox names with `/` (Gmail's `[Gmail]/All Mail`) are refused by the
  traversal check; IMAP names aren't paths, so this can be relaxed.
