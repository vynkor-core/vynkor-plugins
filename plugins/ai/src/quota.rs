//! CD-09: per-caller budget for the metered actions (`chat_completion`,
//! `embedding`), keyed by the kernel-stamped `caller_plugin_id` — a remote
//! device's `device_id`, so a friend's phone cannot burn the host's model
//! tokens. Lives here, not in the kernel: the kernel stays action-agnostic
//! and only enforces its generic per-caller rate/concurrency limits.
//!
//! Usage is read back from the `usage` table, so the budget survives plugin
//! restarts. The check runs before a call and the row is written after it,
//! so concurrent calls from one caller can overshoot by the calls in flight;
//! the kernel's `action_caller_max_concurrent` bounds that.

use crate::config::{CallerQuota, QuotaSetting};
use crate::db::AiDb;

/// `Ok(())` when `caller` may make one more metered call now, otherwise the
/// error to answer with `ACTION_QUOTA_EXCEEDED`.
pub fn check(setting: &QuotaSetting, db: &AiDb, caller: &str, now_ms: i64) -> Result<(), String> {
    let quota = match setting {
        QuotaSetting::Unlimited => return Ok(()),
        QuotaSetting::Invalid(e) => return Err(format!("ai quota misconfigured: {e}")),
        QuotaSetting::Limited(q) => q,
    };
    if quota.exempt.iter().any(|c| c == caller) {
        return Ok(());
    }
    let since = now_ms.saturating_sub((quota.window_secs as i64).saturating_mul(1000));
    let (requests, tokens) = db
        .caller_usage_since(caller, since)
        .map_err(|e| format!("ai quota check failed: {e}"))?;
    exceeded(quota, requests, tokens).map_or(Ok(()), |what| {
        Err(format!(
            "quota exceeded for caller '{caller}': {what} in the last {}s",
            quota.window_secs
        ))
    })
}

fn exceeded(q: &CallerQuota, requests: u64, tokens: u64) -> Option<String> {
    if let Some(max) = q.max_requests {
        if requests >= max {
            return Some(format!("{requests}/{max} requests"));
        }
    }
    if let Some(max) = q.max_tokens {
        if tokens >= max {
            return Some(format!("{tokens}/{max} tokens"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::UsageRow;

    fn row(caller: &str, tokens_each: u64) -> UsageRow {
        UsageRow {
            agent_id: String::new(),
            model_id: "m".into(),
            input_tokens: tokens_each,
            output_tokens: tokens_each,
            caller: caller.into(),
            purpose: String::new(),
            goal_id: String::new(),
            latency_ms: 0,
            cached_input_tokens: 0,
        }
    }

    fn limited(
        max_requests: Option<u64>,
        max_tokens: Option<u64>,
        exempt: &[&str],
    ) -> QuotaSetting {
        QuotaSetting::Limited(CallerQuota {
            window_secs: 3600,
            max_requests,
            max_tokens,
            exempt: exempt.iter().map(|s| s.to_string()).collect(),
        })
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    #[test]
    fn unlimited_never_blocks() {
        let db = AiDb::open(None).unwrap();
        for _ in 0..5 {
            db.record_usage(&row("phone", 1000)).unwrap();
        }
        assert!(check(&QuotaSetting::Unlimited, &db, "phone", now()).is_ok());
    }

    #[test]
    fn one_caller_over_request_quota_other_unaffected() {
        let db = AiDb::open(None).unwrap();
        let q = limited(Some(2), None, &[]);
        for _ in 0..2 {
            assert!(check(&q, &db, "friends-phone", now()).is_ok());
            db.record_usage(&row("friends-phone", 1)).unwrap();
        }
        let err = check(&q, &db, "friends-phone", now()).unwrap_err();
        assert!(
            err.contains("friends-phone") && err.contains("2/2 requests"),
            "{err}"
        );
        assert!(check(&q, &db, "my-phone", now()).is_ok());
    }

    #[test]
    fn token_budget_counts_input_and_output() {
        let db = AiDb::open(None).unwrap();
        let q = limited(None, Some(100), &[]);
        db.record_usage(&row("phone", 30)).unwrap(); // 60 tokens
        assert!(check(&q, &db, "phone", now()).is_ok());
        db.record_usage(&row("phone", 20)).unwrap(); // 100 tokens
        let err = check(&q, &db, "phone", now()).unwrap_err();
        assert!(err.contains("100/100 tokens"), "{err}");
    }

    #[test]
    fn exempt_caller_is_never_limited() {
        let db = AiDb::open(None).unwrap();
        let q = limited(Some(1), None, &["agent"]);
        for _ in 0..3 {
            db.record_usage(&row("agent", 1)).unwrap();
        }
        assert!(check(&q, &db, "agent", now()).is_ok());
    }

    #[test]
    fn usage_outside_the_window_does_not_count() {
        let db = AiDb::open(None).unwrap();
        let q = limited(Some(1), None, &[]);
        db.record_usage(&row("phone", 1)).unwrap();
        // two hours later the one-hour window no longer holds that row
        assert!(check(&q, &db, "phone", now() + 2 * 3600 * 1000).is_ok());
        assert!(check(&q, &db, "phone", now()).is_err());
    }

    #[test]
    fn invalid_config_fails_closed() {
        let db = AiDb::open(None).unwrap();
        let err = check(
            &QuotaSetting::Invalid("bad json".into()),
            &db,
            "phone",
            now(),
        )
        .unwrap_err();
        assert!(err.contains("misconfigured"), "{err}");
    }
}
