//! Where `<account>.session` files live, and keeping them private.
//!
//! A session file is a logged-in Telegram account. The old default was
//! `/tmp`: world-listable, wiped on reboot, and the SQLite file was created
//! with the umask's 0644. Now:
//!
//! - default dir: `$VYN_DATA_DIR/telegram` (the kernel's per-plugin data
//!   dir), else `$XDG_DATA_HOME/vyn/telegram`, else
//!   `~/.local/share/vyn/telegram`; a leading `~/` in an explicit
//!   `TELEGRAM_PLUGIN_SESSION_DIR` is expanded;
//! - a dir the plugin creates is 0700; an existing dir anyone may write to
//!   without the sticky bit is refused (anyone could swap the session);
//! - session files are chmod 0600 after opening;
//! - a session left in `/tmp` by the old default is copied over once, so
//!   upgrading does not log the account out.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const SESSION_DIR_ENV: &str = "TELEGRAM_PLUGIN_SESSION_DIR";
const LEGACY_DIR: &str = "/tmp";

/// `(dir, explicit)` from the environment lookup `env`.
pub fn resolve(env: impl Fn(&str) -> Option<String>) -> (PathBuf, bool) {
    let get = |k: &str| {
        env(k)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let home = get("HOME");
    if let Some(raw) = get(SESSION_DIR_ENV) {
        let expanded = match (raw.strip_prefix("~/"), &home) {
            (Some(rest), Some(h)) => PathBuf::from(h).join(rest),
            _ if raw == "~" => home
                .clone()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(&raw)),
            _ => PathBuf::from(&raw),
        };
        return (expanded, true);
    }
    let dir = if let Some(d) = get("VYN_DATA_DIR") {
        PathBuf::from(d).join("telegram")
    } else if let Some(d) = get("XDG_DATA_HOME") {
        PathBuf::from(d).join("vyn").join("telegram")
    } else if let Some(h) = home {
        PathBuf::from(h).join(".local/share/vyn/telegram")
    } else {
        PathBuf::from(LEGACY_DIR)
    };
    (dir, false)
}

/// Create the dir (0700) or vet an existing one.
pub fn prepare(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod {}: {e}", dir.display()))?;
        return Ok(());
    }
    let mode = std::fs::metadata(dir)
        .map_err(|e| format!("stat {}: {e}", dir.display()))?
        .permissions()
        .mode();
    let world_writable = mode & 0o002 != 0;
    let sticky = mode & 0o1000 != 0;
    if world_writable && !sticky {
        return Err(format!(
            "{} is writable by every user (mode {:o}); anyone could replace a session file — \
             pick a private {SESSION_DIR_ENV}",
            dir.display(),
            mode & 0o7777
        ));
    }
    if mode & 0o077 != 0 {
        eprintln!(
            "[telegram] warning: {} is accessible to other users (mode {:o}); session files are \
             kept 0600, but a private dir (0700) is safer",
            dir.display(),
            mode & 0o7777
        );
    }
    Ok(())
}

/// Copy `/tmp/<id>.session` into the new default dir when the new one does
/// not exist yet. Only for the default dir (an explicit one is the
/// operator's choice) and only files this user owns.
pub fn migrate_legacy(dir: &Path, explicit: bool, account_id: &str) -> Option<PathBuf> {
    if explicit || dir == Path::new(LEGACY_DIR) {
        return None;
    }
    let target = dir.join(format!("{account_id}.session"));
    let legacy = Path::new(LEGACY_DIR).join(format!("{account_id}.session"));
    if target.exists() || !legacy.is_file() {
        return None;
    }
    let mine = {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: no arguments, cannot fail.
        let me = unsafe { libc::geteuid() };
        std::fs::metadata(&legacy)
            .map(|m| m.uid() == me)
            .unwrap_or(false)
    };
    if !mine {
        return None;
    }
    std::fs::copy(&legacy, &target).ok()?;
    let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600));
    Some(legacy)
}

/// Session files carry account auth keys: owner-only.
pub fn restrict_file(path: &Path) {
    if path.exists() {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn resolution_order_and_tilde() {
        assert_eq!(
            resolve(env(&[(SESSION_DIR_ENV, "~/tg"), ("HOME", "/home/u")])),
            (PathBuf::from("/home/u/tg"), true)
        );
        assert_eq!(
            resolve(env(&[(SESSION_DIR_ENV, "/srv/tg")])),
            (PathBuf::from("/srv/tg"), true)
        );
        assert_eq!(
            resolve(env(&[
                ("VYN_DATA_DIR", "/d"),
                ("XDG_DATA_HOME", "/x"),
                ("HOME", "/h")
            ])),
            (PathBuf::from("/d/telegram"), false)
        );
        assert_eq!(
            resolve(env(&[("XDG_DATA_HOME", "/x"), ("HOME", "/h")])).0,
            PathBuf::from("/x/vyn/telegram")
        );
        assert_eq!(
            resolve(env(&[("HOME", "/h")])).0,
            PathBuf::from("/h/.local/share/vyn/telegram")
        );
        assert_eq!(resolve(env(&[])).0, PathBuf::from("/tmp"));
    }

    #[test]
    fn prepare_creates_private_dirs_and_refuses_open_ones() {
        let base = std::env::temp_dir().join(format!("tg-sess-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let fresh = base.join("a/b");
        prepare(&fresh).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let open = base.join("open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(prepare(&open)
            .unwrap_err()
            .contains("writable by every user"));
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o1777)).unwrap();
        prepare(&open).expect("sticky world-writable (like /tmp) is allowed with a warning");

        let f = fresh.join("x.session");
        std::fs::write(&f, b"k").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        restrict_file(&f);
        assert_eq!(
            std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn legacy_migration_only_for_the_default_dir() {
        let base = std::env::temp_dir().join(format!("tg-mig-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let id = format!("vyntest{}", std::process::id());
        let legacy = Path::new("/tmp").join(format!("{id}.session"));
        std::fs::write(&legacy, b"auth").unwrap();
        assert!(
            migrate_legacy(&base, true, &id).is_none(),
            "explicit dir: untouched"
        );
        assert_eq!(
            migrate_legacy(&base, false, &id).as_deref(),
            Some(legacy.as_path())
        );
        let moved = base.join(format!("{id}.session"));
        assert_eq!(std::fs::read(&moved).unwrap(), b"auth");
        assert_eq!(
            std::fs::metadata(&moved).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(migrate_legacy(&base, false, &id).is_none(), "only once");
        std::fs::remove_file(&legacy).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }
}
