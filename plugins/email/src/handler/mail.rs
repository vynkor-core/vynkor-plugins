use super::{build_message, imap_password, imap_stub_enabled, send, stub};
use crate::{
    imap_ops::{self, Session},
    request::{self, EmailSendParams, ImapTarget},
};
use imap_proto::NameAttribute;
use mail_parser::{Message, MessageParser, MimeHeaders};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::Write,
    path::{Path, PathBuf},
};
use vynkor_sdk::VynkorClient;

const DOWNLOAD: &str = "EMAIL_PLUGIN_DOWNLOAD_DIR";
const DRAFTS: &str = "EMAIL_PLUGIN_DRAFTS_MAILBOX";
const BAD_HEADER: &str =
    "ERR_EMAIL_HEADER: check addresses, subject and message IDs for invalid characters";

#[derive(Deserialize)]
struct Attachment {
    uid: u32,
    index: Option<usize>,
    filename: Option<String>,
}

fn download_dir(path: Option<PathBuf>) -> Result<PathBuf, String> {
    path.filter(|p| p.is_absolute())
        .and_then(|p| p.canonicalize().ok())
        .filter(|p| p.is_dir() && p.to_str().is_some())
        .ok_or_else(|| {
            format!("ERR_EMAIL_DOWNLOAD_DIR: set {DOWNLOAD} to an existing absolute directory")
        })
}

fn check_size(size: usize) -> Result<(), String> {
    if size > request::MAX_TOTAL_ATTACHMENT_BYTES {
        return Err("ERR_EMAIL_SIZE: choose an attachment up to 25 MiB".into());
    }
    Ok(())
}

fn save(dir: &Path, m: &Message<'_>, a: &Attachment) -> Result<Value, String> {
    let part = match (&a.filename, a.index) {
        (Some(name), None) if !name.is_empty() => {
            let mut matches = m
                .attachments()
                .filter(|p| p.attachment_name() == Some(name));
            let first = matches.next();
            if matches.next().is_some() {
                return Err("ERR_EMAIL_AMBIGUOUS: select duplicate filename by index".into());
            }
            first
        }
        (None, Some(i)) => m.attachments().nth(i),
        _ => {
            return Err(
                "ERR_EMAIL_SELECTOR: provide exactly one zero-based index or nonempty filename"
                    .into(),
            )
        }
    }
    .ok_or("ERR_EMAIL_ATTACHMENT: check the filename or index with email_read")?;
    if part.is_encoding_problem {
        return Err("ERR_EMAIL_ENCODING: ask for a correctly encoded attachment".into());
    }
    let data = part.contents();
    check_size(data.len())?;
    let mime = part
        .content_type()
        .and_then(|c| c.subtype().map(|s| format!("{}/{s}", c.ctype())))
        .unwrap_or_else(|| "application/octet-stream".into());
    // No sender-supplied path components. tempfile uses exclusive creation and
    // removes the partial file if writing fails.
    let err = "ERR_EMAIL_WRITE: check download directory permissions and free space";
    let mut file = tempfile::Builder::new()
        .prefix("attachment-")
        .tempfile_in(dir)
        .map_err(|_| err)?;
    file.write_all(data).map_err(|_| err)?;
    let (_, path) = file.keep().map_err(|_| err)?;
    Ok(json!({"path":path,"size":data.len(),"type":mime,"content_type":mime}))
}

#[derive(serde::Serialize)]
struct Folder {
    name: String,
    special_use: Vec<String>,
}

fn folders(s: &mut Session) -> Result<Vec<Folder>, String> {
    let list = s
        .list(Some(""), Some("*"))
        .map_err(|_| "ERR_EMAIL_LIST: check mailbox listing permissions")?;
    Ok(list
        .iter()
        .map(|n| Folder {
            name: n.name().into(),
            special_use: n
                .attributes()
                .iter()
                .filter_map(|attr| match attr {
                    NameAttribute::All
                    | NameAttribute::Archive
                    | NameAttribute::Drafts
                    | NameAttribute::Flagged
                    | NameAttribute::Junk
                    | NameAttribute::Sent
                    | NameAttribute::Trash => Some(format!("\\{attr:?}")),
                    NameAttribute::Extension(x) if x.eq_ignore_ascii_case("\\Important") => {
                        Some(x.to_string())
                    }
                    _ => None,
                })
                .collect(),
        })
        .collect())
}

fn drafts(list: Vec<Folder>, fallback: Option<String>) -> Result<String, String> {
    list.into_iter()
        .find(|f| f.special_use.iter().any(|x| x == "\\Drafts"))
        .map(|f| f.name)
        .or(fallback)
        .filter(|x| {
            !x.trim().is_empty() && !x.chars().any(|c| c.is_control() || matches!(c, '"' | '\\'))
        })
        .ok_or_else(|| format!("ERR_EMAIL_DRAFTS: set {DRAFTS} to a valid Drafts mailbox"))
}

fn fetch(s: &mut Session, mailbox: &str, uid: u32) -> Result<Vec<u8>, String> {
    // Allow for base64 expansion. Never save or quote a partial fetch.
    const MAX: usize = 40 * 1024 * 1024;
    s.examine(mailbox)
        .map_err(|_| "ERR_EMAIL_OPEN: check mailbox name")?;
    let rows = s
        .uid_fetch(uid.to_string(), format!("(UID BODY.PEEK[]<0.{}>)", MAX + 1))
        .map_err(|_| "ERR_EMAIL_FETCH: check UID and mailbox")?;
    let row = rows
        .iter()
        .find(|f| f.uid == Some(uid))
        .ok_or("ERR_EMAIL_NOT_FOUND: check UID with email_list")?;
    let raw = row
        .body()
        .ok_or("ERR_EMAIL_BODY: retry fetching the message")?;
    // A message cut short is longer than MAX here. RFC822.SIZE cannot tell:
    // Exchange and some others report it only roughly.
    if raw.len() > MAX {
        return Err("ERR_EMAIL_SIZE: use a complete message up to 40 MiB".into());
    }
    Ok(raw.to_vec())
}

fn parse(raw: &[u8]) -> Result<Message<'_>, String> {
    MessageParser::default()
        .parse(raw)
        .ok_or_else(|| "ERR_EMAIL_PARSE: check the original message format".into())
}

pub(super) struct Thread {
    pub parent: String,
    pub references: String,
}

fn thread(m: &Message<'_>) -> Result<Thread, String> {
    let id = m
        .message_id()
        .ok_or("ERR_EMAIL_MESSAGE_ID: original has no Message-ID, compose a new message")?;
    let ancestors = m
        .references()
        .as_text_list()
        .or_else(|| m.in_reply_to().as_text_list().filter(|ids| ids.len() == 1))
        .unwrap_or_default();
    let mut refs = Vec::new();
    for item in ancestors.iter().map(|s| s.as_ref()).chain([id]) {
        if item.is_empty()
            || item.len() > 950
            || item
                .bytes()
                .any(|b| !b.is_ascii_graphic() || matches!(b, b'<' | b'>'))
        {
            return Err(BAD_HEADER.into());
        }
        refs.push(format!("<{item}>"));
    }
    Ok(Thread {
        parent: format!("<{id}>"),
        references: refs.join(" "),
    })
}

#[derive(Deserialize)]
struct Reply {
    uid: u32,
    body: String,
    #[serde(default)]
    all: bool,
    smtp_host: Option<String>,
    smtp_port: Option<u16>,
    smtp_user: Option<String>,
}

fn reply(t: &ImapTarget, r: Reply, m: &Message<'_>) -> Result<(EmailSendParams, Thread), String> {
    let mut recipients = Vec::<String>::new();
    let mut add = |list: Option<&mail_parser::Address<'_>>| -> Result<(), String> {
        for addr in list.into_iter().flat_map(|l| l.iter()) {
            let a = addr.address().ok_or(BAD_HEADER)?;
            if !(r.all && a.eq_ignore_ascii_case(&t.imap_user))
                && !recipients.iter().any(|x| x.eq_ignore_ascii_case(a))
            {
                recipients.push(a.into());
            }
        }
        Ok(())
    };
    add(m.reply_to().or_else(|| m.from()))?;
    if r.all {
        add(m.to())?;
        add(m.cc())?;
    }
    let (to, cc) = recipients
        .split_first()
        .ok_or("ERR_EMAIL_RECIPIENT: check original recipients or compose a new message")?;
    let mut subject = m.subject().unwrap_or_default().trim();
    while subject
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case("re:"))
    {
        subject = subject[3..].trim_start();
    }
    let mut p = compose(
        t,
        json!({"to":to,"cc":cc,"subject":format!("Re: {subject}"),"body":r.body,
        "smtp_host":r.smtp_host,"smtp_port":r.smtp_port,"smtp_user":r.smtp_user}),
    )?;
    p.body.push_str("\n\n");
    for line in m.body_text(0).unwrap_or_default().lines() {
        p.body.push_str("> ");
        p.body.push_str(line);
        p.body.push('\n');
    }
    Ok((p, thread(m)?))
}

fn compose(t: &ImapTarget, mut fields: Value) -> Result<EmailSendParams, String> {
    fields["from"] = json!(t.imap_user);
    fields["credentials_env"] = json!(t.credentials_env);
    fields["timeout_ms"] = json!(t.timeout_ms);
    let p = request::parse_request(fields.to_string().as_bytes()).map_err(|_| {
        "ERR_EMAIL_COMPOSE: check addresses, subject (1-200), body (1-10000) and SMTP settings"
    })?;
    if [&p.from, &p.to, &p.subject]
        .into_iter()
        .chain(&p.cc)
        .chain(&p.bcc)
        .any(|s| s.chars().any(char::is_control))
    {
        return Err(BAD_HEADER.into());
    }
    Ok(p)
}

#[derive(Deserialize)]
struct Draft {
    to: String,
    subject: String,
    body: String,
    cc: Option<Vec<String>>,
    bcc: Option<Vec<String>>,
    reply_to_uid: Option<u32>,
}

async fn session<T: Send + 'static>(
    t: ImapTarget,
    password: String,
    op: impl FnOnce(&mut Session) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(move || imap_ops::with_session(&t, &password, op))
        .await
        .map_err(|_| "ERR_EMAIL_IMAP: retry the mailbox operation")?
        .map_err(|e| {
            if e.starts_with("ERR_EMAIL_") {
                e
            } else {
                "ERR_EMAIL_IMAP: check server, login and app password".into()
            }
        })
}

pub async fn handle(
    client: &mut VynkorClient,
    action: &str,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    let (t, fields) = request::split::<Value>(data)
        .map_err(|e| format!("ERR_EMAIL_TARGET: check mailbox settings ({e})"))?;
    let mailbox = t.mailbox.clone();
    let stubbed = imap_stub_enabled();
    let invalid = "ERR_EMAIL_INPUT: check the required fields and their types";
    let uid_err = "ERR_EMAIL_UID: use a positive UID from email_list";
    let password = imap_password(client, &t.credentials_env)
        .await
        .map_err(|_| "ERR_EMAIL_CREDENTIAL: check the credential allowlist and secrets vault")?;
    match action {
        "email_mailboxes" => {
            if stubbed {
                return stub(
                    json!({"mailboxes":[{"name":"Drafts","special_use":["\\Drafts"]}],"stubbed":true}),
                );
            }
            let list = session(t, password, folders).await?;
            stub(json!({"mailboxes":list}))
        }
        "email_attachment" => {
            let a: Attachment = serde_json::from_value(fields).map_err(|_| invalid)?;
            if a.uid == 0 {
                return Err(uid_err.into());
            }
            let dir = download_dir(std::env::var_os(DOWNLOAD).map(PathBuf::from))?;
            if stubbed {
                return Err("ERR_EMAIL_ATTACHMENT: stub messages have no attachments".into());
            }
            let result = session(t, password, move |s| {
                let raw = fetch(s, &mailbox, a.uid)?;
                save(&dir, &parse(&raw)?, &a)
            })
            .await?;
            stub(result)
        }
        "email_draft" => {
            let d: Draft = serde_json::from_value(fields).map_err(|_| invalid)?;
            if d.reply_to_uid == Some(0) {
                return Err(uid_err.into());
            }
            let p = compose(
                &t,
                json!({"to":d.to,"cc":d.cc,"bcc":d.bcc,"subject":d.subject,"body":d.body}),
            )?;
            if stubbed {
                build_message(&p, None, true).map_err(|_| BAD_HEADER)?;
                return stub(json!({"mailbox":"Drafts","stubbed":true,"saved":true}));
            }
            let dest = session(t, password, move |s| {
                let dest = drafts(folders(s)?, std::env::var(DRAFTS).ok())?;
                let link = d
                    .reply_to_uid
                    .map(|uid| thread(&parse(&fetch(s, &mailbox, uid)?)?))
                    .transpose()?;
                let msg = build_message(&p, link.as_ref(), true).map_err(|_| BAD_HEADER)?;
                s.append(&dest, &msg.formatted())
                    .flag(imap::types::Flag::Draft)
                    .finish()
                    .map_err(|_| "ERR_EMAIL_APPEND: check Drafts folder and write access")?;
                Ok(dest)
            })
            .await?;
            stub(json!({"mailbox":dest,"saved":true}))
        }
        "email_reply" => {
            let r: Reply = serde_json::from_value(fields).map_err(|_| invalid)?;
            if r.uid == 0 {
                return Err(uid_err.into());
            }
            let raw = if stubbed {
                b"From: alice@example.com\r\nMessage-ID: <stub@example.com>\r\nSubject: Stub email\r\n\r\nStub".to_vec()
            } else {
                session(t.clone(), password.clone(), move |s| {
                    fetch(s, &mailbox, r.uid)
                })
                .await?
            };
            let (p, link) = reply(&t, r, &parse(&raw)?)?;
            send(p, password, Some(link), stubbed).await.map_err(|e| {
                if e.starts_with("ERR_EMAIL_") {
                    e
                } else {
                    "ERR_EMAIL_SEND: check addresses and SMTP settings".into()
                }
            })
        }
        _ => Err(invalid.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn target() -> ImapTarget {
        request::split::<Value>(br#"{"imap_user":"me@example.org","credentials_env":"TEST"}"#)
            .unwrap()
            .0
    }

    #[test]
    fn threaded_reply_and_reply_all() {
        let msg=parse(b"From: a@example.org\r\nReply-To: b@example.org\r\nTo: ME@example.org, c@example.org\r\nCc: c@example.org, d@example.org\r\nSubject: re: RE: Test\r\nMessage-ID: <parent@example.org>\r\nReferences: <root@example.org>\r\n\r\none\r\ntwo").unwrap();
        for all in [true, false] {
            let r = serde_json::from_value(json!({"uid":1,"body":"ok","all":all})).unwrap();
            let (p, link) = reply(&target(), r, &msg).unwrap();
            assert_eq!(p.to, "b@example.org");
            assert_eq!(p.subject, "Re: Test");
            assert_eq!(
                p.cc,
                if all {
                    vec!["c@example.org", "d@example.org"]
                } else {
                    vec![]
                }
            );
            assert!(p.body.contains("> one\n> two"));
            let raw = String::from_utf8(build_message(&p, Some(&link), false).unwrap().formatted())
                .unwrap();
            assert!(raw.contains("In-Reply-To: <parent@example.org>"));
            assert!(raw.contains("References: <root@example.org> <parent@example.org>"));
        }
        assert!(thread(&parse(b"From: a@example.org\r\n\r\nx").unwrap()).is_err());
    }

    #[test]
    fn draft_keeps_bcc_and_rejects_injection() {
        let mut fields =
            json!({"to":"a@example.org","bcc":["b@example.org"],"subject":"Hi","body":"ok"});
        let p = compose(&target(), fields.clone()).unwrap();
        assert!(
            String::from_utf8(build_message(&p, None, true).unwrap().formatted())
                .unwrap()
                .contains("Bcc: b@example.org")
        );
        fields["subject"] = json!("Hi\r\nBcc: spy@example.org");
        assert!(compose(&target(), fields).is_err());
        let list = vec![Folder {
            name: "[Gmail]/Drafts".into(),
            special_use: vec!["\\Drafts".into()],
        }];
        assert_eq!(
            drafts(list, Some("Other".into())).unwrap(),
            "[Gmail]/Drafts"
        );
        assert_eq!(drafts(vec![], Some("Other".into())).unwrap(), "Other");
        assert!(drafts(vec![], Some("bad\r\n".into())).is_err());
        assert!(drafts(vec![], None).is_err());
    }

    #[test]
    fn confined_unique_download() {
        assert!(check_size(25 * 1024 * 1024).is_ok());
        assert!(check_size(25 * 1024 * 1024 + 1).is_err());
        assert!(download_dir(None).is_err());
        assert!(download_dir(Some("relative".into())).is_err());
        let dir = tempfile::tempdir().unwrap();
        let msg=parse(b"Content-Type: multipart/mixed; boundary=X\r\n\r\n--X\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"../../bad\"\r\nContent-Transfer-Encoding: base64\r\n\r\nYWJj\r\n--X--\r\n").unwrap();
        let mut a = Attachment {
            uid: 1,
            index: Some(0),
            filename: None,
        };
        let first = save(dir.path(), &msg, &a).unwrap();
        a.filename = Some("../../bad".into());
        assert!(save(dir.path(), &msg, &a).is_err());
        a.index = None;
        let second = save(dir.path(), &msg, &a).unwrap();
        assert_ne!(first["path"], second["path"]);
        let path = Path::new(first["path"].as_str().unwrap());
        assert_eq!(path.parent(), Some(dir.path()));
        assert_eq!(std::fs::read(path).unwrap(), b"abc");
        assert_eq!(first["size"], 3);
        assert_eq!(first["type"], "application/octet-stream");
    }
}
