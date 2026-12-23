use chrono::{DateTime, NaiveDate, Utc};
use serde::{de::DeserializeOwned, Deserialize, Deserializer};
use serde_json::{json, Map, Value};

pub(super) enum GoogleRequest {
    Calendars(Page),
    Events(Events),
    Get(Target),
    FreeBusy(FreeBusy),
    Create(Create),
    Update(Update),
    Delete(Delete),
}

impl GoogleRequest {
    pub fn parse(action: &str, raw: &[u8]) -> Result<Self, String> {
        let raw = if raw.is_empty() { b"{}" } else { raw };
        match action {
            "google_calendar_list" => parse(raw).map(Self::Calendars),
            "google_event_list" => {
                let p: Events = parse(raw)?;
                p.range.validate(366)?;
                if let Some(query) = &p.query {
                    text(query, 512)?;
                }
                Ok(Self::Events(p))
            }
            "google_event_get" => parse(raw).map(Self::Get),
            "google_calendar_free_busy" => {
                let p: FreeBusy = parse(raw)?;
                p.range.validate(31)?;
                if !(1..=44_640).contains(&p.min_minutes) {
                    return Err("min_minutes must be between 1 and 44640".into());
                }
                if let Some(ids) = &p.calendar_ids {
                    if !(1..=10).contains(&ids.len()) {
                        return Err("Provide 1 to 10 calendar IDs".into());
                    }
                    for calendar in ids {
                        id(calendar)?;
                    }
                }
                Ok(Self::FreeBusy(p))
            }
            "google_event_create" => parse(raw).map(Self::Create),
            "google_event_update" => {
                let p: Update = parse(raw)?;
                validate_etag(&p.etag)?;
                Ok(Self::Update(p))
            }
            "google_event_delete" => {
                let p: Delete = parse(raw)?;
                validate_etag(&p.etag)?;
                Ok(Self::Delete(p))
            }
            _ => Err("Unknown Google Calendar action".into()),
        }
    }

    pub fn is_write(&self) -> bool {
        matches!(self, Self::Create(_) | Self::Update(_) | Self::Delete(_))
    }
}

fn parse<T: DeserializeOwned>(raw: &[u8]) -> Result<T, String> {
    serde_json::from_slice(raw).map_err(|e| format!("Invalid Google Calendar parameters: {e}"))
}

pub fn id(value: &str) -> Result<&str, String> {
    if value.trim().is_empty() || value == "." || value == ".." {
        return Err("Calendar and event IDs must be non-empty path segments".into());
    }
    text(value, 512)?;
    Ok(value)
}

fn text(value: &str, max: usize) -> Result<(), String> {
    if value.len() > max
        || value
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(format!("Invalid text or length exceeds {max} bytes"));
    }
    Ok(())
}

fn validate_etag(etag: &str) -> Result<(), String> {
    let opaque = etag.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
    if etag.len() > 512
        || !opaque.is_some_and(|s| {
            !s.is_empty() && s.bytes().all(|b| b == b'!' || (b'#'..=b'~').contains(&b))
        })
    {
        return Err("Use the quoted ETag returned by google_event_get or google_event_list".into());
    }
    Ok(())
}

pub fn encode(value: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            write!(&mut encoded, "%{byte:02X}").expect("formatting into a String");
        }
    }
    encoded
}

pub fn time(value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| "Expected an RFC3339 timestamp with a UTC offset".into())
}

fn deserialize_time<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
    let raw = String::deserialize(d)?;
    time(&raw).map_err(serde::de::Error::custom)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TimeRange {
    #[serde(deserialize_with = "deserialize_time")]
    pub from: DateTime<Utc>,
    #[serde(deserialize_with = "deserialize_time")]
    pub to: DateTime<Utc>,
}

impl TimeRange {
    fn validate(&self, max_days: i64) -> Result<(), String> {
        if self.from >= self.to || self.to - self.from > chrono::TimeDelta::days(max_days) {
            return Err(format!(
                "range must be positive and at most {max_days} days"
            ));
        }
        Ok(())
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    pub limit: Option<u32>,
    pub page_token: Option<String>,
}

impl Page {
    pub fn size(&self) -> Result<u32, String> {
        if let Some(token) = &self.page_token {
            text(token, 4096)?;
        }
        match self.limit.unwrap_or(25) {
            size @ 1..=100 => Ok(size),
            _ => Err("limit must be between 1 and 100".into()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Events {
    pub calendar_id: Option<String>,
    pub range: TimeRange,
    pub query: Option<String>,
    #[serde(default)]
    pub page: Page,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    pub calendar_id: Option<String>,
    pub event_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FreeBusy {
    pub range: TimeRange,
    pub calendar_ids: Option<Vec<String>>,
    #[serde(default = "min_minutes")]
    pub min_minutes: u32,
}

fn min_minutes() -> u32 {
    30
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Create {
    pub calendar_id: Option<String>,
    pub fields: EventFields,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    pub target: Target,
    pub etag: String,
    pub fields: EventFields,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Delete {
    pub target: Target,
    pub etag: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EventFields {
    title: Option<String>,
    description: Option<String>,
    location: Option<String>,
    start: Option<String>,
    end: Option<String>,
    time_zone: Option<String>,
    recurrence: Option<Vec<String>>,
}

impl EventFields {
    pub fn into_body(self, creating: bool) -> Result<Value, String> {
        let mut body = Map::new();
        if creating && self.title.as_deref().is_none_or(|s| s.trim().is_empty()) {
            return Err("An event title is required".into());
        }
        for (key, value, max) in [
            ("summary", self.title, 1024),
            ("description", self.description, 8192),
            ("location", self.location, 1024),
        ] {
            if let Some(value) = value {
                text(&value, max)?;
                body.insert(key.into(), json!(value));
            }
        }
        match (self.start, self.end) {
            (Some(start), Some(end)) => {
                let (start, end) = event_times(&start, &end, self.time_zone.as_deref())?;
                body.insert("start".into(), start);
                body.insert("end".into(), end);
            }
            (None, None) if !creating && self.time_zone.is_none() => {}
            _ => {
                return Err("Provide both start and end when scheduling or moving an event".into())
            }
        }
        if let Some(rules) = self.recurrence {
            if rules.len() > 16 {
                return Err("At most 16 recurrence rules are supported".into());
            }
            for rule in &rules {
                if rule.len() > 1024 || rule.chars().any(char::is_control) {
                    return Err("Invalid recurrence rule".into());
                }
            }
            body.insert("recurrence".into(), json!(rules));
        }
        if body.is_empty() {
            return Err("Provide at least one event field to update".into());
        }
        Ok(Value::Object(body))
    }
}

fn event_times(start: &str, end: &str, zone: Option<&str>) -> Result<(Value, Value), String> {
    if start.len() == 10 && end.len() == 10 {
        let parse = |v| {
            NaiveDate::parse_from_str(v, "%Y-%m-%d")
                .map_err(|_| "Invalid all-day date; use YYYY-MM-DD".to_owned())
        };
        if zone.is_some() || parse(start)? >= parse(end)? {
            return Err(
                "All-day events use an exclusive end date after the start date and no time_zone"
                    .into(),
            );
        }
        return Ok((json!({"date":start}), json!({"date":end})));
    }
    if time(start)? >= time(end)? {
        return Err("Event end must be after start".into());
    }
    let instant = |value| match zone {
        Some(zone) => json!({"dateTime":value, "timeZone":zone}),
        None => json!({"dateTime":value}),
    };
    if let Some(zone) = zone {
        text(zone, 128)?;
    }
    Ok((instant(start), instant(end)))
}
