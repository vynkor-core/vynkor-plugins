//! `a11y` plugin binary — application UIs through the AT-SPI bus.

use std::sync::Arc;

use a11y_plugin::bus::Bus;
#[cfg(not(target_os = "macos"))]
use a11y_plugin::bus::DbusBus;
use a11y_plugin::handler::{self, ACTIONS, WALK_DEADLINE};
use a11y_plugin::model::A11yError;
use tokio::sync::OnceCell;
use vynkor_sdk::concurrent::{response_envelope, serve_concurrent};
use vynkor_sdk::proto::{ActionRequest, Envelope, PluginManifest};
use vynkor_sdk::{ConcurrentHandler, VynkorClient, VynkorError};

const PLUGIN_ID: &str = "a11y";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: vec!["PERMISSION_SYSTEM".to_string()],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

/// The bus is connected on first use (and retried after a failure), so a
/// plugin started before the session's accessibility bus still works.
struct App {
    bus: OnceCell<Arc<dyn Bus>>,
}

impl App {
    async fn bus(&self) -> Result<Arc<dyn Bus>, A11yError> {
        self.bus.get_or_try_init(connect).await.cloned()
    }
}

#[cfg(not(target_os = "macos"))]
async fn connect() -> Result<Arc<dyn Bus>, A11yError> {
    Ok(Arc::new(DbusBus::connect().await?))
}

#[cfg(target_os = "macos")]
async fn connect() -> Result<Arc<dyn Bus>, A11yError> {
    Ok(Arc::new(a11y_plugin::macos::MacBus::new()))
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
        let r = match self.bus().await {
            Ok(bus) => {
                handler::handle(bus.as_ref(), &req.action, &req.params_json, WALK_DEADLINE).await
            }
            Err(e) => Err(e),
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
    let client = VynkorClient::connect_from_env().await?;
    let jwt = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    serve_concurrent(
        client,
        &jwt,
        Arc::new(App {
            bus: OnceCell::new(),
        }),
    )
    .await?;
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
        assert_eq!(shipped["plugin_id"], PLUGIN_ID);
        assert_eq!(
            shipped["permissions"],
            serde_json::json!(["PERMISSION_SYSTEM"])
        );
    }
}
