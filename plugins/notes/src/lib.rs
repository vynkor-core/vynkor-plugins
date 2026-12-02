//! `notes` plugin library crate: action dispatch over the `database` plugin.
//!
//! Thin schema layer (root `ROADMAP.md`): every note is one JSON document
//! stored under `note:<id>` in this plugin's own `database` namespace, ids
//! come from an atomic `db_incr` counter (`meta:next_id`), listing is a
//! `db_keys` prefix scan + `db_batch_get`. No local state — restart-safe by
//! construction.
//!
//! Outbound calls go through [`Rpc`], a thin wrapper over the shared
//! `vynkor-plugin-runtime` [`Kernel`] handle: the runtime's serve loop is
//! the single reader of the connection, so pings and user requests are
//! never dropped while a `database` round-trip is in flight.

pub mod request;
pub mod store;

use std::collections::BTreeMap;

use serde_json::{json, Value};
use vynkor_plugin_runtime::Kernel;

use store::Note;

/// Runtime configuration (environment-driven; see `config.example.yaml`).
#[derive(Debug, Clone)]
pub struct Config {
    /// Per-call timeout for `database` IPC round-trips.
    pub db_timeout_ms: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            db_timeout_ms: 5000,
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        let db_timeout_ms = std::env::var("NOTES_PLUGIN_DB_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5000);
        Self { db_timeout_ms }
    }
}

/// Cloneable handle for kernel-routed actions into other plugins
/// (`database` today).
#[derive(Clone)]
pub struct Rpc {
    kernel: Kernel,
}

impl Rpc {
    pub fn new(kernel: Kernel) -> Self {
        Self { kernel }
    }

    /// One kernel-routed action round-trip. Resolves to the decoded
    /// `data_json` payload on `ACTION_OK`; transport failures, non-OK
    /// statuses and timeouts all surface as `Err` naming the target action.
    pub async fn call(
        &self,
        action: &str,
        params: Value,
        timeout_ms: u32,
    ) -> Result<Value, String> {
        self.kernel
            .call(action, params, timeout_ms)
            .await
            .map_err(|e| format!("database.{action}: {e}"))
    }
}

/// Best-effort change event (the kernel namespaces the type to
/// `plugin.notes.changed`).
#[derive(Debug)]
pub struct ChangeEvent {
    pub event_type: &'static str,
    pub payload: Value,
}

/// One handled action: the response payload plus an optional change event.
#[derive(Debug)]
pub struct ActionResult {
    pub data: Value,
    pub event: Option<ChangeEvent>,
}

/// Handle one kernel-routed action. Storage failures (including "not found"
/// on update) surface as `Err` → `ACTION_ERROR`; reading a missing note is
/// a `{"found": false}` result, not an error. Deleting a missing note is
/// `{"deleted": false}`, also not an error (idempotent).
pub async fn handle_action(
    rpc: Rpc,
    config: &Config,
    action: &str,
    params_json: &[u8],
) -> Result<ActionResult, String> {
    let req = request::parse_request(action, params_json)?;
    let db = store::Db::new(rpc, config.db_timeout_ms);
    match req {
        request::NotesRequest::Create {
            title,
            body,
            tags,
            pinned,
        } => {
            let id = db.next_id().await?.to_string();
            let now = store::now_ms();
            let note = Note {
                id: id.clone(),
                title,
                body,
                tags,
                pinned,
                archived: false,
                created_at_ms: now,
                updated_at_ms: now,
            };
            db.put(&note).await?;
            ok(
                json!({"id": id, "note": note}),
                Some(changed("created", &note.id)),
            )
        }
        request::NotesRequest::Get { id } => match db.get(&id).await? {
            Some(note) => ok(json!({"found": true, "note": note}), None),
            None => ok(json!({"found": false, "note": null}), None),
        },
        request::NotesRequest::List {
            tag,
            query,
            archived,
            limit,
            offset,
        } => {
            let mut notes = db.list().await?;
            notes.retain(|n| n.archived == archived);
            if let Some(tag) = tag {
                notes.retain(|n| n.tags.iter().any(|t| t == &tag));
            }
            if let Some(q) = query {
                let q = q.to_lowercase();
                notes.retain(|n| {
                    n.title.to_lowercase().contains(&q) || n.body.to_lowercase().contains(&q)
                });
            }
            // Pinned first, then newest first; deterministic tie-break on
            // numeric id desc so same-millisecond mutations keep a stable order.
            notes.sort_by(|a, b| {
                b.pinned
                    .cmp(&a.pinned)
                    .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
                    .then_with(|| id_num(b).cmp(&id_num(a)))
            });
            let total = notes.len();
            let page: Vec<&Note> = notes.iter().skip(offset).take(limit).collect();
            ok(json!({"notes": page, "total": total}), None)
        }
        request::NotesRequest::Tags => {
            let mut counts: BTreeMap<String, u64> = BTreeMap::new();
            for note in db.list().await? {
                for tag in note.tags {
                    *counts.entry(tag).or_default() += 1;
                }
            }
            let mut tags: Vec<(String, u64)> = counts.into_iter().collect();
            // Most used first; BTreeMap order breaks ties alphabetically.
            tags.sort_by_key(|t| std::cmp::Reverse(t.1));
            let tags: Vec<Value> = tags
                .into_iter()
                .map(|(tag, count)| json!({"tag": tag, "count": count}))
                .collect();
            ok(json!({"tags": tags}), None)
        }
        request::NotesRequest::Update {
            id,
            title,
            body,
            tags,
            pinned,
            archived,
        } => {
            let mut note = db
                .get(&id)
                .await?
                .ok_or_else(|| format!("note not found: {id}"))?;
            if let Some(t) = title {
                note.title = t;
            }
            if let Some(b) = body {
                note.body = b;
            }
            if let Some(t) = tags {
                note.tags = t;
            }
            if let Some(p) = pinned {
                note.pinned = p;
            }
            if let Some(a) = archived {
                note.archived = a;
            }
            if note.title.trim().is_empty() && note.body.trim().is_empty() {
                return Err("note must keep a non-empty title or body".to_string());
            }
            note.updated_at_ms = store::now_ms();
            db.put(&note).await?;
            ok(
                json!({"updated": true, "note": note}),
                Some(changed("updated", &note.id)),
            )
        }
        request::NotesRequest::Delete { id } => {
            let deleted = db.delete(&id).await?;
            let event = deleted.then(|| changed("deleted", &id));
            ok(json!({"deleted": deleted}), event)
        }
    }
}

fn id_num(n: &Note) -> u64 {
    n.id.parse::<u64>().unwrap_or(0)
}

fn ok(data: Value, event: Option<ChangeEvent>) -> Result<ActionResult, String> {
    Ok(ActionResult { data, event })
}

fn changed(op: &'static str, id: &str) -> ChangeEvent {
    ChangeEvent {
        event_type: "changed",
        payload: json!({"op": op, "id": id}),
    }
}
