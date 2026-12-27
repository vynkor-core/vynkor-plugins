//! Pure reminder-selection logic for the `calendar` plugin.
//!
//! Leads share the same scan. Each has its own persisted occurrence marker.
//! Legacy flags remain readable for documents created before 0.3.2.
//! Selection is a pure function so the scan loop stays trivial and testable.

use crate::recur;
use crate::store::EventDoc;

/// One reminder due for firing: the event snapshot plus derived fields.
#[derive(Debug, Clone, PartialEq)]
pub struct DueFire {
    pub event: EventDoc,
    /// Start of the occurrence this reminder is for (`start_ms` for a
    /// one-shot event).
    pub occurrence_ms: i64,
    pub lead: i64,
    pub remind_at_ms: i64,
    /// True when the reminder's time already passed the occurrence start —
    /// the plugin was down past it, or the scan interval overshot.
    pub late: bool,
}

/// The reminder `event` owes at `now_ms`, if any.
pub fn due_for(e: &EventDoc, now_ms: i64) -> Option<DueFire> {
    leads(e).find_map(|l| due_lead(e, now_ms, l))
}
fn leads(e: &EventDoc) -> impl Iterator<Item = i64> + '_ {
    e.remind_before_ms.into_iter().chain(
        e.reminders_ms
            .iter()
            .copied()
            .filter(|l| Some(*l) != e.remind_before_ms),
    )
}
fn due_lead(e: &EventDoc, now_ms: i64, lead: i64) -> Option<DueFire> {
    let legacy = e.remind_before_ms == Some(lead);
    let last = e
        .handled
        .get(&lead)
        .copied()
        .or(if legacy { e.last_reminded_ms } else { None });
    let occurrence_ms = match &e.rrule {
        Some(rule) => recur::latest_due_occurrence(
            e.start_ms,
            rule,
            e.zone.as_deref(),
            &e.exclusions,
            lead,
            last.or_else(|| (!legacy).then_some(e.created_at_ms.saturating_sub(1))),
            now_ms,
        )?,
        None => {
            if last.is_some() || (legacy && e.reminder_fired) {
                return None;
            }
            e.start_ms
        }
    };
    let remind_at = occurrence_ms.saturating_sub(lead);
    if remind_at > now_ms {
        return None;
    }
    Some(DueFire {
        event: e.clone(),
        occurrence_ms,
        lead,
        remind_at_ms: remind_at,
        late: now_ms > occurrence_ms,
    })
}

/// Mark `fire` as handled on `doc` (the freshly read stored copy).
pub fn mark_handled(doc: &mut EventDoc, fire: &DueFire) {
    doc.handled.insert(fire.lead, fire.occurrence_ms);
    if doc.remind_before_ms != Some(fire.lead) {
        return;
    }
    if doc.rrule.is_some() {
        doc.last_reminded_ms = Some(fire.occurrence_ms);
    } else {
        doc.reminder_fired = true;
    }
}

/// For a recurring event just created or rescheduled: the occurrence whose
/// reminder is already due, so that past occurrences never fire as "missed".
pub fn already_due_occurrence(e: &EventDoc, now_ms: i64) -> Option<i64> {
    let lead = e.remind_before_ms?;
    let rule = e.rrule.as_deref()?;
    // A reminder due right now (not yet past its occurrence) still fires.
    recur::latest_due_occurrence(
        e.start_ms,
        rule,
        e.zone.as_deref(),
        &e.exclusions,
        lead,
        None,
        now_ms,
    )
    .filter(|occ| *occ < now_ms)
}

/// Select every event whose reminder is due at `now_ms` and not yet fired.
/// Order follows the input slice order; the caller sorts if it cares.
pub fn due_events(events: &[EventDoc], now_ms: i64) -> Vec<DueFire> {
    events
        .iter()
        .flat_map(|e| leads(e).filter_map(move |l| due_lead(e, now_ms, l)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str, start_ms: i64, remind_before_ms: Option<i64>, fired: bool) -> EventDoc {
        EventDoc {
            location: String::new(),
            reminders_ms: vec![],
            handled: Default::default(),
            source: None,
            exclusions: vec![],
            zone: None,
            id: id.to_string(),
            title: format!("event-{id}"),
            description: String::new(),
            start_ms,
            end_ms: None,
            all_day: false,
            remind_before_ms,
            reminder_fired: fired,
            tags: vec![],
            ics_uid: None,
            rrule: None,
            last_reminded_ms: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn skips_events_without_reminder_fired_or_future() {
        let events = [
            event("1", 100, None, false),         // no reminder configured
            event("2", 100, Some(50), true),      // already fired
            event("3", 10_000, Some(500), false), // remind_at 9_500 > now 1_000
        ];
        assert!(due_events(&events, 1_000).is_empty());
    }

    #[test]
    fn fires_due_reminders_with_late_flag() {
        let events = [
            // remind_at exactly now → due, not late (start in the future).
            event("1", 5_000, Some(3_000), false),
            // remind_at passed AND start passed → due and late.
            event("2", 900, Some(100), false),
        ];
        let fires = due_events(&events, 2_000);
        assert_eq!(fires.len(), 2);
        assert_eq!(fires[0].remind_at_ms, 2_000);
        assert!(!fires[0].late);
        assert_eq!(fires[1].remind_at_ms, 800);
        assert!(fires[1].late);
    }

    #[test]
    fn zero_lead_fires_exactly_at_start() {
        let events = [event("1", 7_000, Some(0), false)];
        assert!(due_events(&events, 6_999).is_empty());
        let fires = due_events(&events, 7_000);
        assert_eq!(fires.len(), 1);
        assert!(!fires[0].late);
    }

    #[test]
    fn saturates_instead_of_overflowing_on_huge_leads() {
        // A lead of i64::MAX can't come through request parsing (capped at
        // MAX_REMIND_BEFORE_MS), but the pure function must stay panic-free
        // on hostile stored docs anyway: the reminder simply lands far in
        // the past and fires late.
        let e = event("1", 1_000, Some(i64::MAX), false);
        let fires = due_events(&[e], 5_000);
        assert_eq!(fires.len(), 1);
        assert!(fires[0].remind_at_ms < 5_000);
        assert!(fires[0].late);
    }

    #[test]
    fn independent_leads_survive_restart() {
        let mut e = event("1", 10000, Some(500), false);
        e.reminders_ms = vec![500, 0];
        e.rrule = Some("FREQ=DAILY;COUNT=2".into());
        for t in [10000, 86410000] {
            let fires = due_events(&[e.clone()], t);
            assert_eq!(fires.len(), 2);
            for fire in fires {
                mark_handled(&mut e, &fire);
                e = serde_json::from_slice(&serde_json::to_vec(&e).unwrap()).unwrap();
            }
            assert!(due_for(&e, t).is_none());
        }
    }
    #[test]
    fn bounds() {
        let mut e = event("1", 10000, None, false);
        e.location = "猫".repeat(512);
        e.reminders_ms = vec![0, 1, 2, 3, 4];
        assert!(crate::validate_extra(&e).is_ok());
        e.location.push('a');
        assert!(crate::validate_extra(&e).is_err());
        e.location.clear();
        for leads in [vec![0, 1, 2, 3, 4, 5], vec![-1], vec![1, 1]] {
            e.reminders_ms = leads;
            assert!(crate::validate_extra(&e).is_err());
        }
    }
}
