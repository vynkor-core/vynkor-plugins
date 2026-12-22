//! macOS spawn-wiring over the shared [`CommandRunner`] seam: `pmset` for
//! battery, `osascript` for volume, all argv-only; private frameworks for the
//! lock and the backlight, looked up at run time.
//! The output parsers live in the non-gated `macos_parse` so Linux CI
//! tests them; only these thin impls are macOS-only.

use std::ffi::{c_void, CStr};
use std::mem::size_of;
use std::sync::Arc;

use async_trait::async_trait;

use crate::backends::{Battery, Brightness, SessionLock, Volume, VolumeStatus};
use crate::error::SystemError;
use crate::macos_parse::{parse_pmset_batt, parse_volume_settings};
use crate::request::MuteMode;
use crate::runner::CommandRunner;

const CGSESSION: &str =
    "/System/Library/CoreServices/Menu Extras/User.menu/Contents/Resources/CGSession";

pub struct MacosBattery {
    runner: Arc<dyn CommandRunner>,
}

impl MacosBattery {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }
}

#[async_trait]
impl Battery for MacosBattery {
    async fn status(&self) -> Result<crate::backends::BatteryStatus, SystemError> {
        let out = self
            .runner
            .run("pmset", &["-g", "batt"])
            .await
            .map_err(|e| SystemError::Backend(format!("pmset failed: {e}")))?;
        if !out.ok {
            return Err(SystemError::Backend(format!(
                "pmset exited nonzero: {}",
                out.stderr.trim()
            )));
        }
        parse_pmset_batt(&out.stdout).ok_or_else(|| {
            SystemError::Backend(format!("no battery in pmset output: {:?}", out.stdout))
        })
    }
}

pub struct MacosVolume {
    runner: Arc<dyn CommandRunner>,
}

impl MacosVolume {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }

    async fn osascript(&self, script: &str) -> Result<String, SystemError> {
        let out = self
            .runner
            .run("osascript", &["-e", script])
            .await
            .map_err(|e| SystemError::Backend(format!("osascript failed: {e}")))?;
        if !out.ok {
            return Err(SystemError::Backend(format!(
                "osascript exited nonzero: {}",
                out.stderr.trim()
            )));
        }
        Ok(out.stdout)
    }
}

#[async_trait]
impl Volume for MacosVolume {
    async fn get(&self) -> Result<VolumeStatus, SystemError> {
        let stdout = self.osascript("get volume settings").await?;
        parse_volume_settings(&stdout)
            .ok_or_else(|| SystemError::Backend(format!("unparseable volume settings: {stdout:?}")))
    }

    async fn set(&self, percent: u8) -> Result<VolumeStatus, SystemError> {
        self.osascript(&format!("set volume output volume {percent}"))
            .await?;
        self.get().await
    }

    async fn mute(&self, mode: MuteMode) -> Result<VolumeStatus, SystemError> {
        let muted = match mode {
            MuteMode::On => true,
            MuteMode::Off => false,
            // AppleScript has no toggle — read, then write the inverse.
            MuteMode::Toggle => !self.get().await?.muted,
        };
        self.osascript(&format!("set volume output muted {muted}"))
            .await?;
        self.get().await
    }
}

pub struct MacosLock {
    runner: Arc<dyn CommandRunner>,
}

impl MacosLock {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }
}

#[async_trait]
impl SessionLock for MacosLock {
    async fn lock(&self) -> Result<(), SystemError> {
        // what the menu item "Lock Screen" calls
        if let Some(lock) =
            symbol::<unsafe extern "C" fn() -> i32>(LOGIN, c"SACLockScreenImmediate")
        {
            // SAFETY: the function takes nothing and returns a status.
            if unsafe { lock() } == 0 {
                return Ok(());
            }
        }
        // systems before macOS 13 still have the old helper
        if std::path::Path::new(CGSESSION).exists() {
            let out = self.runner.run(CGSESSION, &["-suspend"]).await;
            if out.is_ok_and(|o| o.ok) {
                return Ok(());
            }
        }
        // locks as soon as the "require password" setting says so
        let out = self
            .runner
            .run("pmset", &["displaysleepnow"])
            .await
            .map_err(|e| SystemError::Backend(format!("pmset failed: {e}")))?;
        if !out.ok {
            return Err(SystemError::Backend(format!(
                "could not lock the screen: {}",
                out.stderr.trim()
            )));
        }
        Ok(())
    }
}

const LOGIN: &CStr = c"/System/Library/PrivateFrameworks/login.framework/login";
const DISPLAY_SERVICES: &CStr =
    c"/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices";

/// A function of a private framework, or `None` when this macOS lacks it.
/// Neither locking nor brightness has a public API.
///
/// `T` must be the function's `extern "C"` pointer type.
fn symbol<T: Copy>(library: &CStr, name: &CStr) -> Option<T> {
    assert_eq!(size_of::<T>(), size_of::<*mut c_void>());
    // SAFETY: both names are C strings; the library stays loaded for good.
    let found = unsafe {
        let handle = libc::dlopen(library.as_ptr(), libc::RTLD_LAZY);
        if handle.is_null() {
            return None;
        }
        libc::dlsym(handle, name.as_ptr())
    };
    // SAFETY: a non-null address of the size of `T`, whose type the caller
    // vouches for.
    (!found.is_null()).then(|| unsafe { std::mem::transmute_copy(&found) })
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGGetActiveDisplayList(max: u32, list: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayIsBuiltin(display: u32) -> u32;
}

/// The built-in display's backlight. External monitors take their brightness
/// over DDC, which macOS does not offer to apps.
pub struct MacosBrightness {
    display: u32,
    read: unsafe extern "C" fn(u32, *mut f32) -> i32,
    write: unsafe extern "C" fn(u32, f32) -> i32,
}

impl MacosBrightness {
    pub fn detect() -> Option<Self> {
        let mut list = [0u32; 16];
        let mut count = 0u32;
        // SAFETY: `list` holds as many entries as the call is told.
        let display = unsafe {
            if CGGetActiveDisplayList(list.len() as u32, list.as_mut_ptr(), &mut count) != 0 {
                return None;
            }
            *list[..(count as usize).min(list.len())]
                .iter()
                .find(|d| CGDisplayIsBuiltin(**d) != 0)?
        };
        let found = Self {
            display,
            read: symbol(DISPLAY_SERVICES, c"DisplayServicesGetBrightness")?,
            write: symbol(DISPLAY_SERVICES, c"DisplayServicesSetBrightness")?,
        };
        found.level().is_ok().then_some(found)
    }

    fn level(&self) -> Result<u8, SystemError> {
        let mut level = 0f32;
        // SAFETY: the function writes one float for a display that exists.
        match unsafe { (self.read)(self.display, &mut level) } {
            0 => Ok((level.clamp(0.0, 1.0) * 100.0).round() as u8),
            e => Err(SystemError::Backend(format!(
                "macOS did not report the brightness ({e})"
            ))),
        }
    }
}

#[async_trait]
impl Brightness for MacosBrightness {
    async fn get(&self) -> Result<u8, SystemError> {
        self.level()
    }

    async fn set(&self, percent: u8) -> Result<u8, SystemError> {
        // zero switches the backlight off, and nobody could see how to undo it
        let level = f32::from(percent.clamp(1, 100)) / 100.0;
        // SAFETY: takes a display that exists and a level from 0 to 1.
        match unsafe { (self.write)(self.display, level) } {
            0 => self.level(),
            e => Err(SystemError::Backend(format!(
                "macOS did not change the brightness ({e})"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_functions_still_exist() {
        assert!(
            symbol::<unsafe extern "C" fn() -> i32>(LOGIN, c"SACLockScreenImmediate").is_some()
        );
        assert!(symbol::<unsafe extern "C" fn(u32, f32) -> i32>(
            DISPLAY_SERVICES,
            c"DisplayServicesSetBrightness"
        )
        .is_some());
        assert!(symbol::<*mut c_void>(LOGIN, c"NoSuchFunction").is_none());
        assert!(symbol::<*mut c_void>(c"/no/such/library", c"x").is_none());
    }

    #[tokio::test]
    async fn brightness_reads_back_where_there_is_a_display() {
        // headless Macs and desktops have no built-in display
        if let Some(b) = MacosBrightness::detect() {
            let now = b.get().await.unwrap();
            assert!(b.set(now).await.unwrap().abs_diff(now) <= 2);
        }
    }
}
