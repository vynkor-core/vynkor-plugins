//! Plugin data schema versions (FND-07).
//!
//! Every plugin that keeps data records the version of its data format and
//! checks it at start, before touching anything:
//!
//! | Data | Where the version lives |
//! |------|-------------------------|
//! | own SQLite file | `PRAGMA user_version` |
//! | `database` KV namespace | key [`KV_KEY`] (`"schema_version"`, a JSON number) |
//! | files in `VYN_DATA_DIR` | file [`FILE_NAME`] (`schema_version`, decimal) |
//!
//! Rules:
//!
//! 1. A build knows versions `1..=KNOWN`. No recorded version is `0`: data
//!    written before the plugin adopted this convention (or no data yet).
//! 2. At start, [`check`] the recorded version. Older: run the forward
//!    migrations `found+1..=KNOWN` in order, then record `KNOWN`. Equal:
//!    nothing. **Newer: refuse to start** with [`TooNew`]'s message instead
//!    of reading data a newer build wrote.
//! 3. A migration is forward-only; going back is `vynm rollback`, which
//!    restores the data snapshot taken before the update together with the
//!    old binary.
//! 4. Bump `KNOWN` only with a migration step, even an empty one, whenever
//!    an older build could misread the new data.

use std::fmt;
use std::io;
use std::path::Path;

/// The `database` KV key holding the version.
pub const KV_KEY: &str = "schema_version";
/// The file in `VYN_DATA_DIR` holding the version.
pub const FILE_NAME: &str = "schema_version";

/// What a plugin has to do with its data at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// The data is at the version this build writes.
    Current,
    /// Run the migrations to each of `steps` (in order), then record the last.
    Migrate { from: u32, steps: Vec<u32> },
}

/// The data was written by a newer build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooNew {
    pub plugin: String,
    pub found: u32,
    pub known: u32,
}

impl fmt::Display for TooNew {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{p}: the data is at schema version {found}, but this build knows only up to \
             {known}: a newer {p} wrote it. Not starting, so the data stays intact. Install \
             the newer {p} again, or run `vynm rollback {p}` to get the data that went with \
             this version.",
            p = self.plugin,
            found = self.found,
            known = self.known
        )
    }
}

impl std::error::Error for TooNew {}

/// Decide what to do with data at `found` (`None` = not recorded = 0) for a
/// build that knows versions up to `known`.
pub fn check(plugin: &str, found: Option<u32>, known: u32) -> Result<Step, TooNew> {
    let found = found.unwrap_or(0);
    if found > known {
        return Err(TooNew {
            plugin: plugin.to_string(),
            found,
            known,
        });
    }
    if found == known {
        return Ok(Step::Current);
    }
    Ok(Step::Migrate {
        from: found,
        steps: (found + 1..=known).collect(),
    })
}

/// The version recorded in `dir/schema_version`, `None` when absent.
pub fn read_file_version(dir: &Path) -> io::Result<Option<u32>> {
    match std::fs::read_to_string(dir.join(FILE_NAME)) {
        Ok(s) => s.trim().parse().map(Some).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: not a version: {e}", dir.join(FILE_NAME).display()),
            )
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Record `version` in `dir/schema_version` (write + rename).
pub fn write_file_version(dir: &Path, version: u32) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{FILE_NAME}.tmp"));
    std::fs::write(&tmp, format!("{version}\n"))?;
    std::fs::rename(tmp, dir.join(FILE_NAME))
}

/// The version in a `database` `db_get` result value: a number, or a
/// numeric string; `None` for null/absent.
pub fn parse_kv_version(value: Option<&str>) -> Result<Option<u32>, String> {
    match value.map(str::trim) {
        None | Some("") | Some("null") => Ok(None),
        Some(v) => v
            .trim_matches('"')
            .parse()
            .map(Some)
            .map_err(|e| format!("{KV_KEY} is not a version ({v}): {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_covers_fresh_older_equal_newer() {
        assert_eq!(
            check("x", None, 2),
            Ok(Step::Migrate {
                from: 0,
                steps: vec![1, 2]
            })
        );
        assert_eq!(
            check("x", Some(1), 3),
            Ok(Step::Migrate {
                from: 1,
                steps: vec![2, 3]
            })
        );
        assert_eq!(check("x", Some(2), 2), Ok(Step::Current));
        assert_eq!(check("x", None, 0), Ok(Step::Current));
        let err = check("notes", Some(3), 2).unwrap_err();
        assert_eq!((err.found, err.known), (3, 2));
        let msg = err.to_string();
        assert!(
            msg.contains("schema version 3") && msg.contains("vynm rollback notes"),
            "{msg}"
        );
    }

    #[test]
    fn file_version_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_file_version(dir.path()).unwrap(), None);
        write_file_version(dir.path(), 4).unwrap();
        assert_eq!(read_file_version(dir.path()).unwrap(), Some(4));
        std::fs::write(dir.path().join(FILE_NAME), "x").unwrap();
        assert!(read_file_version(dir.path()).is_err());
    }

    #[test]
    fn kv_version_parses_number_or_string() {
        assert_eq!(parse_kv_version(None), Ok(None));
        assert_eq!(parse_kv_version(Some("null")), Ok(None));
        assert_eq!(parse_kv_version(Some("2")), Ok(Some(2)));
        assert_eq!(parse_kv_version(Some("\"3\"")), Ok(Some(3)));
        assert!(parse_kv_version(Some("{}")).is_err());
    }
}
