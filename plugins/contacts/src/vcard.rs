use crate::request::{parse_request, ContactsRequest};
use crate::store::{Contact, Labeled};

pub fn keys(c: &Contact) -> Vec<String> {
    let mut out = Vec::new();
    for e in std::iter::once(&c.email).chain(c.emails.iter().map(|x| &x.value)) {
        if !e.trim().is_empty() {
            out.push(format!("e:{}", e.trim().to_lowercase()))
        }
    }
    for p in std::iter::once(&c.phone).chain(c.phones.iter().map(|x| &x.value)) {
        let digits: String = p.chars().filter(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            out.push(format!("p:{digits}"))
        }
    }
    out
}

fn split(s: &str, sep: char) -> Vec<String> {
    let mut result = Vec::new();
    let mut field = String::new();
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            field.push(match chars.next() {
                Some('n' | 'N') => '\n',
                Some(c) => c,
                None => '\\',
            })
        } else if ch == sep {
            result.push(std::mem::take(&mut field))
        } else {
            field.push(ch)
        }
    }
    result.push(field);
    result
}

fn is_qp(line: &str) -> bool {
    line.split_once(':').is_some_and(|(header, _)| {
        header
            .split(';')
            .any(|p| p.eq_ignore_ascii_case("ENCODING=QUOTED-PRINTABLE"))
    })
}

/// Address books write dates in many ways. Keep what is clear, drop the rest.
fn birthday(value: &str) -> String {
    let day = value.trim().split(['T', ' ']).next().unwrap_or_default();
    let (prefix, rest) = match day.strip_prefix("--") {
        Some(rest) => ("--", rest),
        None => ("", day),
    };
    let digits: String = rest.chars().filter(|c| *c != '-').collect();
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return String::new();
    }
    let date = match (prefix, digits.len()) {
        ("--", 4) => format!("--{}-{}", &digits[..2], &digits[2..]),
        // Apple stores a birthday without a year as 1604.
        ("", 8) if digits.starts_with("1604") => format!("--{}-{}", &digits[4..6], &digits[6..]),
        ("", 8) => format!("{}-{}-{}", &digits[..4], &digits[4..6], &digits[6..]),
        _ => return String::new(),
    };
    crate::birthday(&date).map_or(String::new(), |_| date)
}

/// Parsed cards and the number of cards that could not become a contact.
/// One bad card must not reject a whole phone book.
pub fn parse(data: &str) -> Result<(Vec<Contact>, usize), String> {
    let mut cards = Vec::new();
    let mut failed = 0;
    let mut lines = data.trim_start_matches('\u{feff}').lines().peekable();
    let mut current = None;
    let mut version = false;
    let mut fallback = String::new();
    let mut organization = String::new();
    while let Some(first) = lines.next() {
        if first.trim().is_empty() {
            continue;
        }
        let mut line = first.to_string();
        let mut header_done = first.contains(':');
        let mut qp = is_qp(first);
        while let Some(next) = lines.peek() {
            let soft = qp && line.ends_with('=');
            let folded = next.strip_prefix([' ', '\t']);
            if !soft && folded.is_none() {
                break;
            }
            if soft {
                line.pop();
            }
            line.push_str(folded.unwrap_or(next));
            if !header_done && next.contains(':') {
                header_done = true;
                qp = is_qp(&line)
            }
            lines.next();
        }
        if line.eq_ignore_ascii_case("BEGIN:VCARD") {
            if current.is_some() || cards.len() + failed >= 5000 {
                return Err("avoid nested cards and limit input to 5000 cards".into());
            }
            current = Some(Contact::default());
            version = false;
            fallback.clear();
            organization.clear();
            continue;
        }
        let c = current.as_mut().ok_or("expected BEGIN:VCARD")?;
        if line.eq_ignore_ascii_case("END:VCARD") {
            if !version {
                return Err("provide VERSION 2.1, 3.0 or 4.0".into());
            }
            if c.name.trim().is_empty() {
                c.name = std::mem::take(&mut fallback)
            }
            // Shops and services often have no name at all.
            for other in [&organization, &c.email, &c.phone] {
                if c.name.trim().is_empty() {
                    c.name = other.clone()
                }
            }
            // Apply exactly the same limits and normalization as interactive creation.
            let bytes = serde_json::to_vec(c).map_err(|_| "invalid contact")?;
            let request = parse_request("contact_create", &bytes);
            failed += usize::from(request.is_err());
            if let Ok(ContactsRequest::Create {
                name,
                email,
                phone,
                notes,
                tags,
                extra,
            }) = request
            {
                let mut contact = Contact {
                    name,
                    email,
                    phone,
                    notes,
                    tags,
                    ..Default::default()
                };
                extra.apply(&mut contact);
                cards.push(contact)
            }
            current = None;
            continue;
        }
        // Leftovers of an embedded photo and other stray lines carry no contact data.
        let Some((head, raw)) = line.split_once(':') else {
            continue;
        };
        let mut params = head.split(';');
        let name = params
            .next()
            .unwrap_or_default()
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if !matches!(
            name.as_str(),
            "VERSION"
                | "N"
                | "FN"
                | "ORG"
                | "EMAIL"
                | "TEL"
                | "BDAY"
                | "ADR"
                | "NOTE"
                | "X-TELEGRAM"
                | "CATEGORIES"
        ) {
            continue;
        }
        let mut label = String::new();
        let mut additional = false;
        for param in params {
            let (key, v) = param.split_once('=').unwrap_or(("TYPE", param));
            if key.eq_ignore_ascii_case("X-VYNKOR-EXTRA") {
                additional = true;
            }
            if key.eq_ignore_ascii_case("TYPE")
                && label.is_empty()
                && !v.eq_ignore_ascii_case("PREF")
            {
                label = v.trim_matches('"').into()
            }
            if key.eq_ignore_ascii_case("CHARSET")
                && !v.eq_ignore_ascii_case("UTF-8")
                && !v.eq_ignore_ascii_case("US-ASCII")
            {
                return Err("convert cards to UTF-8".into());
            }
        }
        let decoded;
        let raw = if qp {
            let bytes = quoted_printable::decode(raw, quoted_printable::ParseMode::Robust)
                .map_err(|_| "invalid quoted-printable")?;
            decoded = String::from_utf8(bytes).map_err(|_| "provide UTF-8 text")?;
            &decoded
        } else {
            raw
        };
        if raw.len() > 16384 || raw.contains('\0') {
            return Err("shorten the property or remove NUL characters".into());
        }
        let mut value = split(raw, '\0').into_iter().next().unwrap_or_default();
        match name.as_str() {
            "VERSION" => {
                if !matches!(raw, "2.1" | "3.0" | "4.0") {
                    return Err("unsupported VERSION".into());
                }
                version = true
            }
            "FN" => c.name = value,
            "N" => {
                let parts = split(raw, ';');
                fallback = [3, 1, 2, 0, 4]
                    .iter()
                    .filter_map(|&i| parts.get(i))
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            "ADR" => {
                if c.address.is_empty() {
                    c.address = split(raw, ';')
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            }
            "NOTE" => c.notes = value,
            "X-TELEGRAM" => c.telegram = value,
            "CATEGORIES" => c.tags = split(raw, ','),
            "BDAY" => c.birthday = birthday(&value),
            "ORG" => {
                organization = split(raw, ';')
                    .into_iter()
                    .find(|s| !s.trim().is_empty())
                    .unwrap_or_default()
            }
            "EMAIL" | "TEL" => {
                let (primary, extras, scheme) = if name == "TEL" {
                    (&mut c.phone, &mut c.phones, "tel:")
                } else {
                    (&mut c.email, &mut c.emails, "mailto:")
                };
                if value
                    .get(..scheme.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
                {
                    value.drain(..scheme.len());
                }
                if !value.trim().is_empty() {
                    if primary.is_empty() && !additional {
                        *primary = value
                    } else {
                        extras.push(Labeled { label, value });
                        if extras.len() > 32 {
                            return Err("limit additional numbers or emails to 32".into());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if current.is_some() || cards.len() + failed == 0 {
        return Err("provide complete BEGIN:VCARD / END:VCARD blocks".into());
    }
    Ok((cards, failed))
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace("\r\n", "\n")
        .replace(['\r', '\n'], "\\n")
        .replace(';', "\\;")
        .replace(',', "\\,")
}
fn line(out: &mut String, s: &str) {
    let mut n = 0;
    for ch in s.chars() {
        if n + ch.len_utf8() > 75 {
            out.push_str("\r\n ");
            n = 1
        }
        out.push(ch);
        n += ch.len_utf8()
    }
    out.push_str("\r\n")
}
pub fn export(contacts: &[Contact]) -> String {
    let mut out = String::new();
    for c in contacts {
        out.push_str("BEGIN:VCARD\r\nVERSION:3.0\r\n");
        line(&mut out, &format!("FN:{}", escape(&c.name)));
        line(&mut out, &format!("N:{};;;;", escape(&c.name)));
        for (key, value) in [
            ("EMAIL", &c.email),
            ("TEL", &c.phone),
            ("BDAY", &c.birthday),
            ("NOTE", &c.notes),
            ("X-TELEGRAM", &c.telegram),
        ] {
            if !value.is_empty() {
                line(&mut out, &format!("{key}:{}", escape(value)))
            }
        }
        if !c.address.is_empty() {
            line(&mut out, &format!("ADR:;;{};;;;", escape(&c.address)))
        }
        if !c.tags.is_empty() {
            line(
                &mut out,
                &format!(
                    "CATEGORIES:{}",
                    c.tags
                        .iter()
                        .map(|s| escape(s))
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            )
        }
        for (key, items, primary) in [("EMAIL", &c.emails, &c.email), ("TEL", &c.phones, &c.phone)]
        {
            // Preserve additional-only lists without promoting the first entry.
            let marker = if primary.is_empty() {
                ";X-VYNKOR-EXTRA=1"
            } else {
                ""
            };
            for item in items {
                let label = &item.label;
                let param = if label.is_empty() {
                    String::new()
                } else if label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-,".contains(&b))
                {
                    format!(";TYPE={label}")
                } else {
                    format!(
                        ";TYPE=\"{}\"",
                        label.replace(['"', '\r', '\n', ':', ';'], " ")
                    )
                };
                line(
                    &mut out,
                    &format!("{key}{marker}{param}:{}", escape(&item.value)),
                )
            }
        }
        out.push_str("END:VCARD\r\n");
    }
    out
}
