//! The window server's list. It works without any permission, except that
//! titles of other applications' windows need screen recording access.

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;

use crate::Rect;

const ON_SCREEN_ONLY: u32 = 1;
const EXCLUDE_DESKTOP: u32 = 1 << 4;

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> CFArrayRef;
    fn CGRectMakeWithDictionaryRepresentation(dict: CFDictionaryRef, rect: *mut Rect) -> bool;
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServerWindow {
    pub id: u32,
    pub pid: i32,
    /// Localized application name, e.g. "Safari".
    pub app: String,
    pub frame: Rect,
    pub on_screen: bool,
}

/// Ordinary application windows (layer 0), front to back. With `on_screen`,
/// only those visible in the current Space.
pub fn list(on_screen: bool) -> Vec<ServerWindow> {
    let option = EXCLUDE_DESKTOP | if on_screen { ON_SCREEN_ONLY } else { 0 };
    // SAFETY: the call returns a new array (or null) of dictionaries that we own.
    let array: CFArray<CFDictionary<CFString, CFType>> = unsafe {
        let raw = CGWindowListCopyWindowInfo(option, 0);
        if raw.is_null() {
            return Vec::new();
        }
        CFArray::wrap_under_create_rule(raw)
    };
    let mut known: Vec<(i32, bool)> = Vec::new();
    array
        .iter()
        .filter_map(|d| parse(&d))
        .filter(|w| match known.iter().find(|(pid, _)| *pid == w.pid) {
            Some((_, yes)) => *yes,
            None => {
                let yes = has_interface(w.pid);
                known.push((w.pid, yes));
                yes
            }
        })
        .collect()
}

/// False for helpers that macOS runs on behalf of an application. The one
/// behind "Open" and "Save" panels owns a window and calls itself by the name
/// of the application it serves, so it would show up as a twin.
fn has_interface(pid: i32) -> bool {
    use objc2::{class, msg_send, rc::autoreleasepool, runtime::AnyObject};
    const PROHIBITED: isize = 2;
    autoreleasepool(|_| {
        // SAFETY: documented AppKit calls; the object lives as long as the pool.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
            if app.is_null() {
                // a bare program with a window, not an app bundle
                return true;
            }
            let policy: isize = msg_send![app, activationPolicy];
            policy != PROHIBITED
        }
    })
}

/// The process whose window is in front.
pub fn front_pid() -> Option<i32> {
    list(true).first().map(|w| w.pid)
}

fn number(d: &CFDictionary<CFString, CFType>, key: &str) -> Option<i64> {
    d.find(CFString::new(key))?.downcast::<CFNumber>()?.to_i64()
}

fn parse(d: &CFDictionary<CFString, CFType>) -> Option<ServerWindow> {
    if number(d, "kCGWindowLayer")? != 0 {
        return None;
    }
    let mut frame = Rect::default();
    let bounds = d
        .find(CFString::new("kCGWindowBounds"))?
        .downcast::<CFDictionary>()?;
    // SAFETY: `bounds` is a live dictionary and `frame` has CGRect's layout.
    if !unsafe { CGRectMakeWithDictionaryRepresentation(bounds.as_concrete_TypeRef(), &mut frame) }
    {
        return None;
    }
    Some(ServerWindow {
        id: u32::try_from(number(d, "kCGWindowNumber")?).ok()?,
        pid: i32::try_from(number(d, "kCGWindowOwnerPID")?).ok()?,
        app: d
            .find(CFString::new("kCGWindowOwnerName"))
            .and_then(|v| v.downcast::<CFString>())
            .map(|s| s.to_string())
            .unwrap_or_default(),
        frame,
        on_screen: number(d, "kCGWindowIsOnscreen").is_some_and(|v| v != 0)
            || d.find(CFString::new("kCGWindowIsOnscreen"))
                .and_then(|v| v.downcast::<core_foundation::boolean::CFBoolean>())
                .is_some_and(bool::from),
    })
}
