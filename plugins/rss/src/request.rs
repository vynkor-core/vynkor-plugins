use serde::Deserialize;
#[derive(Debug)]
pub enum RssRequest {
    Add {
        url: String,
    },
    Remove {
        id: String,
    },
    List,
    Import(String),
    Export,
    Fetch {
        id: String,
        timeout_ms: u64,
    },
    FetchAll {
        timeout_ms: u64,
    },
    Articles {
        feed_id: Option<String>,
        since_ms: Option<i64>,
        tag: Option<String>,
        unread_only: bool,
        query: Option<String>,
        limit: usize,
        offset: usize,
    },
    MarkRead {
        id: String,
        read: bool,
    },
    Batch {
        selection: Selection,
        read: bool,
    },
    Status,
}
#[derive(Deserialize)]
struct AddParams {
    url: String,
}
#[derive(Deserialize)]
struct IdParams {
    id: String,
}
#[derive(Deserialize)]
struct FetchParams {
    id: String,
    timeout_ms: Option<u64>,
}
#[derive(Deserialize)]
struct FetchAllParams {
    timeout_ms: Option<u64>,
}
#[derive(Deserialize)]
struct ArticlesParams {
    feed_id: Option<String>,
    since_ms: Option<i64>,
    tag: Option<String>,
    unread_only: Option<bool>,
    query: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MarkReadParams {
    id: Option<String>,
    ids: Option<Vec<String>>,
    feed_id: Option<String>,
    before_ms: Option<i64>,
    read: Option<bool>,
}

pub fn validate_url(url: &str) -> Result<String, String> {
    let mut u = url::Url::parse(url.trim()).map_err(|_| "provide an HTTP(S) URL")?;
    u.set_fragment(None);
    if !matches!(u.scheme(), "http" | "https")
        || !u.username().is_empty()
        || u.password().is_some()
        || u.as_str().len() > 2048
    {
        return Err("use an HTTP(S) URL without credentials up to 2048 bytes".into());
    }
    Ok(u.into())
}

pub fn parse_request(action: &str, params_json: &[u8]) -> Result<RssRequest, String> {
    match action {
        "rss_export_opml" => Ok(RssRequest::Export),
        "rss_import_opml" => {
            #[derive(Deserialize)]
            struct Import {
                data: String,
            }
            let p: Import =
                serde_json::from_slice(params_json).map_err(|_| "provide OPML text in data")?;
            Ok(RssRequest::Import(p.data))
        }
        "rss_add" => {
            let p: AddParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for rss_add: {e}"))?;
            Ok(RssRequest::Add {
                url: validate_url(&p.url)?,
            })
        }
        "rss_remove" => {
            let p: IdParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for rss_remove: {e}"))?;
            if p.id.trim().is_empty() {
                return Err("params.id must not be empty".into());
            }
            Ok(RssRequest::Remove {
                id: p.id.trim().to_string(),
            })
        }
        "rss_list" => Ok(RssRequest::List),
        "rss_fetch" => {
            let p: FetchParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for rss_fetch: {e}"))?;
            if p.id.trim().is_empty() {
                return Err("params.id must not be empty".into());
            }
            let timeout_ms = p.timeout_ms.unwrap_or(10000);
            if timeout_ms == 0 || timeout_ms > 30000 {
                return Err("params.timeout_ms must be 1..30000".into());
            }
            Ok(RssRequest::Fetch {
                id: p.id.trim().to_string(),
                timeout_ms,
            })
        }
        "rss_fetch_all" => {
            let p: FetchAllParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for rss_fetch_all: {e}"))?;
            let timeout_ms = p.timeout_ms.unwrap_or(10000);
            if timeout_ms == 0 || timeout_ms > 30000 {
                return Err("params.timeout_ms must be 1..30000".into());
            }
            Ok(RssRequest::FetchAll { timeout_ms })
        }
        "rss_articles" => {
            let p: ArticlesParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for rss_articles: {e}"))?;
            let limit = p.limit.unwrap_or(50);
            if limit == 0 || limit > 500 {
                return Err("params.limit must be 1..500".into());
            }
            Ok(RssRequest::Articles {
                feed_id: p.feed_id.and_then(|s| {
                    let t = s.trim().to_string();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t)
                    }
                }),
                unread_only: p.unread_only.unwrap_or(false),
                query: p.query.and_then(|s| {
                    let t = s.trim().to_string();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t)
                    }
                }),
                since_ms: p.since_ms,
                tag: p.tag,
                limit,
                offset: p.offset.unwrap_or(0),
            })
        }
        "rss_mark_read" => {
            let p: MarkReadParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for rss_mark_read: {e}"))?;
            let read = p.read.unwrap_or(true);
            let selection = match (p.id, p.ids, p.feed_id, p.before_ms) {
                (Some(id), None, None, None) if !id.trim().is_empty() => {
                    return Ok(RssRequest::MarkRead {
                        id: id.trim().into(),
                        read,
                    })
                }
                (None, Some(ids), None, None)
                    if (1..=500).contains(&ids.len())
                        && ids.iter().all(|id| !id.trim().is_empty()) =>
                {
                    Selection::Ids(ids.into_iter().map(|id| id.trim().to_owned()).collect())
                }
                (None, None, Some(feed), Some(before)) if !feed.trim().is_empty() => {
                    Selection::Feed(feed.trim().into(), before)
                }
                _ => return Err("provide id, ids (1..500), or feed_id with before_ms".into()),
            };
            Ok(RssRequest::Batch { selection, read })
        }
        "rss_status" => Ok(RssRequest::Status),
        other => Err(format!("unknown action: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn add_ok() {
        assert!(parse_request("rss_add", br#"{"url":"https://example.com/feed.xml"}"#).is_ok());
    }
    #[test]
    fn add_rejects_bad() {
        assert!(parse_request("rss_add", br#"{"url":"ftp://x"}"#).is_err());
    }
    #[test]
    fn articles_defaults() {
        match parse_request("rss_articles", b"{}").unwrap() {
            RssRequest::Articles { limit, .. } => assert_eq!(limit, 50),
            _ => panic!(),
        }
    }
}

#[derive(Debug)]
pub enum Selection {
    Ids(std::collections::BTreeSet<String>),
    Feed(String, i64),
}

#[test]
fn batch_selectors_are_exclusive() {
    for bad in [
        r#"{"ids":[]}"#,
        r#"{"ids":[" "]}"#,
        r#"{"feed_id":"a"}"#,
        r#"{"id":"a","ids":["b"]}"#,
    ] {
        assert!(parse_request("rss_mark_read", bad.as_bytes()).is_err());
    }
    let req = parse_request("rss_mark_read", br#"{"ids":["a"," a "],"read":false}"#).unwrap();
    assert!(
        matches!(req,RssRequest::Batch{selection:Selection::Ids(ids),read:false} if ids.len()==1)
    );
    assert!(parse_request("rss_mark_read", br#"{"feed_id":"a","before_ms":5}"#).is_ok());
}
