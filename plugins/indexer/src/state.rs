//! What is indexed: one entry per file, saved as JSON in the plugin's data
//! dir so a restart doesn't re-embed everything.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub mtime_ms: u64,
    pub size: u64,
    pub chunks: usize,
    pub title: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexState {
    pub files: BTreeMap<String, FileEntry>,
}

impl IndexState {
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Atomic write, mode 0600 (paths and titles are private).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        use std::io::Write;
        let body = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts
            .open(&tmp)
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        f.write_all(&body).map_err(|e| e.to_string())?;
        drop(f);
        std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn chunk_total(&self) -> usize {
        self.files.values().map(|f| f.chunks).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_missing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("idx-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("index.json");
        assert_eq!(IndexState::load(&p).unwrap(), IndexState::default());
        let mut s = IndexState::default();
        s.files.insert(
            "/a.md".into(),
            FileEntry {
                mtime_ms: 1,
                size: 2,
                chunks: 3,
                title: "A".into(),
            },
        );
        s.save(&p).unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(IndexState::load(&p).unwrap(), s);
        assert_eq!(s.chunk_total(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
