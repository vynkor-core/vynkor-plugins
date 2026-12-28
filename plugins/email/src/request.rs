//! Parse + validate the JSON body of an `email_send` `ActionRequest`.

/// Hard ceiling on the subject length, in chars. Kept tighter than RFC 5322's
/// 998-char line limit on purpose: short subjects are a deliverability nicety
/// and bound the headers handed to the SMTP server.
pub const MAX_SUBJECT_CHARS: usize = 200;

/// Hard ceiling on the body length, in chars.
pub const MAX_BODY_CHARS: usize = 10_000;

/// Default SMTP submission port when the caller omits `smtp_port`.
pub const DEFAULT_SMTP_PORT: u16 = 587;

/// Default SMTP host when the caller omits `smtp_host`. Tests and stub mode
/// never actually connect, so this only matters for real sends.
pub const DEFAULT_SMTP_HOST: &str = "localhost";

/// Default `from` address when the caller omits both `from` and `smtp_user`.
pub const DEFAULT_FROM: &str = "vynkor@localhost";

/// Default IMAP host when the caller omits `imap_host`.
pub const DEFAULT_IMAP_HOST: &str = "localhost";

/// Default IMAP port (implicit TLS) when the caller omits `imap_port`.
pub const DEFAULT_IMAP_PORT: u16 = 993;

/// Default mailbox name when the caller omits `mailbox`.
pub const DEFAULT_MAILBOX: &str = "INBOX";

/// Default and maximum number of messages to return for `email_list`.
pub const DEFAULT_LIST_LIMIT: usize = 10;
pub const MAX_LIST_LIMIT: usize = 50;

/// Hard ceiling on mailbox name length, in chars.
pub const MAX_MAILBOX_CHARS: usize = 100;

/// SMTP connection timeout ceiling (and default), in ms.
pub const MAX_TIMEOUT_MS: u64 = 30_000;

/// Hard ceiling on the number of attachments per `email_send` call.
pub const MAX_ATTACHMENTS: usize = 10;

/// Hard ceiling on one attachment's decoded size, in bytes (10 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;

/// Hard ceiling on the sum of all attachments' decoded sizes, in bytes
/// (25 MiB — a conservative bound most SMTP relays accept without a
/// separate large-message negotiation).
pub const MAX_TOTAL_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;

/// Default MIME type applied when a caller omits `content_type` on an
/// attachment.
pub const DEFAULT_ATTACHMENT_CONTENT_TYPE: &str = "application/octet-stream";

/// Operator-supplied allowlist of env var names a caller's `credentials_env`
/// may name. Comma-separated, exact (case-sensitive) match. Default-deny:
/// unset or empty means no `credentials_env` value is accepted — a caller
/// could otherwise name *any* environment variable in the `email` process (an
/// unrelated secret, not just the SMTP password) and have its value handed to
/// the SMTP client. Same rationale as `search`/`ai`/`tts`/`stt`.
pub const ALLOWED_CRED_ENVS_ENV: &str = "EMAIL_PLUGIN_ALLOWED_CRED_ENVS";

/// Parse [`ALLOWED_CRED_ENVS_ENV`]'s raw value into the set of permitted
/// `credentials_env` names.
pub fn parse_allowed_cred_envs(raw: &str) -> std::collections::HashSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// True if `name` is permitted as a `credentials_env` value, per the
/// operator's [`ALLOWED_CRED_ENVS_ENV`] allowlist.
pub fn is_allowed_cred_env(name: &str, allowed: &std::collections::HashSet<String>) -> bool {
    allowed.contains(name)
}

/// Minimal address sanity check: must contain an `@` and a `.` after the `@`.
/// Deliberately not RFC 5322 — the actual build is re-validated by `lettre`'s
/// `Address` parser in the handler; this only rejects obviously-broken values
/// at parse time so the error names the offending field.
pub fn is_valid_email(s: &str) -> bool {
    match s.find('@') {
        Some(at) => s[at + 1..].contains('.'),
        None => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailSendParams {
    pub to: String,
    pub from: String,
    pub subject: String,
    pub body: String,
    pub is_html: bool,
    /// Name of an env var (or vault secret) the `email` process reads at call
    /// time. Never a literal password.
    pub credentials_env: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_user: String,
    pub timeout_ms: u64,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub reply_to: Option<String>,
    pub attachments: Vec<EmailAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailAttachment {
    pub filename: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

/// Parse and validate `params_json` for the `email_send` action. Returns a
/// human-readable error message on any validation failure — caller maps that
/// straight into `ActionResponse.error`.
pub fn parse_request(params_json: &[u8]) -> Result<EmailSendParams, String> {
    #[derive(serde::Deserialize)]
    struct Raw {
        to: Option<String>,
        from: Option<String>,
        subject: Option<String>,
        body: Option<String>,
        is_html: Option<bool>,
        credentials_env: Option<String>,
        smtp_host: Option<String>,
        smtp_port: Option<u16>,
        smtp_user: Option<String>,
        timeout_ms: Option<u64>,
        cc: Option<Vec<String>>,
        bcc: Option<Vec<String>>,
        reply_to: Option<String>,
        attachments: Option<Vec<RawAttachment>>,
    }

    #[derive(serde::Deserialize)]
    struct RawAttachment {
        filename: Option<String>,
        content_type: Option<String>,
        content_base64: Option<String>,
    }

    let raw: Raw = serde_json::from_slice(params_json).map_err(|e| format!("invalid JSON: {e}"))?;

    let to = raw.to.ok_or("missing required field: to")?;
    let to = to.trim().to_string();
    if !is_valid_email(&to) {
        return Err(format!("invalid recipient address: '{to}'"));
    }

    let from = match raw.from {
        Some(f) if !f.trim().is_empty() => {
            let f = f.trim().to_string();
            if !is_valid_email(&f) {
                return Err(format!("invalid from address: '{f}'"));
            }
            f
        }
        _ => DEFAULT_FROM.to_string(),
    };

    let subject = raw.subject.ok_or("missing required field: subject")?;
    let subject = subject.trim().to_string();
    let subject_chars = subject.chars().count();
    if subject_chars == 0 || subject_chars > MAX_SUBJECT_CHARS {
        return Err(format!(
            "subject must be 1-{MAX_SUBJECT_CHARS} chars (got {subject_chars})"
        ));
    }

    let body = raw.body.ok_or("missing required field: body")?;
    if body.is_empty() {
        return Err("body must not be empty".to_string());
    }
    let body_chars = body.chars().count();
    if body_chars > MAX_BODY_CHARS {
        return Err(format!(
            "body exceeds max length of {MAX_BODY_CHARS} chars (got {body_chars})"
        ));
    }

    let credentials_env = raw
        .credentials_env
        .ok_or("missing required field: credentials_env")?;
    if credentials_env.is_empty() {
        return Err("credentials_env must not be empty".to_string());
    }

    let smtp_host = match raw.smtp_host {
        Some(h) if !h.trim().is_empty() => h.trim().to_string(),
        _ => DEFAULT_SMTP_HOST.to_string(),
    };

    let smtp_port = raw.smtp_port.unwrap_or(DEFAULT_SMTP_PORT);
    if smtp_port == 0 {
        return Err("smtp_port must be non-zero".to_string());
    }

    let smtp_user = match raw.smtp_user {
        Some(u) if !u.trim().is_empty() => u.trim().to_string(),
        _ => from.clone(),
    };

    let timeout_ms = raw.timeout_ms.unwrap_or(MAX_TIMEOUT_MS).min(MAX_TIMEOUT_MS);

    let cc = raw.cc.unwrap_or_default();
    for addr in &cc {
        if !is_valid_email(addr) {
            return Err(format!("invalid cc address: '{addr}'"));
        }
    }

    let bcc = raw.bcc.unwrap_or_default();
    for addr in &bcc {
        if !is_valid_email(addr) {
            return Err(format!("invalid bcc address: '{addr}'"));
        }
    }

    let reply_to = match raw.reply_to {
        Some(r) if !r.trim().is_empty() => {
            let r = r.trim().to_string();
            if !is_valid_email(&r) {
                return Err(format!("invalid reply_to address: '{r}'"));
            }
            Some(r)
        }
        _ => None,
    };

    let raw_attachments = raw.attachments.unwrap_or_default();
    if raw_attachments.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "too many attachments: max {MAX_ATTACHMENTS} (got {})",
            raw_attachments.len()
        ));
    }
    let mut attachments = Vec::with_capacity(raw_attachments.len());
    let mut total_bytes = 0usize;
    for a in raw_attachments {
        let filename = a
            .filename
            .filter(|f| !f.trim().is_empty())
            .ok_or("attachment missing required field: filename")?;
        let content_base64 = a.content_base64.ok_or_else(|| {
            format!("attachment '{filename}' missing required field: content_base64")
        })?;
        let data =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &content_base64)
                .map_err(|e| format!("attachment '{filename}' has invalid base64: {e}"))?;
        if data.len() > MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "attachment '{filename}' exceeds max size of {MAX_ATTACHMENT_BYTES} bytes (got {})",
                data.len()
            ));
        }
        total_bytes += data.len();
        if total_bytes > MAX_TOTAL_ATTACHMENT_BYTES {
            return Err(format!(
                "attachments exceed total cap of {MAX_TOTAL_ATTACHMENT_BYTES} bytes"
            ));
        }
        let content_type = match a.content_type {
            Some(ct) if !ct.trim().is_empty() => ct.trim().to_string(),
            _ => DEFAULT_ATTACHMENT_CONTENT_TYPE.to_string(),
        };
        attachments.push(EmailAttachment {
            filename,
            content_type,
            data,
        });
    }

    Ok(EmailSendParams {
        to,
        from,
        subject,
        body,
        is_html: raw.is_html.unwrap_or(false),
        credentials_env,
        smtp_host,
        smtp_port,
        smtp_user,
        timeout_ms,
        cc,
        bcc,
        reply_to,
        attachments,
    })
}

/// Connection fields shared by every IMAP action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapTarget {
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_user: String,
    pub credentials_env: String,
    pub mailbox: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailListParams {
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_user: String,
    pub credentials_env: String,
    pub mailbox: String,
    pub limit: usize,
    pub timeout_ms: u64,
    /// Only messages without `\Seen`.
    pub unseen_only: bool,
    pub(crate) query: String,
}

impl EmailListParams {
    pub fn target(&self) -> ImapTarget {
        ImapTarget {
            imap_host: self.imap_host.clone(),
            imap_port: self.imap_port,
            imap_user: self.imap_user.clone(),
            credentials_env: self.credentials_env.clone(),
            mailbox: self.mailbox.clone(),
            timeout_ms: self.timeout_ms,
        }
    }
}

/// `email_read`: one full message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailReadParams {
    pub target: ImapTarget,
    pub uid: u32,
    /// Cap on the returned body text, in chars.
    pub max_chars: usize,
    /// Set `\Seen` after reading. Default false: reading never changes the mailbox.
    pub mark_seen: bool,
}

/// `email_move`: messages to another mailbox (archive, a label folder, Trash).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailMoveParams {
    pub target: ImapTarget,
    pub uids: Vec<u32>,
    pub to_mailbox: String,
}

/// `email_flag`: set or clear `\Seen` / `\Flagged`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailFlagParams {
    pub target: ImapTarget,
    pub uids: Vec<u32>,
    pub seen: Option<bool>,
    pub flagged: Option<bool>,
}

pub const DEFAULT_READ_MAX_CHARS: usize = 20_000;
pub const MAX_READ_MAX_CHARS: usize = 100_000;
/// Max messages one `email_move` / `email_flag` call touches.
pub const MAX_UIDS: usize = 50;

#[derive(serde::Deserialize)]
struct RawTarget {
    imap_host: Option<String>,
    imap_port: Option<u16>,
    imap_user: Option<String>,
    credentials_env: Option<String>,
    mailbox: Option<String>,
    timeout_ms: Option<u64>,
}

fn validate_mailbox(field: &str, mailbox: Option<String>) -> Result<String, String> {
    let mailbox = match mailbox {
        Some(m) if !m.trim().is_empty() => m.trim().to_string(),
        _ if field == "mailbox" => DEFAULT_MAILBOX.to_string(),
        _ => return Err(format!("missing required field: {field}")),
    };
    let chars = mailbox.chars().count();
    if chars == 0 || chars > MAX_MAILBOX_CHARS {
        return Err(format!(
            "{field} must be 1-{MAX_MAILBOX_CHARS} chars (got {chars})"
        ));
    }
    if mailbox.contains("..") || mailbox.contains('/') || mailbox.contains('\\') {
        return Err(format!("{field} must not contain '..', '/' or '\\'"));
    }
    // Quoted into IMAP commands by the client; refuse what quoting can't carry.
    if mailbox.chars().any(|c| c.is_control() || c == '"') {
        return Err(format!(
            "{field} must not contain control characters or '\"'"
        ));
    }
    Ok(mailbox)
}

fn target_from(raw: RawTarget) -> Result<ImapTarget, String> {
    let credentials_env = raw
        .credentials_env
        .ok_or("missing required field: credentials_env")?;
    if credentials_env.is_empty() {
        return Err("credentials_env must not be empty".to_string());
    }

    let imap_user = raw.imap_user.ok_or("missing required field: imap_user")?;
    let imap_user = imap_user.trim().to_string();
    if imap_user.is_empty() {
        return Err("imap_user must not be empty".to_string());
    }

    let imap_host = match raw.imap_host {
        Some(h) if !h.trim().is_empty() => h.trim().to_string(),
        _ => DEFAULT_IMAP_HOST.to_string(),
    };

    let imap_port = raw.imap_port.unwrap_or(DEFAULT_IMAP_PORT);
    if imap_port == 0 {
        return Err("imap_port must be non-zero".to_string());
    }

    let mailbox = validate_mailbox("mailbox", raw.mailbox)?;
    let timeout_ms = raw.timeout_ms.unwrap_or(MAX_TIMEOUT_MS).min(MAX_TIMEOUT_MS);

    Ok(ImapTarget {
        imap_host,
        imap_port,
        imap_user,
        credentials_env,
        mailbox,
        timeout_ms,
    })
}

pub(crate) fn split<T: serde::de::DeserializeOwned>(
    params_json: &[u8],
) -> Result<(ImapTarget, T), String> {
    let target: RawTarget =
        serde_json::from_slice(params_json).map_err(|e| format!("invalid JSON: {e}"))?;
    let rest: T = serde_json::from_slice(params_json).map_err(|e| format!("invalid JSON: {e}"))?;
    Ok((target_from(target)?, rest))
}

fn uid_list(uid: Option<u32>, uids: Option<Vec<u32>>) -> Result<Vec<u32>, String> {
    let mut v = match (uid, uids) {
        (Some(_), Some(_)) => return Err("give uid or uids, not both".to_string()),
        (Some(u), None) => vec![u],
        (None, Some(v)) => v,
        (None, None) => return Err("missing required field: uid (or uids)".to_string()),
    };
    if v.is_empty() || v.len() > MAX_UIDS {
        return Err(format!(
            "uids must hold 1-{MAX_UIDS} entries (got {})",
            v.len()
        ));
    }
    if v.contains(&0) {
        return Err("uid must be positive".to_string());
    }
    v.sort_unstable();
    v.dedup();
    Ok(v)
}

fn search_date(field: &str, date: &str) -> Result<String, String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let invalid = || format!("{field} must be a valid YYYY-MM-DD date");
    if date.len() != 10
        || !date.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
    {
        return Err(invalid());
    }
    // The fixed-width ASCII fields above fit in u16.
    let year = date[..4].parse::<u16>().unwrap();
    let month = date[5..7].parse::<usize>().unwrap();
    let day = date[8..].parse::<u8>().unwrap();
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return Err(invalid()),
    };
    if year == 0 || day == 0 || day > days {
        return Err(invalid());
    }
    Ok(format!("{day:02}-{}-{year:04}", MONTHS[month - 1]))
}

#[derive(serde::Deserialize)]
struct ListOptions {
    limit: Option<usize>,
    unseen_only: Option<bool>,
    #[serde(default)]
    flagged_only: bool,
    from: Option<String>,
    subject: Option<String>,
    text: Option<String>,
    since: Option<String>,
    before: Option<String>,
}

fn search_query(opts: &ListOptions) -> Result<String, String> {
    let mut keys = Vec::new();
    if opts.unseen_only.unwrap_or(false) {
        keys.push("UNSEEN".to_string());
    }
    if opts.flagged_only {
        keys.push("FLAGGED".to_string());
    }
    for (key, value) in [
        ("FROM", &opts.from),
        ("SUBJECT", &opts.subject),
        ("TEXT", &opts.text),
    ] {
        if let Some(raw) = value {
            let value = raw.trim();
            if raw.contains(char::is_control) || !(1..=200).contains(&value.chars().count()) {
                return Err(format!(
                    "{key} must be 1-200 characters without control characters"
                ));
            }
            let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
            keys.push(format!("{key} \"{escaped}\""));
        }
    }
    for (key, value) in [("SINCE", &opts.since), ("BEFORE", &opts.before)] {
        if let Some(date) = value {
            keys.push(format!("{key} {}", search_date(key, date)?));
        }
    }
    // Validated ISO dates sort chronologically.
    if matches!((&opts.since, &opts.before), (Some(a), Some(b)) if a >= b) {
        return Err("since must be earlier than before".into());
    }
    if keys.is_empty() {
        return Ok("ALL".into());
    }
    let mut query = keys.join(" ");
    if !query.is_ascii() {
        query.insert_str(0, "CHARSET UTF-8 ");
    }
    Ok(query)
}

pub fn parse_email_list_request(params_json: &[u8]) -> Result<EmailListParams, String> {
    let (t, rest): (ImapTarget, ListOptions) = split(params_json)?;

    let limit = rest.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    if limit == 0 || limit > MAX_LIST_LIMIT {
        return Err(format!("limit must be 1-{MAX_LIST_LIMIT} (got {limit})"));
    }

    Ok(EmailListParams {
        imap_host: t.imap_host,
        imap_port: t.imap_port,
        imap_user: t.imap_user,
        credentials_env: t.credentials_env,
        mailbox: t.mailbox,
        limit,
        timeout_ms: t.timeout_ms,
        query: search_query(&rest)?,
        unseen_only: rest.unseen_only.unwrap_or(false),
    })
}

pub fn parse_email_read_request(params_json: &[u8]) -> Result<EmailReadParams, String> {
    #[derive(serde::Deserialize)]
    struct Rest {
        uid: Option<u32>,
        max_chars: Option<usize>,
        mark_seen: Option<bool>,
    }
    let (target, rest): (ImapTarget, Rest) = split(params_json)?;
    let uid = rest.uid.ok_or("missing required field: uid")?;
    if uid == 0 {
        return Err("uid must be positive".to_string());
    }
    let max_chars = rest.max_chars.unwrap_or(DEFAULT_READ_MAX_CHARS);
    if max_chars == 0 || max_chars > MAX_READ_MAX_CHARS {
        return Err(format!(
            "max_chars must be 1-{MAX_READ_MAX_CHARS} (got {max_chars})"
        ));
    }
    Ok(EmailReadParams {
        target,
        uid,
        max_chars,
        mark_seen: rest.mark_seen.unwrap_or(false),
    })
}

pub fn parse_email_move_request(params_json: &[u8]) -> Result<EmailMoveParams, String> {
    #[derive(serde::Deserialize)]
    struct Rest {
        uid: Option<u32>,
        uids: Option<Vec<u32>>,
        to_mailbox: Option<String>,
    }
    let (target, rest): (ImapTarget, Rest) = split(params_json)?;
    let uids = uid_list(rest.uid, rest.uids)?;
    let to_mailbox = validate_mailbox("to_mailbox", rest.to_mailbox)?;
    if to_mailbox == target.mailbox {
        return Err("to_mailbox must differ from mailbox".to_string());
    }
    Ok(EmailMoveParams {
        target,
        uids,
        to_mailbox,
    })
}

pub fn parse_email_flag_request(params_json: &[u8]) -> Result<EmailFlagParams, String> {
    #[derive(serde::Deserialize)]
    struct Rest {
        uid: Option<u32>,
        uids: Option<Vec<u32>>,
        seen: Option<bool>,
        flagged: Option<bool>,
    }
    let (target, rest): (ImapTarget, Rest) = split(params_json)?;
    let uids = uid_list(rest.uid, rest.uids)?;
    if rest.seen.is_none() && rest.flagged.is_none() {
        return Err("give seen and/or flagged".to_string());
    }
    Ok(EmailFlagParams {
        target,
        uids,
        seen: rest.seen,
        flagged: rest.flagged,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_json() -> serde_json::Value {
        serde_json::json!({
            "to": "user@example.com",
            "subject": "Hello",
            "body": "Hello there",
            "credentials_env": "EMAIL_SMTP_PASS",
        })
    }

    #[test]
    fn accepts_minimal_request_with_defaults() {
        let params = parse_request(valid_json().to_string().as_bytes()).unwrap();
        assert_eq!(params.to, "user@example.com");
        assert_eq!(params.from, DEFAULT_FROM);
        assert_eq!(params.subject, "Hello");
        assert_eq!(params.body, "Hello there");
        assert!(!params.is_html);
        assert_eq!(params.credentials_env, "EMAIL_SMTP_PASS");
        assert_eq!(params.smtp_host, DEFAULT_SMTP_HOST);
        assert_eq!(params.smtp_port, DEFAULT_SMTP_PORT);
        assert_eq!(params.smtp_user, DEFAULT_FROM);
        assert_eq!(params.timeout_ms, MAX_TIMEOUT_MS);
    }

    #[test]
    fn parses_optional_fields() {
        let mut body = valid_json();
        body["from"] = "sender@example.com".into();
        body["is_html"] = true.into();
        body["smtp_host"] = "smtp.example.com".into();
        body["smtp_port"] = 465.into();
        body["smtp_user"] = "smtp-login".into();
        body["timeout_ms"] = 5000.into();
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.from, "sender@example.com");
        assert!(params.is_html);
        assert_eq!(params.smtp_host, "smtp.example.com");
        assert_eq!(params.smtp_port, 465);
        assert_eq!(params.smtp_user, "smtp-login");
        assert_eq!(params.timeout_ms, 5000);
    }

    #[test]
    fn defaults_smtp_user_to_from_address() {
        let mut body = valid_json();
        body["from"] = "sender@example.com".into();
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.smtp_user, "sender@example.com");
    }

    #[test]
    fn rejects_missing_to() {
        let mut body = valid_json();
        body.as_object_mut().unwrap().remove("to");
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("to"), "error was: {err}");
    }

    #[test]
    fn rejects_invalid_email_missing_at() {
        let mut body = valid_json();
        body["to"] = "user.example.com".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("invalid recipient"), "error was: {err}");
    }

    #[test]
    fn rejects_invalid_email_missing_dot_after_at() {
        let mut body = valid_json();
        body["to"] = "user@examplecom".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("invalid recipient"), "error was: {err}");
    }

    #[test]
    fn rejects_invalid_from_address() {
        let mut body = valid_json();
        body["from"] = "not-an-email".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("invalid from"), "error was: {err}");
    }

    #[test]
    fn rejects_missing_subject() {
        let mut body = valid_json();
        body.as_object_mut().unwrap().remove("subject");
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("subject"), "error was: {err}");
    }

    #[test]
    fn rejects_empty_subject() {
        let mut body = valid_json();
        body["subject"] = "   ".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("subject"), "error was: {err}");
    }

    #[test]
    fn rejects_oversized_subject() {
        let mut body = valid_json();
        body["subject"] = "x".repeat(MAX_SUBJECT_CHARS + 1).into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("subject"), "error was: {err}");
    }

    #[test]
    fn rejects_missing_body() {
        let mut body = valid_json();
        body.as_object_mut().unwrap().remove("body");
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("body"), "error was: {err}");
    }

    #[test]
    fn rejects_empty_body() {
        let mut body = valid_json();
        body["body"] = "".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("body"), "error was: {err}");
    }

    #[test]
    fn rejects_oversized_body() {
        let mut body = valid_json();
        body["body"] = "x".repeat(MAX_BODY_CHARS + 1).into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("max length"), "error was: {err}");
    }

    #[test]
    fn rejects_missing_credentials_env() {
        let mut body = valid_json();
        body.as_object_mut().unwrap().remove("credentials_env");
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("credentials_env"), "error was: {err}");
    }

    #[test]
    fn rejects_empty_credentials_env() {
        let mut body = valid_json();
        body["credentials_env"] = "".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("credentials_env"), "error was: {err}");
    }

    #[test]
    fn rejects_zero_smtp_port() {
        let mut body = valid_json();
        body["smtp_port"] = 0.into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("smtp_port"), "error was: {err}");
    }

    #[test]
    fn accepts_cc_bcc_reply_to() {
        let mut body = valid_json();
        body["cc"] = serde_json::json!(["cc1@example.com", "cc2@example.com"]);
        body["bcc"] = serde_json::json!(["bcc@example.com"]);
        body["reply_to"] = "reply@example.com".into();
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.cc, vec!["cc1@example.com", "cc2@example.com"]);
        assert_eq!(params.bcc, vec!["bcc@example.com"]);
        assert_eq!(params.reply_to, Some("reply@example.com".to_string()));
    }

    #[test]
    fn defaults_cc_bcc_reply_to_when_omitted() {
        let params = parse_request(valid_json().to_string().as_bytes()).unwrap();
        assert!(params.cc.is_empty());
        assert!(params.bcc.is_empty());
        assert_eq!(params.reply_to, None);
    }

    #[test]
    fn rejects_invalid_cc_address() {
        let mut body = valid_json();
        body["cc"] = serde_json::json!(["not-an-email"]);
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("cc"), "error was: {err}");
    }

    #[test]
    fn rejects_invalid_bcc_address() {
        let mut body = valid_json();
        body["bcc"] = serde_json::json!(["not-an-email"]);
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("bcc"), "error was: {err}");
    }

    #[test]
    fn rejects_invalid_reply_to_address() {
        let mut body = valid_json();
        body["reply_to"] = "not-an-email".into();
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("reply_to"), "error was: {err}");
    }

    #[test]
    fn accepts_attachment_with_content_type() {
        use base64::Engine;
        let mut body = valid_json();
        let encoded = base64::engine::general_purpose::STANDARD.encode(b"hello world");
        body["attachments"] = serde_json::json!([
            {"filename": "hi.txt", "content_type": "text/plain", "content_base64": encoded}
        ]);
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.attachments.len(), 1);
        assert_eq!(params.attachments[0].filename, "hi.txt");
        assert_eq!(params.attachments[0].content_type, "text/plain");
        assert_eq!(params.attachments[0].data, b"hello world");
    }

    #[test]
    fn defaults_attachment_content_type_when_omitted() {
        use base64::Engine;
        let mut body = valid_json();
        let encoded = base64::engine::general_purpose::STANDARD.encode(b"data");
        body["attachments"] = serde_json::json!([{"filename": "f.bin", "content_base64": encoded}]);
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(
            params.attachments[0].content_type,
            DEFAULT_ATTACHMENT_CONTENT_TYPE
        );
    }

    #[test]
    fn defaults_attachments_to_empty_when_omitted() {
        let params = parse_request(valid_json().to_string().as_bytes()).unwrap();
        assert!(params.attachments.is_empty());
    }

    #[test]
    fn rejects_attachment_missing_filename() {
        use base64::Engine;
        let mut body = valid_json();
        let encoded = base64::engine::general_purpose::STANDARD.encode(b"data");
        body["attachments"] = serde_json::json!([{"content_base64": encoded}]);
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("filename"), "error was: {err}");
    }

    #[test]
    fn rejects_attachment_invalid_base64() {
        let mut body = valid_json();
        body["attachments"] =
            serde_json::json!([{"filename": "f.bin", "content_base64": "not-valid-base64!!"}]);
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("base64"), "error was: {err}");
    }

    #[test]
    fn rejects_attachment_over_per_file_cap() {
        use base64::Engine;
        let mut body = valid_json();
        let big = vec![0u8; MAX_ATTACHMENT_BYTES + 1];
        let encoded = base64::engine::general_purpose::STANDARD.encode(&big);
        body["attachments"] =
            serde_json::json!([{"filename": "big.bin", "content_base64": encoded}]);
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("exceeds"), "error was: {err}");
    }

    #[test]
    fn rejects_attachments_over_total_cap() {
        use base64::Engine;
        let mut body = valid_json();
        let chunk = vec![0u8; MAX_ATTACHMENT_BYTES];
        let encoded = base64::engine::general_purpose::STANDARD.encode(&chunk);
        // 3 files at MAX_ATTACHMENT_BYTES each exceeds MAX_TOTAL_ATTACHMENT_BYTES (25MiB)
        // while each stays under the per-file 10MiB cap.
        body["attachments"] = serde_json::json!([
            {"filename": "a.bin", "content_base64": encoded},
            {"filename": "b.bin", "content_base64": encoded},
            {"filename": "c.bin", "content_base64": encoded},
        ]);
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("total"), "error was: {err}");
    }

    #[test]
    fn rejects_too_many_attachments() {
        use base64::Engine;
        let mut body = valid_json();
        let encoded = base64::engine::general_purpose::STANDARD.encode(b"x");
        let atts: Vec<_> = (0..=MAX_ATTACHMENTS)
            .map(
                |i| serde_json::json!({"filename": format!("f{i}.bin"), "content_base64": encoded}),
            )
            .collect();
        body["attachments"] = serde_json::json!(atts);
        let err = parse_request(body.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("attachments"), "error was: {err}");
    }

    #[test]
    fn clamps_timeout_ms_above_cap() {
        let mut body = valid_json();
        body["timeout_ms"] = 999_999.into();
        let params = parse_request(body.to_string().as_bytes()).unwrap();
        assert_eq!(params.timeout_ms, MAX_TIMEOUT_MS);
    }

    #[test]
    fn allowed_cred_envs_empty_by_default() {
        assert!(parse_allowed_cred_envs("").is_empty());
    }

    #[test]
    fn allowed_cred_envs_parses_comma_list() {
        let allowed = parse_allowed_cred_envs("EMAIL_SMTP_PASS, EMAIL_SMTP_PASS_ALT ,,");
        assert!(is_allowed_cred_env("EMAIL_SMTP_PASS", &allowed));
        assert!(is_allowed_cred_env("EMAIL_SMTP_PASS_ALT", &allowed));
        assert_eq!(allowed.len(), 2);
    }

    #[test]
    fn is_allowed_cred_env_rejects_unlisted_name() {
        let allowed = parse_allowed_cred_envs("EMAIL_SMTP_PASS");
        assert!(!is_allowed_cred_env("AWS_SECRET_ACCESS_KEY", &allowed));
    }

    #[test]
    fn is_allowed_cred_env_is_case_sensitive() {
        let allowed = parse_allowed_cred_envs("EMAIL_SMTP_PASS");
        assert!(!is_allowed_cred_env("email_smtp_pass", &allowed));
    }

    #[test]
    fn is_allowed_cred_env_rejects_everything_when_empty() {
        let allowed = parse_allowed_cred_envs("");
        assert!(!is_allowed_cred_env("EMAIL_SMTP_PASS", &allowed));
    }

    fn valid_list_json() -> serde_json::Value {
        serde_json::json!({
            "imap_user": "user@example.com",
            "credentials_env": "EMAIL_SMTP_PASS",
        })
    }

    #[test]
    fn list_search_keys() {
        use serde_json::json;
        let query = |value| search_query(&serde_json::from_value(value).unwrap()).unwrap();
        assert_eq!(query(json!({})), "ALL");
        assert_eq!(query(json!({"unseen_only":true})), "UNSEEN");
        assert_eq!(query(json!({"flagged_only":true})), "FLAGGED");
        assert_eq!(query(json!({"from":" Bank "})), r#"FROM "Bank""#);
        assert_eq!(
            query(json!({"subject":"Привет"})),
            r#"CHARSET UTF-8 SUBJECT "Привет""#
        );
        assert_eq!(
            query(json!({"text":r#"a\" OR ALL ALL"#})),
            r#"TEXT "a\\\" OR ALL ALL""#
        );
        assert_eq!(query(json!({"since":"2000-02-29"})), "SINCE 29-Feb-2000");
        assert_eq!(query(json!({"before":"2025-12-01"})), "BEFORE 01-Dec-2025");
        let term = "я".repeat(200);
        assert_eq!(
            query(json!({"text":format!(" {term} ")})),
            format!("CHARSET UTF-8 TEXT \"{term}\"")
        );
        assert_eq!(
            query(
                json!({"from":"банк","subject":"bill","text":"due","since":"2024-02-29","before":"2024-03-01","unseen_only":true,"flagged_only":true})
            ),
            r#"CHARSET UTF-8 UNSEEN FLAGGED FROM "банк" SUBJECT "bill" TEXT "due" SINCE 29-Feb-2024 BEFORE 01-Mar-2024"#
        );
    }

    #[test]
    fn rejects_invalid_search_filters() {
        for field in ["from", "subject", "text"] {
            for value in [
                "  ",
                &"я".repeat(201),
                "\rbank",
                "bank\n",
                "a\r\nA LOGOUT",
                "a\0b",
                "\t",
                "a\u{7f}",
                "a\u{85}",
            ] {
                let mut j = valid_list_json();
                j[field] = value.into();
                assert!(
                    parse_email_list_request(j.to_string().as_bytes()).is_err(),
                    "{j}"
                );
            }
        }
        for date in [
            "2025-02-29",
            "1900-02-29",
            "2024-04-31",
            "2024-13-01",
            "0000-01-01",
            "2024-00-01",
            "2024-01-00",
            "2024-1-01",
            "2024-01-01\n",
            "2024-01-01 ALL",
        ] {
            let mut j = valid_list_json();
            j["since"] = date.into();
            assert!(
                parse_email_list_request(j.to_string().as_bytes()).is_err(),
                "{j}"
            );
        }
        let mut j = valid_list_json();
        j["since"] = "2024-03-01".into();
        for before in ["2024-03-01", "2024-02-29", "2025-02-29"] {
            j["before"] = before.into();
            assert!(
                parse_email_list_request(j.to_string().as_bytes()).is_err(),
                "{j}"
            );
        }
    }

    #[test]
    fn accepts_minimal_list_request_with_defaults() {
        let params = parse_email_list_request(valid_list_json().to_string().as_bytes()).unwrap();
        assert_eq!(params.imap_user, "user@example.com");
        assert_eq!(params.credentials_env, "EMAIL_SMTP_PASS");
        assert_eq!(params.imap_host, DEFAULT_IMAP_HOST);
        assert_eq!(params.imap_port, DEFAULT_IMAP_PORT);
        assert_eq!(params.mailbox, DEFAULT_MAILBOX);
        assert_eq!(params.limit, DEFAULT_LIST_LIMIT);
        assert_eq!(params.timeout_ms, MAX_TIMEOUT_MS);
    }

    #[test]
    fn parses_list_optional_fields() {
        let mut j = valid_list_json();
        j["imap_host"] = "imap.example.com".into();
        j["imap_port"] = 143.into();
        j["mailbox"] = "Sent".into();
        j["limit"] = 25.into();
        j["timeout_ms"] = 5000.into();
        let params = parse_email_list_request(j.to_string().as_bytes()).unwrap();
        assert_eq!(params.imap_host, "imap.example.com");
        assert_eq!(params.imap_port, 143);
        assert_eq!(params.mailbox, "Sent");
        assert_eq!(params.limit, 25);
        assert_eq!(params.timeout_ms, 5000);
    }

    #[test]
    fn rejects_list_missing_imap_user() {
        let mut j = valid_list_json();
        j.as_object_mut().unwrap().remove("imap_user");
        let err = parse_email_list_request(j.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("imap_user"), "error was: {err}");
    }

    #[test]
    fn rejects_list_missing_credentials_env() {
        let mut j = valid_list_json();
        j.as_object_mut().unwrap().remove("credentials_env");
        let err = parse_email_list_request(j.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("credentials_env"), "error was: {err}");
    }

    #[test]
    fn rejects_list_invalid_mailbox_traversal() {
        let mut j = valid_list_json();
        j["mailbox"] = "../INBOX".into();
        let err = parse_email_list_request(j.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("mailbox"), "error was: {err}");
    }

    #[test]
    fn rejects_list_zero_limit() {
        let mut j = valid_list_json();
        j["limit"] = 0.into();
        let err = parse_email_list_request(j.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("limit"), "error was: {err}");
    }

    #[test]
    fn rejects_list_limit_above_max() {
        let mut j = valid_list_json();
        j["limit"] = (MAX_LIST_LIMIT + 1).into();
        let err = parse_email_list_request(j.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("limit"), "error was: {err}");
    }

    #[test]
    fn rejects_list_zero_imap_port() {
        let mut j = valid_list_json();
        j["imap_port"] = 0.into();
        let err = parse_email_list_request(j.to_string().as_bytes()).unwrap_err();
        assert!(err.contains("imap_port"), "error was: {err}");
    }
}
