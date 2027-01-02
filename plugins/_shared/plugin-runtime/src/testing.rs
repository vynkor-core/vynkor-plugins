//! A scripted kernel for plugin tests: the other end of a socket pair.
//!
//! ```ignore
//! let (plugin, mut peer) = testing::pair();
//! tokio::spawn(my_plugin::serve(plugin));
//! peer.accept_registration().await;
//! let r = peer.call("my_action", json!({}), |req| {
//!     // answer the plugin's own calls to other plugins
//!     (req.action == "vec_query").then(|| Ok(json!({"results": []})))
//! }).await;
//! ```

use std::time::Duration;

use serde_json::Value;
use tokio::net::UnixStream;
use vynkor_sdk::proto::{
    envelope, ActionRequest, CommandStatus, Envelope, KernelCommandAck, Ping, PluginRegister,
    PluginRegisterAck, PluginShutdown,
};
use vynkor_sdk::VynkorClient;

use crate::response;

const STEP: Duration = Duration::from_secs(10);

/// Kernel side of a connected pair.
pub struct Peer {
    client: VynkorClient,
    plugin_id: String,
    other: Vec<Envelope>,
}

/// A plugin-side client and the [`Peer`] it talks to.
pub fn pair() -> (VynkorClient, Peer) {
    let (a, b) = UnixStream::pair().expect("socket pair");
    let peer = Peer {
        client: VynkorClient::from_stream(b, None),
        plugin_id: String::new(),
        other: Vec::new(),
    };
    (VynkorClient::from_stream(a, None), peer)
}

impl Peer {
    /// Next envelope from the plugin; panics after 10 s.
    pub async fn next(&mut self) -> Envelope {
        tokio::time::timeout(STEP, self.client.recv())
            .await
            .expect("plugin sent nothing for 10 s")
            .expect("plugin connection closed")
    }

    pub async fn send(&mut self, env: Envelope) {
        let target = self.plugin_id.clone();
        self.client
            .send(&target, env)
            .await
            .expect("send to plugin");
    }

    /// Waits for `PluginRegister` and accepts it.
    pub async fn accept_registration(&mut self) -> PluginRegister {
        loop {
            if let Some(envelope::Payload::PluginRegister(r)) = self.next().await.payload {
                self.plugin_id = r.plugin_id.clone();
                self.send(Envelope {
                    payload: Some(envelope::Payload::PluginRegisterAck(PluginRegisterAck {
                        accepted: true,
                        ..Default::default()
                    })),
                    ..Default::default()
                })
                .await;
                return r;
            }
        }
    }

    /// Sends an `ActionRequest` without waiting for the reply.
    pub async fn request(&mut self, action_id: &str, action: &str, params: Value) {
        self.send(Envelope {
            payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                action_id: action_id.into(),
                action: action.into(),
                params_json: params.to_string().into_bytes(),
                ..Default::default()
            })),
            ..Default::default()
        })
        .await;
    }

    /// Calls one of the plugin's actions and returns its result. Requests
    /// the plugin makes meanwhile go to `answer`; returning `None` leaves
    /// one unanswered. Anything else is kept for [`Peer::take_other`].
    pub async fn call(
        &mut self,
        action: &str,
        params: Value,
        mut answer: impl FnMut(&ActionRequest) -> Option<Result<Value, String>>,
    ) -> Result<Value, String> {
        let id = format!("test-{action}-{}", self.other.len());
        self.request(&id, action, params).await;
        loop {
            let env = self.next().await;
            match &env.payload {
                Some(envelope::Payload::ActionResponse(r)) if r.action_id == id => {
                    return crate::reply_result(action, r).map_err(|e| {
                        // reply_result prefixes "<action> failed: "; tests
                        // compare against the handler's own text.
                        e.strip_prefix(&format!("{action} failed: "))
                            .map(str::to_string)
                            .unwrap_or(e)
                    });
                }
                Some(envelope::Payload::ActionRequest(req)) => {
                    if let Some(r) = answer(req) {
                        let id = req.action_id.clone();
                        self.send(response(id, r)).await;
                    }
                }
                // no plugins but the one under test
                Some(envelope::Payload::KernelCommand(c)) if c.command == "list_plugins" => {
                    let id = c.command_id.clone();
                    self.answer_command(id, Value::Array(vec![])).await;
                }
                _ => self.other.push(env),
            }
        }
    }

    /// The kernel's answer to one of its commands.
    pub async fn answer_command(&mut self, command_id: String, data: Value) {
        self.send(Envelope {
            payload: Some(envelope::Payload::KernelCommandAck(KernelCommandAck {
                command_id,
                status: CommandStatus::CommandOk as i32,
                error: String::new(),
                data_json: data.to_string().into_bytes(),
            })),
            ..Default::default()
        })
        .await;
    }

    /// Envelopes [`Peer::call`] saw but did not consume (events published,
    /// subscriptions, acks…).
    pub fn take_other(&mut self) -> Vec<Envelope> {
        std::mem::take(&mut self.other)
    }

    /// Pings the plugin; `Some` once it answers.
    pub async fn ping(&mut self) -> Option<Duration> {
        let start = std::time::Instant::now();
        self.send(Envelope {
            payload: Some(envelope::Payload::Ping(Ping { timestamp: 1 })),
            ..Default::default()
        })
        .await;
        loop {
            let env = self.next().await;
            match env.payload {
                Some(envelope::Payload::Pong(p)) if p.original_timestamp == 1 => {
                    return Some(start.elapsed())
                }
                _ => self.other.push(env),
            }
        }
    }

    pub async fn shutdown(&mut self) {
        self.send(Envelope {
            payload: Some(envelope::Payload::PluginShutdown(PluginShutdown::default())),
            ..Default::default()
        })
        .await;
    }
}
