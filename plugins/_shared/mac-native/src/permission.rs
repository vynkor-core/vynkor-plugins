//! Privacy permissions. macOS attributes them to the application that started
//! the process, so for a plugin run by Vynkor Desktop the user sees and
//! switches "Vynkor" in System Settings.

use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::string::{CFString, CFStringRef};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

pub const ACCESSIBILITY_HELP: &str = "macOS has not allowed Vynkor to control other apps: open \
     System Settings > Privacy & Security > Accessibility, switch Vynkor on and try again";

pub const SCREEN_HELP: &str = "macOS has not allowed Vynkor to record the screen: open System \
     Settings > Privacy & Security > Screen & System Audio Recording, switch Vynkor on, then \
     quit and reopen it";

/// Whether this process may use the Accessibility API and post input events.
/// With `prompt`, macOS shows its own dialog when the answer is no.
pub fn accessibility(prompt: bool) -> bool {
    // SAFETY: the option key is a constant CFString exported by the framework
    // and the dictionary outlives the call.
    unsafe {
        let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
        let options = CFDictionary::from_CFType_pairs(&[(
            key.as_CFType(),
            CFBoolean::from(prompt).as_CFType(),
        )]);
        AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) != 0
    }
}

/// Whether this process may see other applications' windows in a capture.
pub fn screen_capture() -> bool {
    // SAFETY: no arguments, no state.
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// Ask for screen capture access; macOS shows the dialog once per app.
pub fn request_screen_capture() -> bool {
    // SAFETY: no arguments, no state.
    unsafe { CGRequestScreenCaptureAccess() }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Microphone {
    /// Not asked yet: macOS shows its dialog when recording starts, and
    /// delivers silence until the user answers.
    Unknown,
    Denied,
    Allowed,
}

pub const MICROPHONE_HELP: &str = "macOS has not allowed Vynkor to use the microphone: open \
     System Settings > Privacy & Security > Microphone, switch Vynkor on and try again";

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    static AVMediaTypeAudio: *const objc2::runtime::AnyObject;
}

pub fn microphone() -> Microphone {
    use objc2::{class, msg_send};
    // SAFETY: a documented class method; the media type is a constant.
    let status: isize = unsafe {
        msg_send![class!(AVCaptureDevice), authorizationStatusForMediaType: AVMediaTypeAudio]
    };
    match status {
        0 => Microphone::Unknown,
        3 => Microphone::Allowed,
        _ => Microphone::Denied,
    }
}
