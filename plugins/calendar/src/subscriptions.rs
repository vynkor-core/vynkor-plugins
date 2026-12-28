use super::{ics, ok, ActionResult, EventDoc, Rpc};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const INVALID: &str =
    "ERR_CALENDAR_FEED check the calendar link and ICS format (maximum 5 MiB and 5000 events)";
const STORAGE: &str = "ERR_CALENDAR_STORAGE check database availability and retry";
const MAX: usize = 5 * 1024 * 1024;
// Serialize snapshot switches and readers so an inactive slot can be reused safely.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Serialize, Deserialize)]
struct Feed {
    id: String,
    name: String,
    url: String,
    slot: bool,
    parts: usize,
}

fn parse(text: &str) -> Result<Vec<ics::ParsedEvent>, String> {
    if text.len() > MAX {
        return Err(INVALID.into());
    }
    let lines = ics::unfold_lines(text.trim());
    let count = lines
        .iter()
        .filter(|l| l.eq_ignore_ascii_case("BEGIN:VEVENT"))
        .count();
    if count > 5000
        || !lines
            .first()
            .is_some_and(|l| l.eq_ignore_ascii_case("BEGIN:VCALENDAR"))
        || !lines
            .last()
            .is_some_and(|l| l.eq_ignore_ascii_case("END:VCALENDAR"))
        || lines
            .iter()
            .filter(|l| l.eq_ignore_ascii_case("END:VEVENT"))
            .count()
            != count
    {
        return Err(INVALID.into());
    }
    drop(lines);
    let mut events = ics::parse_ics(text).map_err(|_| INVALID)?;
    if events.is_empty() && count > 0 {
        return Err(INVALID.into());
    }
    // One odd event must not cost the whole calendar.
    for e in &mut events {
        if let Some(rule) = e.rrule.take() {
            e.rrule = super::request::validate_rrule(&rule).ok();
        }
    }
    Ok(events)
}

async fn db(r: &Rpc, a: &str, p: Value) -> Result<Value, String> {
    r.call(a, p, 5000).await.map_err(|_| STORAGE.into())
}
async fn set(r: &Rpc, key: String, value: Value) -> Result<(), String> {
    if db(r, "db_set", json!({"key":key,"value":value})).await?["ok"] != true {
        return Err(STORAGE.into());
    }
    Ok(())
}
async fn feeds(r: &Rpc) -> Result<Vec<Feed>, String> {
    let keys = db(r, "db_keys", json!({"prefix":"feed:"})).await?;
    let mut out = vec![];
    for key in keys["keys"].as_array().ok_or(STORAGE)? {
        let v = db(r, "db_get", json!({"key":key})).await?;
        out.push(serde_json::from_value(v["value"].clone()).map_err(|_| STORAGE)?);
    }
    Ok(out)
}
fn key(id: &str, slot: bool, i: usize) -> String {
    format!("ics:{id}:{slot}:{i}")
}
async fn cleanup(r: &Rpc, f: &Feed) {
    for i in 0..f.parts {
        let _ = db(r, "db_delete", json!({"key":key(&f.id,f.slot,i)})).await;
    }
}
/// Download and check a feed. Done without [`LOCK`]: a slow server must not
/// keep the user's own events waiting.
async fn download(r: &Rpc, f: &Feed) -> Result<String, String> {
    let v = r
        .call("http_request", json!({"method":"GET","url":f.url}), 30000)
        .await
        .map_err(|_| INVALID)?;
    if v["status"] != 200 || v["truncated"] == true {
        return Err(INVALID.into());
    }
    let body = v["body"].as_str().ok_or(INVALID)?;
    parse(body)?;
    Ok(body.to_string())
}

async fn store(r: &Rpc, f: &Feed, body: &str) -> Result<(), String> {
    let chunks = body.as_bytes().chunks(700_000);
    let parts = chunks.len();
    for (i, b) in chunks.enumerate() {
        set(r, key(&f.id, !f.slot, i), Value::String(STANDARD.encode(b))).await?;
    }
    set(
        r,
        format!("feed:{}", f.id),
        json!({"id":f.id,"name":f.name,"url":f.url,"slot":!f.slot,"parts":parts}),
    )
    .await?;
    cleanup(r, f).await;
    Ok(())
}
async fn snapshot(r: &Rpc, f: &Feed) -> Result<Vec<ics::ParsedEvent>, String> {
    let mut bytes = vec![];
    for i in 0..f.parts {
        let v = db(r, "db_get", json!({"key":key(&f.id,f.slot,i)})).await?;
        STANDARD
            .decode_vec(v["value"].as_str().ok_or(STORAGE)?, &mut bytes)
            .map_err(|_| STORAGE)?;
    }
    parse(std::str::from_utf8(&bytes).map_err(|_| STORAGE)?)
}
pub(super) async fn combined(r: &Rpc, mut docs: Vec<EventDoc>) -> Result<Vec<EventDoc>, String> {
    let _guard = LOCK.lock().await;
    for f in feeds(r).await? {
        // The user's own events stay visible whatever happens to a feed.
        let Ok(events) = snapshot(r, &f).await else {
            eprintln!("[calendar] subscription {} is unreadable, refresh it", f.id);
            continue;
        };
        for (i, e) in events.into_iter().enumerate() {
            docs.push(EventDoc {
                id: format!("sub:{}:{i}", f.id),
                source: Some(f.name.clone()),
                title: e.title,
                description: e.description,
                location: e.location,
                start_ms: e.start_ms,
                end_ms: e.end_ms,
                all_day: e.all_day,
                rrule: e.rrule,
                exclusions: e.exclusions,
                zone: e.zone,
                ..Default::default()
            });
        }
    }
    Ok(docs)
}
async fn refresh(r: &Rpc, f: Feed) -> Result<(), String> {
    let body = download(r, &f).await?;
    let _guard = LOCK.lock().await;
    // It may have been removed or refreshed during the download.
    match feeds(r).await?.into_iter().find(|now| now.id == f.id) {
        Some(now) => store(r, &now, &body).await,
        None => Ok(()),
    }
}
pub(super) fn handles(a: &str) -> bool {
    matches!(
        a,
        "calendar_subscribe"
            | "calendar_unsubscribe"
            | "calendar_subscriptions"
            | "calendar_refresh"
    )
}
fn feed_url(raw: &str) -> Result<url::Url, String> {
    let mut url = url::Url::parse(raw).map_err(|_| INVALID)?;
    if url.host().is_none() {
        return Err(INVALID.into());
    }
    if url.scheme() == "webcal" {
        url = url::Url::parse(&format!("https{}", &url[url::Position::AfterScheme..]))
            .map_err(|_| INVALID)?;
    }
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(INVALID.into());
    }
    Ok(url)
}

#[test]
fn webcal_uses_https_and_preserves_the_link() {
    for scheme in ["webcal", "https"] {
        let url = feed_url(&format!("{scheme}://example.org/feed")).unwrap();
        assert_eq!(url.as_str(), "https://example.org/feed");
    }
    assert_eq!(
        feed_url("webcal://example.org:8443/a%20b?lang=en")
            .unwrap()
            .as_str(),
        "https://example.org:8443/a%20b?lang=en"
    );
    for invalid in [
        "http://example.org/feed",
        "webcal:///feed",
        "webcal://user@example.org/feed",
    ] {
        assert!(feed_url(invalid).is_err());
    }
}

pub(super) async fn action(r: &Rpc, a: &str, p: &[u8]) -> Result<ActionResult, String> {
    let p: Value =
        serde_json::from_slice(p).map_err(|_| "ERR_CALENDAR_PARAMS supply a JSON object")?;
    match a {
        "calendar_subscribe" => {
            let name = p["name"]
                .as_str()
                .map(str::trim)
                .filter(|n| !n.is_empty() && n.len() <= 512)
                .ok_or("ERR_CALENDAR_NAME supply a calendar name up to 512 bytes")?;
            let url = feed_url(p["url"].as_str().ok_or(INVALID)?)?;
            let id = db(r, "db_incr", json!({"key":"meta:feed_id"})).await?["value"]
                .as_u64()
                .ok_or(STORAGE)?
                .to_string();
            let feed = Feed {
                id: id.clone(),
                name: name.into(),
                url: url.into(),
                slot: false,
                parts: 0,
            };
            let body = download(r, &feed).await?;
            let _guard = LOCK.lock().await;
            store(r, &feed, &body).await?;
            ok(json!({"id":id,"name":name}), None)
        }
        "calendar_subscriptions" => ok(
            json!({"subscriptions":feeds(r).await?.iter().map(|f|json!({"id":f.id,"name":f.name})).collect::<Vec<_>>()}),
            None,
        ),
        "calendar_unsubscribe" => {
            let _guard = LOCK.lock().await;
            let f = feeds(r)
                .await?
                .into_iter()
                .find(|f| p["id"] == f.id)
                .ok_or("ERR_CALENDAR_ID choose an id from calendar_subscriptions")?;
            if db(r, "db_delete", json!({"key":format!("feed:{}",f.id)})).await?["deleted"] != true
            {
                return Err(STORAGE.into());
            }
            cleanup(r, &f).await;
            ok(json!({"deleted":true}), None)
        }
        _ => {
            let mut failed = vec![];
            let mut refreshed = 0;
            for f in feeds(r).await? {
                let id = f.id.clone();
                match refresh(r, f).await {
                    Ok(()) => refreshed += 1,
                    Err(_) => failed.push(id),
                }
            }
            ok(json!({"refreshed":refreshed,"failed":failed}), None)
        }
    }
}
pub async fn run(r: Rpc) {
    let hours = std::env::var("CALENDAR_PLUGIN_SUBSCRIPTION_HOURS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|h| *h > 0)
        .unwrap_or(12);
    // The stored copy serves until then; at login the network is rarely up yet.
    let first = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let period = std::time::Duration::from_secs(u64::from(hours) * 3600);
    let mut timer = tokio::time::interval_at(first, period);
    loop {
        timer.tick().await;
        let _ = action(&r, "calendar_refresh", b"{}").await;
    }
}

#[test]
fn rejects_large_or_partial_snapshots() {
    assert!(parse(&"x".repeat(MAX + 1)).is_err());
    let item = "BEGIN:VEVENT\nDTSTART:20260101\nEND:VEVENT\n";
    assert!(parse(&format!(
        "BEGIN:VCALENDAR\n{}END:VCALENDAR",
        item.repeat(5001)
    ))
    .is_err());
    assert!(parse("BEGIN:VCALENDAR\nBEGIN:VEVENT\nEND:VEVENT\nEND:VCALENDAR").is_err());
}

#[test]
fn recurring_snapshot_excludes_dates_without_expanding_storage() {
    let events=parse("BEGIN:VCALENDAR\nBEGIN:VEVENT\nDTSTART:20260101T000000Z\nRRULE:FREQ=DAILY;COUNT=4\nEXDATE:20260102T000000Z,20260103T000000Z\nEND:VEVENT\nEND:VCALENDAR").unwrap();
    assert_eq!(events.len(), 1);
    let e = &events[0];
    let docs = [EventDoc {
        start_ms: e.start_ms,
        rrule: e.rrule.clone(),
        exclusions: e.exclusions.clone(),
        ..Default::default()
    }];
    let window = super::expand_window(
        &docs,
        None,
        None,
        e.start_ms,
        e.start_ms + 4 * ics::MS_PER_DAY,
    );
    assert_eq!(window.len(), 2);
    assert_eq!(window[1].0, e.start_ms + 3 * ics::MS_PER_DAY);
}
