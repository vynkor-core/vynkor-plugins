//! `window` plugin — list, focus, minimize/restore, maximize, fullscreen,
//! close and move open windows on Hyprland, sway and EWMH X11 window
//! managers. See README.md for the backend table.
//!
//! Runs on the SDK's concurrent loop: compositor round-trips are short,
//! but a slow `wmctrl`/`swaymsg` must never stall the keepalive Ping.

use std::sync::Arc;

use vynkor_sdk::concurrent::{response_envelope, serve_concurrent};
use vynkor_sdk::proto::{ActionRequest, Envelope, PluginManifest};
use vynkor_sdk::{ConcurrentHandler, VynkorClient, VynkorError};
use window_plugin::backend::{self, Backend};
use window_plugin::model::WindowError;
use window_plugin::{handler, request};

const PLUGIN_ID: &str = "window";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

fn manifest() -> PluginManifest {
    PluginManifest {
        // Window control shares the desktop-session scope with `system`
        // (root ROADMAP: no dedicated permission for window).
        permissions: vec!["PERMISSION_SYSTEM".to_string()],
        actions: request::ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct App {
    backend: Result<Arc<dyn Backend>, WindowError>,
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
        let result = match request::parse(&req.action, &req.params_json) {
            Ok(parsed) => {
                let slot = match &self.backend {
                    Ok(b) => Ok(b.as_ref()),
                    Err(e) => Err(e),
                };
                handler::handle(slot, parsed).await
            }
            Err(e) => Err(e),
        };
        let wire = result
            .map(|v| v.to_string().into_bytes())
            .map_err(|e| e.to_string());
        vec![response_envelope(req.action_id, wire)]
    }
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let backend = backend::from_env();
    match &backend {
        Ok(b) => println!("[{PLUGIN_ID}] backend: {}", b.name()),
        Err(e) => eprintln!("[{PLUGIN_ID}] no window backend ({e}); actions will report it"),
    }
    let app = Arc::new(App { backend });
    let client = VynkorClient::connect_from_env().await?;
    let jwt_token = std::env::var("VYN_JWT_TOKEN").unwrap_or_default();
    serve_concurrent(client, &jwt_token, app).await?;
    println!("[{PLUGIN_ID}] shutting down");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::time::Duration;
    use tokio::net::UnixStream;
    use vynkor_sdk::concurrent::run_concurrent_loop;
    use vynkor_sdk::proto::{envelope, ActionStatus, PluginShutdown};

    async fn call(
        kernel: &mut VynkorClient,
        id: &str,
        action: &str,
        params: Value,
    ) -> Result<Value, String> {
        let env = Envelope {
            payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                action_id: id.into(),
                action: action.into(),
                params_json: serde_json::to_vec(&params).unwrap(),
                timeout_ms: 0,
                streaming: false,
                caller_plugin_id: "tester".into(),
                target_plugin: String::new(),
            })),
            ..Default::default()
        };
        kernel.send(PLUGIN_ID, env).await.unwrap();
        loop {
            let env = tokio::time::timeout(Duration::from_secs(5), kernel.recv())
                .await
                .expect("timed out waiting for plugin reply")
                .unwrap();
            if let Some(envelope::Payload::ActionResponse(resp)) = env.payload {
                if resp.action_id == id {
                    return if resp.status == ActionStatus::ActionOk as i32 {
                        Ok(serde_json::from_slice(&resp.data_json).unwrap())
                    } else {
                        Err(resp.error)
                    };
                }
            }
        }
    }

    #[test]
    fn manifest_declares_every_action_and_the_system_permission() {
        let m = manifest();
        assert_eq!(m.permissions, vec!["PERMISSION_SYSTEM"]);
        assert_eq!(m.actions.len(), request::ACTIONS.len());
        let shipped: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let names: Vec<&str> = shipped["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            request::ACTIONS.to_vec(),
            "plugin.json and ACTIONS drifted"
        );
        assert_eq!(shipped["version"], PLUGIN_VERSION);
    }

    #[tokio::test]
    async fn e2e_without_a_backend_status_answers_and_actions_report_why() {
        let (plugin_side, kernel_side) = UnixStream::pair().unwrap();
        let plugin = VynkorClient::from_stream(plugin_side, None);
        let mut kernel = VynkorClient::from_stream(kernel_side, None);
        let app = Arc::new(App {
            backend: Err(WindowError::NoBackend("test session".into())),
        });
        let task = tokio::spawn(run_concurrent_loop(plugin, app));

        let status = call(&mut kernel, "1", "window_status", json!({}))
            .await
            .unwrap();
        assert_eq!(status["available"], false);
        let err = call(&mut kernel, "2", "window_list", json!({}))
            .await
            .unwrap_err();
        assert!(err.starts_with("ERR_WINDOW_NO_BACKEND"), "{err}");
        let err = call(&mut kernel, "3", "window_close", json!({}))
            .await
            .unwrap_err();
        assert!(
            err.starts_with("ERR_WINDOW_BAD_PARAMS"),
            "params checked first: {err}"
        );
        let err = call(&mut kernel, "4", "window_teleport", json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("unknown action"), "{err}");

        kernel
            .send(
                PLUGIN_ID,
                Envelope {
                    payload: Some(envelope::Payload::PluginShutdown(PluginShutdown {
                        reason: "done".into(),
                        grace_seconds: 0,
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("loop did not exit")
            .unwrap()
            .unwrap();
    }
}
