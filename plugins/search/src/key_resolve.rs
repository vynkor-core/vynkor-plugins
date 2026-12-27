//! Secrets-first provider API-key resolution. The `api_key_env` handle a
//! caller passes names the key in BOTH places: first the `secrets` plugin's
//! vault (via its `secret_get` action, gated by `PERMISSION_SECRETS`), then
//! the plugin's own process environment. Vault wins when both exist, and the
//! key is resolved per request (no cache) so vault rotation takes effect
//! immediately. The resolved key value never appears in any error or log line.

use vynkor_sdk::proto::ActionStatus;
use vynkor_sdk::VynkorClient;

/// `secrets`' `secret_get` response shape — see the secrets plugin.
#[derive(serde::Deserialize)]
struct SecretGetResponse {
    found: bool,
    #[serde(default)]
    value: String,
}

/// How long to wait for the `secrets` plugin to answer before falling back.
const SECRETS_TIMEOUT_MS: u32 = 3000;

/// Resolve the provider API key for `handle`: vault first, env var second.
/// Returns `Err` only when neither source has a non-empty value.
pub async fn resolve_api_key(client: &mut VynkorClient, handle: &str) -> Result<String, String> {
    let params = serde_json::json!({"name": handle});
    if let Ok(resp) = client
        .send_action(
            "secret_get",
            params.to_string().as_bytes(),
            SECRETS_TIMEOUT_MS,
        )
        .await
    {
        if resp.status == ActionStatus::ActionOk as i32 {
            if let Ok(secret) = serde_json::from_slice::<SecretGetResponse>(&resp.data_json) {
                if secret.found && !secret.value.is_empty() {
                    return Ok(secret.value);
                }
            }
        }
    }

    // Hop 2: the plugin's own environment (the pre-vault mechanism).
    if let Ok(value) = std::env::var(handle) {
        if !value.is_empty() {
            return Ok(value);
        }
    }

    Err(format!(
        "key '{handle}' is neither in the secrets vault nor set as an environment variable"
    ))
}
