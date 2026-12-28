//! IMAP side of the plugin: one blocking session per call (run inside
//! `spawn_blocking`), and the four mailbox operations over it.
//!
//! Reading never changes the mailbox: `email_list` and `email_read` open it
//! with `EXAMINE` and fetch with `BODY.PEEK`, so `\Seen` stays as it was
//! unless the caller asks for `mark_seen`.
//!
//! Message text is third-party content. It is returned as data; callers
//! (the agent) must not treat it as instructions.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use mail_parser::{Address, MessageParser, MimeHeaders, PartType};
use serde_json::{json, Value};

use crate::request::ImapTarget;

pub trait ImapStream: Read + Write {}
impl<T: Read + Write> ImapStream for T {}

pub type Session = imap::Session<Box<dyn ImapStream + Send>>;

/// Text bytes fetched per message for `email_list` snippets.
const SNIPPET_FETCH_BYTES: usize = 8 * 1024;
/// Chars of body text in a list snippet.
pub const SNIPPET_CHARS: usize = 200;
/// Bytes of a whole message `email_read` fetches; larger messages are
/// parsed from this prefix (text usually comes first, attachments last).
pub const READ_FETCH_BYTES: usize = 4 * 1024 * 1024;

/// Connect, log in, run `f`, log out. TLS on port 993, plain otherwise
/// (local bridges such as Proton Bridge or a test server).
pub fn with_session<T>(
    t: &ImapTarget,
    password: &str,
    f: impl FnOnce(&mut Session) -> Result<T, String>,
) -> Result<T, String> {
    let (host, port) = (t.imap_host.as_str(), t.imap_port);
    let timeout = Duration::from_millis(t.timeout_ms);
    let socket_addr = format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|e| format!("IMAP DNS failed for {host}:{port}: {e}"))?
        .next()
        .ok_or_else(|| format!("IMAP DNS no addr for {host}:{port}"))?;
    let tcp = TcpStream::connect_timeout(&socket_addr, timeout)
        .map_err(|e| format!("IMAP connect failed to {host}:{port}: {e}"))?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|e| format!("IMAP set timeout failed: {e}"))?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|e| format!("IMAP set timeout failed: {e}"))?;

    let stream: Box<dyn ImapStream + Send> = if port == 993 {
        let tls = rustls_connector::RustlsConnector::new_with_platform_verifier()
            .map_err(|e| format!("TLS init failed: {e}"))?;
        Box::new(
            tls.connect(host, tcp)
                .map_err(|e| format!("TLS connect failed to {host}:{port}: {e}"))?,
        )
    } else {
        Box::new(tcp)
    };
    let mut session = imap::Client::new(stream)
        .login(&t.imap_user, password)
        .map_err(|(e, _)| format!("IMAP login failed: {e}"))?;
    let out = f(&mut session);
    let _ = session.logout();
    out
}

fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn first_address(a: Option<&Address<'_>>) -> (String, String) {
    a.and_then(|a| a.first())
        .map(|a| {
            (
                a.name().unwrap_or_default().to_string(),
                a.address().unwrap_or_default().to_string(),
            )
        })
        .unwrap_or_default()
}

fn addresses(a: Option<&Address<'_>>) -> Vec<Value> {
    a.map(|a| {
        a.iter()
            .map(|x| {
                json!({
                    "name": x.name().unwrap_or_default(),
                    "address": x.address().unwrap_or_default(),
                })
            })
            .collect()
    })
    .unwrap_or_default()
}

/// First `max` chars of `s`, whitespace runs collapsed to one space.
pub fn collapse(s: &str, max: usize) -> String {
    let mut out = String::new();
    for (n, w) in s.split_whitespace().enumerate() {
        if n > 0 {
            out.push(' ');
        }
        out.push_str(w);
        if out.chars().count() >= max {
            return out.chars().take(max).collect();
        }
    }
    out
}

/// `(text, truncated)`: the first `max` chars of `s`.
fn cap_chars(s: &str, max: usize) -> (String, bool) {
    match s.char_indices().nth(max) {
        Some((i, _)) => (s[..i].to_string(), true),
        None => (s.to_string(), false),
    }
}

fn flag_state(flags: &[imap::types::Flag<'_>]) -> (bool, bool) {
    use imap::types::Flag;
    (flags.contains(&Flag::Seen), flags.contains(&Flag::Flagged))
}

/// One `email_list` row from a header + partial-text fetch.
pub fn summary(uid: u32, raw: &[u8], seen: bool, flagged: bool) -> Value {
    let msg = MessageParser::default().parse(raw);
    let (from_name, from, to, subject, date, message_id, snippet) = match &msg {
        Some(m) => {
            let (name, addr) = first_address(m.from());
            let to = m
                .to()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.address())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            (
                name,
                addr,
                to,
                m.subject().unwrap_or_default().to_string(),
                m.date().map(|d| d.to_rfc3339()).unwrap_or_default(),
                m.message_id().unwrap_or_default().to_string(),
                collapse(&m.body_text(0).unwrap_or_default(), SNIPPET_CHARS),
            )
        }
        None => Default::default(),
    };
    json!({
        "uid": uid,
        "from": from,
        "from_name": from_name,
        "to": to,
        "subject": subject,
        "date": date,
        "message_id": message_id,
        "snippet": snippet,
        "seen": seen,
        "flagged": flagged,
    })
}

/// Newest `limit` messages (by UID), newest first.
pub fn list(
    s: &mut Session,
    mailbox: &str,
    limit: usize,
    unseen_only: bool,
) -> Result<Value, String> {
    list_matching(
        s,
        mailbox,
        limit,
        if unseen_only { "UNSEEN" } else { "ALL" },
    )
}

pub(crate) fn list_matching(
    s: &mut Session,
    mailbox: &str,
    limit: usize,
    query: &str,
) -> Result<Value, String> {
    s.examine(mailbox)
        .map_err(|e| format!("IMAP EXAMINE {mailbox} failed: {e}"))?;
    let found = s.uid_search(query).map_err(|e| {
        if query.is_ascii() {
            format!("IMAP SEARCH failed: {e}")
        } else {
            format!("IMAP SEARCH failed with CHARSET UTF-8 (quoted strings): {e}")
        }
    })?;
    let mut uids: Vec<u32> = found.into_iter().collect();
    uids.sort_unstable_by(|a, b| b.cmp(a));
    uids.truncate(limit);
    let mut emails = Vec::new();
    if !uids.is_empty() {
        let fetches = s
            .uid_fetch(
                uid_set(&uids),
                format!("(UID FLAGS BODY.PEEK[HEADER] BODY.PEEK[TEXT]<0.{SNIPPET_FETCH_BYTES}>)"),
            )
            .map_err(|e| format!("IMAP FETCH failed: {e}"))?;
        let mut rows: Vec<(u32, Value)> = fetches
            .iter()
            .filter_map(|f| {
                let uid = f.uid?;
                let mut raw = f.header().unwrap_or_default().to_vec();
                raw.extend_from_slice(f.text().unwrap_or_default());
                let (seen, flagged) = flag_state(f.flags());
                Some((uid, summary(uid, &raw, seen, flagged)))
            })
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.0));
        emails = rows.into_iter().map(|(_, v)| v).collect();
    }
    let count = emails.len();
    Ok(json!({ "emails": emails, "mailbox": mailbox, "count": count, "stubbed": false }))
}

/// A whole message, parsed. `fetched_truncated`: the message was longer
/// than [`READ_FETCH_BYTES`] and only that prefix was parsed.
pub fn message(
    uid: u32,
    mailbox: &str,
    raw: &[u8],
    fetched_truncated: bool,
    max_chars: usize,
    seen: bool,
    flagged: bool,
) -> Result<Value, String> {
    let m = MessageParser::default()
        .parse(raw)
        .ok_or_else(|| format!("message {uid} could not be parsed"))?;
    let (from_name, from) = first_address(m.from());
    let body = m.body_text(0).unwrap_or_default();
    let (text, text_truncated) = cap_chars(body.trim(), max_chars);
    let attachments: Vec<Value> = m
        .attachments()
        .map(|a| {
            json!({
                "filename": a.attachment_name().unwrap_or_default(),
                "content_type": a
                    .content_type()
                    .map(|c| match c.subtype() {
                        Some(sub) => format!("{}/{}", c.ctype(), sub),
                        None => c.ctype().to_string(),
                    })
                    .unwrap_or_default(),
                "size": a.len(),
            })
        })
        .collect();
    Ok(json!({
        "uid": uid,
        "mailbox": mailbox,
        "message_id": m.message_id().unwrap_or_default(),
        "from": from,
        "from_name": from_name,
        "to": addresses(m.to()),
        "cc": addresses(m.cc()),
        "reply_to": first_address(m.reply_to()).1,
        "subject": m.subject().unwrap_or_default(),
        "date": m.date().map(|d| d.to_rfc3339()).unwrap_or_default(),
        "seen": seen,
        "flagged": flagged,
        "html": m.parts.iter().any(|p| matches!(p.body, PartType::Html(_))),
        "text": text,
        "text_truncated": text_truncated,
        "message_truncated": fetched_truncated,
        "attachments": attachments,
    }))
}

pub fn read(
    s: &mut Session,
    mailbox: &str,
    uid: u32,
    max_chars: usize,
    mark_seen: bool,
) -> Result<Value, String> {
    if mark_seen {
        s.select(mailbox)
    } else {
        s.examine(mailbox)
    }
    .map_err(|e| format!("IMAP open {mailbox} failed: {e}"))?;
    let fetches = s
        .uid_fetch(
            uid.to_string(),
            format!("(UID FLAGS BODY.PEEK[]<0.{READ_FETCH_BYTES}>)"),
        )
        .map_err(|e| format!("IMAP FETCH failed: {e}"))?;
    let f = fetches
        .iter()
        .find(|f| f.uid == Some(uid))
        .ok_or_else(|| format!("ERR_EMAIL_NOT_FOUND: no message with uid {uid} in {mailbox}"))?;
    let raw = f.body().unwrap_or_default();
    let (seen, flagged) = flag_state(f.flags());
    let fetched_truncated = raw.len() >= READ_FETCH_BYTES;
    let v = message(
        uid,
        mailbox,
        raw,
        fetched_truncated,
        max_chars,
        seen || mark_seen,
        flagged,
    )?;
    if mark_seen && !seen {
        s.uid_store(uid.to_string(), "+FLAGS.SILENT (\\Seen)")
            .map_err(|e| format!("IMAP STORE failed: {e}"))?;
    }
    Ok(v)
}

/// The subset of `uids` that exist in the selected mailbox, and the rest.
fn existing(s: &mut Session, uids: &[u32]) -> Result<(Vec<u32>, Vec<u32>), String> {
    let found: HashSet<u32> = s
        .uid_search(format!("UID {}", uid_set(uids)))
        .map_err(|e| format!("IMAP SEARCH failed: {e}"))?;
    Ok(uids.iter().partition(|u| found.contains(u)))
}

pub fn move_to(
    s: &mut Session,
    mailbox: &str,
    uids: &[u32],
    to_mailbox: &str,
) -> Result<Value, String> {
    s.select(mailbox)
        .map_err(|e| format!("IMAP SELECT {mailbox} failed: {e}"))?;
    let (present, missing) = existing(s, uids)?;
    if !present.is_empty() {
        let caps = s
            .capabilities()
            .map_err(|e| format!("IMAP CAPABILITY failed: {e}"))?;
        let set = uid_set(&present);
        if caps.has_str("MOVE") {
            s.uid_mv(&set, to_mailbox)
                .map_err(|e| format!("IMAP MOVE to {to_mailbox} failed: {e}"))?;
        } else if caps.has_str("UIDPLUS") {
            // COPY + delete + expunge of exactly these UIDs. Without UIDPLUS
            // an EXPUNGE would also remove other \Deleted messages, so that
            // path is refused below.
            // `uid_copy` sends the name unquoted (unlike `uid_mv`); quote it
            // here. Request validation already refuses '"', '\\' and controls.
            s.uid_copy(&set, format!("\"{to_mailbox}\""))
                .map_err(|e| format!("IMAP COPY to {to_mailbox} failed: {e}"))?;
            s.uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
                .map_err(|e| format!("IMAP STORE failed: {e}"))?;
            s.uid_expunge(&set)
                .map_err(|e| format!("IMAP UID EXPUNGE failed: {e}"))?;
        } else {
            return Err("ERR_EMAIL_UNSUPPORTED: server has neither MOVE nor UIDPLUS".to_string());
        }
    }
    Ok(
        json!({ "moved": present, "missing": missing, "mailbox": mailbox, "to_mailbox": to_mailbox }),
    )
}

pub fn set_flags(
    s: &mut Session,
    mailbox: &str,
    uids: &[u32],
    seen: Option<bool>,
    flagged: Option<bool>,
) -> Result<Value, String> {
    s.select(mailbox)
        .map_err(|e| format!("IMAP SELECT {mailbox} failed: {e}"))?;
    let (present, missing) = existing(s, uids)?;
    if !present.is_empty() {
        let set = uid_set(&present);
        for (on, flag) in [(seen, "\\Seen"), (flagged, "\\Flagged")] {
            let Some(on) = on else { continue };
            let op = if on { "+" } else { "-" };
            s.uid_store(&set, format!("{op}FLAGS.SILENT ({flag})"))
                .map_err(|e| format!("IMAP STORE failed: {e}"))?;
        }
    }
    Ok(json!({ "updated": present, "missing": missing, "mailbox": mailbox }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIL: &[u8] = b"From: \"Alice A.\" <alice@example.com>\r\n\
To: bob@example.com, carol@example.com\r\n\
Cc: dan@example.com\r\n\
Subject: =?UTF-8?B?0J/RgNC40LLQtdGC?= meeting\r\n\
Date: Tue, 1 Dec 2026 10:00:00 +0000\r\n\
Message-ID: <m1@example.com>\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b\"\r\n\
\r\n\
--b\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Hi Bob,\r\n\r\n   see   the   plan.\r\n\
--b\r\n\
Content-Type: application/pdf; name=\"plan.pdf\"\r\n\
Content-Disposition: attachment; filename=\"plan.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
JVBERi0=\r\n\
--b--\r\n";

    #[test]
    fn summary_decodes_headers_and_snippet() {
        let v = summary(7, MAIL, false, true);
        assert_eq!(v["uid"], 7);
        assert_eq!(v["from"], "alice@example.com");
        assert_eq!(v["from_name"], "Alice A.");
        assert_eq!(v["to"], "bob@example.com, carol@example.com");
        assert_eq!(v["subject"], "Привет meeting");
        assert_eq!(v["date"], "2026-12-01T10:00:00Z");
        assert_eq!(v["message_id"], "m1@example.com");
        assert_eq!(v["snippet"], "Hi Bob, see the plan.");
        assert_eq!(v["seen"], false);
        assert_eq!(v["flagged"], true);
    }

    #[test]
    fn summary_of_garbage_is_empty_not_error() {
        let v = summary(1, b"", true, false);
        assert_eq!(v["uid"], 1);
        assert_eq!(v["subject"], "");
    }

    #[test]
    fn message_lists_attachments_and_caps_text() {
        let v = message(7, "INBOX", MAIL, false, 6, true, false).unwrap();
        assert_eq!(v["text"], "Hi Bob");
        assert_eq!(v["text_truncated"], true);
        assert_eq!(v["cc"][0]["address"], "dan@example.com");
        assert_eq!(v["to"].as_array().unwrap().len(), 2);
        let a = &v["attachments"][0];
        assert_eq!(a["filename"], "plan.pdf");
        assert_eq!(a["content_type"], "application/pdf");
        assert_eq!(a["size"], 5);
        assert_eq!(v["html"], false);
    }

    #[test]
    fn html_only_message_gets_text() {
        let raw = b"From: a@example.com\r\nSubject: x\r\nContent-Type: text/html\r\n\r\n<p>Hello <b>there</b></p>\r\n";
        let v = message(1, "INBOX", raw, false, 100, false, false).unwrap();
        assert_eq!(v["html"], true);
        assert!(
            v["text"].as_str().unwrap().contains("Hello there"),
            "{}",
            v["text"]
        );
    }

    #[test]
    fn collapse_and_cap() {
        assert_eq!(collapse("  a \n\n b\tc  ", 100), "a b c");
        assert_eq!(collapse("абвгд еж", 3), "абв");
        assert_eq!(cap_chars("абв", 2), ("аб".to_string(), true));
        assert_eq!(cap_chars("абв", 3), ("абв".to_string(), false));
    }

    // ---- a scripted IMAP server, enough for the real session path ----

    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    struct Fake {
        /// uid → (flags, raw message)
        msgs: Vec<(u32, &'static str, &'static [u8])>,
        caps: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }

    fn literal(name: &str, data: &[u8]) -> Vec<u8> {
        let mut v = format!("{name} {{{}}}\r\n", data.len()).into_bytes();
        v.extend_from_slice(data);
        v
    }

    fn header_end(raw: &[u8]) -> usize {
        raw.windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| p + 4)
            .unwrap_or(raw.len())
    }

    fn uids_in(set: &str) -> Vec<u32> {
        set.split(',').filter_map(|x| x.parse().ok()).collect()
    }

    fn serve(listener: TcpListener, fake: Fake) {
        let (stream, _) = listener.accept().unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut r = BufReader::new(stream);
        w.write_all(b"* OK fake ready\r\n").unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            if r.read_line(&mut line).unwrap() == 0 {
                return;
            }
            let l = line.trim_end().to_string();
            let (tag, cmd) = l.split_once(' ').unwrap();
            fake.log.lock().unwrap().push(cmd.to_string());
            let up = cmd.to_ascii_uppercase();
            let mut out: Vec<u8> = Vec::new();
            if up.starts_with("LOGOUT") {
                out.extend_from_slice(b"* BYE\r\n");
                out.extend_from_slice(format!("{tag} OK bye\r\n").as_bytes());
                w.write_all(&out).unwrap();
                return;
            } else if up.starts_with("CAPABILITY") {
                out.extend_from_slice(
                    format!("* CAPABILITY IMAP4rev1 {}\r\n", fake.caps).as_bytes(),
                );
            } else if up.starts_with("SELECT") || up.starts_with("EXAMINE") {
                out.extend_from_slice(
                    format!(
                        "* {} EXISTS\r\n* FLAGS (\\Seen \\Flagged \\Deleted)\r\n",
                        fake.msgs.len()
                    )
                    .as_bytes(),
                );
            } else if cmd == r#"UID SEARCH CHARSET UTF-8 TEXT "отказ""# {
                writeln!(w, "{tag} NO [BADCHARSET (US-ASCII)] Unsupported charset\r").unwrap();
                continue;
            } else if cmd == r#"UID SEARCH CHARSET UTF-8 SUBJECT "Привет" SINCE 01-Jan-2020"# {
                out.extend_from_slice(b"* SEARCH 5\r\n");
            } else if let Some(q) = up.strip_prefix("UID SEARCH ") {
                let hits: Vec<u32> = if let Some(set) = q.strip_prefix("UID ") {
                    let want = uids_in(set);
                    fake.msgs
                        .iter()
                        .map(|m| m.0)
                        .filter(|u| want.contains(u))
                        .collect()
                } else if q == "UNSEEN" {
                    fake.msgs
                        .iter()
                        .filter(|m| !m.1.contains("Seen"))
                        .map(|m| m.0)
                        .collect()
                } else {
                    fake.msgs.iter().map(|m| m.0).collect()
                };
                let list: Vec<String> = hits.iter().map(u32::to_string).collect();
                out.extend_from_slice(format!("* SEARCH {}\r\n", list.join(" ")).as_bytes());
            } else if let Some(rest) = cmd.strip_prefix("UID FETCH ") {
                let (set, what) = rest.split_once(' ').unwrap();
                for (n, (uid, flags, raw)) in fake.msgs.iter().enumerate() {
                    if !uids_in(set).contains(uid) {
                        continue;
                    }
                    let mut item =
                        format!("* {} FETCH (UID {uid} FLAGS ({flags}) ", n + 1).into_bytes();
                    if what.contains("BODY.PEEK[HEADER]") {
                        let h = header_end(raw);
                        item.extend(literal("BODY[HEADER]", &raw[..h]));
                        item.push(b' ');
                        item.extend(literal("BODY[TEXT]<0>", &raw[h..]));
                    } else {
                        item.extend(literal("BODY[]<0>", raw));
                    }
                    item.extend_from_slice(b")\r\n");
                    out.extend(item);
                }
            }
            // MOVE / COPY / STORE / EXPUNGE / LOGIN: logged, plain OK.
            out.extend_from_slice(format!("{tag} OK done\r\n").as_bytes());
            w.write_all(&out).unwrap();
        }
    }

    const PLAIN: &[u8] = b"From: Bob <bob@example.com>\r\nSubject: second\r\nDate: Wed, 2 Dec 2026 09:00:00 +0000\r\n\r\nNewer   body.\r\n";

    fn run<T: Send + 'static>(
        caps: &'static str,
        f: impl FnOnce(&mut Session) -> Result<T, String> + Send + 'static,
    ) -> (Result<T, String>, Vec<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let fake = Fake {
            msgs: vec![(5, "\\Seen", MAIL), (9, "", PLAIN)],
            caps,
            log: log.clone(),
        };
        let server = std::thread::spawn(move || serve(listener, fake));
        let t = ImapTarget {
            imap_host: "127.0.0.1".into(),
            imap_port: port,
            imap_user: "u".into(),
            credentials_env: "X".into(),
            mailbox: "INBOX".into(),
            timeout_ms: 5000,
        };
        let r = with_session(&t, "pw", f);
        server.join().unwrap();
        let log = log.lock().unwrap().clone();
        (r, log)
    }

    #[test]
    fn live_list_searches_once_and_propagates_refusal() {
        let search = |filters: Value| {
            let mut j = json!({"imap_user":"u","credentials_env":"X"});
            j.as_object_mut()
                .unwrap()
                .extend(filters.as_object().unwrap().clone());
            let p = crate::request::parse_email_list_request(j.to_string().as_bytes()).unwrap();
            run("", move |s| list_matching(s, &p.mailbox, p.limit, &p.query))
        };
        let (r, _) = search(json!({"subject":"Привет","since":"2020-01-01"}));
        let v = r.unwrap();
        assert_eq!(v["count"], 1);
        assert_eq!(v["emails"][0]["uid"], 5);

        let (r, log) = search(json!({"text":"отказ"}));
        assert!(r.unwrap_err().contains("CHARSET UTF-8"));
        assert_eq!(
            log.iter().filter(|c| c.starts_with("UID SEARCH")).count(),
            1
        );
        assert!(!log.iter().any(|c| c.starts_with("UID FETCH")));
    }

    #[test]
    fn live_list_is_newest_first_and_read_only() {
        let (r, log) = run("", |s| list(s, "INBOX", 10, false));
        let v = r.unwrap();
        assert_eq!(v["count"], 2);
        assert_eq!(v["emails"][0]["uid"], 9);
        assert_eq!(v["emails"][0]["snippet"], "Newer body.");
        assert_eq!(v["emails"][0]["seen"], false);
        assert_eq!(v["emails"][1]["subject"], "Привет meeting");
        assert_eq!(v["emails"][1]["seen"], true);
        assert!(log.iter().any(|c| c.starts_with("EXAMINE")), "{log:?}");
        assert!(
            !log.iter()
                .any(|c| c.starts_with("SELECT") || c.contains("STORE")),
            "{log:?}"
        );

        let (r, _) = run("", |s| list(s, "INBOX", 10, true));
        let v = r.unwrap();
        assert_eq!(v["count"], 1);
        assert_eq!(v["emails"][0]["uid"], 9);
    }

    #[test]
    fn live_read_peeks_unless_mark_seen() {
        let (r, log) = run("", |s| read(s, "INBOX", 5, 1000, false));
        let v = r.unwrap();
        assert_eq!(v["attachments"][0]["filename"], "plan.pdf");
        let text = v["text"].as_str().unwrap();
        assert!(
            text.starts_with("Hi Bob,") && text.ends_with("see   the   plan."),
            "{text:?}"
        );
        assert!(log.iter().any(|c| c.starts_with("EXAMINE")));
        assert!(!log.iter().any(|c| c.contains("STORE")), "{log:?}");

        let (r, log) = run("", |s| read(s, "INBOX", 9, 1000, true));
        assert_eq!(r.unwrap()["seen"], true);
        assert!(log.iter().any(|c| c.starts_with("SELECT")));
        assert!(
            log.iter()
                .any(|c| c == "UID STORE 9 +FLAGS.SILENT (\\Seen)"),
            "{log:?}"
        );

        let (r, _) = run("", |s| read(s, "INBOX", 77, 1000, false));
        assert!(r.unwrap_err().starts_with("ERR_EMAIL_NOT_FOUND"));
    }

    #[test]
    fn live_move_prefers_move_then_uidplus_else_refuses() {
        let (r, log) = run("MOVE", |s| move_to(s, "INBOX", &[5, 9, 40], "Archive"));
        let v = r.unwrap();
        assert_eq!(v["moved"], json!([5, 9]));
        assert_eq!(v["missing"], json!([40]));
        assert!(
            log.iter().any(|c| c == "UID MOVE 5,9 \"Archive\""),
            "{log:?}"
        );

        let (r, log) = run("UIDPLUS", |s| move_to(s, "INBOX", &[9], "Archive"));
        r.unwrap();
        let tail: Vec<&str> = log
            .iter()
            .map(String::as_str)
            .filter(|c| c.starts_with("UID ") && !c.starts_with("UID SEARCH"))
            .collect();
        assert_eq!(
            tail,
            [
                "UID COPY 9 \"Archive\"",
                "UID STORE 9 +FLAGS.SILENT (\\Deleted)",
                "UID EXPUNGE 9"
            ]
        );

        let (r, log) = run("", |s| move_to(s, "INBOX", &[9], "Archive"));
        assert!(r.unwrap_err().starts_with("ERR_EMAIL_UNSUPPORTED"));
        assert!(
            !log.iter()
                .any(|c| c.contains("COPY") || c.contains("EXPUNGE")),
            "{log:?}"
        );
    }

    #[test]
    fn live_flags_add_and_remove() {
        let (r, log) = run("", |s| {
            set_flags(s, "INBOX", &[5, 9], Some(false), Some(true))
        });
        assert_eq!(r.unwrap()["updated"], json!([5, 9]));
        assert!(
            log.iter()
                .any(|c| c == "UID STORE 5,9 -FLAGS.SILENT (\\Seen)"),
            "{log:?}"
        );
        assert!(
            log.iter()
                .any(|c| c == "UID STORE 5,9 +FLAGS.SILENT (\\Flagged)"),
            "{log:?}"
        );
    }
}
