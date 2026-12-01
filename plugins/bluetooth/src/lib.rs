//! `bluetooth` plugin library: BlueZ over the system D-Bus.
//!
//! - [`model`] — adapter/device records, errors, device lookup;
//! - [`bluez`] — the [`bluez::Bt`] trait and its D-Bus implementation;
//! - [`handler`] — action logic over any [`bluez::Bt`].

pub mod bluez;
pub mod handler;
pub mod model;
