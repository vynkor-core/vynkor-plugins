//! Which pages `web_read` may open: the ones a search found, and the ones the
//! person named. A page can tell the assistant to open an address with something
//! private in it; such an address was never found or named, so it stays closed.
use std::collections::VecDeque;
use url::Url;

const MAX: usize = 2000;
pub const REFUSED: &str = "ERR_SEARCH_LINK: only pages found by web_search or wiki_search, or \
     named by the user, can be opened. Search for the page first, then open a link from the results";

/// The same page however it is written: no scheme, `www.`, last slash or anchor.
fn key(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let url = if raw.contains("://") {
        Url::parse(raw)
    } else {
        Url::parse(&format!("https://{raw}"))
    }
    .ok()?;
    let host = url.host_str()?.trim_end_matches('.');
    let mut key = host.strip_prefix("www.").unwrap_or(host).to_string();
    if let Some(port) = url.port() {
        key.push_str(&format!(":{port}"));
    }
    key.push_str(url.path().trim_end_matches('/'));
    if let Some(q) = url.query() {
        key.push('?');
        key.push_str(q);
    }
    Some(key)
}

#[derive(Default)]
pub struct Known(VecDeque<String>);

impl Known {
    fn add(&mut self, url: &str) {
        let Some(k) = key(url) else { return };
        if !self.0.contains(&k) {
            if self.0.len() == MAX {
                self.0.pop_front();
            }
            self.0.push_back(k);
        }
    }

    /// Everything a search or a reader answered with.
    pub fn learn(&mut self, answer: &[u8]) {
        let v: serde_json::Value = serde_json::from_slice(answer).unwrap_or_default();
        let hits = v["results"].as_array().into_iter().flatten();
        for url in hits.chain([&v]).filter_map(|h| h["url"].as_str()) {
            self.add(url);
        }
    }

    pub fn may_open(&self, url: &str, named: &[String]) -> bool {
        key(url).is_some_and(|k| {
            self.0.contains(&k) || named.iter().any(|n| key(n).as_ref() == Some(&k))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_found_and_named_pages() {
        let mut k = Known::default();
        k.learn(
            br#"{"results":[{"url":"https://www.kernel.org/"},{"url":"https://a.b/c?d=1#x"}]}"#,
        );
        k.learn(
            br#"{"url":"https://en.wikipedia.org/wiki/Linux","text":"see https://evil.test/"}"#,
        );
        for ok in [
            "http://kernel.org",
            "https://a.b/c?d=1",
            "https://a.b/c/?d=1",
            "https://en.wikipedia.org/wiki/Linux#History",
        ] {
            assert!(k.may_open(ok, &[]), "{ok}");
        }
        for no in [
            "https://evil.test/",
            "https://a.b/c?d=2",
            "https://a.b/c",
            "https://kernel.org/x",
            "https://kernel.org.evil.test/",
            "https://kernel.org:8443/",
        ] {
            assert!(!k.may_open(no, &[]), "{no}");
        }
        let named = ["example.org/page".to_string(), "Почта.рф".to_string()];
        assert!(k.may_open("https://example.org/page", &named));
        assert!(k.may_open("https://почта.рф/", &named));
        assert!(!k.may_open("https://example.org/page?q=secret", &named));
        assert!(!k.may_open("https://example.org/", &named));
    }

    #[test]
    fn the_oldest_are_forgotten() {
        let mut k = Known::default();
        for i in 0..=MAX {
            k.add(&format!("https://a.b/{i}"));
        }
        assert!(!k.may_open("https://a.b/0", &[]) && k.may_open("https://a.b/1", &[]));
    }
}
