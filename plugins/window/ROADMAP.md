# window — roadmap

## Shipped (0.1.0)

- Hyprland (socket, Lua + classic dispatch), sway (`swaymsg`), X11
  (`wmctrl`/`xprop`/`xdotool`) backends behind one action surface.
- list / active / focus / close / minimize / restore / maximize /
  fullscreen / move-to-workspace / status.
- State-verified maximize/fullscreen, fail-closed ambiguity for close and
  move.

## Open

- **Events.** Publish `plugin.window.focused` / `.opened` / `.closed` from
  Hyprland's event socket (`.socket2.sock`) and sway's `subscribe`, so
  automations can react to "Telegram got focus". Needs
  `PERMISSION_EVENT_PUBLISH`.
- **Geometry.** `window_move`/`window_resize` (floating windows) and
  per-monitor placement; `window_list` could report position/size.
- **niri** backend (`niri msg --json windows`, `focus-window --id`).
- **KDE/GNOME Wayland.** No client protocol exists; a KWin script or a
  GNOME Shell extension bridge would be its own project.
- Live verification on sway and an X11 WM — both backends are covered by
  fixture tests only.
