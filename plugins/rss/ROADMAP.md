# RSS roadmap

## Shipped in 0.1.4

- Staggered conditional refresh, failure backoff and new article events.
- Site discovery, OPML transfer, subscription metadata and article filters.
- Per-feed retention that favors unread articles.

## Later

- Semantic search would require a separate vector index. Text, tag and time filters work without one.
- Discovery uses alternate links in static HTML. Running site JavaScript would require a browser.
- OPML carries subscriptions and folder paths. Transferring read history needs a separate backup format.
