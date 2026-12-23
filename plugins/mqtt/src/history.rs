//! Bounded snapshots of received VDP telemetry.
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{unix_secs, TelemetryPoint};

pub const RETENTION_ENV: &str = "MQTT_PLUGIN_TELEMETRY_RETENTION_DAYS";
pub const DEFAULT_RETENTION_DAYS: u64 = 7;
const MAX_POINTS: usize = 10_000;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_RECORD_BYTES: usize = 16 * 1024;

#[derive(Clone, Serialize, Deserialize)]
struct RecordedPoint {
    received_at: u64,
    point: TelemetryPoint,
}

#[derive(Default)]
pub(crate) struct History {
    entries: VecDeque<(RecordedPoint, usize)>,
    bytes: usize,
    pub(crate) generation: u64,
    pub(crate) saved: u64,
}

impl History {
    pub(crate) fn push(&mut self, point: TelemetryPoint, received_at: u64) {
        self.insert(RecordedPoint { received_at, point });
    }

    fn insert(&mut self, record: RecordedPoint) {
        let Ok(encoded) = serde_json::to_vec(&record) else {
            return;
        };
        // Include separators in the on-disk budget.
        let bytes = encoded.len() + 1;
        if bytes > MAX_RECORD_BYTES {
            return;
        }
        while self.entries.len() >= MAX_POINTS || self.bytes + bytes > MAX_BYTES - 2 {
            if let Some((_, size)) = self.entries.pop_front() {
                self.bytes -= size;
            }
        }
        self.entries.push_back((record, bytes));
        self.bytes += bytes;
        self.generation += 1;
    }

    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = (&TelemetryPoint, usize)> {
        self.entries
            .iter()
            .map(|(record, size)| (&record.point, *size))
    }

    fn prune(&mut self, now: u64, days: u64) {
        let cutoff = now.saturating_sub(days * 86_400);
        let before = self.entries.len();
        self.entries.retain(|(entry, size)| {
            if entry.received_at < cutoff {
                self.bytes -= *size;
                false
            } else {
                true
            }
        });
        if self.entries.len() != before {
            self.generation += 1;
        }
    }

    pub(crate) fn restore(&mut self, path: &Path, days: u64) -> io::Result<usize> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let mut data = Vec::new();
        file.take((MAX_BYTES + 1) as u64).read_to_end(&mut data)?;
        if data.len() > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "telemetry snapshot exceeds size limit",
            ));
        }
        let records: Vec<RecordedPoint> = serde_json::from_slice(&data)?;
        let saved_count = records.len();
        for record in records {
            self.insert(record);
        }
        self.prune(unix_secs(), days);
        // Re-save if retention or size limits dropped entries during restore.
        if self.entries.len() == saved_count {
            self.saved = self.generation;
        } else if self.generation == self.saved {
            self.generation += 1;
        }
        Ok(self.entries.len())
    }

    pub(crate) fn snapshot(&mut self, days: u64) -> Option<Snapshot> {
        self.prune(unix_secs(), days);
        (self.generation != self.saved).then(|| Snapshot {
            generation: self.generation,
            records: self
                .entries
                .iter()
                .map(|(record, _)| record.clone())
                .collect(),
        })
    }
}

pub(crate) struct Snapshot {
    pub(crate) generation: u64,
    records: Vec<RecordedPoint>,
}

impl Snapshot {
    pub(crate) fn write(&self, path: &Path) -> io::Result<()> {
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let file = opts.open(&tmp)?;
        let write = || {
            let mut file = io::BufWriter::new(file);
            serde_json::to_writer(&mut file, &self.records)?;
            file.flush()?;
            file.get_ref().sync_all()?;
            std::fs::rename(&tmp, path)
        };
        let result = write();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn persists_recent_points_and_leaves_oversize_points_out() {
        let dir = std::env::temp_dir().join(format!("vyn-mqtt-history-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("telemetry.json");
        let now = unix_secs();
        let point = |timestamp, data| TelemetryPoint {
            device_id: "room".into(),
            stream: "sensors".into(),
            timestamp,
            data,
        };
        let mut history = History::default();
        history.push(point(1, json!({"temperature":20})), now - 2 * 86_400);
        history.push(point(2, json!({"temperature":21})), now);
        history.push(point(3, json!({"large":"x".repeat(MAX_RECORD_BYTES)})), now);
        let saved = history.snapshot(1).unwrap();
        saved.write(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let mut after_restart = History::default();
        assert_eq!(after_restart.restore(&path, 1).unwrap(), 1);
        let recent = after_restart.iter().next().unwrap().0;
        assert_eq!(recent.timestamp, 2);
        assert_eq!(recent.data["temperature"], 21);
        assert!(after_restart.snapshot(1).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
