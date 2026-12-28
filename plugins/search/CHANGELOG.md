# Changelog

## 0.1.6

- `web_read` opens only pages a search found or the person named.

## 0.1.5

- The manifest says how to work with each service (`x-choices`), so the app can offer them as cards.

## 0.1.4

- Added readable page extraction and keyless Wikipedia search and reading.
- Added keyless SearXNG and operator defaults for provider and allowlisted key name.
- A caller's `base_url` must now be listed in `SEARCH_PLUGIN_ALLOWED_BASE_URLS`, because the provider key is sent there.
- Removed remote error bodies and vault diagnostics that could expose secrets.
