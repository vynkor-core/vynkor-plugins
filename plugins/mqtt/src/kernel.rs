//! Calls to other plugins (`secret_get`) through the serve loop.
//!
//! The loop owns the `VynkorClient`; an [`Rpc`] handle queues an outbound
//! `ActionRequest` and waits for the matching `ActionResponse`, which the
//! loop routes back by `action_id`. Action handlers can therefore ask the
//! vault without blocking the loop (pings keep flowing).

use std::time::Duration;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

pub struct RpcCall {
    pub action: String,
    pub params: Value,
    pub timeout_ms: u32,
    pub reply: oneshot::Sender<Result<Value, String>>,
}

#[derive(Clone)]
pub struct Rpc {
    tx: mpsc::Sender<RpcCall>,
}

impl Rpc {
    pub fn new(tx: mpsc::Sender<RpcCall>) -> Self {
        Self { tx }
    }

    pub async fn call(
        &self,
        action: &str,
        params: Value,
        timeout_ms: u32,
    ) -> Result<Value, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(RpcCall {
                action: action.into(),
                params,
                timeout_ms,
                reply,
            })
            .await
            .map_err(|_| format!("{action}: plugin shutting down"))?;
        match tokio::time::timeout(Duration::from_millis(u64::from(timeout_ms) + 2_000), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(format!("{action}: plugin shutting down")),
            Err(_) => Err(format!("{action} timed out after {timeout_ms} ms")),
        }
    }
}
