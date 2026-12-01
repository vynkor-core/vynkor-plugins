//! `automations` plugin library: rule types and storage ([`store`]),
//! request parsing ([`request`]), payload templating ([`template`]),
//! event-type patterns ([`pattern`]) and the rules engine ([`engine`]).
//!
//! The engine reaches the kernel through [`Kernel`], so tests run it
//! against an in-memory `database` without a socket.

use async_trait::async_trait;
use serde_json::Value;

pub mod engine;
pub mod pattern;
pub mod request;
pub mod store;
pub mod template;

#[async_trait]
pub trait Kernel: Send + Sync {
    /// Calls another plugin's action (`database`, rule targets).
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String>;
    /// Publishes `plugin.automations.<kind>`; best-effort.
    fn publish(&self, kind: &str, payload: &Value);
}
