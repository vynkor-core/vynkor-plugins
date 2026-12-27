//! Recurrence math for stored events (`EventDoc::rrule`), over the `rrule`
//! crate. Pure functions: no IPC, no clock.
//!
//! Occurrences are always computed inside a window. Taking the first N
//! occurrences from DTSTART and filtering afterwards loses every event that
//! started long ago (a daily event created 60 days back has no occurrence
//! among its first 50 that is still upcoming).

use std::str::FromStr;

use chrono::TimeZone;
use rrule::RRuleSet;

/// Upper bound on occurrences returned for one window.
pub const MAX_OCCURRENCES: u16 = 500;
/// Occurrences stepped through from DTSTART before giving up: a century of
/// daily events, or a few weeks of a minutely rule.
const MAX_STEPS: usize = 50_000;

/// UTC milliseconds of a wall-clock time in `zone`. The first of the two in the
/// autumn hour that repeats, an hour later in the spring one that is skipped.
pub fn wall_to_ms(wall_ms: i64, zone: chrono_tz::Tz) -> Option<i64> {
    let naive = chrono::DateTime::from_timestamp_millis(wall_ms)?.naive_utc();
    let at = |n: chrono::NaiveDateTime| zone.from_local_datetime(&n).earliest();
    at(naive)
        .or_else(|| at(naive + chrono::Duration::hours(1)))
        .map(|t| t.timestamp_millis())
}

/// The wall-clock time in `zone`, as if it were UTC.
pub fn ms_to_wall(ms: i64, zone: chrono_tz::Tz) -> Option<i64> {
    let utc = chrono::DateTime::from_timestamp_millis(ms)?;
    Some(
        utc.with_timezone(&zone)
            .naive_local()
            .and_utc()
            .timestamp_millis(),
    )
}

/// With a zone the series keeps its wall-clock time there: "Monday at 9"
/// stays so through clock changes and on whichever day it is in UTC.
fn set_for(start_ms: i64, rrule: &str, zone: Option<&str>) -> Option<RRuleSet> {
    let zoned = zone.and_then(|z| Some((z, ms_to_wall(start_ms, z.parse().ok()?)?)));
    let format = |ms: i64, f: &str| {
        let at = chrono::Utc.timestamp_millis_opt(ms).single()?;
        Some(at.format(f).to_string())
    };
    let dtstart = match zoned {
        Some((z, wall)) => format!(";TZID={z}:{}", format(wall, "%Y%m%dT%H%M%S")?),
        None => format!(":{}", format(start_ms, "%Y%m%dT%H%M%SZ")?),
    };
    RRuleSet::from_str(&format!("DTSTART{dtstart}\nRRULE:{rrule}")).ok()
}

/// Occurrence starts in `[from_ms, to_ms]`, ascending, at most `limit`.
fn between(set: &RRuleSet, from_ms: i64, to_ms: i64, limit: usize) -> Vec<i64> {
    let mut out = Vec::new();
    for dt in set.into_iter().take(MAX_STEPS) {
        let ms = dt.timestamp_millis();
        if ms > to_ms {
            break;
        }
        if ms >= from_ms {
            out.push(ms);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Occurrence start times within `[from_ms, to_ms]` (inclusive), ascending,
/// at most `limit`. An invalid rule or window yields nothing.
pub fn occurrences(
    start_ms: i64,
    rrule: &str,
    zone: Option<&str>,
    from_ms: i64,
    to_ms: i64,
    limit: u16,
) -> Vec<i64> {
    if to_ms < from_ms || limit == 0 {
        return Vec::new();
    }
    match set_for(start_ms, rrule, zone) {
        Some(set) => between(&set, from_ms, to_ms, usize::from(limit)),
        None => Vec::new(),
    }
}

/// The latest occurrence whose reminder (`occurrence - lead_ms`) is due at
/// `now_ms` and that comes after `after_occ` (exclusive). Older due
/// occurrences collapse into this one: after downtime a recurring event
/// reminds once, for its most recent occurrence.
pub fn latest_due_occurrence(
    start_ms: i64,
    rrule: &str,
    zone: Option<&str>,
    exclusions: &[i64],
    lead_ms: i64,
    after_occ: Option<i64>,
    now_ms: i64,
) -> Option<i64> {
    let from = match after_occ {
        Some(a) => a.saturating_add(1),
        None => start_ms,
    };
    let to = now_ms.saturating_add(lead_ms);
    if to < from {
        return None;
    }
    let set = set_for(start_ms, rrule, zone)?;
    between(&set, from, to, usize::MAX)
        .into_iter()
        .rfind(|ms| !exclusions.contains(ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400_000;
    /// 2026-01-01T09:00:00Z
    const T0: i64 = 1_767_258_000_000;

    #[test]
    fn occurrences_are_computed_inside_the_window() {
        // Started 100 days before the window.
        let occ = occurrences(T0, "FREQ=DAILY", None, T0 + 100 * DAY, T0 + 102 * DAY, 50);
        assert_eq!(occ, vec![T0 + 100 * DAY, T0 + 101 * DAY, T0 + 102 * DAY]);
    }

    #[test]
    fn occurrences_respect_count_limit_and_bad_rules() {
        assert_eq!(
            occurrences(T0, "FREQ=DAILY;COUNT=2", None, T0, T0 + 10 * DAY, 50).len(),
            2
        );
        assert_eq!(
            occurrences(T0, "FREQ=DAILY", None, T0, T0 + 10 * DAY, 4).len(),
            4
        );
        assert!(occurrences(T0, "FREQ=NOPE", None, T0, T0 + DAY, 50).is_empty());
        assert!(occurrences(T0, "FREQ=DAILY", None, T0 + DAY, T0, 50).is_empty());
    }

    #[test]
    fn a_zone_keeps_the_weekday_and_the_clock() {
        // Monday 2026-10-19 01:00 in Berlin is still Sunday in UTC.
        let zone = "Europe/Berlin".parse().unwrap();
        let at = |day: i64| wall_to_ms(T0 + (291 + day) * DAY - 8 * 3_600_000, zone).unwrap();
        let occ = occurrences(
            at(0),
            "FREQ=WEEKLY;BYDAY=MO;UNTIL=20261102T000000Z",
            Some("Europe/Berlin"),
            at(0),
            at(30),
            50,
        );
        // Summer time ends on 2026-10-25; the last week is before UNTIL in UTC.
        assert_eq!(occ, [at(0), at(7), at(14)]);
        assert_eq!(at(7) - at(0), 7 * DAY + 3_600_000);
        assert_eq!(
            ms_to_wall(at(7), zone),
            Some(T0 + 298 * DAY - 8 * 3_600_000)
        );
    }

    #[test]
    fn a_cancelled_occurrence_is_not_reminded() {
        assert_eq!(
            latest_due_occurrence(T0, "FREQ=DAILY", None, &[T0 + DAY], 0, None, T0 + DAY),
            Some(T0)
        );
    }

    #[test]
    fn latest_due_occurrence_tracks_progress() {
        let lead = 600_000; // 10 min
                            // Day 3, 08:55: day 3's reminder (08:50) is due.
        let now = T0 + 3 * DAY - 300_000;
        assert_eq!(
            latest_due_occurrence(T0, "FREQ=DAILY", None, &[], lead, None, now),
            Some(T0 + 3 * DAY)
        );
        // Already reminded for day 3: nothing new until day 4's 08:50.
        assert_eq!(
            latest_due_occurrence(T0, "FREQ=DAILY", None, &[], lead, Some(T0 + 3 * DAY), now),
            None
        );
        assert_eq!(
            latest_due_occurrence(
                T0,
                "FREQ=DAILY",
                None,
                &[],
                lead,
                Some(T0 + 3 * DAY),
                T0 + 4 * DAY - lead
            ),
            Some(T0 + 4 * DAY)
        );
        // Downtime over days 5..7: one reminder, for the latest.
        assert_eq!(
            latest_due_occurrence(
                T0,
                "FREQ=DAILY",
                None,
                &[],
                lead,
                Some(T0 + 4 * DAY),
                T0 + 7 * DAY + 1
            ),
            Some(T0 + 7 * DAY)
        );
        // Ended series: nothing after the last occurrence.
        assert_eq!(
            latest_due_occurrence(
                T0,
                "FREQ=DAILY;COUNT=2",
                None,
                &[],
                lead,
                Some(T0 + DAY),
                T0 + 9 * DAY
            ),
            None
        );
    }
}
