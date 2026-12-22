use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::providers::AppEntry;

pub(crate) fn scan_apps(dirs: &[PathBuf], include_hidden: bool) -> Vec<AppEntry> {
    let mut bundles = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        bundles.extend(paths);
    }

    let mut ids = HashSet::new();
    bundles
        .iter()
        .filter_map(|path| read_app(path))
        .filter(|app| include_hidden || !app.hidden)
        .filter(|app| ids.insert(app.id.to_ascii_lowercase()))
        .collect()
}

fn read_app(path: &Path) -> Option<AppEntry> {
    if !path.is_absolute() || !path.extension().is_some_and(|ext| ext == "app") {
        return None;
    }
    // Skip symlinked bundles so scanning a configured directory cannot
    // register an executable outside that directory through a symlink.
    if !path.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let plist = path.join("Contents/Info.plist");
    let out = Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
        .arg(plist)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let id = std::str::from_utf8(&out.stdout).ok()?.trim();
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
    {
        return None;
    }
    let name = path.file_stem()?.to_str()?.to_owned();
    Some(AppEntry {
        id: id.to_owned(),
        hidden: name.starts_with('.'),
        name,
        provider: "desktop".to_owned(),
        exec: None,
        path: path.to_path_buf(),
        terminal: false,
        working_dir: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_bundle_id_in_an_application_folder() {
        let dir = tempfile::tempdir().unwrap();
        let contents = dir.path().join("Test App.app/Contents");
        std::fs::create_dir_all(&contents).unwrap();
        std::fs::write(
            contents.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.vynkor.test</string>
</dict></plist>"#,
        )
        .unwrap();
        let apps = scan_apps(&[dir.path().to_path_buf()], false);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, "dev.vynkor.test");
        assert_eq!(apps[0].name, "Test App");
    }
}
