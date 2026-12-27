use super::{HttpRequestJson, Provider, SearchResult};
use crate::request::WebSearchParams;

pub struct SearxngProvider;

impl Provider for SearxngProvider {
    fn build_http_request(&self, p: &WebSearchParams, _: &str) -> HttpRequestJson {
        HttpRequestJson {
            method: "GET",
            url: format!(
                "{}/search?q={}&format=json",
                p.base_url.trim_end_matches('/'),
                super::brave::urlencode_query(&p.query)
            ),
            headers: Default::default(),
            body: String::new(),
            timeout_ms: p.timeout_ms,
        }
    }

    fn parse_response(&self, body: &[u8]) -> Result<Vec<SearchResult>, String> {
        #[derive(serde::Deserialize)]
        struct Hit {
            title: String,
            url: String,
            content: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct Response {
            results: Vec<Hit>,
        }
        let resp: Response =
            serde_json::from_slice(body).map_err(|_| "check SearXNG JSON support")?;
        Ok(resp
            .results
            .into_iter()
            .map(|h| SearchResult {
                title: h.title,
                url: h.url,
                snippet: h.content.unwrap_or_default(),
            })
            .collect())
    }
}
