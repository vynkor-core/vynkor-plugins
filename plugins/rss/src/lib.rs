mod opml;
mod refresh;
mod web;
pub use refresh::background;
use refresh::fetch_feed;
use std::{collections::HashSet, sync::Arc};
pub mod request;
pub mod store;

use serde_json::{json, Value};
use store::{Article, Feed};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone)]
pub struct Config {
    pub refresh_minutes: u32,
    /// articles kept per feed; `None` keeps every one
    pub keep: Option<usize>,
    pub db_timeout_ms: u32,
    pub fetch_timeout_ms: u32,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            refresh_minutes: 60,
            keep: None,
            db_timeout_ms: 5000,
            fetch_timeout_ms: 10000,
        }
    }
}
impl Config {
    pub fn from_env() -> Self {
        let db_timeout_ms = std::env::var("RSS_PLUGIN_DB_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5000);
        let fetch_timeout_ms = std::env::var("RSS_PLUGIN_FETCH_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(10000);
        Self {
            refresh_minutes: match std::env::var("RSS_PLUGIN_REFRESH_MINUTES")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(60)
            {
                0 => 0,
                n => n.max(10),
            },
            keep: std::env::var("RSS_PLUGIN_KEEP_PER_FEED")
                .ok()
                .and_then(|s| s.parse().ok())
                .filter(|n| *n > 0),
            db_timeout_ms,
            fetch_timeout_ms,
        }
    }
}

pub struct RpcCall {
    pub action: String,
    pub params_json: Vec<u8>,
    pub timeout_ms: u32,
    pub reply: oneshot::Sender<Result<Value, String>>,
}
#[derive(Clone)]
pub struct Rpc {
    writes: Arc<tokio::sync::Mutex<()>>,
    imports: Arc<tokio::sync::Notify>,
    pub events: Option<mpsc::Sender<Value>>,
    tx: mpsc::Sender<RpcCall>,
}
impl Rpc {
    pub fn new(tx: mpsc::Sender<RpcCall>) -> Self {
        Self {
            tx,
            writes: Default::default(),
            imports: Default::default(),
            events: None,
        }
    }
    pub async fn call(
        &self,
        action: &str,
        params: Value,
        timeout_ms: u32,
    ) -> Result<Value, String> {
        let params_json = serde_json::to_vec(&params)
            .map_err(|e| format!("failed to encode {action} params: {e}"))?;
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(RpcCall {
                action: action.to_string(),
                params_json,
                timeout_ms,
                reply,
            })
            .await
            .map_err(|_| format!("{action} aborted"))?;
        let effective = if timeout_ms == 0 { 30_000 } else { timeout_ms };
        match tokio::time::timeout(std::time::Duration::from_millis(effective as u64), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(format!("{action} aborted")),
            Err(_) => Err(format!("{action} timed out after {effective} ms")),
        }
    }
}

#[derive(Debug)]
pub struct ActionResult {
    pub data: Vec<u8>,
    pub event: Option<(String, Value)>,
}

pub async fn handle_action(
    rpc: Rpc,
    config: &Config,
    action: &str,
    params_json: &[u8],
    start: std::time::Instant,
) -> Result<ActionResult, String> {
    dispatch(rpc, config, action, params_json, start)
        .await
        .map_err(|e| {
            if e.starts_with("ERR_RSS_") {
                e
            } else {
                "ERR_RSS_DATABASE check stored data and retry".into()
            }
        })
}

fn public_feed(f: &Feed) -> Value {
    json!({"id":f.id,"url":f.url,"title":f.title,"site":f.site,"tags":f.tags,"created_at_ms":f.created_at_ms,"last_fetch_ms":f.last_fetch_ms,"last_error":f.last_error})
}

async fn dispatch(
    rpc: Rpc,
    config: &Config,
    action: &str,
    params_json: &[u8],
    start: std::time::Instant,
) -> Result<ActionResult, String> {
    use request::RssRequest::*;
    let req = request::parse_request(action, params_json)
        .map_err(|_| "ERR_RSS_PARAMS check the action parameters and try again")?;
    let _guard = if matches!(
        req,
        Remove { .. } | Batch { .. } | MarkRead { .. } | Import(_)
    ) {
        Some(rpc.writes.lock().await)
    } else {
        None
    };
    let db = store::Db::new(rpc.clone(), config.db_timeout_ms);
    match req {
        Export => ok(json!({"data":opml::export(&db.list_feeds().await?)}), None),
        Import(data) => {
            let feeds = opml::parse(&data)?;
            let mut urls: HashSet<_> = db
                .list_feeds()
                .await?
                .into_iter()
                .filter_map(|f| request::validate_url(&f.url).ok())
                .collect();
            let mut imported = 0;
            let total = feeds.len();
            for mut feed in feeds {
                if !urls.insert(feed.url.clone()) {
                    continue;
                }
                feed.id = db.next_id(store::NEXT_FEED_ID).await?.to_string();
                feed.created_at_ms = store::now_ms();
                db.put_feed(&feed).await?;
                imported += 1;
                rpc.imports.notify_one();
            }
            ok(json!({"imported":imported,"skipped":total-imported}), None)
        }
        Add { url } => {
            let existing = db.list_feeds().await?;
            let found = |f: &Feed| ok(json!({"id":f.id,"feed":public_feed(f)}), None);
            if let Some(f) = existing
                .iter()
                .find(|f| request::validate_url(&f.url).ok().as_ref() == Some(&url))
            {
                return found(f);
            }
            let mut feed = Feed {
                title: url.clone(),
                url,
                created_at_ms: store::now_ms(),
                ..Default::default()
            };
            let page = web::get(&rpc, &feed, config.fetch_timeout_ms).await?;
            let parsed = web::parse(&mut feed, &page.body, store::now_ms());
            let mut articles = match parsed {
                Ok(articles) => articles,
                Err(e) => match web::choices(&feed.url, &page.body).as_slice() {
                    [] => return Err(e),
                    [one] => {
                        feed.site = feed.url;
                        feed.url = one["url"].as_str().unwrap_or_default().into();
                        feed.title = one["title"].as_str().unwrap_or_default().into();
                        if let Some(f) = existing.iter().find(|f| f.url == feed.url) {
                            return found(f);
                        }
                        let page = web::get(&rpc, &feed, config.fetch_timeout_ms).await?;
                        web::parse(&mut feed, &page.body, store::now_ms())?
                    }
                    choices => return ok(json!({"choices":choices}), None),
                },
            };
            let _guard = rpc.writes.lock().await;
            if let Some(f) = db.list_feeds().await?.iter().find(|f| f.url == feed.url) {
                return found(f);
            }
            feed.id = db.next_id(store::NEXT_FEED_ID).await?.to_string();
            for a in &mut articles {
                a.feed_id = feed.id.clone();
            }
            feed.last_fetch_ms = Some(store::now_ms());
            feed.last_attempt_ms = feed.last_fetch_ms;
            db.put_feed(&feed).await?;
            refresh::merge(&db, &feed, articles, false, config.keep).await?;
            ok(
                json!({"id":feed.id,"feed":public_feed(&feed)}),
                Some(("feed_added".into(), json!({"id":feed.id,"url":feed.url}))),
            )
        }
        Remove { id } => {
            let removed = db.delete_feed(&id).await?;
            // also delete articles for that feed
            if removed {
                db.call("db_delete", json!({"key":format!("index:{id}")}))
                    .await?;
                let articles = db.list_articles().await?;
                for a in articles.iter().filter(|a| a.feed_id == id) {
                    db.call("db_delete", json!({"key": format!("article:{}", a.id)}))
                        .await?;
                }
                refresh::forget_seen(&db, &id).await?;
            }
            ok(
                json!({"removed": removed}),
                removed.then(|| ("feed_removed".into(), json!({"id": id}))),
            )
        }
        List => {
            let mut feeds = db.list_feeds().await?;
            feeds.sort_by_key(|a| a.created_at_ms);
            let mut unread = std::collections::HashMap::new();
            for a in db.list_articles().await?.into_iter().filter(|a| !a.read) {
                *unread.entry(a.feed_id).or_insert(0usize) += 1;
            }
            let feeds: Vec<_> = feeds
                .iter()
                .map(|f| {
                    let mut v = public_feed(f);
                    v["unread_count"] = json!(unread.get(&f.id).copied().unwrap_or_default());
                    v
                })
                .collect();
            ok(json!({"feeds": feeds}), None)
        }
        Fetch { id, timeout_ms } => {
            let feed = db
                .get_feed(&id)
                .await?
                .ok_or_else(|| "ERR_RSS_FEED choose an id from rss_list".to_string())?;
            let (fetched, new) =
                fetch_feed(&rpc, &db, &feed, timeout_ms as u32, config.keep).await?;
            ok(
                json!({"fetched": fetched, "new": new}),
                Some((
                    "feed_fetched".into(),
                    json!({"id": id, "fetched": fetched, "new": new}),
                )),
            )
        }
        FetchAll { timeout_ms } => {
            let feeds = db.list_feeds().await?;
            let mut total_fetched = 0;
            let mut total_new = 0;
            let mut failed = vec![];
            for feed in feeds.iter() {
                // One dead site must not stop the rest.
                match fetch_feed(&rpc, &db, feed, timeout_ms as u32, config.keep).await {
                    Ok((f, n)) => {
                        total_fetched += f;
                        total_new += n;
                    }
                    Err(e) => failed.push(json!({"id":feed.id,"title":feed.title,"error":e})),
                }
            }
            ok(
                json!({"fetched": total_fetched, "new": total_new, "feeds": feeds.len(), "failed": failed}),
                Some((
                    "fetch_all".into(),
                    json!({"fetched": total_fetched, "new": total_new}),
                )),
            )
        }
        Articles {
            feed_id,
            unread_only,
            query,
            since_ms,
            tag,
            limit,
            offset,
        } => {
            let mut articles = db.list_articles().await?;
            if let Some(fid) = feed_id {
                articles.retain(|a| a.feed_id == fid);
            }
            if let Some(since) = since_ms {
                articles.retain(|a| a.published_ms.unwrap_or(a.created_at_ms) >= since)
            }
            if let Some(tag) = tag {
                let ids: HashSet<_> = db
                    .list_feeds()
                    .await?
                    .into_iter()
                    .filter(|f| f.tags.contains(&tag))
                    .map(|f| f.id)
                    .collect();
                articles.retain(|a| ids.contains(&a.feed_id))
            }
            if unread_only {
                articles.retain(|a| !a.read);
            }
            if let Some(q) = query {
                let ql = q.to_lowercase();
                articles.retain(|a| {
                    a.title.to_lowercase().contains(&ql) || a.link.to_lowercase().contains(&ql)
                });
            }
            articles.sort_by(|a, b| {
                b.published_ms
                    .unwrap_or(b.created_at_ms)
                    .cmp(&a.published_ms.unwrap_or(a.created_at_ms))
            });
            let total = articles.len();
            let page: Vec<&Article> = articles.iter().skip(offset).take(limit).collect();
            ok(json!({"articles": page, "total": total}), None)
        }
        MarkRead { id, read } => {
            let mut article = db
                .get_article(&id)
                .await?
                .ok_or_else(|| "ERR_RSS_ARTICLE choose an id from rss_articles".to_string())?;
            article.read = read;
            db.put_article(&article).await?;
            ok(json!({"updated": true, "article": article}), None)
        }
        Batch { selection, read } => {
            let articles = match selection {
                request::Selection::Ids(ids) => {
                    let keys: Vec<_> = ids
                        .iter()
                        .map(|id| format!("{}{id}", store::ARTICLE_PREFIX))
                        .collect();
                    let articles = db.articles_by_key(&keys).await?;
                    let found: std::collections::BTreeSet<_> =
                        articles.iter().map(|a| a.id.clone()).collect();
                    if !ids.is_subset(&found) {
                        return Err("ERR_RSS_ARTICLE choose an id from rss_articles".to_string());
                    }
                    articles
                }
                request::Selection::Feed(feed, before) => db
                    .list_articles()
                    .await?
                    .into_iter()
                    .filter(|a| {
                        a.feed_id == feed && a.published_ms.unwrap_or(a.created_at_ms) < before
                    })
                    .collect(),
            };
            let mut changed = 0usize;
            for mut article in articles {
                if article.read != read {
                    article.read = read;
                    db.put_article(&article).await?;
                    changed += 1;
                }
            }
            ok(json!({"updated":changed>0,"changed":changed}), None)
        }
        Status => {
            let uptime_ms = start.elapsed().as_millis() as u64;
            ok(
                json!({"version": env!("CARGO_PKG_VERSION"), "uptime_ms": uptime_ms, "engine_ready": true, "last_error": Value::Null, "counters": {}}),
                None,
            )
        }
    }
}

fn ok(data: Value, event: Option<(String, Value)>) -> Result<ActionResult, String> {
    let data = serde_json::to_vec(&data).map_err(|e| format!("encode: {e}"))?;
    Ok(ActionResult { data, event })
}

#[tokio::test]
async fn batch_read_updates_only_selected_articles() {
    let (tx, mut rx) = mpsc::channel::<RpcCall>(8);
    let rpc = Rpc::new(tx);
    let worker = tokio::spawn(async move {
        let mut rows = json!({});
        for (id, feed, published) in [("1", "a", None), ("2", "a", Some(10)), ("3", "b", Some(5))] {
            rows[format!("article:{id}")] = json!({"id":id,"feed_id":feed,"title":"","link":"","created_at_ms":5,"published_ms":published,"read":false});
        }
        while let Some(call) = rx.recv().await {
            let p: Value = serde_json::from_slice(&call.params_json).unwrap();
            let res = match call.action.as_str() {
                "db_keys" => json!({"keys":["article:1","article:2","article:3"]}),
                "db_batch_get" => {
                    let mut values = json!({});
                    for key in p["keys"].as_array().unwrap() {
                        let k = key.as_str().unwrap();
                        values[k] = rows[k].clone();
                    }
                    json!({"values":values})
                }
                "db_set" => {
                    rows[p["key"].as_str().unwrap()] = p["value"].clone();
                    json!({"ok":true})
                }
                _ => panic!("unexpected action"),
            };
            call.reply.send(Ok(res)).unwrap();
        }
        rows
    });
    for (params, expected) in [
        (r#"{"feed_id":"a","before_ms":10}"#, 1),
        (r#"{"feed_id":"a","before_ms":10}"#, 0),
        (r#"{"ids":["1","1"],"read":false}"#, 1),
    ] {
        let r = handle_action(
            rpc.clone(),
            &Config::default(),
            "rss_mark_read",
            params.as_bytes(),
            std::time::Instant::now(),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&r.data).unwrap()["changed"],
            expected
        );
    }
    assert!(handle_action(
        rpc,
        &Config::default(),
        "rss_mark_read",
        br#"{"ids":["2","missing"]}"#,
        std::time::Instant::now()
    )
    .await
    .is_err());
    let rows = worker.await.unwrap();
    assert!(rows
        .as_object()
        .unwrap()
        .values()
        .all(|a| a["read"] == false));
}
