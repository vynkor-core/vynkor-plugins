mod rates;
#[cfg(test)]
use rates::decode;
use rates::{Cache, Table};
mod csv;
mod ledger;
mod money;
#[cfg(test)]
mod tests;
mod units;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use money::Decimal;
use serde::Deserialize;
use serde_json::{json, value::RawValue, Value};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::Mutex;
use vynkor_plugin_runtime::{Handler, Kernel, Registration};
use vynkor_sdk::{proto::PluginManifest, VynkorClient, VynkorError};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 14] = [
    "currency_convert",
    "currency_rates",
    "unit_convert",
    "money_status",
    "expense_add",
    "expense_list",
    "expense_update",
    "expense_delete",
    "expense_restore",
    "expense_summary",
    "budget_set",
    "budget_status",
    "expense_import_csv",
    "expense_export_csv",
];
const WEEK: i64 = 7 * 86400;
const SOURCE: &str = "https://open.er-api.com/v6/latest/";
const BAD_CODE: &str = "ERR_MONEY_CODE: use a three-letter ISO 4217 currency code";
const UNAVAILABLE:&str="ERR_MONEY_FETCH: no recent reference rates available, check network or base currency and retry";
const INPUT: &str = "ERR_MONEY_INPUT: check required fields and types for this action";

fn code(s: &str) -> Result<String, &'static str> {
    let c = s.to_ascii_uppercase();
    if money::digits(&c).is_some() {
        Ok(c)
    } else {
        Err(BAD_CODE)
    }
}

struct Money {
    ledger: Mutex<()>,
    currency: String,
    zone: Option<chrono_tz::Tz>,
    kernel: Kernel,
    base: String,
    cache: Mutex<Cache>,
}
#[async_trait]
impl Handler for Money {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        match action {
            "money_status" => {
                let ok =
                    code(&self.base).is_ok() && code(&self.currency).is_ok() && self.zone.is_some();
                Ok(
                    json!({"ok":ok,"version":VERSION,"checks":[{"name":"base","ok":ok,"detail":if ok{""}else{"Check ISO currency codes and IANA timezone"}}]}),
                )
            }
            "unit_convert" => units::convert(params).map_err(String::from),
            "currency_rates" | "currency_convert" => self
                .cache
                .lock()
                .await
                .answer(
                    action,
                    params,
                    &self.base,
                    Utc::now().timestamp(),
                    async |req| self.kernel.call("http_request", req, 6000).await,
                )
                .await
                .map_err(String::from),
            _ => self.track(action, params).await.map_err(String::from),
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let client = VynkorClient::connect_from_env().await?;
    let reg = Registration {
        plugin_id: "money",
        version: VERSION,
        manifest: PluginManifest {
            permissions: vec!["PERMISSION_STORAGE".into(), "PERMISSION_NETWORK".into()],
            actions: ACTIONS.map(String::from).to_vec(),
            action_specs: vynkor_plugin_manifest::action_specs(),
            ..Default::default()
        },
    };
    vynkor_plugin_runtime::serve(client, reg, |kernel| {
        let currency = std::env::var("MONEY_PLUGIN_CURRENCY").unwrap_or_else(|_| "USD".into());
        Arc::new(Money {
            kernel,
            ledger: Mutex::default(),
            zone: std::env::var("MONEY_PLUGIN_TIMEZONE")
                .or_else(|_| iana_time_zone::get_timezone())
                .ok()
                .and_then(|s| s.parse().ok()),
            base: std::env::var("MONEY_PLUGIN_RATES_BASE").unwrap_or_else(|_| currency.clone()),
            currency,
            cache: Mutex::default(),
        })
    })
    .await?
    .exit()
}
