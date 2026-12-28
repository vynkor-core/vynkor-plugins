//! MediaWiki Action API on the selected Wikipedia language edition.
use crate::{handler::get, page};
use serde_json::{json, Value};
use url::Url;
use vynkor_sdk::VynkorClient;

fn endpoint(term: &str, lang: Option<&str>) -> Result<Url, String> {
    static CYRILLIC: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\p{Cyrillic}").unwrap());
    let lang = lang.unwrap_or_else(|| if CYRILLIC.is_match(term) { "ru" } else { "en" });
    if !(2..=12).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    {
        return Err("use 2–12 lowercase letters or hyphens for lang".into());
    }
    Url::parse(&format!(
        "https://{lang}.wikipedia.org/w/api.php?action=query&format=json&formatversion=2"
    ))
    .map_err(|_| "check Wikipedia language code".into())
}

fn link(api: &Url, title: &str) -> String {
    let mut url = api.clone();
    url.set_query(None);
    url.set_path("/wiki/");
    url.path_segments_mut()
        .expect("HTTPS base")
        .pop_if_empty()
        .push(&title.replace(' ', "_"));
    url.into()
}

const BAD: &str = "ERR_SEARCH_WIKI: check the Wikipedia language and retry";

fn parse(
    api: &Url,
    body: &[u8],
    query: &str,
    limit: usize,
    read_max: Option<usize>,
) -> Result<Vec<u8>, String> {
    let data: Value = serde_json::from_slice(body).map_err(|_| BAD)?;
    if !data["error"].is_null() {
        return Err(BAD.into());
    }
    let q = &data["query"];
    if let Some(max) = read_max {
        let p = &q["pages"][0];
        if p.get("missing").is_some() || p.get("invalid").is_some() {
            return Err(
                "ERR_SEARCH_WIKI_MISSING: use wiki_search to find an existing title".into(),
            );
        }
        let title = p["title"].as_str().ok_or(BAD)?;
        return Ok(page::output(
            &link(api, title),
            title,
            p["extract"].as_str().ok_or(BAD)?,
            "text/plain",
            max,
        ));
    }
    let mut results = Vec::new();
    for hit in q["search"].as_array().ok_or(BAD)?.iter().take(limit) {
        let title = hit["title"].as_str().ok_or(BAD)?;
        let snippet = page::readable(hit["snippet"].as_str().unwrap_or_default()).1;
        results.push(json!({"title":title,"url":link(api,title),"snippet":snippet}));
    }
    Ok(json!({"query":query,"results":results})
        .to_string()
        .into_bytes())
}

pub async fn handle(
    client: &mut VynkorClient,
    action: &str,
    input: &[u8],
) -> Result<Vec<u8>, String> {
    #[derive(serde::Deserialize)]
    struct Params {
        query: Option<String>,
        title: Option<String>,
        lang: Option<String>,
        limit: Option<usize>,
        max_chars: Option<usize>,
    }
    let p: Params = serde_json::from_slice(input).map_err(|_| "check wiki input field types")?;
    let read = action == "wiki_read";
    let term = if read { p.title } else { p.query }
        .ok_or("provide title for wiki_read or query for wiki_search")?;
    let term = term.trim();
    if term.is_empty() || term.contains('|') && read {
        return Err("provide a nonempty query or a single Wikipedia title".into());
    }
    let mut api = endpoint(term, p.lang.as_deref())?;
    let limit = p.limit.unwrap_or(5);
    let mut max = None;
    if read {
        max = Some(page::limit(p.max_chars)?);
        api.query_pairs_mut().extend_pairs([
            ("prop", "extracts"),
            ("explaintext", "1"),
            ("redirects", "1"),
            ("titles", term),
        ]);
    } else {
        if !(1..=10).contains(&limit) {
            return Err("set limit between 1 and 10".into());
        }
        api.query_pairs_mut().extend_pairs([
            ("list", "search"),
            ("srsearch", term),
            ("srlimit", &limit.to_string()),
        ]);
    }
    let body = get(client, &api).await?.bytes()?;
    parse(&api, &body, term, limit, max)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn language_and_links() {
        let api = endpoint("Test Ё", None).unwrap();
        assert_eq!(api.host_str(), Some("ru.wikipedia.org"));
        assert_eq!(
            endpoint("京都", None).unwrap().host_str(),
            Some("en.wikipedia.org")
        );
        assert!(endpoint("a", Some("zh-min-nan")).is_ok());
        for bad in ["a", "EN", "xx.com", "en/", "abcdefghijklm"] {
            assert!(endpoint("a", Some(bad)).is_err());
        }
        let body = json!({"query":{"search":[{"title":"C #","snippet":"<span>one</span> &amp; two"},{"title":"B"}]}});
        let v: Value = serde_json::from_slice(
            &parse(&api, body.to_string().as_bytes(), "test", 1, None).unwrap(),
        )
        .unwrap();
        assert_eq!(
            v["results"],
            json!([{"title":"C #","snippet":"one & two","url":"https://ru.wikipedia.org/wiki/C_%23"}])
        );
        for body in [
            json!({"error":{}}),
            json!({"query":{"pages":[{"missing":true}]}}),
        ] {
            assert!(parse(&api, body.to_string().as_bytes(), "test", 1, Some(5)).is_err());
        }
    }
}
