//! `agent` plugin library crate: the multi-step goal loop over `ai`'s
//! `chat_completion`, dispatching other plugins' kernel-routed actions as
//! tools.
//!
//! Thin-wrapper shape (root `ROADMAP.md`): no business primitives of its
//! own — goals persist as JSON documents under `goal:<id>` in this plugin's
//! own `database` namespace, LLM traffic routes through `ai`, tool calls
//! route through the kernel to whichever plugin owns the action. The agent
//! declares `PERMISSION_STORAGE`, `PERMISSION_EVENT_PUBLISH` and
//! `PERMISSION_NETWORK`; other permissions for *dispatched* actions come from the operator's JWT grant (T-19:
//! the caller of a gated action must hold its permission itself).
//!
//! Outbound calls go through [`Rpc`], a channel-fronted proxy: handler
//! tasks never touch the `VynkorClient` directly, because `send_action`
//! discards every non-matching inbound frame while it waits — a long goal
//! loop would silently eat user requests arriving mid-run. With the proxy
//! the serve loop stays the single reader and nothing inbound is dropped
//! (`docs/PLUGIN_AUTHORING.md` §1).
//!
//! Tool safety: only names on the operator's allowlist are ever dispatched,
//! and confirmation-marked tools halt the goal until an approved resume —
//! see `src/tools.rs`.

pub mod canned;
pub mod clock;
pub mod dedupe;
pub mod device_tools;
pub mod discovery;
pub mod engine;
pub mod llm;
pub mod memory;
mod named;
pub mod param_usage;
pub mod quick;
pub mod recall;
pub mod reflex;
pub mod request;
pub mod routines;
pub mod running;
pub mod selfcheck;
pub mod sessions;
pub mod smalltalk;
pub mod store;
pub mod templates;
pub mod tool_index;
pub mod tool_shelf;
pub mod tool_words;
pub mod tools;
pub mod watchdog;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use vynkor_sdk::proto::CommandStatus;

use request::{AgentRequest, GoalStartParams};
use store::{Db, GoalDoc, LlmPlan};
use tools::Catalog;

/// Runtime configuration (environment-driven; see `config.example.yaml`).
#[derive(Debug, Clone)]
pub struct Config {
    /// Per-call timeout for `database` IPC round-trips.
    pub db_timeout_ms: u32,
    /// Device name for goals started by local plugins (`AGENT_PLUGIN_LOCAL_DEVICE`).
    pub local_device: String,
    /// Prior session turns fed to the LLM; 0 = off (`AGENT_PLUGIN_HISTORY_TURNS`).
    pub history_turns: u32,
    /// Per-call timeout for `chats` round-trips (`AGENT_PLUGIN_CHATS_TIMEOUT_MS`).
    pub chats_timeout_ms: u32,
    /// Blend related past sessions into the turn (`AGENT_PLUGIN_RECALL`).
    pub recall: bool,
    /// Max past sessions blended in (`AGENT_PLUGIN_RECALL_TOP_K`, 1..=10).
    pub recall_top_k: u32,
    /// Minimum similarity of a past session (`AGENT_PLUGIN_RECALL_MIN_SCORE`).
    pub recall_min_score: f64,
    /// Time budget of the past-session lookup (`AGENT_PLUGIN_RECALL_BUDGET_MS`).
    pub recall_budget_ms: u64,
    /// Timeout of the goal's `vec_embed` (`AGENT_PLUGIN_EMBED_TIMEOUT_MS`).
    pub embed_timeout_ms: u32,
    /// Goals running now, for `goal_cancel`.
    pub running: running::Running,
    /// Recent submissions, for the double-submit guard.
    pub recent: dedupe::Recent,
    /// Double-submit window (`AGENT_PLUGIN_DEDUPE_MS`; 0 = off, the default
    /// for a hand-built config; 5000 when read from the environment).
    pub dedupe_window_ms: i64,
    /// Answer templates by tool name (`AGENT_PLUGIN_ANSWER_TEMPLATES`).
    pub templates: std::sync::Arc<std::collections::BTreeMap<String, String>>,
    /// Plain requests answered without a second call to the model.
    pub quick_answers: bool,
    /// The tools each conversation was given.
    pub shelves: std::sync::Arc<tool_shelf::Shelves>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            db_timeout_ms: 5000,
            local_device: "host".to_string(),
            history_turns: 6,
            chats_timeout_ms: 2000,
            recall: true,
            recall_top_k: 3,
            recall_min_score: 0.72,
            recall_budget_ms: 150,
            embed_timeout_ms: 5000,
            running: running::Running::default(),
            recent: dedupe::Recent::default(),
            dedupe_window_ms: 0,
            templates: Default::default(),
            quick_answers: false,
            shelves: Default::default(),
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        let db_timeout_ms = std::env::var("AGENT_PLUGIN_DB_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5000);
        let d = Self::default();
        let local_device = std::env::var("AGENT_PLUGIN_LOCAL_DEVICE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(d.local_device);
        let history_turns = std::env::var("AGENT_PLUGIN_HISTORY_TURNS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(d.history_turns);
        let chats_timeout_ms = std::env::var("AGENT_PLUGIN_CHATS_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(d.chats_timeout_ms);
        let recall = std::env::var("AGENT_PLUGIN_RECALL")
            .map(|s| !s.trim().eq_ignore_ascii_case("off"))
            .unwrap_or(d.recall);
        let recall_top_k = std::env::var("AGENT_PLUGIN_RECALL_TOP_K")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|n| (1..=10).contains(n))
            .unwrap_or(d.recall_top_k);
        let recall_min_score = std::env::var("AGENT_PLUGIN_RECALL_MIN_SCORE")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|f| f.is_finite())
            .map(|f| f.clamp(0.0, 1.0))
            .unwrap_or(d.recall_min_score);
        let recall_budget_ms = std::env::var("AGENT_PLUGIN_RECALL_BUDGET_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(d.recall_budget_ms);
        let embed_timeout_ms = std::env::var("AGENT_PLUGIN_EMBED_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(d.embed_timeout_ms);
        Self {
            db_timeout_ms,
            local_device,
            history_turns,
            chats_timeout_ms,
            recall,
            recall_top_k,
            recall_min_score,
            recall_budget_ms,
            embed_timeout_ms,
            running: d.running,
            recent: d.recent,
            dedupe_window_ms: dedupe::window_ms(),
            templates: std::sync::Arc::new(templates::load()),
            quick_answers: quick::on(),
            shelves: Default::default(),
        }
    }
}

/// Cloneable handle for kernel-routed actions into other plugins
/// (`database`, `ai`, every catalogued tool). Every [`Rpc::call`]
/// round-trips through the serve loop's single `recv()` point.
#[derive(Clone)]
pub struct Rpc {
    tx: mpsc::Sender<ProxyMsg>,
    next_command_id: Arc<AtomicU64>,
}

/// One pending kernel-routed action handed from a task to the serve loop,
/// which sends it and correlates the `ActionResponse` by `action_id`.
pub struct RpcCall {
    pub action: String,
    pub params_json: Vec<u8>,
    pub timeout_ms: u32,
    pub reply: oneshot::Sender<Result<Value, String>>,
}

/// One pending kernel command (`list_plugins`, `get_manifest`, …) handed to
/// the serve loop; correlated by kernel-echoed `command_id`.
pub struct CommandCall {
    pub command_id: String,
    pub command: String,
    pub params_json: Vec<u8>,
    pub timeout_ms: u32,
    pub reply: oneshot::Sender<Result<Value, String>>,
}

pub enum ProxyMsg {
    Action(RpcCall),
    Command(CommandCall),
    /// Fire-and-forget event publish (`plugin.agent.<event_type>`).
    Event {
        event_type: String,
        payload: Value,
    },
}

impl Rpc {
    pub fn new(tx: mpsc::Sender<ProxyMsg>) -> Self {
        Self {
            tx,
            next_command_id: Arc::new(AtomicU64::new(1)),
        }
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
        let params_json = serde_json::to_vec(&params)
            .map_err(|e| format!("failed to encode {action} params: {e}"))?;
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ProxyMsg::Action(RpcCall {
                action: action.to_string(),
                params_json,
                timeout_ms,
                reply,
            }))
            .await
            .map_err(|_| format!("{action} aborted: serve loop is shutting down"))?;
        let effective = if timeout_ms == 0 { 30_000 } else { timeout_ms };
        match tokio::time::timeout(std::time::Duration::from_millis(effective as u64), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!("{action} aborted: serve loop is shutting down")),
            Err(_) => Err(format!("{action} timed out after {effective} ms")),
        }
    }

    /// Best-effort event publish. Never blocks the goal: a full channel
    /// drops the event (progress events are advisory).
    pub fn publish(&self, event_type: &str, payload: Value) {
        let _ = self.tx.try_send(ProxyMsg::Event {
            event_type: event_type.to_string(),
            payload,
        });
    }

    /// One kernel command round-trip (`list_plugins`, `get_manifest`, …).
    /// Resolves to the decoded ack `data_json` on `COMMAND_OK`; any other
    /// status surfaces as `Err` carrying the ack's error text.
    pub async fn call_command(
        &self,
        command: &str,
        params: Value,
        timeout_ms: u32,
    ) -> Result<Value, String> {
        let n = self.next_command_id.fetch_add(1, Ordering::Relaxed);
        let params_json = serde_json::to_vec(&params)
            .map_err(|e| format!("failed to encode {command} params: {e}"))?;
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ProxyMsg::Command(CommandCall {
                command_id: format!("cmd-{n}"),
                command: command.to_string(),
                params_json,
                timeout_ms,
                reply,
            }))
            .await
            .map_err(|_| format!("{command} aborted: serve loop is shutting down"))?;
        let effective = if timeout_ms == 0 { 30_000 } else { timeout_ms };
        match tokio::time::timeout(std::time::Duration::from_millis(effective as u64), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!("{command} aborted: serve loop is shutting down")),
            Err(_) => Err(format!("{command} timed out after {effective} ms")),
        }
    }
}

/// Decode a `KernelCommandAck` payload for [`Rpc::call_command`].
pub fn command_ack_result(status: i32, data_json: Vec<u8>, error: String) -> Result<Value, String> {
    if status == CommandStatus::CommandOk as i32 {
        serde_json::from_slice::<Value>(&data_json)
            .map_err(|e| format!("malformed command payload: {e}"))
    } else {
        Err(error)
    }
}

/// A fact typed in the settings belongs to no conversation, so deleting one
/// does not take it away.
const BY_USER: memory::Source<'static> = memory::Source {
    by: "user",
    goal_id: "",
    session_id: None,
};

fn told(o: &memory::Owner) -> Value {
    json!({"name": o.name, "about": o.about, "remember": o.remembers()})
}

/// Best-effort change event to publish AFTER the action response is sent
/// (the kernel namespaces the type to `plugin.agent.changed`).
#[derive(Debug)]
pub struct ChangeEvent {
    pub event_type: &'static str,
    pub payload: Value,
}

/// One handled action: the response payload plus an optional change event.
#[derive(Debug)]
pub struct ActionResult {
    pub data: Vec<u8>,
    pub event: Option<ChangeEvent>,
}

fn ok(data: Value, event: Option<ChangeEvent>) -> Result<ActionResult, String> {
    let data = serde_json::to_vec(&data).map_err(|e| format!("failed to encode response: {e}"))?;
    Ok(ActionResult { data, event })
}

fn changed(status: &str, id: &str) -> ChangeEvent {
    ChangeEvent {
        event_type: "changed",
        payload: json!({"op": status, "id": id}),
    }
}

/// Resolve one goal's LLM plan from env defaults + per-request overrides.
/// Explicit per-request fields win; an `agent_id` anywhere switches `ai`
/// into profile mode (provider/model/key resolved by `ai` itself).
fn build_plan(cfg: &GoalStartParams) -> LlmPlan {
    plan_of(&cfg.llm)
}

fn plan_of(cfg: &request::LlmOverrides) -> LlmPlan {
    let env = |k: &str| std::env::var(k).ok().filter(|s| !s.is_empty());
    let pick = |over: &Option<String>, env_key: &str| {
        over.clone().or_else(|| env(env_key)).unwrap_or_default()
    };
    LlmPlan {
        agent_id: cfg
            .agent_id
            .clone()
            .or_else(|| env("AGENT_PLUGIN_AI_AGENT_ID"))
            .unwrap_or_default(),
        provider: pick(&cfg.provider, "AGENT_PLUGIN_AI_PROVIDER"),
        base_url: pick(&cfg.base_url, "AGENT_PLUGIN_AI_BASE_URL"),
        model: pick(&cfg.model, "AGENT_PLUGIN_AI_MODEL"),
        api_key_env: pick(&cfg.api_key_env, "AGENT_PLUGIN_AI_API_KEY_ENV"),
        max_tokens: cfg
            .max_tokens
            .or_else(|| env("AGENT_PLUGIN_AI_MAX_TOKENS").and_then(|s| s.parse().ok()))
            .unwrap_or(llm::DEFAULT_MAX_TOKENS),
    }
}

fn default_title(goal: &str) -> String {
    let mut t: String = goal.chars().take(60).collect();
    if goal.chars().count() > 60 {
        t.push('…');
    }
    t
}

async fn start_goal(
    db: &Db,
    rpc: &Rpc,
    config: &Config,
    caller: &str,
    params: GoalStartParams,
) -> Result<ActionResult, String> {
    tool_index::give_way();
    let id = db.next_id().await?.to_string();
    let dedupe_key = dedupe::key(
        caller,
        params.session_id.as_deref(),
        params.source.as_deref(),
        &params.goal,
    );
    if let Some(first) =
        config
            .recent
            .claim(&dedupe_key, &id, store::now_ms(), config.dedupe_window_ms)
    {
        if let Some(reply) = join_goal(db, &first, params.background).await? {
            eprintln!("[agent] duplicate of goal {first} within the dedupe window; joined it");
            return Ok(reply);
        }
    }
    let catalog = Catalog::load_with_discovery(rpc).await?;
    // Registered before session resolve: a cancel that lands meanwhile is
    // kept as a permit and stops the engine on its first await.
    let guard = config.running.register(&id, params.cancel_key.clone())?;
    let now = store::now_ms();
    let llm = build_plan(&params);

    // Session: never fatal. Without `chats` the goal runs as it always did.
    let origin = sessions::origin(
        caller,
        params.kind.as_deref(),
        params.source.as_deref(),
        &config.local_device,
    );
    // The goal embedding runs in parallel with session resolve + history.
    let (query, (resolved, history)) = tokio::join!(
        recall::embed_goal(rpc, &params.goal, config.embed_timeout_ms),
        async {
            let resolved = sessions::resolve(
                rpc,
                config.chats_timeout_ms,
                &origin,
                params.session_id.as_deref(),
            )
            .await;
            let history = match &resolved {
                Some(r) if config.history_turns > 0 && !r.created => {
                    sessions::history(rpc, config.chats_timeout_ms, &r.id, config.history_turns)
                        .await
                }
                _ => Vec::new(),
            };
            (resolved, history)
        }
    );

    let mut doc = GoalDoc {
        id: id.clone(),
        title: params
            .title
            .clone()
            .unwrap_or_else(|| default_title(&params.goal)),
        goal: params.goal,
        context: params.context,
        persona: params.persona,
        status: store::STATUS_RUNNING.to_string(),
        final_answer: String::new(),
        error: String::new(),
        steps: Vec::new(),
        transcript: Vec::new(),
        pending_tool: String::new(),
        pending_params: Value::Null,
        native_tools_disabled: false,
        native_tools: None,
        fallback_catalog: None,
        replay_before_step: None,
        pending_calls: Default::default(),
        checkpoint: store::Checkpoint::Unknown,
        llm,
        max_steps: if params.max_steps == 0 {
            std::env::var("AGENT_PLUGIN_MAX_STEPS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(6)
                .clamp(1, request::MAX_STEPS_CAP)
        } else {
            params.max_steps
        },
        created_at_ms: now,
        updated_at_ms: now,
        tool_counts: Default::default(),
        tool_last_ms: Default::default(),
        session_id: resolved.map(|r| r.id),
        origin: Some(origin),
        history_hint: String::new(),
        named: Vec::new(),
        tool_trace: Vec::new(),
        recalled_sessions: Vec::new(),
        device_tools: device_tools::bind(caller, params.device_tools),
        device_note: params.device_note,
    };

    let entry = engine::Entry::Fresh { history, query };

    if params.background {
        // Persisted first so goal_get/goal_cancel see it at once; the
        // outcome arrives as `plugin.agent.changed` (+ `.step` progress).
        engine::persist(db, &mut doc).await?;
        let reply = summary(&doc);
        let rpc = rpc.clone();
        let config = config.clone();
        tokio::spawn(async move {
            let db = Db::new(rpc.clone(), config.db_timeout_ms);
            if let Err(e) =
                run_and_record(&db, &rpc, &config, &catalog, &mut doc, entry, guard).await
            {
                eprintln!("[agent] background goal {} failed: {e}", doc.id);
            }
            prune_goals(&db).await;
            let ev = changed(&doc.status, &doc.id);
            rpc.publish(ev.event_type, ev.payload);
        });
        return ok(reply, Some(changed(store::STATUS_RUNNING, &id)));
    }

    run_and_record(db, rpc, config, &catalog, &mut doc, entry, guard).await?;
    prune_goals(db).await;
    ok(summary(&doc), Some(changed(&doc.status, &doc.id)))
}

/// Answer a duplicate submission with the goal it duplicates: at once for a
/// background start, else once that goal leaves `running` (up to
/// [`JOIN_WAIT_MS`]). `None` when the first goal never got persisted, so the
/// duplicate runs on its own rather than hang.
async fn join_goal(db: &Db, id: &str, background: bool) -> Result<Option<ActionResult>, String> {
    let started = std::time::Instant::now();
    loop {
        match db.get(id).await? {
            Some(doc) if background || doc.status != store::STATUS_RUNNING => {
                return ok(summary(&doc), None).map(Some);
            }
            None if started.elapsed().as_millis() as u64 > JOIN_PERSIST_WAIT_MS => {
                return Ok(None);
            }
            _ if started.elapsed().as_millis() as u64 > JOIN_WAIT_MS => {
                return match db.get(id).await? {
                    Some(doc) => ok(summary(&doc), None).map(Some),
                    None => Ok(None),
                };
            }
            _ => tokio::time::sleep(std::time::Duration::from_millis(250)).await,
        }
    }
}

/// How long a duplicate waits for the first goal to finish.
const JOIN_WAIT_MS: u64 = 180_000;
/// How long a duplicate waits for the first goal to be persisted at all.
const JOIN_PERSIST_WAIT_MS: u64 = 5_000;

/// Best-effort retention: bound the store so it doesn't grow forever.
/// No-op unless the operator opted in via AGENT_PLUGIN_GOAL_RETENTION_LIMIT
/// (store::retention_limit()); a prune failure never fails a goal.
async fn prune_goals(db: &Db) {
    if let Err(e) = db.prune(store::retention_limit()).await {
        eprintln!("[agent] goal retention prune failed: {e}");
    }
}

/// Write the finished turn to `chats` in the background: the caller's reply
/// never waits on it. No-op for unfinished goals (see `sessions::turn_status`).
fn record_turn(rpc: &Rpc, config: &Config, doc: &GoalDoc) {
    if doc.session_id.is_none() || sessions::turn_status(&doc.status).is_none() {
        return;
    }
    let rpc = rpc.clone();
    let doc = doc.clone();
    let timeout = config.chats_timeout_ms;
    tokio::spawn(async move { sessions::append_turn(&rpc, timeout, &doc).await });
}

/// `engine::run` plus the chat turn. When the engine itself fails (storage
/// or transcript budget), the goal is still ended as `error` (persisted best
/// effort) and its turn is recorded as `failed`; the error is returned as before.
async fn run_and_record(
    db: &Db,
    rpc: &Rpc,
    config: &Config,
    catalog: &Catalog,
    doc: &mut GoalDoc,
    entry: engine::Entry,
    guard: running::Guard,
) -> Result<(), String> {
    let stop = Arc::clone(&guard.stop);
    let outcome = {
        let run = engine::run(db, rpc, config, catalog, doc, entry);
        tokio::pin!(run);
        tokio::select! {
            r = &mut run => Some(r),
            _ = stop.notified() => None,
        }
    };
    let Some(result) = outcome else {
        // Cancelled: the engine future is dropped mid-step; an in-flight
        // tool call finishes on its plugin but its result is discarded.
        doc.status = store::STATUS_CANCELLED.to_string();
        doc.pending_tool.clear();
        doc.pending_params = Value::Null;
        engine::next_step(doc, "cancelled", json!({}));
        if let Err(pe) = engine::persist(db, doc).await {
            eprintln!("[agent] could not persist cancelled goal {}: {pe}", doc.id);
        }
        record_turn(rpc, config, doc);
        return Ok(());
    };
    if let Err(e) = &result {
        doc.status = store::STATUS_ERROR.to_string();
        doc.error = e.clone();
        engine::next_step(doc, "error", json!({"error": e}));
        if let Err(pe) = engine::persist(db, doc).await {
            eprintln!("[agent] could not persist failed goal {}: {pe}", doc.id);
        }
    }
    record_turn(rpc, config, doc);
    result
}

async fn resume_goal(
    db: &Db,
    rpc: &Rpc,
    config: &Config,
    id: &str,
    approve: bool,
    approval_step: Option<u32>,
) -> Result<ActionResult, String> {
    let guard = config.running.register(id, None)?;
    let mut doc = db
        .get(id)
        .await?
        .ok_or_else(|| format!("goal not found: {id}"))?;
    if doc.status == store::STATUS_RUNNING && approve && approval_step.is_none() {
        if doc.checkpoint != store::Checkpoint::Replayable {
            return Err(format!("goal {id} has no safe restart checkpoint; reconcile any in-flight tool before starting a new goal"));
        }
        let catalog = Catalog::load_with_discovery(rpc).await?;
        run_and_record(
            db,
            rpc,
            config,
            &catalog,
            &mut doc,
            engine::Entry::Recovered,
            guard,
        )
        .await?;
        return ok(summary(&doc), Some(changed(&doc.status, &doc.id)));
    }
    if doc.status != store::STATUS_NEEDS_CONFIRMATION {
        return Err(format!(
            "goal \"{id}\" is not awaiting confirmation (status: {})",
            doc.status
        ));
    }

    doc.check_approval_step(approval_step)?;
    if !approve {
        let tool = doc.pending_tool.clone();
        doc.status = store::STATUS_DECLINED.to_string();
        doc.pending_tool.clear();
        doc.pending_params = Value::Null;
        doc.final_answer = format!("Operator declined the proposed call of \"{tool}\".");
        doc.steps.push(store::StepRec {
            n: doc.steps.iter().map(|s| s.n).max().unwrap_or(0) + 1,
            kind: "declined".to_string(),
            detail: json!({"tool": tool}),
        });
        engine::persist(db, &mut doc).await?;
        record_turn(rpc, config, &doc);
        return ok(summary(&doc), Some(changed(&doc.status, &doc.id)));
    }

    let catalog = Catalog::load_with_discovery(rpc).await?;
    run_and_record(
        db,
        rpc,
        config,
        &catalog,
        &mut doc,
        engine::Entry::ApprovedResume,
        guard,
    )
    .await?;
    ok(summary(&doc), Some(changed(&doc.status, &doc.id)))
}

/// Response summary: everything except the bulky transcript.
fn summary(doc: &GoalDoc) -> Value {
    json!({
        "id": doc.id,
        "status": doc.status,
        "title": doc.title,
        "final_answer": doc.final_answer,
        "error": doc.error,
        "steps": doc.steps,
        "pending_tool": doc.pending_tool,
        "approval_step": doc.approval_step(),
        "max_steps": doc.max_steps,
        "session_id": doc.session_id,
    })
}

/// Handle one kernel-routed action. Storage failures surface as `Err` →
/// `ACTION_ERROR`; reading a missing goal is a `{"found": false}` result —
/// resuming a missing one is an error (house rule: updates of missing
/// entities fail, reads don't).
pub async fn handle_action(
    rpc: Rpc,
    config: &Config,
    caller: &str,
    action: &str,
    params_json: &[u8],
) -> Result<ActionResult, String> {
    if action == "agent_status" {
        let data = serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "warnings": selfcheck::warnings(),
        }))
        .map_err(|e| format!("failed to encode response: {e}"))?;
        return Ok(ActionResult { data, event: None });
    }
    let req = request::parse_request(action, params_json)?;
    let db = Db::new(rpc.clone(), config.db_timeout_ms);
    match req {
        AgentRequest::GoalStart(params) => start_goal(&db, &rpc, config, caller, *params).await,
        AgentRequest::GoalGet { id } => match db.get(&id).await? {
            Some(mut doc) => {
                sessions::redact_goal(&mut doc);
                let mut view = json!(doc);
                view["approval_step"] = json!(doc.approval_step());
                ok(json!({"found": true, "goal": view}), None)
            }
            None => ok(json!({"found": false, "goal": null}), None),
        },
        AgentRequest::GoalPrepare { agent_id } => {
            tool_index::give_way();
            let plan = plan_of(&request::LlmOverrides {
                agent_id,
                ..Default::default()
            });
            ok(llm::warm_connection(&rpc, &plan).await?, None)
        }
        AgentRequest::GoalList { limit } => {
            let goals = db.list_summaries(limit).await?;
            ok(json!({"total": goals.len(), "goals": goals}), None)
        }
        AgentRequest::GoalResume {
            id,
            approve,
            approval_step,
        } => resume_goal(&db, &rpc, config, &id, approve, approval_step).await,
        AgentRequest::ToolsList => {
            let catalog = Catalog::load_with_discovery(&rpc).await?;
            ok(
                json!({
                    "tools": catalog.tools,
                    "allowed_actions": catalog.allowed_actions,
                    "tools_file_set": catalog.tools_file_set,
                }),
                None,
            )
        }
        AgentRequest::MemoryForget { query } => match memory::forget(&rpc, &query).await? {
            Some(id) => ok(json!({"forgotten": true, "id": id}), None),
            None => ok(json!({"forgotten": false, "id": null}), None),
        },
        AgentRequest::MemoryClear => {
            let deleted = memory::clear(&rpc).await?;
            ok(json!({"cleared": deleted}), None)
        }
        AgentRequest::MemoryForgetSession { session_id } => {
            let deleted = memory::forget_session(&rpc, &session_id).await?;
            ok(json!({"deleted": deleted}), None)
        }
        AgentRequest::GoalDelete { id } => {
            // A running goal is persisted again by its engine after each step,
            // which would resurrect a doc the history cascade deleted. Refuse;
            // the cascade retries with backoff once the goal has finished.
            // A parked `needs_confirmation` goal is not running and may go.
            if let Some(doc) = db.get(&id).await? {
                if doc.status == store::STATUS_RUNNING {
                    return Err(format!(
                        "goal {id} is still running; retry after it finishes"
                    ));
                }
            }
            let deleted = db.delete(&id).await?;
            ok(json!({"deleted": deleted}), None)
        }
        AgentRequest::GoalCancel { id, cancel_key } => {
            let ids = config.running.cancel(id.as_deref(), cancel_key.as_deref());
            ok(json!({"cancelled": !ids.is_empty(), "ids": ids}), None)
        }
        AgentRequest::MemoryList => {
            let (facts, owner) = tokio::join!(memory::list(&rpc), memory::owner(&rpc));
            let (facts, owner) = (facts?, owner?);
            ok(
                json!({"total": facts.len(), "facts": facts, "owner": told(&owner)}),
                None,
            )
        }
        AgentRequest::MemoryAdd { text } => {
            let fact = memory::save(&rpc, &text, None, BY_USER).await?;
            ok(json!({"fact": fact}), None)
        }
        AgentRequest::MemoryEdit { id, text } => {
            let fact = memory::save(&rpc, &text, Some(&id), BY_USER).await?;
            ok(json!({"fact": fact}), None)
        }
        AgentRequest::MemoryRemove { id } => {
            let removed = memory::remove(&rpc, &id).await?.is_some();
            ok(json!({"removed": removed}), None)
        }
        AgentRequest::OwnerSet {
            name,
            about,
            remember,
        } => {
            let owner = memory::owner_set(&rpc, name, about, remember).await?;
            ok(json!({"owner": told(&owner)}), None)
        }
        AgentRequest::RoutineList => {
            let book = routines::store::load(&rpc, config.db_timeout_ms).await;
            ok(
                json!({"total": book.routines.len(), "routines": book.routines}),
                None,
            )
        }
        AgentRequest::RoutineDelete { id } => {
            let deleted = routines::store::update(&rpc, config.db_timeout_ms, |book| {
                let before = book.routines.len();
                book.routines.retain(|r| r.id != id);
                let deleted = book.routines.len() != before;
                (deleted, deleted)
            })
            .await?;
            ok(json!({"deleted": deleted}), None)
        }
        AgentRequest::RoutineMine => {
            let catalog = Catalog::load_with_discovery(&rpc).await?;
            ok(routines::mine::run(&rpc, &db, &catalog).await?, None)
        }
    }
}

/// Nightly routine mining: sleep until the configured local time, mine,
/// repeat. Errors are logged; the loop never exits while the plugin runs.
pub async fn routine_mining_loop(rpc: Rpc, config: Arc<Config>) {
    loop {
        let delay = routines::next_run_delay(chrono::Local::now(), routines::mining_at());
        tokio::time::sleep(delay).await;
        let db = Db::new(rpc.clone(), config.db_timeout_ms);
        let result = match Catalog::load_with_discovery(&rpc).await {
            Ok(catalog) => routines::mine::run(&rpc, &db, &catalog).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            eprintln!("[agent] routines: nightly mining failed: {e}");
        }
    }
}
