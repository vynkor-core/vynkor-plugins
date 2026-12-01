//! Operator configuration from `INDEXER_PLUGIN_*` env vars.

use std::path::PathBuf;

pub const ROOTS_ENV: &str = "INDEXER_PLUGIN_ROOTS";
pub const EXTENSIONS_ENV: &str = "INDEXER_PLUGIN_EXTENSIONS";
pub const EXCLUDE_ENV: &str = "INDEXER_PLUGIN_EXCLUDE";
pub const INTERVAL_ENV: &str = "INDEXER_PLUGIN_INTERVAL_S";
pub const MAX_FILE_MB_ENV: &str = "INDEXER_PLUGIN_MAX_FILE_MB";
pub const MAX_FILES_ENV: &str = "INDEXER_PLUGIN_MAX_FILES";

pub const DEFAULT_EXTENSIONS: &str = "md,markdown,txt,text,rst,org,adoc,html,htm,pdf";
pub const DEFAULT_EXCLUDE: &str =
    ".git,node_modules,target,.cache,.venv,venv,__pycache__,.trash,.Trash";
pub const DEFAULT_INTERVAL_S: u64 = 600;
pub const MIN_INTERVAL_S: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub roots: Vec<PathBuf>,
    pub extensions: Vec<String>,
    pub exclude: Vec<String>,
    /// 0 = scan only on index_rescan (and once at start).
    pub interval_s: u64,
    pub max_file_bytes: u64,
    pub max_files: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            extensions: split(DEFAULT_EXTENSIONS, true),
            exclude: split(DEFAULT_EXCLUDE, false),
            interval_s: DEFAULT_INTERVAL_S,
            max_file_bytes: 10 * 1024 * 1024,
            max_files: 20_000,
        }
    }
}

/// `ext = true`: file extensions (`*.md`, `.md`, `MD` → `md`); otherwise
/// directory names, kept verbatim (`.git` stays `.git`).
fn split(s: &str, ext: bool) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .map(|p| {
            if ext {
                p.trim_start_matches("*.")
                    .trim_start_matches('.')
                    .to_lowercase()
            } else {
                p.to_string()
            }
        })
        .filter(|p| !p.is_empty())
        .collect()
}

impl Config {
    /// Parse env; returns the config and human-readable warnings.
    pub fn from_env_with(env: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let mut cfg = Self::default();
        let mut warnings = Vec::new();
        let get = |k: &str| env(k).filter(|v| !v.trim().is_empty());
        if let Some(r) = get(ROOTS_ENV) {
            for raw in r.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let expanded = match raw.strip_prefix("~/") {
                    Some(rest) => match env("HOME") {
                        Some(h) => PathBuf::from(h).join(rest),
                        None => PathBuf::from(raw),
                    },
                    None => PathBuf::from(raw),
                };
                if !expanded.is_absolute() {
                    warnings.push(format!("{ROOTS_ENV}: '{raw}' is not absolute, skipped"));
                    continue;
                }
                if expanded.parent().is_none() {
                    warnings.push(format!("{ROOTS_ENV}: refusing to index '/'"));
                    continue;
                }
                cfg.roots.push(expanded);
            }
        }
        if let Some(e) = get(EXTENSIONS_ENV) {
            cfg.extensions = split(&e, true);
        }
        if let Some(e) = get(EXCLUDE_ENV) {
            cfg.exclude = split(&e, false);
        }
        if let Some(v) = get(INTERVAL_ENV) {
            match v.trim().parse::<u64>() {
                Ok(0) => cfg.interval_s = 0,
                Ok(n) if n < MIN_INTERVAL_S => {
                    warnings.push(format!("{INTERVAL_ENV}={n} raised to {MIN_INTERVAL_S}"));
                    cfg.interval_s = MIN_INTERVAL_S;
                }
                Ok(n) => cfg.interval_s = n,
                Err(_) => warnings.push(format!("{INTERVAL_ENV}: '{v}' is not a number")),
            }
        }
        if let Some(v) = get(MAX_FILE_MB_ENV) {
            match v.trim().parse::<u64>() {
                Ok(n) if n > 0 => cfg.max_file_bytes = n * 1024 * 1024,
                _ => warnings.push(format!("{MAX_FILE_MB_ENV}: '{v}' is not a positive number")),
            }
        }
        if let Some(v) = get(MAX_FILES_ENV) {
            match v.trim().parse::<usize>() {
                Ok(n) if n > 0 => cfg.max_files = n,
                _ => warnings.push(format!("{MAX_FILES_ENV}: '{v}' is not a positive number")),
            }
        }
        (cfg, warnings)
    }

    pub fn from_env() -> (Self, Vec<String>) {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    pub fn wants(&self, path: &std::path::Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| self.extensions.iter().any(|x| x.eq_ignore_ascii_case(e)))
    }

    pub fn excluded(&self, name: &str) -> bool {
        self.exclude.iter().any(|x| x == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn parses_roots_and_options() {
        let (c, w) = Config::from_env_with(env(&[
            (ROOTS_ENV, "~/Documents, /srv/notes ,relative,/"),
            ("HOME", "/home/u"),
            (EXTENSIONS_ENV, "MD, .txt,*.pdf"),
            (INTERVAL_ENV, "5"),
            (MAX_FILE_MB_ENV, "2"),
        ]));
        assert_eq!(
            c.roots,
            [
                PathBuf::from("/home/u/Documents"),
                PathBuf::from("/srv/notes")
            ]
        );
        assert_eq!(c.extensions, ["md", "txt", "pdf"]);
        assert_eq!(c.interval_s, MIN_INTERVAL_S);
        assert_eq!(c.max_file_bytes, 2 * 1024 * 1024);
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(c.wants(std::path::Path::new("/a/B.MD")));
        assert!(!c.wants(std::path::Path::new("/a/b.rs")));
        assert!(c.excluded(".git"));
    }

    #[test]
    fn defaults() {
        let (c, w) = Config::from_env_with(env(&[]));
        assert!(c.roots.is_empty() && w.is_empty());
        assert_eq!(c.interval_s, DEFAULT_INTERVAL_S);
        let (c, _) = Config::from_env_with(env(&[(INTERVAL_ENV, "0")]));
        assert_eq!(c.interval_s, 0);
    }
}
