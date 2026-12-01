//! Calls to other plugins (`secret_get`) through the serve loop.
//!
//! [`Rpc`] wraps the `vynkor-plugin-runtime` kernel handle, so action
//! handlers can ask the vault without blocking the loop (pings keep
//! flowing).

use serde_json::Value;

#[derive(Clone)]
pub struct Rpc(vynkor_plugin_runtime::Kernel);

impl Rpc {
    pub fn new(kernel: vynkor_plugin_runtime::Kernel) -> Self {
        Self(kernel)
    }

    pub async fn call(
        &self,
        action: &str,
        params: Value,
        timeout_ms: u32,
    ) -> Result<Value, String> {
        self.0.call(action, params, timeout_ms).await
    }
}
