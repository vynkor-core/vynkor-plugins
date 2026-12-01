//! `wifi` plugin library: Wi-Fi control through NetworkManager.
//!
//! The plugin orchestrates; NetworkManager keeps the credentials. It never
//! receives, stores or returns a passphrase: it activates profiles NM
//! already has (and open networks), and forgets profiles on request.
//!
//! - [`model`] — access points, saved networks, status, errors;
//! - [`nm`] — the [`nm::Nm`] trait and its D-Bus implementation;
//! - [`handler`] — action logic over any [`nm::Nm`] (tested with a fake).

pub mod handler;
pub mod model;
pub mod nm;
