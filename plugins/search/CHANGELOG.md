# Changelog

## 0.1.4

- Added readable page extraction and keyless Wikipedia search and reading.
- Added keyless SearXNG and operator defaults for provider and allowlisted key name.
- A caller's `base_url` must now be listed in `SEARCH_PLUGIN_ALLOWED_BASE_URLS`, because the provider key is sent there.
- Removed remote error bodies and vault diagnostics that could expose secrets.
