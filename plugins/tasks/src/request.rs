//! Request parsing for tasks plugin.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Every {
    Day,
    Week,
    Month,
    Year,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Repeat {
    pub every: Every,
    #[serde(deserialize_with = "interval")]
    pub interval: u8,
}

fn interval<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    let n = u8::deserialize(d)?;
    if !(1..=99).contains(&n) {
        return Err(serde::de::Error::custom("use repeat.interval from 1 to 99"));
    }
    Ok(n)
}

pub const MAX_TITLE_BYTES: usize = 512;
pub const MAX_NOTES_BYTES: usize = 4096;
pub const MAX_LIST_BYTES: usize = 64;
pub const MAX_TAGS: usize = 32;
pub const MAX_TAG_BYTES: usize = 64;
pub const DEFAULT_LIMIT: usize = 100;
pub const MAX_LIMIT: usize = 500;

#[derive(Debug)]
pub enum TasksRequest {
    Create {
        priority: Priority,
        repeat: Option<Repeat>,
        title: String,
        notes: String,
        list: String,
        due_ms: Option<i64>,
        remind_before_ms: Option<i64>,
        tags: Vec<String>,
    },
    Get {
        id: String,
    },
    List {
        priority: Option<Priority>,
        due_before_ms: Option<i64>,
        due_after_ms: Option<i64>,
        overdue: Option<bool>,
        trashed: bool,
        query: Option<String>,
        list: Option<String>,
        status: Option<String>,
        tag: Option<String>,
        limit: usize,
        offset: usize,
    },
    Update {
        priority: Option<Priority>,
        repeat: Option<Option<Repeat>>,
        id: String,
        title: Option<String>,
        notes: Option<String>,
        list: Option<String>,
        due_ms: Option<Option<i64>>,
        remind_before_ms: Option<Option<i64>>,
        tags: Option<Vec<String>>,
        done: Option<bool>,
    },
    Done {
        id: String,
        done: bool,
    },
    Restore {
        id: String,
    },
    Delete {
        id: String,
    },
}

#[derive(Deserialize)]
struct CreateParams {
    #[serde(default)]
    priority: Priority,
    #[serde(default)]
    repeat: Option<Repeat>,
    title: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    list: Option<String>,
    #[serde(default)]
    due_ms: Option<i64>,
    remind_before_ms: Option<i64>,
    #[serde(default)]
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct IdParams {
    id: String,
}

#[derive(Deserialize)]
struct ListParams {
    #[serde(default)]
    priority: Option<Priority>,
    #[serde(default)]
    due_before_ms: Option<i64>,
    #[serde(default)]
    due_after_ms: Option<i64>,
    #[serde(default)]
    overdue: Option<bool>,
    #[serde(default)]
    trashed: bool,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    list: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

#[derive(Deserialize)]
struct UpdateParams {
    #[serde(default)]
    priority: Option<Priority>,
    #[serde(default, deserialize_with = "nullable_patch")]
    repeat: Option<Option<Repeat>>,
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    list: Option<String>,
    #[serde(default, deserialize_with = "nullable_patch")]
    due_ms: Option<Option<i64>>,
    #[serde(default, deserialize_with = "nullable_patch")]
    remind_before_ms: Option<Option<i64>>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    done: Option<bool>,
}

#[derive(Deserialize)]
struct DoneParams {
    id: String,
    #[serde(default)]
    done: Option<bool>,
}

fn nullable_patch<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

fn validate_lead(lead: Option<i64>) -> Result<(), String> {
    if lead.is_some_and(|lead| !(0..=30 * 86_400_000).contains(&lead)) {
        return Err("params.remind_before_ms must be between 0 and 30 days in milliseconds".into());
    }
    Ok(())
}

fn check_size(field: &str, value: &str, max: usize) -> Result<(), String> {
    if value.len() > max {
        Err(format!(
            "params.{field} exceeds {max} bytes (got {})",
            value.len()
        ))
    } else {
        Ok(())
    }
}
fn require_nonempty_id(id: String) -> Result<String, String> {
    if id.is_empty() {
        Err("params.id must be non-empty".into())
    } else {
        Ok(id)
    }
}
pub fn sanitize_tags(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for tag in raw {
        let t = tag.trim();
        if t.is_empty() {
            continue;
        }
        if t.len() > MAX_TAG_BYTES {
            return Err(format!("params.tags tag > {MAX_TAG_BYTES} bytes"));
        }
        if out.iter().any(|x| x == t) {
            continue;
        }
        if out.len() == MAX_TAGS {
            return Err(format!("params.tags exceeds {MAX_TAGS}"));
        }
        out.push(t.to_string());
    }
    Ok(out)
}

pub fn parse_request(action: &str, params_json: &[u8]) -> Result<TasksRequest, String> {
    match action {
        "task_create" => {
            let p: CreateParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for task_create: {e}"))?;
            let title = p.title.trim().to_string();
            if title.is_empty() {
                return Err("task_create requires non-empty title".into());
            }
            check_size("title", &title, MAX_TITLE_BYTES)?;
            check_size("notes", &p.notes, MAX_NOTES_BYTES)?;
            let list = p.list.unwrap_or_else(|| "default".into());
            let list = list.trim().to_string();
            if list.is_empty() {
                return Err("params.list must not be empty when present".into());
            }
            check_size("list", &list, MAX_LIST_BYTES)?;
            if let Some(due) = p.due_ms {
                if due < 0 {
                    return Err("params.due_ms must be >=0".into());
                }
            }
            validate_lead(p.remind_before_ms)?;
            if p.remind_before_ms.is_some() && p.due_ms.is_none() {
                return Err("remind_before_ms requires due_ms".into());
            }
            Ok(TasksRequest::Create {
                priority: p.priority,
                repeat: p.repeat,
                title,
                notes: p.notes,
                list,
                due_ms: p.due_ms,
                remind_before_ms: p.remind_before_ms,
                tags: sanitize_tags(&p.tags)?,
            })
        }
        "task_get" => {
            let p: IdParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for task_get: {e}"))?;
            Ok(TasksRequest::Get {
                id: require_nonempty_id(p.id)?,
            })
        }
        "task_list" => {
            let p: ListParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for task_list: {e}"))?;
            if p.due_before_ms.is_some_and(|n| n < 0) || p.due_after_ms.is_some_and(|n| n < 0) {
                return Err("use nonnegative due bounds".into());
            }
            let limit = p.limit.unwrap_or(DEFAULT_LIMIT);
            if limit == 0 || limit > MAX_LIMIT {
                return Err(format!("params.limit 1..{MAX_LIMIT}"));
            }
            let offset = p.offset.unwrap_or(0);
            let list = p.list.and_then(|s| {
                let t = s.trim().to_string();
                if t.is_empty() {
                    None
                } else {
                    Some(t)
                }
            });
            let status = p.status.and_then(|s| {
                let t = s.trim().to_lowercase();
                if t.is_empty() {
                    None
                } else {
                    Some(t)
                }
            });
            if let Some(ref s) = status {
                if s != "pending" && s != "done" && s != "all" {
                    return Err("params.status must be pending|done|all".into());
                }
            }
            let tag = p.tag.and_then(|s| {
                let t = s.trim().to_string();
                if t.is_empty() {
                    None
                } else {
                    Some(t)
                }
            });
            let query = p.query.and_then(|s| {
                let t = s.trim().to_string();
                if t.is_empty() {
                    None
                } else {
                    Some(t)
                }
            });
            Ok(TasksRequest::List {
                priority: p.priority,
                due_before_ms: p.due_before_ms,
                due_after_ms: p.due_after_ms,
                overdue: p.overdue,
                trashed: p.trashed,
                query,
                list,
                status,
                tag,
                limit,
                offset,
            })
        }
        "task_update" => {
            let p: UpdateParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for task_update: {e}"))?;
            let id = require_nonempty_id(p.id)?;
            if p.priority.is_none()
                && p.repeat.is_none()
                && p.title.is_none()
                && p.notes.is_none()
                && p.list.is_none()
                && p.due_ms.is_none()
                && p.remind_before_ms.is_none()
                && p.tags.is_none()
                && p.done.is_none()
            {
                return Err(
                    "task_update requires at least one of priority, repeat, title, notes, list, due_ms, remind_before_ms, tags, done"
                        .into(),
                );
            }
            if let Some(t) = &p.title {
                if t.trim().is_empty() {
                    return Err("params.title must not be empty".into());
                }
                check_size("title", t.trim(), MAX_TITLE_BYTES)?;
            }
            if let Some(n) = &p.notes {
                check_size("notes", n, MAX_NOTES_BYTES)?;
            }
            if let Some(l) = &p.list {
                if l.trim().is_empty() {
                    return Err("params.list must not be empty".into());
                }
                check_size("list", l.trim(), MAX_LIST_BYTES)?;
            }
            if let Some(Some(due)) = p.due_ms {
                if due < 0 {
                    return Err("params.due_ms must be >=0".into());
                }
            }
            validate_lead(p.remind_before_ms.flatten())?;
            let tags = match p.tags {
                Some(raw) => Some(sanitize_tags(&raw)?),
                None => None,
            };
            let title = p.title.map(|s| s.trim().to_string());
            let list = p.list.map(|s| s.trim().to_string());
            Ok(TasksRequest::Update {
                priority: p.priority,
                repeat: p.repeat,
                id,
                title,
                notes: p.notes,
                list,
                due_ms: p.due_ms,
                remind_before_ms: p.remind_before_ms,
                tags,
                done: p.done,
            })
        }
        "task_done" => {
            let p: DoneParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for task_done: {e}"))?;
            Ok(TasksRequest::Done {
                id: require_nonempty_id(p.id)?,
                done: p.done.unwrap_or(true),
            })
        }
        "task_restore" => {
            let p: IdParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("provide a task id: {e}"))?;
            Ok(TasksRequest::Restore {
                id: require_nonempty_id(p.id)?,
            })
        }
        "task_delete" => {
            let p: IdParams = serde_json::from_slice(params_json)
                .map_err(|e| format!("invalid params for task_delete: {e}"))?;
            Ok(TasksRequest::Delete {
                id: require_nonempty_id(p.id)?,
            })
        }
        other => Err(format!("unknown action: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn create_ok() {
        let r = parse_request("task_create", br#"{"title":"Buy milk"}"#).unwrap();
        match r {
            TasksRequest::Create { title, .. } => assert_eq!(title, "Buy milk"),
            _ => panic!(),
        }
    }
    #[test]
    fn create_rejects_empty() {
        let e = parse_request("task_create", br#"{"title":"  "}"#).unwrap_err();
        assert!(e.contains("non-empty"));
    }
    #[test]
    fn list_defaults() {
        match parse_request("task_list", b"{}").unwrap() {
            TasksRequest::List { limit, .. } => assert_eq!(limit, 100),
            _ => panic!(),
        }
    }
    #[test]
    fn done_defaults_true() {
        match parse_request("task_done", br#"{"id":"1"}"#).unwrap() {
            TasksRequest::Done { done, .. } => assert!(done),
            _ => panic!(),
        }
    }
    #[test]
    fn update_requires_field() {
        let e = parse_request("task_update", br#"{"id":"1"}"#).unwrap_err();
        assert!(e.contains("at least one"));
    }
}
