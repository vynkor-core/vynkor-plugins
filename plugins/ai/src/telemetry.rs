//! Content-free request accounting. The legacy usage table remains the quota
//! and compatibility API. This ledger also represents interrupted requests.
use chrono::{DateTime, Datelike, Timelike, Utc};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::time::Instant;

use crate::{
    db::AiDb,
    provider::{ChatResult, Usage},
    request::{ChatCompletionParams, UsageTags},
};

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS llm_attempts (
            request_id TEXT PRIMARY KEY, request_group TEXT, attempt_number INTEGER,
            started_at INTEGER NOT NULL, caller TEXT NOT NULL, purpose TEXT,
            goal_id TEXT, session_id TEXT, provider TEXT NOT NULL, model TEXT NOT NULL,
            prompt_version TEXT, static_prefix_hash TEXT, tools_hash TEXT,
            fallback_reason TEXT, status TEXT NOT NULL, http_attempts INTEGER,
            latency_ms INTEGER, ttft_ms INTEGER, finish_reason TEXT,
            input_tokens INTEGER, output_tokens INTEGER, cached_input_tokens INTEGER,
            uncached_input_tokens INTEGER, reasoning_tokens INTEGER, cost_usd REAL,
            tariff TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_llm_attempt_goal ON llm_attempts(goal_id);
        CREATE INDEX IF NOT EXISTS idx_llm_attempt_session ON llm_attempts(session_id);",
    )?;
    let has_profile = conn
        .prepare("PRAGMA table_info(llm_attempts)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|name| name == "profile");
    if !has_profile {
        conn.execute("ALTER TABLE llm_attempts ADD COLUMN profile TEXT", [])?;
    }
    Ok(())
}

pub(crate) struct Attempt<'a> {
    db: &'a AiDb,
    id: String,
    started: Instant,
    start_utc: DateTime<Utc>,
    deepseek: bool,
    pub http_attempts: Option<u32>,
    pub ttft_ms: Option<u64>,
    status: &'static str,
    usage: Usage,
    finish_reason: Option<String>,
}

impl<'a> Attempt<'a> {
    pub(crate) fn chat(
        db: &'a AiDb,
        caller: &str,
        tags: &UsageTags,
        params: &ChatCompletionParams,
    ) -> Self {
        let deepseek = crate::provider::openai_compat::is_deepseek_flash(params);
        let provider = if deepseek {
            "deepseek"
        } else {
            match params.provider {
                crate::request::Provider::Anthropic => "anthropic",
                crate::request::Provider::OpenAi => "openai-compatible",
            }
        };
        // Hash only the host-supplied profile prompt and the cache-first static
        // block of the agent. Arbitrary direct callers may put private text in
        // role=system, so their messages are excluded from this fingerprint.
        let agent_system = if caller == "agent" && tags.prompt_version == "cache-first-v1" {
            params
                .messages
                .first()
                .filter(|m| m.role == "system")
                .map(|m| m.content.as_str())
        } else {
            None
        };
        let prefix = (agent_system.is_some()
            || params.system_prompt.as_ref().is_some_and(|s| !s.is_empty()))
        .then(|| hash_json(serde_json::json!([params.system_prompt, agent_system])));
        let tools = serde_json::Value::Array(
            params
                .tools
                .iter()
                .map(|tool| serde_json::json!([tool.name, tool.description, tool.input_schema]))
                .collect(),
        );
        let tools = hash_json(tools);
        Self::start(
            db,
            caller,
            tags,
            provider,
            &params.model,
            params.agent_id.as_deref(),
            prefix.as_deref(),
            Some(&tools),
            deepseek,
        )
    }

    pub(crate) fn embedding(
        db: &'a AiDb,
        caller: &str,
        tags: &UsageTags,
        model: &str,
        profile: Option<&str>,
    ) -> Self {
        Self::start(
            db,
            caller,
            tags,
            "openai-compatible",
            model,
            profile,
            None,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        db: &'a AiDb,
        caller: &str,
        tags: &UsageTags,
        provider: &str,
        model: &str,
        profile: Option<&str>,
        prefix: Option<&str>,
        tools: Option<&str>,
        deepseek: bool,
    ) -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        let start_utc = Utc::now();
        if let Err(error) = db.conn().execute(
            "INSERT INTO llm_attempts (
                 request_id, request_group, attempt_number, started_at, caller, purpose,
                 goal_id, session_id, provider, model, prompt_version, static_prefix_hash,
                 tools_hash, fallback_reason, status, profile
             ) VALUES (?1, NULLIF(?2,''), ?3, ?4, ?5, NULLIF(?6,''),
                       NULLIF(?7,''), NULLIF(?8,''), ?9, ?10, NULLIF(?11,''),
                       ?12, ?13, NULLIF(?14,''), 'started', ?15)",
            params![
                id,
                tags.request_group,
                tags.attempt_number.unwrap_or(1),
                start_utc.timestamp_millis(),
                caller,
                tags.purpose,
                tags.goal_id,
                tags.session_id,
                provider,
                model,
                tags.prompt_version,
                prefix,
                tools,
                tags.fallback_reason,
                profile,
            ],
        ) {
            eprintln!("[ai] could not start usage accounting: {error}");
        }
        Self {
            db,
            id,
            start_utc,
            deepseek,
            started: Instant::now(),
            http_attempts: None,
            ttft_ms: None,
            status: "failed",
            usage: Usage::default(),
            finish_reason: None,
        }
    }

    pub(crate) fn observe(&mut self, result: &ChatResult) {
        self.complete(result.usage);
        self.finish_reason = Some(result.stop_reason.clone());
    }

    pub(crate) fn complete(&mut self, usage: Usage) {
        self.status = "completed";
        self.usage = usage;
    }

    pub(crate) fn failed(&mut self) {
        self.status = "failed";
    }

    pub(crate) fn cancelled(&mut self) {
        self.status = "cancelled";
    }

    pub(crate) fn first_text(&mut self) {
        self.ttft_ms
            .get_or_insert_with(|| self.started.elapsed().as_millis() as u64);
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        let u = self.usage;
        let (cost, tariff) = if self.deepseek {
            let holidays = std::env::var("AI_DEEPSEEK_OFFPEAK_DATES_UTC8").unwrap_or_default();
            let (cost, tariff) = flash_cost(u, self.start_utc, &holidays);
            (cost, Some(tariff))
        } else {
            (None, None)
        };
        if let Err(error) = self.db.conn().execute(
            "UPDATE llm_attempts SET status=?2, http_attempts=?3, latency_ms=?4,
                 ttft_ms=?5, finish_reason=?6, input_tokens=?7, output_tokens=?8,
                 cached_input_tokens=?9, uncached_input_tokens=?10, reasoning_tokens=?11,
                 cost_usd=?12, tariff=?13 WHERE request_id=?1",
            params![
                self.id,
                self.status,
                self.http_attempts,
                self.started.elapsed().as_millis() as i64,
                self.ttft_ms.map(|n| n as i64),
                self.finish_reason,
                u.input_tokens.and_then(|n| i64::try_from(n).ok()),
                u.output_tokens.and_then(|n| i64::try_from(n).ok()),
                u.cached_input_tokens.and_then(|n| i64::try_from(n).ok()),
                u.uncached_input_tokens.and_then(|n| i64::try_from(n).ok()),
                u.reasoning_tokens.and_then(|n| i64::try_from(n).ok()),
                cost,
                tariff
            ],
        ) {
            eprintln!("[ai] could not finish usage accounting: {error}");
        }
    }
}

pub(crate) fn goal_cost(db: &AiDb, goal_id: &str) -> rusqlite::Result<serde_json::Value> {
    db.conn().query_row(
        "SELECT COUNT(*), COUNT(cost_usd), SUM(cost_usd), SUM(http_attempts),
                 SUM(CASE WHEN uncached_input_tokens IS NOT NULL THEN cached_input_tokens END),
                 SUM(CASE WHEN cached_input_tokens IS NOT NULL THEN uncached_input_tokens END)
         FROM llm_attempts WHERE goal_id=?1",
        [goal_id],
        |r| {
            let calls: i64 = r.get(0)?;
            let priced: i64 = r.get(1)?;
            let hits: Option<i64> = r.get(4)?;
            let misses: Option<i64> = r.get(5)?;
            let rate = hits.zip(misses).and_then(|(hit, miss)| {
                let total = hit + miss;
                (total != 0).then_some(hit as f64 / total as f64)
            });
            Ok(serde_json::json!({
                "attempts": calls, "priced_attempts": priced, "unpriced_attempts": calls - priced,
                "known_http_attempts": r.get::<_, Option<i64>>(3)?,
                "known_cost_usd": r.get::<_, Option<f64>>(2)?,
                "cached_input_tokens": hits, "uncached_input_tokens": misses, "cache_hit_rate": rate
            }))
        },
    )
}

/// What was spent from `from_ms` up to `to_ms`: in all, by what it was for, by
/// model, and the goals that took the most.
pub(crate) fn period(
    db: &AiDb,
    from_ms: i64,
    to_ms: i64,
    top: u32,
) -> rusqlite::Result<serde_json::Value> {
    const SUMS: &str = "COUNT(*), COUNT(cost_usd), COALESCE(SUM(cost_usd),0),
        COALESCE(SUM(input_tokens),0), COALESCE(SUM(cached_input_tokens),0),
        COALESCE(SUM(output_tokens),0)";
    let conn = db.conn();
    let rows = |key: &str, more: &str| -> rusqlite::Result<Vec<serde_json::Value>> {
        conn.prepare(&format!(
            "SELECT {SUMS}, {key}, MAX(started_at) FROM llm_attempts
             WHERE started_at >= ?1 AND started_at < ?2 {more}"
        ))?
        .query_map([from_ms, to_ms], |r| {
            let (calls, priced): (i64, i64) = (r.get(0)?, r.get(1)?);
            Ok(serde_json::json!({
                "requests": calls, "unpriced_requests": calls - priced,
                "cost_usd": r.get::<_, f64>(2)?, "input_tokens": r.get::<_, i64>(3)?,
                "cached_input_tokens": r.get::<_, i64>(4)?, "output_tokens": r.get::<_, i64>(5)?,
                "key": r.get::<_, Option<String>>(6)?, "last_ms": r.get::<_, Option<i64>>(7)?,
            }))
        })?
        .collect()
    };
    let total = rows("NULL", "")?.pop().unwrap_or_default();
    Ok(serde_json::json!({
        "total": total,
        "by_purpose": rows("COALESCE(NULLIF(purpose,''),caller)", "GROUP BY 7 ORDER BY 3 DESC, 1 DESC")?,
        "by_model": rows("model", "GROUP BY 7 ORDER BY 3 DESC, 1 DESC")?,
        "top_goals": rows("goal_id", &format!(
            "AND goal_id != '' GROUP BY 7 HAVING COUNT(cost_usd) > 0 ORDER BY 3 DESC LIMIT {top}"
        ))?,
    }))
}

fn hash_json(mut value: serde_json::Value) -> String {
    value.sort_all_objects();
    format!("{:x}", Sha256::digest(value.to_string()))
}

fn flash_cost(
    usage: Usage,
    utc: DateTime<Utc>,
    offpeak_dates: &str,
) -> (Option<f64>, &'static str) {
    let beijing = (utc + chrono::Duration::hours(8)).date_naive().to_string();
    let holiday = offpeak_dates.split(',').any(|date| date.trim() == beijing);
    let peak =
        utc.weekday().number_from_monday() <= 5 && !holiday && matches!(utc.hour(), 1..=3 | 6..=9);
    let tariff = if peak {
        "flash-2026-12-11-peak"
    } else {
        "flash-2026-12-11-off-peak"
    };
    let cost = usage
        .cached_input_tokens
        .zip(usage.uncached_input_tokens)
        .zip(usage.output_tokens)
        .and_then(|((hit, miss), output)| {
            if usage
                .input_tokens
                .is_some_and(|input| hit.checked_add(miss) != Some(input))
            {
                return None;
            }
            let rate = if peak { 2.0 } else { 1.0 };
            Some(rate * (hit as f64 * 0.003 + miss as f64 * 0.15 + output as f64 * 0.6) / 1e6)
        });
    (cost, tariff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flash_prices_reported_cache_and_keeps_unknown_cost_nullable() {
        let time = "2026-12-11T06:00:00Z".parse().unwrap();
        let usage = Usage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            cached_input_tokens: Some(75),
            uncached_input_tokens: Some(25),
            reasoning_tokens: Some(4),
        };
        assert_eq!(flash_cost(usage, time, "").0, Some(0.00001995));
        assert_eq!(flash_cost(usage, time, "2026-12-11").0, Some(0.000009975));
        assert_eq!(flash_cost(Usage::default(), time, "").0, None);
    }
    #[test]
    fn a_period_says_what_the_money_went_to() {
        let db = AiDb::open(None).unwrap();
        for (goal, purpose, miss) in [
            ("g1", "goal_step", 1000),
            ("g2", "goal_step", 10),
            ("", "", 5),
        ] {
            let tags = UsageTags {
                goal_id: goal.into(),
                purpose: purpose.into(),
                ..UsageTags::default()
            };
            let priced = !goal.is_empty();
            let mut a = Attempt::start(&db, "vector-db", &tags, "p", "m", None, None, None, priced);
            a.complete(Usage {
                input_tokens: Some(miss),
                output_tokens: Some(1),
                cached_input_tokens: Some(0),
                uncached_input_tokens: Some(miss),
                ..Usage::default()
            });
        }
        let all = period(&db, 0, i64::MAX, 1).unwrap();
        assert_eq!(all["total"]["requests"], 3);
        assert_eq!(all["total"]["unpriced_requests"], 1);
        assert_eq!(all["total"]["input_tokens"], 1015);
        assert_eq!(all["by_purpose"][0]["key"], "goal_step");
        assert_eq!(all["by_purpose"][0]["requests"], 2);
        assert_eq!(all["by_purpose"][1]["key"], "vector-db");
        assert_eq!(all["top_goals"].as_array().unwrap().len(), 1);
        assert_eq!(all["top_goals"][0]["key"], "g1");
        let none = period(&db, 0, 1, 5).unwrap();
        assert_eq!(none["total"]["requests"], 0);
        assert_eq!(none["total"]["cost_usd"], 0.0);
        assert_eq!(none["by_model"], serde_json::json!([]));
    }

    #[test]
    fn goal_cost_keeps_failed_attempt_usage_unknown() {
        let db = AiDb::open(None).unwrap();
        let tags = UsageTags {
            goal_id: "g1".into(),
            ..UsageTags::default()
        };
        drop(Attempt::start(
            &db,
            "agent",
            &tags,
            "deepseek",
            "deepseek-flash",
            None,
            None,
            None,
            true,
        ));
        assert_eq!(
            goal_cost(&db, "g1").unwrap()["known_cost_usd"],
            serde_json::Value::Null
        );
        let tags = UsageTags {
            attempt_number: Some(2),
            fallback_reason: "primary_failed".into(),
            ..tags
        };
        let mut second = Attempt::start(
            &db,
            "agent",
            &tags,
            "deepseek",
            "deepseek-flash",
            None,
            None,
            None,
            true,
        );
        second.complete(Usage {
            input_tokens: Some(10),
            output_tokens: Some(1),
            cached_input_tokens: Some(0),
            uncached_input_tokens: Some(10),
            ..Usage::default()
        });
        drop(second);
        let summary = goal_cost(&db, "g1").unwrap();
        assert_eq!(summary["attempts"], 2);
        assert_eq!(summary["priced_attempts"], 1);
        assert_eq!(summary["unpriced_attempts"], 1);
        assert_eq!(summary["cache_hit_rate"], 0.0);
        assert!(summary["known_cost_usd"].as_f64().unwrap() > 0.0);
    }
}
