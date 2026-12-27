use super::*;
#[derive(Deserialize)]
struct Report {
    result: String,
    base_code: Option<String>,
    pub(super) rates: BTreeMap<String, Box<RawValue>>,
    time_last_update_unix: i64,
    time_next_update_unix: i64,
}
pub(super) struct Table {
    date: String,
    updated: i64,
    expires: i64,
    pub(super) rates: BTreeMap<String, Box<RawValue>>,
}
pub(super) fn decode(response: Value, base: &str, now: i64) -> Option<Table> {
    if response["status"] != 200 {
        return None;
    }
    let mut report: Report = serde_json::from_str(response["body"].as_str()?).ok()?;
    let updated = report.time_last_update_unix;
    let next = report.time_next_update_unix;
    if report.result != "success"
        || report.base_code.is_some_and(|c| c != base)
        || !(now - WEEK..=now).contains(&updated)
        || next <= updated
        || next > updated + WEEK
    {
        return None;
    }
    report
        .rates
        .retain(|key, _| code(key).is_ok() && key.bytes().all(|b| b.is_ascii_uppercase()));
    if report.rates.is_empty()
        || report.rates.values().any(|r| {
            !r.get().starts_with(|c: char| c.is_ascii_digit()) || Decimal::rate(r).is_none()
        })
    {
        return None;
    }
    Some(Table {
        date: DateTime::from_timestamp(updated, 0)?
            .date_naive()
            .to_string(),
        updated,
        expires: next.max(now + 3600),
        rates: report.rates,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Convert {
    amount: Box<RawValue>,
    from: String,
    to: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    base: Option<String>,
    symbols: Option<Vec<String>>,
}

#[derive(Default)]
pub(super) struct Cache(pub(super) BTreeMap<String, Table>);
impl Cache {
    pub(super) async fn answer(
        &mut self,
        action: &str,
        params: &[u8],
        default: &str,
        now: i64,
        fetch: impl AsyncFnOnce(Value) -> Result<Value, String>,
    ) -> Result<Value, &'static str> {
        let (base, symbols, conversion) = if action == "currency_convert" {
            let c: Convert = serde_json::from_slice(params).map_err(|_| INPUT)?;
            (
                code(&c.from)?,
                vec![],
                Some((Decimal::amount(&c.amount)?, code(&c.to)?)),
            )
        } else {
            let q: Query = serde_json::from_slice(params).map_err(|_| INPUT)?;
            let list = q.symbols.unwrap_or_default();
            if list.len() > 30 {
                return Err("ERR_MONEY_SYMBOLS: request at most 30 currencies");
            }
            (
                code(q.base.as_deref().unwrap_or(default))?,
                list.iter()
                    .map(|s| code(s))
                    .collect::<Result<Vec<_>, _>>()?,
                None,
            )
        };
        let url = format!("{SOURCE}{base}");
        let mut stale = false;
        if !self
            .0
            .get(&base)
            .is_some_and(|t| now < t.expires && now <= t.updated + WEEK)
        {
            let request = json!({"method":"GET","url":url,"timeout_ms":5000});
            match fetch(request)
                .await
                .ok()
                .and_then(|r| decode(r, &base, now))
            {
                Some(table) => {
                    self.0.insert(base.clone(), table);
                }
                None => stale = true,
            }
        }
        let t = self
            .0
            .get(&base)
            .filter(|t| now <= t.updated + WEEK)
            .ok_or(UNAVAILABLE)?;
        let lookup = |s: &str| {
            t.rates
                .get(s)
                .ok_or("ERR_MONEY_SYMBOL: rate unavailable, try another currency")
        };
        let mut result = if let Some((amount, to)) = conversion {
            let raw = lookup(&to)?;
            let rate = Decimal::rate(raw).ok_or(UNAVAILABLE)?;
            json!({"from":base,"to":to,"rate":raw,"rate_decimal":raw.get(),"result":amount.convert(rate,&to)})
        } else {
            let mut selected = BTreeMap::new();
            for s in &symbols {
                selected.insert(s, lookup(s)?);
            }
            let rates = if symbols.is_empty() {
                json!(t.rates)
            } else {
                json!(selected)
            };
            json!({"base":base,"rates":rates})
        };
        result["date"] = json!(t.date);
        result["source"] = json!(url);
        result["stale"] = json!(stale);
        Ok(result)
    }
}
