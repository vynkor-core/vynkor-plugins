//! `connectivity` plugin library: Wi-Fi (NetworkManager) and Bluetooth
//! (BlueZ), both over the system D-Bus, in one plugin.
//!
//! The two backends are independent: a machine without NetworkManager
//! still gets the `bt_*` actions and vice versa.
//!
//! - [`wifi`] — access points, saved profiles, the [`wifi::nm::Nm`] trait;
//!   the plugin never receives, stores or returns a passphrase.
//! - [`bluetooth`] — adapters and devices, the [`bluetooth::bluez::Bt`] trait.
//! - [`status`] — `connectivity_status`, one summary of both.

pub mod status;

pub mod wifi {
    pub mod handler;
    pub mod model;
    pub mod nm;
}

pub mod bluetooth {
    pub mod bluez;
    pub mod handler;
    pub mod model;
}

/// Every action, in `plugin.json` order.
pub fn actions() -> Vec<&'static str> {
    let mut v = vec![status::ACTION];
    v.extend(wifi::handler::ACTIONS);
    v.extend(bluetooth::handler::ACTIONS);
    v
}
