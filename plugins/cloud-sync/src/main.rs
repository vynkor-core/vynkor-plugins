//! `cloud-sync` plugin binary — remote snapshot transport for `sync` state.
//!
//! Served by `vynkor-plugin-runtime`; the engine and the timer reach
//! `sync`, `secrets` and `network` through its `Kernel` handle.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cloud_sync_plugin::config::Config;
use cloud_sync_plugin::engine::CloudSync;
use cloud_sync_plugin::kernel::Kernel;
use serde_json::{json, Value};
use vynkor_plugin_runtime::Registration;
use vynkor_sdk::proto::PluginManifest;
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "cloud-sync";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 3] = ["cloud_sync_push", "cloud_sync_pull", "cloud_sync_status"];

fn manifest() -> PluginManifest {
    PluginManifest {
        // Caller of network's gated http_request and secrets' secret_get.
        permissions: vec!["PERMISSION_NETWORK".into(), "PERMISSION_SECRETS".into()],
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
}

struct CloudSyncHandler(Arc<CloudSync>);

#[async_trait]
impl vynkor_plugin_runtime::Handler for CloudSyncHandler {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        handle_action(&self.0, action, params).await
    }
}

/// Boot pull (retried while `sync` may still be starting), then the
/// push-if-changed timer.
async fn background(engine: Arc<CloudSync>) {
    if engine.config().backend.is_err() {
        return;
    }
    if engine.config().pull_on_start {
        for attempt in 1..=5u64 {
            tokio::time::sleep(Duration::from_secs(3 * attempt)).await;
            match engine.pull().await {
                Ok(r) => {
                    println!("[{PLUGIN_ID}] boot pull: {r}");
                    break;
                }
                Err(e) => eprintln!("[{PLUGIN_ID}] boot pull attempt {attempt} failed: {e}"),
            }
        }
    }
    let every = engine.config().interval_s;
    if every == 0 {
        return;
    }
    let mut tick = tokio::time::interval(Duration::from_secs(every));
    tick.tick().await;
    loop {
        tick.tick().await;
        match engine.push(false).await {
            Ok(r) if r["pushed"] == true => println!("[{PLUGIN_ID}] pushed v{}", r["version"]),
            Ok(_) => {}
            Err(e) => eprintln!("[{PLUGIN_ID}] timed push failed: {e}"),
        }
    }
}

async fn handle_action(
    engine: &CloudSync,
    action: &str,
    params_json: &[u8],
) -> Result<Value, String> {
    let params: Value = if params_json.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(params_json)
            .map_err(|e| format!("ERR_CLOUD_SYNC_BAD_PARAMS: invalid JSON: {e}"))?
    };
    match action {
        "cloud_sync_push" => {
            let force = match &params["force"] {
                Value::Null => false,
                Value::Bool(b) => *b,
                _ => return Err("ERR_CLOUD_SYNC_BAD_PARAMS: force must be a boolean".into()),
            };
            engine.push(force).await
        }
        "cloud_sync_pull" => engine.pull().await,
        "cloud_sync_status" => Ok(engine.status()),
        other => Err(format!("unknown action: {other}")),
    }
}

async fn serve(client: VynkorClient, cfg: Config) -> Result<(), VynkorError> {
    if let Err(e) = &cfg.backend {
        eprintln!("[{PLUGIN_ID}] not configured: {e}");
    }
    let reg = Registration {
        plugin_id: PLUGIN_ID,
        version: PLUGIN_VERSION,
        manifest: manifest(),
    };
    let served = vynkor_plugin_runtime::serve(client, reg, |kernel| {
        println!("[{PLUGIN_ID}] registered with kernel");
        let engine = Arc::new(CloudSync::new(Arc::new(RpcKernel(kernel)), cfg));
        tokio::spawn(background(engine.clone()));
        Arc::new(CloudSyncHandler(engine))
    })
    .await?;
    println!("[{PLUGIN_ID}] shutting down");
    served.exit()
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let (cfg, warnings) = Config::from_env();
    for w in warnings {
        eprintln!("[{PLUGIN_ID}] config: {w}");
    }
    let client = VynkorClient::connect_from_env().await?;
    serve(client, cfg).await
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

    /// Registration, then a push that round-trips through the kernel:
    /// sync_get_snapshot, secret_get (key + creds), http_request PUT.
    #[tokio::test]
    async fn e2e_push_goes_through_the_kernel() {
        let cfg = Config {
            backend: Ok(cloud_sync_plugin::config::Backend::WebDav {
                url: "https://dav.x/s.bin".into(),
                username: None,
            }),
            interval_s: 0,
            pull_on_start: false,
            allow_plaintext: false,
        };
        let (plugin, mut kernel) = testing::pair();
        tokio::spawn(serve(plugin, cfg));
        assert_eq!(kernel.accept_registration().await.plugin_id, PLUGIN_ID);
        let mut put_seen = false;
        let r = kernel
            .call("cloud_sync_push", json!({"force": true}), |req| {
                let p: Value = serde_json::from_slice(&req.params_json).unwrap();
                Some(Ok(match req.action.as_str() {
                    "sync_get_snapshot" => json!({"version": 5, "state": {"k": 1}}),
                    "secret_get" if p["name"] == "CLOUD_SYNC_PLUGIN_ENCRYPTION_KEY" => {
                        json!({"found": true, "value": "cd".repeat(32)})
                    }
                    "secret_get" => json!({"found": false}),
                    "http_request" => {
                        assert_eq!(p["method"], "PUT");
                        assert_eq!(p["headers"]["If-None-Match"], "*");
                        put_seen = true;
                        json!({"status": 201, "body": "", "headers": {"etag": "\"first\""}})
                    }
                    other => panic!("unexpected {other}"),
                }))
            })
            .await
            .unwrap();
        assert!(put_seen);
        assert_eq!(r["version"], 5);
        assert_eq!(r["encrypted"], true);
    }
}
