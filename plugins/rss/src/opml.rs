use crate::{request::validate_url, store::Feed};
use quick_xml::{escape::escape, events::Event, Reader, XmlVersion};
const BAD: &str = "ERR_RSS_OPML provide valid OPML with a body and HTTP(S) feed URLs";

pub fn parse(data: &str) -> Result<Vec<Feed>, String> {
    let mut reader = Reader::from_str(data);
    reader.config_mut().expand_empty_elements = true;
    let mut path = Vec::new();
    let mut feeds = Vec::new();
    let mut depth = 0;
    let mut root = false;
    let mut body = false;
    let mut inside = false;
    loop {
        match reader.read_event().map_err(|_| BAD)? {
            Event::Start(e) => {
                depth += 1;
                match (depth, e.name().as_ref()) {
                    (1, b"opml") if !root => root = true,
                    (1, _) => return Err(BAD.into()),
                    (2, b"body") if !body => {
                        body = true;
                        inside = true
                    }
                    (_, b"outline") if inside => {
                        let mut name = String::new();
                        let mut url = None;
                        let mut site = String::new();
                        for a in e.attributes() {
                            let a = a.map_err(|_| BAD)?;
                            let v = a
                                .normalized_value(XmlVersion::Implicit1_0)
                                .map_err(|_| BAD)?
                                .trim()
                                .to_owned();
                            match a.key.as_ref() {
                                b"text" if name.is_empty() => name = v,
                                b"title" if !v.is_empty() => name = v,
                                b"xmlUrl" => url = Some(validate_url(&v).map_err(|_| BAD)?),
                                b"htmlUrl" => site = validate_url(&v).unwrap_or_default(),
                                _ => (),
                            }
                        }
                        if let Some(url) = url {
                            if feeds.len() >= 500 {
                                return Err(
                                    "ERR_RSS_LIMIT split the OPML into lists of at most 500 feeds"
                                        .into(),
                                );
                            }
                            feeds.push(Feed {
                                title: if name.is_empty() { url.clone() } else { name },
                                url,
                                site,
                                tags: path.iter().flatten().cloned().collect(),
                                pending: true,
                                ..Default::default()
                            });
                            path.push(None);
                        } else {
                            path.push((!name.is_empty()).then_some(name))
                        }
                    }
                    _ => (),
                }
                if depth > 64 {
                    return Err(BAD.into());
                }
            }
            Event::End(e) => {
                if inside && e.name().as_ref() == b"outline" {
                    path.pop();
                }
                if depth == 2 {
                    inside = false
                }
                depth -= 1;
            }
            Event::DocType(_) => return Err(BAD.into()),
            Event::Text(t) if depth == 0 && !t.as_ref().iter().all(u8::is_ascii_whitespace) => {
                return Err(BAD.into())
            }
            Event::Eof if depth == 0 && body => return Ok(feeds),
            Event::Eof => return Err(BAD.into()),
            _ => (),
        }
    }
}

pub fn export(feeds: &[Feed]) -> String {
    let mut s = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><opml version="2.0"><head><title>RSS</title></head><body>"#,
    );
    for f in feeds {
        for tag in &f.tags {
            s.push_str(&format!(r#"<outline text="{}">"#, escape(tag)))
        }
        s.push_str(&format!(
            r#"<outline type="rss" text="{}" xmlUrl="{}" htmlUrl="{}"/>"#,
            escape(&f.title),
            escape(&f.url),
            escape(&f.site)
        ));
        for _ in &f.tags {
            s.push_str("</outline>")
        }
    }
    s.push_str("</body></opml>");
    s
}

#[test]
fn nested_roundtrip_and_rejections() {
    let feeds=parse(r#"<opml><body><outline text="A &amp; B"><outline title="世界"><outline text="&quot;Hi&quot;" xmlUrl="https://example.com/feed?a=1&amp;b=2"/></outline></outline></body></opml>"#).unwrap();
    assert_eq!(feeds[0].tags, ["A & B", "世界"]);
    assert_eq!(parse(&export(&feeds)).unwrap(), feeds);
    for bad in [
        "<opml><body>",
        "<html/>",
        "<opml><body><outline xmlUrl='file:///x'/></body></opml>",
        "<!DOCTYPE opml><opml><body/></opml>",
    ] {
        assert!(parse(bad).is_err())
    }
    for n in [500, 501] {
        assert_eq!(
            parse(&format!(
                "<opml><body>{}</body></opml>",
                "<outline xmlUrl='https://x'/>".repeat(n)
            ))
            .is_ok(),
            n == 500
        )
    }
}
