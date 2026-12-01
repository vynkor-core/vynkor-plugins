//! `bluetooth` plugin binary — BlueZ device control.

use std::sync::Arc;
use std::time::Duration;

use bluetooth_plugin::bluez::{Bt, DbusBt};
use bluetooth_plugin::handler::{self, ACTIONS};
use bluetooth_plugin::model::BtError;
use vynkor_sdk::concurrent::{response_envelope, serve_concurrent};
use vynkor_sdk::proto::{ActionRequest, Envelope, PluginManifest};
use vynkor_sdk::{ConcurrentHandler, VynkorClient, VynkorError};

const PLUGIN_ID: &str = "bluetooth";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ADAPTER_ENV: &str = "BLUETOOTH_PLUGIN_ADAPTER";
/// BlueZ updates Connected/Paired asynchronously after the call returns.
const SETTLE: Duration = Duration::from_millis(800);

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: vec!["PERMISSION_BLUETOOTH".to_string()],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct App {
    bt: Result<Arc<dyn Bt>, BtError>,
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
        let r = match &self.bt {
            Ok(bt) => handler::handle(bt.as_ref(), &req.action, &req.params_json, SETTLE).await,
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
    let adapter = std::env::var(ADAPTER_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty());
    let bt: Result<Arc<dyn Bt>, BtError> = match DbusBt::connect(adapter).await {
        Ok(b) => Ok(Arc::new(b)),
        Err(e) => {
            eprintln!("[{PLUGIN_ID}] BlueZ unavailable: {e}");
            Err(e)
        }
    };
    let client = VynkorClient::connect_from_env().await?;
    let jwt = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    serve_concurrent(client, &jwt, Arc::new(App { bt })).await?;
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
            serde_json::json!(["PERMISSION_BLUETOOTH"])
        );
        assert!(shipped["config_schema"]["properties"]
            .get(ADAPTER_ENV)
            .is_some());
    }
}
