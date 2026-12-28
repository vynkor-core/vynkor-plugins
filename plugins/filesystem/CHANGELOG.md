# Changelog — filesystem plugin

All notable changes to `filesystem` follow Keep a Changelog + SemVer. `plugin.json` `version` mirrors `Cargo.toml`.

## [0.1.3]

### Added
- `fs_search` finds files and folders by name, kind, extension and modification time inside allowed roots. It returns the newest matches and reports when the walk stops early.
