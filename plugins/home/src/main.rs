//! `home` plugin binary — home devices over Wi-Fi (ESPHome, Tasmota) and,
//! through the `mqtt` plugin, VDP firmware and Zigbee2MQTT.
//!
//! Served by `vynkor-plugin-runtime`; the engine reaches `mqtt` and
//! `secrets` through its `Kernel` handle and listens for
//! `plugin.mqtt.message` events (Zigbee state reports).

use std::sync::Arc;

use async_trait::async_trait;
use home_plugin::engine::Home;
use home_plugin::kernel::{Event, Kernel};
use home_plugin::registry;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use vynkor_plugin_runtime::Registration;
use vynkor_sdk::proto::PluginManifest;
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "home";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const MQTT_MESSAGE_EVENT: &str = "plugin.mqtt.message";
const ACTIONS: [&str; 5] = [
    "home_devices",
    "home_state",
    "home_set",
    "home_set_confirmed",
    "home_status",
];

fn manifest() -> PluginManifest {
    PluginManifest {
        // Home devices; NETWORK because the kernel gates the mqtt actions
        // VDP/Zigbee go through on it; secret_get for Tasmota passwords.
        permissions: vec![
            "PERMISSION_HOME".into(),
            "PERMISSION_NETWORK".into(),
            "PERMISSION_SECRETS".into(),
        ],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct RpcKernel(vynkor_plugin_runtime::Kernel);

#[async_trait]
impl Kernel for RpcKernel {
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String> {
        self.0.call(action, params, timeout_ms).await
    }

    fn events(&self) -> Option<broadcast::Receiver<Arc<Event>>> {
        Some(self.0.events())
    }
}

struct HomeHandler(Arc<Home>);

#[async_trait]
impl vynkor_plugin_runtime::Handler for HomeHandler {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        self.0.handle(action, &parse_params(params)?).await
    }
}

fn parse_params(raw: &[u8]) -> Result<Value, String> {
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(raw).map_err(|e| format!("ERR_HOME_BAD_PARAMS: invalid JSON: {e}"))
}

async fn serve(client: VynkorClient, path: Option<std::path::PathBuf>) -> Result<(), VynkorError> {
    let reg = Registration {
        plugin_id: PLUGIN_ID,
        version: PLUGIN_VERSION,
        manifest: manifest(),
    };
    let served = vynkor_plugin_runtime::serve(client, reg, |kernel| {
        println!("[{PLUGIN_ID}] registered with kernel");
        // Zigbee state reports arrive as mqtt message events.
        let k = kernel.clone();
        tokio::spawn(async move { k.subscribe(vec![MQTT_MESSAGE_EVENT.into()]).await });
        let engine = Arc::new(Home::new(Arc::new(RpcKernel(kernel)), path));
        println!("[{PLUGIN_ID}] {}", engine.status());
        Arc::new(HomeHandler(engine))
    })
    .await?;
    println!("[{PLUGIN_ID}] shutting down");
    served.exit()
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let path = registry::default_path(|k| std::env::var(k).ok());
    let client = VynkorClient::connect_from_env().await?;
    serve(client, path).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use vynkor_plugin_runtime::testing;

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
    }

    /// Registration, then a home_set on a VDP device that round-trips
    /// mqtt_device_command through the kernel.
    #[tokio::test]
    async fn e2e_set_goes_through_the_kernel() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("home-main-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("devices.json");
        std::fs::write(
            &file,
            r#"{"devices":[{"id":"desk","kind":"vdp","device_id":"esp1","pin":"led"}]}"#,
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (plugin, mut kernel) = testing::pair();
        tokio::spawn(serve(plugin, Some(file)));
        assert_eq!(kernel.accept_registration().await.plugin_id, PLUGIN_ID);
        let r = kernel
            .call(
                "home_set",
                json!({"device": "desk", "command": "on"}),
                |req| {
                    assert_eq!(req.action, "mqtt_device_command");
                    let p: Value = serde_json::from_slice(&req.params_json).unwrap();
                    assert_eq!(p["params"], json!({"name": "led", "value": 1}));
                    Some(Ok(json!({"success": true, "data": {"value": 1}})))
                },
            )
            .await;
        // home subscribed to mqtt message events on start.
        let subscribed = kernel.take_other().into_iter().any(|e| {
            matches!(&e.payload, Some(vynkor_sdk::proto::envelope::Payload::Subscribe(s))
                if s.event_types == vec![MQTT_MESSAGE_EVENT.to_string()])
        });
        std::fs::remove_dir_all(&dir).unwrap();
        let r = r.unwrap();
        assert!(subscribed, "no Subscribe for {MQTT_MESSAGE_EVENT}");
        assert_eq!(r["state"], "on");
        assert_eq!(r["device"], "desk");
    }
}
