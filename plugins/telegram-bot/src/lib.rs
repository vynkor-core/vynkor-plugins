//! `telegram-bot` plugin library: a Telegram **Bot API** client for the
//! `agent` — chat with Kairo from your phone, by text or voice note.
//!
//! A thin client like `daemon`: no business logic, just transport.
//! - [`config`] — operator env, allowlist of chats;
//! - [`kernel`] — the [`kernel::Kernel`] call trait (real impl in the binary,
//!   scripted fake in tests);
//! - [`api`] — Bot API methods over `network`'s gated `http_request`;
//! - [`audio`] — OGG/Opus voice → WAV through `ffmpeg` for local STT;
//! - [`bot`] — update handling: allowlist, goal loop, confirmations.

pub mod api;
pub mod audio;
pub mod bot;
pub mod config;
pub mod kernel;
