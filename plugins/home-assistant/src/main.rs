mod api;
mod control;

use api::{Api, DATA};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};
use vynkor_plugin_runtime::{self as runtime, Handler, Kernel, Registration};
use vynkor_sdk::{proto::PluginManifest, VynkorClient, VynkorError};

const BAD: &str =
    "ERR_HOME_ASSISTANT_PARAMS: check target, action and settings against the action schema";
const VERSION: &str = env!("CARGO_PKG_VERSION");
// Serialize both keys and values with HA's JSON filter, including null areas.
const TEMPLATE: &str = r#"{
{% for s in states %}
  {{ s.entity_id | to_json }}: {{ area_name(s.entity_id) | to_json }}{% if not loop.last %},{% endif %}
{% endfor %}
}"#;

#[derive(Deserialize)]
struct State {
    entity_id: String,
    state: String,
    attributes: Value,
}
impl State {
    fn domain(&self) -> &str {
        self.entity_id.split('.').next().unwrap_or_default()
    }
    fn name(&self) -> &str {
        self.attributes["friendly_name"]
            .as_str()
            .unwrap_or(&self.entity_id)
    }
    fn describe(&self, areas: &Areas, states: &[State], extra: &HashSet<String>) -> Value {
        json!({
            "entity_id": self.entity_id,
            "name": self.name(),
            "area": areas.get(&self.entity_id),
            "domain": self.domain(),
            "state": self.state,
            "unit": self.attributes["unit_of_measurement"],
            "actions": control::actions(self.domain()),
            "sensitive": control::sensitive(self, states, extra),
            "supported_features": self.attributes["supported_features"],
            "supported_color_modes": self.attributes["supported_color_modes"],
            "hvac_modes": self.attributes["hvac_modes"]
        })
    }
}

fn valid_id(id: &str) -> bool {
    id.split_once('.').is_some_and(|(a, b)| {
        [a, b].iter().all(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        })
    })
}

type Areas = HashMap<String, Option<String>>;
struct Bridge {
    kernel: Kernel,
    base: Result<url::Url, String>,
    secret: String,
    extra: HashSet<String>,
    areas: Mutex<Option<(Instant, Arc<Areas>)>>,
    schema: Value,
}

impl Bridge {
    async fn areas(&self, api: &Api<'_>) -> Result<Arc<Areas>, String> {
        let mut cache = self.areas.lock().await;
        if let Some((at, map)) = &*cache {
            if at.elapsed() < Duration::from_secs(60) {
                return Ok(map.clone());
            }
        }
        let raw = api
            .request("template", Some(json!({"template":TEMPLATE})))
            .await?;
        let map = Arc::new(serde_json::from_value::<Areas>(raw).map_err(|_| DATA)?);
        *cache = Some((Instant::now(), map.clone()));
        Ok(map)
    }
}

fn select<'a>(
    states: &'a [State],
    areas: &Areas,
    p: &Value,
    scene: bool,
) -> Result<Vec<&'a State>, String> {
    let entity = p["entity"].as_str();
    let name = p["name"].as_str();
    let area = p["area"].as_str();
    let domain = p["domain"].as_str();
    if area.is_some() != domain.is_some() || [entity, name, area].iter().flatten().count() != 1 {
        return Err(BAD.into());
    }
    let wanted = name.or(entity).unwrap_or_default().to_lowercase();
    let exact = entity.is_some() && states.iter().any(|s| s.entity_id == wanted);
    let matches: Vec<_> = states
        .iter()
        .filter(|s| {
            if scene && !matches!(s.domain(), "scene" | "script") {
                return false;
            }
            if let (Some(a), Some(d)) = (area, domain) {
                return s.domain() == d
                    && areas
                        .get(&s.entity_id)
                        .and_then(Option::as_ref)
                        .is_some_and(|v| v.to_lowercase() == a.to_lowercase());
            }
            if exact {
                s.entity_id == wanted
            } else {
                s.name().to_lowercase() == wanted
            }
        })
        .collect();
    if matches.is_empty() {
        return Err(
            "ERR_HOME_ASSISTANT_NOT_FOUND: check ha_devices for an entity ID or area".into(),
        );
    }
    if area.is_none() && matches.len() > 1 {
        return Err(format!(
            "ERR_HOME_ASSISTANT_AMBIGUOUS: choose an entity ID from {}",
            matches
                .iter()
                .map(|s| s.entity_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(matches)
}

fn history_path(id: &str, hours: i64, now: chrono::DateTime<chrono::Utc>) -> String {
    let start = (now - chrono::Duration::hours(hours)).format("%Y-%m-%dT%H:%M:%SZ");
    format!("history/period/{start}?filter_entity_id={id}&no_attributes")
}

fn thin(rows: &[Value], max: usize) -> Vec<Value> {
    let count = max.min(rows.len());
    (0..count)
        .map(|i| {
            let index = if count == 1 {
                rows.len() - 1
            } else {
                i * (rows.len() - 1) / (count - 1)
            };
            let r = &rows[index];
            json!({
                "time": r["last_changed"].as_str().or(r["last_updated"].as_str()),
                "state": r["state"]
            })
        })
        .collect()
}

fn validate(schema: &Value, p: &Value) -> Result<(), String> {
    for k in schema["required"].as_array().into_iter().flatten() {
        if p.get(k.as_str().ok_or(BAD)?).is_none() {
            return Err(BAD.into());
        }
    }
    for (k, v) in p.as_object().ok_or(BAD)? {
        let prop = &schema["properties"][k];
        let valid = match prop["type"].as_str() {
            Some("string") => v
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() && s.len() <= 512),
            Some("integer") => v.as_u64().is_some_and(|n| {
                n >= prop["minimum"].as_u64().unwrap_or(0)
                    && n <= prop["maximum"].as_u64().unwrap_or(u64::MAX)
            }),
            Some("number") => v.is_number(),
            _ => false,
        };
        if !valid || prop["enum"].as_array().is_some_and(|a| !a.contains(v)) {
            return Err(BAD.into());
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl Handler for Bridge {
    async fn handle(&self, action: &str, raw: &[u8]) -> Result<Value, String> {
        let p = runtime::parse_params(raw).map_err(|_| BAD)?;
        let spec = self.schema["actions"]
            .as_array()
            .and_then(|a| a.iter().find(|s| s["name"] == action))
            .ok_or(BAD)?;
        validate(&spec["input"], &p)?;
        if action == "home_assistant_status" {
            let ok = self.base.is_ok() && !self.secret.trim().is_empty();
            let detail = if ok {
                ""
            } else {
                "Check HOME_ASSISTANT_PLUGIN_URL and vault name"
            };
            return Ok(json!({
                "ok": ok, "version": VERSION,
                "checks": [{"name": "configuration", "ok": ok, "detail": detail}]
            }));
        }
        let api = Api::new(
            &self.kernel,
            self.base.as_ref().map_err(Clone::clone)?,
            &self.secret,
        )
        .await?;
        if action == "ha_history" {
            let id = p["entity"].as_str().filter(|s| valid_id(s)).ok_or(BAD)?;
            let hours = p["hours"].as_i64().unwrap_or(24);
            let path = history_path(id, hours, chrono::Utc::now());
            let raw = api.request(&path, None).await?;
            let series = raw.as_array().ok_or(DATA)?;
            let rows = match series.first() {
                Some(v) => v.as_array().ok_or(DATA)?.as_slice(),
                None => &[],
            };
            let points = thin(rows, p["max_points"].as_u64().unwrap_or(100) as usize);
            return Ok(json!({"entity_id":id,"thinned":points.len()<rows.len(),"points":points}));
        }
        let mut states: Vec<State> =
            serde_json::from_value(api.request("states", None).await?).map_err(|_| DATA)?;
        // One odd entity must not take the whole home offline.
        states.retain(|s| valid_id(&s.entity_id));
        let areas = if action == "ha_devices" || p.get("area").is_some() {
            self.areas(&api).await?
        } else {
            Arc::new(Areas::new())
        };
        let describe = |s: &State| s.describe(&areas, &states, &self.extra);
        if matches!(action, "ha_devices" | "ha_scenes" | "ha_automations") {
            let query = p["query"].as_str().unwrap_or_default().to_lowercase();
            let list: Vec<_> = states
                .iter()
                .filter(|s| match action {
                    "ha_scenes" => matches!(s.domain(), "scene" | "script"),
                    "ha_automations" => s.domain() == "automation",
                    _ => {
                        !matches!(s.domain(), "scene" | "script" | "automation")
                            && p["domain"].as_str().is_none_or(|d| d == s.domain())
                            && p["area"].as_str().is_none_or(|a| {
                                areas
                                    .get(&s.entity_id)
                                    .and_then(Option::as_ref)
                                    .is_some_and(|v| a.to_lowercase() == v.to_lowercase())
                            })
                            && (s.entity_id.contains(&query)
                                || s.name().to_lowercase().contains(&query))
                    }
                })
                .take(p["limit"].as_u64().unwrap_or(100) as usize)
                .map(describe)
                .collect();
            return Ok(json!({(&action[3..]):list}));
        }
        let targets = select(&states, &areas, &p, action == "ha_scene_run")?;
        let first = targets.first().ok_or(BAD)?;
        if action == "ha_state" {
            let mut result = describe(first);
            result["attributes"] = first.attributes.clone();
            return Ok(result);
        }
        if action == "ha_control"
            && targets
                .iter()
                .any(|s| control::sensitive(s, &states, &self.extra))
        {
            return Err("ERR_HOME_ASSISTANT_CONFIRM: ask the user before using ha_control_confirmed for this target".into());
        }
        let (service, mut body) = if action == "ha_scene_run" {
            control::service(first.domain(), &json!({"action":"on"}))?
        } else {
            control::service(first.domain(), &p)?
        };
        let ids: Vec<_> = targets.iter().map(|s| &s.entity_id).collect();
        body["entity_id"] = if ids.len() == 1 {
            json!(first.entity_id)
        } else {
            json!(ids)
        };
        api.request(&format!("services/{service}"), Some(body))
            .await?;
        let read_error =
            "ERR_HOME_ASSISTANT_READBACK: command sent; check ha_state before retrying";
        let after: Vec<State> =
            serde_json::from_value(api.request("states", None).await.map_err(|_| read_error)?)
                .map_err(|_| read_error)?;
        let results = ids
            .iter()
            .map(|id| {
                after
                    .iter()
                    .find(|s| &s.entity_id == *id)
                    .map(|s| json!({"entity_id":id,"state":s.state,"attributes":s.attributes}))
                    .ok_or(read_error)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({"states":results}))
    }
}

async fn serve(
    client: VynkorClient,
    base: String,
    secret: String,
    extra: String,
) -> Result<(), VynkorError> {
    let schema: Value =
        serde_json::from_str(include_str!("../plugin.json")).expect("embedded manifest");
    let manifest = PluginManifest {
        permissions: [
            "PERMISSION_HOME",
            "PERMISSION_NETWORK",
            "PERMISSION_SECRETS",
        ]
        .map(String::from)
        .to_vec(),
        actions: schema["actions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["name"].as_str().map(String::from))
            .collect(),
        action_specs: vynkor_plugin_manifest::specs_from_manifest(&schema),
        ..Default::default()
    };
    runtime::serve(
        client,
        Registration {
            plugin_id: "home-assistant",
            version: VERSION,
            manifest,
        },
        |kernel| {
            Arc::new(Bridge {
                kernel,
                base: api::origin(&base),
                secret,
                extra: extra
                    .split(',')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect(),
                areas: Mutex::new(None),
                schema,
            })
        },
    )
    .await?
    .exit()
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    serve(
        VynkorClient::connect_from_env().await?,
        std::env::var("HOME_ASSISTANT_PLUGIN_URL").unwrap_or_default(),
        std::env::var("HOME_ASSISTANT_PLUGIN_TOKEN_SECRET")
            .unwrap_or_else(|_| "HOME_ASSISTANT_TOKEN".into()),
        std::env::var("HOME_ASSISTANT_PLUGIN_SENSITIVE").unwrap_or_default(),
    )
    .await
}

#[cfg(test)]
mod tests;
