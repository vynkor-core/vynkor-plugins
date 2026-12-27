use super::*;
use chrono::{Datelike, TimeZone};
use chrono_tz::Tz;
use money::precision;
use serde::Serialize;
pub type Res<T> = Result<T, &'static str>;
const DB: &str = "ERR_MONEY_DATABASE: check database availability and ledger size";
const DATE: &str = "ERR_MONEY_DATE: use a valid timestamp or local date";
#[derive(Default, Serialize, Deserialize)]
pub struct Book {
    next: u64,
    pub rows: Vec<Entry>,
    budgets: Vec<Budget>,
}
#[derive(Serialize, Deserialize, Clone, Default, PartialEq, Eq, Hash)]
pub struct Entry {
    pub id: u64,
    pub amount_minor: i64,
    pub currency: String,
    pub category: String,
    pub note: String,
    pub kind: String,
    pub at_ms: i64,
    pub deleted: Option<i64>,
}
#[derive(Serialize, Deserialize)]
struct Budget {
    category: Option<String>,
    currency: String,
    amount_minor: i64,
}

pub fn minor(v: &Value, c: &str) -> Res<i64> {
    let d = Decimal::amount(&serde_json::value::to_raw_value(v).map_err(|_| INPUT)?)?;
    let n = precision(c)
        .checked_sub(d.places)
        .ok_or("ERR_MONEY_PRECISION: reduce decimal places for this currency")?;
    i64::try_from(d.digits * 10u128.pow(n)).map_err(|_| INPUT)
}
pub fn display(n: i64, c: &str) -> String {
    Decimal {
        digits: n.unsigned_abs().into(),
        places: precision(c),
    }
    .convert(
        Decimal {
            digits: 1,
            places: 0,
        },
        c,
    )
}
fn string<'a>(p: &'a Value, k: &str) -> Res<Option<&'a str>> {
    p.get(k).map(|v| v.as_str().ok_or(INPUT)).transpose()
}
fn num(p: &Value, k: &str, default: i64) -> Res<i64> {
    p.get(k).map_or(Ok(default), |v| v.as_i64().ok_or(INPUT))
}
fn date(t: i64, z: Tz) -> Res<chrono::NaiveDate> {
    let d = z.timestamp_millis_opt(t).single().ok_or(DATE)?;
    if !(1..=9999).contains(&d.year()) {
        return Err(DATE);
    }
    Ok(d.date_naive())
}
pub fn entry(p: &Value, default: &str, now: i64, z: Tz, old: Option<&Entry>) -> Res<Entry> {
    let mut e = old.cloned().unwrap_or_else(|| Entry {
        currency: default.into(),
        at_ms: now,
        kind: "expense".into(),
        ..Default::default()
    });
    let c = code(string(p, "currency")?.unwrap_or(&e.currency))?;
    if let Some(v) = p.get("amount") {
        e.amount_minor = minor(v, &c)?
    } else if c != e.currency {
        return Err(INPUT);
    }
    e.currency = c;
    for (k, f) in [
        ("category", &mut e.category),
        ("note", &mut e.note),
        ("kind", &mut e.kind),
    ] {
        if let Some(s) = string(p, k)? {
            *f = s.into()
        }
    }
    e.at_ms = num(p, "at_ms", e.at_ms)?;
    date(e.at_ms, z)?;
    if e.amount_minor == 0 || !matches!(e.kind.as_str(), "expense" | "income") {
        return Err("ERR_MONEY_ENTRY: supply a positive amount and expense or income");
    }
    Ok(e)
}
#[derive(Default, Serialize)]
struct Total {
    expense: i64,
    income: i64,
}
type Totals = BTreeMap<String, Total>;
fn sum(t: &mut Totals, e: &Entry) -> Res<()> {
    let v = t.entry(e.currency.clone()).or_default();
    let n = if e.kind == "expense" {
        &mut v.expense
    } else {
        &mut v.income
    };
    *n = n
        .checked_add(e.amount_minor)
        .ok_or("ERR_MONEY_OVERFLOW: select a shorter interval")?;
    Ok(())
}
impl Book {
    pub fn purge(&mut self, now: i64) -> bool {
        let before = self.rows.len();
        self.rows.retain(|e| {
            e.deleted
                .is_none_or(|t| t > now.saturating_sub(30 * 86400000))
        });
        before != self.rows.len()
    }
    pub fn push(&mut self, mut e: Entry) -> Res<Value> {
        self.next = self.next.checked_add(1).ok_or(DB)?;
        e.id = self.next;
        let v = json!(e);
        self.rows.push(e);
        Ok(v)
    }
    pub fn run(&mut self, a: &str, p: &Value, c: &str, z: Tz, now: i64) -> Res<Value> {
        let cat = string(p, "category")?;
        match a {
            "expense_add" => self.push(entry(p, c, now, z, None)?),
            "expense_update" | "expense_delete" | "expense_restore" => {
                let id = p["id"].as_u64().ok_or(INPUT)?;
                let Some(e) = self.rows.iter_mut().find(|e| e.id == id) else {
                    return Ok(json!({"found":false}));
                };
                match a {
                    "expense_update" if e.deleted.is_none() => *e = entry(p, c, now, z, Some(e))?,
                    "expense_delete" => {
                        e.deleted.get_or_insert(now);
                    }
                    "expense_restore" => e.deleted = None,
                    _ => return Err("ERR_MONEY_TRASH: restore before editing"),
                }
                Ok(json!({"found":true,"entry":e}))
            }
            "budget_set" => {
                let currency = code(string(p, "currency")?.ok_or(INPUT)?)?;
                let amount_minor = minor(&p["amount"], &currency)?;
                self.budgets
                    .retain(|b| b.category.as_deref() != cat || b.currency != currency);
                if amount_minor > 0 {
                    self.budgets.push(Budget {
                        category: cat.map(String::from),
                        currency,
                        amount_minor,
                    })
                }
                Ok(json!({"ok":true,"removed":amount_minor==0}))
            }
            "expense_import_csv" => csv::import(self, p, c, z),
            "expense_list" | "expense_export_csv" | "expense_summary" | "budget_status" => {
                let from = num(p, "from_ms", i64::MIN)?;
                let to = num(p, "to_ms", i64::MAX)?;
                if from >= to {
                    return Err(DATE);
                }
                let query = string(p, "query")?.unwrap_or("").to_lowercase();
                let period = string(p, "period")?.unwrap_or(
                    if matches!(a, "expense_summary" | "budget_status")
                        && p.get("from_ms").is_none()
                        && p.get("to_ms").is_none()
                    {
                        "month"
                    } else {
                        "all"
                    },
                );
                let today = date(now, z)?;
                let group = string(p, "group_by")?.unwrap_or("category");
                if !matches!(period, "day" | "month" | "week" | "year" | "all")
                    || !matches!(group, "category" | "day" | "month")
                {
                    return Err(INPUT);
                }
                let mut rows = vec![];
                for e in &self.rows {
                    if e.deleted.is_some()
                        || !(from..to).contains(&e.at_ms)
                        || (a != "budget_status" && cat.is_some_and(|s| s != e.category))
                        || !(e.note.to_lowercase().contains(&query)
                            || e.category.to_lowercase().contains(&query))
                    {
                        continue;
                    }
                    let d = date(e.at_ms, z)?;
                    if match period {
                        "day" => d == today,
                        "week" => d.iso_week() == today.iso_week(),
                        "month" => (d.year(), d.month()) == (today.year(), today.month()),
                        "year" => d.year() == today.year(),
                        _ => true,
                    } {
                        rows.push(e)
                    }
                }
                rows.sort_by_key(|e| std::cmp::Reverse((e.at_ms, e.id)));
                if a == "expense_list" {
                    let limit = num(p, "limit", 50)?;
                    let offset = num(p, "offset", 0)?;
                    if !(1..=500).contains(&limit) || offset < 0 {
                        return Err(INPUT);
                    }
                    return Ok(
                        json!({"total":rows.len(),"entries":rows.iter().skip(offset as usize).take(limit as usize).collect::<Vec<_>>() }),
                    );
                }
                if a == "expense_export_csv" {
                    return Ok(json!({"data":csv::export(rows)}));
                }
                if a == "budget_status" {
                    let currency = string(p, "currency")?.map(code).transpose()?;
                    let mut out = vec![];
                    for b in &self.budgets {
                        if cat.is_some() && b.category.as_deref() != cat
                            || currency.as_ref().is_some_and(|s| s != &b.currency)
                        {
                            continue;
                        }
                        let spent = rows
                            .iter()
                            .filter(|e| {
                                e.kind == "expense"
                                    && e.currency == b.currency
                                    && b.category.as_ref().is_none_or(|s| s == &e.category)
                            })
                            .try_fold(0i64, |n, e| n.checked_add(e.amount_minor))
                            .ok_or(INPUT)?;
                        out.push(json!({"budget":b,"spent_minor":spent,"remaining_minor":b.amount_minor-spent}))
                    }
                    return Ok(json!({"budgets":out}));
                }
                let mut totals = Totals::new();
                let mut groups = BTreeMap::new();
                for e in rows {
                    let d = date(e.at_ms, z)?;
                    let k = match group {
                        "day" => d.to_string(),
                        "month" => d.format("%Y-%m").to_string(),
                        _ => e.category.clone(),
                    };
                    sum(&mut totals, e)?;
                    sum(groups.entry(k).or_default(), e)?;
                }
                Ok(json!({"unit":"minor","totals":totals,"groups":groups}))
            }
            _ => Err(INPUT),
        }
    }
}
impl Money {
    pub async fn track(&self, a: &str, params: &[u8]) -> Res<Value> {
        let p: Value = serde_json::from_slice(params).map_err(|_| INPUT)?;
        if !p.is_object() {
            return Err(INPUT);
        }
        let z = self
            .zone
            .ok_or("ERR_MONEY_ZONE: set MONEY_PLUGIN_TIMEZONE to an IANA zone")?;
        let guard = self.ledger.lock().await;
        let r = self
            .kernel
            .call("db_get", json!({"key":"ledger"}), 5000)
            .await
            .map_err(|_| DB)?;
        let mut book: Book = match r["found"].as_bool() {
            Some(false) => Book::default(),
            Some(true) => serde_json::from_value(r["value"].clone()).map_err(|_| DB)?,
            None => return Err(DB),
        };
        let now = Utc::now().timestamp_millis();
        let purge = book.purge(now);
        let mut result = book.run(a, &p, &self.currency, z, now)?;
        if purge
            || matches!(
                a,
                "expense_add"
                    | "expense_update"
                    | "expense_delete"
                    | "expense_restore"
                    | "budget_set"
            )
            || a == "expense_import_csv" && p["dry_run"] == false
        {
            let saved = self
                .kernel
                .call("db_set", json!({"key":"ledger","value":book}), 5000)
                .await
                .map_err(|_| DB)?;
            if saved["ok"] != true {
                return Err(DB);
            }
        }
        drop(guard);
        if a == "expense_summary" {
            if let Some(to) = string(&p, "convert_to")? {
                let to = code(to)?;
                let mut cache = self.cache.lock().await;
                if let Ok(info) = cache
                    .answer("currency_rates", b"{}", &to, now / 1000, async |req| {
                        self.kernel.call("http_request", req, 6000).await
                    })
                    .await
                {
                    if let Some(v) = cache
                        .0
                        .get(&to)
                        .and_then(|t| approx(&result["totals"], &to, t, &info))
                    {
                        result["approximate"] = v
                    }
                }
            }
        }
        Ok(result)
    }
}
// One target-based table gives every currency the same rate date.
pub(super) fn approx(totals: &Value, to: &str, t: &Table, info: &Value) -> Option<Value> {
    let mut sums = [0u128; 2];
    for (c, v) in totals.as_object()? {
        let r = if c == to {
            Decimal {
                digits: 1,
                places: 0,
            }
        } else {
            Decimal::rate(t.rates.get(c)?)?
        };
        let divisor = r.digits * 10u128.pow(precision(c));
        for (i, k) in ["expense", "income"].iter().enumerate() {
            let scaled =
                u128::from(v[k].as_u64()?).checked_mul(10u128.pow(precision(to) + r.places))?;
            sums[i] = sums[i].checked_add(scaled.checked_add(divisor / 2)? / divisor)?;
        }
    }
    Some(
        json!({"currency":to,"expense_minor":sums[0].to_string(),"income_minor":sums[1].to_string(),"date":info["date"],"source":info["source"],"stale":info["stale"]}),
    )
}
