//! The goal loop: model reply → tool dispatch → observation → repeat,
//! bounded by `max_steps`, persisted to `database` after every mutation.
//!
//! Safety rails:
//! - only tools in the operator's [`Catalog`] are ever dispatched;
//! - tools marked `requires_confirmation` halt the loop in
//!   `needs_confirmation` instead of running (D-09 spirit — the human
//!   approves via `goal_resume`, the engine never self-confirms);
//! - tool results and the transcript are size-capped so one chatty plugin
//!   can't blow the context or the storage document.

use serde_json::{json, Value};

use crate::device_tools;
use crate::llm::{self, Reply};
use crate::memory;
use crate::recall::{self, QueryVec};
use crate::routines;
use crate::sessions::TraceRec;
use crate::smalltalk;
use crate::store::{
    self, Db, GoalDoc, StepRec, Turn, STATUS_COMPLETED, STATUS_ERROR, STATUS_MAX_STEPS,
    STATUS_NEEDS_CONFIRMATION,
};
use crate::tool_shelf;
use crate::tools::Catalog;
use crate::watchdog;
use crate::{Config, Rpc};

/// Cap on a single tool result fed back into the transcript (chars).
const OBSERVATION_MAX: usize = 8192;
/// Cap on the whole persisted transcript (chars) — guards both the LLM
/// context window and the `database` document size.
const TRANSCRIPT_MAX_CHARS: usize = 262_144;
pub(crate) const TOOLS_COLLECTION: &str = "agent-tools";
const EMBEDDING_FILTER_ENV: &str = "AGENT_PLUGIN_EMBEDDING_FILTER";
/// How many nearest tools the embedding filter asks `vector-db` for. The
/// historical 35 keeps most of a ~40-tool catalog, i.e. barely filters;
/// operators with a large catalog want ~10-15.
const EMBED_TOP_K_ENV: &str = "AGENT_PLUGIN_EMBED_TOP_K";
const DEFAULT_EMBED_TOP_K: u32 = 35;
/// Cosine floor below which a nearest tool is dropped anyway.
const EMBED_MIN_SCORE_ENV: &str = "AGENT_PLUGIN_EMBED_MIN_SCORE";
const DEFAULT_EMBED_MIN_SCORE: f64 = 0.35;
/// Optional JSON object `{"tool_name": "extra words"}`. The words are added to
/// the text a tool is embedded from and never sent to the model, so a tool
/// described in English can still be found by a Russian goal without paying
/// tokens for the Russian phrases on every step. Re-read on every goal.
const EMBED_HINTS_FILE_ENV: &str = "AGENT_PLUGIN_EMBED_HINTS_FILE";

/// Below 3 the filter falls back to the keyword catalog anyway.
fn parse_top_k(raw: Option<&str>) -> u32 {
    raw.and_then(|s| s.trim().parse::<u32>().ok())
        .map(|k| k.clamp(3, 200))
        .unwrap_or(DEFAULT_EMBED_TOP_K)
}

fn parse_min_score(raw: Option<&str>) -> f64 {
    raw.and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|f| (0.0..=1.0).contains(f))
        .unwrap_or(DEFAULT_EMBED_MIN_SCORE)
}

#[allow(clippy::match_like_matches_macro)]
pub(crate) fn embedding_filter_enabled() -> bool {
    if cfg!(test) {
        return false;
    }
    matches!(
        std::env::var(EMBEDDING_FILTER_ENV)
            .unwrap_or_else(|_| "off".into())
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "on" | "true" | "1" | "yes"
    )
}

pub(crate) fn embed_hints() -> std::collections::BTreeMap<String, String> {
    let Some(path) = std::env::var(EMBED_HINTS_FILE_ENV)
        .ok()
        .filter(|p| !p.trim().is_empty())
    else {
        return Default::default();
    };
    match std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|raw| serde_json::from_str(&raw).map_err(|e| e.to_string()))
    {
        Ok(map) => map,
        Err(e) => {
            eprintln!("[agent] embed hints file {path} unusable: {e}");
            Default::default()
        }
    }
}

/// What a tool is embedded from: name, description and the operator's hint.
pub(crate) fn embed_text(
    tool: &crate::tools::ToolSpec,
    hints: &std::collections::BTreeMap<String, String>,
) -> String {
    match hints.get(&tool.name).filter(|h| !h.trim().is_empty()) {
        Some(hint) => format!("{} — {} {}", tool.name, tool.description, hint.trim()),
        None => format!("{} — {}", tool.name, tool.description),
    }
}

async fn embedding_filtered_catalog(
    rpc: &Rpc,
    catalog: &Catalog,
    goal: &str,
    query: Option<&QueryVec>,
) -> Option<Catalog> {
    if !embedding_filter_enabled() || goal.trim().is_empty() {
        return None;
    }
    if !crate::tool_index::ready(rpc, catalog).await {
        eprintln!("[agent] embedding filter: the tool index is still being built");
        return None;
    }
    let resp = recall::vec_query(
        rpc,
        TOOLS_COLLECTION,
        query,
        goal,
        parse_top_k(std::env::var(EMBED_TOP_K_ENV).ok().as_deref()),
        10000,
    )
    .await;
    let results = match resp {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[agent] embedding vec_query failed: {e}");
            return None;
        }
    };
    let min_score = parse_min_score(std::env::var(EMBED_MIN_SCORE_ENV).ok().as_deref());
    // Scores are what top_k / min_score / the small-family padding get tuned
    // against, so they are logged next to the names.
    let scored: Vec<String> = results
        .get("results")
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|o| {
                    let id = o.get("id").and_then(|i| i.as_str())?;
                    let score = o.get("score").and_then(|s| s.as_f64()).unwrap_or(0.0);
                    Some(format!("{id}:{score:.2}"))
                })
                .collect()
        })
        .unwrap_or_default();
    eprintln!("[agent] embedding scores: {}", scored.join(" "));
    let hits: Vec<String> = results
        .get("results")
        .and_then(|r| r.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|o| {
                    let score = o.get("score").and_then(|s| s.as_f64()).unwrap_or(0.0);
                    if score < min_score {
                        return None;
                    }
                    o.get("id").and_then(|i| i.as_str()).map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    if hits.len() < 3 {
        // an emptied store answers with nothing: look again next time
        crate::tool_index::forget();
        return None;
    }
    let rank = |name: &str| hits.iter().position(|h| h == name).unwrap_or(usize::MAX);
    let hit_set = with_small_families(catalog, hits.iter().cloned().collect());
    let mut filtered: Vec<_> = catalog
        .tools
        .iter()
        .filter(|t| hit_set.contains(&t.name))
        .cloned()
        .collect();
    // nearest first: what does not fit is cut from the end
    filtered.sort_by_key(|t| rank(&t.name));
    if filtered.len() < 3 {
        return None;
    }
    Some(Catalog {
        tools: filtered,
        allowed_actions: catalog.allowed_actions.clone(),
        tools_file_set: catalog.tools_file_set,
    })
}

async fn effective_catalog(
    rpc: &Rpc,
    catalog: &Catalog,
    goal: &str,
    context: &str,
    query: Option<&QueryVec>,
    by_name: bool,
) -> Catalog {
    if let Some(emb) = embedding_filtered_catalog(rpc, catalog, goal, query).await {
        eprintln!(
            "[agent] embedding filter: {} -> {} tools",
            catalog.tools.len(),
            emb.tools.len()
        );
        return cap_native_tools(emb, goal);
    }
    if by_name {
        // what the words miss the model opens by name
        let picked = crate::tool_words::pick(catalog, goal);
        // "and the other one?" has its subject in what was said before
        return if picked.tools.is_empty() {
            crate::tool_words::pick(catalog, context)
        } else {
            picked
        };
    }
    cap_native_tools(llm::filtered_catalog(catalog, goal, context), goal)
}

/// Name prefix before the first `_`: `launch`, `launch_list` and
/// `launch_providers` are one plugin's family.
fn family(name: &str) -> &str {
    name.split('_').next().unwrap_or(name)
}

/// Families this small come whole: the filter picked `launch` without
/// `launch_list`, and the model called `launch {"providers": []}` (the
/// list call's params under the launch name) for "what can you launch?".
const SMALL_FAMILY: usize = 5;

fn with_small_families(
    catalog: &Catalog,
    mut hits: std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    let mut sizes: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for t in &catalog.tools {
        *sizes.entry(family(&t.name)).or_default() += 1;
    }
    let picked: std::collections::HashSet<String> =
        hits.iter().map(|h| family(h).to_string()).collect();
    for t in &catalog.tools {
        let f = family(&t.name);
        if picked.contains(f) && sizes[f] <= SMALL_FAMILY {
            hits.insert(t.name.clone());
        }
    }
    hits
}

/// Required params the call left out, per the tool's JSON Schema.
fn snapshot_matches_live(doc: &GoalDoc, spec: &crate::tools::ToolSpec) -> bool {
    let schema = llm::native_schema(spec);
    doc.native_tools.as_ref().is_some_and(|tools| {
        tools.iter().any(|tool| {
            tool["name"].as_str() == Some(spec.name.as_str()) && tool["input_schema"] == schema
        })
    })
}

fn missing_required(spec: &crate::tools::ToolSpec, params: &Value) -> Vec<String> {
    spec.parameters
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|k| params.get(k).is_none_or(Value::is_null))
        .map(str::to_string)
        .collect()
}

/// Logged loudly and sent as a desktop notification, detached: an alert
/// must never hold up or fail the goal that tripped it.
fn raise_token_alert(rpc: &Rpc, alert: String) {
    eprintln!("[agent] TOKEN ALERT: {alert}");
    let rpc = rpc.clone();
    tokio::spawn(async move {
        let params = json!({"message": alert, "app_name": "vynkor-agent"});
        if let Err(e) = rpc.call("notify_send", params, 5_000).await {
            eprintln!("[agent] token alert notify_send failed: {e}");
        }
    });
}

/// Real tool names sharing a name part with a guessed one, best first: the
/// model invents `system_info` for `sys_info` when the filter missed it.
/// Parts match when one is a prefix of the other ("sys" ~ "system").
pub(crate) fn suggest_tools<'a>(catalog: &'a Catalog, guess: &str) -> Vec<&'a str> {
    fn parts(s: &str) -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|p| p.len() >= 3)
            .map(str::to_string)
            .collect()
    }
    let wanted = parts(guess);
    let mut scored: Vec<(usize, &str)> = catalog
        .tools
        .iter()
        .map(|t| {
            let have = parts(&t.name);
            let hits = wanted
                .iter()
                .filter(|w| {
                    have.iter()
                        .any(|h| h.starts_with(w.as_str()) || w.starts_with(h.as_str()))
                })
                .count();
            (hits, t.name.as_str())
        })
        .filter(|(hits, _)| *hits > 0)
        .collect();
    scored.sort_by_key(|(hits, _)| std::cmp::Reverse(*hits));
    scored.into_iter().take(8).map(|(_, n)| n).collect()
}

/// Unknown-tool replies in a row before the model loses its tools. Live,
/// "free disk space?" (no such tool exists) burned six invented names and
/// ~32k tokens before giving up; after two misses the next turn goes out
/// without tools so the model has to answer in words.
const UNKNOWN_TOOL_LIMIT: usize = 2;

/// Trailing run of `unknown_tool` steps: any other step breaks the streak.
fn unknown_tool_streak(steps: &[StepRec]) -> usize {
    steps
        .iter()
        .rev()
        .take_while(|s| s.kind == "unknown_tool")
        .count()
}

/// The ai plugin rejects more than this many native tools.
pub(crate) const MAX_NATIVE_TOOLS: usize = 64;

/// Without the embedding filter the keyword filter keeps every tool it does
/// not recognise (106 live), the provider rejects them all, and the goal
/// degrades to the text protocol with the full catalog: ~22k prompt tokens
/// a step instead of ~5k, unnoticed for a month while the filter was broken.
/// Keep the tools whose name or description shares the most words with the
/// goal instead.
pub(crate) fn cap_native_tools(mut catalog: Catalog, goal: &str) -> Catalog {
    if catalog.tools.len() <= MAX_NATIVE_TOOLS {
        return catalog;
    }
    let stems: Vec<String> = crate::smalltalk::normalize(goal)
        .split(' ')
        .filter(|w| w.chars().count() >= 4)
        .map(|w| w.chars().take(5).collect())
        .collect();
    let score = |t: &crate::tools::ToolSpec| {
        let hay = format!("{} {}", t.name, t.description)
            .to_lowercase()
            .replace('ё', "е");
        stems.iter().filter(|s| hay.contains(s.as_str())).count()
    };
    let before = catalog.tools.len();
    // stable: equal scores keep catalog order
    catalog.tools.sort_by_key(|t| std::cmp::Reverse(score(t)));
    catalog.tools.truncate(MAX_NATIVE_TOOLS);
    eprintln!("[agent] embedding filter unavailable: capped {before} -> {MAX_NATIVE_TOOLS} tools by keyword");
    catalog
}

/// History as one string for tool filtering (questions and answers).
fn history_text(history: &[(String, String)]) -> String {
    history
        .iter()
        .map(|(q, a)| format!("{q} {a}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Text the tool filter looks at besides the goal: session history when
/// there is any, else the caller's `context`.
fn catalog_hint(doc: &GoalDoc) -> String {
    if doc.history_hint.is_empty() {
        doc.context.clone()
    } else {
        doc.history_hint.clone()
    }
}

/// Insert prior (question, answer) pairs between the role message
/// (index 0) and the goal as separate messages, never inside the persona
/// text. The first question is folded into message 0 so the roles
/// alternate (`user, assistant, user, ..., user goal`): `ai` does not merge
/// consecutive same-role messages for providers that reject them.
fn weave_history(transcript: &mut Vec<Turn>, history: Vec<(String, String)>) {
    if history.is_empty() || transcript.is_empty() {
        return;
    }
    let mut woven = Vec::new();
    for (i, (q, a)) in history.into_iter().enumerate() {
        if i == 0 && transcript[0].role != "system" {
            transcript[0].content = format!(
                "{}\n\n---\n[EARLIER IN THIS CONVERSATION]\n{q}",
                transcript[0].content
            );
        } else {
            woven.push(Turn::text("user", q));
        }
        woven.push(Turn::text("assistant", a));
    }
    transcript.splice(1..1, woven);
}

pub enum Entry {
    /// Fresh goal: seed the transcript from goal + catalog. `history` is
    /// the session's prior (question, answer) pairs, oldest first; when
    /// non-empty it replaces the caller's `context` (never both).
    Fresh {
        history: Vec<(String, String)>,
        query: Option<QueryVec>,
    },
    /// Resumed after approval: dispatch the pending confirmation first.
    ApprovedResume,
    Recovered,
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        // Spelled out: a bare "[truncated]" launch_list cut at "L" made the
        // model answer "Telegram is not installed".
        let cut: String = s.chars().take(max).collect();
        let total = s.chars().count();
        format!(
            "{cut}…[truncated: {max} of {total} chars shown. The rest is NOT shown, so do not \
             conclude anything is missing; call again with a narrower query or filter]"
        )
    }
}

fn push_turn(doc: &mut GoalDoc, role: &str, content: String) -> Result<(), String> {
    doc.transcript.push(Turn::text(role, content));
    check_budget(doc)
}

fn push_tool_result(doc: &mut GoalDoc, content: String) -> Result<(), String> {
    let mut turn = Turn::text("user", content);
    if let Some(call) = doc.pending_calls.pop_front() {
        turn.role = "tool".into();
        turn.tool_call_id = Some(call.id);
    }
    doc.transcript.push(turn);
    check_budget(doc)
}

fn queue_native_calls(
    doc: &mut GoalDoc,
    outcome: llm::ChatOutcome,
    tools: &[Value],
) -> Result<(), String> {
    let mut ids: std::collections::HashSet<_> = doc
        .transcript
        .iter()
        .flat_map(|turn| turn.tool_calls.iter().map(|call| call.id.as_str()))
        .collect();
    if outcome
        .tool_calls
        .iter()
        .any(|call| call.id.is_empty() || call.name.is_empty() || !ids.insert(&call.id))
    {
        return Err("provider returned missing or duplicate native tool call identifiers".into());
    }
    let mut turn = Turn::text("assistant", outcome.content);
    turn.tool_calls = outcome.tool_calls;
    // A call outside the advertised set still needs a paired result, but
    // must not bypass the active tool selection or permission checks.
    doc.pending_calls = turn
        .tool_calls
        .iter()
        .cloned()
        .map(|mut call| {
            if !tools
                .iter()
                .any(|tool| tool["name"].as_str() == Some(&call.name))
            {
                call.arguments_json.clear();
            }
            call
        })
        .collect();
    doc.transcript.push(turn);
    check_budget(doc)
}

fn check_budget(doc: &GoalDoc) -> Result<(), String> {
    let total: usize = doc
        .transcript
        .iter()
        .map(|t| {
            t.content.chars().count()
                + t.tool_calls
                    .iter()
                    .map(|call| call.arguments_json.len() + call.id.len() + call.name.len())
                    .sum::<usize>()
        })
        .sum();
    if total > TRANSCRIPT_MAX_CHARS {
        return Err(format!(
            "transcript budget exceeded ({total} > {TRANSCRIPT_MAX_CHARS} chars); \
             start a new goal with narrower scope"
        ));
    }
    Ok(())
}

pub(crate) async fn persist(db: &Db, doc: &mut GoalDoc) -> Result<(), String> {
    doc.updated_at_ms = store::now_ms();
    if doc.is_terminal() {
        // raw tool output is only needed while the goal can still take a step
        crate::sessions::redact_goal(doc);
    }
    db.put(doc).await?;
    publish_step(db.rpc(), doc);
    Ok(())
}

/// `plugin.agent.step`: the goal's latest step after every persist, so UIs
/// can show progress. `n` lets consumers drop repeats.
fn publish_step(rpc: &Rpc, doc: &GoalDoc) {
    let last = doc.steps.last();
    let mut payload = json!({
        "id": doc.id,
        "status": doc.status,
        "n": last.map(|s| s.n).unwrap_or(0),
        "kind": last.map(|s| s.kind.as_str()).unwrap_or(""),
    });
    if let Some(tool) = last
        .and_then(|s| s.detail.get("tool"))
        .and_then(Value::as_str)
    {
        payload["tool"] = json!(tool);
    }
    rpc.publish("step", payload);
}

pub(crate) fn next_step(doc: &mut GoalDoc, kind: &str, detail: Value) {
    let n = doc.steps.iter().map(|s| s.n).max().unwrap_or(0) + 1;
    doc.steps.push(StepRec {
        n,
        kind: kind.to_string(),
        detail,
    });
}

fn is_retryable_device_error(err: &str) -> bool {
    err.contains("unknown target")
        || err.contains("not registered")
        || err.contains("no live connection")
}

fn is_device_target(name: &str) -> bool {
    name.starts_with("dev-") && name.contains('.')
}

/// Dispatch one tool call and append the observation turn.
pub(crate) async fn dispatch_and_observe(
    rpc: &Rpc,
    doc: &mut GoalDoc,
    spec_timeout_ms: u32,
    name: &str,
    params: Value,
) -> Result<bool, String> {
    Ok(
        dispatch_observe_value(rpc, doc, spec_timeout_ms, name, params)
            .await?
            .is_some(),
    )
}

/// [`dispatch_and_observe`] that also hands back the tool's result on
/// success (`None` on a tool error), for answer templates.
pub(crate) async fn dispatch_observe_value(
    rpc: &Rpc,
    doc: &mut GoalDoc,
    spec_timeout_ms: u32,
    name: &str,
    params: Value,
) -> Result<Option<Value>, String> {
    let started = std::time::Instant::now();
    if let Some(snapshot) = crate::param_usage::record(name, &params) {
        crate::param_usage::save(rpc, 5_000, snapshot);
    }
    let sent = crate::named::attach(name, crate::clock::to_ms(&params), &doc.named);
    let again = sent.clone();
    let mut outcome = rpc.call(name, sent, spec_timeout_ms).await;
    if outcome.is_err() && is_device_target(name) {
        let err = outcome.as_ref().err().unwrap().to_string();
        if is_retryable_device_error(&err) {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            outcome = rpc.call(name, again, spec_timeout_ms).await;
        }
    }
    let mut value = None;
    let (status, body) = match outcome {
        Ok(v) => {
            let body = serde_json::to_string(&v).unwrap_or_else(|_| "{}".into());
            value = Some(v);
            ("ok", body)
        }
        Err(e) => ("error", e),
    };
    let ok = status == "ok";
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    doc.tool_trace.push(TraceRec::new(
        name,
        &params,
        if ok { Ok(&body) } else { Err(&body) },
        ms,
    ));
    let shown = value
        .as_ref()
        .map_or(body, |v| crate::clock::with_local(v).to_string());
    let observation = truncate_chars(
        &format!("[TOOL RESULT name={name} status={status}]\n{shown}"),
        OBSERVATION_MAX,
    );
    push_tool_result(doc, observation)?;
    next_step(
        doc,
        if ok { "tool_ok" } else { "tool_error" },
        json!({"tool": name, "params": params}),
    );
    Ok(value)
}

pub(crate) fn check_quota(doc: &GoalDoc, spec: &crate::tools::ToolSpec) -> Result<(), String> {
    let count = doc.tool_counts.get(&spec.name).copied().unwrap_or(0);
    if spec.max_per_goal > 0 && count >= spec.max_per_goal {
        return Err(format!(
            "tool '{}' quota exceeded: max {} calls per goal (used {})",
            spec.name, spec.max_per_goal, count
        ));
    }
    if spec.cooldown_ms > 0 {
        if let Some(last) = doc.tool_last_ms.get(&spec.name) {
            let now = store::now_ms();
            let elapsed = now - *last;
            if elapsed < spec.cooldown_ms as i64 {
                return Err(format!(
                    "tool '{}' is on cooldown: {}ms remaining (cooldown {}ms)",
                    spec.name,
                    spec.cooldown_ms as i64 - elapsed,
                    spec.cooldown_ms
                ));
            }
        }
    }
    Ok(())
}

/// Run (or continue) one goal to a terminal or halting state. Storage
/// failures bubble as `Err`; every other outcome is recorded on the doc.
/// One persona-only chat call for a goal [`smalltalk::is_small_talk`]
/// matched. `Ok(false)` — the call failed or came back empty — leaves the
/// doc untouched for the normal loop to take over, so the fast path can
/// only ever save tokens, never lose a goal.
async fn owner_or_default(rpc: &Rpc) -> memory::Owner {
    memory::owner(rpc).await.unwrap_or_else(|e| {
        eprintln!("[agent] the user's profile was not read: {e}");
        memory::Owner {
            // whether to learn is not known: do not
            remember: Some(false),
            ..Default::default()
        }
    })
}

/// The user said it here themselves. A goal that a schedule or a message from
/// somebody else started must not teach the memory anything.
fn own_words(doc: &GoalDoc) -> bool {
    const OTHERS: [&str; 6] = [
        "telegram",
        "tg-watcher",
        "email",
        "automations",
        "scheduler",
        "github",
    ];
    doc.origin
        .as_ref()
        .is_none_or(|o| !OTHERS.iter().any(|s| o.source.starts_with(s)))
}

/// What the user told about themselves, and whether anything said here is kept.
fn about_person(owner: &memory::Owner) -> Vec<String> {
    let mut parts: Vec<String> = owner.block().into_iter().collect();
    if !owner.remembers() {
        parts.push(
            "Learning from conversations is off: what the user mentions is not kept for \
             other conversations. Never say you saved or noted it, unless memory_save has just \
             succeeded. Do not bring the memory up yourself."
                .into(),
        );
    }
    parts
}

async fn run_small_talk(db: &Db, rpc: &Rpc, doc: &mut GoalDoc) -> Result<bool, String> {
    let mut plan = doc.llm.clone();
    if let Some(id) = smalltalk::agent_id() {
        plan = llm::fallback_plan(&plan, &id);
    }
    let mut transcript = llm::small_talk_messages(&doc.goal, &doc.context);
    let owner = owner_or_default(rpc).await;
    llm::settle(
        &mut transcript,
        &about_person(&owner),
        llm::persona_text(doc.persona.as_ref()),
    );
    let tag = llm::CallTag {
        purpose: "small_talk",
        goal_id: &doc.id,
        session_id: doc.session_id.as_deref().unwrap_or_default(),
        ..Default::default()
    };
    let answer = match llm::chat_with_fallback(rpc, &plan, &transcript, &[], &tag).await {
        Ok(o) => llm::strip_tool_markup(&o.content).trim().to_string(),
        Err(e) => {
            eprintln!("[agent] small-talk fast path failed ({e}); running the full loop");
            return Ok(false);
        }
    };
    if answer.is_empty() {
        return Ok(false);
    }
    doc.transcript = transcript;
    push_turn(doc, "assistant", answer.clone())?;
    doc.status = STATUS_COMPLETED.to_string();
    doc.final_answer = answer;
    next_step(doc, "final", json!({"fast_path": "small_talk"}));
    persist(db, doc).await?;
    Ok(true)
}

/// End a goal with an answer produced without the LLM (canned small talk,
/// an answer template). `via` lands in the final step for `goal_get`.
pub(crate) async fn finish_canned(
    db: &Db,
    doc: &mut GoalDoc,
    answer: String,
    via: &str,
) -> Result<(), String> {
    if doc.transcript.is_empty() {
        push_turn(doc, "user", doc.goal.clone())?;
    }
    push_turn(doc, "assistant", answer.clone())?;
    doc.status = STATUS_COMPLETED.to_string();
    doc.final_answer = answer;
    next_step(doc, "final", json!({"fast_path": via}));
    persist(db, doc).await
}

pub async fn run(
    db: &Db,
    rpc: &Rpc,
    config: &Config,
    catalog: &Catalog,
    doc: &mut GoalDoc,
    entry: Entry,
) -> Result<(), String> {
    let pilot = llm::pilot_profile(&doc.llm);
    let mut recovering_model_round = matches!(entry, Entry::Recovered);
    if !pilot
        && matches!(entry, Entry::Fresh { .. })
        && routines::enabled()
        && routines::fire::try_fire(db, rpc, catalog, doc).await?
    {
        return Ok(());
    }
    if let Entry::Fresh { history, .. } = &entry {
        if !pilot
            && doc.transcript.is_empty()
            && smalltalk::enabled()
            && smalltalk::is_small_talk(&doc.goal)
        {
            let seed = u64::try_from(store::now_ms()).unwrap_or(0);
            if let Some(answer) = crate::canned::answer(&doc.goal, !history.is_empty(), seed) {
                finish_canned(db, doc, answer, "canned").await?;
                return Ok(());
            }
            if run_small_talk(db, rpc, doc).await? {
                return Ok(());
            }
        }
        if !pilot && crate::reflex::try_answer(db, rpc, catalog, doc, crate::reflex::mode()).await?
        {
            return Ok(());
        }
    }
    let query = match &entry {
        Entry::Fresh { history, query } => {
            doc.history_hint = history_text(history);
            if own_words(doc) {
                let asked = history.iter().map(|(q, _)| q.as_str());
                doc.named = crate::named::addresses(asked.chain([doc.goal.as_str()]));
            }
            query.clone()
        }
        Entry::ApprovedResume | Entry::Recovered => None,
    };
    // Tool filtering sees the same text the model will: a follow-up like
    // "and tomorrow?" must keep the tools the previous turn needed.
    let hint = catalog_hint(doc);
    // The model sees the filtered catalog with never-used optional params
    // pruned; dispatch keeps validating against the full one. Resume
    // replays the frozen wire catalog; live discovery still authorizes
    // dispatch below.
    // The device's tools join after the filter: its index covers the
    // operator's catalog only and is shared by every goal.
    let with_device;
    let operator_catalog = catalog;
    let catalog = if doc.device_tools.is_empty() {
        catalog
    } else {
        with_device = device_tools::join(catalog, &doc.device_tools, catalog, usize::MAX);
        &with_device
    };
    let mut closed = Vec::new();
    let effective = if doc.native_tools.is_some() {
        catalog.clone()
    } else {
        // asked of the whole catalog: nothing may be picked for this goal, and
        // then the names are all the model has
        let by_name = !pilot
            && tool_shelf::wanted(operator_catalog)
            && llm::want_native_tools(operator_catalog, doc.native_tools_disabled);
        let mut filtered = crate::param_usage::prune_catalog(
            effective_catalog(
                rpc,
                operator_catalog,
                &doc.goal,
                &hint,
                query.as_ref(),
                by_name,
            )
            .await,
        );
        if by_name {
            (filtered, closed) = tool_shelf::split(filtered, operator_catalog, &tool_shelf::core());
        }
        if doc.device_tools.is_empty() {
            filtered
        } else {
            device_tools::join(
                &filtered,
                &doc.device_tools,
                operator_catalog,
                // one place is for `tool_open`
                MAX_NATIVE_TOOLS - usize::from(!closed.is_empty()),
            )
        }
    };
    let llm_catalog = &effective;
    let dispatch_catalog = catalog;
    match entry {
        Entry::Fresh { history, .. } => {
            doc.status = store::STATUS_RUNNING.to_string();
            // A fresh doc is never degraded yet, so this must (and does)
            // compute the exact same answer the loop's first iteration will
            // reach via `want_native_tools` below — the seed and the first
            // `tools` param are always in sync.
            let native_seed = if pilot {
                !llm_catalog.tools.is_empty()
            } else {
                // with nothing picked there is still `tool_open`
                !closed.is_empty() || llm::want_native_tools(llm_catalog, doc.native_tools_disabled)
            };
            doc.fallback_catalog =
                native_seed.then(|| llm::degraded_tool_catalog_block(llm_catalog));
            let owner = owner_or_default(rpc).await;
            doc.native_tools = Some(if native_seed {
                let mut tools = llm::catalog_tools_param(llm_catalog);
                if !closed.is_empty() {
                    tools = tool_shelf::arrange(tools, &tool_shelf::core());
                }
                if !pilot {
                    // the same for every goal, so in front, where it is cached
                    tools.splice(0..0, memory::tool_specs(owner.remembers()));
                }
                if !closed.is_empty() {
                    tools = config
                        .shelves
                        .keep(doc.session_id.as_deref(), tools, catalog);
                }
                tools
            } else {
                Vec::new()
            });
            // A routine that failed its dispatch left [goal, observation]:
            // keep the observation so the model sees why the shortcut failed.
            let carried: Vec<Turn> = std::mem::take(&mut doc.transcript)
                .into_iter()
                .skip(1)
                .collect();
            // Session history wins over the caller's `context`: both would
            // carry the same exchanges twice.
            let context = if history.is_empty() {
                doc.context.as_str()
            } else {
                ""
            };
            let opening = if pilot {
                llm::pilot_messages
            } else {
                llm::opening_messages_with_full
            };
            doc.transcript = opening(
                &doc.goal,
                context,
                llm_catalog,
                dispatch_catalog,
                native_seed,
            );
            if native_seed && !closed.is_empty() {
                // the same for every goal, so with the part that is cached
                if let Some(head) = doc.transcript.first_mut() {
                    head.content.push_str("\n\n");
                    head.content.push_str(&tool_shelf::note(operator_catalog));
                }
            }
            if pilot || llm::cache_first() {
                if let (Some(origin), Some(goal_turn)) = (&doc.origin, doc.transcript.last_mut()) {
                    goal_turn.content = format!(
                        "[CHANNEL DATA]\n{}\n[/CHANNEL DATA]\n\n{}",
                        json!({"kind": origin.kind}),
                        goal_turn.content
                    );
                }
            }
            let (person, agent) = (
                about_person(&owner),
                llm::persona_text(doc.persona.as_ref()),
            );
            if doc.transcript.first().is_some_and(|t| t.role == "system") {
                weave_history(&mut doc.transcript, history);
                llm::settle(&mut doc.transcript, &person, agent);
            } else {
                // the first question joins the instructions, so they come first
                llm::settle(&mut doc.transcript, &person, agent);
                weave_history(&mut doc.transcript, history);
            }
            let (facts, past) = tokio::join!(
                async { memory::recall(rpc, &doc.goal, query.as_ref(), owner.remembers()).await },
                async {
                    match &query {
                        Some(q) if config.recall => {
                            recall::past_sessions(rpc, q, doc.session_id.as_deref(), config).await
                        }
                        _ => Vec::new(),
                    }
                }
            );
            let device = device_tools::guidance(&doc.device_tools, &doc.device_note);
            let blocks: Vec<String> = [
                device,
                facts,
                recall::format_past_sessions(&past),
                Some(crate::clock::now_line()),
            ]
            .into_iter()
            .flatten()
            .collect();
            {
                // Into the goal message (the last one), never the role message
                // and never a message of its own: roles keep alternating.
                if let Some(last) = doc.transcript.last_mut() {
                    last.content = format!("{}\n\n---\n{}", last.content, blocks.join("\n\n"));
                }
                doc.recalled_sessions = past.iter().map(|p| p.session_id.clone()).collect();
                check_budget(doc)?;
            }
            for turn in carried {
                push_turn(doc, &turn.role, turn.content)?;
            }
            eprintln!(
                "{}",
                llm::prompt_breakdown(&doc.id, llm_catalog, dispatch_catalog, &doc.transcript)
            );
            if !closed.is_empty() {
                config.shelves.note(doc);
            }
            doc.checkpoint = store::Checkpoint::Replayable;
            persist(db, doc).await?;
        }
        Entry::Recovered => {}
        Entry::ApprovedResume => {
            let name = std::mem::take(&mut doc.pending_tool);
            let params = std::mem::replace(&mut doc.pending_params, Value::Null);
            if let Some(call) = doc.pending_calls.front() {
                if call.name != name
                    || serde_json::from_str::<Value>(&call.arguments_json)
                        .ok()
                        .as_ref()
                        != Some(&params)
                {
                    return Err("pending approval does not match the saved native call".into());
                }
            }
            let spec = catalog
                .get(&name)
                .ok_or_else(|| format!("approved tool {name} is no longer available"))?;
            if !doc.pending_calls.is_empty() && !snapshot_matches_live(doc, spec) {
                return Err(format!(
                    "approved tool {name} changed its schema; request fresh approval"
                ));
            }
            let missing = missing_required(spec, &params);
            if !missing.is_empty() {
                return Err(format!(
                    "approved tool {name} changed schema: missing {}",
                    missing.join(", ")
                ));
            }
            doc.status = store::STATUS_RUNNING.to_string();
            if let Err(e) = check_quota(doc, spec) {
                doc.tool_trace
                    .push(TraceRec::new(&name, &params, Err(&e), 0));
                push_tool_result(doc, format!("[TOOL RESULT name={name} status=error]\n{e}"))?;
                next_step(doc, "tool_error", json!({"tool": name, "error": e}));
            } else {
                doc.tool_counts
                    .entry(name.clone())
                    .and_modify(|c| *c += 1)
                    .or_insert(1);
                doc.tool_last_ms.insert(name.clone(), store::now_ms());
                // Consume approval durably before entering any device/plugin RPC.
                doc.checkpoint = store::Checkpoint::DispatchInFlight;
                persist(db, doc).await?;
                dispatch_and_observe(rpc, doc, spec.timeout_ms, &name, params).await?;
            }
            doc.checkpoint = store::Checkpoint::Replayable;
            persist(db, doc).await?;
        }
    }

    loop {
        if doc
            .steps
            .iter()
            .filter(|s| !matches!(s.kind.as_str(), "final" | "reflex"))
            .count()
            >= doc.max_steps as usize
        {
            doc.status = STATUS_MAX_STEPS.to_string();
            next_step(doc, "max_steps", json!({"max_steps": doc.max_steps}));
            persist(db, doc).await?;
            return Ok(());
        }

        // Out of guesses: no tools param, so neither a retry nor the text
        // protocol fallback hands the model another catalog to guess from.
        let tools_off = unknown_tool_streak(&doc.steps) >= UNKNOWN_TOOL_LIMIT;
        let reply = if let Some(call) = doc.pending_calls.front() {
            match serde_json::from_str::<Value>(&call.arguments_json)
                .ok()
                .filter(Value::is_object)
            {
                Some(params) => Reply::ToolCall {
                    name: call.name.clone(),
                    params,
                },
                None if tool_shelf::is_closed(doc, catalog, &call.name) => {
                    let name = call.name.clone();
                    tool_shelf::open(doc, catalog, std::slice::from_ref(&name));
                    push_tool_result(doc, format!("[TOOL RESULT name={name} status=error]\n{name} was closed, so nothing has been done. It is open now: call it again with its parameters."))?;
                    next_step(doc, "tool_open", json!({"tools": [name]}));
                    persist(db, doc).await?;
                    continue;
                }
                None => {
                    let name = call.name.clone();
                    push_tool_result(doc, format!("[TOOL RESULT name={name} status=error]\nTool is unavailable in this snapshot or arguments are invalid."))?;
                    next_step(doc, "tool_error", json!({"tool": name}));
                    persist(db, doc).await?;
                    continue;
                }
            }
        } else {
            let want_native = !tools_off
                && !doc.native_tools_disabled
                && doc.native_tools.as_ref().map_or_else(
                    || llm::want_native_tools(llm_catalog, false),
                    |tools| !tools.is_empty(),
                );
            let tools = if want_native {
                doc.native_tools
                    .clone()
                    .unwrap_or_else(|| llm::catalog_tools_param(llm_catalog))
            } else {
                Vec::new()
            };

            let group = uuid::Uuid::new_v4().to_string();
            let tag = llm::CallTag {
                purpose: "goal_step",
                goal_id: &doc.id,
                session_id: doc.session_id.as_deref().unwrap_or_default(),
                request_group: &group,
                ..Default::default()
            };
            let outcome =
                llm::chat_with_fallback(rpc, &doc.llm, &doc.transcript, &tools, &tag).await;
            // Only a provider that turned the request down gets it without tools.
            // After a passing failure the text protocol would cost the whole
            // catalog again and make a good model worse for the rest of the goal.
            let without_tools = want_native
                && !pilot
                && outcome
                    .as_ref()
                    .is_err_and(|e| llm::failure(e) == llm::Failure::Request);
            let outcome = match outcome {
                Ok(o) => o,
                Err(_) if without_tools => {
                    // Provider rejected the tools param (models without tool
                    // support) — retry this turn text-only and stay degraded
                    // for the rest of the goal instead of failing it.
                    eprintln!("[agent] native request failed; degrading goal to text protocol");
                    doc.native_tools_disabled = true;
                    // The seed never carried the text catalog (it went out
                    // native-only) — inject it now, once, before the text-only
                    // retry, so the model isn't left with neither channel
                    // informed for the rest of the goal.
                    let block = doc
                        .fallback_catalog
                        .clone()
                        .unwrap_or_else(|| llm::degraded_tool_catalog_block(llm_catalog));
                    push_turn(doc, "user", block)?;
                    let tag = llm::CallTag {
                        purpose: "goal_step",
                        goal_id: &doc.id,
                        session_id: doc.session_id.as_deref().unwrap_or_default(),
                        request_group: &group,
                        attempt_number: 3,
                        fallback_reason: "native_failed",
                    };
                    match llm::chat_with_fallback(rpc, &doc.llm, &doc.transcript, &[], &tag).await {
                        Ok(o) => o,
                        Err(e2) => {
                            doc.status = STATUS_ERROR.to_string();
                            doc.error = e2.clone();
                            next_step(doc, "error", json!({"error": e2}));
                            persist(db, doc).await?;
                            return Ok(());
                        }
                    }
                }
                Err(e) => {
                    doc.status = STATUS_ERROR.to_string();
                    doc.error = e.clone();
                    next_step(doc, "error", json!({"error": e}));
                    persist(db, doc).await?;
                    return Ok(());
                }
            };
            if let Some(alert) = watchdog::observe(outcome.input_tokens, store::now_ms()) {
                raise_token_alert(rpc, alert);
            }

            let fallback_round = outcome.used_fallback || without_tools;
            doc.replay_before_step = (std::mem::take(&mut recovering_model_round)
                || fallback_round)
                .then(|| doc.steps.last().map_or(0, |step| step.n));
            if !tools.is_empty() && !doc.native_tools_disabled && !outcome.tool_calls.is_empty() {
                queue_native_calls(doc, outcome, &tools)?;
                persist(db, doc).await?;
                continue;
            }
            push_turn(doc, "assistant", outcome.content.clone())?;
            if outcome.tool_calls.is_empty() {
                llm::outcome_to_reply(&outcome)
            } else {
                // A text fallback has no declared native schemas. Do not
                // dispatch unsolicited structured calls.
                return Err("provider returned native calls in text mode".into());
            }
        };

        match reply {
            Reply::Final(answer) => {
                // LLM calls = steps so far + this final turn
                if let Some(alert) =
                    watchdog::observe_goal(doc.steps.len() as u64 + 1, store::now_ms())
                {
                    raise_token_alert(rpc, alert);
                }
                doc.status = STATUS_COMPLETED.to_string();
                doc.final_answer = answer.clone();
                next_step(doc, "final", json!({}));
                persist(db, doc).await?;
                // a goal that hit a tool error ends in a failure report, not
                // knowledge — extracting from it stored "ESP offline" as a fact
                // Same for a goal that found no tool ("no disk tool" is a
                // gap in the catalog, not a fact about the user).
                let failed_tool = doc
                    .steps
                    .iter()
                    .any(|s| s.kind == "tool_error" || s.kind == "unknown_tool");
                if !pilot
                    && !failed_tool
                    && own_words(doc)
                    && owner_or_default(rpc).await.remembers()
                {
                    // Detached: extraction is one extra LLM round-trip and
                    // must not sit between the finished goal and its caller.
                    let rpc = rpc.clone();
                    let plan = memory::extraction_plan(&doc.llm);
                    let goal_id = doc.id.clone();
                    let session_id = doc.session_id.clone();
                    let goal = doc.goal.clone();
                    tokio::spawn(async move {
                        memory::remember(&rpc, &plan, &goal_id, session_id.as_deref(), &goal).await;
                    });
                }
                return Ok(());
            }
            Reply::ToolCall { name, params }
                if name == tool_shelf::TOOL_OPEN && tool_shelf::offered(doc) =>
            {
                let names = tool_shelf::names_of(&params);
                let told = tool_shelf::open(doc, catalog, &names);
                config.shelves.note(doc);
                push_tool_result(doc, format!("[TOOL RESULT name={name} status=ok]\n{told}"))?;
                next_step(doc, "tool_open", json!({"tools": names}));
                persist(db, doc).await?;
            }
            Reply::ToolCall { name, params }
                if [memory::SAVE_TOOL, memory::DROP_TOOL].contains(&name.as_str())
                    && tool_shelf::declared(doc, &name) =>
            {
                let (id, session) = (doc.id.clone(), doc.session_id.clone());
                let told =
                    memory::tool_call(rpc, &name, &params, &doc.goal, &id, session.as_deref())
                        .await;
                let (status, text) = match told {
                    Ok(t) => ("ok", t),
                    Err(e) => ("error", e),
                };
                push_tool_result(
                    doc,
                    format!("[TOOL RESULT name={name} status={status}]\n{text}"),
                )?;
                next_step(doc, "memory", json!({"tool": name, "ok": status == "ok"}));
                persist(db, doc).await?;
            }
            Reply::ToolCall { name, params } => {
                let Some(spec) = catalog.get(&name) else {
                    if tools_off {
                        // Asked to answer in words and still guessing: stop
                        // here rather than spend steps up to `max_steps`.
                        let answer =
                            "Не нашёл подходящего инструмента для этой задачи.".to_string();
                        let msg =
                            format!("unknown tool \"{name}\": not in the operator's tool catalog");
                        doc.tool_trace
                            .push(TraceRec::new(&name, &params, Err(&msg), 0));
                        next_step(doc, "unknown_tool", json!({"tool": name}));
                        doc.status = STATUS_COMPLETED.to_string();
                        doc.final_answer = answer;
                        next_step(doc, "final", json!({"reason": "unknown_tool_limit"}));
                        persist(db, doc).await?;
                        return Ok(());
                    }
                    let near = suggest_tools(catalog, &name);
                    let msg = if near.is_empty() {
                        format!("unknown tool \"{name}\": not in the operator's tool catalog")
                    } else {
                        format!(
                            "unknown tool \"{name}\": not in the operator's tool catalog. \
                             Real tools with similar names: {}",
                            near.join(", ")
                        )
                    };
                    next_step(doc, "unknown_tool", json!({"tool": name}));
                    let msg = if unknown_tool_streak(&doc.steps) >= UNKNOWN_TOOL_LIMIT {
                        format!(
                            "{msg}\nNo tool for this exists. Do not call tools any more: answer \
                             the user now in plain text with what you can say without one."
                        )
                    } else {
                        msg
                    };
                    doc.tool_trace
                        .push(TraceRec::new(&name, &params, Err(&msg), 0));
                    push_tool_result(
                        doc,
                        format!("[TOOL RESULT name={name} status=error]\n{msg}"),
                    )?;
                    persist(db, doc).await?;
                    continue;
                };
                if !doc.pending_calls.is_empty() && !snapshot_matches_live(doc, spec) {
                    push_tool_result(doc, format!("[TOOL RESULT name={name} status=error]\nThe published tool schema changed; start a new goal for this tool."))?;
                    next_step(
                        doc,
                        "tool_error",
                        json!({"tool": name, "reason": "schema_changed"}),
                    );
                    persist(db, doc).await?;
                    continue;
                }
                // Before the confirmation gate: asking the operator to approve
                // `launch` without an `app_id` only to fail afterwards is noise.
                let missing = missing_required(spec, &params);
                if !missing.is_empty() {
                    let msg = format!(
                        "{name}: missing required params {}; check the tool's schema or use another tool",
                        missing.join(", ")
                    );
                    push_tool_result(
                        doc,
                        format!("[TOOL RESULT name={name} status=error]\n{msg}"),
                    )?;
                    next_step(doc, "tool_error", json!({"tool": name, "error": msg}));
                    persist(db, doc).await?;
                    continue;
                }
                if doc.replay_before_step.is_some_and(|cutoff| {
                    doc.steps.iter().any(|step| {
                        step.n <= cutoff
                            && matches!(step.kind.as_str(), "tool_ok" | "tool_error")
                            && step.detail["tool"].as_str() == Some(&name)
                            && step.detail["params"] == params
                    })
                }) {
                    push_tool_result(doc, format!("[TOOL RESULT name={name} status=error]\nThe same call was already attempted before recovery or fallback. Use its recorded outcome and do not repeat it."))?;
                    next_step(
                        doc,
                        "tool_error",
                        json!({"tool": name, "reason": "duplicate_after_fallback"}),
                    );
                    persist(db, doc).await?;
                    continue;
                }
                if spec.requires_confirmation {
                    doc.status = STATUS_NEEDS_CONFIRMATION.to_string();
                    doc.pending_tool = name.clone();
                    doc.pending_params = params.clone();
                    next_step(doc, "halt_confirm", json!({"tool": name, "params": params}));
                    persist(db, doc).await?;
                    return Ok(());
                }
                if let Err(quota_err) = check_quota(doc, spec) {
                    let msg = quota_err.clone();
                    doc.tool_trace
                        .push(TraceRec::new(&name, &params, Err(&msg), 0));
                    push_tool_result(
                        doc,
                        format!("[TOOL RESULT name={name} status=error]\n{msg}"),
                    )?;
                    next_step(doc, "tool_error", json!({"tool": name, "error": msg}));
                    persist(db, doc).await?;
                    continue;
                }
                doc.tool_counts
                    .entry(name.clone())
                    .and_modify(|c| *c += 1)
                    .or_insert(1);
                doc.tool_last_ms.insert(name.clone(), store::now_ms());
                let first_call = doc.tool_trace.is_empty();
                doc.checkpoint = store::Checkpoint::DispatchInFlight;
                persist(db, doc).await?;
                let observed =
                    dispatch_observe_value(rpc, doc, spec.timeout_ms, &name, params).await?;
                doc.checkpoint = store::Checkpoint::Replayable;
                // another call of the same step still waits: the model speaks for both
                if let Some(result) = observed.filter(|_| doc.pending_calls.is_empty()) {
                    let quick = (config.quick_answers && first_call)
                        .then(|| crate::quick::answer(&doc.goal, &name, &result))
                        .flatten();
                    if let Some(answer) = quick {
                        finish_canned(db, doc, answer, "quick").await?;
                        return Ok(());
                    }
                    if let Some(answer) = crate::templates::answer(
                        &config.templates,
                        &doc.goal,
                        &name,
                        first_call,
                        &result,
                    ) {
                        finish_canned(db, doc, answer, "template").await?;
                        return Ok(());
                    }
                }
                persist(db, doc).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(kinds: &[&str]) -> Vec<StepRec> {
        let mut out = Vec::new();
        for (i, k) in kinds.iter().enumerate() {
            out.push(StepRec {
                n: i as u32 + 1,
                kind: k.to_string(),
                detail: json!({}),
            });
        }
        out
    }

    #[test]
    fn embed_text_appends_the_hint_and_ignores_blank_ones() {
        let t = spec("clipboard_read", "read the clipboard");
        let mut hints = std::collections::BTreeMap::new();
        assert_eq!(
            embed_text(&t, &hints),
            format!("clipboard_read — {}", t.description)
        );
        hints.insert("clipboard_read".to_string(), "  буфер обмена  ".to_string());
        assert!(embed_text(&t, &hints).ends_with(" буфер обмена"));
        hints.insert("clipboard_read".to_string(), "   ".to_string());
        assert_eq!(
            embed_text(&t, &hints),
            format!("clipboard_read — {}", t.description)
        );
    }

    #[test]
    fn small_families_come_whole_big_ones_do_not() {
        let mut tools = vec![
            spec("launch", ""),
            spec("launch_list", ""),
            spec("launch_providers", ""),
        ];
        tools.extend((0..8).map(|i| spec(&format!("tg_action{i}"), "")));
        let c = cat(tools);
        let hits = with_small_families(&c, ["launch".to_string(), "tg_action0".to_string()].into());
        assert!(hits.contains("launch_list") && hits.contains("launch_providers"));
        assert!(
            !hits.contains("tg_action1"),
            "telegram-sized families stay filtered"
        );
    }

    #[test]
    fn missing_required_params_are_named() {
        let mut s = spec("launch", "");
        s.parameters = json!({"type": "object", "required": ["app_id"], "properties": {"app_id": {"type": "string"}}});
        assert_eq!(
            missing_required(&s, &json!({"providers": []})),
            vec!["app_id"]
        );
        assert_eq!(
            missing_required(&s, &json!({"app_id": null})),
            vec!["app_id"]
        );
        assert!(missing_required(&s, &json!({"app_id": "telegram"})).is_empty());
        assert!(
            missing_required(&spec("x", ""), &json!({})).is_empty(),
            "no schema, no check"
        );
    }

    #[test]
    fn unknown_tool_streak_counts_only_the_trailing_run() {
        assert_eq!(unknown_tool_streak(&steps(&[])), 0);
        assert_eq!(
            unknown_tool_streak(&steps(&["unknown_tool", "unknown_tool"])),
            2
        );
        assert_eq!(
            unknown_tool_streak(&steps(&["unknown_tool", "tool_ok", "unknown_tool"])),
            1,
            "a real call in between resets the guessing"
        );
        assert_eq!(
            unknown_tool_streak(&steps(&["unknown_tool", "tool_error"])),
            0
        );
    }

    #[test]
    fn unknown_tool_gets_real_names_that_look_alike() {
        let names = [
            "sys_info",
            "sys_battery",
            "tg_send_message",
            "fs_read",
            "uptime_check",
        ];
        let catalog = Catalog {
            tools: names.iter().map(|n| spec(n, "d")).collect(),
            allowed_actions: vec![],
            tools_file_set: false,
        };
        let got = suggest_tools(&catalog, "system_info");
        assert_eq!(got[0], "sys_info", "two matching parts rank first: {got:?}");
        assert!(
            got.contains(&"sys_battery") && !got.contains(&"tg_send_message"),
            "{got:?}"
        );
        assert!(suggest_tools(&catalog, "zz").is_empty());
    }

    #[test]
    fn oversized_catalog_is_capped_keeping_goal_matches() {
        let mut tools: Vec<_> = (0..100)
            .map(|i| spec(&format!("tool_{i}"), "unrelated"))
            .collect();
        tools.push(spec(
            "phone.battery",
            "Battery level of the phone (батарея, заряд)",
        ));
        let catalog = Catalog {
            tools,
            allowed_actions: vec![],
            tools_file_set: false,
        };
        let capped = cap_native_tools(catalog, "Сколько заряда у батареи?");
        assert_eq!(capped.tools.len(), MAX_NATIVE_TOOLS);
        assert_eq!(capped.tools[0].name, "phone.battery");
        assert_eq!(capped.tools[1].name, "tool_0", "ties keep catalog order");

        let small = Catalog {
            tools: vec![spec("a", "x")],
            allowed_actions: vec![],
            tools_file_set: false,
        };
        assert_eq!(cap_native_tools(small, "anything").tools.len(), 1);
    }

    #[test]
    fn truncates_on_char_boundaries() {
        assert_eq!(truncate_chars("short", 10), "short");
        let long = "ж".repeat(20);
        let cut = truncate_chars(&long, 5);
        assert!(cut.starts_with("жжжжж"));
        assert!(cut.contains("[truncated: 5 of 20 chars shown"), "{cut}");
    }

    fn spec(name: &str, description: &str) -> crate::tools::ToolSpec {
        crate::tools::ToolSpec {
            name: name.to_string(),
            description: description.to_string(),
            parameters: Value::Null,
            requires_confirmation: false,
            risk: String::new(),
            timeout_ms: 1000,
            cooldown_ms: 0,
            max_per_goal: 16,
            source: crate::tools::Source::Minimal,
        }
    }

    fn cat(tools: Vec<crate::tools::ToolSpec>) -> Catalog {
        Catalog {
            tools,
            allowed_actions: vec![],
            tools_file_set: false,
        }
    }

    #[test]
    fn embed_top_k_defaults_and_clamps() {
        assert_eq!(parse_top_k(None), DEFAULT_EMBED_TOP_K);
        assert_eq!(parse_top_k(Some("12")), 12);
        assert_eq!(parse_top_k(Some(" 1 ")), 3);
        assert_eq!(parse_top_k(Some("9999")), 200);
        assert_eq!(parse_top_k(Some("junk")), DEFAULT_EMBED_TOP_K);
    }

    #[test]
    fn embed_min_score_rejects_out_of_range() {
        assert_eq!(parse_min_score(None), DEFAULT_EMBED_MIN_SCORE);
        assert_eq!(parse_min_score(Some("0.45")), 0.45);
        assert_eq!(parse_min_score(Some("1.5")), DEFAULT_EMBED_MIN_SCORE);
        assert_eq!(parse_min_score(Some("-0.1")), DEFAULT_EMBED_MIN_SCORE);
    }

    fn plain(name: &str) -> crate::tools::ToolSpec {
        spec(name, "x")
    }

    #[tokio::test]
    async fn follow_up_keeps_tools_from_history() {
        let catalog = cat(vec![
            plain("fs_read"),
            plain("fs_list"),
            plain("fs_write"),
            plain("a_one"),
            plain("a_two"),
            plain("a_three"),
        ]);
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let rpc = Rpc::new(tx);
        let names = |c: &Catalog| c.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();

        // Without history the bare follow-up filters the fs_* tools out...
        let mut doc = crate::store::tests::sample(STATUS_COMPLETED);
        doc.goal = "а потом?".into();
        let hint = catalog_hint(&doc);
        let bare = effective_catalog(&rpc, &catalog, &doc.goal, &hint, None, false).await;
        assert!(
            !names(&bare).contains(&"fs_read".to_string()),
            "{:?}",
            names(&bare)
        );

        // ...with the previous turn in the hint they stay.
        doc.history_hint = history_text(&[("прочитай файл notes.txt".into(), "готово".into())]);
        let hint = catalog_hint(&doc);
        let kept = effective_catalog(&rpc, &catalog, &doc.goal, &hint, None, false).await;
        assert!(
            names(&kept).contains(&"fs_read".to_string()),
            "{:?}",
            names(&kept)
        );

        // No history: the caller's context is used as before.
        doc.history_hint.clear();
        doc.context = "прочитай файл".into();
        assert_eq!(catalog_hint(&doc), "прочитай файл");
    }

    #[test]
    fn weave_history_alternates_roles() {
        let mut t = vec![Turn::text("user", "ROLE"), Turn::text("user", "goal")];
        weave_history(
            &mut t,
            vec![("q1".into(), "a1".into()), ("q2".into(), "a2".into())],
        );
        let roles: Vec<&str> = t.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "user", "assistant", "user"]);
        assert!(t[0].content.starts_with("ROLE") && t[0].content.ends_with("q1"));
        assert_eq!(t[4].content, "goal");
    }
    #[tokio::test]
    async fn native_replay_and_fallback_survive_a_saved_approval() {
        use crate::ProxyMsg;
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let dispatches = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_requests = requests.clone();
        let seen_dispatches = dispatches.clone();
        let mock = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                let ProxyMsg::Action(call) = message else {
                    continue;
                };
                let params: Value = serde_json::from_slice(&call.params_json).unwrap();
                let reply = match call.action.as_str() {
                    "db_set" => Ok(json!({"ok": true})),
                    "chat_completion" => {
                        let mut seen = seen_requests.lock().unwrap();
                        seen.push(params);
                        match seen.len() {
                            1 => Ok(json!({
                                "content": "", "tool_calls": [
                                    {"id": "a", "name": "mock_first", "arguments_json": "{\"v\":1}"},
                                    {"id": "b", "name": "mock_approval", "arguments_json": "{\"v\":2}"}
                                ]
                            })),
                            2 => Err("scripted native failure".into()),
                            3 | 4 => {
                                Ok(json!({"content": r#"{"tool":"mock_first","params":{"v":1}}"#}))
                            }
                            _ => Ok(json!({"content": "Done"})),
                        }
                    }
                    "mock_first" | "mock_approval" => {
                        seen_dispatches.lock().unwrap().push(call.action);
                        Ok(json!({"done": true}))
                    }
                    _ => Err("not part of the mock".into()),
                };
                let _ = call.reply.send(reply);
            }
        });
        let mut approved = spec("mock_approval", "requires confirmation");
        approved.requires_confirmation = true;
        let catalog = cat(vec![spec("mock_first", "first"), approved]);
        let rpc = Rpc::new(tx);
        let db = Db::new(rpc.clone(), 1000);
        let config = Config {
            recall: false,
            ..Config::default()
        };
        let mut doc = crate::store::tests::sample(STATUS_COMPLETED);
        doc.status = store::STATUS_RUNNING.into();
        doc.max_steps = 12;
        doc.checkpoint = store::Checkpoint::Replayable;
        doc.native_tools = Some(llm::catalog_tools_param(&catalog));
        doc.transcript = vec![Turn::text("system", "stable"), Turn::text("user", "goal")];
        run(&db, &rpc, &config, &catalog, &mut doc, Entry::Recovered)
            .await
            .unwrap();
        assert_eq!(doc.status, STATUS_NEEDS_CONFIRMATION);
        assert_eq!(doc.pending_calls.front().unwrap().id, "b");
        let saved = serde_json::to_vec(&doc).unwrap();
        let mut restarted: GoalDoc = serde_json::from_slice(&saved).unwrap();
        assert_eq!(saved, serde_json::to_vec(&restarted).unwrap());
        let changed_live_catalog = cat(vec![
            catalog.tools[1].clone(),
            catalog.tools[0].clone(),
            spec("extra", "live change"),
        ]);
        run(
            &db,
            &rpc,
            &config,
            &changed_live_catalog,
            &mut restarted,
            Entry::ApprovedResume,
        )
        .await
        .unwrap();
        assert_eq!(restarted.final_answer, "Done");
        // Only the reply reconstructed through fallback is suppressed.
        // A new model turn may deliberately issue the same operation.
        assert_eq!(
            *dispatches.lock().unwrap(),
            ["mock_first", "mock_approval", "mock_first"]
        );
        let seen = requests.lock().unwrap();
        assert_eq!(seen[0]["tools"], seen[1]["tools"]);
        let first = seen[0]["messages"].as_array().unwrap();
        let second = seen[1]["messages"].as_array().unwrap();
        assert_eq!(first, &second[..first.len()]);
        assert_eq!(second[2]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(second[3]["tool_call_id"], "a");
        assert_eq!(second[4]["tool_call_id"], "b");
        assert_eq!(seen[1]["request_group"], seen[2]["request_group"]);
        assert_eq!(seen[2]["fallback_reason"], "native_failed");
        assert!(seen[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message["role"] != "tool"));
        assert!(seen[3]["messages"]
            .to_string()
            .contains("already attempted before recovery or fallback"));
        mock.abort();
    }
    #[test]
    fn cache_first_history_is_separate_from_trusted_prefix() {
        let mut turns = vec![
            Turn::text("system", "trusted"),
            Turn::text("user", "new goal"),
        ];
        weave_history(
            &mut turns,
            vec![("previous user data".into(), "old reply".into())],
        );
        assert_eq!(turns[0], Turn::text("system", "trusted"));
        assert_eq!(turns[1], Turn::text("user", "previous user data"));
        assert_eq!(turns[2], Turn::text("assistant", "old reply"));
        assert_eq!(turns[3], Turn::text("user", "new goal"));
    }
}
