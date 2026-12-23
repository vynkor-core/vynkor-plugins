//! Calls to other plugins. The binary implements [`Kernel`] over its serve
//! loop; tests script [`fake::FakeKernel`].

use async_trait::async_trait;
use serde_json::Value;

#[async_trait]
pub trait Kernel: Send + Sync {
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String>;
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// In-memory `sync` + `secrets` + an HTTP object store keyed by URL.
    #[derive(Default)]
    pub struct FakeKernel {
        pub state: Mutex<BTreeMap<String, Value>>,
        pub version: Mutex<i64>,
        pub secrets: Mutex<HashMap<String, String>>,
        pub objects: Mutex<HashMap<String, Vec<u8>>>,
        pub requests: Mutex<Vec<Value>>,
        pub omit_put_etag: AtomicBool,
        /// Forced HTTP status for every request (e.g. 401), if set.
        pub http_status: Mutex<Option<u64>>,
    }

    #[async_trait]
    impl Kernel for FakeKernel {
        async fn call(&self, action: &str, p: Value, _t: u32) -> Result<Value, String> {
            use base64::Engine;
            let b64 = base64::engine::general_purpose::STANDARD;
            match action {
                "sync_get_snapshot" => Ok(serde_json::json!({
                    "version": *self.version.lock().unwrap(),
                    "state": self.state.lock().unwrap().clone(),
                })),
                "sync_get" => {
                    let k = p["key"].as_str().unwrap_or_default();
                    Ok(match self.state.lock().unwrap().get(k) {
                        Some(v) => serde_json::json!({"found": true, "value": v}),
                        None => serde_json::json!({"found": false, "value": null}),
                    })
                }
                "sync_set" => {
                    let k = p["key"].as_str().unwrap_or_default().to_string();
                    self.state.lock().unwrap().insert(k, p["value"].clone());
                    let mut v = self.version.lock().unwrap();
                    *v += 1;
                    Ok(serde_json::json!({"ok": true, "version": *v}))
                }
                "secret_get" => {
                    let n = p["name"].as_str().unwrap_or_default();
                    Ok(match self.secrets.lock().unwrap().get(n) {
                        Some(v) => serde_json::json!({"found": true, "value": v}),
                        None => serde_json::json!({"found": false}),
                    })
                }
                "http_request" => {
                    self.requests.lock().unwrap().push(p.clone());
                    if let Some(s) = *self.http_status.lock().unwrap() {
                        return Ok(
                            serde_json::json!({"status": s, "body": "denied", "body_encoding": "utf8"}),
                        );
                    }
                    let url = p["url"].as_str().unwrap_or_default().to_string();
                    let tag = |body: &[u8]| format!("\"{}\"", b64.encode(body));
                    match p["method"].as_str().unwrap_or("GET") {
                        "PUT" => {
                            let body = b64
                                .decode(p["body_base64"].as_str().unwrap_or_default())
                                .unwrap();
                            let mut objects = self.objects.lock().unwrap();
                            let current = objects.get(&url).map(|body| tag(body));
                            let headers = &p["headers"];
                            let matches = if let Some(expected) = headers["If-Match"].as_str() {
                                current.as_deref() == Some(expected)
                            } else {
                                headers["If-None-Match"] == "*" && current.is_none()
                            };
                            if !matches {
                                return Ok(serde_json::json!({"status": 412, "body": ""}));
                            }
                            let new_tag = tag(&body);
                            objects.insert(url, body);
                            if self.omit_put_etag.load(Ordering::Relaxed) {
                                return Ok(serde_json::json!({"status": 201, "body": ""}));
                            }
                            Ok(
                                serde_json::json!({"status": 201, "body": "", "headers": {"etag": new_tag}}),
                            )
                        }
                        _ => Ok(match self.objects.lock().unwrap().get(&url) {
                            Some(b) => {
                                serde_json::json!({"status": 200, "body": b64.encode(b), "body_encoding": "base64", "headers": {"etag": tag(b)}})
                            }
                            None => {
                                serde_json::json!({"status": 404, "body": "", "body_encoding": "utf8"})
                            }
                        }),
                    }
                }
                other => Err(format!("fake: no {other}")),
            }
        }
    }
}
