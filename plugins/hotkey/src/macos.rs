//! Global shortcuts on macOS through Carbon's `RegisterEventHotKey`: the
//! only public way that needs no permission and reports press and release.
//!
//! Carbon delivers its events to the main thread, so the binary gives that
//! thread to [`run_main_loop`] and moves everything else to another one. The
//! two sides talk through the same channels as the portal backend.

use std::ffi::c_void;
use std::sync::mpsc::{self as std_mpsc, TryRecvError};
use std::sync::{Mutex, OnceLock};

use tokio::sync::mpsc;
use vynkor_mac_native::keys::key_code;

use crate::portal::{PortalEvent, PortalHandle, Rebind};

type Ref = *mut c_void;

const KEYBOARD_CLASS: u32 = u32::from_be_bytes(*b"keyb");
const HOTKEY_PRESSED: u32 = 5;
const HOTKEY_RELEASED: u32 = 6;
const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const TYPE_HOTKEY_ID: u32 = u32::from_be_bytes(*b"hkid");
const SIGNATURE: u32 = u32::from_be_bytes(*b"VYNK");
const ALREADY_TAKEN: i32 = -9878;

const CMD: u32 = 1 << 8;
const SHIFT: u32 = 1 << 9;
const OPTION: u32 = 1 << 11;
const CONTROL: u32 = 1 << 12;

/// The loop is woken for every rebind; this only bounds a lost wake-up.
const LOOP_STEP_S: f64 = 0.5;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct HotKeyId {
    signature: u32,
    id: u32,
}

#[repr(C)]
struct EventTypeSpec {
    class: u32,
    kind: u32,
}

type Handler = extern "C" fn(Ref, Ref, *mut c_void) -> i32;

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn GetEventDispatcherTarget() -> Ref;
    fn GetMainEventLoop() -> Ref;
    fn QuitEventLoop(event_loop: Ref) -> i32;
    fn ReceiveNextEvent(
        count: usize,
        list: *const EventTypeSpec,
        timeout: f64,
        pull: u8,
        out: *mut Ref,
    ) -> i32;
    fn SendEventToEventTarget(event: Ref, target: Ref) -> i32;
    fn ReleaseEvent(event: Ref);
    fn GetEventKind(event: Ref) -> u32;
    fn GetEventParameter(
        event: Ref,
        name: u32,
        wanted: u32,
        actual: *mut u32,
        size: usize,
        actual_size: *mut usize,
        out: *mut c_void,
    ) -> i32;
    fn InstallEventHandler(
        target: Ref,
        handler: Handler,
        count: usize,
        list: *const EventTypeSpec,
        data: *mut c_void,
        out: *mut Ref,
    ) -> i32;
    fn RegisterEventHotKey(
        code: u32,
        modifiers: u32,
        id: HotKeyId,
        target: Ref,
        options: u32,
        out: *mut Ref,
    ) -> i32;
    fn UnregisterEventHotKey(key: Ref) -> i32;
}

/// `LOGO+SHIFT+space` to a key code and Carbon modifiers.
pub fn parse_trigger(trigger: &str) -> Result<(u16, u32), String> {
    let mut modifiers = 0;
    let mut code = None;
    for part in trigger.split('+') {
        modifiers |= match part {
            "CTRL" => CONTROL,
            "LOGO" => CMD,
            "ALT" => OPTION,
            "SHIFT" => SHIFT,
            key => {
                code = Some(
                    key_code(key).ok_or_else(|| format!("'{key}' is not a key macOS can bind"))?,
                );
                0
            }
        };
    }
    let code = code.ok_or_else(|| format!("trigger '{trigger}' has no key"))?;
    Ok((code, modifiers))
}

struct Loop {
    commands: std_mpsc::Receiver<Rebind>,
    keys: Vec<Ref>,
}

/// What the event handler needs: names by hot key number.
struct Shared {
    names: Mutex<Vec<String>>,
    events: mpsc::Sender<PortalEvent>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();
static HANDLE: Mutex<Option<PortalHandle>> = Mutex::new(None);

extern "C" fn on_hotkey(_next: Ref, event: Ref, _data: *mut c_void) -> i32 {
    let mut id = HotKeyId::default();
    // SAFETY: `event` is live during the callback; `id` has the asked type.
    let (status, kind) = unsafe {
        (
            GetEventParameter(
                event,
                DIRECT_OBJECT,
                TYPE_HOTKEY_ID,
                std::ptr::null_mut(),
                std::mem::size_of::<HotKeyId>(),
                std::ptr::null_mut(),
                (&mut id as *mut HotKeyId).cast(),
            ),
            GetEventKind(event),
        )
    };
    if status == 0 && id.signature == SIGNATURE {
        if let Some(shared) = SHARED.get() {
            let names = shared.names.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(binding) = names.get(id.id as usize) {
                // never block the main thread; the channel holds 64 events
                let _ = shared.events.try_send(PortalEvent {
                    binding: binding.clone(),
                    pressed: kind == HOTKEY_PRESSED,
                });
            }
        }
    }
    0
}

impl Loop {
    fn apply(&mut self, triggers: &[(String, String)]) -> Result<(), String> {
        for key in self.keys.drain(..) {
            // SAFETY: registered by us and dropped from the list right here.
            unsafe { UnregisterEventHotKey(key) };
        }
        let shared = SHARED.get().ok_or("shortcuts are not running")?;
        let mut names = shared.names.lock().unwrap_or_else(|e| e.into_inner());
        names.clear();
        let mut failed = Vec::new();
        for (binding, trigger) in triggers {
            let (code, modifiers) = match parse_trigger(trigger) {
                Ok(v) => v,
                Err(e) => {
                    failed.push(format!("{binding}: {e}"));
                    continue;
                }
            };
            let id = HotKeyId {
                signature: SIGNATURE,
                id: names.len() as u32,
            };
            let mut key: Ref = std::ptr::null_mut();
            // SAFETY: called on the main thread; `key` receives the reference.
            let status = unsafe {
                RegisterEventHotKey(
                    code.into(),
                    modifiers,
                    id,
                    GetEventDispatcherTarget(),
                    0,
                    &mut key,
                )
            };
            match status {
                0 => {
                    self.keys.push(key);
                    names.push(binding.clone());
                }
                ALREADY_TAKEN => failed.push(format!(
                    "{binding}: {trigger} is already used by another app"
                )),
                code => failed.push(format!("{binding}: macOS refused {trigger} ({code})")),
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(failed.join("; "))
        }
    }
}

/// Take the running backend. `None` when the main thread has no loop, as in
/// tests, or when it was taken already.
pub fn take_handle() -> Option<PortalHandle> {
    HANDLE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Run `work` on its own thread and serve shortcuts on this one, which must
/// be the main thread. Returns when `work` does.
pub fn run_main_loop(work: impl FnOnce() + Send + 'static) {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<Rebind>(8);
    let (events_tx, events_rx) = mpsc::channel::<PortalEvent>(64);
    let (to_main, commands) = std_mpsc::channel::<Rebind>();
    let _ = SHARED.set(Shared {
        names: Mutex::new(Vec::new()),
        events: events_tx,
    });
    *HANDLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(PortalHandle { cmd_tx, events_rx });

    let types = [HOTKEY_PRESSED, HOTKEY_RELEASED].map(|kind| EventTypeSpec {
        class: KEYBOARD_CLASS,
        kind,
    });
    // SAFETY: main thread; the handler is a plain function that lives forever.
    let status = unsafe {
        InstallEventHandler(
            GetEventDispatcherTarget(),
            on_hotkey,
            types.len(),
            types.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        eprintln!("[hotkey] macOS refused the shortcut handler ({status})");
        *HANDLE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    std::thread::spawn(move || {
        while let Some(rebind) = cmd_rx.blocking_recv() {
            if to_main.send(rebind).is_err() {
                return;
            }
            // SAFETY: documented as the way to wake a loop from elsewhere.
            unsafe { QuitEventLoop(GetMainEventLoop()) };
        }
    });
    let worker = std::thread::spawn(work);

    let mut state = Loop {
        commands,
        keys: Vec::new(),
    };
    let mut connected = true;
    while !worker.is_finished() {
        while connected {
            match state.commands.try_recv() {
                Ok(rebind) => {
                    let result = state.apply(&rebind.triggers);
                    let _ = rebind.reply.send(result);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => connected = false,
            }
        }
        let mut event: Ref = std::ptr::null_mut();
        // SAFETY: main thread; an event is released after it is dispatched.
        unsafe {
            if ReceiveNextEvent(0, std::ptr::null(), LOOP_STEP_S, 1, &mut event) == 0 {
                SendEventToEventTarget(event, GetEventDispatcherTarget());
                ReleaseEvent(event);
            }
        }
    }
    let _ = state.apply(&[]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bindings::normalize_trigger;

    #[test]
    fn triggers_become_carbon_codes() {
        let parse = |s: &str| parse_trigger(&normalize_trigger(s).unwrap());
        assert_eq!(parse("Super+Shift+Space").unwrap(), (49, CMD | SHIFT));
        assert_eq!(parse("ctrl+alt+x").unwrap(), (7, CONTROL | OPTION));
        assert_eq!(parse("Cmd+F8").is_ok(), normalize_trigger("Cmd+F8").is_ok());
        assert_eq!(parse("Ctrl+PageUp").unwrap().0, 116);
        let e = parse("Ctrl+VolumeUp").unwrap_err();
        assert!(e.contains("XF86AudioRaiseVolume"), "{e}");
    }

    #[test]
    fn without_a_main_loop_there_is_no_backend() {
        assert!(take_handle().is_none());
    }
}
