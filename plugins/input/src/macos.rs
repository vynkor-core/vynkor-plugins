//! Keyboard and pointer events through Core Graphics. Needs the
//! Accessibility permission; without it macOS drops the events silently,
//! which is why the caller checks first.

use std::ffi::c_void;
use std::time::Duration;

use vynkor_mac_native::keys::key_code;
use vynkor_mac_native::Point;

use crate::backend::Invocation;

type EventRef = *mut c_void;

const HID_TAP: u32 = 0;
const HID_STATE: i32 = 1;
const SCROLL_LINES: u32 = 1;
const CLICK_STATE: u32 = 1;

const MOUSE_MOVED: u32 = 5;
const SHIFT: u64 = 1 << 17;
const CONTROL: u64 = 1 << 18;
const OPTION: u64 = 1 << 19;
const COMMAND: u64 = 1 << 20;
/// Arrows, Home/End and the function row carry this flag on real keyboards,
/// and some applications look at it.
const FUNCTION: u64 = 1 << 23;

/// One event holds up to 20 UTF-16 units.
const TYPE_CHUNK: usize = 20;
const KEY_GAP: Duration = Duration::from_millis(8);

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceCreate(state: i32) -> *mut c_void;
    fn CGEventCreate(source: *mut c_void) -> EventRef;
    fn CGEventCreateKeyboardEvent(source: *mut c_void, key: u16, down: bool) -> EventRef;
    fn CGEventCreateMouseEvent(source: *mut c_void, kind: u32, at: Point, button: u32) -> EventRef;
    // the non-variadic form, public since 10.13
    fn CGEventCreateScrollWheelEvent2(
        source: *mut c_void,
        units: u32,
        wheels: u32,
        w1: i32,
        w2: i32,
        w3: i32,
    ) -> EventRef;
    fn CGEventKeyboardSetUnicodeString(event: EventRef, len: usize, chars: *const u16);
    fn CGEventSetFlags(event: EventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: EventRef, field: u32, value: i64);
    fn CGEventGetLocation(event: EventRef) -> Point;
    fn CGEventPost(tap: u32, event: EventRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(obj: *const c_void);
}

/// An owned event source; events made from it look like hardware input.
struct Source(*mut c_void);

impl Source {
    fn new() -> Result<Self, String> {
        // SAFETY: returns a new object or null.
        let s = unsafe { CGEventSourceCreate(HID_STATE) };
        if s.is_null() {
            Err("macOS refused an event source".into())
        } else {
            Ok(Self(s))
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: created by us and released once.
        unsafe { CFRelease(self.0) }
    }
}

struct Event(EventRef);

impl Event {
    fn new(raw: EventRef) -> Result<Self, String> {
        if raw.is_null() {
            Err("macOS refused to create an event".into())
        } else {
            Ok(Self(raw))
        }
    }

    fn post(&self) {
        // SAFETY: a live event.
        unsafe { CGEventPost(HID_TAP, self.0) }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: created by us and released once.
        unsafe { CFRelease(self.0) }
    }
}

fn flags(code: Option<u16>, modifiers: &[String]) -> u64 {
    let mut f = 0;
    for m in modifiers {
        f |= match m.as_str() {
            "ctrl" => CONTROL,
            "shift" => SHIFT,
            "alt" => OPTION,
            "super" => COMMAND,
            _ => 0,
        };
    }
    if code.is_some_and(|c| c >= 96) {
        f |= FUNCTION;
    }
    f
}

fn press_key(key: &str, modifiers: &[String]) -> Result<(), String> {
    let code = key_code(key);
    let single = key.chars().count() == 1;
    if code.is_none() && !single {
        return Err(format!("no Mac key called '{key}'"));
    }
    let source = Source::new()?;
    let mut flags = flags(code, modifiers);
    // "A" and "plus" are the shifted faces of their keys
    if key == "plus" || (single && key.chars().all(|c| c.is_ascii_uppercase())) {
        flags |= SHIFT;
    }
    for down in [true, false] {
        // SAFETY: `source` is live; the wrapper owns the new event.
        let event =
            Event::new(unsafe { CGEventCreateKeyboardEvent(source.0, code.unwrap_or(0), down) })?;
        // SAFETY: a live event; the buffer outlives the call.
        unsafe {
            CGEventSetFlags(event.0, flags);
            if code.is_none() {
                let units: Vec<u16> = key.encode_utf16().collect();
                CGEventKeyboardSetUnicodeString(event.0, units.len(), units.as_ptr());
            }
        }
        event.post();
        std::thread::sleep(KEY_GAP);
    }
    Ok(())
}

/// Split text into runs that fit one event, never inside a surrogate pair,
/// with every line break on its own (`None`): apps expect a Return key.
fn chunks(text: &str) -> Vec<Option<Vec<u16>>> {
    let mut out = Vec::new();
    let mut run: Vec<u16> = Vec::new();
    for c in text.replace("\r\n", "\n").chars() {
        if c == '\n' {
            if !run.is_empty() {
                out.push(Some(std::mem::take(&mut run)));
            }
            out.push(None);
            continue;
        }
        if run.len() + c.len_utf16() > TYPE_CHUNK {
            out.push(Some(std::mem::take(&mut run)));
        }
        run.extend_from_slice(c.encode_utf16(&mut [0; 2]));
    }
    if !run.is_empty() {
        out.push(Some(run));
    }
    out
}

fn type_text(text: &str) -> Result<(), String> {
    let source = Source::new()?;
    for chunk in chunks(text) {
        let Some(units) = chunk else {
            press_key("Return", &[])?;
            continue;
        };
        for down in [true, false] {
            // SAFETY: `source` is live; the wrapper owns the new event.
            let event = Event::new(unsafe { CGEventCreateKeyboardEvent(source.0, 0, down) })?;
            // SAFETY: a live event; the buffer outlives the call. Flags are
            // cleared so a held modifier does not turn text into shortcuts.
            unsafe {
                CGEventSetFlags(event.0, 0);
                CGEventKeyboardSetUnicodeString(event.0, units.len(), units.as_ptr());
            }
            event.post();
            std::thread::sleep(KEY_GAP);
        }
    }
    Ok(())
}

pub fn pointer() -> Result<Point, String> {
    // SAFETY: a null source is allowed and yields the current state.
    let event = Event::new(unsafe { CGEventCreate(std::ptr::null_mut()) })?;
    // SAFETY: a live event.
    Ok(unsafe { CGEventGetLocation(event.0) })
}

fn move_to(at: Point) -> Result<(), String> {
    let source = Source::new()?;
    // SAFETY: `source` is live; the wrapper owns the new event.
    Event::new(unsafe { CGEventCreateMouseEvent(source.0, MOUSE_MOVED, at, 0) })?.post();
    std::thread::sleep(KEY_GAP);
    Ok(())
}

fn click(button: &str) -> Result<(), String> {
    let (down, up, number) = match button {
        "right" => (3, 4, 1),
        "middle" => (25, 26, 2),
        _ => (1, 2, 0),
    };
    let at = pointer()?;
    let source = Source::new()?;
    for kind in [down, up] {
        // SAFETY: `source` is live; the wrapper owns the new event.
        let event = Event::new(unsafe { CGEventCreateMouseEvent(source.0, kind, at, number) })?;
        // SAFETY: a live event.
        unsafe { CGEventSetIntegerValueField(event.0, CLICK_STATE, 1) };
        event.post();
        std::thread::sleep(KEY_GAP);
    }
    Ok(())
}

fn scroll(steps: i32) -> Result<(), String> {
    let source = Source::new()?;
    // Core Graphics counts up as positive, this plugin counts down. A step is
    // three lines, like one notch of a wheel elsewhere.
    // SAFETY: `source` is live; the wrapper owns the new event.
    Event::new(unsafe {
        CGEventCreateScrollWheelEvent2(source.0, SCROLL_LINES, 1, -steps * 3, 0, 0)
    })?
    .post();
    Ok(())
}

pub fn perform(inv: &Invocation) -> Result<(), String> {
    let int = |i: usize| -> Result<i32, String> {
        inv.args
            .get(i)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| "bad event".to_string())
    };
    match inv.args.first().map(String::as_str) {
        Some("type") => type_text(inv.stdin.as_deref().unwrap_or_default()),
        Some("key") => press_key(
            inv.args.get(1).ok_or("bad event")?,
            inv.args.get(2..).unwrap_or_default(),
        ),
        Some("click") => click(inv.args.get(1).ok_or("bad event")?),
        Some("move") => move_to(Point {
            x: int(1)?.into(),
            y: int(2)?.into(),
        }),
        Some("move-by") => {
            let from = pointer()?;
            move_to(Point {
                x: from.x + f64::from(int(1)?),
                y: from.y + f64::from(int(2)?),
            })
        }
        Some("scroll") => scroll(int(1)?),
        _ => Err("bad event".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{move_to as move_invocation, Tool};
    use crate::keys::parse_combo;

    #[test]
    fn named_keys_have_codes() {
        for k in [
            "enter",
            "esc",
            "tab",
            "space",
            "backspace",
            "delete",
            "up",
            "home",
            "pageup",
            "pagedown",
            "F4",
            "ctrl++",
            "cmd+c",
            "cmd+,",
        ] {
            let c = parse_combo(k).unwrap();
            assert!(key_code(&c.key).is_some(), "{k}");
        }
        assert!(key_code("ж").is_none());
        assert!(press_key("XF86AudioPlay", &[]).is_err());
    }

    #[test]
    fn modifiers_become_flags() {
        let m = ["super".to_string(), "shift".to_string()];
        assert_eq!(flags(Some(8), &m), COMMAND | SHIFT);
        assert_eq!(flags(Some(123), &[]), FUNCTION);
    }

    #[test]
    fn text_is_split_between_characters() {
        let text = format!("{}😀\nконец", "a".repeat(19));
        let parts = chunks(&text);
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0].as_ref().unwrap().len(), 19);
        assert_eq!(parts[1].as_ref().unwrap().len(), 2);
        assert!(parts[2].is_none());
        let back: String = parts
            .iter()
            .map(|p| match p {
                Some(u) => String::from_utf16(u).unwrap(),
                None => "\n".into(),
            })
            .collect();
        assert_eq!(back, text);
    }

    /// Moves the real pointer; needs the Accessibility permission.
    #[test]
    #[ignore = "moves the pointer"]
    fn live_pointer_moves() {
        perform(&move_invocation(Tool::Quartz, 200, 150, false)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let p = pointer().unwrap();
        assert!(
            (p.x - 200.0).abs() < 2.0 && (p.y - 150.0).abs() < 2.0,
            "{p:?}"
        );
        perform(&move_invocation(Tool::Quartz, 30, -20, true)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let q = pointer().unwrap();
        assert!(
            (q.x - 230.0).abs() < 2.0 && (q.y - 130.0).abs() < 2.0,
            "{q:?}"
        );
    }
}
