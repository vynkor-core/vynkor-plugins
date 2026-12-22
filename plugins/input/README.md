# input plugin

Synthetic keyboard and pointer input. These are the agent's hands, next to
[`window`](../window/), which focuses the right window, and
[`capture`](../capture/), which shows what is on screen.

| | Wayland | X11 |
|---|---|---|
| keyboard (`input_type`, `input_key`) | `wtype` (virtual-keyboard protocol: wlroots, Hyprland, niri…) | `xdotool` |
| pointer (`input_click`, `input_move`, `input_scroll`) | `ydotool` (uinput; run `ydotoold`) | `xdotool` |

The plugin spawns these tools with an argv list, never through a shell.
Typed text goes through **stdin** (`wtype -`, `xdotool type --file -`), so
the text never becomes part of a command line. Key combos are parsed and
validated before anything is spawned.

When a tool is missing, the action fails with `ERR_INPUT_NOT_SUPPORTED`
and names what to install. GNOME and KDE on Wayland have no virtual
keyboard for clients, so only the `ydotool` path works there.

## Actions

| Action | Risk | |
|---|---|---|
| `input_status` | low | session and the available keyboard/pointer tools |
| `input_type` | **high, confirmation** | `{text}`, up to 2000 chars, into the focused window |
| `input_key` | **high, confirmation** | `{keys, repeat?}`: `ctrl+shift+t`, `alt+F4`, `Return`, `Escape`, `Left`… |
| `input_click` | **high, confirmation** | `{button?, x?, y?}` |
| `input_move` | medium | `{x, y, relative?}` |
| `input_scroll` | medium | `{steps}`; positive scrolls down |

Typing, key presses and clicks land in whatever has focus, such as a
terminal, a form or a dialog. That is why each of them needs a
confirmation. Focus the target with `window_focus` first.

Permission: `PERMISSION_INPUT` (protocol 1.8, enum 22). It needs a kernel
built against vynkor-wire with protocol 1.8.

## macOS

Keyboard and pointer events go through Core Graphics, with no extra tools.
Needs the Accessibility permission for Vynkor (System Settings > Privacy & Security); without it the actions fail with a text that says so.
