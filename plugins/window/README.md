# window plugin

List, switch, minimize/restore, maximize, fullscreen, close and move open
windows — the agent's "which window, and put it where" next to
[`capture`](../capture/) (eyes) and the planned `input` (hands).

| Backend | Selected when | How it talks | Minimize | Maximize |
|---|---|---|---|---|
| `hyprland` | its request socket exists under `$XDG_RUNTIME_DIR/hypr/` | the IPC socket directly (no `hyprctl` needed); Lua dispatch on 0.55+ Lua configs, classic dispatch otherwise — probed per call with `eval return 1` | parks on `special:minimized` | ✅ |
| `sway` | `SWAYSOCK` is set | `swaymsg` | scratchpad | ❌ `ERR_WINDOW_NOT_SUPPORTED` (use fullscreen) |
| `x11` | `DISPLAY` is set | `wmctrl` + `xprop`, `xdotool` for minimize | iconify | ✅ |

GNOME and KDE on Wayland give clients no window-control API, so they get
`ERR_WINDOW_NO_BACKEND`. The plugin still registers there and
`window_status` explains why.

Every host binary is spawned with argv, never a shell. Every value that
reaches a compositor command is validated first: Hyprland addresses must
be hex, sway ids digits, workspace names `[A-Za-z0-9_-:.]{1,64}`. A window
title or a workspace name can't inject a dispatcher or a Lua expression.

## Actions

| Action | Risk | Target default | Notes |
|---|---|---|---|
| `window_list` | low | — | `query` filters app/title; `include_minimized` (default true) |
| `window_active` | low | — | the focused window or `null` |
| `window_focus` | medium | required | un-minimizes; a query matching several windows picks the most recently used one |
| `window_close` | high, confirmation | required | exact id or **unambiguous** query; reply means "close requested" (the app may ask to save) |
| `window_minimize` | medium | focused | idempotent |
| `window_restore` | medium | required | brings it to the current workspace and focuses it |
| `window_maximize` | medium | focused | `state` on/off/toggle; result verified against the compositor |
| `window_fullscreen` | medium | focused | same |
| `window_move_workspace` | medium | focused | moves without following; ambiguous queries fail |
| `window_status` | low | — | backend, compositor version, Lua mode / why unavailable |

Target = `id` (from `window_list`) **or** `query` (case-insensitive; an exact
app id beats a title substring). Mutations return the window as the
compositor reports it afterwards, not an echo of the request.

Errors: `ERR_WINDOW_BAD_PARAMS`, `ERR_WINDOW_NOT_FOUND`,
`ERR_WINDOW_AMBIGUOUS` (lists the candidates' ids), `ERR_WINDOW_NOT_SUPPORTED`,
`ERR_WINDOW_NO_BACKEND`, `ERR_WINDOW_BACKEND` (compositor's message verbatim).

## Configuration

| Env | Default | Meaning |
|---|---|---|
| `WINDOW_PLUGIN_BACKEND` | `auto` | `hyprland` / `sway` / `x11` to pin |
| `WINDOW_PLUGIN_TIMEOUT_MS` | `5000` | per compositor request / spawned binary |

Permission: `PERMISSION_SYSTEM` (shares the desktop-session scope with
[`system`](../system/)). Works under `sandbox: true` — verified against
Hyprland 0.57.2 with a Lua config.

When the kernel runs outside the compositor's environment (no
`HYPRLAND_INSTANCE_SIGNATURE`), the plugin picks the most recently started
Hyprland instance under `$XDG_RUNTIME_DIR/hypr`.

## Example

```sh
vyn-act window_focus '{"query": "telegram"}'
vyn-act window_maximize '{"state": "on"}'
vyn-act window_move_workspace '{"query": "spotify", "workspace": "9"}'
```

## macOS

The backend is `macos`: windows are listed and controlled through the
Accessibility API. Needs the Accessibility permission for Vynkor (System Settings > Privacy & Security); without it the actions fail with a text that says so.

- `move_to_workspace` is not supported: macOS has no public API for Spaces.
- Windows on other Spaces are listed once you switch to them.
