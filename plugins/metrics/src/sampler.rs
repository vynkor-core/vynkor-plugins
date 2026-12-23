use serde::{Deserialize, Serialize};
#[cfg(not(target_os = "macos"))]
use std::fs;

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub id: String,
    pub timestamp_ms: i64,
    pub cpu_load_1: Option<f64>,
    pub mem_total_kb: Option<u64>,
    pub mem_available_kb: Option<u64>,
    pub mem_used_percent: Option<f64>,
    pub disk_total_bytes: Option<u64>,
    pub disk_available_bytes: Option<u64>,
    pub disk_used_percent: Option<f64>,
    pub battery_percent: Option<u8>,
    pub battery_charging: Option<bool>,
}

pub fn sample_now(id: String, timestamp_ms: i64) -> Sample {
    let (cpu_load_1, mem_total_kb, mem_available_kb, mem_used_percent) = sample_cpu_mem();
    let (disk_total_bytes, disk_available_bytes, disk_used_percent) = sample_disk();
    let (battery_percent, battery_charging) = sample_battery();
    Sample {
        id,
        timestamp_ms,
        cpu_load_1,
        mem_total_kb,
        mem_available_kb,
        mem_used_percent,
        disk_total_bytes,
        disk_available_bytes,
        disk_used_percent,
        battery_percent,
        battery_charging,
    }
}

fn sample_cpu_mem() -> (Option<f64>, Option<u64>, Option<u64>, Option<f64>) {
    let (total, avail) = memory();
    let used_percent = match (total, avail) {
        (Some(t), Some(a)) if t > 0 => Some((t.saturating_sub(a) as f64 / t as f64) * 100.0),
        _ => None,
    };
    (load_1(), total, avail, used_percent)
}

#[cfg(not(target_os = "macos"))]
fn load_1() -> Option<f64> {
    fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
}

/// Total and available memory in KiB.
#[cfg(not(target_os = "macos"))]
fn memory() -> (Option<u64>, Option<u64>) {
    let Ok(text) = fs::read_to_string("/proc/meminfo") else {
        return (None, None);
    };
    let field = |name: &str| {
        text.lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
    };
    (field("MemTotal:"), field("MemAvailable:"))
}

#[cfg(target_os = "macos")]
fn load_1() -> Option<f64> {
    let mut load = [0f64; 1];
    // SAFETY: the buffer holds the one value asked for.
    (unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } == 1).then_some(load[0])
}

/// Total and available memory in KiB. Available is what the system can hand
/// out without swapping: free pages and inactive ones, close to what
/// `MemAvailable` means on Linux.
#[cfg(target_os = "macos")]
// libc points to the mach2 crate for these; two calls are not worth it
#[allow(deprecated)]
fn memory() -> (Option<u64>, Option<u64>) {
    let mut total = 0u64;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `total` and `len` describe one u64, which hw.memsize is.
    let ok = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut total as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } == 0;
    // SAFETY: a plain C struct for which all zeroes is a valid value.
    let mut vm: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `count` is the size of `vm` in the units the call expects.
    let (code, page) = unsafe {
        (
            libc::host_statistics64(
                libc::mach_host_self(),
                libc::HOST_VM_INFO64,
                (&mut vm as *mut libc::vm_statistics64).cast(),
                &mut count,
            ),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    let available = (code == 0 && page > 0)
        .then(|| (u64::from(vm.free_count) + u64::from(vm.inactive_count)) * page as u64 / 1024);
    (ok.then_some(total / 1024), available)
}

fn sample_disk() -> (Option<u64>, Option<u64>, Option<f64>) {
    // SAFETY: a plain C struct for which all zeroes is a valid value.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path is a C string and `stat` outlives the call.
    if unsafe { libc::statvfs(c"/".as_ptr(), &mut stat) } != 0 {
        return (None, None, None);
    }
    // f_frsize is the unit of the block counts; f_bsize is only the preferred
    // transfer size and is 256 times larger on macOS
    let unit = stat.f_frsize as u64;
    #[allow(clippy::unnecessary_cast)] // 32-bit on macOS, 64-bit on Linux
    let (total, avail) = (stat.f_blocks as u64 * unit, stat.f_bavail as u64 * unit);
    let used_percent =
        (total > 0).then(|| (total.saturating_sub(avail) as f64 / total as f64) * 100.0);
    (Some(total), Some(avail), used_percent)
}

/// `pmset -g batt`; a desktop Mac prints no battery line.
#[cfg(target_os = "macos")]
fn sample_battery() -> (Option<u8>, Option<bool>) {
    std::process::Command::new("/usr/bin/pmset")
        .args(["-g", "batt"])
        .output()
        .ok()
        .and_then(|o| parse_pmset(&String::from_utf8_lossy(&o.stdout)))
        .map_or((None, None), |(p, c)| (Some(p), Some(c)))
}

/// ` -InternalBattery-0 (id=1) 87%; discharging; 4:23 remaining`
#[cfg(any(target_os = "macos", test))]
fn parse_pmset(text: &str) -> Option<(u8, bool)> {
    let line = text.lines().find(|l| l.contains("InternalBattery"))?;
    let mut parts = line.split(';');
    let percent = parts
        .next()?
        .split_whitespace()
        .last()?
        .strip_suffix('%')?
        .parse()
        .ok()?;
    let state = parts.next()?.trim();
    Some((percent, matches!(state, "charging" | "finishing charge")))
}

#[cfg(not(target_os = "macos"))]
fn sample_battery() -> (Option<u8>, Option<bool>) {
    // try /sys/class/power_supply/BAT*/capacity and status
    let base = "/sys/class/power_supply";
    let entries = fs::read_dir(base).ok();
    if let Some(dir) = entries {
        for entry in dir.flatten() {
            let p = entry.path();
            let cap_path = p.join("capacity");
            if cap_path.exists() {
                let cap = fs::read_to_string(&cap_path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u8>().ok());
                let charging = fs::read_to_string(p.join("status"))
                    .ok()
                    .map(|s| s.trim().to_lowercase() == "charging");
                return (cap, charging);
            }
        }
    }
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn this_machine_reports_load_memory_and_disk() {
        let s = sample_now("1".into(), 1);
        assert!(s.cpu_load_1.is_some_and(|l| l >= 0.0));
        let (total, avail) = (s.mem_total_kb.unwrap(), s.mem_available_kb.unwrap());
        assert!(avail > 0 && avail < total, "{avail} of {total}");
        // more than 256 MiB and less than a petabyte: the units are right
        assert!(total > 256 * 1024);
        let disk = s.disk_total_bytes.unwrap();
        assert!((1 << 28..1 << 50).contains(&disk), "{disk}");
        assert!((0.0..=100.0).contains(&s.disk_used_percent.unwrap()));
    }

    #[test]
    fn pmset_lines() {
        let battery = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t87%; discharging; 4:23 remaining present: true\n";
        assert_eq!(parse_pmset(battery), Some((87, false)));
        let charging = " -InternalBattery-0 (id=1)\t12%; charging; (no estimate) present: true";
        assert_eq!(parse_pmset(charging), Some((12, true)));
        assert_eq!(parse_pmset("Now drawing from 'AC Power'\n"), None);
    }

    #[test]
    fn sample_does_not_panic() {
        let s = sample_now("1".into(), 123);
        assert_eq!(s.id, "1");
        // at least timestamp set, other fields optional
        assert_eq!(s.timestamp_ms, 123);
    }
}
