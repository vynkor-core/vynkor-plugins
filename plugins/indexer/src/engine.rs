//! Scan, search, status.
//!
//! A scan walks the roots (no symlinks, excluded directory names skipped),
//! compares each wanted file's mtime and size with the saved state, and
//! re-embeds only what changed: extract → chunk → `vec_upsert_batch` into
//! this plugin's own `vector-db` collection → drop the file's surplus
//! chunks. Files that disappeared lose their chunks. State is saved after
//! every file, so an interrupted scan resumes where it stopped.
//!
//! If embedding fails (the `ai` model is down), the scan stops and the file
//! stays unindexed; the next scan retries it.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::chunk;
use crate::config::Config;
use crate::extract;
use crate::kernel::Kernel;
use crate::state::{FileEntry, IndexState};

pub const COLLECTION: &str = "files";
const BATCH: usize = 16;
const UPSERT_TIMEOUT_MS: u32 = 180_000;
const QUERY_TIMEOUT_MS: u32 = 60_000;
const DELETE_TIMEOUT_MS: u32 = 10_000;
const MAX_ERRORS: usize = 20;

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Stable chunk id: a hash of the path (so ids don't leak it) + index.
pub fn chunk_id(path: &str, n: usize) -> String {
    let h = Sha256::digest(path.as_bytes());
    format!("{}:{n}", &hex::encode(h)[..24])
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    pub path: String,
    pub mtime_ms: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ScanReport {
    pub started_ms: u64,
    pub duration_ms: u64,
    pub files_seen: usize,
    pub indexed: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub failed: usize,
    pub chunks_written: usize,
    pub stopped: Option<String>,
    pub capped: bool,
}

/// Walk the roots without following symlinks. Blocking; run it off the
/// async threads.
pub fn walk(cfg: &Config) -> (Vec<Found>, bool, Vec<String>) {
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let mut stack: Vec<PathBuf> = cfg.roots.clone();
    let mut capped = false;
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{}: {e}", dir.display()));
                continue;
            }
        };
        for ent in rd.flatten() {
            let Ok(ft) = ent.file_type() else { continue };
            let name = ent.file_name();
            let name = name.to_string_lossy();
            if ft.is_symlink() {
                continue;
            }
            let path = ent.path();
            if ft.is_dir() {
                if !cfg.excluded(&name) {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() || !cfg.wants(&path) {
                continue;
            }
            let Ok(meta) = ent.metadata() else { continue };
            if meta.len() == 0 || meta.len() > cfg.max_file_bytes {
                continue;
            }
            let Some(p) = path.to_str() else { continue };
            if out.len() >= cfg.max_files {
                capped = true;
                return (out, capped, errors);
            }
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            out.push(Found {
                path: p.to_string(),
                mtime_ms,
                size: meta.len(),
            });
        }
    }
    (out, capped, errors)
}

pub struct Indexer {
    kernel: Arc<dyn Kernel>,
    cfg: Config,
    state_path: Option<PathBuf>,
    state: Mutex<IndexState>,
    scanning: AtomicBool,
    last: Mutex<Option<ScanReport>>,
    errors: Mutex<VecDeque<String>>,
}

impl Indexer {
    pub fn new(kernel: Arc<dyn Kernel>, cfg: Config, state_path: Option<PathBuf>) -> Self {
        let mut errors = VecDeque::new();
        let state = match &state_path {
            Some(p) => IndexState::load(p).unwrap_or_else(|e| {
                errors.push_back(format!("state not loaded, starting empty: {e}"));
                IndexState::default()
            }),
            None => IndexState::default(),
        };
        Self {
            kernel,
            cfg,
            state_path,
            state: Mutex::new(state),
            scanning: AtomicBool::new(false),
            last: Mutex::new(None),
            errors: Mutex::new(errors),
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    fn error(&self, e: String) {
        let mut q = self.errors.lock().unwrap_or_else(|p| p.into_inner());
        q.push_back(e);
        while q.len() > MAX_ERRORS {
            q.pop_front();
        }
    }

    fn save(&self) {
        if let Some(p) = &self.state_path {
            let st = self.state.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Err(e) = st.save(p) {
                self.error(format!("saving state: {e}"));
            }
        }
    }

    async fn delete_chunks(&self, path: &str, from: usize, to: usize) -> Result<(), String> {
        for n in from..to {
            self.kernel
                .call(
                    "vec_delete",
                    json!({ "collection": COLLECTION, "id": chunk_id(path, n) }),
                    DELETE_TIMEOUT_MS,
                )
                .await?;
        }
        Ok(())
    }

    /// Index one file; returns its new entry.
    async fn index_file(&self, f: &Found, old_chunks: usize) -> Result<(FileEntry, usize), String> {
        let ex = extract::extract(Path::new(&f.path)).await?;
        let pieces = chunk::chunks(&ex.text);
        for (start, batch) in pieces
            .chunks(BATCH)
            .enumerate()
            .map(|(i, b)| (i * BATCH, b))
        {
            let docs: Vec<Value> = batch
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    let n = start + i;
                    json!({
                        "id": chunk_id(&f.path, n),
                        "text": format!("{}\n\n{text}", ex.title),
                        "metadata": { "path": f.path, "chunk": n, "title": ex.title, "mtime_ms": f.mtime_ms },
                    })
                })
                .collect();
            self.kernel
                .call(
                    "vec_upsert_batch",
                    json!({ "collection": COLLECTION, "docs": docs }),
                    UPSERT_TIMEOUT_MS,
                )
                .await
                .map_err(|e| format!("EMBED: {e}"))?;
        }
        if old_chunks > pieces.len() {
            self.delete_chunks(&f.path, pieces.len(), old_chunks)
                .await?;
        }
        Ok((
            FileEntry {
                mtime_ms: f.mtime_ms,
                size: f.size,
                chunks: pieces.len(),
                title: ex.title,
            },
            pieces.len(),
        ))
    }

    /// One full pass. `full` re-embeds every file.
    pub async fn scan(&self, full: bool) -> Result<ScanReport, String> {
        if self.cfg.roots.is_empty() {
            return Err(
                "ERR_INDEXER_NOT_CONFIGURED: set INDEXER_PLUGIN_ROOTS to the folders to index"
                    .into(),
            );
        }
        if self.scanning.swap(true, Ordering::SeqCst) {
            return Err("ERR_INDEXER_BUSY: a scan is already running".into());
        }
        let r = self.scan_inner(full).await;
        self.scanning.store(false, Ordering::SeqCst);
        if let Ok(rep) = &r {
            *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(rep.clone());
        }
        r
    }

    async fn scan_inner(&self, full: bool) -> Result<ScanReport, String> {
        let t0 = Instant::now();
        let mut rep = ScanReport {
            started_ms: now_ms(),
            ..Default::default()
        };
        let cfg = self.cfg.clone();
        let (found, capped, walk_errors) = tokio::task::spawn_blocking(move || walk(&cfg))
            .await
            .map_err(|e| format!("walk: {e}"))?;
        for e in walk_errors {
            self.error(e);
        }
        rep.files_seen = found.len();
        rep.capped = capped;
        let current: BTreeMap<String, Found> =
            found.into_iter().map(|f| (f.path.clone(), f)).collect();

        // Removed files (only when the walk wasn't capped, or we'd drop the tail).
        if !capped {
            let gone: Vec<(String, usize)> = {
                let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                st.files
                    .iter()
                    .filter(|(p, _)| !current.contains_key(*p))
                    .map(|(p, e)| (p.clone(), e.chunks))
                    .collect()
            };
            for (path, n) in gone {
                match self.delete_chunks(&path, 0, n).await {
                    Ok(()) => {
                        self.state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .files
                            .remove(&path);
                        rep.removed += 1;
                        self.save();
                    }
                    Err(e) => self.error(format!("{path}: removing chunks: {e}")),
                }
            }
        }

        for (path, f) in &current {
            let old = self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .files
                .get(path)
                .cloned();
            if !full
                && old
                    .as_ref()
                    .is_some_and(|o| o.mtime_ms == f.mtime_ms && o.size == f.size)
            {
                rep.unchanged += 1;
                continue;
            }
            match self.index_file(f, old.map(|o| o.chunks).unwrap_or(0)).await {
                Ok((entry, n)) => {
                    self.state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .files
                        .insert(path.clone(), entry);
                    rep.indexed += 1;
                    rep.chunks_written += n;
                    self.save();
                }
                Err(e) if e.starts_with("EMBED: ") => {
                    let msg = format!("embedding failed, scan stopped: {}", &e[7..]);
                    self.error(format!("{path}: {msg}"));
                    rep.stopped = Some(msg);
                    break;
                }
                Err(e) => {
                    rep.failed += 1;
                    self.error(format!("{path}: {e}"));
                }
            }
        }
        rep.duration_ms = t0.elapsed().as_millis() as u64;
        Ok(rep)
    }

    pub async fn search(
        &self,
        query: &str,
        top_k: usize,
        path_prefix: Option<&str>,
    ) -> Result<Value, String> {
        let ask = if path_prefix.is_some() {
            (top_k * 4).min(100)
        } else {
            top_k
        };
        let r = self
            .kernel
            .call(
                "vec_query",
                json!({ "collection": COLLECTION, "text": query, "top_k": ask }),
                QUERY_TIMEOUT_MS,
            )
            .await
            .map_err(|e| format!("ERR_INDEXER_SEARCH: {e}"))?;
        let hits: Vec<Value> = r["results"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|h| {
                path_prefix.is_none_or(|p| {
                    h["metadata"]["path"]
                        .as_str()
                        .is_some_and(|x| x.starts_with(p))
                })
            })
            .take(top_k)
            .map(|h| {
                let title = h["metadata"]["title"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                // Stored text is "<title>\n\n<chunk>"; hand back the chunk.
                let text = h["text"].as_str().unwrap_or_default();
                let text = text.strip_prefix(&format!("{title}\n\n")).unwrap_or(text);
                json!({
                    "path": h["metadata"]["path"],
                    "title": title,
                    "chunk": h["metadata"]["chunk"],
                    "score": h["score"],
                    "text": text,
                })
            })
            .collect();
        Ok(json!({ "query": query, "count": hits.len(), "results": hits }))
    }

    pub fn status(&self) -> Value {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let errors: Vec<String> = self
            .errors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect();
        json!({
            "configured": !self.cfg.roots.is_empty(),
            "roots": self.cfg.roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>(),
            "extensions": self.cfg.extensions,
            "interval_s": self.cfg.interval_s,
            "files": st.files.len(),
            "chunks": st.chunk_total(),
            "scanning": self.scanning.load(Ordering::SeqCst),
            "last_scan": *self.last.lock().unwrap_or_else(|p| p.into_inner()),
            "errors": errors,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::fake::FakeVectorDb;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn setup(tag: &str) -> (Tmp, Config, Arc<FakeVectorDb>, Indexer) {
        let dir = std::env::temp_dir().join(format!("idx-eng-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("docs/.git")).unwrap();
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(
            dir.join("docs/rust.md"),
            "# Rust notes\nOwnership and borrowing rules.",
        )
        .unwrap();
        std::fs::write(
            dir.join("docs/cooking.txt"),
            "Borscht needs beets, cabbage and dill.",
        )
        .unwrap();
        std::fs::write(dir.join("docs/.git/config.txt"), "ignored").unwrap();
        std::fs::write(dir.join("docs/image.png"), "not text").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("docs/rust.md"), dir.join("docs/link.md")).unwrap();
        let cfg = Config {
            roots: vec![dir.join("docs")],
            ..Config::default()
        };
        let kv = Arc::new(FakeVectorDb::default());
        let ix = Indexer::new(kv.clone(), cfg.clone(), Some(dir.join("data/index.json")));
        (Tmp(dir), cfg, kv, ix)
    }

    #[tokio::test]
    async fn scan_indexes_changes_only_and_removes_deleted() {
        let (tmp, cfg, kv, ix) = setup("scan");
        let r = ix.scan(false).await.unwrap();
        assert_eq!((r.files_seen, r.indexed, r.unchanged), (2, 2, 0), "{r:?}");
        assert_eq!(kv.docs.lock().unwrap().len(), 2);

        let r = ix.scan(false).await.unwrap();
        assert_eq!((r.indexed, r.unchanged), (0, 2));

        // change one file (size differs), delete the other
        std::fs::write(
            tmp.0.join("docs/rust.md"),
            "# Rust notes\nLifetimes too. And more.",
        )
        .unwrap();
        std::fs::remove_file(tmp.0.join("docs/cooking.txt")).unwrap();
        let r = ix.scan(false).await.unwrap();
        assert_eq!((r.indexed, r.removed), (1, 1), "{r:?}");
        let docs = kv.docs.lock().unwrap().clone();
        assert_eq!(docs.len(), 1);
        assert!(docs.values().next().unwrap().0.contains("Lifetimes"));

        // state survives a restart: nothing to do
        let ix2 = Indexer::new(kv.clone(), cfg, Some(tmp.0.join("data/index.json")));
        assert_eq!(ix2.scan(false).await.unwrap().unchanged, 1);
        assert_eq!(
            ix2.scan(true).await.unwrap().indexed,
            1,
            "full rescan re-embeds"
        );
    }

    #[tokio::test]
    async fn shrinking_file_drops_surplus_chunks() {
        let (tmp, _cfg, kv, ix) = setup("shrink");
        let long = (0..20)
            .map(|i| format!("Paragraph {i} {}", "text ".repeat(80)))
            .collect::<Vec<_>>()
            .join("\n\n");
        std::fs::write(tmp.0.join("docs/rust.md"), &long).unwrap();
        ix.scan(false).await.unwrap();
        let before = kv.docs.lock().unwrap().len();
        assert!(before > 3, "{before}");
        std::fs::write(tmp.0.join("docs/rust.md"), "short now").unwrap();
        ix.scan(false).await.unwrap();
        assert_eq!(
            kv.docs.lock().unwrap().len(),
            2,
            "rust.md 1 chunk + cooking 1"
        );
    }

    #[tokio::test]
    async fn embedding_failure_stops_and_retries_next_time() {
        let (_tmp, _cfg, kv, ix) = setup("fail");
        *kv.fail_upsert.lock().unwrap() = true;
        let r = ix.scan(false).await.unwrap();
        assert!(
            r.stopped.as_deref().unwrap().contains("embedding model"),
            "{r:?}"
        );
        assert_eq!(r.indexed, 0);
        assert!(ix.status()["errors"][0]
            .as_str()
            .unwrap()
            .contains("scan stopped"));
        *kv.fail_upsert.lock().unwrap() = false;
        assert_eq!(ix.scan(false).await.unwrap().indexed, 2);
    }

    #[tokio::test]
    async fn search_strips_title_and_filters_prefix() {
        let (tmp, _cfg, _kv, ix) = setup("search");
        ix.scan(false).await.unwrap();
        let r = ix.search("borrowing ownership", 5, None).await.unwrap();
        assert_eq!(r["results"][0]["title"], "Rust notes");
        assert_eq!(
            r["results"][0]["text"],
            "# Rust notes\nOwnership and borrowing rules."
        );
        assert!(r["results"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with("rust.md"));
        let other = format!("{}/nope", tmp.0.display());
        let r = ix.search("borrowing", 5, Some(&other)).await.unwrap();
        assert_eq!(r["count"], 0);
    }

    #[tokio::test]
    async fn status_and_unconfigured() {
        let (_tmp, _cfg, _kv, ix) = setup("status");
        ix.scan(false).await.unwrap();
        let s = ix.status();
        assert_eq!(s["files"], 2);
        assert_eq!(s["last_scan"]["indexed"], 2);
        let none = Indexer::new(Arc::new(FakeVectorDb::default()), Config::default(), None);
        assert!(none
            .scan(false)
            .await
            .unwrap_err()
            .starts_with("ERR_INDEXER_NOT_CONFIGURED"));
    }

    #[test]
    fn chunk_ids_hide_the_path() {
        let id = chunk_id("/home/u/secret plans.md", 3);
        assert!(id.ends_with(":3") && !id.contains("secret"));
        assert_eq!(id, chunk_id("/home/u/secret plans.md", 3));
    }
}
