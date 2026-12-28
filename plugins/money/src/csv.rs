use super::{ledger::*, *};
use chrono::{NaiveDate, TimeZone};
use std::collections::HashSet;
const BAD: &str = "ERR_MONEY_CSV: check header mapping, delimiter, quotes and date format";
fn parse(s: &str, sep: char) -> Res<Vec<Vec<String>>> {
    let mut rows = vec![];
    let mut row = vec![];
    let mut field = String::new();
    let mut chars = s.chars().peekable();
    let mut quoted = false;
    let mut closed = false;
    while let Some(ch) = chars.next() {
        if quoted {
            if ch != '"' {
                field.push(ch)
            } else if chars.peek() == Some(&'"') {
                chars.next();
                field.push('"')
            } else {
                quoted = false;
                closed = true
            }
        } else if ch == sep || matches!(ch, '\n' | '\r') {
            row.push(std::mem::take(&mut field));
            closed = false;
            if ch != sep {
                if row.len() > 1 || !row[0].is_empty() {
                    rows.push(std::mem::take(&mut row))
                } else {
                    row.clear()
                }
            }
        } else if closed {
            return Err(BAD);
        } else if ch == '"' {
            if !field.is_empty() {
                return Err(BAD);
            }
            quoted = true
        } else {
            field.push(ch)
        }
    }
    if quoted {
        return Err(BAD);
    }
    if closed || !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row)
    }
    Ok(rows)
}
const FIELDS: [&str; 6] = ["amount", "currency", "category", "note", "kind", "at_ms"];
pub fn import(book: &mut Book, p: &Value, c: &str, z: chrono_tz::Tz) -> Res<Value> {
    let data = p["data"]
        .as_str()
        .ok_or(BAD)?
        .trim_start_matches('\u{feff}');
    let dry = p
        .get("dry_run")
        .map_or(Ok(true), |v| v.as_bool().ok_or(BAD))?;
    let sep = match p.get("delimiter").map(Value::as_str) {
        None => data
            .lines()
            .next()
            .and_then(|h| h.chars().find(|c| matches!(c, ',' | ';' | '\t')))
            .unwrap_or(','),
        Some(Some(",")) => ',',
        Some(Some(";")) => ';',
        Some(Some("\t")) => '\t',
        _ => return Err(BAD),
    };
    let rows = parse(data, sep)?;
    let header = rows.first().ok_or(BAD)?;
    let mapping = p
        .get("mapping")
        .map(|v| v.as_object().ok_or(BAD))
        .transpose()?;
    if mapping.is_some_and(|m| {
        m.keys()
            .any(|k| k != "date" && !FIELDS.contains(&k.as_str()))
    }) || p.get("date_format").is_some_and(|v| !v.is_string())
    {
        return Err(BAD);
    }
    let mut columns = BTreeMap::new();
    for k in FIELDS.into_iter().chain(["date"]) {
        let mapped = mapping.and_then(|m| m.get(k));
        let name = mapped.map_or(Ok(k), |v| v.as_str().ok_or(BAD))?;
        let mut matches = header.iter().enumerate().filter(|(_, h)| h.trim() == name);
        if let Some((i, _)) = matches.next() {
            if matches.next().is_some() {
                return Err(BAD);
            }
            columns.insert(k, i);
        } else if mapped.is_some() {
            return Err(BAD);
        }
    }
    if !columns.contains_key("amount")
        || columns.contains_key("date") == columns.contains_key("at_ms")
    {
        return Err(BAD);
    }
    let mut seen: HashSet<_> = book
        .rows
        .iter()
        .filter(|e| e.deleted.is_none())
        .cloned()
        .map(|mut e| {
            e.id = 0;
            e
        })
        .collect();
    let mut added = 0;
    for row in &rows[1..] {
        if row.len() != header.len() {
            return Err(BAD);
        }
        let mut v = json!({});
        for (&k, &i) in &columns {
            let s = &row[i];
            match k {
                "amount" => v[k] = json!(s.trim().replace(',', ".")),
                "at_ms" => v[k] = json!(s.parse::<i64>().map_err(|_| BAD)?),
                "date" => {
                    let d = NaiveDate::parse_from_str(
                        s,
                        p["date_format"].as_str().unwrap_or("%Y-%m-%d"),
                    )
                    .map_err(|_| BAD)?;
                    v["at_ms"] = json!(z
                        .from_local_datetime(&d.and_hms_opt(0, 0, 0).ok_or(BAD)?)
                        .earliest()
                        .ok_or(BAD)?
                        .timestamp_millis())
                }
                _ if !s.is_empty() => v[k] = json!(s),
                _ => (),
            }
        }
        let e = entry(&v, c, 0, z, None)?;
        if seen.insert(e.clone()) {
            added += 1;
            if !dry {
                book.push(e)?;
            }
        }
    }
    Ok(json!({"dry_run":dry,"accepted":added,"duplicates":rows.len()-1-added}))
}
fn quote(s: &str) -> String {
    let prefix = if s
        .trim_start_matches(|c: char| c.is_whitespace() || c.is_control() || c == '\u{feff}')
        .starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠'])
        || s.starts_with(['\t', '\r', '\n'])
    {
        "'"
    } else {
        ""
    };
    format!("\"{prefix}{}\"", s.replace('"', "\"\""))
}
pub fn export(rows: Vec<&Entry>) -> String {
    let mut out = FIELDS.join(",") + "\r\n";
    for e in rows {
        out += &[
            display(e.amount_minor, &e.currency),
            e.currency.clone(),
            e.category.clone(),
            e.note.clone(),
            e.kind.clone(),
            e.at_ms.to_string(),
        ]
        .map(|s| quote(&s))
        .join(",");
        out += "\r\n"
    }
    out
}
