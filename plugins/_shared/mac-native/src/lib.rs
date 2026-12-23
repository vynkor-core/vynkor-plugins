//! macOS system calls shared by the desktop plugins (`window`, `a11y`,
//! `input`, `hotkey`, `capture`). The crate is empty on every other system.
//!
//! - [`ax`]: a safe wrapper over the Accessibility API (`AXUIElement`);
//! - [`keys`]: key names to virtual key codes;
//! - [`windows`]: the window server's list, which needs no permission;
//! - [`permission`]: what the user granted in System Settings, with the
//!   text a plugin should answer when something is missing.
#![cfg(target_os = "macos")]

pub mod ax;
pub mod keys;
pub mod permission;
pub mod windows;

pub use core_foundation;
pub use objc2;

/// Screen geometry in the window server's coordinates: points, origin at the
/// top left of the main display.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub origin: Point,
    pub size: Size,
}

impl Rect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            origin: Point { x, y },
            size: Size { width, height },
        }
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.origin.x
            && p.x < self.origin.x + self.size.width
            && p.y >= self.origin.y
            && p.y < self.origin.y + self.size.height
    }

    pub fn center(&self) -> Point {
        Point {
            x: self.origin.x + self.size.width / 2.0,
            y: self.origin.y + self.size.height / 2.0,
        }
    }

    /// Same place and size within `slack` points: applications round and
    /// snap the frames they are given.
    pub fn close_to(&self, other: &Rect, slack: f64) -> bool {
        (self.origin.x - other.origin.x).abs() <= slack
            && (self.origin.y - other.origin.y).abs() <= slack
            && (self.size.width - other.size.width).abs() <= slack
            && (self.size.height - other.size.height).abs() <= slack
    }
}

// same memory layout as CGPoint, CGSize and CGRect
unsafe impl objc2::Encode for Point {
    const ENCODING: objc2::Encoding = objc2::Encoding::Struct("CGPoint", &[f64::ENCODING; 2]);
}
unsafe impl objc2::Encode for Size {
    const ENCODING: objc2::Encoding = objc2::Encoding::Struct("CGSize", &[f64::ENCODING; 2]);
}
unsafe impl objc2::Encode for Rect {
    const ENCODING: objc2::Encoding =
        objc2::Encoding::Struct("CGRect", &[Point::ENCODING, Size::ENCODING]);
}
