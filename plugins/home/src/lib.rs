//! `home` plugin library: one device registry for the home, routed to the
//! transport each device speaks.
//!
//! - [`registry`] — the operator's device file (ids, rooms, aliases, kind);
//! - [`lan`] — host policy (LAN only) and a tiny HTTP/1.1 client;
//! - [`kernel`] — calls to other plugins (`mqtt`, `secrets`) + test fake;
//! - [`backend`] — ESPHome / Tasmota over Wi-Fi HTTP, VDP and Zigbee2MQTT
//!   through the `mqtt` plugin;
//! - [`engine`] — the `home_*` actions.

mod assistant;
pub mod backend;
pub mod engine;
pub mod kernel;
pub mod lan;
mod observations;
mod onboarding;
pub mod registry;
