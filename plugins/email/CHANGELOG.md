# Changelog — email plugin

All notable changes to `email` follow Keep a Changelog + SemVer. `plugin.json` `version` mirrors `Cargo.toml`.

## [0.2.6]

- Added email_mailboxes, email_attachment, email_draft and confirmed email_reply.
- Added Gmail, Yandex, Mail.ru, iCloud and Fastmail presets and required STARTTLS on SMTP port 587.

## [0.2.5]

### Added
- `email_list`: find messages by `from`, `subject`, `text`, `since`, `before` and `flagged_only`. All filters combine with `unseen_only` on the IMAP server.
