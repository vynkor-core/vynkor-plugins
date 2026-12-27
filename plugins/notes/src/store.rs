//! Typed access to the `database` plugin on behalf of `notes`.
//!
//! Everything goes through kernel-routed actions (`db_incr`, `db_set`,
//! `db_get`, `db_keys`, `db_batch_get`) via the [`Rpc`] proxy —
//! no direct SQL and no direct plugin-to-plugin frames. The kernel stamps
//! `caller_plugin_id` from the authenticated sender, so `database` gives
//! this plugin its own private `.db` namespace; notes never sees another
//! plugin's data.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Rpc;

/// Counter key backing note ids (atomic via `db_incr`).
pub const NEXT_ID_KEY: &str = "meta:next_id";
/// Key prefix for note documents: `note:<id>` → JSON [`Note`].
pub const KEY_PREFIX: &str = "note:";

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub id: String,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    /// Listed before unpinned notes.
    #[serde(default)]
    pub pinned: bool,
    /// Hidden from `note_list` unless `archived: true` is asked for.
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trashed: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Typed wrapper over the `database` actions used by notes.
pub struct Db {
    rpc: Rpc,
    timeout_ms: u32,
}

impl Db {
    pub fn new(rpc: Rpc, timeout_ms: u32) -> Self {
        Self { rpc, timeout_ms }
    }

    async fn call(&self, action: &str, params: Value) -> Result<Value, String> {
        self.rpc.call(action, params, self.timeout_ms).await
    }

    pub async fn ensure_schema(&self) -> Result<(), String> {
        use vynkor_plugin_schema::{check, Step, KV_KEY};
        let v = self
            .call("db_get", serde_json::json!({"key":KV_KEY}))
            .await?;
        let found = match v["found"].as_bool() {
            Some(false) => None,
            Some(true) => Some(
                serde_json::from_value(v["value"].clone())
                    .map_err(|_| "invalid notes schema version")?,
            ),
            None => return Err("missing database schema response".into()),
        };
        // Version 1 adds an optional trash flag. Legacy documents default to live.
        if let Step::Migrate { .. } = check("notes", found, 1).map_err(|e| e.to_string())? {
            let result = self
                .call("db_set", serde_json::json!({"key":KV_KEY,"value":1}))
                .await?;
            if result["ok"] != true {
                return Err("cannot record notes schema".into());
            }
        }
        Ok(())
    }

    /// Next monotonic note id (atomic counter in our own namespace).
    pub async fn next_id(&self) -> Result<u64, String> {
        let v = self
            .call("db_incr", serde_json::json!({"key": NEXT_ID_KEY}))
            .await?;
        v.get("value")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("database.db_incr returned unexpected payload: {v}"))
    }

    pub async fn put(&self, note: &Note) -> Result<(), String> {
        let key = format!("{KEY_PREFIX}{}", note.id);
        let mut params = serde_json::json!({"key":key,"value":note});
        if note.trashed {
            params["ttl_ms"] = Value::from(30_i64 * 24 * 60 * 60 * 1000);
        }
        let v = self.call("db_set", params).await?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(format!("database.db_set returned unexpected payload: {v}"));
        }
        Ok(())
    }

    /// Missing notes read as `None`; a present-but-corrupt document is an
    /// error (loudness over silent data loss on single-doc reads).
    pub async fn get(&self, id: &str, trashed: bool) -> Result<Option<Note>, String> {
        let v = self
            .call(
                "db_get",
                serde_json::json!({"key": format!("{KEY_PREFIX}{id}")}),
            )
            .await?;
        if v.get("found").and_then(Value::as_bool) != Some(true) {
            return Ok(None);
        }
        let value = v.get("value").cloned().unwrap_or(Value::Null);
        let note: Note = serde_json::from_value(value)
            .map_err(|e| format!("stored note {id:?} is corrupt: {e}"))?;
        Ok(Some(note).filter(|n| n.trashed == trashed && n.id == id))
    }

    /// All stored notes. Corrupt documents are skipped with a stderr warning
    /// rather than failing the whole listing — one bad doc must not hide the
    /// rest (single-doc reads stay loud via [`Db::get`]).
    pub async fn list(&self, trashed: bool) -> Result<Vec<Note>, String> {
        let v = self
            .call("db_keys", serde_json::json!({"prefix": KEY_PREFIX}))
            .await?;
        let keys: Vec<String> = v
            .get("keys")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("database.db_keys returned unexpected payload: {v}"))?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let mut notes = Vec::new();
        // Keep small notes in one round trip. Split only oversized replies.
        let mut batches = vec![keys.as_slice()];
        while let Some(keys) = batches.pop() {
            if keys.is_empty() {
                continue;
            }
            let v = match self
                .call("db_batch_get", serde_json::json!({"keys":keys}))
                .await
            {
                Err(e) if keys.len() > 1 && e.contains("max_response_bytes") => {
                    let (left, right) = keys.split_at(keys.len() / 2);
                    batches.extend([right, left]);
                    continue;
                }
                result => result?,
            };
            let values = v
                .get("values")
                .and_then(Value::as_object)
                .ok_or_else(|| format!("database.db_batch_get returned unexpected payload: {v}"))?;

            for (key, value) in values {
                if value.is_null() {
                    continue;
                }
                match serde_json::from_value::<Note>(value.clone()) {
                    Ok(note)
                        if note.trashed == trashed
                            && key == &format!("{KEY_PREFIX}{}", note.id) =>
                    {
                        notes.push(note)
                    }
                    Ok(_) => (),
                    Err(e) => eprintln!("[notes] skipping corrupt document {key}: {e}"),
                }
            }
        }
        Ok(notes)
    }
}

/// Current unix time in milliseconds (same saturating pattern as `database`).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
