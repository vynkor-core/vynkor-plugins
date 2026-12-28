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
    schema: std::sync::Arc<tokio::sync::OnceCell<()>>,
}

impl Rpc {
    pub fn new(kernel: Kernel) -> Self {
        Self {
            kernel,
            schema: Default::default(),
        }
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
    let req = request::parse_request(action, params_json)
        .map_err(|e| format!("ERR_NOTES_PARAMS: {e}"))?;
    // Include title lookup and creation in the same critical section.
    static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    use request::NotesRequest::*;
    let _guard = match req {
        Get { .. } | List { .. } | Tags | Export { .. } => None,
        _ => Some(WRITES.lock().await),
    };
    let schema = rpc.schema.clone();
    let db = store::Db::new(rpc, config.db_timeout_ms);
    schema
        .get_or_try_init(|| db.ensure_schema())
        .await
        .map_err(storage_error)?;
    run(&db, req).await.map_err(|e| {
        if e.starts_with("ERR_NOTES_") {
            e
        } else {
            storage_error(e)
        }
    })
}

fn storage_error(e: String) -> String {
    format!("ERR_NOTES_STORAGE: check the database and retry: {e}")
}

async fn run(db: &store::Db, req: request::NotesRequest) -> Result<ActionResult, String> {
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
                trashed: false,
                created_at_ms: now,
                updated_at_ms: now,
            };
            db.put(&note).await?;
            ok(
                json!({"id": id, "note": note}),
                Some(changed("created", &note.id)),
            )
        }
        request::NotesRequest::Get { id } => match db.get(&id, false).await? {
            Some(note) => ok(json!({"found": true, "note": note}), None),
            None => ok(json!({"found": false, "note": null}), None),
        },
        request::NotesRequest::List {
            tag,
            query,
            archived,
            trashed,
            limit,
            offset,
        } => {
            let mut notes = db.list(trashed).await?;
            if !trashed {
                notes.retain(|n| n.archived == archived);
            }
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
            for note in db.list(false).await? {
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
            let mut note = db.get(&id, false).await?.ok_or_else(|| {
                "ERR_NOTES_NOT_FOUND: note not found, check note_list".to_string()
            })?;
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
                return Err(
                    "ERR_NOTES_PARAMS: note must keep a non-empty title or body".to_string()
                );
            }
            note.updated_at_ms = store::now_ms();
            db.put(&note).await?;
            ok(
                json!({"updated": true, "note": note}),
                Some(changed("updated", &note.id)),
            )
        }
        request::NotesRequest::Delete { id } => {
            let Some(mut note) = db.get(&id, false).await? else {
                return ok(json!({"deleted":false}), None);
            };
            note.trashed = true;
            db.put(&note).await?;
            ok(json!({"deleted":true}), Some(changed("deleted", &id)))
        }
        request::NotesRequest::Restore { id } => {
            let Some(mut note) = db.get(&id, true).await? else {
                return ok(json!({"restored":false}), None);
            };
            note.trashed = false;
            db.put(&note).await?;
            ok(json!({"restored":true}), Some(changed("restored", &id)))
        }
        request::NotesRequest::Append {
            target,
            text,
            checklist,
        } => {
            let mut note = resolve(db, target, true).await?;
            let created = note.id.is_empty();
            append_text(&mut note.body, &text, checklist)?;
            if created {
                note.id = db.next_id().await?.to_string();
            }
            note.updated_at_ms = store::now_ms();
            db.put(&note).await?;
            ok(
                json!({"id":note.id,"note":note}),
                Some(changed(
                    if created { "created" } else { "updated" },
                    &note.id,
                )),
            )
        }
        request::NotesRequest::Check { target, item, done } => {
            let mut note = resolve(db, target, false).await?;
            check_item(&mut note.body, &item, done)?;
            note.updated_at_ms = store::now_ms();
            db.put(&note).await?;
            ok(
                json!({"updated":true,"note":note}),
                Some(changed("updated", &note.id)),
            )
        }
        request::NotesRequest::Export { limit, offset } => {
            let mut notes = db.list(false).await?;
            notes.sort_by_key(id_num);
            ok(
                Value::Array(notes.iter().skip(offset).take(limit).map(export).collect()),
                None,
            )
        }
    }
}

async fn resolve(db: &store::Db, target: request::Target, create: bool) -> Result<Note, String> {
    let missing = "ERR_NOTES_NOT_FOUND: note not found, check note_list";
    match target {
        request::Target::Id { id } => db.get(&id, false).await?.ok_or_else(|| missing.into()),
        request::Target::Title { title } => {
            let lower = title.to_lowercase();
            let mut hits = db
                .list(false)
                .await?
                .into_iter()
                .filter(|n| n.title.to_lowercase() == lower);
            match hits.next() {
                Some(_) if hits.next().is_some() => {
                    Err("ERR_NOTES_TITLE: multiple notes match, use an id from note_list".into())
                }
                Some(n) => Ok(n),
                None if create => Ok(Note {
                    title,
                    created_at_ms: store::now_ms(),
                    ..Default::default()
                }),
                None => Err(missing.into()),
            }
        }
    }
}

fn append_text(body: &mut String, text: &str, checklist: bool) -> Result<(), String> {
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    if checklist {
        for line in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
            body.push_str("- [ ] ");
            body.push_str(line);
            body.push('\n');
        }
        body.pop();
    } else {
        body.push_str(text);
    }
    request::check_size("body", body, request::MAX_BODY_BYTES)
        .map_err(|e| format!("ERR_NOTES_SIZE: shorten text, {e}"))
}

fn check_item(body: &mut String, item: &str, done: bool) -> Result<(), String> {
    let needle = item.to_lowercase();
    let mut matches = Vec::new();
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        if let Some(label) = line
            .strip_prefix("- [ ] ")
            .or_else(|| line.strip_prefix("- [x] "))
            .or_else(|| line.strip_prefix("- [X] "))
        {
            if label.to_lowercase().contains(&needle) {
                matches.push((offset + 3, label.trim_end()));
            }
        }
        offset += line.len();
    }
    // "milk" ticks "milk" even when "milk powder" is on the same list.
    let exact = |m: &(usize, &str)| m.1.trim().to_lowercase() == needle.trim();
    if matches.iter().filter(|m| exact(m)).count() == 1 {
        matches.retain(exact);
    }
    match matches.as_slice() {
        [] => Err("ERR_NOTES_ITEM: no matching checkbox, check the item text".into()),
        [(pos, _)] => {
            body.replace_range(*pos..*pos + 1, if done { "x" } else { " " });
            Ok(())
        }
        _ => Err(format!(
            "ERR_NOTES_AMBIGUOUS: specify a more precise item, matches: {:?}",
            matches.iter().map(|m| m.1).collect::<Vec<_>>()
        )),
    }
}

fn export(note: &Note) -> Value {
    let stem: String = note
        .title
        .chars()
        .take(48)
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    let filename = format!("{}-{stem}.md", id_num(note));
    let heading = if note.title.is_empty() {
        String::new()
    } else {
        format!("# {}\n\n", note.title)
    };
    let markdown = format!(
        "---\ntags: {}\n---\n\n{heading}{}",
        json!(note.tags),
        note.body
    );
    json!({"filename":filename,"markdown":markdown})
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selectors_and_limits() {
        for bad in [
            json!({"text":"a"}),
            json!({"id":"1","title":"x","text":"a"}),
            json!({"title":" ","text":"a"}),
            json!({"id":"1","text":" "}),
        ] {
            assert!(request::parse_request("note_append", bad.to_string().as_bytes()).is_err());
        }
        assert!(request::parse_request(
            "note_append",
            br#"{"title":"a","text":"b","checklist":true}"#
        )
        .is_ok());
        assert!(request::parse_request("note_check", br#"{"id":"1","item":" "}"#).is_err());
        assert!(request::parse_request("note_export", br#"{"limit":0}"#).is_err());
    }
    #[test]
    fn append_lines_and_enforce_final_size() {
        let mut body = "intro\n".to_string();
        append_text(&mut body, "milk\r\n \n茶", true).unwrap();
        append_text(&mut body, "end", false).unwrap();
        assert_eq!(body, "intro\n- [ ] milk\n- [ ] 茶\nend");
        assert!(append_text(&mut body, &"a".repeat(request::MAX_BODY_BYTES), false).is_err());
    }
    #[test]
    fn only_change_one_marker() {
        let mut body = "молоко\r\n- [ ] Молоко\r\n- [X] молоко сухое\n".to_string();
        let before = body.clone();
        let err = check_item(&mut body, "МОЛ", true).unwrap_err();
        assert!(err.contains("Молоко") && err.contains("молоко сухое"));
        assert!(check_item(&mut body, "missing", true).is_err());
        assert_eq!(body, before);
        check_item(&mut body, "СУХ", false).unwrap();
        assert_eq!(body, before.replace("[X]", "[ ]"));
        check_item(&mut body, "молоко", true).unwrap();
        assert!(body.contains("- [x] Молоко\r\n- [ ] молоко сухое"));
    }
    #[test]
    fn legacy_export() {
        let note:Note=serde_json::from_value(json!({"id":"4","title":"../a\\b","body":"hello","tags":["yes","a\n---","x: y"],"created_at_ms":1,"updated_at_ms":2})).unwrap();
        assert!(!note.trashed);
        let file = export(&note);
        assert_eq!(file["filename"], "4-___a_b.md");
        assert!(file["markdown"]
            .as_str()
            .unwrap()
            .starts_with("---\ntags: [\"yes\",\"a\\n---\",\"x: y\"]\n---\n"));
    }
}
