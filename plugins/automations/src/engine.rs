//! The rules engine.
//!
//! Rules are read from `database` once and kept in memory; every change
//! goes to `database` first and to the cache after it succeeded. An event
//! is matched against the cache — no database round-trip per event, which
//! matters once chatty streams (mqtt) drive rules.
//!
//! Firing: the match, the cooldown check and the fire mark happen under one
//! lock, so two events arriving together cannot both pass a cooldown.
//! Dispatch runs outside the lock; its outcome is merged back into the
//! cached rule and persisted.
//!
//! Safety rails (unchanged from 0.1):
//! - only events the operator subscribed via `AUTOMATIONS_PLUGIN_EVENT_TYPES`
//!   reach rules (default-deny), and the kernel's own allowlist applies too;
//! - `requires_confirmation` rules never dispatch; they publish
//!   `needs_confirmation`;
//! - cooldowns are marked BEFORE dispatch (at-most-once per window);
//! - dispatched actions run under this plugin's own grants (T-19), and a rule
//!   that uses more than the plugin's own permissions needs the person's yes
//!   to that rule (see [`crate::approval`]).

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::approval::{self, Approved, Needs};
use crate::request::{AutomationRequest, TestTarget};
use crate::store::{self, Db, FireRecord, RuleDoc};
use crate::{pattern, template, Kernel};

pub const DISPATCH_TIMEOUT_MS: u32 = 30_000;
pub const DB_TIMEOUT_MS: u32 = 5_000;
/// Cap on a rule's params after templating; placeholders can pull in
/// arbitrarily large event values.
pub const MAX_RENDERED_PARAMS_BYTES: usize = 64 * 1024;

pub struct Engine {
    kernel: Arc<dyn Kernel>,
    db: Db,
    /// Operator's `AUTOMATIONS_PLUGIN_EVENT_TYPES` (types or patterns).
    subscribed: Vec<String>,
    /// Operator's `AUTOMATIONS_PLUGIN_APPROVED`.
    approved: Approved,
    /// id → rule; `None` until first loaded from `database`.
    rules: Mutex<Option<BTreeMap<String, RuleDoc>>>,
}

fn ok(v: Value) -> Result<Value, String> {
    Ok(v)
}

/// A rule's params for one fire, rendered against the payload.
fn render_params(spec: &store::ActionSpec, payload: &Value) -> Result<Value, String> {
    let params = if template::has_placeholders(&spec.params_json) {
        template::render(&spec.params_json, payload)
    } else {
        spec.params_json.clone()
    };
    let size = serde_json::to_vec(&params).map(|v| v.len()).unwrap_or(0);
    if size > MAX_RENDERED_PARAMS_BYTES {
        return Err(format!(
            "{}: rendered params exceed {} KiB",
            spec.target_action,
            MAX_RENDERED_PARAMS_BYTES / 1024
        ));
    }
    Ok(params)
}

fn short_names(perms: &std::collections::BTreeSet<String>) -> String {
    let short = |p: &String| p.trim_start_matches("PERMISSION_").to_ascii_lowercase();
    perms.iter().map(short).collect::<Vec<_>>().join(", ")
}

impl Engine {
    pub fn new(kernel: Arc<dyn Kernel>, subscribed: Vec<String>) -> Self {
        Self {
            db: Db::new(kernel.clone(), DB_TIMEOUT_MS),
            kernel,
            subscribed,
            approved: Approved::default(),
            rules: Mutex::new(None),
        }
    }

    pub fn with_approved(mut self, approved: Approved) -> Self {
        self.approved = approved;
        self
    }

    /// For the lists: a kernel that does not answer only costs the marks.
    async fn needs(&self) -> Option<Needs> {
        self.kernel.action_permissions().await.ok().flatten()
    }

    /// A rule without its fire history (keeps `rule_list` small for the
    /// agent), with what the person has to approve, if anything.
    fn summary(&self, rule: &RuleDoc, needs: Option<&Needs>) -> Value {
        let mut v = serde_json::to_value(rule).unwrap_or(Value::Null);
        let Some(o) = v.as_object_mut() else {
            return v;
        };
        o.remove("history");
        let needed = needs.map(|n| approval::needed(rule, n)).unwrap_or_default();
        if !needed.is_empty() {
            o.insert(
                "approved".into(),
                self.approved.allows(rule, &needed).into(),
            );
            o.insert("approval_key".into(), approval::key(rule).into());
            o.insert("needs".into(), json!(needed));
        }
        v
    }

    /// Why `rule` may not run now.
    async fn refusal(&self, rule: &RuleDoc) -> Option<String> {
        if self.approved == Approved::All {
            return None;
        }
        match self.kernel.action_permissions().await {
            Ok(Some(needs)) => {
                let needed = approval::needed(rule, &needs);
                (!self.approved.allows(rule, &needed)).then(|| {
                    format!(
                        "waits for approval: the user has to allow this rule to use {} on the \
                         Automations page of Vynkor",
                        short_names(&needed)
                    )
                })
            }
            // such a kernel gives this plugin nothing beyond its manifest
            Ok(None) => None,
            Err(e) => Some(format!("cannot tell what the actions need: {e}")),
        }
    }

    pub fn subscribed(&self) -> &[String] {
        &self.subscribed
    }

    /// The cache, loading it on first use.
    async fn loaded(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<BTreeMap<String, RuleDoc>>>, String> {
        let mut guard = self.rules.lock().await;
        if guard.is_none() {
            let list = self.db.list().await?;
            *guard = Some(list.into_iter().map(|r| (r.id.clone(), r)).collect());
        }
        Ok(guard)
    }

    fn covered(&self, trigger: &str) -> bool {
        self.subscribed.iter().any(|s| pattern::covers(s, trigger))
    }

    pub async fn handle(&self, req: AutomationRequest) -> Result<Value, String> {
        match req {
            AutomationRequest::RuleSet { doc } => self.rule_set(*doc).await,
            AutomationRequest::RuleGet { id } => {
                let needs = self.needs().await;
                let guard = self.loaded().await?;
                let rule = guard.as_ref().and_then(|m| m.get(&id));
                ok(
                    json!({"found": rule.is_some(), "rule": rule.map(|r| self.summary(r, needs.as_ref()))}),
                )
            }
            AutomationRequest::RuleList => {
                let needs = self.needs().await;
                let guard = self.loaded().await?;
                let map = guard.as_ref().expect("loaded");
                let mut rules: Vec<&RuleDoc> = map.values().collect();
                rules.sort_by_key(|r| std::cmp::Reverse(r.id.parse::<u64>().unwrap_or(0)));
                ok(json!({
                    "total": rules.len(),
                    "rules": rules.into_iter().map(|r| self.summary(r, needs.as_ref())).collect::<Vec<_>>(),
                }))
            }
            AutomationRequest::RuleDelete { id } => {
                let mut guard = self.loaded().await?;
                let deleted = self.db.delete(&id).await?;
                guard.as_mut().expect("loaded").remove(&id);
                ok(json!({"deleted": deleted}))
            }
            AutomationRequest::RuleEnable { id, enabled } => {
                let mut guard = self.loaded().await?;
                let map = guard.as_mut().expect("loaded");
                let mut rule = map
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| format!("rule not found: {id}"))?;
                rule.enabled = enabled;
                rule.updated_at_ms = store::now_ms();
                self.db.put(&rule).await?;
                map.insert(id.clone(), rule);
                ok(json!({"id": id, "enabled": enabled}))
            }
            AutomationRequest::RuleHistory { id } => {
                let guard = self.loaded().await?;
                let rule = guard
                    .as_ref()
                    .and_then(|m| m.get(&id))
                    .ok_or_else(|| format!("rule not found: {id}"))?;
                let mut fires = rule.history.clone();
                fires.reverse();
                ok(json!({
                    "id": id,
                    "fire_count": rule.fire_count,
                    "last_error": rule.last_error,
                    "fires": fires,
                }))
            }
            AutomationRequest::RuleTest {
                target,
                payload,
                event_type,
            } => self.rule_test(target, payload, event_type).await,
        }
    }

    async fn rule_set(&self, mut doc: RuleDoc) -> Result<Value, String> {
        let needs = self.needs().await;
        let mut guard = self.loaded().await?;
        let map = guard.as_mut().expect("loaded");
        if doc.id.is_empty() {
            if map.len() >= store::MAX_RULES {
                return Err(format!("rule cap reached ({})", store::MAX_RULES));
            }
            doc.id = self.db.next_id().await?.to_string();
        } else if let Some(existing) = map.get(&doc.id) {
            doc.created_at_ms = existing.created_at_ms;
            doc.last_fired_ms = existing.last_fired_ms;
            doc.fire_count = existing.fire_count;
            doc.last_error = existing.last_error.clone();
            doc.history = existing.history.clone();
        } else {
            return Err(format!("rule not found: {}", doc.id));
        }
        doc.updated_at_ms = store::now_ms();
        self.db.put(&doc).await?;
        let mut out = json!({"id": doc.id, "stored": true});
        if !self.covered(&doc.trigger.event_type) {
            out["warning"] = json!(format!(
                "trigger {} is not in AUTOMATIONS_PLUGIN_EVENT_TYPES ({}): the rule is \
                 stored but will not fire until the event is allowed: call \
                 automation_event_allow if you have it, else the operator adds it there and \
                 to the drop-in's allowed_events",
                doc.trigger.event_type,
                if self.subscribed.is_empty() {
                    "empty".to_string()
                } else {
                    self.subscribed.join(", ")
                }
            ));
        }
        let needed = needs
            .map(|n| approval::needed(&doc, &n))
            .unwrap_or_default();
        if !self.approved.allows(&doc, &needed) {
            out["needs_approval"] = json!(format!(
                "the rule is stored but will not run until the user allows it to use {}: ask \
                 them to open Automations in Vynkor and press Allow next to the rule. No \
                 tool can do this for them",
                short_names(&needed)
            ));
        }
        map.insert(doc.id.clone(), doc);
        Ok(out)
    }

    async fn rule_test(
        &self,
        target: TestTarget,
        payload: Value,
        event_type: Option<String>,
    ) -> Result<Value, String> {
        let rule = match target {
            TestTarget::Draft(r) => *r,
            TestTarget::Stored(id) => self
                .loaded()
                .await?
                .as_ref()
                .and_then(|m| m.get(&id).cloned())
                .ok_or_else(|| format!("rule not found: {id}"))?,
        };
        let event_type = event_type.unwrap_or_else(|| rule.trigger.event_type.clone());
        let trigger_matches = rule.matches_event(&event_type);
        let conditions_hold = rule.conditions_hold(&payload);
        let now = store::now_ms();
        let cooldown_ok = rule.cooldown_ok(now);
        let time_window_ok = rule.time_window_ok(now);
        let subscribed = self.covered(&rule.trigger.event_type);
        let refusal = self.refusal(&rule).await;
        let actions: Vec<Value> = rule
            .actions
            .iter()
            .map(|a| match render_params(a, &payload) {
                Ok(p) => json!({"target_action": a.target_action, "params": p}),
                Err(e) => json!({"target_action": a.target_action, "error": e}),
            })
            .collect();
        ok(json!({
            "event_type": event_type,
            "trigger_matches": trigger_matches,
            "subscribed": subscribed,
            "enabled": rule.enabled,
            "conditions_hold": conditions_hold,
            "cooldown_ok": cooldown_ok,
            "time_window_ok": time_window_ok,
            "requires_confirmation": rule.requires_confirmation,
            "would_fire": rule.enabled && trigger_matches && subscribed && conditions_hold
                && cooldown_ok && time_window_ok && !rule.requires_confirmation
                && refusal.is_none(),
            "refusal": refusal,
            "actions": actions,
        }))
    }

    /// Evaluate one delivered event and fire the rules it matches. Returns
    /// how many rules fired (dispatched or held).
    pub async fn on_event(&self, event_type: &str, payload: &Value) -> usize {
        if !self
            .subscribed
            .iter()
            .any(|s| pattern::matches(s, event_type))
        {
            return 0;
        }
        // Match, check cooldown and mark under one lock.
        let firing: Vec<RuleDoc> = {
            let mut guard = match self.loaded().await {
                Ok(g) => g,
                Err(e) => {
                    eprintln!("[automations] loading rules failed for {event_type}: {e}");
                    return 0;
                }
            };
            let now = store::now_ms();
            guard
                .as_mut()
                .expect("loaded")
                .values_mut()
                .filter(|r| {
                    r.enabled
                        && r.matches_event(event_type)
                        && r.conditions_hold(payload)
                        && r.cooldown_ok(now)
                        && r.time_window_ok(now)
                })
                .map(|r| {
                    r.last_fired_ms = now;
                    r.fire_count += 1;
                    r.clone()
                })
                .collect()
        };
        let fired = firing.len();
        for rule in firing {
            self.fire(rule, event_type, payload).await;
        }
        fired
    }

    async fn fire(&self, rule: RuleDoc, event_type: &str, payload: &Value) {
        let mut record = FireRecord {
            at_ms: rule.last_fired_ms,
            event_type: event_type.to_string(),
            outcome: "dispatched".into(),
            actions_done: 0,
            error: String::new(),
        };
        if rule.requires_confirmation {
            record.outcome = "held".into();
            self.kernel.publish(
                "needs_confirmation",
                &json!({
                    "rule_id": rule.id,
                    "name": rule.name,
                    "actions": rule.actions.iter().map(|a| &a.target_action).collect::<Vec<_>>(),
                    "action": rule.actions.first().map(|a| &a.target_action),
                    "event_type": event_type,
                }),
            );
        } else if let Some(why) = self.refusal(&rule).await {
            eprintln!("[automations] rule {}: {why}", rule.id);
            record.outcome = "failed".into();
            record.error = why;
        } else {
            for spec in &rule.actions {
                let result = match render_params(spec, payload) {
                    Ok(params) => self
                        .kernel
                        .call(&spec.target_action, params, DISPATCH_TIMEOUT_MS)
                        .await
                        .map_err(|e| format!("{}: {e}", spec.target_action)),
                    Err(e) => Err(e),
                };
                match result {
                    Ok(_) => record.actions_done += 1,
                    Err(e) => {
                        eprintln!("[automations] rule {} -> {e}", rule.id);
                        record.outcome = "failed".into();
                        record.error = e;
                        break;
                    }
                }
            }
        }
        let ok = record.outcome != "failed";
        let outcome = record.outcome.clone();
        // Merge into the cached rule (it may have been edited meanwhile).
        let snapshot = {
            let mut guard = self.rules.lock().await;
            match guard.as_mut().and_then(|m| m.get_mut(&rule.id)) {
                Some(cached) => {
                    if outcome != "held" {
                        cached.last_error = record.error.clone();
                    }
                    cached.record(record);
                    Some(cached.clone())
                }
                None => None, // deleted while firing
            }
        };
        if let Some(r) = snapshot {
            if let Err(e) = self.db.put(&r).await {
                eprintln!("[automations] persisting rule {} failed: {e}", r.id);
            }
        }
        if outcome != "held" {
            self.kernel.publish(
                "triggered",
                &json!({
                    "rule_id": rule.id,
                    "name": rule.name,
                    "event_type": event_type,
                    "ok": ok,
                }),
            );
        }
    }
}

#[cfg(test)]
pub mod fake {
    //! In-memory `database` plus recorded dispatches and publishes.
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    pub struct FakeKernel {
        pub kv: StdMutex<BTreeMap<String, Value>>,
        pub calls: StdMutex<Vec<(String, Value)>>,
        pub published: StdMutex<Vec<(String, Value)>>,
        /// target actions that fail
        pub failing: StdMutex<Vec<String>>,
        /// what the kernel says the actions need; None: it does not tell
        pub needs: StdMutex<Option<Needs>>,
        pub kernel_silent: StdMutex<bool>,
        /// delay for dispatched (non-db) actions
        pub delay_ms: StdMutex<u64>,
    }

    impl FakeKernel {
        pub fn db_calls(&self) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.0.starts_with("db_"))
                .count()
        }
        pub fn dispatched(&self) -> Vec<(String, Value)> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| !c.0.starts_with("db_"))
                .cloned()
                .collect()
        }
    }

    #[async_trait]
    impl Kernel for FakeKernel {
        async fn call(&self, action: &str, p: Value, _t: u32) -> Result<Value, String> {
            self.calls.lock().unwrap().push((action.into(), p.clone()));
            let key = || p["key"].as_str().unwrap_or("").to_string();
            match action {
                "db_incr" => {
                    let mut kv = self.kv.lock().unwrap();
                    let n = kv.get(&key()).and_then(Value::as_u64).unwrap_or(0) + 1;
                    kv.insert(key(), json!(n));
                    Ok(json!({"value": n}))
                }
                "db_set" => {
                    self.kv.lock().unwrap().insert(key(), p["value"].clone());
                    Ok(json!({"ok": true}))
                }
                "db_delete" => {
                    Ok(json!({"deleted": self.kv.lock().unwrap().remove(&key()).is_some()}))
                }
                "db_keys" => {
                    let prefix = p["prefix"].as_str().unwrap_or("");
                    let keys: Vec<String> = self
                        .kv
                        .lock()
                        .unwrap()
                        .keys()
                        .filter(|k| k.starts_with(prefix))
                        .cloned()
                        .collect();
                    Ok(json!({"keys": keys}))
                }
                "db_batch_get" => {
                    let kv = self.kv.lock().unwrap();
                    let mut values = serde_json::Map::new();
                    for k in p["keys"].as_array().unwrap() {
                        let k = k.as_str().unwrap();
                        if let Some(v) = kv.get(k) {
                            values.insert(k.into(), v.clone());
                        }
                    }
                    Ok(json!({"values": values}))
                }
                other => {
                    let delay = *self.delay_ms.lock().unwrap();
                    if delay > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    }
                    if self.failing.lock().unwrap().iter().any(|f| f == other) {
                        Err("boom".into())
                    } else {
                        Ok(json!({"ok": true}))
                    }
                }
            }
        }

        async fn action_permissions(&self) -> Result<Option<Needs>, String> {
            if *self.kernel_silent.lock().unwrap() {
                return Err("timed out".into());
            }
            Ok(self.needs.lock().unwrap().clone())
        }

        fn publish(&self, kind: &str, payload: &Value) {
            self.published
                .lock()
                .unwrap()
                .push((kind.into(), payload.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeKernel;
    use super::*;
    use crate::request::parse_request;

    fn engine(subscribed: &[&str]) -> (Arc<FakeKernel>, Engine) {
        let k = Arc::new(FakeKernel::default());
        let e = Engine::new(
            k.clone(),
            subscribed.iter().map(|s| s.to_string()).collect(),
        );
        (k, e)
    }

    async fn call(e: &Engine, action: &str, params: Value) -> Result<Value, String> {
        e.handle(parse_request(action, params.to_string().as_bytes())?)
            .await
    }

    #[tokio::test]
    async fn set_fire_and_history() {
        let (k, e) = engine(&["plugin.presence.*"]);
        let r = call(&e, "rule_set", json!({
            "name": "welcome",
            "trigger": {"event_type": "plugin.presence.arrived"},
            "conditions": [{"path": "/person", "in": ["Ann", "Bob"]}],
            "actions": [
                {"target_action": "home_set", "params_json": {"device": "hall", "command": "on"}},
                {"target_action": "notify_send", "params_json": {"message": "{{/person}} is home"}}
            ]
        })).await.unwrap();
        assert_eq!(r["id"], "1");
        assert!(r.get("warning").is_none());

        assert_eq!(
            e.on_event("plugin.presence.arrived", &json!({"person": "Eve"}))
                .await,
            0
        );
        assert_eq!(
            e.on_event("plugin.presence.arrived", &json!({"person": "Ann"}))
                .await,
            1
        );
        let d = k.dispatched();
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].0, "home_set");
        assert_eq!(d[1].1, json!({"message": "Ann is home"}));
        let pubs = k.published.lock().unwrap().clone();
        assert_eq!(pubs[0].0, "triggered");
        assert_eq!(pubs[0].1["ok"], true);

        let h = call(&e, "rule_history", json!({"id": "1"})).await.unwrap();
        assert_eq!(h["fire_count"], 1);
        assert_eq!(h["fires"][0]["outcome"], "dispatched");
        assert_eq!(h["fires"][0]["actions_done"], 2);
        // persisted
        assert_eq!(k.kv.lock().unwrap()["rule:1"]["fire_count"], 1);
    }

    fn network_rule(url: &str) -> Value {
        json!({
            "trigger": {"event_type": "plugin.presence.arrived"},
            "actions": [
                {"target_action": "notify_send"},
                {"target_action": "http_request", "params_json": {"url": url}}
            ]
        })
    }

    fn network_needed(k: &FakeKernel) {
        *k.needs.lock().unwrap() = approval::from_plugins(&json!([
            {"action_permissions": {"http_request": "PERMISSION_NETWORK",
                                    "notify_send": "PERMISSION_NOTIFY"}}
        ]));
    }

    #[tokio::test]
    async fn a_rule_beyond_the_own_permissions_waits_for_its_yes() {
        let (k, e) = engine(&["plugin.presence.*"]);
        network_needed(&k);
        let r = call(&e, "rule_set", network_rule("http://a"))
            .await
            .unwrap();
        assert!(r["needs_approval"].as_str().unwrap().contains("network"));
        e.on_event("plugin.presence.arrived", &json!({})).await;
        assert!(k.dispatched().is_empty(), "not even its first action");
        let h = call(&e, "rule_history", json!({"id": "1"})).await.unwrap();
        assert!(h["last_error"].as_str().unwrap().contains("approval"));

        let list = call(&e, "rule_list", json!({})).await.unwrap();
        let rule = &list["rules"][0];
        assert_eq!(rule["needs"], json!(["PERMISSION_NETWORK"]));
        assert_eq!(rule["approved"], false);

        // the yes, as the app writes it; the plugin starts anew with it
        let yes = format!("1:{}:network", rule["approval_key"].as_str().unwrap());
        let e = Engine::new(k.clone(), vec!["plugin.presence.*".into()])
            .with_approved(Approved::parse(&yes));
        let t = call(&e, "rule_test", json!({"id": "1", "payload": {}}))
            .await
            .unwrap();
        assert_eq!(t["would_fire"], true);
        e.on_event("plugin.presence.arrived", &json!({})).await;
        assert_eq!(k.dispatched().len(), 2);

        // another address is another rule
        let mut edited = network_rule("http://b");
        edited["id"] = json!("1");
        call(&e, "rule_set", edited).await.unwrap();
        e.on_event("plugin.presence.arrived", &json!({})).await;
        assert_eq!(k.dispatched().len(), 2);
    }

    #[tokio::test]
    async fn a_silent_kernel_stops_a_rule_and_an_old_one_does_not() {
        let (k, e) = engine(&["plugin.presence.*"]);
        call(&e, "rule_set", network_rule("http://a"))
            .await
            .unwrap();
        *k.kernel_silent.lock().unwrap() = true;
        e.on_event("plugin.presence.arrived", &json!({})).await;
        assert!(k.dispatched().is_empty());
        // before 0.1.19 the kernel itself refuses what was not granted
        *k.kernel_silent.lock().unwrap() = false;
        e.on_event("plugin.presence.arrived", &json!({})).await;
        assert_eq!(k.dispatched().len(), 2);
    }

    #[tokio::test]
    async fn events_do_not_hit_the_database_per_event() {
        let (k, e) = engine(&["plugin.mqtt.message"]);
        call(
            &e,
            "rule_set",
            json!({
                "trigger": {"event_type": "plugin.mqtt.message"},
                "conditions": [{"path": "/topic", "equals": "door/open"}],
                "action": {"target_action": "notify_send"}
            }),
        )
        .await
        .unwrap();
        let before = k.db_calls();
        for _ in 0..100 {
            e.on_event("plugin.mqtt.message", &json!({"topic": "sensor/temp"}))
                .await;
        }
        assert_eq!(
            k.db_calls(),
            before,
            "non-matching events must not touch the database"
        );
    }

    #[tokio::test]
    async fn rules_load_from_database_once() {
        let (k, e) = engine(&["a.b"]);
        k.kv.lock().unwrap().insert(
            "rule:9".into(),
            json!({"id": "9", "enabled": true, "trigger": {"event_type": "a.b"},
                   "action": {"target_action": "x", "params_json": {}},
                   "created_at_ms": 0, "updated_at_ms": 0}),
        );
        assert_eq!(e.on_event("a.b", &json!({})).await, 1, "0.1 rule fires");
        e.on_event("a.b", &json!({})).await;
        let loads = k
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.0 == "db_keys")
            .count();
        assert_eq!(loads, 1);
    }

    #[tokio::test]
    async fn concurrent_events_respect_the_cooldown() {
        let (k, e) = engine(&["a.b"]);
        *k.delay_ms.lock().unwrap() = 50;
        call(
            &e,
            "rule_set",
            json!({"trigger": {"event_type": "a.b"}, "cooldown_ms": 60000,
                                    "action": {"target_action": "x"}}),
        )
        .await
        .unwrap();
        let e = Arc::new(e);
        let tasks: Vec<_> = (0..5)
            .map(|_| {
                let e = e.clone();
                tokio::spawn(async move { e.on_event("a.b", &json!({})).await })
            })
            .collect();
        let mut fired = 0;
        for t in tasks {
            fired += t.await.unwrap();
        }
        assert_eq!(fired, 1);
        assert_eq!(k.dispatched().len(), 1);
    }

    #[tokio::test]
    async fn failing_action_stops_the_rest_and_is_recorded() {
        let (k, e) = engine(&["a.b"]);
        k.failing.lock().unwrap().push("first".into());
        call(
            &e,
            "rule_set",
            json!({"trigger": {"event_type": "a.b"},
            "actions": [{"target_action": "first"}, {"target_action": "second"}]}),
        )
        .await
        .unwrap();
        e.on_event("a.b", &json!({})).await;
        assert_eq!(k.dispatched().len(), 1);
        let h = call(&e, "rule_history", json!({"id": "1"})).await.unwrap();
        assert_eq!(h["fires"][0]["outcome"], "failed");
        assert_eq!(h["fires"][0]["actions_done"], 0);
        assert!(h["last_error"].as_str().unwrap().contains("first: boom"));
        assert_eq!(k.published.lock().unwrap()[0].1["ok"], false);
    }

    #[tokio::test]
    async fn enable_disable_and_set_can_disable() {
        let (k, e) = engine(&["a.b"]);
        call(
            &e,
            "rule_set",
            json!({"trigger": {"event_type": "a.b"},
                                    "action": {"target_action": "x"}}),
        )
        .await
        .unwrap();
        call(&e, "rule_enable", json!({"id": "1", "enabled": false}))
            .await
            .unwrap();
        assert_eq!(e.on_event("a.b", &json!({})).await, 0);
        call(&e, "rule_enable", json!({"id": "1", "enabled": true}))
            .await
            .unwrap();
        assert_eq!(e.on_event("a.b", &json!({})).await, 1);
        // 0.1 bug: rule_set with enabled:false re-enabled the rule
        call(
            &e,
            "rule_set",
            json!({"id": "1", "enabled": false, "trigger": {"event_type": "a.b"},
                                    "action": {"target_action": "x"}}),
        )
        .await
        .unwrap();
        assert_eq!(e.on_event("a.b", &json!({})).await, 0);
        assert_eq!(k.kv.lock().unwrap()["rule:1"]["enabled"], false);
        assert!(call(&e, "rule_enable", json!({"id": "7", "enabled": true}))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn confirmation_hold() {
        let (k, e) = engine(&["a.b"]);
        call(
            &e,
            "rule_set",
            json!({"trigger": {"event_type": "a.b"}, "requires_confirmation": true,
                                    "action": {"target_action": "x"}}),
        )
        .await
        .unwrap();
        assert_eq!(e.on_event("a.b", &json!({})).await, 1);
        assert!(k.dispatched().is_empty());
        let pubs = k.published.lock().unwrap().clone();
        assert_eq!(pubs.len(), 1);
        assert_eq!(pubs[0].0, "needs_confirmation");
        assert_eq!(pubs[0].1["action"], "x");
        let h = call(&e, "rule_history", json!({"id": "1"})).await.unwrap();
        assert_eq!(h["fires"][0]["outcome"], "held");
    }

    #[tokio::test]
    async fn unsubscribed_triggers_warn_and_never_fire() {
        let (k, e) = engine(&["plugin.presence.arrived"]);
        let r = call(
            &e,
            "rule_set",
            json!({"trigger": {"event_type": "plugin.telegram.new_message"},
                                            "action": {"target_action": "x"}}),
        )
        .await
        .unwrap();
        assert!(r["warning"]
            .as_str()
            .unwrap()
            .contains("AUTOMATIONS_PLUGIN_EVENT_TYPES"));
        assert_eq!(
            e.on_event("plugin.telegram.new_message", &json!({})).await,
            0
        );
        assert!(k.dispatched().is_empty());
    }

    #[tokio::test]
    async fn dry_run_and_dispatch_both_respect_active_between() {
        use chrono::Timelike;
        let (kernel, engine) = engine(&["plugin.uptime.*"]);
        let now = chrono::DateTime::from_timestamp_millis(store::now_ms()).unwrap();
        let opposite_hour = (now.hour() + 12) % 24;
        call(&engine, "rule_set", json!({
            "trigger": {"event_type": "plugin.uptime.check_failed"},
            "action": {"target_action": "notify_send", "params_json": {"message": "Check failed"}},
            "active_between": {
                "start": format!("{opposite_hour:02}:00"),
                "end": format!("{opposite_hour:02}:30"),
                "timezone": "UTC"
            }
        })).await.unwrap();
        let preview = call(&engine, "rule_test", json!({"id": "1", "payload": {}}))
            .await
            .unwrap();
        assert_eq!(preview["time_window_ok"], false);
        assert_eq!(preview["would_fire"], false);
        assert_eq!(
            engine
                .on_event("plugin.uptime.check_failed", &json!({}))
                .await,
            0
        );
        assert!(kernel.dispatched().is_empty());
    }

    #[tokio::test]
    async fn rule_test_is_a_dry_run() {
        let (k, e) = engine(&["plugin.uptime.*"]);
        call(&e, "rule_set", json!({
            "trigger": {"event_type": "plugin.uptime.check_failed"},
            "conditions": [{"path": "/failures", "gte": 3}],
            "action": {"target_action": "notify_send", "params_json": {"message": "{{/url}} down"}}
        })).await.unwrap();
        let t = call(
            &e,
            "rule_test",
            json!({"id": "1",
            "payload": {"url": "https://x", "failures": 5}}),
        )
        .await
        .unwrap();
        assert_eq!(t["would_fire"], true);
        assert_eq!(
            t["actions"][0]["params"],
            json!({"message": "https://x down"})
        );
        let t = call(
            &e,
            "rule_test",
            json!({"id": "1", "payload": {"failures": 1}}),
        )
        .await
        .unwrap();
        assert_eq!(t["conditions_hold"], false);
        assert_eq!(t["would_fire"], false);
        let t = call(&e, "rule_test", json!({
            "rule": {"trigger": {"event_type": "plugin.calendar.due"}, "action": {"target_action": "x"}},
            "payload": {}})).await.unwrap();
        assert_eq!(t["subscribed"], false);
        assert_eq!(t["would_fire"], false);
        assert!(k.dispatched().is_empty(), "nothing dispatched");
        assert_eq!(k.dispatched().len() + k.published.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn list_omits_history_and_sorts_newest_first() {
        let (_k, e) = engine(&["a.b"]);
        for _ in 0..11 {
            call(
                &e,
                "rule_set",
                json!({"trigger": {"event_type": "a.b"},
                                        "action": {"target_action": "x"}}),
            )
            .await
            .unwrap();
        }
        e.on_event("a.b", &json!({})).await;
        let l = call(&e, "rule_list", json!({})).await.unwrap();
        assert_eq!(l["total"], 11);
        assert_eq!(l["rules"][0]["id"], "11", "numeric order, not string order");
        assert!(l["rules"][0].get("history").is_none());
        let d = call(&e, "rule_delete", json!({"id": "11"})).await.unwrap();
        assert_eq!(d["deleted"], true);
        assert_eq!(call(&e, "rule_list", json!({})).await.unwrap()["total"], 10);
    }
}
