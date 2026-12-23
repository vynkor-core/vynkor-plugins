//! `hotkey` plugin library: global key-combo triggers for the voice
//! pipeline and other event consumers.
//!
//! Split across three concerns:
//! - [`bindings`] — the pure binding store + trigger normalization (the
//!   only logic with unit tests that must stay dependency-free);
//! - [`portal`] — the XDG GlobalShortcuts portal backend (Wayland-native,
//!   press/release semantics, runtime rebind);
//! - `macos` — the same for macOS, through Carbon;
//! - [`request`] — action param validation shared by the binary's dispatch.

pub mod bindings;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod manifest;
pub mod portal;
pub mod request;
