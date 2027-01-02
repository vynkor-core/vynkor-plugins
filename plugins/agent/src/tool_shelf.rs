//! Tools the model sees by name only until it asks for them.
//!
//! Every declared tool costs its whole schema on every request. A goal gets
//! the tools nearest to it in full; the rest, and big ones that are not among
//! the very nearest, go as a list of names. `tool_open` declares the ones the
//! model asks for from the next step on, so a tool the filter missed is one
//! step away instead of out of reach.
//!
//! Providers cache a request by its unchanged beginning, so what does not
//! depend on the goal goes first: every tool's name in the system message, then
//! the tools of `AGENT_PLUGIN_CORE_TOOLS` in the operator's order and `tool_open`.
//! Only the tools picked for the goal come after.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::engine::{suggest_tools, MAX_NATIVE_TOOLS};
use crate::llm;
use crate::store::GoalDoc;
use crate::tools::{Catalog, ToolSpec};

pub const TOOL_OPEN: &str = "tool_open";
const ENV: &str = "AGENT_PLUGIN_TOOL_OPEN";
/// Tools every goal gets in full, comma-separated: the ones used most.
const CORE_ENV: &str = "AGENT_PLUGIN_CORE_TOOLS";

/// Declared at the start; the rest up to [`MAX_NATIVE_TOOLS`] is for opening.
const START_MAX: usize = 48;
/// A tool of this many characters is big (a typical one takes about 400).
const BIG_CHARS: usize = 900;
/// A big tool still goes in full when it is among this many nearest: opening
/// it would cost a whole extra round to the model.
const BIG_NEAREST: usize = 5;
/// A catalog of this many characters goes whole.
const SMALL: usize = 9_000;
/// Most tools one call opens.
const OPEN_MAX: usize = 8;

/// Not set: on for a model of a service, where every request is paid for and a
/// model copes with one more tool; off for one on this computer.
pub fn enabled() -> bool {
    match std::env::var(ENV) {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "on" | "true" | "1" | "yes"
        ),
        Err(_) => llm::hosted_model(),
    }
}

/// Is it worth closing anything of `all`? So few tools cost less than the list of
/// names and a request to open one.
pub fn wanted(all: &Catalog) -> bool {
    enabled() && (std::env::var(ENV).is_ok() || all.tools.iter().map(size).sum::<usize>() > SMALL)
}

pub fn core() -> Vec<String> {
    match std::env::var(CORE_ENV) {
        Ok(v) => names_of(&json!({"names": v})),
        Err(_) => crate::tool_words::CORE.map(String::from).to_vec(),
    }
}

fn size(t: &ToolSpec) -> usize {
    t.name.len() + t.description.chars().count() + llm::native_schema(t).to_string().chars().count()
}

/// Split the chosen tools (nearest first) into the ones declared in full, the
/// `core` ones ahead, and the names of everything else the operator allows.
pub fn split(chosen: Catalog, all: &Catalog, core: &[String]) -> (Catalog, Vec<String>) {
    let mut open = chosen;
    let mut place = 0;
    open.tools.retain(|t| {
        place += 1;
        place <= BIG_NEAREST || size(t) < BIG_CHARS
    });
    open.tools.retain(|t| !core.contains(&t.name));
    let mut tools: Vec<ToolSpec> = core.iter().filter_map(|n| all.get(n)).cloned().collect();
    tools.append(&mut open.tools);
    open.tools = tools;
    open.tools.truncate(START_MAX);
    let closed = all
        .tools
        .iter()
        .filter(|t| open.get(&t.name).is_none())
        .map(|t| t.name.clone())
        .collect();
    (open, closed)
}

/// The tools each conversation was given, by session, exactly as they were sent.
#[derive(Debug, Default)]
pub struct Shelves(std::sync::Mutex<std::collections::HashMap<String, (i64, Vec<Value>)>>);

const SHELVES_MAX: usize = 32;

impl Shelves {
    /// What `doc` has now.
    pub fn note(&self, doc: &GoalDoc) {
        let (Some(session), Some(tools)) = (&doc.session_id, &doc.native_tools) else {
            return;
        };
        if tools.is_empty() {
            return;
        }
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(session.clone(), (crate::store::now_ms(), tools.clone()));
        if map.len() > SHELVES_MAX {
            let oldest = map.iter().min_by_key(|(_, (at, _))| *at);
            if let Some(k) = oldest.map(|(k, _)| k.clone()) {
                map.remove(&k);
            }
        }
    }

    /// A conversation keeps the tools it had, word for word and in their places,
    /// and what `next` has besides goes after them: a changed list is a new
    /// beginning, paid for in full together with the history behind it. A few
    /// tools too many cost next to nothing. `next` as it is when they do not fit
    /// any more.
    pub fn keep(&self, session: Option<&str>, next: Vec<Value>, all: &Catalog) -> Vec<Value> {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, before)) = session.and_then(|s| map.get(s)) else {
            return next;
        };
        let name = |t: &Value| t["name"].as_str().unwrap_or_default().to_string();
        let given: BTreeMap<String, &Value> = next.iter().map(|t| (name(t), t)).collect();
        let mut tools = Vec::new();
        for t in before {
            let n = name(t);
            if all.get(&n).is_some() {
                tools.push(t.clone());
            } else if let Some(now) = given.get(&n) {
                // the agent's own, not in the catalog: what they say now counts
                tools.push((*now).clone());
            }
        }
        let had: std::collections::BTreeSet<String> = tools.iter().map(name).collect();
        tools.extend(next.iter().filter(|t| !had.contains(&name(t))).cloned());
        if tools.len() > START_MAX {
            return next;
        }
        tools
    }
}

/// `tool_open` itself, in `ai`'s `tools` shape.
pub fn spec() -> Value {
    json!({
        "name": TOOL_OPEN,
        "description": "Get closed tools ready for use: their descriptions and parameters arrive with the next step. Changes nothing else.",
        "input_schema": {
            "type": "object",
            "properties": {"names": {
                "type": "array",
                "items": {"type": "string"},
                "description": format!("exact names from the list of closed tools, at most {OPEN_MAX}"),
            }},
            "required": ["names"],
        },
    })
}

/// `tools` in the order they are sent: the core ones, `tool_open`, the rest.
pub fn arrange(mut tools: Vec<Value>, core: &[String]) -> Vec<Value> {
    let place = |t: &Value| {
        let name = t["name"].as_str().unwrap_or_default();
        core.iter().position(|c| c == name).unwrap_or(core.len())
    };
    // stable: the rest keep the order they came in
    tools.sort_by_key(place);
    let after = tools.iter().filter(|t| place(t) < core.len()).count();
    tools.insert(after, spec());
    tools
}

/// What the model is told about the tools it has no parameters of. The same
/// for every goal: it names all of them, declared or not.
pub fn note(all: &Catalog) -> String {
    format!(
        "All tools by name ([group] labels are not names):\n{}\n\
         Only some of them are declared with their parameters. When none of the declared tools \
         does what is asked, call {TOOL_OPEN} with the names you need from this list, then call \
         them. Do it at once, without telling the user, and never say something is impossible \
         while a tool for it is in this list.",
        llm::catalog_groups_overview(all)
    )
}

pub fn declared(doc: &GoalDoc, name: &str) -> bool {
    doc.native_tools
        .as_ref()
        .is_some_and(|tools| tools.iter().any(|t| t["name"].as_str() == Some(name)))
}

pub fn offered(doc: &GoalDoc) -> bool {
    declared(doc, TOOL_OPEN)
}

/// Allowed, but the model has not been given its parameters.
pub fn is_closed(doc: &GoalDoc, all: &Catalog, name: &str) -> bool {
    offered(doc) && all.get(name).is_some() && !declared(doc, name)
}

pub fn names_of(params: &Value) -> Vec<String> {
    match &params["names"] {
        Value::Array(a) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Value::String(s) => s
            .split(',')
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// Declare `names` from the next step on. Only tools of `all`, the operator's
/// own list, can be opened. Returns what to tell the model.
pub fn open(doc: &mut GoalDoc, all: &Catalog, names: &[String]) -> String {
    let mut said: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (i, name) in names.iter().enumerate() {
        let (what, text) = if declared(doc, name) {
            ("Ready, call them now", name.clone())
        } else if let Some(tool) = all.get(name) {
            let tools = doc.native_tools.get_or_insert_with(Vec::new);
            if i >= OPEN_MAX || tools.len() >= MAX_NATIVE_TOOLS {
                ("Not opened, too many at once", name.clone())
            } else {
                tools.push(json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": llm::native_schema(tool),
                }));
                // without native tools the parameters have to be spelled out
                let text = if doc.native_tools_disabled {
                    format!("{name} {}", llm::native_schema(tool))
                } else {
                    name.clone()
                };
                ("Ready, call them now", text)
            }
        } else {
            let near = suggest_tools(all, name);
            let hint = if near.is_empty() {
                String::new()
            } else {
                format!(" (similar: {})", near.join(", "))
            };
            ("No such tool", format!("{name}{hint}"))
        };
        said.entry(what).or_default().push(text);
    }
    if said.is_empty() {
        return "No names given: pass exact names from the list of closed tools.".into();
    }
    said.iter()
        .map(|(what, names)| format!("{what}: {}.", names.join(", ")))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, chars: usize) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: "d".repeat(chars),
            parameters: Value::Null,
            requires_confirmation: false,
            risk: String::new(),
            timeout_ms: 1000,
            cooldown_ms: 0,
            max_per_goal: 0,
            source: crate::tools::Source::Kernel,
        }
    }

    fn catalog(tools: Vec<ToolSpec>) -> Catalog {
        Catalog {
            tools,
            allowed_actions: Vec::new(),
            tools_file_set: false,
        }
    }

    #[test]
    fn a_big_tool_is_declared_only_when_it_is_among_the_nearest() {
        let mut tools = vec![tool("near_big", 2000)];
        tools.extend((0..6).map(|i| tool(&format!("small_{i}"), 100)));
        tools.push(tool("far_big", 2000));
        let chosen = catalog(tools.clone());
        tools.push(tool("not_chosen", 100));
        let (open, closed) = split(chosen, &catalog(tools), &[]);
        assert!(open.get("near_big").is_some());
        assert_eq!(closed, ["far_big", "not_chosen"]);
    }

    #[test]
    fn the_start_leaves_room_for_opening() {
        let tools: Vec<_> = (0..100).map(|i| tool(&format!("t_{i}"), 10)).collect();
        let (open, closed) = split(catalog(tools.clone()), &catalog(tools), &[]);
        assert_eq!(open.tools.len(), START_MAX);
        assert_eq!(open.tools.len() + closed.len(), 100);
        assert_eq!(open.tools[0].name, "t_0", "the nearest stay");
    }

    #[test]
    fn what_does_not_depend_on_the_goal_goes_first() {
        let all = catalog(["a", "b", "c", "d", "e"].map(|n| tool(n, 2000)).to_vec());
        let core = ["d".to_string(), "gone".to_string(), "b".to_string()];
        let names = |picked: &[&str]| {
            let chosen = catalog(picked.iter().map(|n| all.get(n).unwrap().clone()).collect());
            let (open, closed) = split(chosen, &all, &core);
            assert_eq!(open.tools.len() + closed.len(), 5);
            arrange(llm::catalog_tools_param(&open), &core)
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&["a", "b"]), ["d", "b", TOOL_OPEN, "a"]);
        assert_eq!(names(&["e", "c"]), ["d", "b", TOOL_OPEN, "c", "e"]);
    }

    #[test]
    fn names_come_as_a_list_or_as_text() {
        assert_eq!(names_of(&json!({"names": ["a", "b"]})), ["a", "b"]);
        assert_eq!(names_of(&json!({"names": "a, b"})), ["a", "b"]);
        assert!(names_of(&json!({})).is_empty());
    }

    #[test]
    fn a_conversation_keeps_its_tools_in_place() {
        let all = catalog((0..60).map(|i| tool(&format!("t{i}"), 50)).collect());
        let core = ["t0".to_string()];
        let sent = |names: &[&str]| {
            let picked = names.iter().map(|n| all.get(n).unwrap().clone()).collect();
            arrange(llm::catalog_tools_param(&catalog(picked)), &core)
        };
        let names = |tools: &[Value]| {
            let all: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
            all.join(" ")
        };
        let shelves = Shelves::default();
        let mut doc = crate::store::tests::sample("running");
        doc.session_id = Some("S".into());
        let mut first = shelves.keep(Some("S"), sent(&["t0", "t5"]), &all);
        assert_eq!(names(&first), "t0 tool_open t5");
        // the parameters shown differ from goal to goal: the ones sent stay
        first[2]["description"] = "as it was sent".into();
        doc.native_tools = Some(first.clone());
        shelves.note(&doc);
        let next = shelves.keep(Some("S"), sent(&["t0", "t3", "t5"]), &all);
        assert_eq!(names(&next), "t0 tool_open t5 t3");
        assert_eq!(next[..3], first[..]);
        // another conversation starts with its own
        let other = shelves.keep(Some("X"), sent(&["t0", "t3"]), &all);
        assert_eq!(names(&other), "t0 tool_open t3");
        // a tool that was taken away is not offered again
        let less = catalog(all.tools[..5].to_vec());
        let kept = shelves.keep(Some("S"), sent(&["t0", "t3"]), &less);
        assert_eq!(names(&kept), "t0 tool_open t3");
        // too many: afresh
        doc.native_tools = Some(llm::catalog_tools_param(&catalog(all.tools[..48].to_vec())));
        shelves.note(&doc);
        let afresh = shelves.keep(Some("S"), sent(&["t0", "t55"]), &all);
        assert_eq!(names(&afresh), "t0 tool_open t55");
    }
}
