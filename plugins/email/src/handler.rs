//! Glue: validate an `email_send` request, resolve the SMTP credential
//! vault-first, build a `lettre` message, and send it. A
//! `EMAIL_PLUGIN_SMTP_STUB=true` process env switches the send into stub mode
//! (no network), which keeps the fake-kernel tests offline and lets an
//! operator smoke-test the plugin without an SMTP account. The resolved
//! password is only ever handed to `lettre`'s `Credentials`; it never appears
//! in an error string or log line.

use vynkor_sdk::VynkorClient;

pub mod mail;
use crate::imap_ops;
use crate::request::{self, EmailSendParams, ImapTarget};

/// When set to the exact string `true`, `handle_email_send` skips the real
/// SMTP send and returns a successful, clearly-marked stub response.
const SMTP_STUB_ENV: &str = "EMAIL_PLUGIN_SMTP_STUB";
const IMAP_STUB_ENV: &str = "EMAIL_PLUGIN_IMAP_STUB";

/// Total attempts (first send + retries) for a transient SMTP failure
/// (421 "service not available", 450 "mailbox busy", etc — the same class
/// `lettre::transport::smtp::Error::is_transient` flags). Permanent errors
/// (bad address, auth failure) never retry — retrying can't fix them and
/// only delays the caller's error.
const RETRY_MAX_ATTEMPTS: u32 = 3;

/// Backoff cap so a flaky relay can't turn one `email_send` call into a
/// multi-minute hang; `timeout_ms` already bounds each individual attempt.
const RETRY_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

/// True if attempt number `attempt` (1-based, the attempt that just failed)
/// should be followed by a retry, given whether that failure was transient.
fn should_retry_send(attempt: u32, is_transient: bool) -> bool {
    is_transient && attempt < RETRY_MAX_ATTEMPTS
}

/// Exponential backoff before attempt `attempt + 1` (1-based `attempt` is
/// the one that just failed), capped at [`RETRY_MAX_BACKOFF`].
fn backoff_delay(attempt: u32) -> std::time::Duration {
    let base = std::time::Duration::from_millis(200) * 2u32.pow(attempt.saturating_sub(1));
    base.min(RETRY_MAX_BACKOFF)
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn smtp_stub_enabled() -> bool {
    std::env::var(SMTP_STUB_ENV).as_deref() == Ok("true")
}

fn imap_stub_enabled() -> bool {
    std::env::var(IMAP_STUB_ENV).as_deref() == Ok("true") || smtp_stub_enabled()
}

/// Build the `lettre` message from parsed params. `lettre`'s `Address` parser
/// re-validates the addresses (stricter than `request::is_valid_email`), so a
/// caller-provided address that slips past the parse-time check still fails
/// cleanly here without leaking anything.
fn build_message(
    params: &EmailSendParams,
    thread: Option<&mail::Thread>,
    draft: bool,
) -> Result<lettre::Message, String> {
    use lettre::message::header::ContentType;
    use lettre::message::Mailbox;
    use lettre::Address;

    let from: Address = params
        .from
        .parse()
        .map_err(|e| format!("invalid from address: {e}"))?;
    let to: Address = params
        .to
        .parse()
        .map_err(|e| format!("invalid recipient address: {e}"))?;

    let content_type = if params.is_html {
        ContentType::TEXT_HTML
    } else {
        ContentType::TEXT_PLAIN
    };

    let mut builder = lettre::Message::builder()
        .from(Mailbox::new(None, from))
        .to(Mailbox::new(None, to));

    for addr in &params.cc {
        let cc: Address = addr
            .parse()
            .map_err(|e| format!("invalid cc address '{addr}': {e}"))?;
        builder = builder.cc(Mailbox::new(None, cc));
    }
    for addr in &params.bcc {
        let bcc: Address = addr
            .parse()
            .map_err(|e| format!("invalid bcc address '{addr}': {e}"))?;
        builder = builder.bcc(Mailbox::new(None, bcc));
    }
    if let Some(reply_to) = &params.reply_to {
        let reply_to: Address = reply_to
            .parse()
            .map_err(|e| format!("invalid reply_to address '{reply_to}': {e}"))?;
        builder = builder.reply_to(Mailbox::new(None, reply_to));
    }

    if draft {
        builder = builder.keep_bcc();
    }
    if let Some(t) = thread {
        builder = builder
            .in_reply_to(t.parent.clone())
            .references(t.references.clone());
    }
    let builder = builder.subject(params.subject.clone());

    if params.attachments.is_empty() {
        builder
            .header(content_type)
            .body(params.body.clone())
            .map_err(|e| format!("failed to build email message: {e}"))
    } else {
        use lettre::message::{Attachment, MultiPart, SinglePart};

        let mut multipart = MultiPart::mixed().singlepart(
            SinglePart::builder()
                .header(content_type)
                .body(params.body.clone()),
        );
        for att in &params.attachments {
            let mime: lettre::message::header::ContentType =
                att.content_type.parse().map_err(|e| {
                    format!(
                        "attachment '{}' has invalid content_type: {e}",
                        att.filename
                    )
                })?;
            multipart = multipart
                .singlepart(Attachment::new(att.filename.clone()).body(att.data.clone(), mime));
        }

        builder
            .multipart(multipart)
            .map_err(|e| format!("failed to build email message: {e}"))
    }
}

/// Handle one `email_send` action end to end. Returns the JSON to place in
/// `ActionResponse.data_json` on success, or a human-readable error (never
/// containing the resolved password) on failure.
pub async fn handle_email_send(
    client: &mut VynkorClient,
    params_json: &[u8],
) -> Result<Vec<u8>, String> {
    let params = request::parse_request(params_json)?;

    let allowed_cred_envs = request::parse_allowed_cred_envs(
        &std::env::var(request::ALLOWED_CRED_ENVS_ENV).unwrap_or_default(),
    );
    if !request::is_allowed_cred_env(&params.credentials_env, &allowed_cred_envs) {
        return Err(format!(
            "credentials_env '{}' is not in the operator's {} allowlist",
            params.credentials_env,
            request::ALLOWED_CRED_ENVS_ENV
        ));
    }

    // Vault-first resolution. The value is bound here and only ever moved
    // into `Credentials` below — never formatted into an error or log.
    let password = crate::key_resolve::resolve_secret(client, &params.credentials_env).await?;

    send(params, password, None, smtp_stub_enabled()).await
}

async fn send(
    params: EmailSendParams,
    password: String,
    thread: Option<mail::Thread>,
    stubbed: bool,
) -> Result<Vec<u8>, String> {
    let email = build_message(&params, thread.as_ref(), false)?;
    if stubbed {
        let message_id = format!("stub-{}", unix_millis());
        return serde_json::to_vec(&serde_json::json!({
            "message_id": message_id,
            "to": params.to,
            "subject": params.subject,
            "stubbed": true,
            "smtp_host": params.smtp_host,
            "smtp_port": params.smtp_port,
        }))
        .map_err(|e| format!("failed to encode stub response: {e}"));
    }

    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};

    // Correlation id for the caller. Deliberately our own, not lettre's
    // generated Message-Id header (lettre 0.11 has no getter for it); it is
    // returned verbatim so the caller can correlate the reply with this send.
    let message_id = format!("email-{}", unix_millis());

    let creds = Credentials::new(params.smtp_user.clone(), password);

    let mailer = if params.smtp_port == 587 {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&params.smtp_host)
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&params.smtp_host)
    }
    .map_err(|e| {
        format!(
            "failed to configure SMTP relay for host '{}': {e}",
            params.smtp_host
        )
    })?
    .port(params.smtp_port)
    .credentials(creds)
    .timeout(Some(std::time::Duration::from_millis(params.timeout_ms)))
    .build();

    let mut attempt = 1;
    loop {
        match mailer.send(email.clone()).await {
            Ok(_) => break,
            Err(e) if should_retry_send(attempt, e.is_transient()) => {
                tokio::time::sleep(backoff_delay(attempt)).await;
                attempt += 1;
            }
            // The server's own words say what is wrong; they never hold the password.
            Err(e) => {
                return Err(format!(
                    "ERR_EMAIL_SMTP: send failed after {attempt} attempt(s), check relay, credentials and recipients: {e}"
                ))
            }
        }
    }

    serde_json::to_vec(&serde_json::json!({
        "message_id": message_id,
        "to": params.to,
        "subject": params.subject,
        "stubbed": false,
    }))
    .map_err(|e| format!("failed to encode response: {e}"))
}

/// Allowlist check + vault-first password for one IMAP call.
async fn imap_password(client: &mut VynkorClient, credentials_env: &str) -> Result<String, String> {
    let allowed_cred_envs = request::parse_allowed_cred_envs(
        &std::env::var(request::ALLOWED_CRED_ENVS_ENV).unwrap_or_default(),
    );
    if !request::is_allowed_cred_env(credentials_env, &allowed_cred_envs) {
        return Err(format!(
            "credentials_env '{}' is not in the operator's {} allowlist",
            credentials_env,
            request::ALLOWED_CRED_ENVS_ENV
        ));
    }
    crate::key_resolve::resolve_secret(client, credentials_env).await
}

/// Run `op` in one IMAP session on a blocking thread.
async fn imap_call(
    target: ImapTarget,
    password: String,
    op: impl FnOnce(&mut imap_ops::Session) -> Result<serde_json::Value, String> + Send + 'static,
) -> Result<Vec<u8>, String> {
    let v = tokio::task::spawn_blocking(move || imap_ops::with_session(&target, &password, op))
        .await
        .map_err(|e| format!("IMAP task join failed: {e}"))??;
    serde_json::to_vec(&v).map_err(|e| format!("failed to encode response: {e}"))
}

fn stub(v: serde_json::Value) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&v).map_err(|e| format!("failed to encode stub response: {e}"))
}

pub async fn handle_email_list(
    client: &mut VynkorClient,
    params_json: &[u8],
) -> Result<Vec<u8>, String> {
    let params = request::parse_email_list_request(params_json)?;
    let password = imap_password(client, &params.credentials_env).await?;

    if imap_stub_enabled() {
        let stub_emails: Vec<serde_json::Value> = (1..=params.limit.min(3))
            .rev()
            .map(|i| {
                serde_json::json!({
                    "uid": i,
                    "from": "alice@example.com",
                    "from_name": "Alice",
                    "to": params.imap_user,
                    "subject": format!("Stub email {}", i),
                    "date": "2024-01-01T00:00:00+00:00",
                    "message_id": format!("stub-{i}@example.com"),
                    "snippet": "This is a stub email for offline testing",
                    "seen": false,
                    "flagged": false
                })
            })
            .collect();
        let count = stub_emails.len();
        return stub(serde_json::json!({
            "emails": stub_emails,
            "mailbox": params.mailbox,
            "count": count,
            "stubbed": true,
            "imap_host": params.imap_host,
            "imap_port": params.imap_port
        }));
    }

    imap_call(params.target(), password, move |s| {
        imap_ops::list_matching(s, &params.mailbox, params.limit, &params.query)
    })
    .await
}

pub async fn handle_email_read(
    client: &mut VynkorClient,
    params_json: &[u8],
) -> Result<Vec<u8>, String> {
    let p = request::parse_email_read_request(params_json)?;
    let password = imap_password(client, &p.target.credentials_env).await?;
    if imap_stub_enabled() {
        return stub(serde_json::json!({
            "uid": p.uid,
            "mailbox": p.target.mailbox,
            "message_id": format!("stub-{}@example.com", p.uid),
            "from": "alice@example.com",
            "from_name": "Alice",
            "to": [{"name": "", "address": p.target.imap_user}],
            "cc": [],
            "reply_to": "",
            "subject": format!("Stub email {}", p.uid),
            "date": "2024-01-01T00:00:00+00:00",
            "seen": p.mark_seen,
            "flagged": false,
            "html": false,
            "text": "This is a stub email for offline testing",
            "text_truncated": false,
            "message_truncated": false,
            "attachments": [],
            "stubbed": true
        }));
    }
    let (mailbox, uid, max_chars, mark_seen) =
        (p.target.mailbox.clone(), p.uid, p.max_chars, p.mark_seen);
    imap_call(p.target, password, move |s| {
        imap_ops::read(s, &mailbox, uid, max_chars, mark_seen)
    })
    .await
}

pub async fn handle_email_move(
    client: &mut VynkorClient,
    params_json: &[u8],
) -> Result<Vec<u8>, String> {
    let p = request::parse_email_move_request(params_json)?;
    let password = imap_password(client, &p.target.credentials_env).await?;
    if imap_stub_enabled() {
        return stub(serde_json::json!({
            "moved": p.uids,
            "missing": [],
            "mailbox": p.target.mailbox,
            "to_mailbox": p.to_mailbox,
            "stubbed": true
        }));
    }
    let (mailbox, uids, to) = (p.target.mailbox.clone(), p.uids, p.to_mailbox);
    imap_call(p.target, password, move |s| {
        imap_ops::move_to(s, &mailbox, &uids, &to)
    })
    .await
}

pub async fn handle_email_flag(
    client: &mut VynkorClient,
    params_json: &[u8],
) -> Result<Vec<u8>, String> {
    let p = request::parse_email_flag_request(params_json)?;
    let password = imap_password(client, &p.target.credentials_env).await?;
    if imap_stub_enabled() {
        return stub(serde_json::json!({
            "updated": p.uids,
            "missing": [],
            "mailbox": p.target.mailbox,
            "stubbed": true
        }));
    }
    let (mailbox, uids, seen, flagged) = (p.target.mailbox.clone(), p.uids, p.seen, p.flagged);
    imap_call(p.target, password, move |s| {
        imap_ops::set_flags(s, &mailbox, &uids, seen, flagged)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_params() -> EmailSendParams {
        EmailSendParams {
            to: "user@example.com".to_string(),
            from: "sender@example.com".to_string(),
            subject: "Hello".to_string(),
            body: "Hi there".to_string(),
            is_html: false,
            credentials_env: "EMAIL_SMTP_PASS".to_string(),
            smtp_host: "localhost".to_string(),
            smtp_port: 587,
            smtp_user: "sender@example.com".to_string(),
            timeout_ms: 30000,
            cc: vec![],
            bcc: vec![],
            reply_to: None,
            attachments: vec![],
        }
    }

    fn formatted(params: &EmailSendParams) -> String {
        String::from_utf8(build_message(params, None, false).unwrap().formatted()).unwrap()
    }

    #[test]
    fn message_has_no_cc_bcc_reply_to_headers_by_default() {
        let raw = formatted(&base_params());
        assert!(!raw.contains("Cc:"), "raw was: {raw}");
        assert!(!raw.contains("Bcc:"), "raw was: {raw}");
        assert!(!raw.contains("Reply-To:"), "raw was: {raw}");
    }

    #[test]
    fn message_includes_cc_header_when_set() {
        let mut params = base_params();
        params.cc = vec!["cc1@example.com".to_string(), "cc2@example.com".to_string()];
        let raw = formatted(&params);
        assert!(
            raw.contains("Cc: cc1@example.com, cc2@example.com"),
            "raw was: {raw}"
        );
    }

    #[test]
    fn message_includes_bcc_recipients_without_bcc_header() {
        // Bcc must never appear in the sent headers (that's the whole point
        // of blind copy) — lettre's `.bcc()` adds an envelope recipient only.
        let mut params = base_params();
        params.bcc = vec!["hidden@example.com".to_string()];
        let raw = formatted(&params);
        assert!(!raw.contains("hidden@example.com"), "raw was: {raw}");
    }

    #[test]
    fn message_includes_reply_to_header_when_set() {
        let mut params = base_params();
        params.reply_to = Some("reply@example.com".to_string());
        let raw = formatted(&params);
        assert!(
            raw.contains("Reply-To: reply@example.com"),
            "raw was: {raw}"
        );
    }

    #[test]
    fn message_is_multipart_with_attachment() {
        let mut params = base_params();
        params.attachments = vec![request::EmailAttachment {
            filename: "hi.txt".to_string(),
            content_type: "text/plain".to_string(),
            data: b"hello attachment".to_vec(),
        }];
        let raw = formatted(&params);
        assert!(raw.contains("multipart/mixed"), "raw was: {raw}");
        assert!(raw.contains("filename=\"hi.txt\""), "raw was: {raw}");
        assert!(raw.contains("Hi there"), "body missing, raw was: {raw}");
    }

    #[test]
    fn message_without_attachments_stays_singlepart() {
        let raw = formatted(&base_params());
        assert!(!raw.contains("multipart/mixed"), "raw was: {raw}");
    }

    #[test]
    fn retries_on_transient_error_below_attempt_cap() {
        assert!(should_retry_send(1, true));
        assert!(should_retry_send(RETRY_MAX_ATTEMPTS - 1, true));
    }

    #[test]
    fn does_not_retry_once_attempt_cap_reached() {
        assert!(!should_retry_send(RETRY_MAX_ATTEMPTS, true));
    }

    #[test]
    fn does_not_retry_permanent_error() {
        assert!(!should_retry_send(1, false));
    }

    #[test]
    fn backoff_grows_exponentially_and_is_capped() {
        let d1 = backoff_delay(1);
        let d2 = backoff_delay(2);
        let d3 = backoff_delay(3);
        assert!(d2 > d1, "d1={d1:?} d2={d2:?}");
        assert!(d3 > d2, "d2={d2:?} d3={d3:?}");
        assert!(d3 <= RETRY_MAX_BACKOFF, "d3={d3:?} exceeds cap");
    }
}
