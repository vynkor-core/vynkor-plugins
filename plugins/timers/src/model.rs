use chrono::{Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Weekday};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub type Result<T> = std::result::Result<T, String>;
const INPUT: &str = "ERR_TIMERS_INPUT: check required fields and types for this action";
const TIME: &str =
    "ERR_TIMERS_TIME: use HH:MM and a future YYYY-MM-DD or nonempty unique days mon..sun";

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    TimerSet {
        seconds: u32,
        label: Option<String>,
    },
    AlarmSet {
        time: String,
        days: Option<Vec<String>>,
        date: Option<String>,
        label: Option<String>,
    },
    TimerCancel {
        id: Option<u64>,
        all: Option<bool>,
    },
    TimerSnooze {
        id: Option<u64>,
        minutes: Option<u32>,
    },
    TimerStop {
        id: Option<u64>,
    },
    TimerList {},
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Weekly {
    time: String,
    days: Vec<String>,
}

fn local(tz: Tz, ms: i64) -> Result<chrono::DateTime<Tz>> {
    tz.timestamp_millis_opt(ms).single().ok_or(TIME.into())
}

fn next(tz: Tz, now: i64, time: &str, days: &[String], date: Option<&str>) -> Result<i64> {
    let clock = NaiveTime::parse_from_str(time, "%H:%M").map_err(|_| TIME)?;
    if clock.format("%H:%M").to_string() != time {
        return Err(TIME.into());
    }
    let mut weekdays = Vec::new();
    for d in days {
        let day = d.parse::<Weekday>().map_err(|_| TIME)?;
        if day.to_string().to_lowercase() != *d || weekdays.contains(&day) {
            return Err(TIME.into());
        }
        weekdays.push(day);
    }
    let start = if let Some(s) = date {
        let d = NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| TIME)?;
        if s.len() != 10 || d.to_string() != s {
            return Err(TIME.into());
        }
        d
    } else {
        local(tz, now)?.date_naive()
    };
    for offset in 0..=if date.is_some() { 0 } else { 7 } {
        let day = start
            .checked_add_signed(Duration::days(offset))
            .ok_or(TIME)?;
        if !weekdays.is_empty() && !weekdays.contains(&day.weekday()) {
            continue;
        }
        // Resolve the fold before comparing with now, so the second copy never fires.
        let mut wall = day.and_time(clock);
        for _ in 0..=1440 {
            if let Some(at) = tz.from_local_datetime(&wall).earliest() {
                if at.timestamp_millis() > now {
                    return Ok(at.timestamp_millis());
                }
                break;
            }
            wall = wall.checked_add_signed(Duration::minutes(1)).ok_or(TIME)?;
        }
    }
    Err(TIME.into())
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Item {
    id: u64,
    kind: String,
    label: String,
    at: i64,
    weekly: Option<Weekly>,
    until: Option<i64>,
}
impl Item {
    fn view(&self, tz: Tz, now: i64) -> Result<Value> {
        let left_ms = self.at.saturating_sub(now).max(0) as u64;
        Ok(json!({
            "id": self.id, "kind": self.kind, "label": self.label,
            "fires_at_ms": self.at, "remaining_seconds": left_ms.div_ceil(1000),
            "local_time": local(tz,self.at)?.to_rfc3339(), "ringing": self.until.is_some()
        }))
    }

    fn advance(&mut self, tz: Tz, now: i64) -> Result<bool> {
        self.until = None;
        if let Some(w) = &self.weekly {
            self.at = next(tz, now, &w.time, &w.days, None)?;
            return Ok(true);
        }
        Ok(false)
    }
}

#[derive(Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct State {
    last_id: u64,
    items: Vec<Item>,
}

impl State {
    fn add(
        &mut self,
        kind: &str,
        label: Option<String>,
        at: i64,
        weekly: Option<Weekly>,
        tz: Tz,
        now: i64,
    ) -> Result<Value> {
        let label = label.unwrap_or_default();
        if label.len() > 512 || label.contains('\0') {
            return Err("ERR_TIMERS_LABEL: use up to 512 bytes without NUL".into());
        }
        self.last_id = self.last_id.checked_add(1).ok_or(INPUT)?;
        let item = Item {
            id: self.last_id,
            kind: kind.into(),
            label,
            at,
            weekly,
            until: None,
        };
        let view = item.view(tz, now)?;
        self.items.push(item);
        Ok(view)
    }
    pub fn apply(&mut self, action: &str, p: Value, tz: Tz, now: i64) -> Result<Value> {
        if !p.is_object()
            || p.as_object()
                .is_some_and(|m| m.values().any(Value::is_null))
        {
            return Err(INPUT.into());
        }
        let req: Request = serde_json::from_value(json!({(action):p})).map_err(|_| INPUT)?;
        match req {
            Request::TimerList {} => {
                let mut items = self.items.iter().collect::<Vec<_>>();
                items.sort_by_key(|i| i.at);
                let timers = items
                    .into_iter()
                    .map(|i| i.view(tz, now))
                    .collect::<Result<Vec<_>>>()?;
                Ok(json!({"timers": timers}))
            }
            Request::TimerSet { seconds, label } => {
                if !(1..=604800).contains(&seconds) {
                    return Err("ERR_TIMERS_SECONDS: choose 1..604800 seconds".into());
                }
                self.add(
                    "timer",
                    label,
                    now + i64::from(seconds) * 1000,
                    None,
                    tz,
                    now,
                )
            }
            Request::AlarmSet {
                time,
                days,
                date,
                label,
            } => {
                if days
                    .as_ref()
                    .is_some_and(|d| d.is_empty() || date.is_some())
                {
                    return Err(TIME.into());
                }
                let at = next(
                    tz,
                    now,
                    &time,
                    days.as_deref().unwrap_or_default(),
                    date.as_deref(),
                )?;
                self.add(
                    "alarm",
                    label,
                    at,
                    days.map(|days| Weekly { time, days }),
                    tz,
                    now,
                )
            }
            Request::TimerCancel { id, all } => {
                if !matches!((id, all), (Some(1..), None) | (None, Some(true))) {
                    return Err("ERR_TIMERS_CANCEL: provide a positive id or all:true".into());
                }
                let before = self.items.len();
                self.items.retain(|i| id.is_some() && Some(i.id) != id);
                Ok(json!({"cancelled":before-self.items.len()}))
            }
            Request::TimerStop { id } | Request::TimerSnooze { id, .. } => {
                let mut matches = self.items.iter().enumerate().filter(|(_, i)| {
                    i.until.is_some_and(|u| u > now) && id.is_none_or(|n| i.id == n)
                });
                let (index, item) = matches
                    .next()
                    .ok_or("ERR_TIMERS_NOT_RINGING: use timer_list to find a ringing id")?;
                if matches.next().is_some() {
                    return Err("ERR_TIMERS_AMBIGUOUS: specify a ringing id from timer_list".into());
                }
                let id = item.id;
                let item = &mut self.items[index];
                if let Request::TimerSnooze { minutes, .. } = req {
                    let minutes = minutes.unwrap_or(9);
                    if !(1..=120).contains(&minutes) {
                        return Err("ERR_TIMERS_MINUTES: choose 1..120 minutes".into());
                    }
                    item.at = now + i64::from(minutes) * 60000;
                    item.until = None;
                    item.view(tz, now)
                } else {
                    if !item.advance(tz, now)? {
                        self.items.remove(index);
                    }
                    Ok(json!({"stopped":id}))
                }
            }
        }
    }

    pub fn due(&mut self, tz: Tz, now: i64, ring_ms: i64) -> Result<Vec<Value>> {
        let mut events = vec![];
        let mut keep = Vec::new();
        for mut item in self.items.drain(..) {
            if let Some(end) = item.until {
                if end <= now && !item.advance(tz, now)? {
                    continue;
                }
            } else if item.at <= now {
                // Up to five minutes late still rings. Later than that is reported once.
                let missed = now.saturating_sub(item.at) > 300000;
                if !missed {
                    item.until = Some(now + ring_ms)
                }
                let mut event = item.view(tz, now)?;
                event["missed"] = json!(missed);
                events.push(event);
                if missed && !item.advance(tz, now)? {
                    continue;
                }
            }
            keep.push(item);
        }
        self.items = keep;
        Ok(events)
    }
    pub fn deadline(&self) -> Option<i64> {
        self.items.iter().map(|i| i.until.unwrap_or(i.at)).min()
    }
    pub fn ringing(&self) -> bool {
        self.items.iter().any(|i| i.until.is_some())
    }
}
