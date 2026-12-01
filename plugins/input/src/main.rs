//! `input` plugin binary — synthetic keyboard/pointer input.

use std::sync::Arc;
use std::time::Duration;

use input_plugin::backend::{detect_session, RealRunner, Session};
use input_plugin::handler::{self, ACTIONS};
use vynkor_sdk::concurrent::{response_envelope, serve_concurrent};
use vynkor_sdk::proto::{ActionRequest, Envelope, PluginManifest};
use vynkor_sdk::{ConcurrentHandler, VynkorClient, VynkorError};

const PLUGIN_ID: &str = "input";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

fn manifest() -> PluginManifest {
    PluginManifest {
        permissions: vec!["PERMISSION_INPUT".to_string()],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct App {
    runner: RealRunner,
    session: Option<Session>,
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
        let r = handler::handle(&self.runner, self.session, &req.action, &req.params_json).await;
        vec![response_envelope(
            req.action_id,
            r.map(|v| v.to_string().into_bytes()),
        )]
    }
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let env = |k: &str| std::env::var(k).ok();
    let session = detect_session(env("WAYLAND_DISPLAY").as_deref(), env("DISPLAY").as_deref());
    let app = Arc::new(App {
        runner: RealRunner {
            timeout: Duration::from_secs(30),
        },
        session,
    });
    let client = VynkorClient::connect_from_env().await?;
    let jwt = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    serve_concurrent(client, &jwt, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn shipped_manifest_matches_and_every_injection_is_gated() {
        let shipped: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let acts = shipped["actions"].as_array().unwrap();
        let names: Vec<&str> = acts.iter().map(|a| a["name"].as_str().unwrap()).collect();
        assert_eq!(names, ACTIONS.to_vec());
        assert_eq!(shipped["version"], PLUGIN_VERSION);
        assert_eq!(
            shipped["permissions"],
            serde_json::json!(["PERMISSION_INPUT"])
        );
        for a in acts {
            let gated = a["requires_confirmation"].as_bool().unwrap_or(false);
            let name = a["name"].as_str().unwrap();
            // Typing, key presses and clicks act on whatever has focus.
            if matches!(name, "input_type" | "input_key" | "input_click") {
                assert!(gated, "{name} must require confirmation");
            }
        }
    }
}
