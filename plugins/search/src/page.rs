use crate::handler::{get, http_url};
use crate::known::{Known, REFUSED};
use encoding_rs::{Encoding, UTF_8};
use regex::Regex;
use std::sync::LazyLock;
use vynkor_sdk::VynkorClient;

pub(crate) fn limit(value: Option<usize>) -> Result<usize, String> {
    let n = value.unwrap_or(20_000);
    if !(1..=100_000).contains(&n) {
        return Err("set max_chars between 1 and 100000".into());
    }
    Ok(n)
}

pub(crate) fn output(url: &str, title: &str, text: &str, mime: &str, max: usize) -> Vec<u8> {
    let end = text.char_indices().nth(max).map(|(i, _)| i);
    serde_json::json!({"url":url,"title":title,"text":&text[..end.unwrap_or(text.len())],"truncated":end.is_some(),"content_type":mime}).to_string().into_bytes()
}

/// The plugin that passes on what the person said. It fills `named_by_user` in
/// itself; from anybody else the field means nothing.
const SPEAKS_FOR_THE_PERSON: &str = "agent";

pub async fn read(
    client: &mut VynkorClient,
    known: &Known,
    caller: &str,
    input: &[u8],
) -> Result<Vec<u8>, String> {
    #[derive(serde::Deserialize)]
    struct Params {
        url: String,
        max_chars: Option<usize>,
        #[serde(default)]
        named_by_user: Vec<String>,
    }
    let p: Params =
        serde_json::from_slice(input).map_err(|_| "provide url and optional integer max_chars")?;
    let max = limit(p.max_chars)?;
    let mut url = http_url(&p.url)?;
    let named: &[String] = if caller == SPEAKS_FOR_THE_PERSON {
        &p.named_by_user
    } else {
        &[]
    };
    if !known.may_open(url.as_str(), named) {
        return Err(REFUSED.into());
    }
    // Network does not report the effective URL when it follows redirects.
    for _ in 0..=10 {
        let resp = get(client, &url).await?;
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            let next = resp
                .header("location")
                .and_then(|s| url.join(s).ok())
                .ok_or("ERR_SEARCH_REDIRECT: invalid redirect, supply a direct link")?;
            url = http_url(next.as_str())?;
            continue;
        }
        let ct = resp.header("content-type").unwrap_or_default().to_owned();
        return extract(url.as_str(), &ct, &resp.bytes()?, max);
    }
    Err("ERR_SEARCH_REDIRECT: too many redirects, supply a direct link".into())
}

fn extract(url: &str, ct: &str, bytes: &[u8], max: usize) -> Result<Vec<u8>, String> {
    static CHARSET: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)\bcharset\s*=\s*["']?([a-z0-9._-]+)"#).unwrap());
    static META: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)<meta\\b[^>]*>").unwrap());
    let mime = ct
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let html = matches!(mime.as_str(), "text/html" | "application/xhtml+xml");
    if !(html
        || matches!(mime.as_str(), "text/plain" | "application/json")
        || mime.ends_with("+json"))
    {
        return Err("ERR_SEARCH_CONTENT_TYPE: use a page serving HTML, text/plain or JSON".into());
    }
    let charset = |s: &str| {
        CHARSET
            .captures(s)
            .and_then(|c| Encoding::for_label(c[1].as_bytes()))
    };
    let encoding = charset(ct)
        .or_else(|| {
            if !html {
                return None;
            }
            let head = String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]);
            META.find_iter(&head).find_map(|m| charset(m.as_str()))
        })
        .unwrap_or(UTF_8);
    let (decoded, _, _) = encoding.decode(bytes);
    if !html {
        return Ok(output(url, "", &decoded, &mime, max));
    }
    let (title, text) = readable(&decoded);
    Ok(output(url, &title, &text, &mime, max))
}

fn entities(s: &str) -> String {
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"&(?:#[xX]?[a-fA-F0-9]+|[a-zA-Z0-9]+);").unwrap());
    ENTITY
        .replace_all(s, |c: &regex::Captures| {
            quick_xml::escape::unescape(&c[0])
                .map(|v| v.into_owned())
                .unwrap_or_else(|_| c[0].to_owned())
        })
        .into_owned()
}

fn clean(s: &str) -> String {
    let mut out = String::new();
    for line in entities(s).lines() {
        let mut words = line.split_whitespace();
        if let Some(first) = words.next() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(first);
            for word in words {
                out.push(' ');
                out.push_str(word);
            }
        }
    }
    out
}

pub(crate) fn readable(html: &str) -> (String, String) {
    // Scan markup before decoding entities so escaped tags stay visible text.
    static TAG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?is)<!--.*?-->|<![^>]*>|<(/?)([a-z][a-z0-9:-]*)\b(?:[^"'><]|"[^"]*"|'[^']*')*>"#,
        )
        .unwrap()
    });
    static SCRIPT_END: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)</script\b[^>]*>").unwrap());
    static STYLE_END: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)</style\b[^>]*>").unwrap());
    let (mut title, mut body, mut focus) = (String::new(), String::new(), String::new());
    let mut hidden = Vec::new();
    let mut depth = 0usize;
    let mut in_title = false;
    let mut pos = 0;
    while let Some(tag) = TAG.captures_at(html, pos) {
        let raw = tag.get(0).unwrap();
        let part = &html[pos..raw.start()];
        pos = raw.end();
        if hidden.is_empty() {
            if in_title {
                title.push_str(part)
            } else if depth > 0 {
                focus.push_str(part)
            } else {
                body.push_str(part)
            }
        }
        let Some(name) = tag.get(2) else { continue };
        let name = name.as_str().to_ascii_lowercase();
        let name = name.as_str();
        let close = &tag[1] == "/";
        if matches!(name, "script" | "style") {
            // Script text is not markup: an operator or a quote in it must not
            // be read as a tag, so jump straight to the closing one.
            if !close {
                let end = if name == "script" {
                    &SCRIPT_END
                } else {
                    &STYLE_END
                };
                pos = end.find_at(html, pos).map_or(html.len(), |m| m.end());
            }
            continue;
        }
        if matches!(
            name,
            "nav" | "header" | "footer" | "aside" | "template" | "noscript"
        ) {
            if close {
                // Also drops inner elements the page forgot to close.
                if let Some(i) = hidden.iter().rposition(|n| n == name) {
                    hidden.truncate(i);
                }
            } else if !raw.as_str().ends_with("/>") {
                hidden.push(name.to_owned());
            }
            continue;
        }
        if !hidden.is_empty() {
            continue;
        }
        if name == "title" {
            in_title = !close;
            continue;
        }
        if matches!(name, "article" | "main") {
            depth = if close {
                depth.saturating_sub(1)
            } else {
                depth + 1
            };
            focus.push('\n');
        }
        let out = if depth > 0 { &mut focus } else { &mut body };
        if matches!(
            name,
            "p" | "br"
                | "div"
                | "li"
                | "ul"
                | "ol"
                | "section"
                | "blockquote"
                | "tr"
                | "td"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
        ) {
            out.push('\n')
        }
    }
    if hidden.is_empty() {
        let out = if in_title {
            &mut title
        } else if depth > 0 {
            &mut focus
        } else {
            &mut body
        };
        out.push_str(&html[pos..]);
    }
    (
        clean(&title),
        clean(if focus.trim().is_empty() {
            &body
        } else {
            &focus
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn keeps_structure_and_decodes_after_removing_markup() {
        let html = r#"<title>A &amp; B</title><style>no</style><header>no</header>outside<MAIN><article><nav>no</nav><h2>Hi&nbsp;there</h2><script>if (x < 2) alert(1)</script><ul><li><a href="x>y">one</a></li><li>&#x41;&#66; &mdash; &lt;x&gt;</li></ul><aside>no</aside></article><footer>no</footer></MAIN>"#;
        assert_eq!(
            readable(html),
            ("A & B".into(), "Hi there\none\nAB — <x>".into())
        );
        assert_eq!(
            readable("<nav>menu</nav><p>Some <b>text</b></p>").1,
            "Some text"
        );
    }

    #[test]
    fn scripts_and_unclosed_elements_do_not_hide_the_page() {
        for html in [
            r#"<script>for(i=0;i<a.length;i++){s="don't"}</script><p>text</p><p title='x'>more</p>"#,
            "<script>if(a<b){c='</p>'} // it's</SCRIPT ><p>text</p><p>more</p>",
            "<style>a::before{content:'<'}</style><p>text</p><p>more</p>",
            "<nav><aside>menu</nav><p>text</p><p>more</p>",
        ] {
            assert_eq!(readable(html).1, "text\nmore", "{html}");
        }
        assert_eq!(readable("<p>text</p><script>var a = 1").1, "text");
    }

    #[test]
    fn header_beats_meta_and_plain_text_stays_literal() {
        let raw = "<meta content='text/html; charset=windows-1251'><p>Привет</p>";
        let (bytes, _, _) = encoding_rs::WINDOWS_1251.encode(raw);
        for (ct, data) in [
            ("text/html", bytes.as_ref()),
            ("text/html; CHARSET=\"utf-8\"", raw.as_bytes()),
        ] {
            let v: Value = serde_json::from_slice(&extract("url", ct, data, 3).unwrap()).unwrap();
            assert_eq!(v["text"], "При");
            assert_eq!(v["truncated"], true);
        }
        for ct in ["application/json", "text/plain", "application/problem+json"] {
            let s = "\"<b>&amp;🙂\"";
            let v: Value = serde_json::from_slice(
                &extract("url", ct, s.as_bytes(), s.chars().count()).unwrap(),
            )
            .unwrap();
            assert_eq!(v["text"], s);
            assert_eq!(v["truncated"], false);
        }
        assert!(extract("url", "image/png", b"", 20).is_err());
        assert_eq!(limit(None), Ok(20000));
        for n in [0, 100001] {
            assert!(limit(Some(n)).is_err());
        }
        for url in ["file:///etc/hosts", "https://user:key@example.org", "foo"] {
            assert!(http_url(url).is_err());
        }
    }
}
