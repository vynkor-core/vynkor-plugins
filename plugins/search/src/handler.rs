//! All HTTP goes through network. Never echo provider bodies or RPC errors.
use crate::known::Known;
use crate::provider::{
    brave::BraveProvider, searxng::SearxngProvider, tavily::TavilyProvider, HttpRequestJson,
    Provider, SearchResponse,
};
use crate::request::{self, Provider as RequestProvider};
use std::collections::HashMap;
use url::Url;
use vynkor_sdk::VynkorClient;

pub async fn handle(
    client: &mut VynkorClient,
    known: &mut Known,
    caller: &str,
    action: &str,
    input: &[u8],
) -> Result<Vec<u8>, String> {
    let result = match action {
        "web_search" => handle_web_search(client, input).await,
        "web_read" => crate::page::read(client, known, caller, input).await,
        _ => crate::wiki::handle(client, action, input).await,
    };
    if let Ok(answer) = &result {
        known.learn(answer);
    }
    result.map_err(|e| {
        if e.starts_with("ERR_SEARCH_") {
            e
        } else {
            format!("ERR_SEARCH_INPUT: {e}")
        }
    })
}

pub(crate) fn http_url(raw: &str) -> Result<Url, String> {
    Url::parse(raw)
        .ok()
        .filter(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.has_host()
                && u.username().is_empty()
                && u.password().is_none()
        })
        .ok_or_else(|| "use an HTTP or HTTPS URL without credentials".into())
}

#[derive(serde::Deserialize)]
pub(crate) struct NetworkHttpResponse {
    pub status: u16,
    #[serde(default)]
    headers: HashMap<String, String>,
    body: String,
    body_encoding: String,
}

impl NetworkHttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn bytes(self) -> Result<Vec<u8>, String> {
        use base64::Engine;
        if !(200..300).contains(&self.status) {
            let hint = if self.status == 401 {
                "unauthorized, check provider credentials"
            } else {
                "check the address or retry later"
            };
            return Err(format!("ERR_SEARCH_HTTP: HTTP {} {hint}", self.status));
        }
        match self.body_encoding.as_str() {
            "base64" => base64::engine::general_purpose::STANDARD
                .decode(self.body)
                .map_err(|_| "ERR_SEARCH_RESPONSE: invalid base64, retry the request".into()),
            "utf8" => Ok(self.body.into_bytes()),
            _ => Err("ERR_SEARCH_RESPONSE: check network body encoding".into()),
        }
    }
}

pub(crate) async fn fetch(
    client: &mut VynkorClient,
    req: HttpRequestJson,
) -> Result<NetworkHttpResponse, String> {
    let data = serde_json::to_vec(&req).map_err(|_| "check HTTP request parameters")?;
    let err = "ERR_SEARCH_NETWORK: check network plugin, host policy and connectivity";
    let resp = client
        .send_action("http_request", &data, req.timeout_ms as u32)
        .await
        .map_err(|_| err)?;
    if resp.status != vynkor_sdk::proto::ActionStatus::ActionOk as i32 {
        return Err(err.into());
    }
    serde_json::from_slice(&resp.data_json)
        .map_err(|_| "ERR_SEARCH_RESPONSE: check network response format".into())
}

pub(crate) async fn get(
    client: &mut VynkorClient,
    url: &Url,
) -> Result<NetworkHttpResponse, String> {
    fetch(
        client,
        HttpRequestJson {
            method: "GET",
            url: url.to_string(),
            headers: HashMap::from([(
                "User-Agent".into(),
                concat!(
                    "VynkorSearch/",
                    env!("CARGO_PKG_VERSION"),
                    " (Vynkor personal assistant)"
                )
                .into(),
            )]),
            body: String::new(),
            timeout_ms: request::MAX_TIMEOUT_MS,
        },
    )
    .await
}

pub async fn handle_web_search(client: &mut VynkorClient, input: &[u8]) -> Result<Vec<u8>, String> {
    let params = request::parse_request(input)?;
    let provider: &dyn Provider = match params.provider {
        RequestProvider::Brave => &BraveProvider,
        RequestProvider::Tavily => &TavilyProvider,
        RequestProvider::Searxng => &SearxngProvider,
    };
    let key = if params.provider == RequestProvider::Searxng {
        String::new()
    } else {
        let allowed = request::parse_allowed_key_envs(
            &std::env::var(request::ALLOWED_KEY_ENVS_ENV).unwrap_or_default(),
        );
        if !request::is_allowed_key_env(&params.api_key_env, &allowed) {
            return Err(
                "ERR_SEARCH_KEY: choose a key name on the SEARCH_PLUGIN_ALLOWED_KEY_ENVS allowlist"
                    .into(),
            );
        }
        crate::key_resolve::resolve_api_key(client, &params.api_key_env)
            .await
            .map_err(|e| format!("ERR_SEARCH_KEY: {e}, configure the named secret"))?
    };
    let bytes = fetch(client, provider.build_http_request(&params, &key))
        .await?
        .bytes()?;
    let mut results = provider
        .parse_response(&bytes)
        .map_err(|_| "ERR_SEARCH_RESPONSE: check provider JSON support and endpoint")?;
    if params.provider == RequestProvider::Searxng {
        results.truncate(params.count as usize);
    }
    Ok(serde_json::json!(SearchResponse {
        query: params.query,
        results
    })
    .to_string()
    .into_bytes())
}
