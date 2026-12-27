use super::{not_found_or_io, Entry, Handler, Kind};
use crate::request::SearchParams;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

impl Handler {
    pub(super) fn fs_search(&self, p: &SearchParams, cap: usize) -> Result<Value, String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut roots = Vec::new();
        if let Some(path) = &p.path {
            // Canonical and inside a root, like fs_list: a link is fine when
            // its target is allowed.
            let resolved = self.sandbox.resolve(Path::new(path))?;
            let meta = fs::metadata(&resolved.path).map_err(|e| not_found_or_io(path, e))?;
            if !meta.is_dir() {
                return Err("ERR_FILES_NOT_A_DIRECTORY: path must be a directory".into());
            }
            roots.push(resolved.path);
        } else {
            // Sandbox roots are sorted component-wise, so descendants are adjacent.
            for root in self.sandbox.roots() {
                if !roots.last().is_some_and(|parent| root.starts_with(parent)) {
                    roots.push(root.clone());
                }
            }
            if roots.is_empty() {
                return Err(crate::sandbox::deny_all_error());
            }
        }

        let query = p.query.as_deref().unwrap_or_default().to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        let limit = p.limit.unwrap_or(50);
        let mut best: Vec<(PathBuf, Entry)> = Vec::with_capacity(limit);
        let mut scanned = 0;
        let mut total_matched = 0;
        let mut incomplete = false;
        'walk: for root in roots {
            if Instant::now() >= deadline {
                incomplete = true;
                break;
            }
            // A configured root may have been replaced since startup.
            if root.canonicalize().as_ref().ok() != Some(&root) {
                continue;
            }
            let Ok(entries) = fs::read_dir(root) else {
                continue;
            };
            // Keep one iterator per depth, even in very wide directories.
            let mut stack = vec![entries];
            while let Some(entries) = stack.last_mut() {
                if scanned == cap || Instant::now() >= deadline {
                    incomplete = true;
                    break 'walk;
                }
                let Some(item) = entries.next() else {
                    stack.pop();
                    continue;
                };
                scanned += 1;
                let Ok(item) = item else { continue };
                let name = item.file_name().to_string_lossy().into_owned();
                if !p.include_hidden && name.starts_with('.') {
                    continue;
                }
                let Ok(meta) = item.metadata() else { continue }; // DirEntry never follows links
                let path = item.path();
                if meta.is_dir() {
                    if let Ok(children) = fs::read_dir(&path) {
                        stack.push(children);
                    }
                }
                let entry = Entry::from_lstat(name, Some(&meta));
                let lower = entry.name.to_lowercase();
                if !words.iter().all(|word| lower.contains(word)) {
                    continue;
                }
                if let Some(kind) = &p.kind {
                    if kind != "any" && kind != entry.kind.as_str() {
                        continue;
                    }
                }
                if let Some(exts) = &p.extensions {
                    if entry.kind != Kind::File
                        || !Path::new(&lower)
                            .extension()
                            .is_some_and(|ext| exts.iter().any(|e| ext == e.as_str()))
                    {
                        continue;
                    }
                }
                let time = entry.modified_unix_ms;
                if p.modified_after_ms
                    .is_some_and(|a| !time.is_some_and(|t| t >= a))
                    || p.modified_before_ms
                        .is_some_and(|b| !time.is_some_and(|t| t < b))
                {
                    continue;
                }
                total_matched += 1;
                let pos = best.partition_point(|(other, e)| {
                    (Reverse(e.modified_unix_ms), other.as_os_str())
                        < (Reverse(time), path.as_os_str())
                });
                if pos < limit {
                    if best.len() == limit {
                        best.pop();
                    }
                    best.insert(pos, (path, entry));
                }
            }
        }
        let results: Vec<_> = best
            .into_iter()
            .map(|(path, entry)| {
                let mut value = entry.to_json();
                value["path"] = json!(path.to_string_lossy());
                value
            })
            .collect();
        Ok(
            json!({"results": results, "scanned": scanned, "total_matched": total_matched,
            "truncated": total_matched > limit, "incomplete": incomplete}),
        )
    }
}
