# Changelog

## 0.1.4

- Added automatic conditional refresh and new article notifications after the initial fetch.
- Added OPML import and export, nested folder tags and RSS or Atom discovery from site URLs.
- Added feed health and unread counts to `rss_list`, plus `tag` and `since_ms` filters to `rss_articles`.
- Limited storage to 500 articles per feed by default. Checks prune read articles first. Set `RSS_PLUGIN_KEEP_PER_FEED` before upgrading to retain larger archives.
- `rss_add` stores the current articles at once, and `rss_fetch_all` goes on past feeds that fail and lists them in `failed`.
