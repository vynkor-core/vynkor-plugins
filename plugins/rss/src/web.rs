use crate::{
    request::validate_url,
    store::{Article, Feed},
    Rpc,
};
use quick_xml::{events::Event, Reader};
use serde_json::{json, Value};
use url::Url;

pub struct Page {
    pub body: String,
    pub etag: Option<String>,
    pub modified: Option<String>,
    pub unchanged: bool,
}
pub async fn get(rpc: &Rpc, f: &Feed, timeout: u32) -> Result<Page, String> {
    let mut headers = json!({});
    if let Some(v) = &f.etag {
        headers["If-None-Match"] = json!(v)
    }
    if let Some(v) = &f.modified {
        headers["If-Modified-Since"] = json!(v)
    }
    let v = rpc
        .call(
            "http_request",
            json!({"url":f.url,"method":"GET","headers":headers,"timeout_ms":timeout}),
            timeout,
        )
        .await
        .map_err(|_| "ERR_RSS_NETWORK check network access and retry")?;
    let status = v["status"].as_u64().unwrap_or_default();
    let unchanged = status == 304 && f.last_fetch_ms.is_some();
    if !unchanged && !(200..300).contains(&status) {
        return Err(format!(
            "ERR_RSS_HTTP HTTP {status}, check the feed address or retry later"
        ));
    }
    let header = |key: &str| {
        v["headers"]
            .as_object()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))?
            .1
            .as_str()
            .map(str::to_owned)
    };
    let body = v["body"].as_str().unwrap_or_default();
    let body = if unchanged {
        String::new()
    } else if v["body_encoding"] == "base64" {
        use base64::Engine;
        String::from_utf8_lossy(
            &base64::engine::general_purpose::STANDARD
                .decode(body)
                .map_err(|_| "ERR_RSS_ENCODING retry with a valid feed")?,
        )
        .into_owned()
    } else {
        body.into()
    };
    Ok(Page {
        body,
        etag: header("etag"),
        modified: header("last-modified"),
        unchanged,
    })
}

pub fn choices(site: &str, html: &str) -> Vec<Value> {
    let mut out = vec![];
    let Ok(mut base) = Url::parse(site) else {
        return out;
    };
    let mut reader = Reader::from_str(html);
    reader.config_mut().check_end_names = false;
    while let Ok(ev) = reader.read_event() {
        let e = match ev {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => e,
            _ => continue,
        };
        let name = e.name();
        if name.as_ref().eq_ignore_ascii_case(b"body") {
            break;
        }
        let is_base = name.as_ref().eq_ignore_ascii_case(b"base");
        if !is_base && !name.as_ref().eq_ignore_ascii_case(b"link") {
            continue;
        }
        let mut attrs = std::collections::HashMap::new();
        for a in e.html_attributes().flatten() {
            let value = String::from_utf8_lossy(&a.value);
            attrs.insert(
                String::from_utf8_lossy(a.key.as_ref()).to_ascii_lowercase(),
                quick_xml::escape::unescape(&value)
                    .unwrap_or_else(|_| std::borrow::Cow::Borrowed(&value))
                    .into_owned(),
            );
        }
        let Some(href) = attrs.get("href") else {
            continue;
        };
        let Ok(url) = base.join(href) else { continue };
        if is_base {
            base = url;
            continue;
        }
        let Ok(url) = validate_url(url.as_str()) else {
            continue;
        };
        if attrs.get("rel").is_some_and(|r| {
            r.split_whitespace()
                .any(|t| t.eq_ignore_ascii_case("alternate"))
        }) && attrs.get("type").is_some_and(|t| {
            matches!(
                t.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "application/rss+xml" | "application/atom+xml" | "application/rdf+xml"
            )
        }) && !out.iter().any(|v: &Value| v["url"] == url)
        {
            out.push(
                json!({"url":url,"title":attrs.get("title").map(String::as_str).unwrap_or(&url)}),
            );
        }
    }
    out
}

pub fn parse(f: &mut Feed, body: &str, now: i64) -> Result<Vec<Article>, String> {
    let article = |title: String, link: String, published_ms| Article {
        id: String::new(),
        feed_id: f.id.clone(),
        title,
        link,
        published_ms,
        read: false,
        created_at_ms: now,
    };
    if let Ok(channel) = rss::Channel::read_from(body.as_bytes()) {
        if !channel.title().is_empty() {
            f.title = channel.title().into()
        }
        if let Ok(site) = validate_url(channel.link()) {
            f.site = site
        }
        return Ok(channel
            .items()
            .iter()
            .map(|item| {
                article(
                    item.title().unwrap_or("untitled").into(),
                    item.link().unwrap_or_default().into(),
                    item.pub_date()
                        .and_then(|d| chrono::DateTime::parse_from_rfc2822(d).ok())
                        .map(|d| d.timestamp_millis()),
                )
            })
            .collect());
    }
    let atom = atom_syndication::Feed::read_from(body.as_bytes())
        .map_err(|_| "ERR_RSS_PARSE provide an RSS or Atom feed URL")?;
    f.title = atom.title.value;
    let link = |links: &[atom_syndication::Link]| {
        links
            .iter()
            .find(|l| l.rel == "alternate" || l.rel.is_empty())
            .map(|l| l.href.clone())
            .unwrap_or_default()
    };
    if let Ok(site) = validate_url(&link(&atom.links)) {
        f.site = site
    }
    Ok(atom
        .entries
        .into_iter()
        .map(|e| {
            article(
                e.title.value,
                link(&e.links),
                Some(e.published.unwrap_or(e.updated).timestamp_millis()),
            )
        })
        .collect())
}

#[test]
fn discovery() {
    let links = choices(
        "https://example.com/a/b",
        r#"<html><head><LINK HREF="../rss?a=1&amp;b=2" REL='alternate' type="application/rss+xml"><link type='application/atom+xml' rel="ALTERNATE" href="/atom"><link type='application/rss+xml' rel="alternate" href="file:///bad"></head>"#,
    );
    assert_eq!(links.len(), 2);
    assert_eq!(links[0]["url"], "https://example.com/rss?a=1&b=2");
    assert_eq!(links[1]["url"], "https://example.com/atom");
    let mut feed = Feed::default();
    let items=parse(&mut feed,r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>News</title><entry><title>Item</title><link href="https://example.com/1"/></entry></feed>"#,0).unwrap();
    assert_eq!(items[0].link, "https://example.com/1");
}
