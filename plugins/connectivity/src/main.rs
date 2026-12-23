//! `connectivity` plugin binary — Wi-Fi through NetworkManager and
//! Bluetooth through BlueZ.

use std::sync::Arc;
use std::time::Duration;

use connectivity_plugin::bluetooth::bluez::Bt;
#[cfg(not(target_os = "macos"))]
use connectivity_plugin::bluetooth::bluez::DbusBt;
use connectivity_plugin::bluetooth::handler as bt_handler;
use connectivity_plugin::wifi::handler::{self as wifi_handler, CONNECT_WAIT};
#[cfg(not(target_os = "macos"))]
use connectivity_plugin::wifi::nm::DbusNm;
use connectivity_plugin::wifi::nm::Nm;
use connectivity_plugin::{actions, status};
use serde_json::Value;
use vynkor_sdk::concurrent::{response_envelope, serve_concurrent};
use vynkor_sdk::proto::{ActionRequest, Envelope, PluginManifest};
use vynkor_sdk::{ConcurrentHandler, VynkorClient, VynkorError};

const PLUGIN_ID: &str = "connectivity";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const WIFI_INTERFACE_ENV: &str = "CONNECTIVITY_PLUGIN_WIFI_INTERFACE";
#[cfg_attr(all(target_os = "macos", not(test)), allow(dead_code))]
const BT_ADAPTER_ENV: &str = "CONNECTIVITY_PLUGIN_BT_ADAPTER";
const PERMISSIONS: [&str; 2] = ["PERMISSION_WIFI", "PERMISSION_BLUETOOTH"];
/// BlueZ updates Connected/Paired asynchronously after the call returns.
const BT_SETTLE: Duration = Duration::from_millis(800);

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: PERMISSIONS.iter().map(|s| s.to_string()).collect(),
        actions: actions().iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct App {
    nm: Result<Arc<dyn Nm>, String>,
    bt: Result<Arc<dyn Bt>, String>,
}

impl App {
    async fn dispatch(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        if action == status::ACTION {
            let nm = self.nm.as_ref().map(|n| n.as_ref()).map_err(Clone::clone);
            let bt = self.bt.as_ref().map(|b| b.as_ref()).map_err(Clone::clone);
            return Ok(status::status(nm, bt).await);
        }
        if action.starts_with("wifi_") {
            let nm = self.nm.as_ref().map_err(Clone::clone)?;
            return wifi_handler::handle(nm.as_ref(), action, params, CONNECT_WAIT)
                .await
                .map_err(|e| e.to_string());
        }
        if action.starts_with("bt_") {
            let bt = self.bt.as_ref().map_err(Clone::clone)?;
            return bt_handler::handle(bt.as_ref(), action, params, BT_SETTLE)
                .await
                .map_err(|e| e.to_string());
        }
        Err(format!("ERR_CONNECTIVITY_UNKNOWN_ACTION: {action}"))
    }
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
        let r = self.dispatch(&req.action, &req.params_json).await;
        vec![response_envelope(
            req.action_id,
            r.map(|v| v.to_string().into_bytes()),
        )]
    }
}

fn env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.trim().is_empty())
}

type Backends = (Result<Arc<dyn Nm>, String>, Result<Arc<dyn Bt>, String>);

#[cfg(target_os = "macos")]
async fn backends() -> Backends {
    use connectivity_plugin::macos::{MacBluetooth, MacWifi};
    let nm: Result<Arc<dyn Nm>, String> = match MacWifi::connect(env_opt(WIFI_INTERFACE_ENV)) {
        Ok(nm) => Ok(Arc::new(nm)),
        Err(e) => {
            eprintln!("[{PLUGIN_ID}] no Wi-Fi, wifi_* disabled: {e}");
            Err(e.to_string())
        }
    };
    (nm, Ok(Arc::new(MacBluetooth)))
}

#[cfg(not(target_os = "macos"))]
async fn backends() -> Backends {
    let (nm, bt) = tokio::join!(
        DbusNm::connect(env_opt(WIFI_INTERFACE_ENV)),
        DbusBt::connect(env_opt(BT_ADAPTER_ENV)),
    );
    let nm: Result<Arc<dyn Nm>, String> = match nm {
        Ok(nm) => Ok(Arc::new(nm)),
        Err(e) => {
            eprintln!("[{PLUGIN_ID}] NetworkManager unavailable, wifi_* disabled: {e}");
            Err(e.to_string())
        }
    };
    let bt: Result<Arc<dyn Bt>, String> = match bt {
        Ok(b) => Ok(Arc::new(b)),
        Err(e) => {
            eprintln!("[{PLUGIN_ID}] BlueZ unavailable, bt_* disabled: {e}");
            Err(e.to_string())
        }
    };
    (nm, bt)
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let (nm, bt) = backends().await;
    let client = VynkorClient::connect_from_env().await?;
    let jwt = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    serve_concurrent(client, &jwt, Arc::new(App { nm, bt })).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_manifest_matches() {
        let shipped: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let names: Vec<&str> = shipped["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, actions());
        assert_eq!(shipped["version"], PLUGIN_VERSION);
        assert_eq!(shipped["permissions"], serde_json::json!(PERMISSIONS));
        assert_eq!(manifest().permissions, PERMISSIONS.to_vec());
        for env in [WIFI_INTERFACE_ENV, BT_ADAPTER_ENV] {
            assert!(
                shipped["config_schema"]["properties"].get(env).is_some(),
                "{env} undocumented"
            );
        }
    }

    #[tokio::test]
    async fn missing_backend_fails_only_its_own_actions() {
        let app = App {
            nm: Err("ERR_WIFI_NO_DEVICE: no NetworkManager".into()),
            bt: Err("ERR_BT_NO_ADAPTER: no BlueZ".into()),
        };
        let e = app.dispatch("wifi_scan", b"{}").await.unwrap_err();
        assert!(e.starts_with("ERR_WIFI_NO_DEVICE"), "{e}");
        let e = app.dispatch("bt_devices", b"{}").await.unwrap_err();
        assert!(e.starts_with("ERR_BT_NO_ADAPTER"), "{e}");
        let s = app.dispatch("connectivity_status", b"").await.unwrap();
        assert!(s["wifi"]["error"]
            .as_str()
            .unwrap()
            .contains("NetworkManager"));
        assert!(s["bluetooth"]["error"].as_str().unwrap().contains("BlueZ"));
        let e = app.dispatch("nope", b"{}").await.unwrap_err();
        assert!(e.starts_with("ERR_CONNECTIVITY_UNKNOWN_ACTION"), "{e}");
    }
}
