//! Agent long-term memory (AGT-01) over the `vector-db` plugin.
//!
//! After a goal completes, an extraction pass turns `goal` + `final_answer`
//! into durable facts (a cheap extra `chat_completion`), embeds and stores
//! them via `vector-db`'s `vec_upsert` (which routes embedding through `ai`
//! itself), and indexes their ids in this plugin's own `database` namespace
//! under [`INDEX_KEY`]. Before a fresh goal runs, the top-K similar facts
//! are recalled into the transcript as a leading context turn.
//!
//! Opt-in by default (`AGENT_PLUGIN_MEMORY=on`) — memory writes are a
//! privacy decision. All state lives in the agent's per-caller vector-db /
//! database namespaces; `memory_clear` wipes it deterministically through
//! the id index (vector-db has no collection wipe primitive).

use serde_json::{json, Value};

use crate::llm;
#[allow(unused_imports)]
use crate::store::{self, Db, LlmPlan};
use crate::Rpc;

pub const MEMORY_ENV: &str = "AGENT_PLUGIN_MEMORY";
pub const COLLECTION_ENV: &str = "AGENT_PLUGIN_MEMORY_COLLECTION";
/// Optional `ai` agent profile for fact extraction. The pass is a short,
/// fixed-format prompt, so a small local model handles it; unset keeps the
/// goal's own (often a large cloud) model.
pub const MEMORY_AGENT_ENV: &str = "AGENT_PLUGIN_MEMORY_AGENT_ID";
pub const DEFAULT_COLLECTION: &str = "agent-memory";
/// Index of fact ids in our own database namespace (drives clear/forget/list).
pub const INDEX_KEY: &str = "memory:index";

/// Serializes every read-modify-write of [`INDEX_KEY`] in this process:
/// detached `remember` tasks, `forget`, `clear` and `forget_session` would
/// otherwise overwrite each other's index changes.
static INDEX_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const MAX_FACTS_PER_GOAL: usize = 8;
const MAX_FACT_CHARS: usize = 512;
pub const RECALL_TOP_K: u32 = 5;
pub const MIN_SCORE: f64 = 0.72;

/// Memory is opt-in: enabled only when `AGENT_PLUGIN_MEMORY=on`.
pub fn enabled() -> bool {
    std::env::var(MEMORY_ENV)
        .map(|s| s.trim().eq_ignore_ascii_case("on"))
        .unwrap_or(false)
}

/// The plan fact extraction runs on: the goal's own, or the
/// [`MEMORY_AGENT_ENV`] profile when the operator named one.
pub fn extraction_plan(goal_plan: &LlmPlan) -> LlmPlan {
    match std::env::var(MEMORY_AGENT_ENV)
        .ok()
        .map(|s| s.trim().to_string())
    {
        Some(id) if !id.is_empty() => llm::fallback_plan(goal_plan, &id),
        _ => goal_plan.clone(),
    }
}

fn collection() -> String {
    std::env::var(COLLECTION_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_COLLECTION.to_string())
}

/// Stems of words that describe a passing state, not a durable fact. The
/// local extractor ignores "no one-off task state" in its prompt: a goal
/// run while the ESP was offline stored "ESP сейчас оффлайн", and the next
/// goal answered "unavailable" from memory without calling the tool.
const TRANSIENT_STEMS: &[&str] = &[
    "оффлайн",
    "офлайн",
    "недоступ",
    "не доступ",
    "не ответ",
    "не отвеча",
    "тайм-аут",
    "таймаут",
    "не удалось",
    "не смог",
    "не может",
    "невозможно",
    "неизвест",
    "сейчас",
    "временно",
    "offline",
    "timeout",
    "timed out",
    "unavailable",
    "not available",
    "failed",
];

/// A fact about how things are right now goes stale and then misleads.
pub fn is_transient(fact: &str) -> bool {
    let f = fact.to_lowercase().replace('ё', "е");
    TRANSIENT_STEMS.iter().any(|s| f.contains(s))
}

// Include the session so deleting one conversation cannot erase another's facts.
// Keep case and punctuation significant for paths and identifiers.
fn fact_id(session: Option<&str>, fact: &str) -> String {
    use sha2::{Digest, Sha256};
    let key = serde_json::to_vec(&(session, fact.trim())).expect("strings serialize");
    format!("f{:x}", Sha256::digest(key))
}

/// Extract the JSON array of fact strings from a raw model reply — lenient:
/// fenced blocks and surrounding prose tolerated, non-string entries dropped,
/// per-fact size caps applied.
#[allow(clippy::sliced_string_as_bytes)]
pub fn parse_facts(content: &str) -> Vec<String> {
    let text = llm::strip_tool_markup(content);
    let start = match text.find('[') {
        Some(i) => i,
        None => return Vec::new(),
    };
    let end = match text.rfind(']') {
        Some(e) if e > start => e + 1,
        _ => return Vec::new(),
    };
    let mut seen = std::collections::HashSet::new();
    serde_json::from_slice::<Vec<Value>>(text[start..end].as_bytes())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .map(|f| f.trim().to_string())
        .filter(|f| !f.is_empty() && !is_transient(f))
        .map(|f| f.chars().take(MAX_FACT_CHARS).collect::<String>())
        .filter(|f| seen.insert(f.clone()))
        .take(MAX_FACTS_PER_GOAL)
        .collect()
}

/// Format query hits into the injected context block; `None` when nothing
/// clears the score floor (keeps noise out of the prompt).
pub fn format_facts(hits: &[Value]) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for hit in hits {
        let Some(score) = hit.get("score").and_then(Value::as_f64) else {
            continue;
        };
        if score < MIN_SCORE {
            continue;
        }
        let Some(text) = hit
            .get("metadata")
            .and_then(|m| m.get("fact"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() || !seen.insert(text) {
            continue;
        }
        lines.push(format!("- ({score:.2}) {text}"));
        if lines.len() >= RECALL_TOP_K as usize {
            break;
        }
    }
    (!lines.is_empty()).then(|| {
        format!(
            "[KNOWN CONTEXT]\nFacts remembered from earlier goals:\n{}",
            lines.join("\n")
        )
    })
}

async fn read_index(rpc: &Rpc, db_timeout_ms: u32) -> Result<Vec<Value>, String> {
    let v = rpc
        .call("db_get", json!({"key": INDEX_KEY}), db_timeout_ms)
        .await?;
    if v.get("found").and_then(Value::as_bool) != Some(true) {
        return Ok(Vec::new());
    }
    Ok(v.get("value")
        .cloned()
        .unwrap_or(Value::Array(Vec::new()))
        .as_array()
        .cloned()
        .unwrap_or_default())
}

async fn write_index(rpc: &Rpc, db_timeout_ms: u32, ids: &[Value]) -> Result<(), String> {
    let v = rpc
        .call(
            "db_set",
            json!({"key": INDEX_KEY, "value": ids}),
            db_timeout_ms,
        )
        .await?;
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!("database.db_set returned unexpected payload: {v}"));
    }
    Ok(())
}

/// Recall facts relevant to `goal_text`. Best-effort by design: any failure
/// logs loudly and yields no block — a broken vector-db must never stop a
/// goal from starting.
///
/// Skips the `vec_query` round-trip entirely when [`INDEX_KEY`] is empty —
/// the same index `remember` populates and `memory_clear`/`memory_forget`/
/// `memory_list` already treat as the source of truth. An empty index means
/// nothing has ever been remembered (or everything was cleared), so
/// `vec_query` is provably unable to return a hit; skipping it cannot cause
/// a missed recall. This is deliberately NOT a goal-triviality heuristic —
/// it never looks at `goal_text` — so it can't skip recall for a goal that
/// might actually have something to draw from.
pub async fn recall(
    rpc: &Rpc,
    goal_text: &str,
    query: Option<&crate::recall::QueryVec>,
) -> Option<String> {
    match read_index(rpc, 5_000).await {
        Ok(index) if index.is_empty() => return None,
        Ok(_) => {}
        Err(e) => {
            // Index read failed — fall through to vec_query rather than
            // silently skipping recall on a transient database hiccup.
            eprintln!("[agent] memory index read failed, recall proceeding anyway: {e}");
        }
    }
    let result =
        crate::recall::vec_query(rpc, &collection(), query, goal_text, RECALL_TOP_K, 15_000).await;
    match result {
        Ok(v) => {
            let empty = Vec::new();
            let hits = v.get("results").and_then(Value::as_array).unwrap_or(&empty);
            format_facts(hits)
        }
        Err(e) => {
            eprintln!("[agent] memory recall skipped: {e}");
            None
        }
    }
}

/// Extract durable facts from a completed goal and store them. Fire-and-forget
/// from the caller's perspective: failures log, never surface.
pub async fn remember(
    rpc: &Rpc,
    plan: &LlmPlan,
    goal_id: &str,
    session_id: Option<&str>,
    goal: &str,
    final_answer: &str,
) {
    let extraction_prompt = format!(
        "Extract durable, reusable facts from this finished task as a JSON \
         array of short standalone strings (no timestamps, no one-off task \
         state). Return ONLY the JSON array.\n\
         Task: {goal}\nOutcome: {final_answer}"
    );
    let transcript = [store::Turn::text("user", extraction_prompt)];
    let tag = llm::CallTag {
        purpose: "memory_extract",
        goal_id,
        session_id: session_id.unwrap_or_default(),
        ..Default::default()
    };
    let outcome = match llm::chat_with_fallback(rpc, plan, &transcript, &[], &tag).await {
        Ok(o) => o.content,
        Err(e) => {
            eprintln!("[agent] memory extraction failed for goal {goal_id}: {e}");
            return;
        }
    };
    let facts = parse_facts(&outcome);
    if facts.is_empty() {
        return;
    }

    let db_timeout_ms = 5_000;
    let now = store::now_ms();
    let _guard = INDEX_LOCK.lock().await;
    let mut index = match read_index(rpc, db_timeout_ms).await {
        Ok(idx) => idx,
        Err(e) => {
            eprintln!("[agent] memory index read failed: {e}");
            return;
        }
    };
    let before = index.len();
    for fact in &facts {
        let id = fact_id(session_id, fact);
        if index.iter().any(|entry| entry["id"] == id) {
            continue;
        }
        let upsert = rpc
            .call(
                "vec_upsert",
                json!({
                    "collection": collection(),
                    "id": id,
                    "text": fact,
                    "metadata": {"fact": fact, "goal_id": goal_id, "session_id": session_id, "ts": now},
                }),
                30_000,
            )
            .await;
        match upsert {
            Ok(_) => index.push(json!({"id": id, "ts": now, "session_id": session_id})),
            Err(e) => eprintln!("[agent] memory store failed for {id}: {e}"),
        }
    }
    if index.len() == before {
        return;
    }
    if let Err(e) = write_index(rpc, db_timeout_ms, &index).await {
        eprintln!("[agent] memory index write failed: {e}");
    }
    println!(
        "[agent] remembered {} fact(s) from goal {goal_id}",
        index.len() - before
    );
}

/// Delete one stored fact by semantic similarity to `query` (top hit above
/// the score floor). Returns the deleted id when found.
pub async fn forget(rpc: &Rpc, query: &str) -> Result<Option<String>, String> {
    let v = rpc
        .call(
            "vec_query",
            json!({"collection": collection(), "text": query, "top_k": 1}),
            15_000,
        )
        .await?;
    let hit = v
        .get("results")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or(Value::Null);
    if hit.is_null() {
        return Ok(None);
    }
    let score = hit.get("score").and_then(Value::as_f64).unwrap_or(0.0);
    if score < MIN_SCORE {
        return Ok(None);
    }
    let id = hit
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| "malformed vec_query result".to_string())?
        .to_string();
    let _guard = INDEX_LOCK.lock().await;
    let del = rpc
        .call(
            "vec_delete",
            json!({"collection": collection(), "id": id}),
            10_000,
        )
        .await?;
    if del.get("deleted").and_then(Value::as_bool) != Some(true) {
        return Ok(None);
    }
    let db_timeout_ms = 5_000;
    let mut index = read_index(rpc, db_timeout_ms).await?;
    index.retain(|e| e.get("id").and_then(Value::as_str) != Some(&id));
    write_index(rpc, db_timeout_ms, &index).await?;
    Ok(Some(id))
}

/// Wipe every stored fact (via the id index) plus the index itself.
pub async fn clear(rpc: &Rpc) -> Result<usize, String> {
    let db_timeout_ms = 5_000;
    let _guard = INDEX_LOCK.lock().await;
    let index = read_index(rpc, db_timeout_ms).await?;
    let mut deleted = 0usize;
    for entry in &index {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        let ok = rpc
            .call(
                "vec_delete",
                json!({"collection": collection(), "id": id}),
                10_000,
            )
            .await?
            .get("deleted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        deleted += ok as usize;
    }
    write_index(rpc, db_timeout_ms, &[]).await?;
    Ok(deleted)
}

/// Delete every fact learned in `session_id` (found via the id index) and
/// drop them from the index. Idempotent: an unknown session deletes nothing.
/// Index entries written before sessions existed carry no `session_id` and
/// are never matched. Returns how many facts the vector store reported deleted.
pub async fn forget_session(rpc: &Rpc, session_id: &str) -> Result<usize, String> {
    let db_timeout_ms = 5_000;
    let _guard = INDEX_LOCK.lock().await;
    let mut index = read_index(rpc, db_timeout_ms).await?;
    let in_session = |e: &Value| e.get("session_id").and_then(Value::as_str) == Some(session_id);
    let mut deleted = 0usize;
    // Ids that are gone from the vector store (deleted now or already absent).
    let mut gone: Vec<String> = Vec::new();
    let mut failure: Option<String> = None;
    for entry in index.iter().filter(|e| in_session(e)) {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        match rpc
            .call(
                "vec_delete",
                json!({"collection": collection(), "id": id}),
                10_000,
            )
            .await
        {
            Ok(v) => {
                deleted += v.get("deleted").and_then(Value::as_bool).unwrap_or(false) as usize;
                gone.push(id.to_string());
            }
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    // Rewrite the index for what was removed even when a later delete
    // failed, so a retry does not chase ids that no longer exist.
    let before = index.len();
    if failure.is_none() {
        index.retain(|e| !in_session(e));
    } else {
        index.retain(|e| {
            e.get("id")
                .and_then(Value::as_str)
                .is_none_or(|id| !gone.iter().any(|g| g == id))
        });
    }
    if index.len() != before {
        write_index(rpc, db_timeout_ms, &index).await?;
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(deleted),
    }
}

/// Contents of the memory index for `memory_list` / operator inspection.
pub async fn list(rpc: &Rpc) -> Result<Vec<Value>, String> {
    let mut entries = read_index(rpc, 5_000).await?;
    // Newest first — same ordering contract as goal_list.
    entries.sort_by_key(|e| -e.get("ts").and_then(Value::as_i64).unwrap_or(0));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the live extractor stored while the ESP and the phone were offline.
    #[test]
    fn transient_state_never_becomes_a_fact() {
        for f in [
            "ESP offline",
            "ESP сейчас оффлайн.",
            "Батарея телефона не доступна для получения процентов зарядки.",
            "владелец не смог узнать заряд батареи на телефоне, так как текущий инструмент недоступен.",
            "ESP не ответила, поймал тайм-аут",
        ] {
            assert!(is_transient(f), "{f}");
        }
        for f in [
            "владелец использует фонарик на телефоне",
            "Светодиод D1 подключён к ESP-12E",
        ] {
            assert!(!is_transient(f), "{f}");
        }
        assert_eq!(
            parse_facts(r#"["ESP сейчас оффлайн", "У владельца Pixel 6 Pro"]"#),
            vec!["У владельца Pixel 6 Pro"]
        );
    }
    use crate::ProxyMsg;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    /// Minimal fake serve loop: answers `db_get`/`vec_query` (the only
    /// actions `recall` issues) from a scripted index and hit list, and
    /// counts how many times each action fired so tests can assert on
    /// round-trips that did (or provably didn't) happen.
    struct FakeRpc {
        rpc: Rpc,
        vec_query_calls: Arc<AtomicUsize>,
        db_get_calls: Arc<AtomicUsize>,
    }

    fn fake_rpc(index: Vec<Value>, vec_hits: Vec<Value>) -> FakeRpc {
        let (tx, mut rx) = mpsc::channel::<ProxyMsg>(32);
        let vec_query_calls = Arc::new(AtomicUsize::new(0));
        let db_get_calls = Arc::new(AtomicUsize::new(0));
        let vqc = vec_query_calls.clone();
        let dgc = db_get_calls.clone();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                match msg {
                    ProxyMsg::Action(call) => {
                        let result = match call.action.as_str() {
                            "db_get" => {
                                dgc.fetch_add(1, Ordering::SeqCst);
                                Ok(json!({"found": true, "value": index}))
                            }
                            "vec_query" => {
                                vqc.fetch_add(1, Ordering::SeqCst);
                                Ok(json!({"results": vec_hits}))
                            }
                            other => Err(format!("fake rpc: unexpected action {other}")),
                        };
                        let _ = call.reply.send(result);
                    }
                    ProxyMsg::Command(call) => {
                        let _ = call
                            .reply
                            .send(Err("fake rpc: commands unsupported".into()));
                    }
                    ProxyMsg::Event { .. } => {}
                }
            }
        });
        FakeRpc {
            rpc: Rpc::new(tx),
            vec_query_calls,
            db_get_calls,
        }
    }

    #[tokio::test]
    async fn recall_skips_vec_query_when_index_is_empty() {
        let fake = fake_rpc(Vec::new(), Vec::new());
        let out = recall(&fake.rpc, "who is Sarvar?", None).await;
        assert!(out.is_none());
        assert_eq!(
            fake.vec_query_calls.load(Ordering::SeqCst),
            0,
            "recall must not round-trip vec_query when memory:index is empty"
        );
        assert_eq!(
            fake.db_get_calls.load(Ordering::SeqCst),
            1,
            "index should be checked once"
        );
    }

    #[tokio::test]
    async fn recall_still_queries_and_returns_facts_when_index_is_non_empty() {
        let index = vec![json!({"id": "f1", "ts": 0})];
        let hits = vec![json!({
            "id": "f1",
            "score": 0.9,
            "metadata": {"fact": "the user runs Arch Linux"}
        })];
        let fake = fake_rpc(index, hits);
        let out = recall(&fake.rpc, "which OS does the user run?", None).await;
        assert_eq!(
            fake.vec_query_calls.load(Ordering::SeqCst),
            1,
            "non-empty index must still query"
        );
        let block = out.expect("expected a recalled facts block");
        assert!(block.contains("Arch Linux"));
    }

    #[tokio::test]
    async fn index_writers_wait_for_the_index_lock() {
        let fake = fake_rpc(Vec::new(), Vec::new());
        let guard = INDEX_LOCK.lock().await;
        let rpc = fake.rpc.clone();
        let forget = tokio::spawn(async move { forget_session(&rpc, "S1").await });
        let rpc = fake.rpc.clone();
        let clear_all = tokio::spawn(async move { clear(&rpc).await });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(
            !forget.is_finished() && !clear_all.is_finished(),
            "must wait for the lock"
        );
        assert_eq!(
            fake.db_get_calls.load(Ordering::SeqCst),
            0,
            "no index read under the lock"
        );
        drop(guard);
        // fake rpc has no db_set, so the index write fails after the read: that's fine here,
        // the point is that both only proceed once the lock is free.
        let _ = forget.await;
        let _ = clear_all.await;
        assert!(fake.db_get_calls.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn parses_bare_and_fenced_arrays() {
        assert_eq!(parse_facts("[\"a\", \"b\"]"), vec!["a", "b"]);
        let fenced = "```json\n[\"user runs Arch Linux\"]\n```";
        assert_eq!(parse_facts(fenced), vec!["user runs Arch Linux"]);
        let prose = "Sure! Here are the facts:\n[\"server is at 10.0.0.2\"] hope that helps";
        assert_eq!(parse_facts(prose), vec!["server is at 10.0.0.2"]);
        assert!(parse_facts("no arrays here").is_empty());
        assert!(
            parse_facts("[\"a\", 42, null]").len() == 1,
            "non-strings dropped"
        );
    }

    #[test]
    fn facts_are_unique_within_a_session_and_in_recall() {
        let fact = "Язык — русский";
        assert_eq!(
            parse_facts(r#"["Язык — русский", " Язык — русский ", "Linux"]"#),
            [fact, "Linux"]
        );
        assert_eq!(
            fact_id(Some("a"), fact),
            fact_id(Some("a"), &format!(" {fact} "))
        );
        assert_ne!(fact_id(Some("a"), fact), fact_id(Some("b"), fact));
        assert_ne!(fact_id(None, fact), fact_id(Some(""), fact));
        let hit = json!({"score": 0.99, "metadata": {"fact": fact}});
        assert_eq!(
            format_facts(&[hit.clone(), hit])
                .unwrap()
                .matches(fact)
                .count(),
            1
        );
    }

    #[test]
    fn caps_fact_count_and_length() {
        let many: Vec<String> = (0..20).map(|i| format!("fact{i}")).collect();
        let raw = serde_json::to_string(&many).unwrap();
        assert_eq!(parse_facts(&raw).len(), MAX_FACTS_PER_GOAL);
        let long = vec!["ж".repeat(MAX_FACT_CHARS + 100)];
        let parsed = parse_facts(&serde_json::to_string(&long).unwrap());
        assert_eq!(parsed[0].chars().count(), MAX_FACT_CHARS);
    }

    #[test]
    fn formats_only_high_scoring_hits() {
        let hits = vec![
            json!({"id": "f1", "score": 0.91, "metadata": {"fact": "deploys via ssh to box7"}}),
            json!({"id": "f2", "score": 0.50, "metadata": {"fact": "noise"}}),
            json!({"id": "f3", "score": 0.80, "metadata": {"fact": "uses ntfy topic vyn"}}),
            json!({"id": "f4", "score": 0.99, "metadata": {}}),
        ];
        let block = format_facts(&hits).unwrap();
        assert!(block.starts_with("[KNOWN CONTEXT]"));
        assert!(block.contains("box7"));
        assert!(block.contains("ntfy"));
        assert!(!block.contains("noise"));
        assert!(
            !block.contains("(0.99)"),
            "hit without metadata.fact skipped"
        );
        assert!(format_facts(&[]).is_none());
        assert!(
            format_facts(&[json!({"id": "x", "score": 0.99, "metadata": {"fact": "y"}})]).is_some()
        );
    }
}
