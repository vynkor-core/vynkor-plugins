//! Glue: validate a `chat_completion` request, resolve the model/agent from
//! the database, dispatch to the right provider adapter, send the resulting
//! HTTP request through `network`'s `http_request` action, record usage, and
//! map the response back to `ai`'s normalized shape. Also hosts the
//! discovery/listing actions backed by the database.

use crate::config::DiscoverySource;
use crate::db::{AiDb, UsageRow};
use crate::discovery;
use crate::outbound::{ActionCaller, OutboundHandle, UpstreamEvent};
use crate::provider::{
    anthropic::AnthropicProvider, openai_compat::OpenAiCompatProvider, ChatResult,
    EmbeddingProvider, Provider, StreamDelta, ToolCall,
};
use crate::request::{
    self, ChatCompletionParams, EmbeddingParams, Provider as RequestProvider, UsageTags,
};
use crate::sse::SseDecoder;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
use vynkor_sdk::proto::{
    envelope, ActionResponse, ActionResponseChunk, ActionStatus, Envelope, SessionClose,
};

/// `network`'s `http_request` response shape (see
/// `plugins/network/src/handler.rs::HttpResponseJson`) — only the fields
/// `ai` needs to decode.
#[derive(serde::Deserialize)]
struct NetworkHttpResponse {
    status: u16,
    body: String,
    body_encoding: String,
    http_attempts: Option<u32>,
}

/// Handle one `chat_completion` action end to end. `client` is the same
/// connection `ai` used to register with the kernel — see `main.rs` for why
/// a second connection isn't an option. Returns the JSON to place in
/// `ActionResponse.data_json` on success, or a human-readable error
/// (never containing the resolved API key) on failure.
/// Validated params, the adapter for their provider and the resolved key —
/// the shared front half of the buffered and streaming paths.
struct PreparedChat {
    params: ChatCompletionParams,
    provider: &'static dyn Provider,
    api_key: String,
}

async fn prepare_chat(
    caller: &mut impl ActionCaller,
    params_json: &[u8],
    db: &AiDb,
) -> Result<PreparedChat, String> {
    let mut params = request::parse_request(params_json)?;
    resolve_params(&mut params, db)?;
    if params.agent_id.as_deref().is_some_and(|id| {
        id == "deepseek-flash-pilot"
            || std::env::var("AI_DEEPSEEK_PILOT_PROFILE").as_deref() == Ok(id)
    }) && (!crate::provider::openai_compat::is_deepseek_flash(&params)
        || params.max_retries != 0
        || params.max_tokens > 256
        || params.system_prompt.as_ref().is_some_and(|s| !s.is_empty()))
    {
        return Err(
            "pilot requires official Flash, an empty profile prompt, zero retries and max_tokens <= 256"
                .into(),
        );
    }

    let allowed_key_envs = request::parse_allowed_key_envs(
        &std::env::var(request::ALLOWED_KEY_ENVS_ENV).unwrap_or_default(),
    );
    let api_key = if request::is_keyless_local(&params.base_url, &params.api_key_env) {
        String::new()
    } else {
        if !request::is_allowed_key_env(&params.api_key_env, &allowed_key_envs) {
            return Err(format!(
                "api_key_env '{}' is not in the operator's {} allowlist",
                params.api_key_env,
                request::ALLOWED_KEY_ENVS_ENV
            ));
        }
        crate::key_resolve::resolve_api_key(caller, &params.api_key_env).await?
    };

    let provider: &'static dyn Provider = match params.provider {
        RequestProvider::Anthropic => &AnthropicProvider,
        RequestProvider::OpenAi => &OpenAiCompatProvider,
    };

    Ok(PreparedChat {
        params,
        provider,
        api_key,
    })
}

/// Who asked and why, captured when a request arrives so the usage row
/// can attribute it (and time it) once the provider has answered.
pub struct CallMeta {
    caller: String,
    tags: UsageTags,
    started: Instant,
}

impl CallMeta {
    pub fn new(caller_plugin_id: &str, params_json: &[u8]) -> Self {
        CallMeta {
            caller: caller_plugin_id.to_string(),
            tags: request::parse_usage_tags(params_json),
            started: Instant::now(),
        }
    }

    fn usage_row(
        &self,
        agent_id: &Option<String>,
        model_id: &str,
        usage: &crate::provider::Usage,
    ) -> UsageRow {
        UsageRow {
            agent_id: agent_id.clone().unwrap_or_default(),
            model_id: model_id.to_string(),
            input_tokens: usage.input_tokens.unwrap_or(0),
            output_tokens: usage.output_tokens.unwrap_or(0),
            cached_input_tokens: usage.cached_input_tokens.unwrap_or(0),
            caller: self.caller.clone(),
            purpose: self.tags.purpose.clone(),
            goal_id: self.tags.goal_id.clone(),
            latency_ms: self.started.elapsed().as_millis() as u64,
        }
    }
}

fn record_chat_usage(
    db: &AiDb,
    meta: &CallMeta,
    params: &ChatCompletionParams,
    result: &ChatResult,
) {
    if let Err(e) = db.record_usage(&meta.usage_row(&params.agent_id, &params.model, &result.usage))
    {
        eprintln!("[ai] failed to record usage: {e}");
    }
    let _ = db.touch_model(&params.model);
}

pub async fn handle_chat_completion(
    caller: &mut impl ActionCaller,
    meta: &CallMeta,
    params_json: &[u8],
    db: &AiDb,
) -> Result<Vec<u8>, String> {
    let PreparedChat {
        params,
        provider,
        api_key,
    } = prepare_chat(caller, params_json, db).await?;

    let mut attempt = crate::telemetry::Attempt::chat(db, &meta.caller, &meta.tags, &params);
    let http_req = provider.build_http_request(&params, &api_key);
    let http_req_json = serde_json::to_vec(&http_req)
        .map_err(|e| format!("failed to encode outbound http request: {e}"))?;

    let action_resp = caller
        .call_action("http_request", &http_req_json, params.timeout_ms as u32)
        .await
        .map_err(|e| format!("network plugin call failed: {e}"))?;

    if action_resp.status != vynkor_sdk::proto::ActionStatus::ActionOk as i32 {
        return Err(format!("network plugin error: {}", action_resp.error));
    }

    let net_resp: NetworkHttpResponse = serde_json::from_slice(&action_resp.data_json)
        .map_err(|e| format!("malformed network response: {e}"))?;

    attempt.http_attempts = net_resp.http_attempts;
    if !(200..300).contains(&net_resp.status) {
        attempt.failed();
        if let Some(mut result) = provider.recover_error(net_resp.status, net_resp.body.as_bytes())
        {
            crate::tool_names::restore(&mut result.tool_calls, &params.tools);
            attempt.observe(&result);
            record_chat_usage(db, meta, &params, &result);
            return serde_json::to_vec(&result)
                .map_err(|e| format!("failed to encode response: {e}"));
        }
        return Err(format!(
            "provider returned HTTP {}: {}",
            net_resp.status, net_resp.body
        ));
    }

    let body_bytes: Vec<u8> = match net_resp.body_encoding.as_str() {
        "base64" => {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(&net_resp.body)
                .map_err(|e| format!("malformed base64 response body: {e}"))?
        }
        _ => net_resp.body.into_bytes(),
    };

    let mut result = provider.parse_response(&body_bytes)?;
    let broken = take_written_calls(&mut result, &params);
    crate::tool_names::restore(&mut result.tool_calls, &params.tools);
    attempt.observe(&result);
    record_chat_usage(db, meta, &params, &result);
    broken?;

    serde_json::to_vec(&result).map_err(|e| format!("failed to encode response: {e}"))
}

/// What a caller sees when the model wrote half a tool call and nothing else.
/// `agent` knows these words and asks the model once more.
pub const BROKEN_CALL: &str = "the model's tool call came incomplete";

/// A tool call the model wrote into the text becomes a real one. Without
/// tools in the request the text stays: there the caller reads calls itself.
fn take_written_calls(
    result: &mut ChatResult,
    params: &ChatCompletionParams,
) -> Result<(), String> {
    if params.tools.is_empty() {
        return Ok(());
    }
    let Some(found) = vynkor_tool_markup::find(&result.content) else {
        return Ok(());
    };
    result.content = found.text;
    if !result.tool_calls.is_empty() {
        return Ok(());
    }
    result.tool_calls = found
        .calls
        .into_iter()
        .map(|(name, arguments)| ToolCall {
            id: format!("call_{}", uuid::Uuid::new_v4().simple()),
            name,
            arguments_json: arguments.to_string(),
        })
        .collect();
    if !result.tool_calls.is_empty() {
        result.stop_reason = "tool_calls".into();
    } else if result.content.is_empty() {
        return Err(BROKEN_CALL.into());
    }
    Ok(())
}

const WARM_TIMEOUT_MS: u64 = 5_000;

/// Open the connection the next `chat_completion` of this profile will use:
/// name lookup and TLS cost about a second, and `network` keeps the
/// connection for reuse. An empty request to the provider's root, through the
/// same no-redirect client a chat takes. Carries no key and no text.
pub async fn handle_connection_warm(
    caller: &mut impl ActionCaller,
    params_json: &[u8],
    db: &AiDb,
) -> Result<Vec<u8>, String> {
    let body: serde_json::Value =
        serde_json::from_slice(params_json).map_err(|e| format!("invalid JSON params: {e}"))?;
    // the same resolution as a chat, so both reach the same host
    let mut probe = serde_json::json!({"messages": [{"role": "user", "content": "-"}]});
    for field in ["agent_id", "provider", "base_url", "model", "api_key_env"] {
        if let Some(v) = body.get(field).filter(|v| !v.is_null()) {
            probe[field] = v.clone();
        }
    }
    let mut params = request::parse_request(probe.to_string().as_bytes())?;
    resolve_params(&mut params, db)?;
    let provider: &'static dyn Provider = match params.provider {
        RequestProvider::Anthropic => &AnthropicProvider,
        RequestProvider::OpenAi => &OpenAiCompatProvider,
    };
    let url = root_of(&provider.build_http_request(&params, "").url)
        .ok_or("the profile has no usable base_url")?;
    let started = Instant::now();
    let req = serde_json::json!({
        "method": "HEAD", "url": url, "timeout_ms": WARM_TIMEOUT_MS, "max_retries": 0,
    });
    let resp = caller
        .call_action(
            "http_request",
            req.to_string().as_bytes(),
            WARM_TIMEOUT_MS as u32,
        )
        .await
        .map_err(|e| format!("network plugin call failed: {e}"))?;
    if resp.status != vynkor_sdk::proto::ActionStatus::ActionOk as i32 {
        return Err(format!("network plugin error: {}", resp.error));
    }
    // any HTTP status will do: the connection is what was wanted
    serde_json::to_vec(
        &serde_json::json!({"ok": true, "took_ms": started.elapsed().as_millis() as u64}),
    )
    .map_err(|e| e.to_string())
}

/// `https://host[:port]/` of a URL.
fn root_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    // credentials in the address stay out of it
    let host = host.rsplit('@').next()?;
    (!host.is_empty()).then(|| format!("{scheme}://{host}/"))
}

/// How a streamed `chat_completion` ended without an error.
#[derive(Debug, PartialEq, Eq)]
pub enum StreamEnd {
    Done,
    /// The caller's `SessionClose`: the kernel already evicted our session,
    /// so nothing more may be sent on it.
    Cancelled,
}

/// Cap on an error body collected from a non-2xx streamed response.
const MAX_STREAM_ERROR_BODY: usize = 64 * 1024;

/// CD-03: `chat_completion` with `streaming: true`. Streams the provider's
/// SSE through `network`'s streaming `http_request` and forwards text as it
/// arrives. Session frames go out on `out` (the loop's reply channel) under
/// `action_id`, the id this request arrived with:
///
/// 1. `ActionResponse{OK}` with `{"model": ...}` once the provider answered
///    2xx — anything failing before that is a plain error reply;
/// 2. `ActionResponseChunk`s of `{"type":"delta","text":...}`;
/// 3. one `{"type":"done","result":<ChatResult>}` chunk — the same object
///    the buffered path returns, with tool calls and usage;
/// 4. `SessionClose{"done"}`.
///
/// `Err` after acceptance becomes an error `ActionResponse` (the caller of
/// this fn sends it). `cancel` fires on the caller's `SessionClose`; the
/// upstream session is closed too, so the provider stops generating.
pub async fn handle_chat_completion_stream(
    caller: &mut OutboundHandle,
    meta: &CallMeta,
    action_id: &str,
    params_json: &[u8],
    db: &AiDb,
    out: &mpsc::Sender<Envelope>,
    mut cancel: oneshot::Receiver<()>,
) -> Result<StreamEnd, String> {
    let PreparedChat {
        params,
        provider,
        api_key,
    } = prepare_chat(caller, params_json, db).await?;
    let mut attempt = crate::telemetry::Attempt::chat(db, &meta.caller, &meta.tags, &params);
    let http_req = provider.build_stream_request(&params, &api_key);
    let http_req_json = serde_json::to_vec(&http_req)
        .map_err(|e| format!("failed to encode outbound http request: {e}"))?;
    let mut up = caller
        .open_stream("http_request", http_req_json, params.timeout_ms as u32)
        .await
        .map_err(|e| format!("network plugin call failed: {e}"))?;

    let status = match up.events.recv().await {
        Some(UpstreamEvent::Accepted(head)) => serde_json::from_slice::<serde_json::Value>(&head)
            .ok()
            .and_then(|h| h["status"].as_u64())
            .unwrap_or(0),
        Some(UpstreamEvent::Failed(e)) => return Err(format!("network plugin error: {e}")),
        Some(other) => {
            return Err(format!(
                "unexpected upstream frame before acceptance: {other:?}"
            ))
        }
        None => return Err("ai: outbound loop closed".into()),
    };
    if !(200..300).contains(&status) {
        let mut body = Vec::new();
        while let Some(UpstreamEvent::Chunk(c)) = up.events.recv().await {
            body.extend_from_slice(&c);
            if body.len() >= MAX_STREAM_ERROR_BODY {
                caller.close_stream(&up.action_id).await;
                break;
            }
        }
        return Err(format!(
            "provider returned HTTP {status}: {}",
            String::from_utf8_lossy(&body)
        ));
    }

    let emit = |env: Envelope| async move {
        out.send(env)
            .await
            .map_err(|_| "ai: reply channel closed".to_string())
    };
    let head = serde_json::to_vec(&serde_json::json!({"model": params.model}))
        .map_err(|e| format!("failed to encode stream head: {e}"))?;
    emit(ok_response(action_id, head)).await?;

    attempt.http_attempts = Some(1);
    let mut sse = SseDecoder::new();
    let mut parser = provider.stream_parser();
    let mut sieve = (!params.tools.is_empty()).then(vynkor_tool_markup::Sieve::default);
    let mut seq = 0u32;
    let fed: Result<(), String> = loop {
        tokio::select! {
            _ = &mut cancel => {
                caller.close_stream(&up.action_id).await;
                attempt.cancelled();
                return Ok(StreamEnd::Cancelled);
            }
            ev = up.events.recv() => match ev {
                Some(UpstreamEvent::Chunk(bytes)) => {
                    let step = (|| {
                        let mut deltas = Vec::new();
                        for data in sse.feed(&bytes)? {
                            deltas.extend(parser.feed(&data)?);
                        }
                        Ok::<_, String>(deltas)
                    })();
                    match step {
                        Ok(deltas) => {
                            for StreamDelta::Text(text) in deltas {
                                attempt.first_text();
                                let text = match &mut sieve {
                                    Some(s) => s.feed(&text),
                                    None => text,
                                };
                                if text.is_empty() {
                                    continue;
                                }
                                let chunk = serde_json::to_vec(
                                    &serde_json::json!({"type": "delta", "text": text}),
                                )
                                .map_err(|e| format!("failed to encode delta: {e}"))?;
                                emit(response_chunk(action_id, seq, chunk)).await?;
                                seq += 1;
                            }
                        }
                        Err(e) => break Err(e),
                    }
                }
                Some(UpstreamEvent::Done) => break Ok(()),
                Some(UpstreamEvent::Failed(e)) => return Err(format!("network plugin error: {e}")),
                Some(UpstreamEvent::Accepted(_)) => {}
                None => return Err("ai: outbound loop closed".into()),
            },
        }
    };
    if let Err(e) = fed {
        caller.close_stream(&up.action_id).await;
        return Err(e);
    }

    let held = sieve.map(|mut s| s.rest()).unwrap_or_default();
    if !held.is_empty() {
        let chunk = serde_json::to_vec(&serde_json::json!({"type": "delta", "text": held}))
            .map_err(|e| format!("failed to encode delta: {e}"))?;
        emit(response_chunk(action_id, seq, chunk)).await?;
        seq += 1;
    }

    let mut result = parser.finish()?;
    let broken = take_written_calls(&mut result, &params);
    crate::tool_names::restore(&mut result.tool_calls, &params.tools);
    attempt.observe(&result);
    record_chat_usage(db, meta, &params, &result);
    broken?;
    let done = serde_json::to_vec(&serde_json::json!({"type": "done", "result": result}))
        .map_err(|e| format!("failed to encode result: {e}"))?;
    emit(response_chunk(action_id, seq, done)).await?;
    emit(Envelope {
        payload: Some(envelope::Payload::SessionClose(SessionClose {
            action_id: action_id.to_string(),
            reason: "done".into(),
        })),
        ..Default::default()
    })
    .await?;
    Ok(StreamEnd::Done)
}

fn ok_response(action_id: &str, data_json: Vec<u8>) -> Envelope {
    Envelope {
        payload: Some(envelope::Payload::ActionResponse(ActionResponse {
            action_id: action_id.to_string(),
            status: ActionStatus::ActionOk as i32,
            data_json,
            error: String::new(),
        })),
        ..Default::default()
    }
}

fn response_chunk(action_id: &str, seq: u32, chunk: Vec<u8>) -> Envelope {
    Envelope {
        payload: Some(envelope::Payload::ActionResponseChunk(
            ActionResponseChunk {
                action_id: action_id.to_string(),
                seq,
                chunk,
            },
        )),
        ..Default::default()
    }
}

pub async fn handle_embedding(
    caller: &mut impl ActionCaller,
    meta: &CallMeta,
    params_json: &[u8],
    db: &AiDb,
) -> Result<Vec<u8>, String> {
    let mut params = request::parse_embedding_request(params_json)?;
    resolve_embedding_params(&mut params, db)?;

    let allowed_key_envs = request::parse_allowed_key_envs(
        &std::env::var(request::ALLOWED_KEY_ENVS_ENV).unwrap_or_default(),
    );
    let api_key = if request::is_keyless_local(&params.base_url, &params.api_key_env) {
        String::new()
    } else {
        if !request::is_allowed_key_env(&params.api_key_env, &allowed_key_envs) {
            return Err(format!(
                "api_key_env '{}' is not in the operator's {} allowlist",
                params.api_key_env,
                request::ALLOWED_KEY_ENVS_ENV
            ));
        }
        crate::key_resolve::resolve_api_key(caller, &params.api_key_env).await?
    };

    let provider: &dyn EmbeddingProvider = &OpenAiCompatProvider;

    let mut attempt = crate::telemetry::Attempt::embedding(
        db,
        &meta.caller,
        &meta.tags,
        &params.model,
        params.agent_id.as_deref(),
    );
    let http_req = provider.build_embedding_request(&params, &api_key);
    let http_req_json = serde_json::to_vec(&http_req)
        .map_err(|e| format!("failed to encode outbound http request: {e}"))?;

    let action_resp = caller
        .call_action("http_request", &http_req_json, params.timeout_ms as u32)
        .await
        .map_err(|e| format!("network plugin call failed: {e}"))?;

    if action_resp.status != vynkor_sdk::proto::ActionStatus::ActionOk as i32 {
        return Err(format!("network plugin error: {}", action_resp.error));
    }

    let net_resp: NetworkHttpResponse = serde_json::from_slice(&action_resp.data_json)
        .map_err(|e| format!("malformed network response: {e}"))?;

    attempt.http_attempts = net_resp.http_attempts;
    if !(200..300).contains(&net_resp.status) {
        attempt.failed();
        return Err(format!(
            "provider returned HTTP {}: {}",
            net_resp.status, net_resp.body
        ));
    }

    let body_bytes: Vec<u8> = match net_resp.body_encoding.as_str() {
        "base64" => {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(&net_resp.body)
                .map_err(|e| format!("malformed base64 response body: {e}"))?
        }
        _ => net_resp.body.into_bytes(),
    };

    let (expected, many) = match &params.input {
        request::EmbedInput::One(_) => (1, false),
        request::EmbedInput::Many(v) => (v.len(), true),
    };
    let result = provider.parse_embedding_response(&body_bytes, expected, many)?;

    attempt.complete(result.usage);
    let model_id = params.model.clone();
    if let Err(e) = db.record_usage(&meta.usage_row(&params.agent_id, &model_id, &result.usage)) {
        eprintln!("[ai] failed to record usage: {e}");
    }
    let _ = db.touch_model(&model_id);

    serde_json::to_vec(&result).map_err(|e| format!("failed to encode response: {e}"))
}

fn resolve_embedding_params(params: &mut EmbeddingParams, db: &AiDb) -> Result<(), String> {
    if let Some(aid) = params.agent_id.clone() {
        let agent = db
            .get_agent(&aid)
            .map_err(|e| format!("agent lookup failed: {e}"))?
            .ok_or_else(|| format!("unknown agent: {aid}"))?;
        let m = db
            .get_model(&agent.model_id)
            .map_err(|e| format!("model lookup failed: {e}"))?
            .ok_or_else(|| {
                format!(
                    "agent '{}' references unknown model '{}'",
                    agent.id, agent.model_id
                )
            })?;
        params.model = m.id.clone();
        params.base_url = m.base_url.clone();
        params.api_key_env = m.api_key_env.clone();
        params.provider = match m.provider.as_str() {
            "openai" => RequestProvider::OpenAi,
            other => return Err(format!("unsupported provider: {other}")),
        };
        return Ok(());
    }
    if !params.model.is_empty() {
        if let Some(m) = db
            .get_model(&params.model)
            .map_err(|e| format!("model lookup failed: {e}"))?
        {
            params.provider = match m.provider.as_str() {
                "openai" => RequestProvider::OpenAi,
                other => return Err(format!("unsupported provider: {other}")),
            };
            params.base_url = m.base_url.clone();
            params.api_key_env = m.api_key_env.clone();
            params.model = m.id.clone();
            return Ok(());
        }
    }
    if params.model.is_empty() {
        return Err("missing required field: model".to_string());
    }
    if params.base_url.is_empty() {
        return Err("missing required field: base_url".to_string());
    }
    if params.api_key_env.is_empty() && !request::is_loopback_url(&params.base_url) {
        return Err("missing required field: api_key_env".to_string());
    }
    Ok(())
}

/// Resolve the effective model/endpoint for a request: an `agent_id` (or a
/// bare `model` id) is looked up in the database, which carries the
/// provider/base_url/api_key_env that the operator configured or discovery
/// found. Unknown models with fully explicit legacy fields still work.
fn resolve_params(params: &mut ChatCompletionParams, db: &AiDb) -> Result<(), String> {
    let agent = match &params.agent_id {
        Some(aid) => Some(
            db.get_agent(aid)
                .map_err(|e| format!("agent lookup failed: {e}"))?
                .ok_or_else(|| format!("unknown agent: {aid}"))?,
        ),
        None => None,
    };

    let model_id = agent
        .as_ref()
        .map(|a| a.model_id.clone())
        .unwrap_or_else(|| params.model.clone());

    let stored = db
        .get_model(&model_id)
        .map_err(|e| format!("model lookup failed: {e}"))?;
    match stored {
        Some(m) => {
            params.model = m.id.clone();
            params.provider = match m.provider.as_str() {
                "anthropic" => RequestProvider::Anthropic,
                "openai" => RequestProvider::OpenAi,
                other => return Err(format!("unsupported provider: {other}")),
            };
            params.base_url =
                if m.base_url.is_empty() && params.provider == RequestProvider::Anthropic {
                    request::DEFAULT_ANTHROPIC_BASE_URL.to_string()
                } else {
                    m.base_url.clone()
                };
            params.api_key_env = m.api_key_env.clone();
        }
        None => {
            if let Some(a) = &agent {
                return Err(format!(
                    "agent '{}' references unknown model '{model_id}'",
                    a.id
                ));
            }
            if params.model.is_empty() {
                return Err("missing required field: model".to_string());
            }
            // parse_request only leaves both empty when the caller named a
            // model id alone, expecting the host to know it
            if params.base_url.is_empty() && params.api_key_env.is_empty() {
                return Err(format!(
                    "unknown model '{model_id}': not in list_models; \
                     pass provider, base_url and api_key_env to use it ad hoc"
                ));
            }
            if params.base_url.is_empty() && params.provider == RequestProvider::OpenAi {
                return Err("missing required field: base_url".to_string());
            }
            if params.api_key_env.is_empty() && !request::is_loopback_url(&params.base_url) {
                return Err("missing required field: api_key_env".to_string());
            }
        }
    }

    if let Some(a) = agent {
        params.system_prompt = if a.system_prompt.is_empty() {
            None
        } else {
            Some(a.system_prompt.clone())
        };
    }
    Ok(())
}

/// One `list_models` row as callers see it. `api_key_env` stays host-side:
/// it names an operator env var, which is none of the caller's business
/// (CD-00). The plugin still resolves keys from the stored [`Model`].
///
/// [`Model`]: crate::db::Model
#[derive(serde::Serialize)]
struct ModelInfo<'a> {
    id: &'a str,
    provider: &'a str,
    base_url: &'a str,
    is_default: bool,
    discovered_at: Option<i64>,
    last_seen: i64,
}

/// `list_models` — every model the plugin can complete with, config-declared
/// or discovered, with the `is_default` flag the client uses to preselect.
pub fn handle_list_models(db: &AiDb) -> Result<Vec<u8>, String> {
    let models = db.list_models().map_err(|e| format!("db error: {e}"))?;
    let rows: Vec<ModelInfo> = models
        .iter()
        .map(|m| ModelInfo {
            id: &m.id,
            provider: &m.provider,
            base_url: &m.base_url,
            is_default: m.is_default,
            discovered_at: m.discovered_at,
            last_seen: m.last_seen,
        })
        .collect();
    serde_json::to_vec(&rows).map_err(|e| format!("failed to encode response: {e}"))
}

/// `list_agents` — named agent profiles (model + framing) the client offers
/// as conversation personas.
pub fn handle_list_agents(db: &AiDb) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&db.list_agents().map_err(|e| format!("db error: {e}"))?)
        .map_err(|e| format!("failed to encode response: {e}"))
}

/// `usage_stats` — token usage analytics aggregated over all recorded calls.
pub fn handle_goal_cost(db: &AiDb, params: &[u8]) -> Result<Vec<u8>, String> {
    let tags = request::parse_usage_tags(params);
    if tags.goal_id.is_empty() {
        return Err("goal_id is required".into());
    }
    serde_json::to_vec(&crate::telemetry::goal_cost(db, &tags.goal_id).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

/// `usage_period`: what was spent between two moments, and on what.
pub fn handle_usage_period(db: &AiDb, params: &[u8]) -> Result<Vec<u8>, String> {
    #[derive(serde::Deserialize)]
    struct Params {
        from_ms: i64,
        to_ms: Option<i64>,
        top: Option<u32>,
    }
    let p: Params = serde_json::from_slice(params).map_err(|e| format!("invalid params: {e}"))?;
    let to = p.to_ms.unwrap_or(i64::MAX);
    let data = crate::telemetry::period(db, p.from_ms, to, p.top.unwrap_or(5).min(50))
        .map_err(|e| format!("db error: {e}"))?;
    serde_json::to_vec(&data).map_err(|e| format!("failed to encode response: {e}"))
}

pub fn handle_usage_stats(db: &AiDb) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&db.usage_stats().map_err(|e| format!("db error: {e}"))?)
        .map_err(|e| format!("failed to encode response: {e}"))
}

/// `refresh_models` — pull the configured providers' model lists and upsert
/// them into the database.
pub async fn handle_refresh_models(
    caller: &mut impl ActionCaller,
    db: &AiDb,
    sources: &[DiscoverySource],
) -> Result<Vec<u8>, String> {
    let result = discovery::refresh_models(caller, db, sources).await?;
    serde_json::to_vec(&result).map_err(|e| format!("failed to encode response: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_half_written_call_is_an_error_and_only_with_tools() {
        let with = |tools: serde_json::Value| {
            let p = serde_json::json!({"provider": "openai", "base_url": "http://localhost:1/v1",
                "model": "m", "messages": [{"role": "user", "content": "x"}], "tools": tools});
            request::parse_request(&serde_json::to_vec(&p).unwrap()).unwrap()
        };
        let half = "<｜DSML｜function_calls><｜DSML｜invoke name=\"a\"><｜DSML｜parameter name=\"b";
        let result = || ChatResult {
            content: half.into(),
            tool_calls: Vec::new(),
            stop_reason: "length".into(),
            usage: Default::default(),
        };
        let tools = with(serde_json::json!([{"name": "a", "input_schema": {}}]));
        assert_eq!(
            take_written_calls(&mut result(), &tools),
            Err(BROKEN_CALL.to_string())
        );
        let mut plain = result();
        take_written_calls(&mut plain, &with(serde_json::json!([]))).unwrap();
        assert_eq!(plain.content, half);
    }

    use crate::db::{Agent, Model};

    fn db_with_fixtures() -> AiDb {
        let db = AiDb::open(None).unwrap();
        db.upsert_model(&Model {
            id: "llama3.2".into(),
            provider: "openai".into(),
            base_url: "http://localhost:11434/v1".into(),
            api_key_env: "OLLAMA_API_KEY".into(),
            is_default: true,
            discovered_at: None,
            last_seen: 0,
        })
        .unwrap();
        db.upsert_model(&Model {
            id: "claude-sonnet-5".into(),
            provider: "anthropic".into(),
            base_url: "https://api.anthropic.com".into(),
            api_key_env: "ANTHROPIC_API_KEY".into(),
            is_default: false,
            discovered_at: None,
            last_seen: 0,
        })
        .unwrap();
        db.upsert_agent(&Agent {
            id: "code".into(),
            name: "Coder".into(),
            model_id: "llama3.2".into(),
            system_prompt: "write only code".into(),
            goal: String::new(),
            description: String::new(),
            is_default: true,
            created_at: 0,
        })
        .unwrap();
        db
    }

    fn params(
        agent_id: Option<&str>,
        model: &str,
        provider: &str,
        base: &str,
        env: &str,
    ) -> ChatCompletionParams {
        ChatCompletionParams {
            provider: match provider {
                "anthropic" => RequestProvider::Anthropic,
                _ => RequestProvider::OpenAi,
            },
            base_url: base.into(),
            model: model.into(),
            api_key_env: env.into(),
            messages: vec![request::Message {
                role: "user".into(),
                content: "hi".into(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: None,
            }],
            max_tokens: 128,
            timeout_ms: 1000,
            tools: Vec::new(),
            max_retries: request::DEFAULT_MAX_RETRIES,
            retry_backoff_ms: request::DEFAULT_RETRY_BACKOFF_MS,
            agent_id: agent_id.map(str::to_string),
            system_prompt: None,
        }
    }

    #[test]
    fn resolves_agent_from_db() {
        let db = db_with_fixtures();
        let mut p = params(Some("code"), "", "openai", "", "");
        resolve_params(&mut p, &db).unwrap();
        assert_eq!(p.model, "llama3.2");
        assert_eq!(p.base_url, "http://localhost:11434/v1");
        assert_eq!(p.api_key_env, "OLLAMA_API_KEY");
        assert_eq!(p.system_prompt.as_deref(), Some("write only code"));
    }

    #[test]
    fn resolves_model_by_id_from_db() {
        let db = db_with_fixtures();
        let mut p = params(None, "claude-sonnet-5", "", "", "");
        resolve_params(&mut p, &db).unwrap();
        assert_eq!(p.provider, RequestProvider::Anthropic);
        assert_eq!(p.base_url, "https://api.anthropic.com");
        assert_eq!(p.api_key_env, "ANTHROPIC_API_KEY");
        assert!(p.system_prompt.is_none());
    }

    #[test]
    fn unknown_agent_is_error() {
        let db = db_with_fixtures();
        let mut p = params(Some("nope"), "", "openai", "", "");
        let err = resolve_params(&mut p, &db).unwrap_err();
        assert!(err.contains("unknown agent"), "error was: {err}");
    }

    #[test]
    fn agent_with_unknown_model_is_error() {
        let db = db_with_fixtures();
        let mut p = params(Some("code"), "", "openai", "", "");
        db.delete_model("llama3.2").unwrap();
        let err = resolve_params(&mut p, &db).unwrap_err();
        assert!(err.contains("unknown model"), "error was: {err}");
    }

    #[test]
    fn legacy_call_without_db_model_still_works() {
        let db = db_with_fixtures();
        let mut p = params(None, "my-custom", "openai", "http://x/v1", "OPENAI_API_KEY");
        resolve_params(&mut p, &db).unwrap();
        assert_eq!(p.model, "my-custom");
        assert_eq!(p.base_url, "http://x/v1");
    }

    #[test]
    fn legacy_openai_without_base_url_is_error() {
        let db = db_with_fixtures();
        let mut p = params(None, "my-custom", "openai", "", "OPENAI_API_KEY");
        let err = resolve_params(&mut p, &db).unwrap_err();
        assert!(err.contains("base_url"), "error was: {err}");
    }

    // the phone names a list_models entry by id alone (CD-03 smoke test
    // found parse_request rejecting it before the db lookup ran)
    #[test]
    fn model_id_alone_resolves_through_parse_and_db() {
        let db = db_with_fixtures();
        let body = br#"{"model":"llama3.2","messages":[{"role":"user","content":"hi"}]}"#;
        let mut p = request::parse_request(body).unwrap();
        resolve_params(&mut p, &db).unwrap();
        assert_eq!(p.provider, RequestProvider::OpenAi);
        assert_eq!(p.base_url, "http://localhost:11434/v1");
        assert_eq!(p.api_key_env, "OLLAMA_API_KEY");
    }

    #[test]
    fn unknown_model_id_alone_is_a_clear_error() {
        let db = db_with_fixtures();
        let body = br#"{"model":"nope","messages":[{"role":"user","content":"hi"}]}"#;
        let mut p = request::parse_request(body).unwrap();
        let err = resolve_params(&mut p, &db).unwrap_err();
        assert!(err.contains("unknown model 'nope'"), "error was: {err}");
    }

    #[test]
    fn list_models_and_agents_serialize() {
        let db = db_with_fixtures();
        let models: Vec<serde_json::Value> =
            serde_json::from_slice(&handle_list_models(&db).unwrap()).unwrap();
        assert_eq!(models.len(), 2);
        let agents: Vec<crate::db::Agent> =
            serde_json::from_slice(&handle_list_agents(&db).unwrap()).unwrap();
        assert_eq!(agents.len(), 1);
        assert!(agents[0].is_default);
    }

    /// CD-00: `list_models` output is exactly what plugin.json declares, and
    /// never names the operator's API-key env var.
    #[test]
    fn test_list_models_contract() {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let spec = manifest["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "list_models")
            .expect("list_models action spec");
        assert_eq!(spec["output"]["type"], "array");
        let declared = spec["output"]["items"]["properties"]
            .as_object()
            .expect("list_models output item properties");
        assert!(!declared.contains_key("api_key_env"));

        let db = db_with_fixtures();
        let rows: Vec<serde_json::Value> =
            serde_json::from_slice(&handle_list_models(&db).unwrap()).unwrap();
        assert!(!rows.is_empty());
        for row in &rows {
            let row = row.as_object().unwrap();
            assert!(
                !row.contains_key("api_key_env"),
                "leaks api_key_env: {row:?}"
            );
            for (key, value) in row {
                let prop = declared
                    .get(key)
                    .unwrap_or_else(|| panic!("`{key}` not in plugin.json output schema"));
                let ok = match &prop["type"] {
                    serde_json::Value::String(t) => json_type_matches(t, value),
                    serde_json::Value::Array(ts) => ts
                        .iter()
                        .any(|t| json_type_matches(t.as_str().unwrap(), value)),
                    other => panic!("unexpected schema type for `{key}`: {other}"),
                };
                assert!(ok, "`{key}` = {value} does not match {}", prop["type"]);
            }
            for key in declared.keys() {
                assert!(
                    row.contains_key(key),
                    "schema declares `{key}` but rows lack it"
                );
            }
        }
    }

    fn json_type_matches(t: &str, v: &serde_json::Value) -> bool {
        match t {
            "string" => v.is_string(),
            "boolean" => v.is_boolean(),
            "integer" => v.is_i64() || v.is_u64(),
            "number" => v.is_number(),
            "null" => v.is_null(),
            "array" => v.is_array(),
            "object" => v.is_object(),
            _ => false,
        }
    }

    #[test]
    fn usage_stats_serialize() {
        let db = db_with_fixtures();
        db.record_usage(&UsageRow {
            agent_id: "code".into(),
            model_id: "llama3.2".into(),
            input_tokens: 3,
            output_tokens: 1,
            ..Default::default()
        })
        .unwrap();
        let stats: crate::db::UsageStats =
            serde_json::from_slice(&handle_usage_stats(&db).unwrap()).unwrap();
        assert_eq!(stats.totals.requests, 1);
        assert_eq!(stats.totals.input_tokens, 3);
    }

    /// Fake outbound: `secret_get` -> not found (env var wins), `http_request`
    /// -> canned `/embeddings` reply built from the posted `input`.
    struct FakeNet {
        http_bodies: Vec<serde_json::Value>,
    }

    impl ActionCaller for FakeNet {
        fn call_action(
            &mut self,
            action: &str,
            params_json: &[u8],
            _timeout_ms: u32,
        ) -> impl std::future::Future<
            Output = Result<vynkor_sdk::proto::ActionResponse, vynkor_sdk::VynkorError>,
        > + Send {
            let data = if action == "secret_get" {
                serde_json::json!({"found": false})
            } else {
                let req: serde_json::Value = serde_json::from_slice(params_json).unwrap();
                let body: serde_json::Value =
                    serde_json::from_str(req["body"].as_str().unwrap()).unwrap();
                self.http_bodies.push(body.clone());
                let n = match &body["input"] {
                    serde_json::Value::Array(a) => a.len(),
                    _ => 1,
                };
                // provider answers in REVERSE order, tagged with `index`
                let data: Vec<_> = (0..n)
                    .rev()
                    .map(|i| serde_json::json!({"index": i, "embedding": [i as f32, 1.0]}))
                    .collect();
                let provider_body = serde_json::json!({
                    "data": data, "model": "m", "usage": {"prompt_tokens": 3, "total_tokens": 3}
                });
                serde_json::json!({"status": 200, "body": provider_body.to_string(), "body_encoding": "utf8"})
            };
            let resp = vynkor_sdk::proto::ActionResponse {
                status: vynkor_sdk::proto::ActionStatus::ActionOk as i32,
                data_json: data.to_string().into_bytes(),
                ..Default::default()
            };
            async move { Ok(resp) }
        }
    }

    /// Keeps the outbound request; answers 401 as a provider's root does.
    struct Root(Vec<serde_json::Value>);

    impl ActionCaller for Root {
        fn call_action(
            &mut self,
            action: &str,
            params_json: &[u8],
            _timeout_ms: u32,
        ) -> impl std::future::Future<
            Output = Result<vynkor_sdk::proto::ActionResponse, vynkor_sdk::VynkorError>,
        > + Send {
            assert_eq!(action, "http_request", "no key is looked up");
            self.0.push(serde_json::from_slice(params_json).unwrap());
            async move {
                Ok(vynkor_sdk::proto::ActionResponse {
                    status: vynkor_sdk::proto::ActionStatus::ActionOk as i32,
                    data_json: br#"{"status":401,"body":""}"#.to_vec(),
                    ..Default::default()
                })
            }
        }
    }

    #[tokio::test]
    async fn a_warm_connection_goes_to_the_root_with_no_key_and_no_text() {
        let db = db_with_fixtures();
        let mut net = Root(Vec::new());
        let params = serde_json::json!({
            "provider": "openai", "base_url": "https://api.example.com:8443/v1", "model": "m",
            "api_key_env": "EMBED_TEST_KEY",
        });
        let out = handle_connection_warm(&mut net, params.to_string().as_bytes(), &db)
            .await
            .unwrap();
        let out: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(net.0.len(), 1);
        assert_eq!(net.0[0]["url"], "https://api.example.com:8443/");
        assert_eq!(net.0[0]["method"], "HEAD");
        assert!(net.0[0].get("headers").is_none() && net.0[0].get("body").is_none());
        assert_eq!(
            root_of("https://u:p@h.io/v1").as_deref(),
            Some("https://h.io/")
        );
    }

    async fn run_embedding(input: serde_json::Value) -> (serde_json::Value, FakeNet) {
        std::env::set_var(request::ALLOWED_KEY_ENVS_ENV, "EMBED_TEST_KEY");
        std::env::set_var("EMBED_TEST_KEY", "k");
        let db = db_with_fixtures();
        let mut net = FakeNet {
            http_bodies: Vec::new(),
        };
        let params = serde_json::json!({
            "provider": "openai", "base_url": "http://x/v1", "model": "m",
            "api_key_env": "EMBED_TEST_KEY", "input": input,
        });
        let body = params.to_string();
        let meta = CallMeta::new("test", body.as_bytes());
        let out = handle_embedding(&mut net, &meta, body.as_bytes(), &db)
            .await
            .unwrap();
        (serde_json::from_slice(&out).unwrap(), net)
    }

    #[tokio::test]
    async fn embedding_single_input_unchanged() {
        let (out, net) = run_embedding(serde_json::json!("hello")).await;
        assert!(out.get("embedding").is_some());
        assert!(out.get("embeddings").is_none());
        assert_eq!(out["dim"], 2);
        assert_eq!(net.http_bodies[0]["input"], "hello");
    }

    #[tokio::test]
    async fn embedding_array_input_one_request() {
        let (out, net) = run_embedding(serde_json::json!(["a", "b", "c"])).await;
        assert_eq!(net.http_bodies.len(), 1, "exactly one POST");
        assert_eq!(
            net.http_bodies[0]["input"],
            serde_json::json!(["a", "b", "c"])
        );
        assert!(out.get("embedding").is_none());
        let e = out["embeddings"].as_array().unwrap();
        assert_eq!(e.len(), 3);
        // ordered by provider `index`, not by arrival
        assert_eq!(e[0][0], 0.0);
        assert_eq!(e[2][0], 2.0);
    }
}
