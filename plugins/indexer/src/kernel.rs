//! Calls to other plugins. The binary implements [`Kernel`] over its serve
//! loop; tests use [`fake::FakeVectorDb`].

use async_trait::async_trait;
use serde_json::Value;

#[async_trait]
pub trait Kernel: Send + Sync {
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String>;
}

#[cfg(test)]
pub mod fake {
    //! `vector-db` in memory: upsert stores text, query ranks by how many
    //! query words a chunk contains.
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct FakeVectorDb {
        pub docs: Mutex<BTreeMap<String, (String, Value)>>,
        pub calls: Mutex<Vec<String>>,
        pub fail_upsert: Mutex<bool>,
    }

    #[async_trait]
    impl Kernel for FakeVectorDb {
        async fn call(&self, action: &str, p: Value, _t: u32) -> Result<Value, String> {
            self.calls.lock().unwrap().push(action.to_string());
            match action {
                "vec_upsert_batch" => {
                    if *self.fail_upsert.lock().unwrap() {
                        return Err("ai: embedding model not available".into());
                    }
                    let mut d = self.docs.lock().unwrap();
                    for doc in p["docs"].as_array().unwrap() {
                        d.insert(
                            doc["id"].as_str().unwrap().into(),
                            (
                                doc["text"].as_str().unwrap().into(),
                                doc["metadata"].clone(),
                            ),
                        );
                    }
                    Ok(json!({"upserted": p["docs"].as_array().unwrap().len()}))
                }
                "vec_delete" => {
                    let removed = self
                        .docs
                        .lock()
                        .unwrap()
                        .remove(p["id"].as_str().unwrap())
                        .is_some();
                    Ok(json!({"deleted": removed}))
                }
                "vec_query" => {
                    let q = p["text"].as_str().unwrap().to_lowercase();
                    let words: Vec<&str> = q.split_whitespace().collect();
                    let mut hits: Vec<(f64, String, String, Value)> = self
                        .docs
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(id, (t, m))| {
                            let tl = t.to_lowercase();
                            let n = words.iter().filter(|w| tl.contains(*w)).count();
                            (
                                n as f64 / words.len().max(1) as f64,
                                id.clone(),
                                t.clone(),
                                m.clone(),
                            )
                        })
                        .filter(|h| h.0 > 0.0)
                        .collect();
                    hits.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap().then(a.1.cmp(&b.1)));
                    let k = p["top_k"].as_u64().unwrap_or(5) as usize;
                    Ok(
                        json!({"results": hits.into_iter().take(k).map(|(s, id, t, m)| json!({"id": id, "score": s, "text": t, "metadata": m})).collect::<Vec<_>>()}),
                    )
                }
                "vec_stats" => Ok(json!({"count": self.docs.lock().unwrap().len()})),
                other => Err(format!("fake: no {other}")),
            }
        }
    }
}
