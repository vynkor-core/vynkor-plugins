//! The tool filter's index in `vector-db`: one embedding per tool.
//!
//! Built in the background and only for tools whose text changed. On a laptop
//! a whole catalog takes about a minute, and the set of tools changes with
//! every plugin or phone that comes and goes; a goal must wait for neither.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::engine::{embed_hints, embed_text, embedding_filter_enabled, TOOLS_COLLECTION};
use crate::tools::Catalog;
use crate::Rpc;

/// How long a goal waits for the check; it passes in a moment when nothing changed.
const WAIT: Duration = Duration::from_millis(1_000);
/// Tools embedded per request: few, so that a goal soon gets its turn.
const CHUNK: usize = 3;
/// So many are done in a moment and need not stand aside.
const FEW: usize = 8;
/// How long building stands aside once a goal comes or is about to.
const QUIET_MS: i64 = 15_000;
const CHUNK_TIMEOUT_MS: u32 = 60_000;
/// After the start, when the other plugins have registered.
const PREBUILD_AFTER: Duration = Duration::from_secs(20);

/// Tool name -> hash of the text its stored embedding was made from.
static STORED: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
static BUILDING: AtomicBool = AtomicBool::new(false);
static QUIET_UNTIL: AtomicI64 = AtomicI64::new(0);

/// A person speaks or waits for an answer: recognition, the goal's own
/// embedding and the voice need the processor now. Building goes on after.
pub fn give_way() {
    QUIET_UNTIL.fetch_max(crate::store::now_ms() + QUIET_MS, Ordering::AcqRel);
}

fn quiet_left() -> Option<Duration> {
    let left = QUIET_UNTIL.load(Ordering::Acquire) - crate::store::now_ms();
    u64::try_from(left)
        .ok()
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
}

struct Building;
impl Drop for Building {
    fn drop(&mut self) {
        BUILDING.store(false, Ordering::Release);
    }
}

fn stored(name: &str) -> Option<String> {
    let map = STORED.lock().unwrap_or_else(|e| e.into_inner());
    map.as_ref()?.get(name).cloned()
}

fn remember(name: &str, hash: &str) {
    let mut map = STORED.lock().unwrap_or_else(|e| e.into_inner());
    map.get_or_insert_with(HashMap::new)
        .insert(name.to_string(), hash.to_string());
}

/// The store may have changed behind us: check it again.
pub fn forget() {
    *STORED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn hash_of(text: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    format!("{:x}", h.finish())
}

struct Entry {
    name: String,
    text: String,
    hash: String,
}

/// Tools with no embedding of their present text, as far as is known here.
fn stale(catalog: &Catalog) -> Vec<Entry> {
    let hints = embed_hints();
    catalog
        .tools
        .iter()
        .filter_map(|t| {
            let text = embed_text(t, &hints);
            let hash = hash_of(&text);
            (stored(&t.name).as_deref() != Some(hash.as_str())).then(|| Entry {
                name: t.name.clone(),
                text,
                hash,
            })
        })
        .collect()
}

/// A few new tools do not matter: the filter works, and the model still sees
/// their names. An index with a large part missing would mislead it.
fn usable(missing: usize, all: usize) -> bool {
    missing * 5 <= all
}

/// Whether the index can be asked now. Starts bringing it up to date when it
/// is behind and waits for that only briefly.
pub async fn ready(rpc: &Rpc, catalog: &Catalog) -> bool {
    let behind = stale(catalog);
    if behind.is_empty() {
        return true;
    }
    if !BUILDING.swap(true, Ordering::AcqRel) {
        let guard = Building;
        let rpc = rpc.clone();
        let job = tokio::spawn(async move {
            let _guard = guard;
            if let Err(e) = update(&rpc, behind).await {
                eprintln!("[agent] tool index: {e}");
            }
        });
        // dropping the handle leaves the job running
        let _ = tokio::time::timeout(WAIT, job).await;
    }
    usable(stale(catalog).len(), catalog.tools.len())
}

async fn update(rpc: &Rpc, behind: Vec<Entry>) -> Result<(), String> {
    let mut todo = Vec::new();
    for e in behind {
        let kept = rpc
            .call(
                "vec_get",
                json!({"collection": TOOLS_COLLECTION, "id": e.name}),
                5_000,
            )
            .await
            .ok()
            .and_then(|v| v["metadata"]["hash"].as_str().map(str::to_string));
        if kept.as_deref() == Some(e.hash.as_str()) {
            remember(&e.name, &e.hash);
        } else {
            todo.push(e);
        }
    }
    if todo.is_empty() {
        return Ok(());
    }
    eprintln!("[agent] tool index: embedding {} tools", todo.len());
    for chunk in todo.chunks(CHUNK) {
        while let Some(left) = quiet_left().filter(|_| todo.len() > FEW) {
            tokio::time::sleep(left).await;
        }
        let docs: Vec<Value> = chunk
            .iter()
            .map(|e| {
                json!({"id": e.name, "text": e.text,
                       "metadata": {"name": e.name, "hash": e.hash}})
            })
            .collect();
        rpc.call(
            "vec_upsert_batch",
            json!({"collection": TOOLS_COLLECTION, "docs": docs}),
            CHUNK_TIMEOUT_MS,
        )
        .await?;
        for e in chunk {
            remember(&e.name, &e.hash);
        }
    }
    eprintln!("[agent] tool index: up to date");
    Ok(())
}

/// Bring the index up to date soon after the start, before the first goal.
pub async fn prebuild(rpc: Rpc) {
    if !embedding_filter_enabled() {
        return;
    }
    tokio::time::sleep(PREBUILD_AFTER).await;
    match Catalog::load_with_discovery(&rpc).await {
        Ok(catalog) => {
            ready(&rpc, &catalog).await;
        }
        Err(e) => eprintln!("[agent] tool index: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_is_usable_while_little_is_missing() {
        assert!(usable(0, 3));
        assert!(usable(30, 162));
        assert!(!usable(40, 162));
        assert!(!usable(1, 3));
    }

    #[test]
    fn building_stands_aside_for_a_while() {
        give_way();
        let left = quiet_left().unwrap();
        assert!(left <= Duration::from_millis(QUIET_MS as u64));
        assert!(left > Duration::from_millis(QUIET_MS as u64 - 2_000));
        QUIET_UNTIL.store(crate::store::now_ms() - 1, Ordering::Release);
        assert!(quiet_left().is_none());
    }

    #[test]
    fn the_hash_follows_the_text() {
        assert_eq!(hash_of("a"), hash_of("a"));
        assert_ne!(hash_of("a"), hash_of("b"));
    }
}
