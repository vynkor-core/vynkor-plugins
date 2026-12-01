//! `presence` plugin library: who is home, from their phones on the LAN.
//!
//! - [`config`] — people and their devices (MAC and/or IP);
//! - [`probe`] — LAN liveness without root: TCP probe + kernel neighbour
//!   table (`ip -j neigh`), with a test fake;
//! - [`tracker`] — per-person home/away with an away delay, emitting
//!   arrived/left transitions.

pub mod config;
pub mod probe;
pub mod tracker;
