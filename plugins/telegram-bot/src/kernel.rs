//! How the bot reaches other plugins. The binary implements [`Kernel`] over
//! its serve loop (outbound `ActionRequest`s routed by the kernel); tests
//! use [`fake::FakeKernel`].

use async_trait::async_trait;
use serde_json::Value;

#[async_trait]
pub trait Kernel: Send + Sync {
    /// Call another plugin's action; `Err` carries the remote error text.
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String>;
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    type Handler = Box<dyn Fn(&Value) -> Result<Value, String> + Send + Sync>;

    /// Scripted kernel. `http_request` calls are matched by the Bot API
    /// method at the end of the URL; other actions by name. Every call is
    /// recorded as `(action, params)`.
    #[derive(Default)]
    pub struct FakeKernel {
        pub calls: Mutex<Vec<(String, Value)>>,
        handlers: Mutex<Vec<(String, Handler)>>,
        /// Queued `getUpdates` results, popped one per call; empty → `[]`.
        pub updates: Mutex<VecDeque<Value>>,
    }

    impl FakeKernel {
        pub fn on(
            &self,
            key: &str,
            f: impl Fn(&Value) -> Result<Value, String> + Send + Sync + 'static,
        ) {
            self.handlers
                .lock()
                .unwrap()
                .push((key.to_string(), Box::new(f)));
        }

        /// Bot API method → its `result` (wrapped in `{ok: true, result}`).
        pub fn on_api(&self, method: &str, result: Value) {
            let body = serde_json::json!({"ok": true, "result": result}).to_string();
            self.on(&format!("api:{method}"), move |_| {
                Ok(serde_json::json!({"status": 200, "body": body, "body_encoding": "utf8"}))
            });
        }

        pub fn calls_of(&self, key: &str) -> Vec<Value> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .collect()
        }

        /// Bodies of Bot API calls to `method`, parsed.
        pub fn api_bodies(&self, method: &str) -> Vec<Value> {
            self.calls_of(&format!("api:{method}"))
                .iter()
                .map(|p| {
                    serde_json::from_str(p["body"].as_str().unwrap_or("null"))
                        .unwrap_or(Value::Null)
                })
                .collect()
        }
    }

    fn key_for(action: &str, params: &Value) -> String {
        if action != "http_request" {
            return action.to_string();
        }
        let url = params["url"].as_str().unwrap_or_default();
        if url.contains("/file/bot") {
            return "download".to_string();
        }
        format!("api:{}", url.rsplit('/').next().unwrap_or_default())
    }

    #[async_trait]
    impl Kernel for FakeKernel {
        async fn call(
            &self,
            action: &str,
            params: Value,
            _timeout_ms: u32,
        ) -> Result<Value, String> {
            let key = key_for(action, &params);
            self.calls
                .lock()
                .unwrap()
                .push((key.clone(), params.clone()));
            if key == "api:getUpdates" {
                let next = self.updates.lock().unwrap().pop_front();
                let result = next.unwrap_or_else(|| serde_json::json!([]));
                let body = serde_json::json!({"ok": true, "result": result}).to_string();
                return Ok(
                    serde_json::json!({"status": 200, "body": body, "body_encoding": "utf8"}),
                );
            }
            let handlers = self.handlers.lock().unwrap();
            match handlers.iter().rev().find(|(k, _)| *k == key) {
                Some((_, f)) => f(&params),
                None if key.starts_with("api:") => {
                    let body = serde_json::json!({"ok": true, "result": true}).to_string();
                    Ok(serde_json::json!({"status": 200, "body": body, "body_encoding": "utf8"}))
                }
                None => Err(format!("fake kernel: no handler for {key}")),
            }
        }
    }
}
