//! `calendar` plugin library crate: event CRUD over the `database` plugin
//! plus pure reminder-selection logic.
//!
//! Thin schema layer (root `ROADMAP.md`): every event is one JSON document
//! stored under `event:<id>` in this plugin's own `database` namespace, ids
//! come from an atomic `db_incr` counter (`meta:next_id`). No local state —
//! restart-safe by construction; reminders that came due while the plugin
//! was down fire once on the next scan with `late: true`.
//!
//! Outbound calls and event publishes go through [`Rpc`], a thin wrapper
//! over the shared `vynkor-plugin-runtime` [`Kernel`] handle: the runtime's
//! loop is the single reader of the connection, so a reminder scan in
//! flight never eats a user request or a ping.

pub mod google;
pub mod ics;
pub mod recur;
pub mod reminders;
pub mod request;
pub mod store;

use std::collections::HashMap;

use base64::Engine as _;
use serde_json::{json, Value};
use vynkor_plugin_runtime::Kernel;

use reminders::DueFire;
use store::EventDoc;

/// Runtime configuration (environment-driven; see `config.example.yaml`).
#[derive(Debug, Clone)]
pub struct Config {
    /// Per-call timeout for `database` IPC round-trips.
    pub db_timeout_ms: u32,
    /// Reminder scan interval in seconds; `0` disables scanning entirely.
    pub scan_secs: u64,
    /// Deliver fired reminders through the `notify` plugin as well
    /// (best-effort — a notify failure never fails the scan).
    pub notify_enabled: bool,
    /// Reminders later than this past their occurrence are marked handled
    /// without a `due` event or notification (`CALENDAR_PLUGIN_MAX_LATE_MS`;
    /// unset = always fire, however late).
    pub max_late_ms: Option<i64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            db_timeout_ms: 5000,
            scan_secs: 30,
            notify_enabled: true,
            max_late_ms: None,
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        let db_timeout_ms = std::env::var("CALENDAR_PLUGIN_DB_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5000);
        let scan_secs = std::env::var("CALENDAR_PLUGIN_SCAN_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(30);
        let notify_enabled = std::env::var("CALENDAR_PLUGIN_NOTIFY")
            .ok()
            .map(|s| {
                let s = s.trim().to_ascii_lowercase();
                !s.is_empty() && s != "false" && s != "0"
            })
            .unwrap_or(true);
        let max_late_ms = std::env::var("CALENDAR_PLUGIN_MAX_LATE_MS")
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .filter(|v| *v > 0);
        Self {
            db_timeout_ms,
            scan_secs,
            notify_enabled,
            max_late_ms,
        }
    }
}

/// Cloneable handle for kernel-routed actions (`database`, `notify`) and
/// event publishes.
#[derive(Clone)]
pub struct Rpc {
    kernel: Kernel,
}

impl Rpc {
    pub fn new(kernel: Kernel) -> Self {
        Self { kernel }
    }

    /// One kernel-routed action round-trip. Resolves to the decoded
    /// `data_json` payload on `ACTION_OK`; transport failures, non-OK
    /// statuses and timeouts all surface as `Err` naming the target action.
    pub async fn call(
        &self,
        action: &str,
        params: Value,
        timeout_ms: u32,
    ) -> Result<Value, String> {
        self.kernel
            .call(action, params, timeout_ms)
            .await
            .map_err(|e| format!("{action}: {e}"))
    }

    /// Best-effort publish of `plugin.calendar.<event_type>`.
    pub fn publish(&self, event_type: &str, payload: &Value) {
        if !self.kernel.publish(event_type, payload) {
            eprintln!("[calendar] event dropped: {event_type}");
        }
    }
}

/// Best-effort change event (the kernel namespaces the type to
/// `plugin.calendar.changed`).
#[derive(Debug)]
pub struct ChangeEvent {
    pub event_type: &'static str,
    pub payload: Value,
}

/// One handled action: the response payload plus an optional change event.
#[derive(Debug)]
pub struct ActionResult {
    pub data: Value,
    pub event: Option<ChangeEvent>,
}

/// Handle one kernel-routed action. Storage failures (including "not found"
/// on update) surface as `Err` → `ACTION_ERROR`; reading a missing event is
/// a `{"found": false}` result, deleting a missing one a `{"deleted": false}`
/// result — neither is an error.
pub async fn handle_action(
    rpc: Rpc,
    config: &Config,
    action: &str,
    params_json: &[u8],
) -> Result<ActionResult, String> {
    if action == "calendar_status" {
        return Ok(ActionResult {
            data: serde_json::json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}),
            event: None,
        });
    }
    let req = request::parse_request(action, params_json)?;
    let db = store::Db::new(rpc, config.db_timeout_ms);
    match req {
        request::CalendarRequest::Create(e) => {
            let id = db.next_id().await?.to_string();
            let now = store::now_ms();
            let mut doc = EventDoc {
                id: id.clone(),
                title: e.title,
                description: e.description,
                start_ms: e.start_ms,
                end_ms: e.end_ms,
                all_day: e.all_day,
                remind_before_ms: e.remind_before_ms,
                reminder_fired: false,
                tags: e.tags,
                ics_uid: None,
                rrule: e.rrule,
                last_reminded_ms: None,
                created_at_ms: now,
                updated_at_ms: now,
            };
            // Occurrences already past when the series is created are not
            // "missed" reminders.
            doc.last_reminded_ms = reminders::already_due_occurrence(&doc, now);
            db.put(&doc).await?;
            ok(
                json!({"id": id, "event": doc}),
                Some(changed("created", &doc.id)),
            )
        }
        request::CalendarRequest::Get { id } => match db.get(&id).await? {
            Some(doc) => ok(json!({"found": true, "event": doc}), None),
            None => ok(json!({"found": false, "event": null}), None),
        },
        request::CalendarRequest::List {
            from_ms,
            to_ms,
            tag,
            limit,
            offset,
        } => {
            let now = store::now_ms();
            let window_from = from_ms.unwrap_or(now - DAY_MS);
            let window_to = to_ms.unwrap_or(now.saturating_add(90 * DAY_MS));
            let mut expanded =
                expand_window(db.list().await?, from_ms, to_ms, window_from, window_to);
            if let Some(tag) = &tag {
                expanded.retain(|e| e.tags.iter().any(|t| t == tag));
            }
            sort_by_start(&mut expanded);
            let total = expanded.len();
            let page: Vec<&EventDoc> = expanded.iter().skip(offset).take(limit).collect();
            ok(json!({"events": page, "total": total}), None)
        }
        request::CalendarRequest::Upcoming {
            limit,
            horizon_days,
            tag,
        } => {
            let now = store::now_ms();
            let to = now.saturating_add(i64::from(horizon_days) * DAY_MS);
            let mut events = expand_window(db.list().await?, Some(now), Some(to), now, to);
            if let Some(tag) = &tag {
                events.retain(|e| e.tags.iter().any(|t| t == tag));
            }
            sort_by_start(&mut events);
            events.truncate(limit);
            ok(json!({"events": events}), None)
        }
        request::CalendarRequest::Update { id, patch } => {
            let mut doc = db
                .get(&id)
                .await?
                .ok_or_else(|| format!("event not found: {id}"))?;
            if let Some(t) = patch.title {
                doc.title = t;
            }
            if let Some(d) = patch.description {
                doc.description = d;
            }
            // Any change to the time shape invalidates a previously fired
            // reminder — the new schedule deserves a new notification.
            let mut times_changed = false;
            if let Some(s) = patch.start_ms {
                if doc.start_ms != s {
                    times_changed = true;
                }
                doc.start_ms = s;
            }
            if let Some(e) = patch.end_ms {
                if doc.end_ms != Some(e) {
                    times_changed = true;
                }
                doc.end_ms = Some(e);
            }
            if let Some(a) = patch.all_day {
                doc.all_day = a;
            }
            if let Some(rb) = patch.remind_before_ms {
                if doc.remind_before_ms != Some(rb) {
                    times_changed = true;
                }
                doc.remind_before_ms = Some(rb);
            }
            if let Some(t) = patch.tags {
                doc.tags = t;
            }
            if let Some(r) = patch.rrule {
                if doc.rrule != r {
                    times_changed = true;
                }
                doc.rrule = r;
            }
            if let Some(end) = doc.end_ms {
                if end < doc.start_ms {
                    return Err(format!(
                        "resulting end_ms must be >= start_ms ({} < {})",
                        end, doc.start_ms
                    ));
                }
            }
            if times_changed {
                doc.reminder_fired = false;
                doc.last_reminded_ms = reminders::already_due_occurrence(&doc, store::now_ms());
            }
            doc.updated_at_ms = store::now_ms();
            db.put(&doc).await?;
            ok(
                json!({"updated": true, "event": doc}),
                Some(changed("updated", &doc.id)),
            )
        }
        request::CalendarRequest::Delete { id } => {
            let deleted = db.delete(&id).await?;
            let event = deleted.then(|| changed("deleted", &id));
            ok(json!({"deleted": deleted}), event)
        }
        request::CalendarRequest::Import { ics_base64 } => import_ics(&db, &ics_base64).await,
        request::CalendarRequest::Export => export_ics(&db).await,
    }
}

/// Decode, parse and upsert one ICS payload keyed by `UID`. Events inside the
/// import window (`[now-1d, now+horizon]`) are created or updated in place —
/// a re-import of the same calendar never duplicates events. RRULEs expand to
/// concrete occurrences (first-stage semantics from PLANS.md EXI-01).
async fn import_ics(db: &store::Db, ics_base64: &str) -> Result<ActionResult, String> {
    let compact: String = ics_base64
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|e| format!("params.ics_base64 is not valid base64: {e}"))?;
    let text = String::from_utf8(decoded)
        .map_err(|_| "params.ics_base64 does not decode to UTF-8 text".to_string())?;
    let parsed = ics::parse_ics(&text)?;
    if parsed.is_empty() {
        return Err("no VEVENT entries found in the calendar".to_string());
    }

    let now = store::now_ms();
    let window_start = now - ics::MS_PER_DAY;
    let window_end = now.saturating_add(ics::IMPORT_HORIZON_DAYS * ics::MS_PER_DAY);

    let existing = db.list().await?;
    let mut by_uid: HashMap<String, EventDoc> = existing
        .into_iter()
        .filter_map(|doc| doc.ics_uid.clone().map(|uid| (uid, doc)))
        .collect();

    let mut imported: u64 = 0;
    let mut updated: u64 = 0;
    let mut touched_ids: Vec<String> = Vec::new();
    let mut docs_written: usize = 0;

    for event in &parsed {
        for start in ics::occurrences(event, window_start, window_end) {
            if docs_written >= ics::MAX_IMPORT_DOCS {
                return Err(format!(
                    "import exceeds {} documents — narrow the calendar or the window",
                    ics::MAX_IMPORT_DOCS
                ));
            }
            let duration = event.end_ms.map(|end| end - event.start_ms);
            match by_uid.get_mut(&event.uid) {
                Some(doc) if !event.uid.is_empty() => {
                    if doc.start_ms != start || doc.title != event.title {
                        doc.reminder_fired = false;
                    }
                    doc.title = event.title.clone();
                    doc.description = event.description.clone();
                    doc.start_ms = start;
                    doc.end_ms = duration.map(|d| start + d);
                    doc.all_day = event.all_day;
                    doc.remind_before_ms = event.remind_before_ms;
                    doc.updated_at_ms = store::now_ms();
                    db.put(doc).await?;
                    touched_ids.push(doc.id.clone());
                    updated += 1;
                }
                _ => {
                    let id = db.next_id().await?.to_string();
                    let doc = EventDoc {
                        id: id.clone(),
                        title: event.title.clone(),
                        description: event.description.clone(),
                        start_ms: start,
                        end_ms: duration.map(|d| start + d),
                        all_day: event.all_day,
                        remind_before_ms: event.remind_before_ms,
                        reminder_fired: false,
                        tags: Vec::new(),
                        ics_uid: (!event.uid.is_empty()).then(|| event.uid.clone()),
                        rrule: None,
                        last_reminded_ms: None,
                        created_at_ms: now,
                        updated_at_ms: now,
                    };
                    db.put(&doc).await?;
                    if !event.uid.is_empty() {
                        by_uid.insert(event.uid.clone(), doc);
                    }
                    touched_ids.push(id);
                    imported += 1;
                }
            }
            docs_written += 1;
        }
    }
    ok(
        json!({
            "imported": imported,
            "updated": updated,
            "parsed": parsed.len(),
            "window_days": ics::IMPORT_HORIZON_DAYS,
            "event_ids": touched_ids,
        }),
        Some(ChangeEvent {
            event_type: "changed",
            payload: json!({"op": "imported", "imported": imported, "updated": updated}),
        }),
    )
}

async fn export_ics(db: &store::Db) -> Result<ActionResult, String> {
    let mut events = db.list().await?;
    events.sort_by_key(|a| a.start_ms);
    let text = ics::generate_ics(&events);
    ok(
        json!({"ics_base64": base64::engine::general_purpose::STANDARD.encode(text)}),
        None,
    )
}

/// What one reminder scan did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanOutcome {
    pub fired: usize,
    /// Older than `max_late_ms`: marked handled, nothing published.
    pub skipped: usize,
}

/// Scan all events once and fire every due reminder. Per reminder, in order:
/// re-read the event (it may have been edited or deleted since the listing),
/// mark it handled FIRST (at-most-once — a crash between mark and publish
/// loses one notification, while the reverse order would re-fire forever),
/// publish the `due` event, then best-effort `notify_send`. A failure in
/// publish/notify never aborts the remaining reminders.
///
/// Scans must not overlap: the caller runs them one after another.
pub async fn scan_due(rpc: Rpc, config: &Config, now_ms: i64) -> Result<ScanOutcome, String> {
    let db = store::Db::new(rpc.clone(), config.db_timeout_ms);
    let candidates = reminders::due_events(&db.list().await?, now_ms);
    let mut outcome = ScanOutcome::default();

    for candidate in candidates {
        // Fresh copy: never write back a stale snapshot over a concurrent
        // event_update, and never resurrect a deleted event.
        let Some(mut doc) = db.get(&candidate.event.id).await? else {
            continue;
        };
        let Some(fire) = reminders::due_for(&doc, now_ms) else {
            continue;
        };
        reminders::mark_handled(&mut doc, &fire);
        db.put(&doc).await?;

        if let Some(max_late) = config.max_late_ms {
            if now_ms.saturating_sub(fire.occurrence_ms) > max_late {
                outcome.skipped += 1;
                continue;
            }
        }

        rpc.publish(
            "due",
            &json!({
                "event_id": fire.event.id,
                "title": fire.event.title,
                "start_ms": fire.occurrence_ms,
                "remind_at_ms": fire.remind_at_ms,
                "late": fire.late,
                "recurring": fire.event.rrule.is_some(),
            }),
        );

        if config.notify_enabled {
            let params = json!({
                "title": "Calendar",
                "message": reminder_message(&fire, now_ms),
            });
            if let Err(e) = send_notify(&rpc, config.db_timeout_ms, &params).await {
                eprintln!("[calendar] notify_send failed: {e}");
            }
        }
        outcome.fired += 1;
    }
    Ok(outcome)
}

async fn send_notify(rpc: &Rpc, timeout_ms: u32, params: &Value) -> Result<(), String> {
    rpc.call("notify_send", params.clone(), timeout_ms)
        .await
        .map(|_| ())
}

fn reminder_message(fire: &DueFire, now_ms: i64) -> String {
    if fire.late {
        format!("{} — missed reminder (started earlier)", fire.event.title)
    } else if fire.event.remind_before_ms == Some(0) {
        format!("{} starts now", fire.event.title)
    } else {
        let minutes = (fire.occurrence_ms - now_ms) / 60_000;
        if minutes >= 1 {
            format!("{} starts in ~{minutes} min", fire.event.title)
        } else {
            format!("{} starts now", fire.event.title)
        }
    }
}

/// Numeric id for ordering; occurrence ids (`<id>#<start>`) use the series id.
fn id_num(e: &EventDoc) -> u64 {
    e.id.split('#')
        .next()
        .unwrap_or("")
        .parse::<u64>()
        .unwrap_or(0)
}

const DAY_MS: i64 = 86_400_000;

/// One-shot events filtered by the optional bounds; recurring events
/// expanded into their occurrences inside `[window_from, window_to]`
/// (occurrence ids are `<id>#<start_ms>`).
fn expand_window(
    events: Vec<EventDoc>,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    window_from: i64,
    window_to: i64,
) -> Vec<EventDoc> {
    let mut out = Vec::new();
    for e in events {
        match &e.rrule {
            Some(rule) => {
                let duration = e.end_ms.map(|end| end - e.start_ms);
                for ms in recur::occurrences(
                    e.start_ms,
                    rule,
                    window_from,
                    window_to,
                    recur::MAX_OCCURRENCES,
                ) {
                    let mut occ = e.clone();
                    occ.id = format!("{}#{}", e.id, ms);
                    occ.start_ms = ms;
                    occ.end_ms = duration.map(|d| ms + d);
                    out.push(occ);
                }
            }
            None => {
                if from_ms.is_some_and(|from| e.start_ms < from)
                    || to_ms.is_some_and(|to| e.start_ms > to)
                {
                    continue;
                }
                out.push(e);
            }
        }
    }
    out
}

fn sort_by_start(events: &mut [EventDoc]) {
    events.sort_by(|a, b| {
        a.start_ms
            .cmp(&b.start_ms)
            .then_with(|| id_num(a).cmp(&id_num(b)))
    });
}

fn ok(data: Value, event: Option<ChangeEvent>) -> Result<ActionResult, String> {
    Ok(ActionResult { data, event })
}

fn changed(op: &'static str, id: &str) -> ChangeEvent {
    ChangeEvent {
        event_type: "changed",
        payload: json!({"op": op, "id": id}),
    }
}
