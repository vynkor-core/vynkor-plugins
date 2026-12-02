//! `connectivity_status`: Wi-Fi and Bluetooth in one call.
//!
//! Each side is queried independently; a missing or failing backend shows
//! up as `{"error": ...}` on its side instead of failing the whole call.

use std::time::Duration;

use serde_json::{json, Value};

use crate::bluetooth::bluez::Bt;
use crate::bluetooth::handler as bt_handler;
use crate::wifi::handler as wifi_handler;
use crate::wifi::nm::Nm;

pub const ACTION: &str = "connectivity_status";

fn side<E: std::fmt::Display>(r: Result<Value, E>) -> Value {
    r.unwrap_or_else(|e| json!({ "error": e.to_string() }))
}

/// Backends are `Err(message)` when they could not be reached at startup.
pub async fn status(nm: Result<&dyn Nm, String>, bt: Result<&dyn Bt, String>) -> Value {
    let wifi = async {
        match nm {
            Ok(nm) => side(wifi_handler::handle(nm, "wifi_status", b"", Duration::ZERO).await),
            Err(e) => json!({ "error": e }),
        }
    };
    let bluetooth = async {
        match bt {
            Ok(bt) => side(bt_handler::handle(bt, "bt_status", b"", Duration::ZERO).await),
            Err(e) => json!({ "error": e }),
        }
    };
    let (wifi, bluetooth) = tokio::join!(wifi, bluetooth);
    json!({ "wifi": wifi, "bluetooth": bluetooth })
}
