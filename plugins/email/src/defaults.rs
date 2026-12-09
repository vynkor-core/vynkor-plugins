//! Operator defaults for the account fields, so a caller (usually the
//! agent) need not repeat the same mailbox and credential name on every call.
//!
//! A default only fills a field the request leaves out, null or blank; a
//! value the caller passes always wins. Credential names still go through
//! `EMAIL_PLUGIN_ALLOWED_CRED_ENVS` as before.

/// Mailbox address: `imap_user` for IMAP actions, `from` for `email_send`.
pub const DEFAULT_ACCOUNT_ENV: &str = "EMAIL_PLUGIN_DEFAULT_ACCOUNT";
/// Name of the credential (`credentials_env`) used when none is given.
pub const DEFAULT_CREDENTIALS_ENV: &str = "EMAIL_PLUGIN_DEFAULT_CREDENTIALS_ENV";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Defaults {
    pub account: Option<String>,
    pub credentials_env: Option<String>,
}

impl Defaults {
    pub fn from_env() -> Self {
        let read = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Self {
            account: read(DEFAULT_ACCOUNT_ENV),
            credentials_env: read(DEFAULT_CREDENTIALS_ENV),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.account.is_none() && self.credentials_env.is_none()
    }

    /// `params_json` with the defaults filled in for `action`. Returns the
    /// input unchanged when there is nothing to fill or it is not a JSON
    /// object (the parser then reports the problem as before).
    pub fn fill(&self, action: &str, params_json: &[u8]) -> Vec<u8> {
        let account_field = match action {
            "email_send" => "from",
            "email_list" | "email_read" | "email_move" | "email_flag" => "imap_user",
            _ => return params_json.to_vec(),
        };
        if self.is_empty() {
            return params_json.to_vec();
        }
        let Ok(serde_json::Value::Object(mut map)) =
            serde_json::from_slice::<serde_json::Value>(params_json)
        else {
            return params_json.to_vec();
        };
        let mut set = |field: &str, value: &Option<String>| {
            let Some(value) = value else { return };
            let missing = match map.get(field) {
                None | Some(serde_json::Value::Null) => true,
                Some(serde_json::Value::String(s)) => s.trim().is_empty(),
                Some(_) => false,
            };
            if missing {
                map.insert(field.to_string(), serde_json::Value::String(value.clone()));
            }
        };
        set(account_field, &self.account);
        set("credentials_env", &self.credentials_env);
        serde_json::to_vec(&serde_json::Value::Object(map)).unwrap_or_else(|_| params_json.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn defaults() -> Defaults {
        Defaults {
            account: Some("me@example.com".into()),
            credentials_env: Some("EMAIL_PASS".into()),
        }
    }

    fn fill(action: &str, params: Value) -> Value {
        serde_json::from_slice(&defaults().fill(action, &serde_json::to_vec(&params).unwrap()))
            .unwrap()
    }

    #[test]
    fn fills_imap_user_and_credentials_for_imap_actions() {
        for action in ["email_list", "email_read", "email_move", "email_flag"] {
            let out = fill(action, json!({"uid": 3}));
            assert_eq!(out["imap_user"], "me@example.com", "{action}");
            assert_eq!(out["credentials_env"], "EMAIL_PASS", "{action}");
            assert_eq!(out["uid"], 3);
        }
    }

    #[test]
    fn fills_from_for_send() {
        let out = fill("email_send", json!({"to": "a@b.co", "from": ""}));
        assert_eq!(out["from"], "me@example.com");
        assert_eq!(out["credentials_env"], "EMAIL_PASS");
        assert!(out.get("imap_user").is_none());
    }

    #[test]
    fn caller_values_win() {
        let out = fill(
            "email_list",
            json!({"imap_user": "other@example.com", "credentials_env": "OTHER"}),
        );
        assert_eq!(out["imap_user"], "other@example.com");
        assert_eq!(out["credentials_env"], "OTHER");
    }

    #[test]
    fn leaves_other_actions_and_bad_json_alone() {
        let d = defaults();
        assert_eq!(d.fill("email_status", b"{}"), b"{}".to_vec());
        assert_eq!(d.fill("email_list", b"not json"), b"not json".to_vec());
        assert_eq!(
            Defaults::default().fill("email_list", b"{}"),
            b"{}".to_vec()
        );
    }
}
