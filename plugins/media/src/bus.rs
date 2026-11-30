//! Session-bus connection that also works inside the kernel's plugin
//! sandbox — see `vynkor-dbus-connect` (`plugins/_shared/dbus-connect`),
//! which holds the handshake this plugin's BUG-5 fix introduced.

use zbus::Connection;

pub async fn session() -> Result<Connection, String> {
    vynkor_dbus_connect::session()
        .await
        .map_err(|e| format!("ERR_MEDIA_BUS_UNAVAILABLE: {e}"))
}
