//! Parse + validate the JSON body of a `web_search` `ActionRequest`.

/// Hard ceiling on the query length, in chars. Bounds the URL/body the plugin
/// hands to `network` and matches provider-side input limits.
pub const MAX_QUERY_CHARS: usize = 400;

/// Default result count when the caller omits `count`.
pub const DEFAULT_COUNT: u32 = 5;

/// Hard ceiling on `count`. Clamped, never rejected (Brave caps at 20 too).
pub const MAX_COUNT: u32 = 20;

/// Action-level timeout ceiling. Matches `network`'s own `http_request` cap,
/// so a `web_search` call can't outlive the HTTP request it wraps.
pub const MAX_TIMEOUT_MS: u64 = 30_000;

pub const DEFAULT_BRAVE_BASE_URL: &str = "https://api.search.brave.com";
pub const DEFAULT_TAVILY_BASE_URL: &str = "https://api.tavily.com";

/// Operator-supplied allowlist of env var names a caller's `api_key_env`
/// may name. Comma-separated, exact (case-sensitive) match. Default-deny:
/// unset or empty means no `api_key_env` value is accepted — a caller could
/// otherwise name *any* environment variable in the `search` process (an
/// unrelated secret, not just a provider key) and have its value sent
/// straight into an outbound request header to a caller-controlled
/// `base_url`, exfiltrating it. Same rationale as `ai`/`tts`/`stt`.
pub const ALLOWED_KEY_ENVS_ENV: &str = "SEARCH_PLUGIN_ALLOWED_KEY_ENVS";

/// Parse [`ALLOWED_KEY_ENVS_ENV`]'s raw value into the set of permitted
/// `api_key_env` names.
pub fn parse_allowed_key_envs(raw: &str) -> std::collections::HashSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// True if `name` is permitted as an `api_key_env` value, per the operator's
/// [`ALLOWED_KEY_ENVS_ENV`] allowlist.
pub fn is_allowed_key_env(name: &str, allowed: &std::collections::HashSet<String>) -> bool {
    allowed.contains(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Brave,
    Tavily,
    Searxng,
}

impl Provider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Provider::Brave => "brave",
            Provider::Tavily => "tavily",
            Provider::Searxng => "searxng",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchParams {
    pub query: String,
    pub provider: Provider,
    /// Name of an env var (or vault secret) the `search` process reads at
    /// call time. Never a literal key.
    pub api_key_env: String,
    pub base_url: String,
    pub count: u32,
    pub timeout_ms: u64,
}

/// Parse and validate `params_json` for the `web_search` action. Returns a
/// human-readable error message on any validation failure — caller maps that
/// straight into `ActionResponse.error`.
pub fn parse_request(params_json: &[u8]) -> Result<WebSearchParams, String> {
    parse_with(params_json, |name| {
        std::env::var(name).ok().filter(|s| !s.trim().is_empty())
    })
}

fn parse_with(
    params_json: &[u8],
    env: impl Fn(&str) -> Option<String>,
) -> Result<WebSearchParams, String> {
    #[derive(serde::Deserialize)]
    struct Raw {
        query: Option<String>,
        provider: Option<String>,
        api_key_env: Option<String>,
        base_url: Option<String>,
        count: Option<u32>,
        timeout_ms: Option<u64>,
    }

    let raw: Raw = serde_json::from_slice(params_json)
        .map_err(|_| "invalid JSON: check web_search field types")?;

    let query = raw.query.ok_or("missing required field: query")?;
    let query = query.trim().to_string();
    if query.is_empty() {
        return Err("query must not be empty".to_string());
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(format!(
            "query exceeds max length of {MAX_QUERY_CHARS} chars (got {})",
            query.chars().count()
        ));
    }

    let provider = match raw
        .provider
        .or_else(|| env("SEARCH_PLUGIN_PROVIDER"))
        .as_deref()
    {
        None | Some("brave") => Provider::Brave,
        Some("tavily") => Provider::Tavily,
        Some("searxng") => Provider::Searxng,
        Some(_) => return Err("unsupported provider: choose brave, tavily or searxng".into()),
    };

    let (api_key_env, base_url) = if provider == Provider::Searxng {
        if raw.base_url.is_some() {
            return Err("omit base_url for searxng; configure SEARCH_PLUGIN_SEARXNG_URL".into());
        }
        let base =
            env("SEARCH_PLUGIN_SEARXNG_URL").ok_or("set SEARCH_PLUGIN_SEARXNG_URL for searxng")?;
        let url = crate::handler::http_url(&base)?;
        if url.query().is_some() || url.fragment().is_some() {
            return Err("set SEARCH_PLUGIN_SEARXNG_URL without query or fragment".into());
        }
        (String::new(), base)
    } else {
        let key = raw
            .api_key_env
            .or_else(|| env("SEARCH_PLUGIN_DEFAULT_KEY_ENV"))
            .filter(|k| !k.trim().is_empty())
            .ok_or("provide api_key_env or set SEARCH_PLUGIN_DEFAULT_KEY_ENV")?;
        let default = if provider == Provider::Brave {
            DEFAULT_BRAVE_BASE_URL
        } else {
            DEFAULT_TAVILY_BASE_URL
        };
        let base = raw.base_url.filter(|u| !u.is_empty());
        // The key travels to this address, so only the operator may add one.
        if let Some(url) = &base {
            let same = |a: &str| a.trim().trim_end_matches('/') == url.trim_end_matches('/');
            let allowed = env("SEARCH_PLUGIN_ALLOWED_BASE_URLS").unwrap_or_default();
            if !same(default) && !allowed.split(',').any(same) {
                return Err(
                    "omit base_url or add it to SEARCH_PLUGIN_ALLOWED_BASE_URLS first".into(),
                );
            }
        }
        (key, base.unwrap_or_else(|| default.into()))
    };

    let count = raw.count.unwrap_or(DEFAULT_COUNT).min(MAX_COUNT);
    let timeout_ms = raw.timeout_ms.unwrap_or(MAX_TIMEOUT_MS).min(MAX_TIMEOUT_MS);

    Ok(WebSearchParams {
        query,
        provider,
        api_key_env,
        base_url,
        count,
        timeout_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_defaults_and_explicit_overrides() {
        let settings = |name: &str| match name {
            "SEARCH_PLUGIN_PROVIDER" => Some("tavily".into()),
            "SEARCH_PLUGIN_DEFAULT_KEY_ENV" => Some("DEFAULT".into()),
            _ => None,
        };
        let p = parse_with(br#"{"query":"x"}"#, settings).unwrap();
        assert_eq!(p.provider, Provider::Tavily);
        assert_eq!(p.api_key_env, "DEFAULT");
        let p = parse_with(
            br#"{"query":"x","provider":"brave","api_key_env":"OTHER"}"#,
            settings,
        )
        .unwrap();
        assert_eq!(p.provider, Provider::Brave);
        assert_eq!(p.api_key_env, "OTHER");
    }

    #[test]
    fn searxng_only_uses_operator_url() {
        use crate::provider::{searxng::SearxngProvider, Provider as _};
        let input = br#"{"query":"x&y","provider":"searxng"}"#;
        assert!(parse_with(input, |_| None).is_err());
        let env = |_: &str| Some("https://example.org/base/".to_owned());
        assert!(parse_with(
            br#"{"query":"x","provider":"searxng","base_url":"https://other.test"}"#,
            env
        )
        .is_err());
        let p = parse_with(input, env).unwrap();
        let req = SearxngProvider.build_http_request(&p, "ignored");
        assert_eq!(
            req.url,
            "https://example.org/base/search?q=x%26y&format=json"
        );
        assert!(req.headers.is_empty());
        let hits = SearxngProvider
            .parse_response(br#"{"results":[{"url":"u","title":"t","content":null}]}"#)
            .unwrap();
        assert_eq!(hits[0].snippet, "");
        assert!(SearxngProvider.parse_response(b"{}").is_err());
    }

    fn valid_json() -> serde_json::Value {
        serde_json::json!({
            "query": "vynkor plugin kernel",
            "api_key_env": "SEARCH_BRAVE_KEY",
        })
    }

    #[test]
    fn accepts_minimal_request_defaults_to_brave() {
        let params = parse_request(valid_json().to_string().as_bytes()).unwrap();
        assert_eq!(params.provider, Provider::Brave);
        assert_eq!(params.base_url, DEFAULT_BRAVE_BASE_URL);
        assert_eq!(params.count, DEFAULT_COUNT);
        assert_eq!(params.timeout_ms, MAX_TIMEOUT_MS);
        assert_eq!(params.query, "vynkor plugin kernel");
    }

    #[test]
    fn selects_tavily_provider() {
        let mut body = valid_json();
        body["provider"] = "tavily".into();
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.provider, Provider::Tavily);
        assert_eq!(params.base_url, DEFAULT_TAVILY_BASE_URL);
    }

    #[test]
    fn rejects_missing_query() {
        let mut body = valid_json();
        body.as_object_mut().unwrap().remove("query");
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("query"), "error was: {err}");
    }

    #[test]
    fn rejects_empty_query() {
        let mut body = valid_json();
        body["query"] = "   ".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("query"), "error was: {err}");
    }

    #[test]
    fn rejects_oversized_query() {
        let mut body = valid_json();
        body["query"] = "x".repeat(MAX_QUERY_CHARS + 1).into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("max length"), "error was: {err}");
    }

    #[test]
    fn rejects_unsupported_provider() {
        let mut body = valid_json();
        body["provider"] = "google".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("unsupported provider"), "error was: {err}");
    }

    #[test]
    fn rejects_missing_api_key_env() {
        let mut body = valid_json();
        body.as_object_mut().unwrap().remove("api_key_env");
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("api_key_env"), "error was: {err}");
    }

    #[test]
    fn accepts_base_url_only_from_operator_list() {
        let mut body = valid_json();
        body["base_url"] = "http://localhost:8080".into();
        let input = body.to_string();
        assert!(parse_with(input.as_bytes(), |_| None).is_err());
        let env = |name: &str| {
            (name == "SEARCH_PLUGIN_ALLOWED_BASE_URLS")
                .then(|| "https://gateway.example, http://localhost:8080/".to_owned())
        };
        let params = parse_with(input.as_bytes(), env).unwrap();
        assert_eq!(params.base_url, "http://localhost:8080");
    }

    #[test]
    fn clamps_count_above_cap() {
        let mut body = valid_json();
        body["count"] = 99.into();
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.count, MAX_COUNT);
    }

    #[test]
    fn clamps_timeout_ms_above_cap() {
        let mut body = valid_json();
        body["timeout_ms"] = 999_999.into();
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.timeout_ms, MAX_TIMEOUT_MS);
    }

    #[test]
    fn allowed_key_envs_empty_by_default() {
        assert!(parse_allowed_key_envs("").is_empty());
    }

    #[test]
    fn allowed_key_envs_parses_comma_list() {
        let allowed = parse_allowed_key_envs("SEARCH_BRAVE_KEY, SEARCH_TAVILY_KEY ,,");
        assert!(is_allowed_key_env("SEARCH_BRAVE_KEY", &allowed));
        assert!(is_allowed_key_env("SEARCH_TAVILY_KEY", &allowed));
        assert_eq!(allowed.len(), 2);
    }

    #[test]
    fn is_allowed_key_env_rejects_unlisted_name() {
        let allowed = parse_allowed_key_envs("SEARCH_BRAVE_KEY");
        assert!(!is_allowed_key_env("AWS_SECRET_ACCESS_KEY", &allowed));
    }

    #[test]
    fn is_allowed_key_env_is_case_sensitive() {
        let allowed = parse_allowed_key_envs("SEARCH_BRAVE_KEY");
        assert!(!is_allowed_key_env("search_brave_key", &allowed));
    }

    #[test]
    fn is_allowed_key_env_rejects_everything_when_empty() {
        let allowed = parse_allowed_key_envs("");
        assert!(!is_allowed_key_env("SEARCH_BRAVE_KEY", &allowed));
    }
}
