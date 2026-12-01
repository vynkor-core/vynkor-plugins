//! `wifi` plugin binary — Wi-Fi control through NetworkManager.

use std::sync::Arc;

use vynkor_sdk::concurrent::{response_envelope, serve_concurrent};
use vynkor_sdk::proto::{ActionRequest, Envelope, PluginManifest};
use vynkor_sdk::{ConcurrentHandler, VynkorClient, VynkorError};
use wifi_plugin::handler::{self, ACTIONS, CONNECT_WAIT};
use wifi_plugin::model::WifiError;
use wifi_plugin::nm::{DbusNm, Nm};

const PLUGIN_ID: &str = "wifi";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const INTERFACE_ENV: &str = "WIFI_PLUGIN_INTERFACE";

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: vec!["PERMISSION_WIFI".to_string()],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct App {
    nm: Result<Arc<dyn Nm>, WifiError>,
}

impl ConcurrentHandler for App {
    fn id(&self) -> &str {
        PLUGIN_ID
    }

    fn version(&self) -> &str {
        PLUGIN_VERSION
    }

    fn manifest(&self) -> PluginManifest {
        manifest()
    }

    async fn on_action(&self, req: ActionRequest) -> Vec<Envelope> {
        let r = match &self.nm {
            Ok(nm) => {
                handler::handle(nm.as_ref(), &req.action, &req.params_json, CONNECT_WAIT).await
            }
            Err(e) => Err(e.clone()),
        };
        vec![response_envelope(
            req.action_id,
            r.map(|v| v.to_string().into_bytes())
                .map_err(|e| e.to_string()),
        )]
    }
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let iface = std::env::var(INTERFACE_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty());
    let nm: Result<Arc<dyn Nm>, WifiError> = match DbusNm::connect(iface).await {
        Ok(nm) => Ok(Arc::new(nm)),
        Err(e) => {
            eprintln!("[{PLUGIN_ID}] NetworkManager unavailable: {e}");
            Err(e)
        }
    };
    let client = VynkorClient::connect_from_env().await?;
    let jwt = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    serve_concurrent(client, &jwt, Arc::new(App { nm })).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn shipped_manifest_matches() {
        let shipped: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let names: Vec<&str> = shipped["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ACTIONS.to_vec());
        assert_eq!(shipped["version"], PLUGIN_VERSION);
        assert_eq!(
            shipped["permissions"],
            serde_json::json!(["PERMISSION_WIFI"])
        );
        assert_eq!(manifest().permissions, vec!["PERMISSION_WIFI"]);
        // The env var the code reads must be documented.
        assert!(shipped["config_schema"]["properties"]
            .get(INTERFACE_ENV)
            .is_some());
    }
}
