# Changelog

## 0.1.4

- Added automatic conditional refresh and new article notifications after the initial fetch.
- Added OPML import and export, nested folder tags and RSS or Atom discovery from site URLs.
- Added feed health and unread counts to `rss_list`, plus `tag` and `since_ms` filters to `rss_articles`.
- Added an optional limit, `RSS_PLUGIN_KEEP_PER_FEED`: checks then prune read articles first. Without it every article is kept, as before.
- `rss_add` stores the current articles at once, and `rss_fetch_all` goes on past feeds that fail and lists them in `failed`.
