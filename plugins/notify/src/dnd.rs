use serde::Deserialize;
use serde_json::{json, Value};
use std::{fs, io::ErrorKind, path::Path};

use crate::inbox;

const FILE: &str = "dnd.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    until_ms: Option<u64>,
    duration_ms: Option<u64>,
    #[serde(default)]
    off: bool,
}

fn load(path: &Path) -> Result<Option<u64>, String> {
    match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("invalid focus state: {e}"))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("could not read focus state: {error}")),
    }
}

fn update(path: &Path, request: Request, now: u64) -> Result<Value, String> {
    let until = match (request.until_ms, request.duration_ms, request.off) {
        (Some(until), None, false) if until > now => Some(until),
        (None, Some(duration), false) if (1..=86_400_000).contains(&duration) => {
            Some(now.checked_add(duration).ok_or("focus deadline overflow")?)
        }
        (None, None, true) => None,
        (None, None, false) => return Ok(status(load(path)?, now)),
        _ => {
            return Err("provide a future until_ms, duration_ms (1..86400000), or off: true".into())
        }
    };
    let bytes = serde_json::to_vec(&until).map_err(|e| e.to_string())?;
    inbox::atomic_write(path, &bytes)?;
    Ok(status(until, now))
}

fn status(until: Option<u64>, now: u64) -> Value {
    let active_until = until.filter(|until| *until > now);
    json!({"active": active_until.is_some(), "until_ms": active_until})
}

pub fn active() -> Result<bool, String> {
    if std::env::var_os("NOTIFY_PLUGIN_DATA_DIR").is_none()
        && std::env::var_os("VYN_DATA_DIR").is_none()
    {
        return Ok(false);
    }
    let until = load(&inbox::data_dir()?.join(FILE))?;
    Ok(until.is_some_and(|until| until > inbox::unix_millis()))
}

pub fn handle(params: &[u8]) -> Result<Vec<u8>, String> {
    let request =
        serde_json::from_slice(params).map_err(|e| format!("invalid focus request: {e}"))?;
    let outcome = update(
        &inbox::data_dir()?.join(FILE),
        request,
        inbox::unix_millis(),
    )?;
    serde_json::to_vec(&outcome).map_err(|e| e.to_string())
}

#[test]
fn focus_is_persistent_and_expires_at_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE);
    let request = |until_ms, off| Request {
        until_ms,
        duration_ms: None,
        off,
    };
    assert_eq!(
        update(&path, request(None, false), 10).unwrap()["active"],
        false
    );
    assert!(update(&path, request(Some(10), false), 10).is_err());
    assert!(update(&path, request(Some(20), true), 10).is_err());
    assert_eq!(
        update(&path, request(Some(20), false), 10).unwrap()["active"],
        true
    );
    assert_eq!(
        update(&path, request(None, false), 19).unwrap()["until_ms"],
        20
    );
    assert_eq!(
        update(&path, request(None, false), 20).unwrap()["active"],
        false
    );
    assert_eq!(
        update(&path, request(None, true), 11).unwrap()["until_ms"],
        Value::Null
    );
    assert_eq!(load(&path).unwrap(), None);
}
