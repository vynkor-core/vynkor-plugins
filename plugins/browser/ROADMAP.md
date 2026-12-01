# browser — roadmap

## Shipped (0.1.0)

- Native-messaging bridge (plugin ⇄ unix socket ⇄ host ⇄ MV3 extension), tabs
  list/active/open/navigate/activate/close, page text, visible-tab
  screenshot; incognito excluded; http(s)-only navigation.

## Open

- **DOM actions**: click/fill by selector or accessible name (`scripting`),
  gated high-risk with confirmation — the step from reading to acting.
- **Events**: `plugin.browser.tab_changed` for automations.
- **Store builds**: signed Firefox add-on, Chrome Web Store listing (then
  `--extension-id` for the store id).
- **Windows/macOS** native host registration (registry key / app support
  dirs).
- Firefox not live-tested yet; Chromium was (real browser + kernel 0.1.3).
