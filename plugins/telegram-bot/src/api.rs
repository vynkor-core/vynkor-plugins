//! Telegram Bot API over `network`'s gated `http_request`.
//!
//! The bot token is part of every URL (`/bot<token>/<method>`), so every
//! error string leaving this module goes through [`BotApi::redact`].

use base64::Engine;
use serde_json::{json, Value};

use crate::kernel::Kernel;

/// Telegram's hard limit is 4096 UTF-16 units; stay under it in chars.
pub const MAX_MESSAGE_CHARS: usize = 4000;
const CALL_TIMEOUT_MS: u32 = 30_000;
/// Telegram bots may download files up to 20 MB.
pub const MAX_DOWNLOAD_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub message: String,
    /// Set on HTTP 429 (`parameters.retry_after`).
    pub retry_after_s: Option<u64>,
    /// HTTP 401/404 on the bot URL: the token is wrong or revoked.
    pub unauthorized: bool,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub struct BotApi<'a> {
    kernel: &'a dyn Kernel,
    base: &'a str,
    token: &'a str,
}

impl<'a> BotApi<'a> {
    pub fn new(kernel: &'a dyn Kernel, base: &'a str, token: &'a str) -> Self {
        Self {
            kernel,
            base,
            token,
        }
    }

    pub fn redact(&self, s: &str) -> String {
        if self.token.is_empty() {
            s.to_string()
        } else {
            s.replace(self.token, "<token>")
        }
    }

    fn err(&self, msg: impl AsRef<str>) -> ApiError {
        ApiError {
            message: self.redact(msg.as_ref()),
            retry_after_s: None,
            unauthorized: false,
        }
    }

    /// POST a JSON body to `method`; returns `result` on `ok: true`.
    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout_ms: u32,
    ) -> Result<Value, ApiError> {
        let req = json!({
            "url": format!("{}/bot{}/{method}", self.base, self.token),
            "method": "POST",
            "headers": {"Content-Type": "application/json"},
            "body": params.to_string(),
            "timeout_ms": timeout_ms,
        });
        self.request(method, req, timeout_ms).await
    }

    /// Run one prepared `http_request`; returns `result` on `ok: true`.
    async fn request(&self, method: &str, req: Value, timeout_ms: u32) -> Result<Value, ApiError> {
        // Give the RPC a margin over the HTTP timeout so the network
        // plugin's own timeout error wins and is the one reported.
        let resp = self
            .kernel
            .call("http_request", req, timeout_ms + 5_000)
            .await
            .map_err(|e| self.err(format!("{method}: {e}")))?;
        let status = resp["status"].as_u64().unwrap_or(0);
        let body = resp["body"].as_str().unwrap_or_default();
        let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        if parsed["ok"].as_bool() == Some(true) {
            return Ok(parsed["result"].clone());
        }
        let description = parsed["description"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {status}: {}", truncate(body, 200)));
        let mut e = self.err(format!("{method}: {description}"));
        e.retry_after_s = parsed["parameters"]["retry_after"].as_u64();
        e.unauthorized = status == 401 || status == 404;
        Err(e)
    }

    /// Upload an OGG/Opus voice note (multipart through `network`).
    pub async fn send_voice(&self, chat_id: i64, ogg: &[u8]) -> Result<(), ApiError> {
        let req = json!({
            "url": format!("{}/bot{}/sendVoice", self.base, self.token),
            "method": "POST",
            "multipart": [
                {"name": "chat_id", "value": chat_id.to_string()},
                {
                    "name": "voice",
                    "file_base64": base64::engine::general_purpose::STANDARD.encode(ogg),
                    "filename": "reply.ogg",
                    "content_type": "audio/ogg",
                },
            ],
            "timeout_ms": 60_000,
        });
        self.request("sendVoice", req, 60_000).await.map(|_| ())
    }

    pub async fn get_me(&self) -> Result<Value, ApiError> {
        self.call("getMe", json!({}), CALL_TIMEOUT_MS).await
    }

    pub async fn get_updates(&self, offset: i64, timeout_s: u32) -> Result<Vec<Value>, ApiError> {
        let result = self
            .call(
                "getUpdates",
                json!({
                    "offset": offset,
                    "timeout": timeout_s,
                    "allowed_updates": ["message", "callback_query"],
                }),
                timeout_s * 1000 + 10_000,
            )
            .await?;
        Ok(result.as_array().cloned().unwrap_or_default())
    }

    /// Send `text`, split into several messages when it is too long. The
    /// keyboard (if any) rides on the last part.
    pub async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
        keyboard: Option<Value>,
    ) -> Result<(), ApiError> {
        let parts = split_message(text, MAX_MESSAGE_CHARS);
        let last = parts.len() - 1;
        for (i, part) in parts.into_iter().enumerate() {
            let mut body = json!({"chat_id": chat_id, "text": part});
            if i == last {
                if let Some(kb) = &keyboard {
                    body["reply_markup"] = kb.clone();
                }
            }
            self.call("sendMessage", body, CALL_TIMEOUT_MS).await?;
        }
        Ok(())
    }

    pub async fn typing(&self, chat_id: i64) {
        // Cosmetic; a failure must not fail the turn.
        let _ = self
            .call(
                "sendChatAction",
                json!({"chat_id": chat_id, "action": "typing"}),
                CALL_TIMEOUT_MS,
            )
            .await;
    }

    pub async fn answer_callback(&self, id: &str, text: &str) {
        let _ = self
            .call(
                "answerCallbackQuery",
                json!({"callback_query_id": id, "text": text}),
                CALL_TIMEOUT_MS,
            )
            .await;
    }

    /// Drop the inline keyboard from a message once it was answered, so a
    /// confirmation can't be pressed twice.
    pub async fn clear_keyboard(&self, chat_id: i64, message_id: i64) {
        let _ = self
            .call(
                "editMessageReplyMarkup",
                json!({"chat_id": chat_id, "message_id": message_id, "reply_markup": {"inline_keyboard": []}}),
                CALL_TIMEOUT_MS,
            )
            .await;
    }

    /// Resolve a `file_id` and download its bytes.
    pub async fn download(&self, file_id: &str) -> Result<Vec<u8>, ApiError> {
        let file = self
            .call("getFile", json!({"file_id": file_id}), CALL_TIMEOUT_MS)
            .await?;
        if file["file_size"].as_u64().unwrap_or(0) as usize > MAX_DOWNLOAD_BYTES {
            return Err(self.err("file is larger than the Bot API's 20 MB download limit"));
        }
        let path = file["file_path"]
            .as_str()
            .filter(|p| !p.is_empty() && !p.contains(".."))
            .ok_or_else(|| self.err("getFile returned no usable file_path"))?;
        let resp = self
            .kernel
            .call(
                "http_request",
                json!({
                    "url": format!("{}/file/bot{}/{path}", self.base, self.token),
                    "method": "GET",
                    "timeout_ms": 60_000,
                }),
                65_000,
            )
            .await
            .map_err(|e| self.err(format!("download: {e}")))?;
        let status = resp["status"].as_u64().unwrap_or(0);
        if status != 200 {
            return Err(self.err(format!("download: HTTP {status}")));
        }
        let body = resp["body"].as_str().unwrap_or_default();
        if resp["body_encoding"].as_str() == Some("base64") {
            base64::engine::general_purpose::STANDARD
                .decode(body)
                .map_err(|e| self.err(format!("download: bad base64 ({e})")))
        } else {
            Ok(body.as_bytes().to_vec())
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// Split on paragraph/line/space boundaries near `max` chars; never empty.
pub fn split_message(text: &str, max: usize) -> Vec<String> {
    let text = if text.trim().is_empty() { "…" } else { text };
    let mut parts = Vec::new();
    let mut rest = text;
    while rest.chars().count() > max {
        let hard = rest
            .char_indices()
            .nth(max)
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let window = &rest[..hard];
        let cut = ["\n\n", "\n", " "]
            .iter()
            .filter_map(|sep| window.rfind(sep).filter(|&i| i > hard / 2))
            .next()
            .unwrap_or(hard);
        parts.push(rest[..cut].trim_end().to_string());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        parts.push(rest.to_string());
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::fake::FakeKernel;

    #[test]
    fn long_text_splits_on_boundaries() {
        let para = "word ".repeat(300); // 1500 chars
        let text = format!("{para}\n\n{para}\n\n{para}");
        let parts = split_message(&text, 2000);
        assert_eq!(
            parts.len(),
            3,
            "{:?}",
            parts.iter().map(|p| p.len()).collect::<Vec<_>>()
        );
        assert!(parts
            .iter()
            .all(|p| p.chars().count() <= 2000 && !p.is_empty()));
        let cyr = "я".repeat(5000);
        let parts = split_message(&cyr, MAX_MESSAGE_CHARS);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts.concat(), cyr, "hard cut keeps every char");
        assert_eq!(split_message("  ", 10), vec!["…"]);
    }

    #[tokio::test]
    async fn errors_never_contain_the_token() {
        let k = FakeKernel::default();
        k.on("api:getMe", |_| {
            Ok(json!({"status": 401, "body": r#"{"ok":false,"error_code":401,"description":"Unauthorized"}"#}))
        });
        k.on("api:sendMessage", |p| {
            Err(format!("transport failed for {}", p["url"]))
        });
        let api = BotApi::new(&k, "https://api.telegram.org", "123:SECRET");
        let e = api.get_me().await.unwrap_err();
        assert!(e.unauthorized);
        assert_eq!(e.message, "getMe: Unauthorized");
        let e = api.send_text(1, "hi", None).await.unwrap_err();
        assert!(!e.message.contains("SECRET"), "{}", e.message);
        assert!(e.message.contains("<token>"), "{}", e.message);
    }

    #[tokio::test]
    async fn rate_limit_carries_retry_after() {
        let k = FakeKernel::default();
        k.on("api:sendMessage", |_| {
            Ok(json!({"status": 429, "body": r#"{"ok":false,"description":"Too Many Requests","parameters":{"retry_after":7}}"#}))
        });
        let api = BotApi::new(&k, "https://x", "t");
        assert_eq!(
            api.send_text(1, "hi", None)
                .await
                .unwrap_err()
                .retry_after_s,
            Some(7)
        );
    }

    #[tokio::test]
    async fn download_decodes_base64_and_refuses_traversal() {
        let k = FakeKernel::default();
        k.on_api(
            "getFile",
            json!({"file_id": "f", "file_path": "voice/file_1.oga", "file_size": 3}),
        );
        k.on("download", |p| {
            assert!(p["url"]
                .as_str()
                .unwrap()
                .ends_with("/file/bott/voice/file_1.oga"));
            Ok(json!({"status": 200, "body": "AQID", "body_encoding": "base64"}))
        });
        let api = BotApi::new(&k, "https://x", "t");
        assert_eq!(api.download("f").await.unwrap(), vec![1, 2, 3]);
        k.on_api("getFile", json!({"file_path": "../etc/passwd"}));
        assert!(api.download("f").await.is_err());
    }
}
