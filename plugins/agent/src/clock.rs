//! Time for the model in words. Plugins keep it as unix milliseconds in UTC;
//! a model that is not told the date or the time zone reads them out hours off.

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use serde_json::{Map, Value};

/// 2001-09 to 2100: a moment, not a duration.
const MOMENT: std::ops::Range<i64> = 1_000_000_000_000..4_102_444_800_000;
const SHAPE: &str = "%Y-%m-%d %H:%M";
const DAY: &str = "%Y-%m-%d";

/// The line that ends the question. It changes every minute, so never put it
/// before anything a provider could cache.
pub fn now_line() -> String {
    now_line_at(Local::now())
}

fn now_line_at<Tz: TimeZone>(now: DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    format!(
        "[NOW] {}, UTC{}. Times you name to the user are local: in tool results they are the \
         fields ending in _local and _at. Where a tool takes a moment as *_ms, give local time as \
         the string \"YYYY-MM-DD HH:MM\"; it is converted for you.",
        now.format("%A %Y-%m-%d %H:%M"),
        now.format("%:z"),
    )
}

/// A tool result as the model gets it: next to every `start_ms` its
/// `start_local`. A stamp like `created_at_ms` is only ever read, so
/// `created_at` takes its place.
pub fn with_local(v: &Value) -> Value {
    with_zone(v, &Local)
}

fn with_zone<Tz: TimeZone>(v: &Value, zone: &Tz) -> Value
where
    Tz::Offset: std::fmt::Display,
{
    match v {
        Value::Array(a) => a.iter().map(|x| with_zone(x, zone)).collect(),
        Value::Object(o) => {
            let whole_days = o.get("all_day") == Some(&Value::Bool(true));
            let mut out = Map::new();
            for (k, x) in o {
                let words = k.strip_suffix("_ms").and_then(|stem| {
                    let ms = x.as_i64().filter(|ms| MOMENT.contains(ms))?;
                    let stamp = stem.ends_with("_at");
                    let text = if whole_days && !stamp {
                        // a date has no zone; it is kept as midnight UTC
                        DateTime::from_timestamp_millis(ms)?.format("%Y-%m-%d %a")
                    } else {
                        return Some((
                            stem,
                            stamp,
                            zone.timestamp_millis_opt(ms)
                                .single()?
                                .format("%Y-%m-%d %H:%M %a")
                                .to_string(),
                        ));
                    };
                    Some((stem, stamp, text.to_string()))
                });
                match words {
                    Some((stem, true, text)) if !o.contains_key(stem) => {
                        out.insert(stem.to_string(), text.into());
                    }
                    Some((stem, _, text)) => {
                        out.insert(k.clone(), x.clone());
                        let name = format!("{stem}_local");
                        if !o.contains_key(&name) {
                            out.insert(name, text.into());
                        }
                    }
                    None => {
                        out.insert(k.clone(), with_zone(x, zone));
                    }
                }
            }
            Value::Object(out)
        }
        _ => v.clone(),
    }
}

/// The other way: `"start_ms": "2027-01-02 15:00"` becomes milliseconds.
/// Anything that is not such a time stays for the tool to judge.
pub fn to_ms(params: &Value) -> Value {
    to_ms_in(params, &Local)
}

fn to_ms_in<Tz: TimeZone>(v: &Value, zone: &Tz) -> Value {
    match v {
        Value::Array(a) => a.iter().map(|x| to_ms_in(x, zone)).collect(),
        Value::Object(o) => {
            let whole_days = o.get("all_day") == Some(&Value::Bool(true));
            o.iter()
                .map(|(k, x)| {
                    let ms = x
                        .as_str()
                        .filter(|_| k.ends_with("_ms"))
                        .and_then(|s| parse(s.trim(), whole_days, zone));
                    (
                        k.clone(),
                        ms.map_or_else(|| to_ms_in(x, zone), |ms| ms.into()),
                    )
                })
                .collect::<Map<_, _>>()
                .into()
        }
        _ => v.clone(),
    }
}

fn parse<Tz: TimeZone>(s: &str, whole_days: bool, zone: &Tz) -> Option<i64> {
    // with its own offset it needs no zone
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.timestamp_millis());
    }
    let s = s.replacen('T', " ", 1);
    let day = || {
        NaiveDate::parse_from_str(&s, DAY)
            .ok()
            .map(|d| d.and_time(NaiveTime::MIN))
    };
    let t = NaiveDateTime::parse_from_str(&s, SHAPE)
        .or_else(|_| NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S"))
        .ok()
        .or_else(day)?;
    if whole_days {
        return Some(
            t.date()
                .and_time(NaiveTime::MIN)
                .and_utc()
                .timestamp_millis(),
        );
    }
    // an hour that comes twice in autumn: the first; one that does not exist
    // in spring: nothing, the tool will say what it got
    Some(zone.from_local_datetime(&t).earliest()?.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;
    use serde_json::json;

    fn tashkent() -> FixedOffset {
        FixedOffset::east_opt(5 * 3600).unwrap()
    }

    // 2027-01-01 20:30 UTC, already the 2nd in Tashkent
    const LATE: i64 = 1_798_835_400_000;

    #[test]
    fn an_event_near_midnight_is_on_its_local_day() {
        let got = with_zone(
            &json!({"events": [{"title": "Поезд", "start_ms": LATE, "remind_before_ms": 600_000}]}),
            &tashkent(),
        );
        assert_eq!(
            got,
            json!({"events": [{"title": "Поезд", "start_ms": LATE,
                "start_local": "2027-01-02 01:30 Sat", "remind_before_ms": 600_000}]})
        );
    }

    #[test]
    fn a_stamp_is_replaced_and_nothing_is_overwritten() {
        let got = with_zone(
            &json!({"created_at_ms": LATE, "due_ms": LATE, "due_local": "mine", "done_at_ms": null}),
            &tashkent(),
        );
        assert_eq!(
            got,
            json!({"created_at": "2027-01-02 01:30 Sat", "due_ms": LATE, "due_local": "mine",
                "done_at_ms": null})
        );
        let both = json!({"fired_at": "x", "fired_at_ms": LATE});
        assert_eq!(with_zone(&both, &tashkent())["fired_at_ms"], LATE);
    }

    #[test]
    fn a_whole_day_keeps_its_date_in_every_zone() {
        let day = 1_798_848_000_000i64; // 2027-01-02 00:00 UTC
        let west = FixedOffset::west_opt(8 * 3600).unwrap();
        let got = with_zone(&json!({"all_day": true, "start_ms": day}), &west);
        assert_eq!(got["start_local"], "2027-01-02 Sat");
        let back = to_ms_in(&json!({"all_day": true, "start_ms": "2027-01-02"}), &west);
        assert_eq!(back["start_ms"], day);
    }

    #[test]
    fn local_time_from_the_model_becomes_ms() {
        for s in [
            "2027-01-02 01:30",
            "2027-01-02T01:30",
            "2027-01-02T01:30:00",
            "2027-01-01T20:30:00Z",
            "2027-01-02T01:30:00+05:00",
        ] {
            let got = to_ms_in(&json!({"title": s, "start_ms": s}), &tashkent());
            assert_eq!(got, json!({"title": s, "start_ms": LATE}), "{s}");
        }
        for odd in [json!("tomorrow"), json!("600000"), json!(LATE), json!(null)] {
            let p = json!({"start_ms": odd});
            assert_eq!(to_ms_in(&p, &tashkent()), p);
        }
    }

    #[test]
    fn the_line_names_the_day_and_the_zone() {
        let now = tashkent().timestamp_millis_opt(LATE).unwrap();
        let line = now_line_at(now);
        assert!(
            line.starts_with("[NOW] Saturday 2027-01-02 01:30, UTC+05:00."),
            "{line}"
        );
    }
}
