//! `browser` plugin library.
//!
//! Three processes cooperate:
//!
//! ```text
//! kernel ⇄ browser (this plugin) ⇄ unix socket ⇄ browser-native-host ⇄ stdio ⇄ extension
//! ```
//!
//! The kernel spawns `browser`, which holds the JWT and listens on a
//! per-user unix socket ([`socket_path`]). The browser spawns
//! `browser-native-host` when the extension calls `connectNative`; the host
//! only relays frames, so it needs no kernel credentials.
//!
//! - [`framing`] — native messaging framing (u32 length + JSON);
//! - [`relay`] — the native host's stdio ⇄ socket relay;
//! - [`bridge`] — the plugin side: one extension connection, request ids;
//! - [`request`] — action params → bridge ops;
//! - [`install`] — native messaging host manifests per browser.

pub mod bridge;
pub mod framing;
pub mod install;
pub mod relay;
pub mod request;

use std::path::PathBuf;

/// Operator override for the socket path (both binaries read it).
pub const SOCKET_ENV: &str = "BROWSER_PLUGIN_SOCKET";
/// Native messaging host name, as registered with the browsers.
pub const HOST_NAME: &str = "dev.vynkor.browser";
/// Chrome id of the bundled extension (fixed by its manifest `key`).
pub const CHROME_EXTENSION_ID: &str = "jjkmjdhlaklpfofnbldbaobfhhndhafn";
/// Firefox id of the bundled extension (`browser_specific_settings.gecko.id`).
pub const FIREFOX_EXTENSION_ID: &str = "browser@vynkor.dev";

/// `$BROWSER_PLUGIN_SOCKET`, else `$XDG_RUNTIME_DIR/vyn-browser.sock`, else
/// a per-uid path in /tmp. The browser-spawned host and the kernel-spawned
/// plugin both run as the user, so they agree on it.
pub fn socket_path() -> PathBuf {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    if let Some(p) = env(SOCKET_ENV) {
        return PathBuf::from(p);
    }
    if let Some(rt) = env("XDG_RUNTIME_DIR") {
        return PathBuf::from(rt).join("vyn-browser.sock");
    }
    let uid = std::fs::metadata("/proc/self").map(|m| {
        use std::os::unix::fs::MetadataExt;
        m.uid()
    });
    PathBuf::from(format!("/tmp/vyn-browser-{}.sock", uid.unwrap_or(0)))
}
