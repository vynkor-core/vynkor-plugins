//! macOS windows through the Accessibility API.
//!
//! The window server lists which applications have windows (no permission
//! needed); everything else is asked of the application itself and needs the
//! Accessibility permission. macOS has no public API for Spaces, so
//! `move_to_workspace` is not supported and windows of other Spaces are only
//! listed once the user switches to them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use vynkor_mac_native::ax::{AxError, Element};
use vynkor_mac_native::objc2::rc::Retained;
use vynkor_mac_native::objc2::runtime::{AnyClass, AnyObject};
use vynkor_mac_native::objc2::{class, msg_send};
use vynkor_mac_native::{permission, windows, Rect};

use crate::backend::Backend;
use crate::model::{Window, WindowError};

/// Entering or leaving full screen is animated.
const FULLSCREEN_WAIT: Duration = Duration::from_millis(100);
const FULLSCREEN_STEPS: u32 = 25;
/// Terminals and others snap their size to whole rows.
const FRAME_SLACK: f64 = 24.0;

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

/// Frames windows had before they were maximized, to put them back.
type Frames = Arc<Mutex<HashMap<String, Rect>>>;

#[derive(Default)]
pub struct MacWindows {
    before: Frames,
}

fn ax_err(e: AxError) -> WindowError {
    match e {
        AxError::Gone => WindowError::NotFound("the window was closed".into()),
        AxError::Unsupported => {
            WindowError::NotSupported("this window does not allow the change".into())
        }
        e => WindowError::Backend(e.to_string()),
    }
}

/// The part of each display that the menu bar and the Dock leave free, in
/// top-left coordinates. AppKit counts from the bottom of the main display.
fn work_areas() -> Vec<Rect> {
    let screens: Option<&'static AnyClass> = AnyClass::get(c"NSScreen");
    if screens.is_none() {
        return Vec::new();
    }
    // SAFETY: documented AppKit getters; the returned array and its items
    // are retained for as long as they are used.
    unsafe {
        let list: Option<Retained<AnyObject>> = msg_send![class!(NSScreen), screens];
        let Some(list) = list else { return Vec::new() };
        let count: usize = msg_send![&*list, count];
        let mut out = Vec::with_capacity(count);
        let mut main_height = 0.0;
        for i in 0..count {
            let screen: Retained<AnyObject> = msg_send![&*list, objectAtIndex: i];
            let frame: Rect = msg_send![&*screen, frame];
            let free: Rect = msg_send![&*screen, visibleFrame];
            if i == 0 {
                main_height = frame.size.height;
            }
            out.push(Rect::new(
                free.origin.x,
                main_height - free.origin.y - free.size.height,
                free.size.width,
                free.size.height,
            ));
        }
        out
    }
}

fn area_for(frame: &Rect, areas: &[Rect]) -> Option<Rect> {
    areas
        .iter()
        .find(|a| a.contains(frame.center()))
        .or(areas.first())
        .copied()
}

fn list_blocking() -> Result<Vec<Window>, WindowError> {
    if !permission::accessibility(false) {
        return Err(WindowError::Backend(permission::ACCESSIBILITY_HELP.into()));
    }
    let server = windows::list(false);
    let front: Vec<u32> = windows::list(true).iter().map(|w| w.id).collect();
    let front_pid = windows::front_pid();
    let areas = work_areas();
    let mut apps: Vec<(i32, String)> = Vec::new();
    for w in &server {
        if !apps.iter().any(|(pid, _)| *pid == w.pid) {
            apps.push((w.pid, w.app.clone()));
        }
    }
    let mut out = Vec::new();
    for (pid, app) in apps {
        let element = Element::application(pid);
        // a hung or vanished application must not hide the others
        let Ok(list) = element.elements("AXWindows") else {
            continue;
        };
        let focused = (front_pid == Some(pid))
            .then(|| element.element("AXFocusedWindow"))
            .flatten()
            .and_then(|w| w.window_id());
        for w in list {
            let Some(id) = w.window_id() else { continue };
            let frame = w.frame();
            out.push(Window {
                id: id.to_string(),
                app: app.clone(),
                title: w.string("AXTitle").unwrap_or_default(),
                pid: u32::try_from(pid).ok(),
                workspace: None,
                focused: focused == Some(id),
                floating: false,
                fullscreen: w.boolean("AXFullScreen").unwrap_or(false),
                maximized: frame.is_some_and(|f| {
                    area_for(&f, &areas).is_some_and(|a| f.close_to(&a, FRAME_SLACK))
                }),
                minimized: w.boolean("AXMinimized").unwrap_or(false),
                focus_rank: front
                    .iter()
                    .position(|x| *x == id)
                    .and_then(|i| u32::try_from(i).ok()),
            });
        }
    }
    Ok(out)
}

/// The application and the window element behind a listed window.
fn find(w: &Window) -> Result<(Element, Element), WindowError> {
    let gone = || WindowError::NotFound(format!("window {} is gone", w.id));
    let pid = w.pid.and_then(|p| i32::try_from(p).ok()).ok_or_else(gone)?;
    let app = Element::application(pid);
    let window = app
        .elements("AXWindows")
        .map_err(ax_err)?
        .into_iter()
        .find(|x| x.window_id().is_some_and(|id| id.to_string() == w.id))
        .ok_or_else(gone)?;
    Ok((app, window))
}

fn raise(app: &Element, window: &Element) -> Result<(), WindowError> {
    if window.boolean("AXMinimized") == Some(true) {
        window.set_bool("AXMinimized", false).map_err(ax_err)?;
    }
    let _ = window.set_bool("AXMain", true);
    window.perform("AXRaise").map_err(ax_err)?;
    app.set_bool("AXFrontmost", true).map_err(ax_err)
}

fn close_blocking(w: &Window) -> Result<(), WindowError> {
    let (_, window) = find(w)?;
    window
        .element("AXCloseButton")
        .ok_or_else(|| WindowError::NotSupported("this window has no close button".into()))?
        .perform("AXPress")
        .map_err(ax_err)
}

fn maximize_blocking(w: &Window, on: bool, before: &Frames) -> Result<(), WindowError> {
    let (_, window) = find(w)?;
    let frame = window
        .frame()
        .ok_or_else(|| WindowError::NotSupported("this window has no frame".into()))?;
    let area = area_for(&frame, &work_areas())
        .ok_or_else(|| WindowError::Backend("no display found".into()))?;
    let mut before = before.lock().expect("frame store poisoned");
    let target = if on {
        if frame.close_to(&area, FRAME_SLACK) {
            return Ok(());
        }
        before.insert(w.id.clone(), frame);
        area
    } else {
        // maximized before the plugin saw it: a centered, smaller window
        before.remove(&w.id).unwrap_or(Rect::new(
            area.origin.x + area.size.width * 0.125,
            area.origin.y + area.size.height * 0.125,
            area.size.width * 0.75,
            area.size.height * 0.75,
        ))
    };
    window.set_frame(target).map_err(ax_err)
}

fn fullscreen_blocking(w: &Window, on: bool) -> Result<(), WindowError> {
    let (_, window) = find(w)?;
    window.set_bool("AXFullScreen", on).map_err(ax_err)?;
    for _ in 0..FULLSCREEN_STEPS {
        if window.boolean("AXFullScreen") == Some(on) {
            return Ok(());
        }
        std::thread::sleep(FULLSCREEN_WAIT);
    }
    Err(WindowError::Backend(
        "the window did not change its full screen state".into(),
    ))
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, WindowError> + Send + 'static,
) -> Result<T, WindowError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| WindowError::Backend(e.to_string()))?
}

#[async_trait]
impl Backend for MacWindows {
    fn name(&self) -> &'static str {
        "macos"
    }

    async fn list(&self) -> Result<Vec<Window>, WindowError> {
        blocking(list_blocking).await
    }

    async fn focus(&self, w: &Window) -> Result<(), WindowError> {
        let w = w.clone();
        blocking(move || {
            let (app, window) = find(&w)?;
            raise(&app, &window)
        })
        .await
    }

    async fn close(&self, w: &Window) -> Result<(), WindowError> {
        let w = w.clone();
        blocking(move || close_blocking(&w)).await
    }

    async fn minimize(&self, w: &Window) -> Result<(), WindowError> {
        let w = w.clone();
        blocking(move || find(&w)?.1.set_bool("AXMinimized", true).map_err(ax_err)).await
    }

    async fn restore(&self, w: &Window) -> Result<(), WindowError> {
        self.focus(w).await
    }

    async fn set_maximized(&self, w: &Window, on: bool) -> Result<(), WindowError> {
        let (w, before) = (w.clone(), Arc::clone(&self.before));
        blocking(move || maximize_blocking(&w, on, &before)).await
    }

    async fn set_fullscreen(&self, w: &Window, on: bool) -> Result<(), WindowError> {
        let w = w.clone();
        blocking(move || fullscreen_blocking(&w, on)).await
    }

    async fn move_to_workspace(&self, _w: &Window, _workspace: &str) -> Result<(), WindowError> {
        Err(WindowError::NotSupported(
            "macOS gives apps no way to move windows between Spaces".into(),
        ))
    }

    async fn details(&self) -> Value {
        let allowed = permission::accessibility(false);
        let mut v = json!({ "accessibility": allowed, "workspaces": false });
        if !allowed {
            v["reason"] = json!(permission::ACCESSIBILITY_HELP);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_display_under_the_window_is_used() {
        let areas = [
            Rect::new(0.0, 25.0, 1440.0, 800.0),
            Rect::new(1440.0, 0.0, 1920.0, 1080.0),
        ];
        let on_second = Rect::new(1500.0, 100.0, 400.0, 300.0);
        assert_eq!(area_for(&on_second, &areas), Some(areas[1]));
        let off_screen = Rect::new(-5000.0, 0.0, 10.0, 10.0);
        assert_eq!(area_for(&off_screen, &areas), Some(areas[0]));
        assert_eq!(area_for(&on_second, &[]), None);
    }

    #[test]
    fn displays_report_a_work_area() {
        // true on every Mac with a logged-in session, CI runners included
        assert!(work_areas().iter().all(|a| a.size.width > 0.0));
    }

    /// Drives a real TextEdit window; needs the Accessibility permission.
    #[tokio::test]
    #[ignore = "opens an application"]
    async fn live_window_round_trip() {
        let dir = std::env::temp_dir().join("vynkor-window-live.txt");
        std::fs::write(&dir, "vynkor").unwrap();
        std::process::Command::new("open")
            .args(["-a", "TextEdit"])
            .arg(&dir)
            .status()
            .unwrap();
        let mac = MacWindows::default();
        let mut found = None;
        for _ in 0..40 {
            found = mac
                .list()
                .await
                .unwrap()
                .into_iter()
                .find(|w| w.app == "TextEdit" && w.title.contains("vynkor-window-live"));
            if found.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let w = found.expect("TextEdit window listed");
        let state = |id: String| async move {
            MacWindows::default()
                .list()
                .await
                .unwrap()
                .into_iter()
                .find(|x| x.id == id)
                .unwrap()
        };
        mac.focus(&w).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(state(w.id.clone()).await.focused, "focused");
        mac.set_maximized(&w, true).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(state(w.id.clone()).await.maximized, "maximized");
        mac.set_maximized(&w, false).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!state(w.id.clone()).await.maximized, "restored");
        mac.minimize(&w).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert!(state(w.id.clone()).await.minimized, "minimized");
        mac.restore(&w).await.unwrap();
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert!(!state(w.id.clone()).await.minimized, "back");
        mac.close(&w).await.unwrap();
    }
}
