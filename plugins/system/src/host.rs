use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};

#[derive(Default, serde::Serialize)]
struct Program {
    name: String,
    pids: Vec<u32>,
    cpu_percent: f32,
    memory_bytes: u64,
}

fn rank(
    rows: impl Iterator<Item = (String, u32, f32, u64)>,
    cpu: bool,
    limit: usize,
) -> Vec<Program> {
    let mut groups = BTreeMap::new();
    for (name, pid, usage, memory) in rows {
        let group = groups.entry(name.clone()).or_insert_with(|| Program {
            name,
            ..Default::default()
        });
        group.pids.push(pid);
        group.cpu_percent += usage;
        group.memory_bytes = group.memory_bytes.saturating_add(memory);
    }
    let mut programs: Vec<_> = groups.into_values().collect();
    programs.sort_by(|a, b| {
        if cpu {
            b.cpu_percent.total_cmp(&a.cpu_percent)
        } else {
            b.memory_bytes.cmp(&a.memory_bytes)
        }
    });
    programs.truncate(limit);
    for p in &mut programs {
        p.pids.sort_unstable()
    }
    programs
}

pub async fn top(cpu: bool, limit: usize) -> Value {
    let mut sys = System::new();
    let sample = ProcessRefreshKind::nothing().with_cpu().with_memory();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, sample);
    tokio::time::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL).await;
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, sample);
    let rows = sys
        .processes()
        .values()
        .filter(|p| p.thread_kind().is_none())
        .map(|p| {
            (
                p.name().to_string_lossy().into_owned(),
                p.pid().as_u32(),
                p.cpu_usage(),
                p.memory(),
            )
        });
    json!({"programs":rank(rows,cpu,limit)})
}

fn real_disk(device: &str, fs: &str) -> bool {
    (device.starts_with("/dev/") || fs == "zfs")
        && !device.starts_with("/dev/loop")
        && !device.starts_with("/dev/ram")
        && !matches!(
            fs,
            "tmpfs"
                | "devtmpfs"
                | "overlay"
                | "squashfs"
                | "proc"
                | "sysfs"
                | "devfs"
                | "cgroup"
                | "cgroup2"
        )
}
fn disk_rows(
    mounts: impl Iterator<Item = (String, String, String, u64, u64, Option<u64>)>,
) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for (device, mount, filesystem, total, free, id) in mounts {
        if total == 0 || !real_disk(&device, &filesystem) {
            continue;
        }
        // Device numbers also collapse aliases such as /dev/mapper and /dev/dm-*.
        if !seen.insert(id.map(|n| n.to_string()).unwrap_or_else(|| device.clone())) {
            continue;
        }
        rows.push(json!({
            "device":device,"mount":mount,"filesystem":filesystem,
            "total":total,"free":free,"used":total.saturating_sub(free)
        }));
    }
    rows
}

pub fn disks() -> Value {
    use std::os::unix::fs::MetadataExt;
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let mut mounts: Vec<_> = disks.list().iter().collect();
    mounts.sort_by_key(|d| d.mount_point().as_os_str().len());
    let rows = disk_rows(mounts.into_iter().map(|d| {
        let device = d.name().to_string_lossy().into_owned();
        let id = device
            .starts_with("/dev/")
            .then(|| std::fs::metadata(d.name()).ok())
            .flatten()
            .map(|m| m.rdev())
            .filter(|id| *id != 0);
        (
            device,
            d.mount_point().to_string_lossy().into_owned(),
            d.file_system().to_string_lossy().into_owned(),
            d.total_space(),
            d.available_space(),
            id,
        )
    }));
    json!({"disks":rows})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grouped_before_limiting() {
        let rows = [
            ("a".into(), 9, 4., 10),
            ("b".into(), 5, 7., 50),
            ("a".into(), 2, 4., 10),
        ];
        let top = rank(rows.clone().into_iter(), true, 1);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].pids, [2, 9]);
        assert_eq!(top[0].memory_bytes, 20);
        assert_eq!(rank(rows.into_iter(), false, 1)[0].name, "b");
    }
    #[test]
    fn duplicate_device_is_counted_once() {
        let rows = disk_rows(
            ["/dev/dm-0", "/dev/mapper/root"]
                .into_iter()
                .map(|dev| (dev.into(), "/".into(), "ext4".into(), 100, 23, Some(3))),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["used"], 77);
    }
    #[test]
    fn skips_virtual_mounts() {
        assert!(real_disk("/dev/mapper/root", "ext4"));
        for (dev, fs) in [
            ("tmpfs", "tmpfs"),
            ("proc", "proc"),
            ("/dev/loop2", "squashfs"),
            ("overlay", "overlay"),
        ] {
            assert!(!real_disk(dev, fs))
        }
    }
}
