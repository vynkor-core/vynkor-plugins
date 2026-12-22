//! `tasks` plugin — task CRUD over `database`.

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
    tx: mpsc::Sender<RpcCall>,
}
impl Rpc {
    pub fn new(tx: mpsc::Sender<RpcCall>) -> Self {
        Self { tx }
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
    let req = request::parse_request(action, params_json)?;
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
            title,
            notes,
            list,
            due_ms,
            remind_before_ms,
            tags,
        } => {
            let id = db.next_id().await?.to_string();
            let now = store::now_ms();
            let task = Task {
                id: id.clone(),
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
            query,
            list,
            status,
            tag,
            limit,
            offset,
        } => {
            let mut tasks = db.list().await?;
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
            title,
            notes,
            list,
            due_ms,
            remind_before_ms,
            tags,
            done,
        } => {
            let mut t = db
                .get(&id)
                .await?
                .ok_or_else(|| format!("task not found: {id}"))?;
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
            if t.remind_before_ms.is_some() && t.due_ms.is_none() {
                return Err("remind_before_ms requires due_ms".into());
            }
            if previous_reminder != (t.due_ms, t.remind_before_ms) {
                t.reminder_attempted_at_ms = None;
                t.reminder_error = None;
            }
            if let Some(v) = tags {
                t.tags = v;
            }
            if let Some(d) = done {
                if t.done != d {
                    t.done = d;
                    t.done_at_ms = if d { Some(store::now_ms()) } else { None };
                }
            }
            t.updated_at_ms = store::now_ms();
            db.put(&t).await?;
            ok(
                json!({"updated": true, "task": t}),
                Some(changed("updated", &t.id)),
            )
        }
        request::TasksRequest::Done { id, done } => {
            let mut t = db
                .get(&id)
                .await?
                .ok_or_else(|| format!("task not found: {id}"))?;
            if t.done != done {
                t.done = done;
                t.done_at_ms = if done { Some(store::now_ms()) } else { None };
                t.updated_at_ms = store::now_ms();
                db.put(&t).await?;
            }
            let op = if done { "completed" } else { "reopened" };
            ok(json!({"done": t.done, "task": t}), Some(changed(op, &id)))
        }
        request::TasksRequest::Delete { id } => {
            let deleted = db.delete(&id).await?;
            let ev = deleted.then(|| changed("deleted", &id));
            ok(json!({"deleted": deleted}), ev)
        }
    }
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
    !task.done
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

#[tokio::test]
async fn reminders_follow_updates_and_are_attempted_once() {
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
                "db_batch_get" => json!({"values":records}),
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
