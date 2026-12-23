//! `window` plugin library: list, focus, minimize/restore, maximize,
//! fullscreen, close and move open windows.
//!
//! - [`model`] — the backend-neutral window record and error codes;
//! - [`resolve`] — picking one window from an id or a fuzzy query;
//! - [`backend`] — the [`backend::Backend`] trait and startup detection;
//! - [`hypr`] — Hyprland over its IPC socket (Lua and legacy dispatch);
//! - [`sway`] — sway via `swaymsg`;
//! - `macos` — macOS through the Accessibility API;
//! - [`x11`] — EWMH window managers via `wmctrl`/`xdotool`/`xprop`;
//! - [`runner`] — argv-only process spawning shared by sway and x11;
//! - [`request`] — action param parsing;
//! - [`handler`] — action dispatch over a backend.

pub mod backend;
pub mod handler;
pub mod hypr;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod model;
pub mod request;
pub mod resolve;
pub mod runner;
pub mod sway;
pub mod x11;
