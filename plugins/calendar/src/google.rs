//! Live Google Calendar actions. Local calendar events remain in database.
mod request;

use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::Rpc;
use request::{encode, GoogleRequest, TimeRange};

const API: &str = "https://www.googleapis.com/calendar/v3";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const CREDENTIALS: &str = "CALENDAR_PLUGIN_GOOGLE_CREDENTIALS";
const HTTP_TIMEOUT_MS: u32 = 8_000;

pub struct GoogleCalendar {
    enabled: bool,
    writable: bool,
    default_calendar: String,
    token: Mutex<Option<AccessToken>>,
}

#[derive(Deserialize)]
struct Credentials {
    client_id: String,
    client_secret: String,
    refresh_token: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
}

struct AccessToken {
    value: String,
    expires_at: Instant,
}

struct Request {
    method: &'static str,
    url: String,
    body: Option<Value>,
    etag: Option<String>,
}

impl Request {
    fn get(path: &str, pairs: &[(&str, &str)]) -> Self {
        let query = form(pairs);
        Self {
            method: "GET",
            url: if query.is_empty() {
                format!("{API}{path}")
            } else {
                format!("{API}{path}?{query}")
            },
            body: None,
            etag: None,
        }
    }

    fn mutation(
        method: &'static str,
        path: &str,
        body: Option<Value>,
        etag: Option<String>,
    ) -> Self {
        Self {
            method,
            url: format!("{API}{path}"),
            body,
            etag,
        }
    }
}

impl GoogleCalendar {
    pub fn new(enabled: bool, writable: bool, default_calendar: String) -> Self {
        Self {
            enabled,
            writable,
            default_calendar,
            token: Mutex::new(None),
        }
    }

    pub fn from_env() -> Self {
        let flag = |key| {
            std::env::var(key).is_ok_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "on"
                )
            })
        };
        Self::new(
            flag("CALENDAR_PLUGIN_GOOGLE_ENABLED"),
            flag("CALENDAR_PLUGIN_GOOGLE_WRITE"),
            std::env::var("CALENDAR_PLUGIN_GOOGLE_DEFAULT_CALENDAR")
                .ok()
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| "primary".into()),
        )
    }

    pub async fn handle(&self, rpc: &Rpc, action: &str, params: &[u8]) -> Result<Value, String> {
        if action == "google_calendar_status" {
            return Ok(json!({
                "enabled": self.enabled,
                "write_enabled": self.enabled && self.writable,
                "default_calendar": self.default_calendar,
            }));
        }
        if !self.enabled {
            return Err("Google Calendar is disabled. Set CALENDAR_PLUGIN_GOOGLE_ENABLED=1 after connecting an account.".into());
        }
        let req = GoogleRequest::parse(action, params)?;
        if req.is_write() && !self.writable {
            return Err("Google Calendar is read-only. An operator must enable CALENDAR_PLUGIN_GOOGLE_WRITE and grant Google write access.".into());
        }
        match req {
            GoogleRequest::Calendars(p) => {
                let size = p.size()?.to_string();
                let pairs = [
                    ("maxResults", size.as_str()),
                    ("pageToken", p.page_token.as_deref().unwrap_or_default()),
                    (
                        "fields",
                        "nextPageToken,items(id,summary,timeZone,primary,accessRole)",
                    ),
                ];
                let result = self
                    .call(rpc, Request::get("/users/me/calendarList", &pairs))
                    .await?;
                page(result, "calendars")
            }
            GoogleRequest::Events(p) => {
                let path = self.events_path(p.calendar_id.as_deref())?;
                let size = p.page.size()?.to_string();
                let from = wire_time(p.range.from);
                let to = wire_time(p.range.to);
                let fields = format!("nextPageToken,items({EVENT_FIELDS})");
                let pairs = [
                    ("timeMin", from.as_str()),
                    ("timeMax", to.as_str()),
                    ("singleEvents", "true"),
                    ("orderBy", "startTime"),
                    ("showDeleted", "false"),
                    ("q", p.query.as_deref().unwrap_or_default()),
                    ("maxResults", size.as_str()),
                    (
                        "pageToken",
                        p.page.page_token.as_deref().unwrap_or_default(),
                    ),
                    ("fields", fields.as_str()),
                ];
                let result = self.call(rpc, Request::get(&path, &pairs)).await?;
                page(result, "events")
            }
            GoogleRequest::Get(p) => {
                let path = self.event_path(p.calendar_id.as_deref(), &p.event_id)?;
                self.call(rpc, Request::get(&path, &[("fields", EVENT_FIELDS)]))
                    .await
            }
            GoogleRequest::FreeBusy(p) => {
                let mut ids = p
                    .calendar_ids
                    .unwrap_or_else(|| vec![self.default_calendar.clone()]);
                if ids.iter().any(|id| id == "primary") {
                    let primary = self
                        .call(rpc, Request::get("/calendars/primary", &[("fields", "id")]))
                        .await?;
                    let id = primary["id"]
                        .as_str()
                        .ok_or("Google returned no primary calendar ID")?;
                    for alias in ids.iter_mut().filter(|id| *id == "primary") {
                        *alias = id.to_owned();
                    }
                }
                ids.sort();
                ids.dedup();
                let items: Vec<_> = ids.iter().map(|id| json!({"id":id})).collect();
                let req = Request::mutation(
                    "POST",
                    "/freeBusy",
                    Some(json!({
                        "timeMin": wire_time(p.range.from),
                        "timeMax": wire_time(p.range.to),
                        "items": items,
                    })),
                    None,
                );
                let result = self.call(rpc, req).await?;
                availability(&result, &ids, p.range, p.min_minutes)
            }
            GoogleRequest::Create(p) => {
                let path = self.events_path(p.calendar_id.as_deref())?;
                let body = p.fields.into_body(true)?;
                self.call(rpc, Request::mutation("POST", &path, Some(body), None))
                    .await
            }
            GoogleRequest::Update(p) => {
                let path = self.event_path(p.target.calendar_id.as_deref(), &p.target.event_id)?;
                let body = p.fields.into_body(false)?;
                self.call(
                    rpc,
                    Request::mutation("PATCH", &path, Some(body), Some(p.etag)),
                )
                .await
            }
            GoogleRequest::Delete(p) => {
                let path = self.event_path(p.target.calendar_id.as_deref(), &p.target.event_id)?;
                self.call(rpc, Request::mutation("DELETE", &path, None, Some(p.etag)))
                    .await?;
                Ok(json!({"deleted": true}))
            }
        }
    }

    fn events_path(&self, calendar: Option<&str>) -> Result<String, String> {
        let id = request::id(calendar.unwrap_or(&self.default_calendar))?;
        Ok(format!("/calendars/{}/events", encode(id)))
    }

    fn event_path(&self, calendar: Option<&str>, event: &str) -> Result<String, String> {
        Ok(format!(
            "{}/{}",
            self.events_path(calendar)?,
            encode(request::id(event)?)
        ))
    }

    async fn access_token(&self, rpc: &Rpc) -> Result<String, String> {
        let mut cache = self.token.lock().await;
        if let Some(token) = cache.as_ref().filter(|t| t.expires_at > Instant::now()) {
            return Ok(token.value.clone());
        }
        let secret = rpc
            .call("secret_get", json!({"name": CREDENTIALS}), 3_000)
            .await
            .ok();
        let raw = secret.as_ref().filter(|v| v["found"] == true)
            .and_then(|v| v["value"].as_str()).map(str::to_owned)
            .or_else(|| std::env::var(CREDENTIALS).ok())
            .ok_or("Google Calendar account is not connected. Provision calendar's OAuth credentials first.")?;
        let credentials: Credentials = serde_json::from_str(&raw)
            .map_err(|_| "Invalid Google Calendar credentials; expected client_id, client_secret and refresh_token".to_owned())?;
        let body = form(&[
            ("grant_type", "refresh_token"),
            ("client_id", &credentials.client_id),
            ("client_secret", &credentials.client_secret),
            ("refresh_token", &credentials.refresh_token),
        ]);
        let reply = http(
            rpc,
            json!({
                "method": "POST", "url":TOKEN_URL,
                "headers":{"Content-Type":"application/x-www-form-urlencoded"},
                "body":body,
            }),
        )
        .await?;
        let value = decode(reply, "Google OAuth refresh")?;
        let token: TokenResponse = serde_json::from_value(value)
            .map_err(|_| "Google returned an invalid OAuth token response".to_owned())?;
        if token.access_token.is_empty() || token.expires_in == 0 {
            return Err("Google returned an invalid OAuth token response".into());
        }
        let ttl = token.expires_in.min(86_400).saturating_sub(30);
        *cache = Some(AccessToken {
            value: token.access_token.clone(),
            expires_at: Instant::now() + Duration::from_secs(ttl),
        });
        Ok(token.access_token)
    }

    async fn call(&self, rpc: &Rpc, req: Request) -> Result<Value, String> {
        let mut token = self.access_token(rpc).await?;
        let mut reply = self.send(rpc, &req, &token).await?;
        if reply["status"] == 401 {
            let mut cache = self.token.lock().await;
            if cache.as_ref().is_some_and(|entry| entry.value == token) {
                *cache = None;
            }
            drop(cache);
            token = self.access_token(rpc).await?;
            reply = self.send(rpc, &req, &token).await?;
        }
        decode(reply, "Google Calendar")
    }

    async fn send(&self, rpc: &Rpc, req: &Request, token: &str) -> Result<Value, String> {
        let mut params = json!({
            "method": req.method, "url": req.url,
            "headers": {"Authorization": format!("Bearer {token}")},
        });
        if let Some(body) = &req.body {
            params["headers"]["Content-Type"] = json!("application/json");
            params["body"] = json!(body.to_string());
        }
        if let Some(etag) = &req.etag {
            params["headers"]["If-Match"] = json!(etag);
        }
        http(rpc, params).await
    }
}

const EVENT_FIELDS: &str = "id,etag,summary,description,location,status,start,end,recurrence,recurringEventId,originalStartTime,htmlLink,transparency";

async fn http(rpc: &Rpc, mut params: Value) -> Result<Value, String> {
    params["timeout_ms"] = json!(HTTP_TIMEOUT_MS);
    params["max_retries"] = json!(0);
    params["follow_redirects"] = json!(false);
    rpc.call("http_request", params, HTTP_TIMEOUT_MS + 1_000)
        .await
        .map_err(|_| "Google Calendar transport error. Check the network plugin and its Google host allowlist.".into())
}

fn decode(reply: Value, operation: &str) -> Result<Value, String> {
    let status = reply["status"].as_u64().unwrap_or(0);
    match status {
        204 => Ok(Value::Null),
        200..=299 => serde_json::from_str(reply["body"].as_str().unwrap_or_default())
            .map_err(|_| format!("{operation} returned invalid JSON")),
        412 => Err(
            "Google event changed since it was read. Fetch it again and review the change.".into(),
        ),
        401 | 403 => Err(format!(
            "{operation} denied (HTTP {status}); reconnect or check Google access and scopes"
        )),
        404 => Err(format!(
            "{operation}: calendar or event not found (HTTP 404)"
        )),
        429 => Err(format!("{operation}: Google rate limit reached (HTTP 429)")),
        _ => Err(format!("{operation} failed (HTTP {status})")),
    }
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn page(result: Value, key: &str) -> Result<Value, String> {
    let items = match result.get("items") {
        Some(Value::Array(items)) => items.clone(),
        None if result.is_object() => Vec::new(),
        _ => return Err("Invalid Google Calendar list response".into()),
    };
    Ok(json!({(key): items, "next_page_token": result["nextPageToken"]}))
}

fn wire_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn availability(
    result: &Value,
    ids: &[String],
    range: TimeRange,
    min_minutes: u32,
) -> Result<Value, String> {
    let mut busy = Vec::new();
    for id in ids {
        let calendar = &result["calendars"][id];
        if calendar["errors"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty())
        {
            return Err(format!(
                "Google could not determine availability for calendar {id}"
            ));
        }
        let intervals = calendar["busy"]
            .as_array()
            .ok_or("Incomplete Google availability response")?;
        for interval in intervals {
            let from = request::time(interval["start"].as_str().unwrap_or_default())?;
            let to = request::time(interval["end"].as_str().unwrap_or_default())?;
            if from >= to {
                return Err("Invalid busy interval returned by Google".into());
            }
            let clipped = (from.max(range.from), to.min(range.to));
            if clipped.0 < clipped.1 {
                busy.push(clipped);
            }
        }
    }

    busy.sort_unstable();
    let mut cursor = range.from;
    let mut free = Vec::new();
    let minimum = chrono::TimeDelta::minutes(i64::from(min_minutes));
    for (start, end) in busy.into_iter().chain([(range.to, range.to)]) {
        if start > cursor && start - cursor >= minimum {
            free.push(json!({"start":wire_time(cursor), "end":wire_time(start)}));
        }
        cursor = cursor.max(end);
    }
    Ok(json!({"calendars": ids, "free": free}))
}
