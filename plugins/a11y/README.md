# a11y plugin

Lets the agent read and operate the UI of ordinary desktop applications
through the AT-SPI accessibility bus, the same tree screen readers use.
It can find "the Send button in Telegram" by its name and role instead of
guessing screen coordinates. It complements [`window`](../window/)
(which window), [`input`](../input/) (raw keystrokes and clicks) and
[`capture`](../capture/) (pixels).

## Actions

| Action | Risk | What it does |
|---|---|---|
| `a11y_status` | low | bus reachable, number of applications, whether toolkit accessibility is on |
| `a11y_enable` | medium | turn toolkit accessibility on/off (`org.a11y.Status.IsEnabled`) |
| `a11y_apps` | low | applications and their top-level windows |
| `a11y_tree` | low | UI tree of an app, a window or a node: role, name, states, pressable/editable |
| `a11y_find` | low | elements by name and/or role, with the path of ancestor names |
| `a11y_read` | low | one element: description, actions, text content (≤ 20,000 chars), value |
| `a11y_focus` | medium | move keyboard focus to an element |
| `a11y_do` | high, confirmation | perform an element's action: press, toggle, activate |
| `a11y_set_text` | high, confirmation | replace the text of an editable field |

`app` takes an application name or a window title, case-insensitive. A
unique substring also matches, and a window title starts the walk at that
window. Node ids look like `:1.42/org/a11y/atspi/accessible/12` and stay
valid while the window exists.

Typical flow: `a11y_find {"app": "Telegram", "role": "button", "name": "send"}`,
then `a11y_do {"node": "<id>"}`. The application handles actions
asynchronously, so read the state again after a moment.

## Which applications show up

- GTK 4, Chromium/Electron and Firefox register on the accessibility bus
  regardless of settings.
- GTK 3 and Qt applications only expose their UI when toolkit
  accessibility is on. `a11y_status` reports this, and `a11y_enable`
  switches it on for the session. Applications read the setting at
  startup, so restart them afterwards.
- Hidden subtrees (other tabs, collapsed menus) are skipped unless
  `showing_only: false`.

## Limits

Walks are breadth-first and bounded by `depth` (default 8), `max_nodes`
(default 300), 200 children per node (50 under list and table widgets that
manage thousands of rows) and an 8 s deadline. Every D-Bus call has its own
2 s timeout, so a hung application gives a partial result marked
`truncated` instead of a stall.

Some toolkits don't implement every interface. For example, GTK 4 has no
`GrabFocus`, so `a11y_focus` returns `ERR_A11Y_UNSUPPORTED` there.

## Security

`a11y_do` and `a11y_set_text` act with the user's privileges inside any
application: they can send a message, delete a file or confirm a payment.
Both are high-risk and need confirmation every time. Reading is unconfirmed
but can expose anything shown on screen, including other apps' text fields.
Password fields are exposed by toolkits as `password text` without their
content.

## Config

None. Works under `sandbox: true`: it reaches the session bus and the
accessibility bus socket in `$XDG_RUNTIME_DIR/at-spi/`.
`PERMISSION_SYSTEM`, the same permission as `window`.

## Errors

`ERR_A11Y_BAD_PARAMS`, `ERR_A11Y_UNAVAILABLE` (no accessibility bus),
`ERR_A11Y_GONE` (window closed, stale id), `ERR_A11Y_UNSUPPORTED`,
`ERR_A11Y_NOT_FOUND`, `ERR_A11Y_AMBIGUOUS`, `ERR_A11Y_TIMEOUT`,
`ERR_A11Y_FAILED`.

## macOS

The plugin reads the macOS accessibility tree (`AXUIElement`) instead of
AT-SPI. Needs the Accessibility permission for Vynkor (System Settings > Privacy & Security); without it the actions fail with a text that says so.

- Element ids look like `mac.<pid>/<number>` and stay valid while the element
  exists.
- Roles are the macOS names in lower case (`button`, `text field`); actions
  lose the `AX` prefix (`press`).
