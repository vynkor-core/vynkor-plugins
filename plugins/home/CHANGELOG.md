# Changelog

## 0.2.0

- Added optional Home Assistant discovery, state and controls to the existing home actions. File matches take precedence and remain usable during server failures.
- Added history, scene and script listing, confirmed execution and read-only automation listing.
- The store installs it outside the sandbox: devices on the local network are reached directly.
- Skip malformed entity IDs and require confirmation for groups with missing members.
