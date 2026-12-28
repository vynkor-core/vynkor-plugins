//! `contacts` plugin — vCard-ish contact store over `database`.

pub mod request;
pub mod store;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use chrono::{Datelike, NaiveDate};
use std::sync::Arc;
use store::Contact;
use tokio::sync::{Mutex, OnceCell};
mod vcard;

#[derive(Debug, Clone)]
pub struct Config {
    pub db_timeout_ms: u32,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            db_timeout_ms: 5000,
        }
    }
}
impl Config {
    pub fn from_env() -> Self {
        let db_timeout_ms = std::env::var("CONTACTS_PLUGIN_DB_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5000);
        Self { db_timeout_ms }
    }
}

pub struct RpcCall {
    pub action: String,
    pub params_json: Vec<u8>,
    pub timeout_ms: u32,
    pub reply: oneshot::Sender<Result<Value, String>>,
}
#[derive(Clone)]
pub struct Rpc {
    tx: mpsc::Sender<RpcCall>,
    lock: Arc<Mutex<()>>,
    schema: Arc<OnceCell<()>>,
}
impl Rpc {
    pub fn new(tx: mpsc::Sender<RpcCall>) -> Self {
        Self {
            tx,
            lock: Default::default(),
            schema: Default::default(),
        }
    }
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
            .send(RpcCall {
                action: action.to_string(),
                params_json,
                timeout_ms,
                reply,
            })
            .await
            .map_err(|_| format!("database.{action} aborted: serve loop is shutting down"))?;
        let effective = if timeout_ms == 0 { 30_000 } else { timeout_ms };
        match tokio::time::timeout(std::time::Duration::from_millis(effective as u64), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(format!(
                "database.{action} aborted: serve loop is shutting down"
            )),
            Err(_) => Err(format!("database.{action} timed out after {effective} ms")),
        }
    }
}

#[derive(Debug)]
pub struct ChangeEvent {
    pub event_type: &'static str,
    pub payload: Value,
}
#[derive(Debug)]
pub struct ActionResult {
    pub data: Vec<u8>,
    pub event: Option<ChangeEvent>,
}

pub async fn handle_action(
    rpc: Rpc,
    config: &Config,
    action: &str,
    params_json: &[u8],
) -> Result<ActionResult, String> {
    if action == "contacts_status" {
        let data = serde_json::to_vec(
            &serde_json::json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}),
        )
        .map_err(|e| format!("failed to encode response: {e}"))?;
        return Ok(ActionResult { data, event: None });
    }
    let req = request::parse_request(action, params_json)
        .map_err(|e| format!("ERR_CONTACTS_INPUT: {e}"))?;
    // Serialize read-modify-write operations and deduplication across handlers.
    let _guard = rpc.lock.lock().await;
    let db = store::Db::new(rpc.clone(), config.db_timeout_ms);
    rpc.schema
        .get_or_try_init(|| db.schema())
        .await
        .map_err(|e| format!("ERR_CONTACTS_SCHEMA: check database version: {e}"))?;
    dispatch(db, req, store::now_ms()).await.map_err(|e| {
        if e.starts_with("ERR_CONTACTS_") {
            e
        } else {
            format!("ERR_CONTACTS_DATABASE: check database and retry: {e}")
        }
    })
}
async fn dispatch(
    db: store::Db,
    req: request::ContactsRequest,
    now: i64,
) -> Result<ActionResult, String> {
    use request::ContactsRequest::*;

    match req {
        Create {
            name,
            email,
            phone,
            notes,
            tags,
            extra,
        } => {
            let id = db.next_id().await?.to_string();

            let mut contact = Contact {
                id: id.clone(),
                name,
                email,
                phone,
                notes,
                tags,
                created_at_ms: now,
                updated_at_ms: now,
                ..Default::default()
            };
            extra.apply(&mut contact);
            db.put(&contact).await?;
            ok(
                json!({"id": id, "contact": contact}),
                Some(changed("created", &contact.id)),
            )
        }
        Get { id } => match db.get(&id, false, now).await? {
            Some(c) => ok(json!({"found": true, "contact": c}), None),
            None => ok(json!({"found": false, "contact": Value::Null}), None),
        },
        List {
            query,
            tag,
            limit,
            offset,
            trashed,
        } => {
            let mut contacts = db.list(trashed, now).await?;
            if let Some(tag) = tag {
                contacts.retain(|c| c.tags.iter().any(|t| t == &tag));
            }
            if let Some(q) = query {
                let ql = q.to_lowercase();
                contacts.retain(|c| {
                    c.name.to_lowercase().contains(&ql)
                        || c.email.to_lowercase().contains(&ql)
                        || c.phone.contains(&ql)
                        || c.telegram.to_lowercase().contains(&ql)
                        || c.address.to_lowercase().contains(&ql)
                        || c.emails
                            .iter()
                            .chain(&c.phones)
                            .any(|x| x.value.to_lowercase().contains(&ql))
                        || c.notes.to_lowercase().contains(&ql)
                });
            }
            contacts.sort_by(|a, b| {
                b.updated_at_ms
                    .cmp(&a.updated_at_ms)
                    .then_with(|| id_num(b).cmp(&id_num(a)))
            });
            let total = contacts.len();
            let page: Vec<&Contact> = contacts.iter().skip(offset).take(limit).collect();
            ok(json!({"contacts": page, "total": total}), None)
        }
        Update {
            id,
            name,
            email,
            phone,
            notes,
            tags,
            extra,
        } => {
            let mut c = db.get(&id, false, now).await?.ok_or_else(|| {
                "ERR_CONTACTS_MISSING: contact not found, check id or restore it".to_string()
            })?;
            if let Some(v) = name {
                c.name = v;
            }
            if let Some(v) = email {
                c.email = v;
            }
            if let Some(v) = phone {
                c.phone = v;
            }
            if let Some(v) = notes {
                c.notes = v;
            }
            if let Some(v) = tags {
                c.tags = v;
            }
            extra.apply(&mut c);
            c.updated_at_ms = now;
            db.put(&c).await?;
            ok(
                json!({"updated": true, "contact": c}),
                Some(changed("updated", &c.id)),
            )
        }
        Restore(id) => {
            let Some(mut c) = db.get(&id, true, now).await? else {
                return ok(json!({"restored":false}), None);
            };
            c.deleted_at_ms = None;
            c.updated_at_ms = now;
            db.put(&c).await?;
            ok(json!({"restored":true}), Some(changed("restored", &id)))
        }
        Resolve(name) => ok(resolve(db.list(false, now).await?, &name), None),
        Birthdays(days) => {
            let today = chrono::DateTime::from_timestamp_millis(now)
                .ok_or("check system clock")?
                .with_timezone(&chrono::Local)
                .date_naive();
            ok(upcoming(db.list(false, now).await?, today, days), None)
        }
        Export => {
            let contacts = db.list(false, now).await?;
            ok(
                json!({"data":vcard::export(&contacts),"count":contacts.len()}),
                None,
            )
        }
        Import(data) => {
            let (cards, failed) = vcard::parse(&data)
                .map_err(|e| format!("ERR_CONTACTS_VCF: check vCard data: {e}"))?;
            let mut seen = std::collections::HashSet::new();
            for c in db.list(false, now).await? {
                seen.extend(vcard::keys(&c))
            }
            let mut imported = 0;
            let mut skipped = 0;
            for mut c in cards {
                let keys = vcard::keys(&c);
                if keys.iter().any(|k| seen.contains(k)) {
                    skipped += 1;
                    continue;
                }
                seen.extend(keys);
                c.id = db.next_id().await?.to_string();
                c.created_at_ms = now;
                c.updated_at_ms = now;
                db.put(&c).await?;
                imported += 1;
            }
            ok(
                json!({"imported":imported,"skipped":skipped,"failed":failed}),
                None,
            )
        }
        Delete { id } => {
            let deleted = if let Some(mut c) = db.get(&id, false, now).await? {
                c.deleted_at_ms = Some(now);
                db.put(&c).await?;
                true
            } else {
                false
            };
            let ev = deleted.then(|| changed("deleted", &id));
            ok(json!({"deleted": deleted}), ev)
        }
    }
}

fn id_num(c: &Contact) -> u64 {
    c.id.parse::<u64>().unwrap_or(0)
}
fn ok(data: Value, event: Option<ChangeEvent>) -> Result<ActionResult, String> {
    let data = serde_json::to_vec(&data).map_err(|e| format!("failed to encode response: {e}"))?;
    Ok(ActionResult { data, event })
}
fn changed(op: &'static str, id: &str) -> ChangeEvent {
    ChangeEvent {
        event_type: "changed",
        payload: json!({"op": op, "id": id}),
    }
}

fn words(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
}
fn resolve(contacts: Vec<Contact>, query: &str) -> Value {
    let query = query.to_lowercase();
    let terms: Vec<_> = words(&query).collect();
    let mut ranked = Vec::new();
    for c in contacts {
        let name = c.name.to_lowercase();
        let parts: Vec<_> = words(&name).collect();
        let rank = if parts == terms {
            0
        } else if terms.iter().all(|t| parts.iter().any(|w| w.starts_with(t))) {
            1
        } else if terms.iter().all(|t| parts.iter().any(|w| w.contains(t))) {
            2
        } else {
            continue;
        };
        ranked.push((rank, c))
    }
    ranked.sort_by_key(|(r, c)| (*r, id_num(c)));
    // Enough to ask "which one?", without returning the whole address book.
    ranked.truncate(20);
    let ambiguous = ranked.len() > 1 && ranked[0].0 == ranked[1].0;
    let candidates: Vec<_> = ranked
        .into_iter()
        .map(|(r, c)| json!({"quality":(["exact","prefix","substring"][r]),"contact":c}))
        .collect();
    json!({"ambiguous":ambiguous,"candidates":candidates})
}

fn birthday(s: &str) -> Option<NaiveDate> {
    let full = if let Some(md) = s.strip_prefix("--") {
        format!("2000-{md}")
    } else {
        s.into()
    };
    if full.len() != 10 || !full.is_ascii() {
        return None;
    }
    let d = NaiveDate::parse_from_str(&full, "%Y-%m-%d").ok()?;
    (d.year() > 0 && d.to_string() == full).then_some(d)
}
fn upcoming(contacts: Vec<Contact>, today: NaiveDate, days: u32) -> Value {
    let mut rows = Vec::new();
    for c in contacts {
        let Some(b) = birthday(&c.birthday) else {
            continue;
        };
        let known = !c.birthday.starts_with("--");
        let year = if known {
            today.year().max(b.year())
        } else {
            today.year()
        };
        let Some(date) = [year, year + 1]
            .into_iter()
            .filter_map(|y| {
                NaiveDate::from_ymd_opt(y, b.month(), b.day())
                    .or_else(|| NaiveDate::from_ymd_opt(y, 2, 28))
            })
            .find(|d| *d >= today)
        else {
            continue;
        };
        let left = (date - today).num_days();
        if left <= i64::from(days) {
            let mut row = json!({"id":c.id,"name":c.name,"birthday":c.birthday,"date":date.to_string(),"days_until":left});
            if known {
                row["age"] = json!(date.year() - b.year())
            }
            rows.push((date, row))
        }
    }
    rows.sort_by_key(|r| r.0);
    json!({"birthdays":rows.into_iter().map(|(_,v)|v).collect::<Vec<_>>()})
}

#[cfg(test)]
mod tests {
    use super::*;
    fn person(name: &str, date: &str) -> Contact {
        Contact {
            name: name.into(),
            birthday: date.into(),
            ..Default::default()
        }
    }
    #[test]
    fn name_quality_and_ties() {
        let people = vec![
            person("Joanna", ""),
            person("Li Anna", ""),
            person("Anna Lee", ""),
        ];
        let v = resolve(people.clone(), "ANNA");
        assert_eq!(v["ambiguous"], true);
        assert_eq!(v["candidates"][0]["quality"], "prefix");
        assert_eq!(v["candidates"][2]["quality"], "substring");
        let mut all = people;
        all.push(person("Anna", ""));
        let v = resolve(all, "anna");
        assert_eq!(v["ambiguous"], false);
        assert_eq!(v["candidates"][0]["quality"], "exact");
        assert_eq!(
            resolve(vec![person("Анна", ""), person("АННА", "")], "анна")["ambiguous"],
            true
        );
    }
    #[test]
    fn dates() {
        let today = birthday("2024-12-31").unwrap();
        let rows = upcoming(
            vec![
                person("Leap", "2000-02-29"),
                person("New", "--01-01"),
                person("Now", "--12-31"),
                person("Later", "--03-01"),
            ],
            today,
            59,
        );
        let r = rows["birthdays"].as_array().unwrap();
        assert_eq!(r.len(), 3);
        assert_eq!(r[0]["days_until"], 0);
        assert_eq!(r[1]["days_until"], 1);
        assert!(r[1].get("age").is_none());
        assert_eq!(r[2]["age"], 25);
        assert_eq!(r[2]["date"], "2025-02-28");
        assert_eq!(
            upcoming(
                vec![person("Leap", "--02-29")],
                birthday("2024-02-28").unwrap(),
                1
            )["birthdays"][0]["date"],
            "2024-02-29"
        );
    }
    #[test]
    fn rejected_inputs() {
        for (action, p) in [
            ("contact_update", json!({"id":"1","birthday":"2023-02-29"})),
            ("contact_create", json!({"name":"X","birthday":"--2-29"})),
            (
                "contact_create",
                json!({"name":"X","emails":[{"label":"work","value":"invalid"}]}),
            ),
            ("contact_resolve", json!({"name":" "})),
            ("contact_birthdays", json!({"days":-1})),
            (
                "contact_import_vcf",
                json!({"data":"x".repeat(5*1024*1024+1)}),
            ),
        ] {
            assert!(request::parse_request(action, &serde_json::to_vec(&p).unwrap()).is_err())
        }
        for s in ["BEGIN:VCARD", "BEGIN:VCARD\nVERSION:5.0\nFN:X\nEND:VCARD"] {
            assert!(vcard::parse(s).is_err())
        }
        assert!(
            vcard::parse(&"BEGIN:VCARD\nVERSION:3.0\nFN:X\nEND:VCARD\n".repeat(5001))
                .unwrap_err()
                .contains("5000")
        );
    }
    #[test]
    fn cards() {
        let data="BEGIN:VCARD\r\nVERSION:2.1\r\nN:Smith;Anna;;;\r\nNOTE;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:=D0=90=\r\n=D0=91\r\nADR:;;Main\\; St;London;;;UK\r\nEND:VCARD\r\nBEGIN:VCARD\nVERSION:4.0\nFN:李\n 明\nTEL;VALUE=uri:tel:+123\nTEL;TYPE=work:456\nBDAY:--0229\nEND:VCARD";
        let mut cards = vcard::parse(data).unwrap().0;
        assert_eq!(cards[0].name, "Anna Smith");
        assert_eq!(cards[0].notes, "АБ");
        assert_eq!(cards[0].address, "Main; St, London, UK");
        assert_eq!(cards[1].name, "李明");
        assert_eq!(cards[1].birthday, "--02-29");
        assert_eq!(cards[1].phone, "+123");
        cards[1].notes = "文,;\\\n".repeat(60);
        cards[0].emails.push(store::Labeled {
            label: "Дом".into(),
            value: "x@y.org".into(),
        });
        let encoded = vcard::export(&cards);
        assert!(encoded.lines().all(|s| s.len() <= 75));
        assert_eq!(vcard::parse(&encoded).unwrap(), (cards, 0));
    }
    #[test]
    fn phone_book_quirks_do_not_stop_the_import() {
        let card = |body: &str| format!("BEGIN:VCARD\nVERSION:3.0\n{body}\nEND:VCARD\n");
        let data = [
            card("FN:\nORG:Pharmacy;Sales\nTEL:1"),
            card("TEL:+998 90"),
            card("FN:Bad\nEMAIL:not an address"),
            card("FN:Apple\nBDAY;X-APPLE-OMIT-YEAR=1604:1604-05-12"),
            card("FN:Time\nBDAY:1990-05-12T00:00:00Z"),
            card("FN:Text\nBDAY;VALUE=text:circa 1800"),
            card("FN:Photo\nPHOTO;ENCODING=b:AAAA\nBBBB=="),
            card("NOTE:nobody"),
        ]
        .concat();
        let (cards, failed) = vcard::parse(&data).unwrap();
        let seen: Vec<_> = cards
            .iter()
            .map(|c| (c.name.as_str(), c.birthday.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("Pharmacy", ""),
                ("+998 90", ""),
                ("Apple", "--05-12"),
                ("Time", "1990-05-12"),
                ("Text", ""),
                ("Photo", ""),
            ]
        );
        assert_eq!(failed, 2);
    }
}
