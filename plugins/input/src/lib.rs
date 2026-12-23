//! `input` plugin library: synthetic keyboard and pointer input — the
//! agent's hands next to `window` (focus) and `capture` (eyes).
//!
//! Host binaries, argv-only, text through stdin (never argv, never a
//! shell):
//!
//! | | Wayland | X11 |
//! |---|---|---|
//! | keyboard | `wtype` (virtual-keyboard protocol) | `xdotool` |
//! | pointer | `ydotool` (uinput, needs `ydotoold`) | `xdotool` |
//!
//! - [`keys`] — combo parsing (`ctrl+shift+t`) and validation;
//! - [`backend`] — session detection and per-tool argv;
//! - [`handler`] — actions over a [`backend::Runner`].

pub mod backend;
pub mod handler;
pub mod keys;
#[cfg(target_os = "macos")]
pub mod macos;
