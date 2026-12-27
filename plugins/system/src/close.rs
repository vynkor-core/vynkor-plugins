use crate::error::SystemError;
use rustix::process::{self, Pid, PidfdFlags, Signal};
use std::{collections::HashSet, fs};

fn refused() -> SystemError {
    SystemError::Backend(
        "cannot safely close this process; choose your own unprotected app from a fresh sys_top"
            .into(),
    )
}
fn verify(
    pid: i32,
    name: &str,
    uid: u32,
    status: &str,
    exe: &str,
    mut current: i32,
    mut parent: impl FnMut(i32) -> Option<i32>,
) -> Result<(), SystemError> {
    let mut seen = HashSet::new();
    while current > 0 {
        if pid == current || !seen.insert(current) {
            return Err(refused());
        }
        if current == 1 {
            break;
        }
        current = parent(current).filter(|n| *n >= 0).ok_or_else(refused)?;
    }
    let ids: Vec<_> = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .ok_or_else(refused)?
        .split_whitespace()
        .collect();
    let protected = |s: &str| {
        matches!(
            s,
            "vyn" | "vynkor" | "vynkor-kernel" | "vynkor_kernel" | "kernel"
        )
    };
    if pid <= 1
        || ids.len() != 4
        || ids.iter().any(|n| n.parse() != Ok(uid))
        || protected(name)
        || protected(exe)
    {
        return Err(refused());
    }
    Ok(())
}

fn check_name(comm: &str, name: &str) -> Result<(), SystemError> {
    if comm.strip_suffix('\n') == Some(name) {
        Ok(())
    } else {
        Err(refused())
    }
}

pub fn close(pid: i32, name: &str) -> Result<serde_json::Value, SystemError> {
    // Pin before reading /proc. An exited process leaves an inert fd even
    // if another process takes its number during the checks.
    let target = Pid::from_raw(pid).ok_or_else(refused)?;
    let fd = process::pidfd_open(target, PidfdFlags::empty()).map_err(|_| refused())?;
    let read = |pid, field: &str| {
        fs::read_to_string(format!("/proc/{pid}/{field}")).map_err(|_| refused())
    };
    let exe = fs::read_link(format!("/proc/{pid}/exe")).map_err(|_| refused())?;
    let exe = exe
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(refused)?
        .trim_end_matches(" (deleted)");
    verify(
        pid,
        name,
        process::getuid().as_raw(),
        &read(pid, "status")?,
        exe,
        std::process::id() as i32,
        |p| {
            read(p, "status")
                .ok()?
                .lines()
                .find_map(|l| l.strip_prefix("PPid:"))?
                .trim()
                .parse()
                .ok()
        },
    )?;
    check_name(&read(pid, "comm")?, name)?;
    process::pidfd_send_signal(fd, Signal::TERM).map_err(|_| refused())?;
    Ok(serde_json::json!({"pid":pid,"signal":"SIGTERM"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_protected_and_foreign() {
        assert!(check_name("app\n", "app").is_ok());
        assert!(check_name("other\n", "app").is_err());
        let check = |pid, name, uid, exe| {
            verify(pid, name, uid, "Uid: 42 42 42 42", exe, 10, |x| Some(x - 1))
        };
        assert!(check(11, "app", 42, "app").is_ok());
        for pid in [1, 8, 10] {
            assert!(check(pid, "app", 42, "app").is_err())
        }
        assert!(check(11, "app", 41, "app").is_err());
        assert!(check(11, "app", 42, "vyn").is_err());
        assert!(check(11, "vynkor", 42, "app").is_err());
    }
}
