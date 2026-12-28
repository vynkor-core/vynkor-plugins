use crate::{
    store::{self, Article, Db, Feed},
    web, Config, Rpc,
};
use serde_json::json;
use std::{collections::HashSet, sync::Arc, time::Duration};

fn schedule(feeds: Vec<Feed>, now: i64, interval: i64) -> Vec<(i64, Feed)> {
    let step = interval / (feeds.len().max(1) as i64);
    let mut queue = Vec::new();
    for (i, f) in feeds.into_iter().enumerate() {
        if f.pending {
            continue;
        }
        let delay = interval.saturating_mul(1 << f.failures.min(5));
        let due = f
            .last_attempt_ms
            .unwrap_or(f.created_at_ms)
            .saturating_add(delay);
        let offset = due.saturating_sub(now).max(step * i as i64);
        if offset < interval {
            queue.push((offset, f))
        }
    }
    queue.sort_by_key(|(offset, _)| *offset);
    queue
}

pub async fn background(rpc: Rpc, cfg: Arc<Config>) {
    let db = Db::new(rpc.clone(), cfg.db_timeout_ms);
    let imports = async {
        loop {
            if let Ok(feeds) = db.list_feeds().await {
                for feed in feeds.iter().filter(|f| f.pending) {
                    if !matches!(db.get_feed(&feed.id).await,Ok(Some(current)) if current.pending) {
                        continue;
                    }
                    let _ = fetch_feed(&rpc, &db, feed, cfg.fetch_timeout_ms, cfg.keep).await;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
            tokio::select! {
            _ = rpc.imports.notified()=>{},
            _ = tokio::time::sleep(Duration::from_secs(300))=>{},
            }
        }
    };
    let periodic = async {
        if cfg.refresh_minutes == 0 {
            return;
        }
        let interval = i64::from(cfg.refresh_minutes) * 60000;
        loop {
            let feeds = db.list_feeds().await.unwrap_or_default();
            let start = tokio::time::Instant::now();
            let period = Duration::from_millis(interval as u64);
            for (offset, feed) in schedule(feeds, store::now_ms(), interval) {
                tokio::time::sleep_until(start + Duration::from_millis(offset as u64)).await;
                if let Ok(Some(current)) = db.get_feed(&feed.id).await {
                    if current.last_attempt_ms == feed.last_attempt_ms {
                        let _ =
                            fetch_feed(&rpc, &db, &current, cfg.fetch_timeout_ms, cfg.keep).await;
                    }
                }
            }
            tokio::time::sleep_until(start + period).await;
        }
    };
    tokio::join!(imports, periodic);
}

pub async fn fetch_feed(
    rpc: &Rpc,
    db: &Db,
    feed: &Feed,
    timeout: u32,
    keep: Option<usize>,
) -> Result<(usize, usize), String> {
    let page = web::get(rpc, feed, timeout).await;
    let _guard = rpc.writes.lock().await;
    let mut f = db
        .get_feed(&feed.id)
        .await?
        .ok_or("ERR_RSS_FEED choose an id from rss_list")?;
    if f.last_attempt_ms != feed.last_attempt_ms {
        return Ok((0, 0));
    }
    let now = store::now_ms();

    f.last_attempt_ms = Some(now);
    let result = page.and_then(|page| {
        let items = if page.unchanged {
            vec![]
        } else {
            web::parse(&mut f, &page.body, now)?
        };
        if !page.unchanged || page.etag.is_some() {
            f.etag = page.etag
        }
        if !page.unchanged || page.modified.is_some() {
            f.modified = page.modified
        }
        Ok((items, page.unchanged))
    });
    let (items, unchanged) = match result {
        Ok(v) => v,
        Err(e) => {
            f.pending = false;
            f.last_error = Some(e.clone());
            f.failures = f.failures.saturating_add(1);
            db.put_feed(&f).await?;
            return Err(e);
        }
    };
    let fetched = items.len();
    let count = merge(db, &f, items, unchanged, keep).await?;
    let notify = f.last_fetch_ms.is_some() && count > 0;
    f.pending = false;
    f.last_fetch_ms = Some(now);
    f.failures = 0;
    f.last_error = None;
    db.put_feed(&f).await?;
    if let Some(tx) = rpc.events.as_ref().filter(|_| notify) {
        let _ = tx
            .send(json!({"feed_id":f.id,"title":f.title,"count":count}))
            .await;
    }
    Ok((fetched, count))
}

// Keep the last response's links even for items evicted by the cap.
#[derive(Default, serde::Deserialize, serde::Serialize)]
struct Index {
    keys: Vec<String>,
    links: HashSet<String>,
}

pub async fn merge(
    db: &Db,
    f: &Feed,
    items: Vec<Article>,
    unchanged: bool,
    keep: Option<usize>,
) -> Result<usize, String> {
    let Some(keep) = keep else {
        return merge_all(db, f, items).await;
    };
    let key = format!("index:{}", f.id);
    let v = db.call("db_get", json!({"key":key})).await?;
    let index = serde_json::from_value::<Index>(v["value"].clone()).ok();
    if unchanged && index.as_ref().is_some_and(|i| i.keys.len() <= keep) {
        return Ok(0);
    }
    let mut articles = match &index {
        Some(i) => db.articles_by_key(&i.keys).await?,
        None if f.pending => vec![],
        None => db
            .list_articles()
            .await?
            .into_iter()
            .filter(|a| a.feed_id == f.id)
            .collect(),
    };
    let mut seen = index.unwrap_or_default().links;
    let links = if unchanged {
        seen.clone()
    } else {
        items.iter().map(|a| a.link.clone()).collect()
    };
    seen.extend(articles.iter().map(|a| a.link.clone()));
    let mut incoming: Vec<_> = items
        .into_iter()
        .filter(|a| !a.link.is_empty() && seen.insert(a.link.clone()))
        .collect();
    incoming.append(&mut articles);
    incoming.sort_by_key(|a| {
        (
            a.read,
            std::cmp::Reverse(a.published_ms.unwrap_or(a.created_at_ms)),
        )
    });
    // Invalidate before changing article rows so a retry can rebuild after a partial write.
    if !v["value"].is_null() && (incoming.len() > keep || incoming.iter().any(|a| a.id.is_empty()))
    {
        db.call("db_delete", json!({"key":key})).await?;
    }
    let mut keys = vec![];
    let mut count = 0;
    for (i, mut a) in incoming.into_iter().enumerate() {
        if i >= keep {
            if !a.id.is_empty() {
                db.call("db_delete", json!({"key":format!("article:{}",a.id)}))
                    .await?;
            }
            continue;
        }
        if a.id.is_empty() {
            a.id = db.next_id(store::NEXT_ARTICLE_ID).await?.to_string();
            db.put_article(&a).await?;
            count += 1;
        }
        keys.push(format!("article:{}", a.id));
    }
    db.call("db_set", json!({"key":key,"value":Index{keys,links}}))
        .await?;
    Ok(count)
}

/// Without a limit every link ever stored has a row of its own,
/// `seen:<feed>:<link>`. One list of them would outgrow the largest value
/// `database` accepts, and a check would read the whole archive each time.
/// The feed's index is then only the mark that these rows are complete.
async fn merge_all(db: &Db, f: &Feed, items: Vec<Article>) -> Result<usize, String> {
    let items: Vec<_> = items.into_iter().filter(|a| !a.link.is_empty()).collect();
    if items.is_empty() {
        return Ok(0);
    }
    let index = format!("index:{}", f.id);
    let v = db.call("db_get", json!({"key":index})).await?;
    if v["value"]["all"] != true {
        // Archives of older versions, or of a time with a limit.
        let mut links = serde_json::from_value::<Index>(v["value"].clone())
            .map(|i| i.links)
            .unwrap_or_default();
        if !f.pending {
            let stored = db.list_articles().await?;
            links.extend(
                stored
                    .into_iter()
                    .filter(|a| a.feed_id == f.id)
                    .map(|a| a.link),
            );
        }
        for link in &links {
            mark_seen(db, &f.id, link).await?;
        }
        db.call("db_set", json!({"key":index,"value":{"all":true}}))
            .await?;
    }
    let mut count = 0;
    for items in items.chunks(250) {
        let keys: Vec<_> = items.iter().map(|a| seen_key(&f.id, &a.link)).collect();
        let v = db.call("db_batch_get", json!({"keys":keys})).await?;
        let known = v["values"]
            .as_object()
            .ok_or("ERR_RSS_DATABASE check database availability and retry")?;
        let mut added = HashSet::new();
        for (a, key) in items.iter().zip(&keys) {
            if known.get(key).is_some_and(|v| !v.is_null()) || !added.insert(key) {
                continue;
            }
            let mut a = a.clone();
            a.id = db.next_id(store::NEXT_ARTICLE_ID).await?.to_string();
            db.put_article(&a).await?;
            mark_seen(db, &f.id, &a.link).await?;
            count += 1;
        }
    }
    Ok(count)
}

fn seen_key(feed: &str, link: &str) -> String {
    format!("seen:{feed}:{link}")
}

async fn mark_seen(db: &Db, feed: &str, link: &str) -> Result<(), String> {
    db.call("db_set", json!({"key":seen_key(feed, link),"value":1}))
        .await
        .map(drop)
}

pub async fn forget_seen(db: &Db, feed: &str) -> Result<(), String> {
    let v = db
        .call("db_keys", json!({"prefix":seen_key(feed, "")}))
        .await?;
    for key in v["keys"].as_array().into_iter().flatten() {
        db.call("db_delete", json!({"key":key})).await?;
    }
    Ok(())
}

#[test]
fn stagger_and_backoff() {
    let mut feed: Feed =
        serde_json::from_value(json!({"id":"1","url":"https://x/","title":"X","created_at_ms":0}))
            .unwrap();
    let slots = schedule(vec![feed.clone(); 3], 600, 600);
    assert_eq!(slots.iter().map(|s| s.0).collect::<Vec<_>>(), [0, 200, 400]);
    feed.last_attempt_ms = Some(600);
    feed.failures = 2;
    assert!(schedule(vec![feed.clone()], 2400, 600).is_empty());
    assert_eq!(schedule(vec![feed.clone()], 2700, 600)[0].0, 300);
    feed.pending = true;
    assert!(schedule(vec![feed], 5000, 600).is_empty());
}
