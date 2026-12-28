//! Typed access to the `database` plugin on behalf of `contacts`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Rpc;

/// Counter key backing contact ids (atomic via `db_incr`).
pub const NEXT_ID_KEY: &str = "meta:next_id";
/// Key prefix for contact documents: `contact:<id>` → JSON [`Contact`].
pub const KEY_PREFIX: &str = "contact:";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Labeled {
    pub label: String,
    pub value: String,
}
pub const RETENTION: i64 = 30 * 86400000;
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Contact {
    #[serde(default)]
    pub telegram: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub birthday: String,
    #[serde(default)]
    pub emails: Vec<Labeled>,
    #[serde(default)]
    pub phones: Vec<Labeled>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at_ms: Option<i64>,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Typed wrapper over the `database` actions used by contacts.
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

    pub async fn schema(&self) -> Result<(), String> {
        use vynkor_plugin_schema::{check, Step, KV_KEY};
        let v = self
            .call("db_get", serde_json::json!({"key":KV_KEY}))
            .await?;
        let found = match v["found"].as_bool() {
            Some(false) => None,
            Some(true) => Some(
                serde_json::from_value(v["value"].clone()).map_err(|_| "invalid schema version")?,
            ),
            None => return Err("missing schema response".into()),
        };
        // Version 1 adds only defaulted fields.
        if matches!(
            check("contacts", found, 1).map_err(|e| e.to_string())?,
            Step::Migrate { .. }
        ) {
            let r = self
                .call("db_set", serde_json::json!({"key":KV_KEY,"value":1}))
                .await?;
            if r["ok"] != true {
                return Err("cannot record schema version".into());
            }
        }
        Ok(())
    }
    /// Next monotonic contact id (atomic counter in our own namespace).
    pub async fn next_id(&self) -> Result<u64, String> {
        let v = self
            .call("db_incr", serde_json::json!({"key": NEXT_ID_KEY}))
            .await?;
        v.get("value")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("database.db_incr returned unexpected payload: {v}"))
    }

    pub async fn put(&self, contact: &Contact) -> Result<(), String> {
        let key = format!("{KEY_PREFIX}{}", contact.id);
        let v = self
            .call("db_set", serde_json::json!({"key": key, "value": contact,"ttl_ms":contact.deleted_at_ms.map(|_|RETENTION)}))
            .await?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(format!("database.db_set returned unexpected payload: {v}"));
        }
        Ok(())
    }

    /// Missing contacts read as `None`; corrupt doc is error on single read.
    pub async fn get(&self, id: &str, trashed: bool, now: i64) -> Result<Option<Contact>, String> {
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
        let contact: Contact = serde_json::from_value(value)
            .map_err(|e| format!("stored contact {id:?} is corrupt: {e}"))?;
        Ok(Some(contact).filter(|c| c.visible(trashed, now)))
    }

    /// All stored contacts. Corrupt docs skipped with warning.
    pub async fn list(&self, trashed: bool, now: i64) -> Result<Vec<Contact>, String> {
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
        let mut out = Vec::new();
        for keys in keys.chunks(64) {
            let v = self
                .call("db_batch_get", serde_json::json!({"keys": keys}))
                .await?;
            let values = v
                .get("values")
                .and_then(Value::as_object)
                .ok_or_else(|| format!("database.db_batch_get returned unexpected payload: {v}"))?;

            for (key, value) in values {
                if value.is_null() {
                    continue;
                }
                match serde_json::from_value::<Contact>(value.clone()) {
                    Ok(c) => {
                        if c.visible(trashed, now) {
                            out.push(c)
                        }
                    }
                    Err(e) => eprintln!("[contacts] skipping corrupt document {key}: {e}"),
                }
            }
        }
        Ok(out)
    }
}
impl Contact {
    fn visible(&self, trashed: bool, now: i64) -> bool {
        match self.deleted_at_ms {
            None => !trashed,
            Some(t) => trashed && now.saturating_sub(t) < RETENTION,
        }
    }
}
/// Current unix time in milliseconds.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_and_retention() {
        let mut c: Contact = serde_json::from_value(
            serde_json::json!({"id":"1","name":"Old","created_at_ms":1,"updated_at_ms":1}),
        )
        .unwrap();
        assert!(c.visible(false, 10));
        assert!(c.emails.is_empty());
        c.deleted_at_ms = Some(10);
        assert!(!c.visible(false, 11));
        assert!(c.visible(true, 10 + RETENTION - 1));
        assert!(!c.visible(true, 10 + RETENTION));
    }
}
