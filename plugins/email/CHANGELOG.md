# Changelog — email plugin

All notable changes to `email` follow Keep a Changelog + SemVer. `plugin.json` `version` mirrors `Cargo.toml`.

## [0.2.5]

### Added
- `email_list`: find messages by `from`, `subject`, `text`, `since`, `before` and `flagged_only`. All filters combine with `unseen_only` on the IMAP server.
