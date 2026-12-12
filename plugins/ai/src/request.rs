//! Parse + validate the JSON body of a `chat_completion` `ActionRequest`.

/// `timeout_ms` when the caller names none (the kernel's default action
/// timeout).
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Hard ceiling on `timeout_ms`; matches `network`'s own cap so a
/// `chat_completion` call can't outlive the HTTP request it wraps. Minutes,
/// not seconds: local CPU models are that slow.
pub const MAX_TIMEOUT_MS: u64 = 300_000;

/// Default `max_tokens` when the caller omits it.
pub const DEFAULT_MAX_TOKENS: u32 = 1024;

/// Hard ceiling on `max_tokens`. Clamped, never rejected.
pub const MAX_MAX_TOKENS: u32 = 8192;

/// Default `max_retries` forwarded to `network`'s `http_request`. Unlike
/// `network` itself (opt-in, default 0), LLM providers rate-limit often
/// enough that a small retry budget is the sane default here — see ROADMAP.
pub const DEFAULT_MAX_RETRIES: u32 = 2;

/// Hard ceiling on `max_retries`; matches `network`'s own cap.
pub const MAX_RETRIES: u32 = 5;

/// Default per-attempt retry backoff (doubling each attempt). Longer than
/// `network`'s 200 ms default on purpose: provider 429s need real cooling-
/// off time, not an instant second hammer.
pub const DEFAULT_RETRY_BACKOFF_MS: u64 = 1000;

/// Hard ceiling on `retry_backoff_ms`; matches `network`'s own cap.
pub const MAX_RETRY_BACKOFF_MS: u64 = 5000;

/// Image MIME types accepted in `image` content blocks. Matches the set
/// both providers support natively.
pub const ALLOWED_IMAGE_MIME_TYPES: [&str; 4] =
    ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// Decoded-size ceiling per attached image (providers reject anything much
/// larger anyway; failing here gives a clearer error than HTTP 413).
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// Max `image` blocks per single message.
pub const MAX_IMAGES_PER_MESSAGE: usize = 8;

/// Max `tools` entries per `chat_completion` call.
pub const MAX_TOOLS: usize = 64;

/// Serialized-size ceiling on one tool's `input_schema`.
pub const MAX_TOOL_SCHEMA_BYTES: usize = 32 * 1024;

pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";

/// Operator-supplied allowlist of env var names a caller's `api_key_env`
/// may name. Comma-separated, exact (case-sensitive) match. Default-deny:
/// unset or empty means no `api_key_env` value is accepted — a caller
/// could otherwise name *any* environment variable in the `ai` process
/// (an unrelated secret, not just a provider key) and have its value sent
/// straight into an outbound request header to a caller-controlled
/// `base_url`, exfiltrating it.
pub const ALLOWED_KEY_ENVS_ENV: &str = "AI_PLUGIN_ALLOWED_KEY_ENVS";

/// Parse [`ALLOWED_KEY_ENVS_ENV`]'s raw value into the set of permitted
/// `api_key_env` names.
pub fn parse_allowed_key_envs(raw: &str) -> std::collections::HashSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// True for an endpoint on this machine (`localhost`, `127.0.0.0/8`,
/// `::1`) — a local Ollama or llama.cpp server, which takes no key.
pub fn is_loopback_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let host = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((h, _)) => h,
            None => return false,
        },
        None => authority.split(':').next().unwrap_or(""),
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// No key needed: `api_key_env` left empty for a loopback endpoint. The
/// request then goes out without `Authorization`, the key allowlist is not
/// consulted (no env var or vault entry is read).
pub fn is_keyless_local(base_url: &str, api_key_env: &str) -> bool {
    api_key_env.is_empty() && is_loopback_url(base_url)
}

/// True if `name` is permitted as an `api_key_env` value, per the
/// operator's [`ALLOWED_KEY_ENVS_ENV`] allowlist.
pub fn is_allowed_key_env(name: &str, allowed: &std::collections::HashSet<String>) -> bool {
    allowed.contains(name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: String,
    pub content: String,
    /// Images attached to this message, in order. Empty for plain-text
    /// messages; providers without vision support reject them server-side.
    pub images: Vec<ImageBlock>,
    pub tool_calls: Vec<crate::provider::ToolCall>,
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageBlock {
    /// One of [`ALLOWED_IMAGE_MIME_TYPES`].
    pub mime_type: String,
    /// Base64 payload (no `data:` prefix) — decoded form is validated
    /// against [`MAX_IMAGE_BYTES`] at parse time.
    pub data_base64: String,
}

/// One native tool definition passed through to the provider. `input_schema`
/// is a JSON Schema object describing the tool's parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

fn validate_image_block(block: &ImageBlock) -> Result<(), String> {
    if !ALLOWED_IMAGE_MIME_TYPES.contains(&block.mime_type.as_str()) {
        return Err(format!(
            "unsupported image mime_type '{}' (allowed: {})",
            block.mime_type,
            ALLOWED_IMAGE_MIME_TYPES.join(", ")
        ));
    }
    if block.data_base64.is_empty() {
        return Err("image data_base64 must not be empty".to_string());
    }
    use base64::Engine;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&block.data_base64)
        .map_err(|e| format!("image data_base64 is not valid base64: {e}"))?;
    if decoded.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "image too large: {} decoded bytes (max {MAX_IMAGE_BYTES})",
            decoded.len()
        ));
    }
    Ok(())
}

/// Flatten a `messages[].content` value into text + images. Accepts a plain
/// string or an array of typed blocks:
/// `{"type":"text","text":...}` and `{"type":"image","mime_type":...,"data_base64":...}`.
fn parse_content_value(value: serde_json::Value) -> Result<(String, Vec<ImageBlock>), String> {
    match value {
        serde_json::Value::String(s) => Ok((s, Vec::new())),
        serde_json::Value::Array(blocks) => {
            let mut texts: Vec<String> = Vec::new();
            let mut images = Vec::new();
            for block in blocks {
                let obj = block
                    .as_object()
                    .ok_or("content blocks must be JSON objects")?;
                match obj.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        let text = obj
                            .get("text")
                            .and_then(|t| t.as_str())
                            .ok_or("text block requires a string 'text' field")?;
                        texts.push(text.to_string());
                    }
                    Some("image") => {
                        let mime_type = obj
                            .get("mime_type")
                            .and_then(|t| t.as_str())
                            .ok_or("image block requires a string 'mime_type' field")?;
                        let data_base64 = obj
                            .get("data_base64")
                            .and_then(|d| d.as_str())
                            .ok_or("image block requires a string 'data_base64' field")?;
                        let block = ImageBlock {
                            mime_type: mime_type.to_string(),
                            data_base64: data_base64.to_string(),
                        };
                        validate_image_block(&block)?;
                        images.push(block);
                    }
                    other => {
                        return Err(format!("unsupported content block type: {:?}", other));
                    }
                }
            }
            if images.len() > MAX_IMAGES_PER_MESSAGE {
                return Err(format!(
                    "too many images in one message: {} (max {MAX_IMAGES_PER_MESSAGE})",
                    images.len()
                ));
            }
            Ok((texts.join("\n"), images))
        }
        _ => Err("messages[].content must be a string or an array of content blocks".to_string()),
    }
}

fn validate_tools(tools: &[ToolSpec]) -> Result<(), String> {
    if tools.len() > MAX_TOOLS {
        return Err(format!("too many tools: {} (max {MAX_TOOLS})", tools.len()));
    }
    let mut seen = std::collections::HashSet::new();
    for tool in tools {
        if tool.name.trim().is_empty() {
            return Err("tools[].name must not be empty".to_string());
        }
        if !seen.insert(tool.name.clone()) {
            return Err(format!("duplicate tool name: {}", tool.name));
        }
        if !tool.input_schema.is_object() {
            return Err(format!(
                "tool '{}' input_schema must be a JSON object",
                tool.name
            ));
        }
        let schema_len = serde_json::to_vec(&tool.input_schema)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        if schema_len > MAX_TOOL_SCHEMA_BYTES {
            return Err(format!(
                "tool '{}' input_schema too large: {schema_len} bytes (max {MAX_TOOL_SCHEMA_BYTES})",
                tool.name
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    OpenAi,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatCompletionParams {
    pub provider: Provider,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    pub timeout_ms: u64,
    /// Native tool definitions forwarded to the provider; empty = none.
    pub tools: Vec<ToolSpec>,
    /// Retries forwarded to `network`'s `http_request` (429/5xx only).
    pub max_retries: u32,
    pub retry_backoff_ms: u64,
    /// Named agent whose model + system prompt are resolved by the handler
    /// from the database. When set, `model`/`provider`/`base_url`/
    /// `api_key_env` may be empty (they are filled in by the handler).
    pub agent_id: Option<String>,
    /// System prompt resolved from the agent profile (never caller-supplied).
    pub system_prompt: Option<String>,
}

/// Parse and validate `params_json` for the `chat_completion` action.
/// Returns a human-readable error message on any validation failure —
/// caller maps that straight into `ActionResponse.error`.
pub fn parse_request(params_json: &[u8]) -> Result<ChatCompletionParams, String> {
    #[derive(serde::Deserialize)]
    struct RawMessage {
        role: String,
        #[serde(default)]
        content: serde_json::Value,
        #[serde(default)]
        tool_calls: Vec<crate::provider::ToolCall>,
        tool_call_id: Option<String>,
    }

    #[derive(serde::Deserialize)]
    struct RawTool {
        name: String,
        #[serde(default)]
        description: String,
        #[serde(default = "default_tool_schema")]
        input_schema: serde_json::Value,
    }

    fn default_tool_schema() -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    #[derive(serde::Deserialize)]
    struct Raw {
        provider: Option<String>,
        base_url: Option<String>,
        model: Option<String>,
        api_key_env: Option<String>,
        messages: Option<Vec<RawMessage>>,
        #[serde(default)]
        tools: Vec<RawTool>,
        max_tokens: Option<u32>,
        timeout_ms: Option<u64>,
        max_retries: Option<u32>,
        retry_backoff_ms: Option<u64>,
        agent_id: Option<String>,
    }

    let raw: Raw = serde_json::from_slice(params_json).map_err(|e| format!("invalid JSON: {e}"))?;

    let agent_id = raw.agent_id.filter(|s| !s.is_empty());
    // no provider: the endpoint comes from the host's model table (an
    // agent_id's model, or a model id from list_models) — resolve_params
    // fills it in or rejects an id the host does not know
    let from_db = agent_id.is_some() || raw.provider.is_none();

    let provider = match raw.provider {
        Some(p) => match p.as_str() {
            "anthropic" => Provider::Anthropic,
            "openai" => Provider::OpenAi,
            other => return Err(format!("unsupported provider: {other}")),
        },
        None => Provider::OpenAi,
    };

    let base_url = match (raw.base_url, provider) {
        (Some(u), _) if !u.is_empty() => u,
        (_, Provider::OpenAi) if from_db => String::new(),
        (_, Provider::Anthropic) => DEFAULT_ANTHROPIC_BASE_URL.to_string(),
        (_, Provider::OpenAi) => return Err("missing required field: base_url".to_string()),
    };

    let model = raw.model.unwrap_or_default();
    if model.is_empty() && agent_id.is_none() {
        return Err("missing required field: model".to_string());
    }

    let api_key_env = raw.api_key_env.unwrap_or_default();
    if api_key_env.is_empty() && !from_db && !is_loopback_url(&base_url) {
        return Err("missing required field: api_key_env".to_string());
    }

    let raw_messages = raw.messages.ok_or("missing required field: messages")?;
    if raw_messages.is_empty() {
        return Err("messages must not be empty".to_string());
    }
    let mut messages = Vec::with_capacity(raw_messages.len());
    let mut pending = std::collections::HashSet::new();
    let mut used_ids = std::collections::HashSet::new();
    for m in raw_messages {
        if m.role == "tool" {
            if !m.tool_call_id.as_ref().is_some_and(|id| pending.remove(id))
                || !m.tool_calls.is_empty()
            {
                return Err("tool message must answer one outstanding tool call".into());
            }
        } else if !pending.is_empty() || m.tool_call_id.is_some() {
            return Err("tool calls must be followed by all their results".into());
        }
        for call in &m.tool_calls {
            if m.role != "assistant"
                || call.id.is_empty()
                || call.name.is_empty()
                || !used_ids.insert(call.id.clone())
            {
                return Err("invalid or duplicate assistant tool call".into());
            }
            pending.insert(call.id.clone());
        }
        let (content, images) = if m.content.is_null() && !m.tool_calls.is_empty() {
            (String::new(), Vec::new())
        } else {
            parse_content_value(m.content)?
        };
        messages.push(Message {
            role: m.role,
            content,
            images,
            tool_calls: m.tool_calls,
            tool_call_id: m.tool_call_id,
        });
    }
    if !pending.is_empty() {
        return Err("tool calls must be followed by all their results".into());
    }

    let tools: Vec<ToolSpec> = raw
        .tools
        .into_iter()
        .map(|t| ToolSpec {
            name: t.name,
            description: t.description,
            input_schema: t.input_schema,
        })
        .collect();
    validate_tools(&tools)?;

    let max_tokens = raw
        .max_tokens
        .unwrap_or(DEFAULT_MAX_TOKENS)
        .min(MAX_MAX_TOKENS);
    let timeout_ms = raw
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .min(MAX_TIMEOUT_MS);
    let max_retries = raw
        .max_retries
        .unwrap_or(DEFAULT_MAX_RETRIES)
        .min(MAX_RETRIES);
    let retry_backoff_ms = raw
        .retry_backoff_ms
        .unwrap_or(DEFAULT_RETRY_BACKOFF_MS)
        .min(MAX_RETRY_BACKOFF_MS);

    Ok(ChatCompletionParams {
        provider,
        base_url,
        model,
        api_key_env,
        messages,
        max_tokens,
        timeout_ms,
        tools,
        max_retries,
        retry_backoff_ms,
        agent_id,
        system_prompt: None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingParams {
    pub provider: Provider,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    pub input: EmbedInput,
    pub timeout_ms: u64,
    pub max_retries: u32,
    pub retry_backoff_ms: u64,
    pub agent_id: Option<String>,
}

/// Maximum items in an array `input` of the `embedding` action.
pub const MAX_EMBED_BATCH: usize = 64;
/// Maximum characters in one embedding input.
pub const MAX_EMBED_CHARS: usize = 10000;

/// `embedding` input: one text (single-vector reply) or a batch (reply with
/// `embeddings`, in input order).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(untagged)]
pub enum EmbedInput {
    One(String),
    Many(Vec<String>),
}

pub fn parse_embedding_request(params_json: &[u8]) -> Result<EmbeddingParams, String> {
    #[derive(serde::Deserialize)]
    struct Raw {
        provider: Option<String>,
        base_url: Option<String>,
        model: Option<String>,
        api_key_env: Option<String>,
        input: Option<EmbedInput>,
        timeout_ms: Option<u64>,
        max_retries: Option<u32>,
        retry_backoff_ms: Option<u64>,
        agent_id: Option<String>,
    }
    let raw: Raw = serde_json::from_slice(params_json).map_err(|e| format!("invalid JSON: {e}"))?;
    let agent_id = raw.agent_id.filter(|s| !s.is_empty());
    let provider = match raw.provider {
        Some(p) => match p.as_str() {
            "openai" => Provider::OpenAi,
            "anthropic" => return Err("anthropic does not support embeddings".to_string()),
            other => return Err(format!("unsupported provider: {other}")),
        },
        None if agent_id.is_some() => Provider::OpenAi,
        None => return Err("missing required field: provider".to_string()),
    };
    let base_url = match (raw.base_url, provider) {
        (Some(u), _) if !u.is_empty() => u,
        (_, _) if agent_id.is_some() => String::new(),
        (_, Provider::OpenAi) => return Err("missing required field: base_url".to_string()),
        (_, _) => return Err("missing required field: base_url".to_string()),
    };
    let model = raw.model.unwrap_or_default();
    if model.is_empty() && agent_id.is_none() {
        return Err("missing required field: model".to_string());
    }
    let api_key_env = raw.api_key_env.unwrap_or_default();
    if api_key_env.is_empty() && agent_id.is_none() && !is_loopback_url(&base_url) {
        return Err("missing required field: api_key_env".to_string());
    }
    let input = raw.input.ok_or("missing required field: input")?;
    match &input {
        EmbedInput::One(text) => {
            if text.trim().is_empty() {
                return Err("input must not be empty".to_string());
            }
            if text.len() > MAX_EMBED_CHARS {
                return Err("input too long (max 10000)".to_string());
            }
        }
        EmbedInput::Many(items) => {
            if items.is_empty() || items.len() > MAX_EMBED_BATCH {
                return Err(format!("input array must have 1..={MAX_EMBED_BATCH} items"));
            }
            for (i, text) in items.iter().enumerate() {
                if text.trim().is_empty() {
                    return Err(format!("input[{i}] must not be empty"));
                }
                if text.len() > MAX_EMBED_CHARS {
                    return Err(format!("input[{i}] too long (max 10000)"));
                }
            }
        }
    }
    let timeout_ms = raw
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .min(MAX_TIMEOUT_MS);
    let max_retries = raw
        .max_retries
        .unwrap_or(DEFAULT_MAX_RETRIES)
        .min(MAX_RETRIES);
    let retry_backoff_ms = raw
        .retry_backoff_ms
        .unwrap_or(DEFAULT_RETRY_BACKOFF_MS)
        .min(MAX_RETRY_BACKOFF_MS);
    Ok(EmbeddingParams {
        provider,
        base_url,
        model,
        api_key_env,
        input,
        timeout_ms,
        max_retries,
        retry_backoff_ms,
        agent_id,
    })
}

/// Longest `purpose`/`goal_id` kept in the usage table; longer values are cut.
const MAX_USAGE_TAG_CHARS: usize = 64;

/// Optional analytics labels a caller may attach to `chat_completion` /
/// `embedding`: `purpose` (why) and `goal_id` (which task). Only ever
/// stored in `usage`, never forwarded to the provider, so they are parsed
/// leniently — a malformed or missing tag is empty, not an error.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageTags {
    pub purpose: String,
    pub goal_id: String,
    pub session_id: String,
    pub request_group: String,
    pub attempt_number: Option<u32>,
    pub fallback_reason: String,
    pub prompt_version: String,
}

pub fn parse_usage_tags(params_json: &[u8]) -> UsageTags {
    let v: serde_json::Value = serde_json::from_slice(params_json).unwrap_or_default();
    let tag = |k: &str| {
        v.get(k)
            .and_then(serde_json::Value::as_str)
            .map(|s| s.chars().take(MAX_USAGE_TAG_CHARS).collect())
            .unwrap_or_default()
    };
    UsageTags {
        purpose: tag("purpose"),
        goal_id: tag("goal_id"),
        session_id: tag("session_id"),
        request_group: tag("request_group"),
        attempt_number: v["attempt_number"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok()),
        fallback_reason: tag("fallback_reason"),
        prompt_version: tag("prompt_version"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_anthropic_json() -> serde_json::Value {
        serde_json::json!({
            "provider": "anthropic",
            "model": "claude-sonnet-5",
            "api_key_env": "ANTHROPIC_API_KEY",
            "messages": [{"role": "user", "content": "hi"}],
        })
    }

    #[test]
    fn accepts_minimal_anthropic_request() {
        let body = valid_anthropic_json().to_string();
        let params = parse_request(body.as_bytes()).unwrap();
        assert_eq!(params.provider, Provider::Anthropic);
        assert_eq!(params.base_url, DEFAULT_ANTHROPIC_BASE_URL);
        assert_eq!(params.max_tokens, DEFAULT_MAX_TOKENS);
        assert_eq!(params.messages.len(), 1);
    }

    #[test]
    fn missing_provider_defers_endpoint_to_the_host() {
        let mut body = valid_anthropic_json();
        body.as_object_mut().unwrap().remove("provider");
        body.as_object_mut().unwrap().remove("api_key_env");
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert!(!params.model.is_empty());
        assert!(params.base_url.is_empty());
        assert!(params.api_key_env.is_empty());
    }

    #[test]
    fn explicit_provider_still_requires_api_key_env() {
        let mut body = valid_anthropic_json();
        body.as_object_mut().unwrap().remove("api_key_env");
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("api_key_env"), "error was: {err}");
    }

    #[test]
    fn agent_id_allows_omitting_provider_and_model() {
        let body = serde_json::json!({
            "agent_id": "code",
            "messages": [{"role": "user", "content": "hi"}],
        });
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.agent_id.as_deref(), Some("code"));
        assert!(params.model.is_empty());
        assert!(params.base_url.is_empty());
        assert!(params.api_key_env.is_empty());
    }

    #[test]
    fn rejects_unsupported_provider() {
        let mut body = valid_anthropic_json();
        body["provider"] = "gemini".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("unsupported provider"), "error was: {err}");
    }

    #[test]
    fn openai_requires_base_url() {
        let mut body = valid_anthropic_json();
        body["provider"] = "openai".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("base_url"), "error was: {err}");
    }

    #[test]
    fn openai_accepts_explicit_base_url() {
        let mut body = valid_anthropic_json();
        body["provider"] = "openai".into();
        body["base_url"] = "http://localhost:11434/v1".into();
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.provider, Provider::OpenAi);
        assert_eq!(params.base_url, "http://localhost:11434/v1");
    }

    #[test]
    fn rejects_missing_messages() {
        let mut body = valid_anthropic_json();
        body.as_object_mut().unwrap().remove("messages");
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("messages"), "error was: {err}");
    }

    #[test]
    fn rejects_empty_messages() {
        let mut body = valid_anthropic_json();
        body["messages"] = serde_json::json!([]);
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("messages"), "error was: {err}");
    }

    #[test]
    fn clamps_max_tokens_above_cap() {
        let mut body = valid_anthropic_json();
        body["max_tokens"] = 999_999.into();
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.max_tokens, MAX_MAX_TOKENS);
    }

    #[test]
    fn rejects_missing_api_key_env() {
        let mut body = valid_anthropic_json();
        body.as_object_mut().unwrap().remove("api_key_env");
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("api_key_env"), "error was: {err}");
    }

    #[test]
    fn allowed_key_envs_empty_by_default() {
        assert!(parse_allowed_key_envs("").is_empty());
    }

    #[test]
    fn allowed_key_envs_parses_comma_list() {
        let allowed = parse_allowed_key_envs("ANTHROPIC_API_KEY, OPENAI_API_KEY ,,");
        assert!(is_allowed_key_env("ANTHROPIC_API_KEY", &allowed));
        assert!(is_allowed_key_env("OPENAI_API_KEY", &allowed));
        assert_eq!(allowed.len(), 2);
    }

    #[test]
    fn is_allowed_key_env_rejects_unlisted_name() {
        let allowed = parse_allowed_key_envs("ANTHROPIC_API_KEY");
        assert!(!is_allowed_key_env("AWS_SECRET_ACCESS_KEY", &allowed));
    }

    #[test]
    fn is_allowed_key_env_is_case_sensitive() {
        let allowed = parse_allowed_key_envs("ANTHROPIC_API_KEY");
        assert!(!is_allowed_key_env("anthropic_api_key", &allowed));
    }

    #[test]
    fn is_allowed_key_env_rejects_everything_when_empty() {
        let allowed = parse_allowed_key_envs("");
        assert!(!is_allowed_key_env("ANTHROPIC_API_KEY", &allowed));
    }

    #[test]
    fn accepts_plain_string_content_with_default_retries() {
        let params = parse_request(valid_anthropic_json().to_string().as_bytes()).unwrap();
        assert_eq!(params.messages[0].images, Vec::new());
        assert_eq!(params.messages[0].content, "hi");
        assert_eq!(params.max_retries, DEFAULT_MAX_RETRIES);
        assert_eq!(params.retry_backoff_ms, DEFAULT_RETRY_BACKOFF_MS);
        assert!(params.tools.is_empty());
    }

    #[test]
    fn parses_content_blocks_with_image() {
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "claude-sonnet-5",
            "api_key_env": "ANTHROPIC_API_KEY",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "what is this?"},
                    {"type": "image", "mime_type": "image/png", "data_base64": "aGVsbG8="}
                ]
            }]
        });
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.messages[0].content, "what is this?");
        assert_eq!(params.messages[0].images.len(), 1);
        assert_eq!(params.messages[0].images[0].mime_type, "image/png");
    }

    #[test]
    fn joins_multiple_text_blocks() {
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "api_key_env": "K",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "one"},
                {"type": "text", "text": "two"}
            ]}]
        });
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.messages[0].content, "one\ntwo");
    }

    #[test]
    fn rejects_unsupported_image_mime() {
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "api_key_env": "K",
            "messages": [{"role": "user", "content": [
                {"type": "image", "mime_type": "image/bmp", "data_base64": "aGk="}
            ]}]
        });
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(
            err.contains("unsupported image mime_type"),
            "error was: {err}"
        );
    }

    #[test]
    fn rejects_invalid_base64_image_data() {
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "api_key_env": "K",
            "messages": [{"role": "user", "content": [
                {"type": "image", "mime_type": "image/png", "data_base64": "!!!not base64!!!"}
            ]}]
        });
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("not valid base64"), "error was: {err}");
    }

    #[test]
    fn rejects_oversized_image() {
        use base64::Engine;
        let big = vec![0u8; MAX_IMAGE_BYTES + 1];
        let encoded = base64::engine::general_purpose::STANDARD.encode(&big);
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "api_key_env": "K",
            "messages": [{"role": "user", "content": [
                {"type": "image", "mime_type": "image/png", "data_base64": encoded}
            ]}]
        });
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("too large"), "error was: {err}");
    }

    #[test]
    fn rejects_too_many_images_in_one_message() {
        let blocks: Vec<serde_json::Value> = (0..=MAX_IMAGES_PER_MESSAGE)
            .map(|_| {
                serde_json::json!({"type": "image", "mime_type": "image/png", "data_base64": "aGk="})
            })
            .collect();
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "api_key_env": "K",
            "messages": [{"role": "user", "content": blocks}]
        });
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("too many images"), "error was: {err}");
    }

    #[test]
    fn rejects_unknown_content_block_type() {
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "api_key_env": "K",
            "messages": [{"role": "user", "content": [{"type": "video", "url": "x"}]}]
        });
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(
            err.contains("unsupported content block type"),
            "error was: {err}"
        );
    }

    #[test]
    fn rejects_non_string_non_array_content() {
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "api_key_env": "K",
            "messages": [{"role": "user", "content": 42}]
        });
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("string or an array"), "error was: {err}");
    }

    #[test]
    fn parses_tools_and_defaults_schema() {
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "claude-sonnet-5",
            "api_key_env": "ANTHROPIC_API_KEY",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [
                {"name": "launch", "description": "Launch an app"},
                {"name": "sys_info", "input_schema": {"type": "object", "properties": {}}}
            ]
        });
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.tools.len(), 2);
        assert_eq!(params.tools[0].name, "launch");
        assert_eq!(params.tools[0].input_schema["type"], "object");
        assert_eq!(params.tools[1].description, "");
    }

    #[test]
    fn rejects_duplicate_tool_names() {
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "api_key_env": "K",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [
                {"name": "launch"},
                {"name": "launch"}
            ]
        });
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("duplicate tool name"), "error was: {err}");
    }

    #[test]
    fn rejects_blank_tool_name_and_non_object_schema() {
        let base = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "api_key_env": "K",
            "messages": [{"role": "user", "content": "hi"}]
        });
        let mut bad_name = base.clone();
        bad_name["tools"] = serde_json::json!([{"name": " "}]);
        let err = parse_request(bad_name.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("name must not be empty"), "error was: {err}");

        let mut bad_schema = base;
        bad_schema["tools"] = serde_json::json!([{"name": "t", "input_schema": []}]);
        let err = parse_request(bad_schema.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("must be a JSON object"), "error was: {err}");
    }

    #[test]
    fn rejects_oversized_tool_schema() {
        let mut schema = serde_json::json!({"type": "object", "properties": {}});
        for i in 0..2000 {
            schema["properties"][format!("prop{i}")] = serde_json::Value::String("x".repeat(64));
        }
        let body = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "api_key_env": "K",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"name": "t", "input_schema": schema}]
        });
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("too large"), "error was: {err}");
    }

    #[test]
    fn clamps_retry_params() {
        let mut body = valid_anthropic_json();
        body["max_retries"] = 99.into();
        body["retry_backoff_ms"] = 999_999.into();
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.max_retries, MAX_RETRIES);
        assert_eq!(params.retry_backoff_ms, MAX_RETRY_BACKOFF_MS);
    }

    #[test]
    fn usage_tags_are_optional_and_capped() {
        assert_eq!(parse_usage_tags(b"{}"), UsageTags::default());
        assert_eq!(parse_usage_tags(b"not json"), UsageTags::default());
        let t = parse_usage_tags(br#"{"purpose":"goal_step","goal_id":42}"#);
        assert_eq!(t.purpose, "goal_step");
        assert_eq!(t.goal_id, "");
        let long = format!(r#"{{"goal_id":"{}"}}"#, "g".repeat(200));
        assert_eq!(
            parse_usage_tags(long.as_bytes()).goal_id.len(),
            MAX_USAGE_TAG_CHARS
        );
    }

    fn embed_json(input: serde_json::Value) -> Vec<u8> {
        serde_json::json!({
            "provider": "openai",
            "base_url": "http://x/v1",
            "model": "m",
            "api_key_env": "K",
            "input": input,
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn embedding_array_over_limit_rejected() {
        let items: Vec<String> = (0..65).map(|i| format!("t{i}")).collect();
        let err = parse_embedding_request(&embed_json(serde_json::json!(items))).unwrap_err();
        assert_eq!(err, "input array must have 1..=64 items");
        let ok: Vec<String> = (0..64).map(|i| format!("t{i}")).collect();
        let p = parse_embedding_request(&embed_json(serde_json::json!(ok))).unwrap();
        assert!(matches!(p.input, EmbedInput::Many(v) if v.len() == 64));
        let err = parse_embedding_request(&embed_json(serde_json::json!([]))).unwrap_err();
        assert_eq!(err, "input array must have 1..=64 items");
    }

    #[test]
    fn embedding_array_empty_item_rejected() {
        let err =
            parse_embedding_request(&embed_json(serde_json::json!(["a", "  ", "c"]))).unwrap_err();
        assert!(err.contains("input[1]"), "error was: {err}");
        let long = "x".repeat(10001);
        let err = parse_embedding_request(&embed_json(serde_json::json!(["a", long]))).unwrap_err();
        assert!(err.contains("input[1] too long"), "error was: {err}");
    }

    #[test]
    fn embedding_string_input_still_parses() {
        let p = parse_embedding_request(&embed_json(serde_json::json!("hello"))).unwrap();
        assert_eq!(p.input, EmbedInput::One("hello".into()));
    }

    #[test]
    fn loopback_urls() {
        for u in [
            "http://localhost:11434/v1",
            "http://LOCALHOST/v1",
            "http://127.0.0.1:11434/v1",
            "http://127.9.8.7/v1",
            "https://[::1]:8080/v1",
            "http://localhost",
        ] {
            assert!(is_loopback_url(u), "{u}");
        }
        for u in [
            "http://localhost.evil.com/v1",
            "http://127.0.0.1.nip.io/v1",
            "http://10.0.0.2:11434/v1",
            "https://api.openai.com/v1",
            "http://user@127.0.0.1/v1",
            "http://evil.com/?x=localhost",
            "ftp://localhost/",
            "localhost:11434",
            "",
        ] {
            assert!(!is_loopback_url(u), "{u}");
        }
    }

    #[test]
    fn local_endpoint_needs_no_api_key_env() {
        let local = |url: &str| {
            serde_json::json!({"provider": "openai", "base_url": url, "model": "m", "input": "hi"})
                .to_string()
                .into_bytes()
        };
        let p = parse_embedding_request(&local("http://localhost:11434/v1")).unwrap();
        assert!(p.api_key_env.is_empty());
        assert!(is_keyless_local(&p.base_url, &p.api_key_env));
        let err = parse_embedding_request(&local("https://api.openai.com/v1")).unwrap_err();
        assert!(err.contains("api_key_env"), "{err}");

        let chat = |url: &str| {
            serde_json::json!({"provider": "openai", "base_url": url, "model": "m",
                               "messages": [{"role": "user", "content": "hi"}]})
            .to_string()
            .into_bytes()
        };
        assert!(parse_request(&chat("http://127.0.0.1:11434/v1")).is_ok());
        assert!(parse_request(&chat("https://api.openai.com/v1"))
            .unwrap_err()
            .contains("api_key_env"));
        // A key name on a local endpoint still goes through the allowlist.
        assert!(!is_keyless_local(
            "http://localhost:11434/v1",
            "OLLAMA_API_KEY"
        ));
    }
}
