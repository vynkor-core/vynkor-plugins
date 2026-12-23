//! Presses a real shortcut on a Mac. The main thread has to serve Carbon, so
//! this test has no harness. It needs the Accessibility permission to press
//! the keys (listening needs none) and says so when it is missing.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    use hotkey_plugin::{macos, portal};
    use std::time::Duration;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventCreateKeyboardEvent(
            source: *const std::ffi::c_void,
            key: u16,
            down: bool,
        ) -> *mut std::ffi::c_void;
        fn CGEventSetFlags(event: *mut std::ffi::c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut std::ffi::c_void);
    }

    let failed = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let out = failed.clone();
    macos::run_main_loop(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result: Result<(), String> = runtime.block_on(async {
            let mut handle = macos::take_handle().ok_or("no backend")?;
            let bind = |triggers: Vec<(String, String)>| {
                let tx = handle.cmd_tx.clone();
                async move {
                    let (reply, done) = tokio::sync::oneshot::channel();
                    tx.send(portal::Rebind { triggers, reply })
                        .await
                        .map_err(|e| e.to_string())?;
                    tokio::time::timeout(Duration::from_secs(5), done)
                        .await
                        .map_err(|_| "rebind timed out".to_string())?
                        .map_err(|e| e.to_string())?
                }
            };
            let one = |t: &str| vec![("ptt".to_string(), t.to_string())];
            if bind(one("CTRL+XF86AudioPlay")).await.is_ok() {
                return Err("a key macOS lacks was accepted".into());
            }
            bind(one("CTRL+ALT+SHIFT+F9")).await?;
            println!("registered");
            if !vynkor_mac_native::permission::accessibility(false) {
                println!("skipped pressing: no Accessibility permission");
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            for down in [true, false] {
                // SAFETY: a null source is allowed; the event is only posted.
                unsafe {
                    let e = CGEventCreateKeyboardEvent(std::ptr::null(), 101, down);
                    CGEventSetFlags(e, (1 << 17) | (1 << 18) | (1 << 19) | (1 << 23));
                    CGEventPost(0, e);
                }
                let got = tokio::time::timeout(Duration::from_secs(5), handle.events_rx.recv())
                    .await
                    .map_err(|_| format!("no event for down={down}"))?
                    .ok_or("channel closed")?;
                if got.binding != "ptt" || got.pressed != down {
                    return Err(format!("wrong event: {got:?}"));
                }
            }
            println!("pressed and released");
            bind(Vec::new()).await
        });
        *out.lock().unwrap() = result.err();
    });
    let failed = failed.lock().unwrap().take();
    if let Some(e) = failed {
        eprintln!("carbon test failed: {e}");
        std::process::exit(1);
    }
}
