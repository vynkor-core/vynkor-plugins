use crate::request::{Every, Repeat};
use chrono::{Datelike, Days, Local, Months, TimeDelta, TimeZone};
use chrono_tz::Tz;

const RANGE: &str = "ERR_TASKS_DATE: choose a deadline within the supported calendar range";

pub fn next(rule: Repeat, anchor: i64, after: i64) -> Result<i64, String> {
    match std::env::var("TASKS_PLUGIN_TIMEZONE") {
        Ok(name) => {
            let zone = name.parse::<Tz>().map_err(|_| {
                "ERR_TASKS_TIMEZONE: set TASKS_PLUGIN_TIMEZONE to an IANA name such as Europe/Berlin"
            })?;
            in_zone(zone, rule, anchor, after)
        }
        Err(_) => in_zone(Local, rule, anchor, after),
    }
}

fn in_zone<Z: TimeZone>(zone: Z, rule: Repeat, anchor: i64, after: i64) -> Result<i64, String> {
    let local = |ms| {
        let dt = chrono::DateTime::from_timestamp_millis(ms).ok_or(RANGE)?;
        if !(-260000..=260000).contains(&dt.year()) {
            return Err(RANGE);
        }
        Ok(dt.with_timezone(&zone).naive_local())
    };
    let start = local(anchor)?;
    let end = local(after)?;
    // Jump close to the target, then check the exact local time. Always
    // count from the original date so short months never change the anchor.
    let months = matches!(rule.every, Every::Month | Every::Year);
    let step = u32::from(rule.interval)
        * match rule.every {
            Every::Week => 7,
            Every::Year => 12,
            _ => 1,
        };
    let distance = if months {
        (end.year() - start.year()) * 12 + end.month() as i32 - start.month() as i32
    } else {
        (end.date() - start.date()).num_days() as i32
    };
    let mut count = (distance.max(0) as u32)
        .checked_div(step)
        .ok_or(RANGE)?
        .max(1);
    loop {
        let n = count.checked_mul(step).ok_or(RANGE)?;
        let mut date = if months {
            start.checked_add_months(Months::new(n))
        } else {
            start.checked_add_days(Days::new(n.into()))
        }
        .ok_or(RANGE)?;
        // First instant in a fold, first valid minute in a spring gap.
        for _ in 0..=1440 {
            if let Some(dt) = zone.from_local_datetime(&date).earliest() {
                if dt.timestamp_millis() > after {
                    return Ok(dt.timestamp_millis());
                }
                break;
            }
            date = date
                .checked_add_signed(TimeDelta::minutes(1))
                .ok_or(RANGE)?;
        }
        count += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;
    fn ms(s: &str) -> i64 {
        DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis()
    }
    #[test]
    fn calendar_anchor_and_missed_occurrences() {
        let jan = ms("2025-01-31T12:34:56.789Z");
        let rule = Repeat {
            every: Every::Month,
            interval: 1,
        };
        let feb = in_zone(Tz::UTC, rule, jan, jan).unwrap();
        assert_eq!(feb, ms("2025-02-28T12:34:56.789Z"));
        assert_eq!(
            in_zone(Tz::UTC, rule, jan, feb).unwrap(),
            ms("2025-03-31T12:34:56.789Z")
        );
        let leap = ms("2024-02-29T10:00:00Z");
        assert_eq!(
            in_zone(
                Tz::UTC,
                Repeat {
                    every: Every::Year,
                    interval: 1
                },
                leap,
                ms("2027-03-01T00:00:00Z")
            )
            .unwrap(),
            ms("2028-02-29T10:00:00Z")
        );
        assert_eq!(
            in_zone(
                Tz::UTC,
                Repeat {
                    every: Every::Week,
                    interval: 2
                },
                0,
                28 * 86400000
            )
            .unwrap(),
            42 * 86400000
        );
        assert!(in_zone(Tz::UTC, rule, i64::MAX, i64::MAX).is_err());
    }
    #[test]
    fn dst_gap_and_fold() {
        let zone = chrono_tz::America::New_York;
        let rule = Repeat {
            every: Every::Day,
            interval: 1,
        };
        let start = ms("2025-03-08T02:30:00-05:00");
        let gap = in_zone(zone, rule, start, start).unwrap();
        assert_eq!(gap, ms("2025-03-09T03:00:00-04:00"));
        assert_eq!(
            in_zone(zone, rule, start, gap).unwrap(),
            ms("2025-03-10T02:30:00-04:00")
        );
        let fall = ms("2025-11-01T01:30:00-04:00");
        let fold = in_zone(zone, rule, fall, fall).unwrap();
        assert_eq!(fold, ms("2025-11-02T01:30:00-04:00"));
        assert_eq!(
            in_zone(zone, rule, fall, fold).unwrap(),
            ms("2025-11-03T01:30:00-05:00")
        );
    }
}
