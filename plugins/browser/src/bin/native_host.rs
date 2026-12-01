//! `browser-native-host`: spawned by the browser for the vynkor extension's
//! `connectNative("dev.vynkor.browser")`. Relays native-messaging frames on
//! stdio to the `browser` plugin's unix socket and back. Holds no kernel
//! credentials and interprets nothing beyond "is this JSON".
//!
//! Browsers pass the caller's origin (Chrome) or manifest path + extension
//! id (Firefox) as arguments; the browser has already enforced the
//! manifest's allowlist, so they are ignored here.

use browser_plugin::{relay, socket_path};
use tokio::net::UnixStream;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let path = socket_path();
    let stream = match UnixStream::connect(&path).await {
        Ok(s) => s,
        Err(e) => {
            // stderr ends up in the browser's log; the extension sees a
            // disconnect and retries with backoff.
            eprintln!(
                "vynkor browser host: cannot reach {} ({e}); is the browser plugin running?",
                path.display()
            );
            std::process::exit(1);
        }
    };
    let (sr, sw) = stream.into_split();
    if let Err(e) = relay::run(tokio::io::stdin(), tokio::io::stdout(), sr, sw).await {
        eprintln!("vynkor browser host: {e}");
        std::process::exit(1);
    }
}
