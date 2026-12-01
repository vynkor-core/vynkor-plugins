# input — roadmap

## Shipped (0.1.0)

- Keyboard: type and key combos. Pointer: click, move, scroll.
  wtype, ydotool and xdotool. Text goes through stdin, and every
  injection needs confirmation.

## Open

- **Wayland pointer without ydotool.** Use a compositor IPC that moves the
  pointer (Hyprland, sway `seat cursor`). No `click` exists that way.
- **Click by window-relative coordinates.** Combine `window` geometry with
  the `capture` screenshot coordinate space.
- **Verification.** The wtype path was checked live on Hyprland, typing
  into a throwaway `cat` window: metacharacters and Cyrillic arrived
  exactly, and Return and ctrl+d worked. ydotool and xdotool have not been
  run live. No run through the kernel yet, because none ships protocol
  1.8.
