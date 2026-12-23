//! `a11y` plugin library: read and operate application UIs through the
//! AT-SPI accessibility bus — the same tree screen readers use.
//!
//! - [`model`] — node ids, AT-SPI states/roles, errors;
//! - [`bus`] — the [`bus::Bus`] trait, its zbus implementation and a test fake;
//! - [`handler`] — the `a11y_*` actions (tree walks with node/time budgets).

pub mod bus;
pub mod handler;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod model;
