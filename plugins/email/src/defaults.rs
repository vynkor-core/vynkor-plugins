//! Operator defaults for the account fields, so a caller (usually the
//! agent) need not repeat the same mailbox, server and credential name on
//! every call.
//!
//! A default only fills a field the request leaves out, null or blank; a
//! value the caller passes always wins. Credential names still go through
//! `EMAIL_PLUGIN_ALLOWED_CRED_ENVS` as before.

use serde_json::Value;

/// Mailbox address: `imap_user` for IMAP actions, `from` for `email_send`.
pub const DEFAULT_ACCOUNT_ENV: &str = "EMAIL_PLUGIN_DEFAULT_ACCOUNT";
/// Name of the credential (`credentials_env`) used when none is given.
pub const DEFAULT_CREDENTIALS_ENV: &str = "EMAIL_PLUGIN_DEFAULT_CREDENTIALS_ENV";
pub const DEFAULT_IMAP_HOST_ENV: &str = "EMAIL_PLUGIN_DEFAULT_IMAP_HOST";
pub const DEFAULT_IMAP_PORT_ENV: &str = "EMAIL_PLUGIN_DEFAULT_IMAP_PORT";
pub const DEFAULT_SMTP_HOST_ENV: &str = "EMAIL_PLUGIN_DEFAULT_SMTP_HOST";
pub const DEFAULT_SMTP_PORT_ENV: &str = "EMAIL_PLUGIN_DEFAULT_SMTP_PORT";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Defaults {
    pub account: Option<String>,
    pub credentials_env: Option<String>,
    pub imap_host: Option<String>,
    pub imap_port: Option<u16>,
    pub smtp_host: Option<String>,
    pub smtp_port: Option<u16>,
}

impl Defaults {
    pub fn from_env() -> Self {
        let read = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let port = |name: &str| {
            read(name)
                .and_then(|v| v.parse::<u16>().ok())
                .filter(|p| *p > 0)
        };
        Self {
            account: read(DEFAULT_ACCOUNT_ENV),
            credentials_env: read(DEFAULT_CREDENTIALS_ENV),
            imap_host: read(DEFAULT_IMAP_HOST_ENV),
            imap_port: port(DEFAULT_IMAP_PORT_ENV),
            smtp_host: read(DEFAULT_SMTP_HOST_ENV),
            smtp_port: port(DEFAULT_SMTP_PORT_ENV),
        }
        .provider(read("EMAIL_PLUGIN_PROVIDER").as_deref().unwrap_or_default())
    }

    fn provider(mut self, name: &str) -> Self {
        let (imap, smtp, port) = match name {
            "gmail" => ("imap.gmail.com", "smtp.gmail.com", 465),
            "yandex" => ("imap.yandex.ru", "smtp.yandex.ru", 465),
            "mailru" => ("imap.mail.ru", "smtp.mail.ru", 465),
            "icloud" => ("imap.mail.me.com", "smtp.mail.me.com", 587),
            "fastmail" => ("imap.fastmail.com", "smtp.fastmail.com", 465),
            _ => return self,
        };
        self.imap_host.get_or_insert_with(|| imap.into());
        self.smtp_host.get_or_insert_with(|| smtp.into());
        self.imap_port.get_or_insert(993);
        self.smtp_port.get_or_insert(port);
        self
    }

    /// The `(field, value)` pairs that apply to `action`.
    fn for_action(&self, action: &str) -> Vec<(&'static str, Value)> {
        let text = |v: &Option<String>| v.clone().map(Value::String);
        let num = |v: &Option<u16>| v.map(Value::from);
        let mut fields = match action {
            "email_send" => vec![
                ("from", text(&self.account)),
                ("credentials_env", text(&self.credentials_env)),
                ("smtp_host", text(&self.smtp_host)),
                ("smtp_port", num(&self.smtp_port)),
            ],
            "email_reply" | "email_attachment" | "email_mailboxes" | "email_draft"
            | "email_list" | "email_read" | "email_move" | "email_flag" => vec![
                ("imap_user", text(&self.account)),
                ("credentials_env", text(&self.credentials_env)),
                ("imap_host", text(&self.imap_host)),
                ("imap_port", num(&self.imap_port)),
            ],
            _ => Vec::new(),
        };
        if action == "email_reply" {
            fields.extend([
                ("smtp_host", text(&self.smtp_host)),
                ("smtp_port", num(&self.smtp_port)),
            ]);
        }
        fields
            .into_iter()
            .filter_map(|(field, value)| value.map(|v| (field, v)))
            .collect()
    }

    /// `params_json` with the defaults filled in for `action`. Returns the
    /// input unchanged when there is nothing to fill or it is not a JSON
    /// object (the parser then reports the problem as before).
    pub fn fill(&self, action: &str, params_json: &[u8]) -> Vec<u8> {
        let fields = self.for_action(action);
        if fields.is_empty() {
            return params_json.to_vec();
        }
        let Ok(Value::Object(mut map)) = serde_json::from_slice::<Value>(params_json) else {
            return params_json.to_vec();
        };
        for (field, value) in fields {
            let missing = match map.get(field) {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.trim().is_empty(),
                Some(_) => false,
            };
            if missing {
                map.insert(field.to_string(), value);
            }
        }
        serde_json::to_vec(&Value::Object(map)).unwrap_or_else(|_| params_json.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_precedence() {
        for name in ["gmail", "icloud", "mailru", "fastmail", "yandex"] {
            let d = Defaults {
                imap_host: Some("custom".into()),
                ..Default::default()
            }
            .provider(name);
            let v: Value =
                serde_json::from_slice(&d.fill("email_reply", br#"{"imap_port":123}"#)).unwrap();
            assert_eq!(v["imap_host"], "custom");
            assert_eq!(v["imap_port"], 123);
            assert_eq!(v["smtp_port"], if name == "icloud" { 587 } else { 465 });
        }
    }
    fn defaults() -> Defaults {
        Defaults {
            account: Some("me@example.com".into()),
            credentials_env: Some("EMAIL_PASS".into()),
            ..Default::default()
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
    fn fills_hosts_and_ports_per_protocol() {
        let d = Defaults {
            imap_host: Some("imap.example.com".into()),
            imap_port: Some(993),
            smtp_host: Some("smtp.example.com".into()),
            smtp_port: Some(465),
            ..Default::default()
        };
        let run =
            |action: &str| -> Value { serde_json::from_slice(&d.fill(action, b"{}")).unwrap() };
        let list = run("email_list");
        assert_eq!(list["imap_host"], "imap.example.com");
        assert_eq!(list["imap_port"], 993);
        assert!(list.get("smtp_host").is_none());
        let send = run("email_send");
        assert_eq!(send["smtp_host"], "smtp.example.com");
        assert_eq!(send["smtp_port"], 465);
        assert!(send.get("imap_host").is_none());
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
