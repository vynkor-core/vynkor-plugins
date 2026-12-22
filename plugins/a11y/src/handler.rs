//! The `a11y_*` actions.
//!
//! Reading is cheap and unconfirmed; anything that changes an application
//! (`a11y_do` presses a button, `a11y_set_text` replaces a field's text)
//! is high-risk with confirmation, like `input`'s clicks. Walks are bounded
//! by depth, node count and a deadline, so a huge or hung application
//! returns a partial, `truncated` result instead of stalling.

use std::collections::VecDeque;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::Instant;

use crate::bus::Bus;
use crate::model::{
    A11yError, NodeInfo, NodeRef, STATE_DEFUNCT, STATE_MANAGES_DESCENDANTS, STATE_SHOWING,
};

pub const ACTIONS: [&str; 9] = [
    "a11y_status",
    "a11y_enable",
    "a11y_apps",
    "a11y_tree",
    "a11y_find",
    "a11y_read",
    "a11y_focus",
    "a11y_do",
    "a11y_set_text",
];

pub const WALK_DEADLINE: Duration = Duration::from_secs(8);
const MAX_CHILDREN: usize = 200;
/// Tables and lists that manage their descendants can report thousands of
/// rows; only the first ones are walked.
const MAX_MANAGED_CHILDREN: usize = 50;
const MAX_LABEL: usize = 160;
const MAX_TEXT: i32 = 20_000;
const MAX_SET_TEXT: usize = 10_000;

fn clip(s: &str) -> String {
    if s.chars().count() <= MAX_LABEL {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(MAX_LABEL).collect();
        out.push('…');
        out
    }
}

fn params(raw: &[u8]) -> Result<Value, A11yError> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_slice(raw)
        .map_err(|e| A11yError::BadParams(format!("invalid JSON: {e}")))?;
    if !v.is_object() {
        return Err(A11yError::BadParams("params must be an object".into()));
    }
    Ok(v)
}

fn opt_str<'a>(p: &'a Value, k: &str) -> Result<Option<&'a str>, A11yError> {
    match p.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.as_str())),
        Some(_) => Err(A11yError::BadParams(format!(
            "{k} must be a non-empty string"
        ))),
    }
}

fn opt_u64(p: &Value, k: &str, default: u64, max: u64) -> Result<u64, A11yError> {
    match p.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=max).contains(n))
            .ok_or_else(|| A11yError::BadParams(format!("{k} must be an integer 1..{max}"))),
    }
}

fn opt_bool(p: &Value, k: &str, default: bool) -> Result<bool, A11yError> {
    match p.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(A11yError::BadParams(format!("{k} must be a boolean"))),
    }
}

fn node_param(p: &Value) -> Result<NodeRef, A11yError> {
    let id = opt_str(p, "node")?.ok_or_else(|| {
        A11yError::BadParams("node is required (an id from a11y_tree/a11y_find)".into())
    })?;
    NodeRef::parse(id)
}

fn summary(n: &NodeRef, info: &NodeInfo) -> Value {
    json!({
        "id": n.id(),
        "role": info.role,
        "name": clip(&info.name),
        "states": info.states.names(),
        "actionable": info.has_iface("Action"),
        "editable_text": info.has_iface("EditableText"),
    })
}

/// Applications on the desktop with their names.
async fn apps(bus: &dyn Bus) -> Result<Vec<(NodeRef, NodeInfo)>, A11yError> {
    let root = bus.root();
    let kids = bus.children(&root).await.map_err(|e| match e {
        A11yError::Gone(m) => A11yError::Unavailable(format!("accessibility registry: {m}")),
        e => e,
    })?;
    let mut out = Vec::new();
    for k in kids {
        if let Ok(info) = bus.info(&k).await {
            out.push((k, info));
        }
    }
    Ok(out)
}

/// `app` by application name, else by window title: exact
/// (case-insensitive) first, then a unique substring. A window match starts
/// the walk at that window.
async fn find_app(bus: &dyn Bus, query: &str) -> Result<NodeRef, A11yError> {
    let list = apps(bus).await?;
    let q = query.trim().to_lowercase();
    let pick = |cands: Vec<(NodeRef, String)>, what: &str| -> Result<Option<NodeRef>, A11yError> {
        let exact: Vec<&(NodeRef, String)> = cands
            .iter()
            .filter(|(_, n)| n.to_lowercase() == q)
            .collect();
        let pool: Vec<&(NodeRef, String)> = if exact.is_empty() {
            cands
                .iter()
                .filter(|(_, n)| n.to_lowercase().contains(&q))
                .collect()
        } else {
            exact
        };
        match pool.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.0.clone())),
            many => Err(A11yError::Ambiguous(format!(
                "'{query}' matches {what} {}",
                many.iter()
                    .map(|(_, n)| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    };
    let names: Vec<(NodeRef, String)> = list
        .iter()
        .map(|(n, i)| (n.clone(), i.name.clone()))
        .collect();
    if let Some(app) = pick(names, "applications")? {
        return Ok(app);
    }
    let mut windows = Vec::new();
    for (app, _) in &list {
        if let Ok(kids) = bus.children(app).await {
            for w in kids.into_iter().take(MAX_CHILDREN) {
                if let Ok(wi) = bus.info(&w).await {
                    windows.push((w, wi.name));
                }
            }
        }
    }
    if let Some(win) = pick(windows, "windows")? {
        return Ok(win);
    }
    Err(A11yError::NotFound(format!(
        "no application or window named '{query}'; applications: {}",
        list.iter()
            .map(|(_, i)| i.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

/// Where a walk starts: `node`, else `app`, else the desktop root.
async fn start(bus: &dyn Bus, p: &Value) -> Result<NodeRef, A11yError> {
    if p.get("node").is_some_and(|v| !v.is_null()) {
        return node_param(p);
    }
    match opt_str(p, "app")? {
        Some(a) => find_app(bus, a).await,
        None => Ok(bus.root()),
    }
}

struct Visit {
    node: NodeRef,
    info: NodeInfo,
    depth: u64,
    /// Names of the ancestors below the start, for find results.
    trail: Vec<String>,
}

struct Walk {
    visits: Vec<Visit>,
    truncated: Option<&'static str>,
}

#[allow(clippy::too_many_arguments)]
/// Breadth-first walk from `from`, skipping defunct nodes and (optionally)
/// subtrees that aren't on screen.
async fn walk(
    bus: &dyn Bus,
    from: &NodeRef,
    max_depth: u64,
    max_nodes: usize,
    showing_only: bool,
    deadline: Instant,
    mut keep: impl FnMut(&NodeInfo) -> bool,
    max_keep: usize,
) -> Result<Walk, A11yError> {
    let first = bus.info(from).await?;
    let mut queue = VecDeque::from([(from.clone(), first, 0u64, Vec::<String>::new())]);
    let mut visits = Vec::new();
    let mut seen = 0usize;
    let mut truncated = None;
    while let Some((node, info, depth, trail)) = queue.pop_front() {
        seen += 1;
        let managed = info.states.has(STATE_MANAGES_DESCENDANTS);
        let label = if info.name.is_empty() {
            info.role.clone()
        } else {
            clip(&info.name)
        };
        let expand = depth < max_depth;
        let kept = keep(&info);
        if kept {
            visits.push(Visit {
                node: node.clone(),
                info,
                depth,
                trail: trail.clone(),
            });
            if visits.len() >= max_keep {
                truncated = Some("limit");
                break;
            }
        }
        if !expand {
            continue;
        }
        let kids = match tokio::time::timeout_at(deadline, bus.children(&node)).await {
            Ok(Ok(k)) => k,
            Ok(Err(_)) => continue,
            Err(_) => {
                truncated = Some("deadline");
                break;
            }
        };
        let cap = if managed {
            MAX_MANAGED_CHILDREN
        } else {
            MAX_CHILDREN
        };
        if kids.len() > cap {
            truncated.get_or_insert("children");
        }
        let mut child_trail = trail;
        if depth > 0 || from != &bus.root() {
            child_trail.push(label);
        }
        for k in kids.into_iter().take(cap) {
            if seen + queue.len() >= max_nodes {
                truncated = Some("max_nodes");
                break;
            }
            let ci = match tokio::time::timeout_at(deadline, bus.info(&k)).await {
                Ok(Ok(i)) => i,
                Ok(Err(_)) => continue,
                Err(_) => {
                    truncated = Some("deadline");
                    break;
                }
            };
            if ci.states.has(STATE_DEFUNCT) {
                continue;
            }
            // Applications and their top-level windows are listed even when
            // not showing; below that, hidden subtrees are skipped.
            if showing_only && depth >= 1 && !ci.states.has(STATE_SHOWING) {
                continue;
            }
            queue.push_back((k, ci, depth + 1, child_trail.clone()));
        }
        if truncated == Some("deadline") || truncated == Some("max_nodes") {
            break;
        }
    }
    Ok(Walk { visits, truncated })
}

pub async fn handle(
    bus: &dyn Bus,
    action: &str,
    raw: &[u8],
    deadline: Duration,
) -> Result<Value, A11yError> {
    let p = params(raw)?;
    match action {
        "a11y_status" => {
            let enabled = bus.enabled().await.ok();
            // without the Mac permission the list fails; status must say why
            let apps = match apps(bus).await {
                Err(_) if cfg!(target_os = "macos") && enabled == Some(false) => Vec::new(),
                r => r?,
            };
            let mut out = json!({
                "bus": true,
                "toolkit_accessibility": enabled,
                "applications": apps.len(),
            });
            if enabled == Some(false) {
                out["note"] = json!(if cfg!(target_os = "macos") {
                    "Vynkor needs the Accessibility permission: System Settings > Privacy & Security > Accessibility"
                } else {
                    "GTK 3 and Qt apps only expose their UI when toolkit accessibility is on (a11y_enable, then restart those apps); GTK 4, Chromium and Firefox register anyway"
                });
            }
            Ok(out)
        }
        "a11y_enable" => {
            let on = match p.get("enabled") {
                Some(Value::Bool(b)) => *b,
                None | Some(Value::Null) => true,
                _ => return Err(A11yError::BadParams("enabled must be a boolean".into())),
            };
            bus.set_enabled(on).await?;
            Ok(json!({
                "toolkit_accessibility": on,
                "note": if cfg!(target_os = "macos") {
                    "the permission is granted"
                } else {
                    "applications read this at startup; restart GTK 3/Qt apps to pick it up"
                },
            }))
        }
        "a11y_apps" => {
            let mut out = Vec::new();
            for (app, info) in apps(bus).await? {
                let mut windows = Vec::new();
                if let Ok(kids) = bus.children(&app).await {
                    for w in kids.into_iter().take(MAX_CHILDREN) {
                        if let Ok(wi) = bus.info(&w).await {
                            windows.push(json!({
                                "id": w.id(),
                                "name": clip(&wi.name),
                                "role": wi.role,
                                "active": wi.states.names().contains(&"active"),
                                "showing": wi.states.has(STATE_SHOWING),
                            }));
                        }
                    }
                }
                out.push(json!({ "id": app.id(), "name": info.name, "windows": windows }));
            }
            Ok(json!({ "count": out.len(), "applications": out }))
        }
        "a11y_tree" => {
            let from = start(bus, &p).await?;
            let depth = opt_u64(&p, "depth", 8, 20)?;
            let max_nodes = opt_u64(&p, "max_nodes", 300, 2000)? as usize;
            let showing_only = opt_bool(&p, "showing_only", true)?;
            let w = walk(
                bus,
                &from,
                depth,
                max_nodes,
                showing_only,
                Instant::now() + deadline,
                |_| true,
                max_nodes,
            )
            .await?;
            let nodes: Vec<Value> = w
                .visits
                .iter()
                .map(|v| {
                    let mut s = summary(&v.node, &v.info);
                    s["depth"] = json!(v.depth);
                    s
                })
                .collect();
            Ok(
                json!({ "root": from.id(), "count": nodes.len(), "nodes": nodes, "truncated": w.truncated }),
            )
        }
        "a11y_find" => {
            let name = opt_str(&p, "name")?.map(str::to_lowercase);
            let role = opt_str(&p, "role")?.map(str::to_lowercase);
            if name.is_none() && role.is_none() {
                return Err(A11yError::BadParams("give name and/or role".into()));
            }
            let from = start(bus, &p).await?;
            let limit = opt_u64(&p, "limit", 20, 200)? as usize;
            let showing_only = opt_bool(&p, "showing_only", true)?;
            let keep = |i: &NodeInfo| {
                name.as_ref()
                    .is_none_or(|n| i.name.to_lowercase().contains(n.as_str()))
                    && role
                        .as_ref()
                        .is_none_or(|r| i.role.to_lowercase().contains(r.as_str()))
            };
            let w = walk(
                bus,
                &from,
                20,
                3000,
                showing_only,
                Instant::now() + deadline,
                keep,
                limit,
            )
            .await?;
            let matches: Vec<Value> = w
                .visits
                .iter()
                .map(|v| {
                    let mut s = summary(&v.node, &v.info);
                    s["path"] = json!(v.trail.join(" > "));
                    s
                })
                .collect();
            Ok(json!({ "count": matches.len(), "matches": matches, "truncated": w.truncated }))
        }
        "a11y_read" => {
            let n = node_param(&p)?;
            let info = bus.info(&n).await?;
            let mut out = summary(&n, &info);
            out["description"] = json!(clip(&info.description));
            out["children"] = json!(info.child_count);
            out["interfaces"] = json!(info
                .interfaces
                .iter()
                .map(|i| i.trim_start_matches("org.a11y.atspi."))
                .collect::<Vec<_>>());
            if info.has_iface("Action") {
                out["actions"] = json!(bus.actions(&n).await.unwrap_or_default());
            }
            if info.has_iface("Text") {
                if let Ok((text, total)) = bus.text(&n, MAX_TEXT).await {
                    out["text"] = json!(text);
                    out["text_length"] = json!(total);
                    out["text_truncated"] = json!(total > MAX_TEXT);
                }
            }
            if info.has_iface("Value") {
                if let Ok(v) = bus.value(&n).await {
                    out["value"] = json!(v);
                }
            }
            Ok(out)
        }
        "a11y_focus" => {
            let n = node_param(&p)?;
            let info = bus.info(&n).await?;
            if !info.has_iface("Component") {
                return Err(A11yError::Unsupported(format!(
                    "{} ({}) can't take focus",
                    n.id(),
                    info.role
                )));
            }
            Ok(json!({ "id": n.id(), "focused": bus.grab_focus(&n).await? }))
        }
        "a11y_do" => {
            let n = node_param(&p)?;
            let info = bus.info(&n).await?;
            if !info.has_iface("Action") {
                return Err(A11yError::Unsupported(format!(
                    "{} ({}) has no actions",
                    n.id(),
                    info.role
                )));
            }
            let names = bus.actions(&n).await?;
            let index = match p.get("action") {
                None | Some(Value::Null) => 0,
                Some(Value::Number(i)) => i
                    .as_u64()
                    .map(|i| i as usize)
                    .ok_or_else(|| A11yError::BadParams("action index must be >= 0".into()))?,
                Some(Value::String(s)) => names
                    .iter()
                    .position(|a| a.eq_ignore_ascii_case(s))
                    .ok_or_else(|| {
                        A11yError::BadParams(format!(
                            "no action '{s}'; this node has: {}",
                            names.join(", ")
                        ))
                    })?,
                Some(_) => {
                    return Err(A11yError::BadParams(
                        "action must be a name or an index".into(),
                    ))
                }
            };
            let name = names.get(index).cloned().ok_or_else(|| {
                A11yError::BadParams(format!(
                    "action index {index} out of range; this node has: {}",
                    names.join(", ")
                ))
            })?;
            if !info.states.has(24) && !info.states.has(8) {
                return Err(A11yError::Failed(format!(
                    "{} is disabled",
                    clip(&info.name)
                )));
            }
            let done = bus.do_action(&n, index as i32).await?;
            Ok(json!({ "id": n.id(), "name": clip(&info.name), "action": name, "done": done }))
        }
        "a11y_set_text" => {
            let n = node_param(&p)?;
            let text = match p.get("text") {
                Some(Value::String(s)) if s.chars().count() <= MAX_SET_TEXT => s.as_str(),
                Some(Value::String(_)) => {
                    return Err(A11yError::BadParams(format!(
                        "text longer than {MAX_SET_TEXT} characters"
                    )))
                }
                _ => return Err(A11yError::BadParams("text is required".into())),
            };
            let info = bus.info(&n).await?;
            if !info.has_iface("EditableText") {
                return Err(A11yError::Unsupported(format!(
                    "{} ({}) is not an editable text field",
                    n.id(),
                    info.role
                )));
            }
            if info.states.names().contains(&"read_only") {
                return Err(A11yError::Failed(format!(
                    "{} is read-only",
                    clip(&info.name)
                )));
            }
            let ok = bus.set_text(&n, text).await?;
            Ok(
                json!({ "id": n.id(), "name": clip(&info.name), "set": ok, "length": text.chars().count() }),
            )
        }
        other => Err(A11yError::BadParams(format!("unknown action: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::fake::{FakeBus, FakeNode};
    use crate::model::States;

    fn st(bits: &[u32]) -> States {
        States(bits.iter().fold(0u64, |m, b| m | (1 << b)))
    }

    fn node(name: &str, role: &str, states: &[u32], ifaces: &[&str]) -> FakeNode {
        FakeNode {
            info: NodeInfo {
                name: name.into(),
                role: role.into(),
                states: st(states),
                interfaces: ifaces
                    .iter()
                    .map(|i| format!("org.a11y.atspi.{i}"))
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn r(path: &str) -> NodeRef {
        NodeRef::new(":1.9", format!("/org/a11y/atspi/accessible/{path}"))
    }

    /// root → Notes (app) → window → [panel → [Save button, entry], hidden panel → secret button]
    fn desktop() -> FakeBus {
        let b = FakeBus::default();
        let root = b.root();
        let mut rn = node("main", "desktop frame", &[], &[]);
        rn.children = vec![
            r("app"),
            NodeRef::new(":1.10", "/org/a11y/atspi/accessible/app"),
        ];
        b.add(&root, rn);
        let mut app = node("Notes", "application", &[], &[]);
        app.children = vec![r("win")];
        b.add(&r("app"), app);
        b.add(
            &NodeRef::new(":1.10", "/org/a11y/atspi/accessible/app"),
            node("Notes Helper", "application", &[], &[]),
        );
        let mut win = node("Untitled - Notes", "frame", &[1, 25, 30], &["Component"]);
        win.children = vec![r("panel"), r("hidden")];
        b.add(&r("win"), win);
        let mut panel = node("", "panel", &[25, 30], &[]);
        panel.children = vec![r("save"), r("entry"), r("dead")];
        b.add(&r("panel"), panel);
        let mut save = node(
            "Save",
            "push button",
            &[8, 24, 25, 30, 11],
            &["Action", "Component"],
        );
        save.actions = vec!["click".into()];
        b.add(&r("save"), save);
        let mut entry = node(
            "Title",
            "text",
            &[7, 8, 24, 25, 30],
            &["Text", "EditableText", "Component"],
        );
        entry.text = Some("hello".into());
        b.add(&r("entry"), entry);
        b.add(
            &r("dead"),
            node("Old", "push button", &[6, 25], &["Action"]),
        );
        let mut hidden = node("", "panel", &[30], &[]);
        hidden.children = vec![r("secret")];
        b.add(&r("hidden"), hidden);
        b.add(
            &r("secret"),
            node("Secret", "push button", &[8, 24], &["Action"]),
        );
        b
    }

    async fn run(b: &FakeBus, action: &str, p: Value) -> Result<Value, A11yError> {
        handle(b, action, p.to_string().as_bytes(), Duration::from_secs(2)).await
    }

    #[tokio::test]
    async fn status_and_enable() {
        let b = desktop();
        let s = run(&b, "a11y_status", json!({})).await.unwrap();
        assert_eq!(s["applications"], 2);
        assert_eq!(s["toolkit_accessibility"], false);
        assert!(s["note"].is_string());
        run(&b, "a11y_enable", json!({"enabled": true}))
            .await
            .unwrap();
        assert!(*b.enabled.lock().unwrap());
        assert!(run(&b, "a11y_status", json!({}))
            .await
            .unwrap()
            .get("note")
            .is_none());
    }

    #[tokio::test]
    async fn apps_and_app_lookup() {
        let b = desktop();
        let a = run(&b, "a11y_apps", json!({})).await.unwrap();
        assert_eq!(a["applications"][0]["name"], "Notes");
        assert_eq!(
            a["applications"][0]["windows"][0]["name"],
            "Untitled - Notes"
        );
        assert_eq!(a["applications"][0]["windows"][0]["active"], true);
        // exact name beats the substring match on "Notes Helper"
        let t = run(&b, "a11y_tree", json!({"app": "notes"})).await.unwrap();
        assert_eq!(t["root"], r("app").id());
        let e = run(&b, "a11y_tree", json!({"app": "note"}))
            .await
            .unwrap_err();
        assert!(matches!(e, A11yError::Ambiguous(_)), "{e}");
        let e = run(&b, "a11y_tree", json!({"app": "gimp"}))
            .await
            .unwrap_err();
        assert!(
            e.to_string().contains("applications: Notes, Notes Helper"),
            "{e}"
        );
        // window titles match when no application name does
        let t = run(&b, "a11y_tree", json!({"app": "untitled"}))
            .await
            .unwrap();
        assert_eq!(t["root"], r("win").id());
    }

    #[tokio::test]
    async fn tree_skips_hidden_and_defunct() {
        let b = desktop();
        let t = run(&b, "a11y_tree", json!({"app": "Notes"})).await.unwrap();
        let names: Vec<&str> = t["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Notes", "Untitled - Notes", "", "Save", "Title"]);
        assert!(t["truncated"].is_null());
        let all = run(
            &b,
            "a11y_tree",
            json!({"app": "Notes", "showing_only": false}),
        )
        .await
        .unwrap();
        assert!(all["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["name"] == "Secret"));
        let shallow = run(&b, "a11y_tree", json!({"app": "Notes", "depth": 1}))
            .await
            .unwrap();
        assert_eq!(shallow["count"], 2);
        let capped = run(&b, "a11y_tree", json!({"app": "Notes", "max_nodes": 3}))
            .await
            .unwrap();
        assert_eq!(capped["truncated"], "max_nodes");
    }

    #[tokio::test]
    async fn find_by_name_and_role_with_path() {
        let b = desktop();
        let f = run(&b, "a11y_find", json!({"app": "Notes", "role": "button"}))
            .await
            .unwrap();
        assert_eq!(f["count"], 1);
        assert_eq!(f["matches"][0]["name"], "Save");
        assert_eq!(f["matches"][0]["path"], "Notes > Untitled - Notes > panel");
        assert_eq!(f["matches"][0]["actionable"], true);
        let f = run(&b, "a11y_find", json!({"name": "title", "role": "text"}))
            .await
            .unwrap();
        assert_eq!(f["matches"][0]["editable_text"], true);
        assert!(run(&b, "a11y_find", json!({"app": "Notes"})).await.is_err());
    }

    #[tokio::test]
    async fn read_do_set_text_focus() {
        let b = desktop();
        let rd = run(&b, "a11y_read", json!({"node": r("entry").id()}))
            .await
            .unwrap();
        assert_eq!(rd["text"], "hello");
        assert_eq!(
            rd["interfaces"],
            json!(["Text", "EditableText", "Component"])
        );
        let d = run(&b, "a11y_do", json!({"node": r("save").id()}))
            .await
            .unwrap();
        assert_eq!(d["action"], "click");
        let d = run(
            &b,
            "a11y_do",
            json!({"node": r("save").id(), "action": "CLICK"}),
        )
        .await
        .unwrap();
        assert_eq!(d["done"], true);
        let e = run(
            &b,
            "a11y_do",
            json!({"node": r("save").id(), "action": "explode"}),
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("this node has: click"), "{e}");
        let e = run(&b, "a11y_do", json!({"node": r("entry").id()}))
            .await
            .unwrap_err();
        assert!(matches!(e, A11yError::Unsupported(_)));
        run(
            &b,
            "a11y_set_text",
            json!({"node": r("entry").id(), "text": "new title"}),
        )
        .await
        .unwrap();
        let rd = run(&b, "a11y_read", json!({"node": r("entry").id()}))
            .await
            .unwrap();
        assert_eq!(rd["text"], "new title");
        assert!(run(
            &b,
            "a11y_set_text",
            json!({"node": r("save").id(), "text": "x"})
        )
        .await
        .is_err());
        run(&b, "a11y_focus", json!({"node": r("save").id()}))
            .await
            .unwrap();
        let done = b.done.lock().unwrap().clone();
        assert_eq!(
            done.iter().map(|(_, a)| a.as_str()).collect::<Vec<_>>(),
            ["click", "click", "set_text:new title", "focus"]
        );
        let e = run(&b, "a11y_read", json!({"node": "nope"}))
            .await
            .unwrap_err();
        assert!(matches!(e, A11yError::BadParams(_)));
        let e = run(&b, "a11y_read", json!({"node": r("gone").id()}))
            .await
            .unwrap_err();
        assert!(matches!(e, A11yError::Gone(_)));
    }

    #[tokio::test]
    async fn disabled_buttons_are_not_pressed() {
        let b = desktop();
        let mut off = node("Send", "push button", &[25], &["Action"]);
        off.actions = vec!["click".into()];
        b.add(&r("off"), off);
        let e = run(&b, "a11y_do", json!({"node": r("off").id()}))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("disabled"), "{e}");
        assert!(b.done.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_app_truncates_the_walk() {
        let b = desktop();
        b.slow.lock().unwrap().push(r("panel"));
        let t = run(&b, "a11y_tree", json!({"app": "Notes"})).await.unwrap();
        assert_eq!(t["truncated"], "deadline");
        assert_eq!(t["count"], 2);
    }
}
