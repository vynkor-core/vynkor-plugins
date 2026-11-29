//! Operator-supplied configuration for the `ai` plugin, read from env vars
//! set in the kernel's `plugins.d/ai.yaml` (the plugin reads no config file
//! itself — same mechanism as `AI_PLUGIN_ALLOWED_KEY_ENVS`). Three optional
//! JSON vars:
//!
//! - `AI_PLUGIN_MODELS` — models declared by hand (required for providers
//!   without a discovery API, e.g. Anthropic).
//! - `AI_PLUGIN_AGENTS` — named agent profiles (model + framing).
//! - `AI_PLUGIN_DISCOVERY` — providers whose model lists are pulled
//!   automatically (`refresh_models` action / on startup).
//! - `AI_PLUGIN_CALLER_QUOTA` — per-caller budget for `chat_completion` and
//!   `embedding` (CD-09); unset = unlimited. See [`CallerQuota`].

use crate::db::{Agent, Model};

pub const MODELS_ENV: &str = "AI_PLUGIN_MODELS";
pub const AGENTS_ENV: &str = "AI_PLUGIN_AGENTS";
pub const DISCOVERY_ENV: &str = "AI_PLUGIN_DISCOVERY";
pub const CALLER_QUOTA_ENV: &str = "AI_PLUGIN_CALLER_QUOTA";

/// CD-09: how much one caller (the kernel-stamped `caller_plugin_id`; a
/// remote device's `device_id`) may spend of the host's model budget within
/// a rolling window. Counted from the `usage` table, so it survives plugin
/// restarts. Each limit is optional; a request is refused once the caller
/// has reached either. `exempt` callers (e.g. host-local `agent`) are never
/// limited.
#[derive(Debug, Clone, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CallerQuota {
    #[serde(default = "default_quota_window_secs")]
    pub window_secs: u64,
    #[serde(default)]
    pub max_requests: Option<u64>,
    /// input + output tokens
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub exempt: Vec<String>,
}

fn default_quota_window_secs() -> u64 {
    86_400
}

/// Parse `AI_PLUGIN_CALLER_QUOTA`. A quota that limits nothing or has a zero
/// window is rejected rather than silently meaning "unlimited".
pub fn parse_caller_quota(raw: &str) -> Result<CallerQuota, String> {
    let q: CallerQuota = serde_json::from_str(raw)
        .map_err(|e| format!("{CALLER_QUOTA_ENV} is not valid JSON: {e}"))?;
    if q.window_secs == 0 {
        return Err(format!("{CALLER_QUOTA_ENV}: window_secs must be > 0"));
    }
    if q.max_requests.is_none() && q.max_tokens.is_none() {
        return Err(format!(
            "{CALLER_QUOTA_ENV}: set max_requests and/or max_tokens"
        ));
    }
    Ok(q)
}

/// A source to pull a model list from. `provider` is `"ollama"` or `"openai"`;
/// `ollama` hits `GET {base_url}/api/tags`, `openai` hits
/// `GET {base_url}/models` with `Authorization: Bearer <key>`.
#[derive(Debug, Clone, serde::Deserialize, PartialEq, Default)]
pub struct DiscoverySource {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key_env: String,
}

/// Parsed plugin config. Env vars are optional JSON; absent/malformed vars
/// degrade to empty config (the plugin still serves configured models).
#[derive(Debug, Clone, Default)]
pub struct AiConfig {
    pub models: Vec<Model>,
    pub agents: Vec<Agent>,
    pub discovery: Vec<DiscoverySource>,
    pub caller_quota: QuotaSetting,
}

/// `AI_PLUGIN_CALLER_QUOTA` as read at startup.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum QuotaSetting {
    /// unset: no per-caller limit (the kernel's generic per-caller rate and
    /// concurrency limits still apply)
    #[default]
    Unlimited,
    Limited(CallerQuota),
    /// set but unparseable: fail closed — refusing every metered call with
    /// the parse error beats silently dropping a limit the operator asked for
    Invalid(String),
}

fn parse_json<T: serde::de::DeserializeOwned>(name: &str, raw: &str) -> Result<Vec<T>, String> {
    serde_json::from_str::<Vec<T>>(raw).map_err(|e| format!("{name} is not valid JSON: {e}"))
}

/// Read the `AI_PLUGIN_*` env vars and parse them into [`AiConfig`].
pub fn from_env() -> AiConfig {
    let mut cfg = AiConfig::default();

    if let Some(raw) = std::env::var(MODELS_ENV).ok().filter(|s| !s.is_empty()) {
        match parse_json::<Model>(MODELS_ENV, &raw) {
            Ok(models) => cfg.models = models,
            Err(e) => eprintln!("[ai] config: {e} (ignoring {MODELS_ENV})"),
        }
    }
    if let Some(raw) = std::env::var(AGENTS_ENV).ok().filter(|s| !s.is_empty()) {
        match parse_json::<Agent>(AGENTS_ENV, &raw) {
            Ok(agents) => cfg.agents = agents,
            Err(e) => eprintln!("[ai] config: {e} (ignoring {AGENTS_ENV})"),
        }
    }
    if let Some(raw) = std::env::var(DISCOVERY_ENV).ok().filter(|s| !s.is_empty()) {
        match parse_json::<DiscoverySource>(DISCOVERY_ENV, &raw) {
            Ok(sources) => cfg.discovery = sources,
            Err(e) => eprintln!("[ai] config: {e} (ignoring {DISCOVERY_ENV})"),
        }
    }
    if let Some(raw) = std::env::var(CALLER_QUOTA_ENV)
        .ok()
        .filter(|s| !s.is_empty())
    {
        cfg.caller_quota = match parse_caller_quota(&raw) {
            Ok(q) => QuotaSetting::Limited(q),
            Err(e) => {
                eprintln!("[ai] config: {e} (refusing metered calls until fixed)");
                QuotaSetting::Invalid(e)
            }
        };
    }
    cfg
}

/// Seed the database with declared models/agents, then enforce a single
/// default per table: a config-declared `is_default` wins, otherwise the
/// first stored row.
pub fn seed(db: &crate::db::AiDb, cfg: &AiConfig) -> anyhow::Result<()> {
    let mut default_model: Option<String> = None;
    for m in &cfg.models {
        db.upsert_model(m)?;
        if m.is_default {
            default_model = Some(m.id.clone());
        }
    }
    let mut default_agent: Option<String> = None;
    for a in &cfg.agents {
        db.upsert_agent(a)?;
        if a.is_default {
            default_agent = Some(a.id.clone());
        }
    }

    let model_default = default_model.or_else(|| {
        db.list_models()
            .ok()
            .and_then(|ms| ms.into_iter().find(|m| m.is_default).map(|m| m.id))
            .or_else(|| {
                db.list_models()
                    .ok()
                    .and_then(|ms| ms.first().map(|m| m.id.clone()))
            })
    });
    if let Some(id) = model_default {
        db.set_model_default(&id)?;
    }

    let agent_default = default_agent.or_else(|| {
        db.list_agents()
            .ok()
            .and_then(|as_| as_.into_iter().find(|a| a.is_default).map(|a| a.id))
            .or_else(|| {
                db.list_agents()
                    .ok()
                    .and_then(|as_| as_.first().map(|a| a.id.clone()))
            })
    });
    if let Some(id) = agent_default {
        db.set_agent_default(&id)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_models_json() {
        let raw = r#"[
            {"id":"claude-sonnet-5","provider":"anthropic","api_key_env":"ANTHROPIC_API_KEY","is_default":true},
            {"id":"llama3.2","provider":"openai","base_url":"http://localhost:11434/v1","api_key_env":"OLLAMA_API_KEY"}
        ]"#;
        let models = parse_json::<Model>(MODELS_ENV, raw).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].provider, "anthropic");
        assert!(models[0].is_default);
        assert_eq!(models[1].base_url, "http://localhost:11434/v1");
    }

    #[test]
    fn parses_agents_json() {
        let raw = r#"[
            {"id":"code","name":"Coder","model_id":"qwen2.5-coder","system_prompt":"code only","goal":"help","description":"dev","is_default":true}
        ]"#;
        let agents = parse_json::<Agent>(AGENTS_ENV, raw).unwrap();
        assert_eq!(agents[0].id, "code");
        assert_eq!(agents[0].model_id, "qwen2.5-coder");
        assert_eq!(agents[0].system_prompt, "code only");
    }

    #[test]
    fn parses_discovery_json() {
        let raw = r#"[
            {"provider":"ollama","base_url":"http://localhost:11434"},
            {"provider":"openai","base_url":"https://api.openai.com/v1","api_key_env":"OPENAI_API_KEY"}
        ]"#;
        let sources = parse_json::<DiscoverySource>(DISCOVERY_ENV, raw).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].provider, "ollama");
        assert_eq!(sources[1].api_key_env, "OPENAI_API_KEY");
    }

    #[test]
    fn rejects_invalid_json() {
        assert!(parse_json::<Model>(MODELS_ENV, "not json").is_err());
    }

    #[test]
    fn empty_env_is_default_config() {
        // No env vars set in test process → from_env must not panic.
        let cfg = from_env();
        assert!(cfg.models.is_empty() && cfg.agents.is_empty() && cfg.discovery.is_empty());
    }
}

#[cfg(test)]
mod caller_quota_tests {
    use super::parse_caller_quota;

    #[test]
    fn parses_full_quota_with_default_window() {
        let q = parse_caller_quota(r#"{"max_requests":5,"exempt":["agent"]}"#).unwrap();
        assert_eq!(q.window_secs, 86_400);
        assert_eq!(q.max_requests, Some(5));
        assert_eq!(q.max_tokens, None);
        assert_eq!(q.exempt, vec!["agent".to_string()]);
    }

    #[test]
    fn rejects_a_quota_that_limits_nothing() {
        assert!(parse_caller_quota(r#"{"window_secs":60}"#).is_err());
    }

    #[test]
    fn rejects_zero_window() {
        assert!(parse_caller_quota(r#"{"window_secs":0,"max_tokens":1}"#).is_err());
    }

    #[test]
    fn rejects_unknown_keys_so_typos_do_not_drop_a_limit() {
        // "max_request" (typo) would otherwise parse as "no request limit"
        assert!(parse_caller_quota(r#"{"max_request":5,"max_tokens":10}"#).is_err());
    }
}
