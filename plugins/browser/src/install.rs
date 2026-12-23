//! Native messaging host manifests: Chromium-family browsers want
//! `allowed_origins`, Firefox wants `allowed_extensions`, and each looks in
//! its own per-user directory.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::{CHROME_EXTENSION_ID, FIREFOX_EXTENSION_ID, HOST_NAME};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Chromium,
    Firefox,
}

/// (browser, config dir relative to $HOME that proves it's installed,
/// manifest dir relative to $HOME, family).
pub type Target = (&'static str, &'static str, &'static str, Family);

#[cfg(target_os = "macos")]
pub const TARGETS: &[Target] = MAC_TARGETS;
#[cfg(not(target_os = "macos"))]
pub const TARGETS: &[Target] = LINUX_TARGETS;

/// macOS keeps browser data in Application Support.
pub const MAC_TARGETS: &[Target] = &[
    (
        "chrome",
        "Library/Application Support/Google/Chrome",
        "Library/Application Support/Google/Chrome/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "chromium",
        "Library/Application Support/Chromium",
        "Library/Application Support/Chromium/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "brave",
        "Library/Application Support/BraveSoftware/Brave-Browser",
        "Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "edge",
        "Library/Application Support/Microsoft Edge",
        "Library/Application Support/Microsoft Edge/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "vivaldi",
        "Library/Application Support/Vivaldi",
        "Library/Application Support/Vivaldi/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "arc",
        "Library/Application Support/Arc/User Data",
        "Library/Application Support/Arc/User Data/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "firefox",
        "Library/Application Support/Firefox",
        "Library/Application Support/Mozilla/NativeMessagingHosts",
        Family::Firefox,
    ),
];

pub const LINUX_TARGETS: &[Target] = &[
    (
        "chrome",
        ".config/google-chrome",
        ".config/google-chrome/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "chromium",
        ".config/chromium",
        ".config/chromium/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "brave",
        ".config/BraveSoftware/Brave-Browser",
        ".config/BraveSoftware/Brave-Browser/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "edge",
        ".config/microsoft-edge",
        ".config/microsoft-edge/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "vivaldi",
        ".config/vivaldi",
        ".config/vivaldi/NativeMessagingHosts",
        Family::Chromium,
    ),
    (
        "firefox",
        ".mozilla",
        ".mozilla/native-messaging-hosts",
        Family::Firefox,
    ),
];

pub fn manifest(family: Family, host_path: &Path, extra_ids: &[String]) -> Value {
    let base = json!({
        "name": HOST_NAME,
        "description": "vynkor browser plugin bridge",
        "path": host_path.display().to_string(),
        "type": "stdio",
    });
    let mut m = base;
    match family {
        Family::Chromium => {
            let ids = std::iter::once(CHROME_EXTENSION_ID.to_string())
                .chain(extra_ids.iter().filter(|i| is_chrome_id(i)).cloned());
            m["allowed_origins"] = json!(ids
                .map(|i| format!("chrome-extension://{i}/"))
                .collect::<Vec<_>>());
        }
        Family::Firefox => {
            let ids = std::iter::once(FIREFOX_EXTENSION_ID.to_string())
                .chain(extra_ids.iter().filter(|i| i.contains('@')).cloned());
            m["allowed_extensions"] = json!(ids.collect::<Vec<_>>());
        }
    }
    m
}

/// Chrome ids are 32 chars of a-p.
pub fn is_chrome_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// Write the manifest for every installed browser (or into `only`).
/// Returns the files written.
pub fn install(
    home: &Path,
    host_path: &Path,
    extra_ids: &[String],
    only: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    if !host_path.is_absolute() {
        return Err("native host path must be absolute".into());
    }
    let mut written = Vec::new();
    for (name, probe, dir, family) in TARGETS {
        if let Some(o) = only {
            if o != *name {
                continue;
            }
        } else if !home.join(probe).is_dir() {
            continue;
        }
        let dir = home.join(dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let file = dir.join(format!("{HOST_NAME}.json"));
        let body =
            serde_json::to_string_pretty(&manifest(*family, host_path, extra_ids)).expect("json");
        std::fs::write(&file, body + "\n").map_err(|e| format!("write {}: {e}", file.display()))?;
        written.push(file);
    }
    if written.is_empty() {
        return Err(
            "no supported browser profile found under $HOME (pass --browser NAME to force one)"
                .into(),
        );
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_system_knows_the_same_main_browsers() {
        for name in ["chrome", "chromium", "brave", "edge", "vivaldi", "firefox"] {
            for list in [MAC_TARGETS, LINUX_TARGETS] {
                assert!(list.iter().any(|t| t.0 == name), "{name}");
            }
        }
        assert!(MAC_TARGETS.iter().all(|t| t.2.starts_with("Library/")));
    }

    #[test]
    fn manifests_per_family() {
        let p = Path::new("/opt/vyn/browser-native-host");
        let extra = vec![
            "abcdefghijklmnopabcdefghijklmnop".to_string(),
            "x@y".into(),
            "bogus".into(),
        ];
        let c = manifest(Family::Chromium, p, &extra);
        assert_eq!(c["name"], HOST_NAME);
        assert_eq!(c["type"], "stdio");
        assert_eq!(
            c["allowed_origins"],
            json!([
                format!("chrome-extension://{CHROME_EXTENSION_ID}/"),
                "chrome-extension://abcdefghijklmnopabcdefghijklmnop/"
            ])
        );
        let f = manifest(Family::Firefox, p, &extra);
        assert_eq!(
            f["allowed_extensions"],
            json!([FIREFOX_EXTENSION_ID, "x@y"])
        );
        assert!(f.get("allowed_origins").is_none());
    }

    #[test]
    fn installs_only_for_present_browsers_or_the_forced_one() {
        let home = tempfile::tempdir().unwrap();
        let of = |name: &str| TARGETS.iter().find(|t| t.0 == name).unwrap();
        std::fs::create_dir_all(home.path().join(of("chromium").1)).unwrap();
        let p = Path::new("/x/browser-native-host");
        let w = install(home.path(), p, &[], None).unwrap();
        assert_eq!(
            w,
            vec![home
                .path()
                .join(of("chromium").2)
                .join("dev.vynkor.browser.json")]
        );
        let w = install(home.path(), p, &[], Some("firefox")).unwrap();
        assert_eq!(
            w[0],
            home.path()
                .join(of("firefox").2)
                .join("dev.vynkor.browser.json")
        );
        let empty = tempfile::tempdir().unwrap();
        assert!(install(empty.path(), p, &[], None).is_err());
        assert!(install(home.path(), Path::new("rel"), &[], None).is_err());
    }
}
