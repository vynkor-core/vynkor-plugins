//! `tasks` plugin — task CRUD over `database`.

mod repeat;
pub mod request;
pub mod store;

use serde_json::{json, Value};
use store::Task;
use tokio::sync::{mpsc, oneshot, Mutex};

static TASK_WRITES: Mutex<()> = Mutex::const_new(());

#[derive(Debug, Clone)]
pub struct Config {
    pub db_timeout_ms: u32,
    pub reminder_scan_secs: u64,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            db_timeout_ms: 5000,
            reminder_scan_secs: 15,
        }
    }
}
impl Config {
    pub fn from_env() -> Self {
        let db_timeout_ms = std::env::var("TASKS_PLUGIN_DB_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5000);
        let reminder_scan_secs = std::env::var("TASKS_PLUGIN_REMINDER_SCAN_SECS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(Self::default().reminder_scan_secs)
            .min(86_400);
        Self {
            db_timeout_ms,
            reminder_scan_secs,
        }
    }
}

pub struct RpcCall {
    pub action: String,
    pub params_json: Vec<u8>,
    pub timeout_ms: u32,
    pub reply: oneshot::Sender<Result<Value, String>>,
}
#[derive(Clone)]
pub struct Rpc {
    schema: std::sync::Arc<tokio::sync::OnceCell<()>>,
    tx: mpsc::Sender<RpcCall>,
}
impl Rpc {
    pub fn new(tx: mpsc::Sender<RpcCall>) -> Self {
        Self {
            tx,
            schema: Default::default(),
        }
    }
    pub async fn call(
        &self,
        action: &str,
        params: Value,
        timeout_ms: u32,
    ) -> Result<Value, String> {
        let params_json = serde_json::to_vec(&params)
            .map_err(|e| format!("failed to encode {action} params: {e}"))?;
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(RpcCall {
                action: action.to_string(),
                params_json,
                timeout_ms,
                reply,
            })
            .await
            .map_err(|_| format!("{action} aborted: shutting down"))?;
        let effective = if timeout_ms == 0 { 30_000 } else { timeout_ms };
        match tokio::time::timeout(std::time::Duration::from_millis(effective as u64), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(format!("{action} aborted: shutting down")),
            Err(_) => Err(format!("{action} timed out after {effective} ms")),
        }
    }
}

#[derive(Debug)]
pub struct ChangeEvent {
    pub event_type: &'static str,
    pub payload: Value,
}
#[derive(Debug)]
pub struct ActionResult {
    pub data: Vec<u8>,
    pub event: Option<ChangeEvent>,
}

pub async fn handle_action(
    rpc: Rpc,
    config: &Config,
    action: &str,
    params_json: &[u8],
) -> Result<ActionResult, String> {
    handle_at(rpc, config, action, params_json, store::now_ms())
        .await
        .map_err(|e| {
            if e.starts_with("ERR_TASKS_") {
                e
            } else {
                format!("ERR_TASKS_DATABASE: check database connectivity and retry ({e})")
            }
        })
}

async fn handle_at(
    rpc: Rpc,
    config: &Config,
    action: &str,
    params_json: &[u8],
    now: i64,
) -> Result<ActionResult, String> {
    let req = request::parse_request(action, params_json)
        .map_err(|e| format!("ERR_TASKS_PARAMS: check the request ({e})"))?;
    let db = store::Db::new(rpc, config.db_timeout_ms);
    let _guard = if matches!(
        &req,
        request::TasksRequest::Get { .. } | request::TasksRequest::List { .. }
    ) {
        None
    } else {
        Some(TASK_WRITES.lock().await)
    };
    match req {
        request::TasksRequest::Create {
            priority,
            repeat,
            title,
            notes,
            list,
            due_ms,
            remind_before_ms,
            tags,
        } => {
            validate_repeat(repeat, due_ms)?;
            let id = db.next_id().await?.to_string();

            let task = Task {
                id: id.clone(),
                priority,
                repeat,
                repeat_anchor_ms: None,
                deleted_at_ms: None,
                title,
                notes,
                list,
                tags,
                done: false,
                due_ms,
                remind_before_ms,
                created_at_ms: now,
                updated_at_ms: now,
                done_at_ms: None,
                reminder_attempted_at_ms: None,
                reminder_error: None,
            };
            db.put(&task).await?;
            ok(
                json!({"id": id, "task": task}),
                Some(changed("created", &task.id)),
            )
        }
        request::TasksRequest::Get { id } => match db.get(&id).await? {
            Some(t) => ok(json!({"found": true, "task": t}), None),
            None => ok(json!({"found": false, "task": Value::Null}), None),
        },
        request::TasksRequest::List {
            priority,
            due_before_ms,
            due_after_ms,
            overdue,
            trashed,
            query,
            list,
            status,
            tag,
            limit,
            offset,
        } => {
            let mut tasks = db.list().await?;
            tasks.retain(|t| {
                let late = !t.done && t.due_ms.is_some_and(|d| d < now);
                t.deleted_at_ms.is_some() == trashed
                    && !expired(t, now)
                    && priority.is_none_or(|p| p == t.priority)
                    && due_before_ms.is_none_or(|b| t.due_ms.is_some_and(|d| d < b))
                    && due_after_ms.is_none_or(|a| t.due_ms.is_some_and(|d| d > a))
                    && overdue.is_none_or(|v| v == late)
            });
            if let Some(list) = list {
                tasks.retain(|t| t.list == list);
            }
            if let Some(status) = status {
                if status != "all" {
                    let want_done = status == "done";
                    tasks.retain(|t| t.done == want_done);
                }
            }
            if let Some(tag) = tag {
                tasks.retain(|t| t.tags.iter().any(|x| x == &tag));
            }
            if let Some(q) = query {
                let ql = q.to_lowercase();
                tasks.retain(|t| {
                    t.title.to_lowercase().contains(&ql) || t.notes.to_lowercase().contains(&ql)
                });
            }
            tasks.sort_by(|a, b| {
                b.updated_at_ms
                    .cmp(&a.updated_at_ms)
                    .then_with(|| id_num(b).cmp(&id_num(a)))
            });
            let total = tasks.len();
            let page: Vec<&Task> = tasks.iter().skip(offset).take(limit).collect();
            ok(json!({"tasks": page, "total": total}), None)
        }
        request::TasksRequest::Update {
            id,
            priority,
            repeat,
            title,
            notes,
            list,
            due_ms,
            remind_before_ms,
            tags,
            done,
        } => {
            let mut t = db.get(&id).await?.ok_or_else(|| {
                format!("ERR_TASKS_NOT_FOUND: check task id {id} or restore it from trash")
            })?;
            if let Some(v) = title {
                t.title = v;
            }
            if let Some(v) = notes {
                t.notes = v;
            }
            if let Some(v) = list {
                t.list = v;
            }
            let previous_reminder = (t.due_ms, t.remind_before_ms);
            if let Some(v) = due_ms {
                t.due_ms = v;
            }
            if due_ms == Some(None) {
                t.remind_before_ms = None;
            }
            if let Some(v) = remind_before_ms {
                t.remind_before_ms = v;
            }
            if let Some(p) = priority {
                t.priority = p;
            }
            if let Some(r) = repeat {
                if t.repeat != r {
                    t.repeat_anchor_ms = None;
                }
                t.repeat = r;
            }
            if previous_reminder.0 != t.due_ms || t.repeat.is_none() {
                t.repeat_anchor_ms = None;
            }
            if repeat.is_some() || due_ms.is_some() {
                validate_repeat(t.repeat, t.due_ms)?;
            }
            if t.remind_before_ms.is_some() && t.due_ms.is_none() {
                return Err("ERR_TASKS_PARAMS: set due_ms before remind_before_ms".into());
            }
            if previous_reminder != (t.due_ms, t.remind_before_ms) {
                t.reminder_attempted_at_ms = None;
                t.reminder_error = None;
            }
            if let Some(v) = tags {
                t.tags = v;
            }
            let occurrence = set_done(&mut t, done, now)?;
            t.updated_at_ms = now;
            db.put(&t).await?;
            let mut result = json!({"updated":true,"task":t});
            if occurrence {
                result["completed_occurrence"] = json!(true);
            }
            ok(result, Some(changed("updated", &id)))
        }
        request::TasksRequest::Done { id, done } => {
            let mut t = db.get(&id).await?.ok_or_else(|| {
                format!("ERR_TASKS_NOT_FOUND: check task id {id} or restore it from trash")
            })?;
            let changed_state = t.done != done;
            let occurrence = set_done(&mut t, Some(done), now)?;
            if changed_state || occurrence {
                t.updated_at_ms = now;
                db.put(&t).await?;
            }
            let op = if done { "completed" } else { "reopened" };
            let mut result = json!({"done":t.done,"task":t});
            if occurrence {
                result["completed_occurrence"] = json!(true);
            }
            ok(result, Some(changed(op, &id)))
        }
        request::TasksRequest::Delete { id } => {
            let Some(mut task) = db.get(&id).await? else {
                return ok(json!({"deleted":false}), None);
            };
            task.deleted_at_ms = Some(now);
            task.updated_at_ms = now;
            db.put(&task).await?;
            ok(json!({"deleted":true}), Some(changed("deleted", &id)))
        }
        request::TasksRequest::Restore { id } => {
            let Some(mut task) = db
                .load(&id)
                .await?
                .filter(|t| t.deleted_at_ms.is_some() && !expired(t, now))
            else {
                return ok(json!({"restored":false}), None);
            };
            task.deleted_at_ms = None;
            task.updated_at_ms = now;
            db.put(&task).await?;
            ok(
                json!({"restored":true,"task":task}),
                Some(changed("restored", &id)),
            )
        }
    }
}

fn expired(task: &Task, now: i64) -> bool {
    task.deleted_at_ms
        .is_some_and(|at| now.saturating_sub(at) >= store::TRASH_MS)
}

const NEED_DUE: &str = "ERR_TASKS_REPEAT: set due_ms or clear repeat with null";
fn validate_repeat(rule: Option<request::Repeat>, due: Option<i64>) -> Result<(), String> {
    if let Some(rule) = rule {
        let due = due.ok_or(NEED_DUE)?;
        repeat::next(rule, due, due)?;
    }
    Ok(())
}

fn set_done(t: &mut Task, done: Option<bool>, now: i64) -> Result<bool, String> {
    let Some(done) = done else { return Ok(false) };
    if let (true, Some(rule)) = (done, t.repeat) {
        let due = t.due_ms.ok_or(NEED_DUE)?;
        let anchor = *t.repeat_anchor_ms.get_or_insert(due);
        t.due_ms = Some(repeat::next(rule, anchor, now.max(due))?);
        t.done = false;
        t.done_at_ms = None;
        t.reminder_attempted_at_ms = None;
        t.reminder_error = None;
        return Ok(true);
    }
    if t.done != done {
        t.done = done;
        t.done_at_ms = done.then_some(now);
    }
    Ok(false)
}

fn id_num(t: &Task) -> u64 {
    t.id.parse::<u64>().unwrap_or(0)
}
fn ok(data: Value, event: Option<ChangeEvent>) -> Result<ActionResult, String> {
    let data = serde_json::to_vec(&data).map_err(|e| format!("failed to encode response: {e}"))?;
    Ok(ActionResult { data, event })
}
fn changed(op: &'static str, id: &str) -> ChangeEvent {
    ChangeEvent {
        event_type: "changed",
        payload: json!({"op": op, "id": id}),
    }
}

fn reminder_ready(task: &Task, now: i64) -> bool {
    task.deleted_at_ms.is_none()
        && !task.done
        && task.reminder_attempted_at_ms.is_none()
        && task
            .due_ms
            .zip(task.remind_before_ms)
            .is_some_and(|(due, lead)| due.saturating_sub(lead) <= now)
}

/// Persist the attempt before sending. A restart cannot repeat a delivery.
/// A crash during dispatch can leave an attempt with unknown outcome.
pub async fn scan_reminders(
    rpc: Rpc,
    config: &Config,
    now: i64,
) -> Result<Vec<ChangeEvent>, String> {
    let db = store::Db::new(rpc.clone(), config.db_timeout_ms);
    let mut events = Vec::new();
    for candidate in db
        .list()
        .await?
        .into_iter()
        .filter(|task| reminder_ready(task, now))
    {
        let _guard = TASK_WRITES.lock().await;
        let Some(mut task) = db.get(&candidate.id).await? else {
            continue;
        };
        if !reminder_ready(&task, now) {
            continue;
        }
        task.reminder_attempted_at_ms = Some(now);
        db.put(&task).await?;
        let response = rpc
            .call(
                "notify_send",
                json!({"title":"Task reminder","message":task.title}),
                config.db_timeout_ms,
            )
            .await;
        let outcome = match response {
            Ok(value) if value["delivered"] == true => "delivered",
            Ok(value) if value["stored"] == true => "inbox",
            Ok(_) => {
                task.reminder_error = Some("Notification was neither delivered nor stored".into());
                "failed"
            }
            Err(error) => {
                task.reminder_error = Some(error[..error.floor_char_boundary(512)].into());
                "failed"
            }
        };
        if task.reminder_error.is_some() {
            db.put(&task).await?;
        }
        events.push(ChangeEvent {
            event_type: "due",
            payload: json!({"id":task.id,"title":task.title,"due_ms":task.due_ms,"notification":outcome}),
        });
    }
    Ok(events)
}

#[cfg(test)]
fn fake_db() -> (Rpc, tokio::task::JoinHandle<Vec<Value>>) {
    use std::collections::HashMap;
    let (tx, mut rx) = mpsc::channel::<RpcCall>(8);
    let rpc = Rpc::new(tx);
    let server = tokio::spawn(async move {
        let mut records = HashMap::new();
        let mut messages = Vec::new();
        let mut next_id = 0;
        while let Some(call) = rx.recv().await {
            let params: Value = serde_json::from_slice(&call.params_json).unwrap();
            let result = match call.action.as_str() {
                "db_incr" => {
                    next_id += 1;
                    json!({"value":next_id})
                }
                "db_set" => {
                    if params["key"] != "schema_version" {
                        assert_eq!(
                            params["ttl_ms"],
                            if params["value"]["deleted_at_ms"].is_number() {
                                json!(store::TRASH_MS)
                            } else {
                                Value::Null
                            }
                        );
                    }
                    records.insert(
                        params["key"].as_str().unwrap().to_owned(),
                        params["value"].clone(),
                    );
                    json!({"ok":true})
                }
                "db_get" => {
                    let value = records.get(params["key"].as_str().unwrap());
                    json!({"found":value.is_some(),"value":value})
                }
                "db_keys" => json!({"keys":records.keys().collect::<Vec<_>>()}),
                "db_batch_get" => {
                    json!({"values":records.iter().filter(|(k,_)|k.starts_with("task:")).collect::<HashMap<_,_>>()})
                }
                "notify_send" => {
                    messages.push(params["message"].clone());
                    json!({"delivered":true})
                }
                action => panic!("unexpected action {action}"),
            };
            call.reply.send(Ok(result)).unwrap();
        }
        messages
    });
    (rpc, server)
}

#[tokio::test]
async fn reminders_follow_updates_and_are_attempted_once() {
    let (rpc, server) = fake_db();
    let config = Config::default();
    let call = |action, params: &'static [u8]| handle_action(rpc.clone(), &config, action, params);
    call(
        "task_create",
        br#"{"title":"move","due_ms":100,"remind_before_ms":0}"#,
    )
    .await
    .unwrap();
    call(
        "task_create",
        br#"{"title":"done","due_ms":100,"remind_before_ms":0}"#,
    )
    .await
    .unwrap();
    call(
        "task_create",
        br#"{"title":"clear","due_ms":100,"remind_before_ms":0}"#,
    )
    .await
    .unwrap();
    call(
        "task_create",
        br#"{"title":"legacy deadline","due_ms":100}"#,
    )
    .await
    .unwrap();
    call("task_update", br#"{"id":"1","due_ms":200}"#)
        .await
        .unwrap();
    call("task_done", br#"{"id":"2"}"#).await.unwrap();
    call("task_update", br#"{"id":"3","due_ms":null}"#)
        .await
        .unwrap();
    assert!(scan_reminders(rpc.clone(), &config, 100)
        .await
        .unwrap()
        .is_empty());
    let events = scan_reminders(rpc.clone(), &config, 200).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload["notification"], "delivered");
    assert!(scan_reminders(rpc.clone(), &config, 201)
        .await
        .unwrap()
        .is_empty());
    call("task_update", br#"{"id":"1","due_ms":250}"#)
        .await
        .unwrap();
    assert_eq!(
        scan_reminders(rpc.clone(), &config, 250)
            .await
            .unwrap()
            .len(),
        1
    );
    drop(rpc);
    assert_eq!(server.await.unwrap(), ["move", "move"]);
}

#[cfg(test)]
async fn act(rpc: &Rpc, action: &str, params: Value, now: i64) -> Value {
    let result = handle_at(
        rpc.clone(),
        &Config::default(),
        action,
        &serde_json::to_vec(&params).unwrap(),
        now,
    )
    .await
    .unwrap();
    serde_json::from_slice(&result.data).unwrap()
}

#[tokio::test]
async fn recurring_completion_and_filters() {
    let (rpc, _) = fake_db();
    let legacy: Task =
        serde_json::from_value(json!({"id":"0","title":"old","created_at_ms":0,"updated_at_ms":0}))
            .unwrap();
    assert_eq!(legacy.priority, request::Priority::Normal);
    act(&rpc,"task_create",json!({"title":"water","priority":"high","due_ms":100,"remind_before_ms":0,"repeat":{"every":"day","interval":2}}),0).await;
    act(&rpc, "task_create", json!({"title":"other"}), 0).await;
    for (filter, total) in [
        (
            json!({"priority":"high","overdue":true,"due_before_ms":101,"due_after_ms":99}),
            1,
        ),
        (json!({"due_before_ms":100}), 0),
        (json!({"due_after_ms":100}), 0),
        (json!({"overdue":false}), 1),
        (json!({"priority":"low"}), 0),
    ] {
        assert_eq!(act(&rpc, "task_list", filter, 101).await["total"], total);
    }
    assert_eq!(
        scan_reminders(rpc.clone(), &Config::default(), 100)
            .await
            .unwrap()
            .len(),
        1
    );
    let mut now = 500000000;
    for action in ["task_done", "task_update"] {
        let r = act(&rpc, action, json!({"id":"1","done":true}), now).await;
        assert_eq!(r["completed_occurrence"], true);
        assert_eq!(r["task"]["done"], false);
        assert!(r["task"]["reminder_attempted_at_ms"].is_null());
        let due = r["task"]["due_ms"].as_i64().unwrap();
        assert!(due > now);
        now = due;
    }
    assert_eq!(act(&rpc, "task_list", json!({}), now).await["total"], 2);
    assert!(handle_at(
        rpc.clone(),
        &Config::default(),
        "task_update",
        br#"{"id":"1","due_ms":null}"#,
        now
    )
    .await
    .is_err());
    let r = act(
        &rpc,
        "task_update",
        json!({"id":"1","repeat":null,"due_ms":null,"priority":"low","done":true}),
        now,
    )
    .await;
    assert_eq!(r["task"]["priority"], "low");
    assert_eq!(r["task"]["done"], true);
}

#[tokio::test]
async fn trash_lifecycle() {
    let (rpc, _) = fake_db();
    let id = json!({"id":"1"});
    act(
        &rpc,
        "task_create",
        json!({"title":"test","due_ms":1,"remind_before_ms":0}),
        0,
    )
    .await;
    for (now, age, restorable) in [
        (1, store::TRASH_MS - 1, true),
        (store::TRASH_MS + 1, store::TRASH_MS, false),
    ] {
        assert_eq!(
            act(&rpc, "task_delete", id.clone(), now).await,
            json!({"deleted":true})
        );
        assert_eq!(
            act(&rpc, "task_delete", id.clone(), now).await,
            json!({"deleted":false})
        );
        assert_eq!(act(&rpc, "task_get", id.clone(), now).await["found"], false);
        assert_eq!(act(&rpc, "task_list", json!({}), now).await["total"], 0);
        assert!(scan_reminders(rpc.clone(), &Config::default(), now)
            .await
            .unwrap()
            .is_empty());
        for action in ["task_update", "task_done"] {
            let error = handle_at(
                rpc.clone(),
                &Config::default(),
                action,
                br#"{"id":"1","done":true}"#,
                now,
            )
            .await
            .unwrap_err();
            assert!(error.starts_with("ERR_TASKS_NOT_FOUND"));
        }
        let at = now + age;
        assert_eq!(
            act(&rpc, "task_list", json!({"trashed":true}), at).await["total"],
            i64::from(restorable)
        );
        assert_eq!(
            act(&rpc, "task_restore", id.clone(), at).await["restored"],
            restorable
        );
    }
}

#[tokio::test]
async fn rejects_invalid_schedules() {
    let (rpc, _) = fake_db();
    for params in [
        json!({"priority":"urgent"}),
        json!({"repeat":{"every":"day","interval":1}}),
        json!({"due_ms":1,"repeat":{"every":"day","interval":0}}),
        json!({"due_ms":1,"repeat":{"every":"week","interval":100}}),
        json!({"due_ms":1,"repeat":{"every":"hour","interval":1}}),
    ] {
        let mut p = params;
        p["title"] = json!("test");
        assert!(handle_action(
            rpc.clone(),
            &Config::default(),
            "task_create",
            &serde_json::to_vec(&p).unwrap()
        )
        .await
        .unwrap_err()
        .starts_with("ERR_TASKS_"));
    }
}
