# browser plugin

Lets the agent see and steer **your real browser** — your profile, your
logged-in sessions — without a debugging port: list tabs, open/navigate,
switch, close, read a page's text, screenshot the visible tab.

```
kernel ⇄ browser ⇄ $XDG_RUNTIME_DIR/vyn-browser.sock ⇄ browser-native-host ⇄ stdio ⇄ extension
```

- `browser` (this plugin) is spawned by the kernel and holds the plugin's
  credentials. It listens on a per-user unix socket (mode 0600).
- `browser-native-host` is spawned **by the browser** when the extension
  calls `connectNative("dev.vynkor.browser")`. It only relays frames
  between stdio and the socket and never talks to the kernel.
- `extension/` (Manifest V3, Chromium-family and Firefox ≥ 121) executes the
  commands with `tabs`/`scripting` and reconnects with backoff when the
  plugin restarts.

## Setup

1. Install the plugin (both binaries and `plugin.json`).
2. Register the native host with your browsers:
   `browser --install-native-host` (writes
   `NativeMessagingHosts/dev.vynkor.browser.json` for every Chromium-family
   browser / Firefox profile found under `$HOME`; `--browser chromium` to
   force one, `--extension-id <id>` to allow another build of the
   extension).
3. Load `extension/`:
   - Chrome/Chromium/Brave/Edge: `chrome://extensions` → Developer mode →
     *Load unpacked*. Its id is fixed by the manifest `key`:
     `jjkmjdhlaklpfofnbldbaobfhhndhafn`.
   - Firefox: `about:debugging` → *Load Temporary Add-on* (id
     `browser@vynkor.dev`), or sign it for permanent install.

`browser_status` shows `connected: true` once the extension is talking.
Branded Google Chrome 137+ ignores `--load-extension`; load it through the
extensions page.

## Actions

| Action | Risk | |
|---|---|---|
| `browser_status` | low | connected?, which browser, socket |
| `browser_tabs` | low | all non-incognito tabs |
| `browser_active_tab` | low | focused window's active tab |
| `browser_open` | medium | `{url, background?}` — http(s) only |
| `browser_navigate` | medium | `{url, tab_id?}` |
| `browser_activate` | low | `{tab_id}` |
| `browser_close_tab` | high, confirmation | `{tab_id}` |
| `browser_page_text` | medium | `{tab_id?, max_chars?}` — `innerText`, default 20000 chars |
| `browser_screenshot` | medium | `{tab_id?}` — PNG base64 of a window's visible tab |

Guards, enforced in the plugin and again in the extension:
- Only `http(s)` URLs; `javascript:`, `file:`, `chrome:` … are refused.
- Incognito/private tabs are never listed, read, captured or closed.
- One extension connection at a time; the newest session wins, and
  requests in flight on a dropped connection fail instead of hanging.

Errors: `ERR_BROWSER_NOT_CONNECTED`, `ERR_BROWSER_BAD_PARAMS`,
`ERR_BROWSER_EXTENSION` (the browser API's own message),
`ERR_BROWSER_TIMEOUT`.

## Configuration

| Env | Default | |
|---|---|---|
| `BROWSER_PLUGIN_SOCKET` | `$XDG_RUNTIME_DIR/vyn-browser.sock` | must match what the browser-spawned host sees |

Permission: `PERMISSION_BROWSER`. Runs under `sandbox: true` (the socket
lives on the shared filesystem; the plugin needs no network).

## macOS

`browser` registers its native host in the Application Support folder of each
supported browser.
