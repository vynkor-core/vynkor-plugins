//! A safe wrapper over `AXUIElement`, the macOS Accessibility API.
//!
//! Every call is a synchronous message to the other application, so callers
//! run them on a blocking thread and each element carries a short timeout.

use std::ffi::c_void;
use std::hash::{Hash, Hasher};

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFEqual, CFGetTypeID, CFHash, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};

use crate::{Point, Rect, Size};

const TIMEOUT_SECS: f32 = 1.5;
const VALUE_POINT: u32 = 1;
const VALUE_SIZE: u32 = 2;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementSetMessagingTimeout(el: CFTypeRef, seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(el: CFTypeRef, name: CFStringRef, out: *mut CFTypeRef) -> i32;
    fn AXUIElementSetAttributeValue(el: CFTypeRef, name: CFStringRef, value: CFTypeRef) -> i32;
    fn AXUIElementIsAttributeSettable(el: CFTypeRef, name: CFStringRef, out: *mut u8) -> i32;
    fn AXUIElementCopyActionNames(el: CFTypeRef, out: *mut CFArrayRef) -> i32;
    fn AXUIElementPerformAction(el: CFTypeRef, name: CFStringRef) -> i32;
    fn AXUIElementGetPid(el: CFTypeRef, pid: *mut i32) -> i32;
    fn AXValueCreate(kind: u32, value: *const c_void) -> CFTypeRef;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> u8;
    // Not in the public headers, but exported since 10.x and the only way to
    // tie an accessibility window to the window server's number.
    fn _AXUIElementGetWindow(el: CFTypeRef, out: *mut u32) -> i32;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AxError {
    /// The permission is off.
    NotAllowed,
    /// The element is gone (its window or application closed).
    Gone,
    /// The element has no such attribute or action.
    Unsupported,
    /// The application did not answer in time.
    Timeout,
    Other(i32),
}

impl AxError {
    fn from_code(code: i32) -> Self {
        match code {
            -25211 => Self::NotAllowed,
            -25202 => Self::Gone,
            -25205 | -25206 | -25208 | -25212 => Self::Unsupported,
            -25204 => Self::Timeout,
            other => Self::Other(other),
        }
    }
}

impl std::fmt::Display for AxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAllowed => f.write_str(crate::permission::ACCESSIBILITY_HELP),
            Self::Gone => f.write_str("the element no longer exists"),
            Self::Unsupported => f.write_str("the application does not support this"),
            Self::Timeout => f.write_str("the application did not answer"),
            Self::Other(c) => write!(f, "accessibility error {c}"),
        }
    }
}

impl std::error::Error for AxError {}

fn check(code: i32) -> Result<(), AxError> {
    if code == 0 {
        Ok(())
    } else {
        Err(AxError::from_code(code))
    }
}

/// One UI element of some application.
#[derive(Clone)]
pub struct Element(CFType);

// SAFETY: an AXUIElement is an immutable, reference-counted token; the API
// itself is a message to another process and may be used from any thread.
unsafe impl Send for Element {}
unsafe impl Sync for Element {}

impl PartialEq for Element {
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: both are live CF objects.
        unsafe { CFEqual(self.0.as_CFTypeRef(), other.0.as_CFTypeRef()) != 0 }
    }
}

impl Eq for Element {}

impl Hash for Element {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // SAFETY: a live CF object.
        state.write_usize(unsafe { CFHash(self.0.as_CFTypeRef()) });
    }
}

impl std::fmt::Debug for Element {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Element(pid {:?})", self.pid())
    }
}

impl Element {
    pub fn application(pid: i32) -> Self {
        // SAFETY: the function returns a new object for any pid.
        Self::owned(unsafe { CFType::wrap_under_create_rule(AXUIElementCreateApplication(pid)) })
    }

    fn owned(raw: CFType) -> Self {
        // SAFETY: a live AXUIElement.
        unsafe { AXUIElementSetMessagingTimeout(raw.as_CFTypeRef(), TIMEOUT_SECS) };
        Self(raw)
    }

    fn from_value(v: &CFType) -> Option<Self> {
        // SAFETY: type ids are plain numbers read from a live object.
        let is_element = unsafe { CFGetTypeID(v.as_CFTypeRef()) == AXUIElementGetTypeID() };
        is_element.then(|| Self::owned(v.clone()))
    }

    fn raw(&self) -> CFTypeRef {
        self.0.as_CFTypeRef()
    }

    pub fn pid(&self) -> Option<i32> {
        let mut pid = 0;
        // SAFETY: `pid` outlives the call.
        check(unsafe { AXUIElementGetPid(self.raw(), &mut pid) })
            .ok()
            .map(|_| pid)
    }

    /// The window server's number of a window element.
    pub fn window_id(&self) -> Option<u32> {
        let mut id = 0;
        // SAFETY: `id` outlives the call.
        check(unsafe { _AXUIElementGetWindow(self.raw(), &mut id) })
            .ok()
            .map(|_| id)
            .filter(|id| *id != 0)
    }

    pub fn attr(&self, name: &str) -> Result<CFType, AxError> {
        let key = CFString::new(name);
        let mut out: CFTypeRef = std::ptr::null();
        // SAFETY: on success `out` holds a new reference that we take over.
        unsafe {
            check(AXUIElementCopyAttributeValue(
                self.raw(),
                key.as_concrete_TypeRef(),
                &mut out,
            ))?;
            if out.is_null() {
                return Err(AxError::Unsupported);
            }
            Ok(CFType::wrap_under_create_rule(out))
        }
    }

    pub fn string(&self, name: &str) -> Option<String> {
        self.attr(name)
            .ok()?
            .downcast::<CFString>()
            .map(|s| s.to_string())
    }

    pub fn boolean(&self, name: &str) -> Option<bool> {
        let v = self.attr(name).ok()?;
        v.downcast::<CFBoolean>()
            .map(bool::from)
            .or_else(|| v.downcast::<CFNumber>()?.to_i64().map(|n| n != 0))
    }

    pub fn number(&self, name: &str) -> Option<f64> {
        self.attr(name).ok()?.downcast::<CFNumber>()?.to_f64()
    }

    pub fn element(&self, name: &str) -> Option<Element> {
        Self::from_value(&self.attr(name).ok()?)
    }

    /// An attribute holding a list of elements, such as `AXChildren`.
    pub fn elements(&self, name: &str) -> Result<Vec<Element>, AxError> {
        let v = match self.attr(name) {
            Ok(v) => v,
            Err(AxError::Unsupported) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let Some(array) = v.downcast::<CFArray>() else {
            return Ok(Vec::new());
        };
        Ok(array
            .iter()
            .filter_map(|p| {
                // SAFETY: the array keeps its items alive; the wrapper retains.
                let item = unsafe { CFType::wrap_under_get_rule(*p as CFTypeRef) };
                Self::from_value(&item)
            })
            .collect())
    }

    pub fn settable(&self, name: &str) -> bool {
        let key = CFString::new(name);
        let mut out = 0u8;
        // SAFETY: `out` outlives the call.
        check(unsafe {
            AXUIElementIsAttributeSettable(self.raw(), key.as_concrete_TypeRef(), &mut out)
        })
        .is_ok()
            && out != 0
    }

    fn set(&self, name: &str, value: &CFType) -> Result<(), AxError> {
        let key = CFString::new(name);
        // SAFETY: both objects are live for the duration of the call.
        check(unsafe {
            AXUIElementSetAttributeValue(
                self.raw(),
                key.as_concrete_TypeRef(),
                value.as_CFTypeRef(),
            )
        })
    }

    pub fn set_bool(&self, name: &str, on: bool) -> Result<(), AxError> {
        self.set(name, &CFBoolean::from(on).as_CFType())
    }

    pub fn set_string(&self, name: &str, text: &str) -> Result<(), AxError> {
        self.set(name, &CFString::new(text).as_CFType())
    }

    fn geometry<T: Default>(&self, name: &str, kind: u32) -> Option<T> {
        let v = self.attr(name).ok()?;
        let mut out = T::default();
        // SAFETY: the type is checked first and `T` has the layout of `kind`
        // (this function is private and only called with matching pairs).
        let ok = unsafe {
            CFGetTypeID(v.as_CFTypeRef()) == AXValueGetTypeID()
                && AXValueGetValue(v.as_CFTypeRef(), kind, (&mut out as *mut T).cast()) != 0
        };
        ok.then_some(out)
    }

    pub fn frame(&self) -> Option<Rect> {
        Some(Rect {
            origin: self.geometry::<Point>("AXPosition", VALUE_POINT)?,
            size: self.geometry::<Size>("AXSize", VALUE_SIZE)?,
        })
    }

    /// Move and resize. The size goes twice: an application may clamp it to
    /// the screen the window is still on before the move.
    pub fn set_frame(&self, r: Rect) -> Result<(), AxError> {
        // SAFETY: the values have the layouts named by the kinds; the created
        // objects are owned by the wrappers.
        let (pos, size) = unsafe {
            (
                CFType::wrap_under_create_rule(AXValueCreate(
                    VALUE_POINT,
                    (&r.origin as *const Point).cast(),
                )),
                CFType::wrap_under_create_rule(AXValueCreate(
                    VALUE_SIZE,
                    (&r.size as *const Size).cast(),
                )),
            )
        };
        let _ = self.set("AXSize", &size);
        self.set("AXPosition", &pos)?;
        self.set("AXSize", &size)
    }

    pub fn actions(&self) -> Vec<String> {
        let mut out: CFArrayRef = std::ptr::null();
        // SAFETY: on success `out` is a new array of strings that we own.
        let array: CFArray<CFString> = unsafe {
            if check(AXUIElementCopyActionNames(self.raw(), &mut out)).is_err() || out.is_null() {
                return Vec::new();
            }
            CFArray::wrap_under_create_rule(out)
        };
        array.iter().map(|s| s.to_string()).collect()
    }

    pub fn perform(&self, action: &str) -> Result<(), AxError> {
        let name = CFString::new(action);
        // SAFETY: both objects are live for the duration of the call.
        check(unsafe { AXUIElementPerformAction(self.raw(), name.as_concrete_TypeRef()) })
    }
}
