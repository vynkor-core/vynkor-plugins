//! The real macOS tools. Run on a Mac with `--ignored`; the screenshot tests
//! need the Screen Recording permission.
#![cfg(target_os = "macos")]

use std::sync::Arc;

use capture_plugin::record::{self, RecordState};
use capture_plugin::spawner::{RealSpawner, Spawner};
use capture_plugin::{ocr, screenshot, session};
use serde_json::json;

fn use_temp_dir() {
    let dir = std::env::temp_dir().join("vynkor-capture-live");
    std::env::set_var(capture_plugin::paths::DIR_ENV, dir);
}

#[test]
fn status_names_the_mac_tools() {
    let s = session::build_status_report();
    assert_eq!(s.session_type, "macos");
    assert_eq!(s.screenshot_backend, Some("screencapture"));
    assert_eq!(s.record_backend, Some("screencapture"));
    assert!(s.ocr_available && !s.portal_available);
}

#[tokio::test]
#[ignore = "captures the screen"]
async fn screenshot_and_region() {
    use_temp_dir();
    let full = screenshot::capture_screenshot(&RealSpawner, &json!({}))
        .await
        .unwrap();
    println!("{full}");
    assert!(full["width"].as_u64().unwrap() > 100);
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let part = screenshot::capture_screenshot(
        &RealSpawner,
        &json!({"region": {"x": 0, "y": 0, "w": 100, "h": 50}}),
    )
    .await
    .unwrap();
    println!("{part}");
    // twice as many pixels on a Retina display
    let (w, h) = (
        part["width"].as_u64().unwrap(),
        part["height"].as_u64().unwrap(),
    );
    assert!(w == 2 * h && (w == 100 || w == 200), "{w}x{h}");
}

#[tokio::test]
#[ignore = "records the screen"]
async fn recording_gives_a_movie() {
    use_temp_dir();
    let state = Arc::new(RecordState::new());
    let spawner: Arc<dyn Spawner> = Arc::new(RealSpawner);
    let started = record::start(Arc::clone(&state), spawner, &json!({}))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    let done = record::stop(&state, &json!({"recording_id": started["recording_id"]}))
        .await
        .unwrap();
    println!("{done}");
    let path = done["path"].as_str().unwrap();
    assert!(path.ends_with(".mov"), "{path}");
    let bytes = std::fs::read(path).unwrap();
    assert!(bytes.len() > 1000);
    // a finished movie has its index; a killed recorder leaves none
    assert!(bytes.windows(4).any(|w| w == b"moov"));
}

#[tokio::test]
#[ignore = "runs text recognition"]
async fn text_is_read_from_an_image() {
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/ocr-ru-en.png");
    let v = ocr::capture_ocr(&RealSpawner, &json!({"path": fixture, "lang": "rus+eng"}))
        .await
        .unwrap();
    let text = v["text"].as_str().unwrap();
    println!("{text}");
    assert!(text.contains("Vynkor") && text.contains("Привет"), "{text}");
}
