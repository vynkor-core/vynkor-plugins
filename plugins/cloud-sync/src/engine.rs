//! Push / pull / status. One operation at a time (a timer push and a
//! manual pull never interleave against the same remote object).

use std::sync::Arc;

use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::blob::{self, Snapshot};
use crate::config::{
    Backend, Config, ALLOW_PLAINTEXT_ENV, ENCRYPTION_KEY_HANDLE, PASSWORD_HANDLE,
    S3_ACCESS_KEY_HANDLE, S3_SECRET_KEY_HANDLE,
};
use crate::kernel::Kernel;
use crate::remote::{self, Creds};

const SYNC_TIMEOUT_MS: u32 = 15_000;

#[derive(Debug, Default, Clone)]
struct Status {
    last_push_ms: Option<u64>,
    last_push_version: Option<i64>,
    last_pull_ms: Option<u64>,
    last_pull_added: Option<u64>,
    remote_version: Option<i64>,
    last_error: Option<String>,
}

pub struct CloudSync {
    kernel: Arc<dyn Kernel>,
    cfg: Config,
    op: Mutex<()>,
    status: std::sync::Mutex<Status>,
    clock: fn() -> u64,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl CloudSync {
    pub fn new(kernel: Arc<dyn Kernel>, cfg: Config) -> Self {
        Self::with_clock(kernel, cfg, now_ms)
    }

    pub fn with_clock(kernel: Arc<dyn Kernel>, cfg: Config, clock: fn() -> u64) -> Self {
        Self {
            kernel,
            cfg,
            op: Mutex::new(()),
            status: std::sync::Mutex::new(Status::default()),
            clock,
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    fn backend(&self) -> Result<&Backend, String> {
        self.cfg
            .backend
            .as_ref()
            .map_err(|e| format!("ERR_CLOUD_SYNC_NOT_CONFIGURED: {e}"))
    }

    /// Vault first (`secret_get`), then the env var of the same name.
    async fn secret(&self, handle: &str) -> Option<String> {
        if let Ok(v) = self
            .kernel
            .call("secret_get", json!({"name": handle}), 10_000)
            .await
        {
            if v["found"].as_bool() == Some(true) {
                if let Some(s) = v["value"].as_str().filter(|s| !s.is_empty()) {
                    return Some(s.to_string());
                }
            }
        }
        std::env::var(handle).ok().filter(|s| !s.trim().is_empty())
    }

    async fn creds(&self) -> Creds {
        Creds {
            password: self.secret(PASSWORD_HANDLE).await,
            access_key_id: self.secret(S3_ACCESS_KEY_HANDLE).await,
            secret_access_key: self.secret(S3_SECRET_KEY_HANDLE).await,
        }
    }

    /// Encryption is on unless the operator opted out explicitly.
    async fn key(&self) -> Result<Option<[u8; 32]>, String> {
        match self.secret(ENCRYPTION_KEY_HANDLE).await {
            Some(raw) => blob::parse_key(&raw)
                .map(Some)
                .map_err(|e| format!("ERR_CLOUD_SYNC_KEY: {e}")),
            None if self.cfg.allow_plaintext => Ok(None),
            None => Err(format!(
                "ERR_CLOUD_SYNC_KEY: no {ENCRYPTION_KEY_HANDLE} in the vault or env; refusing to \
                 upload plaintext state (set {ALLOW_PLAINTEXT_ENV}=1 to allow it)"
            )),
        }
    }

    async fn http(
        &self,
        backend: &Backend,
        method: &str,
        body: Option<&[u8]>,
    ) -> Result<(u64, Vec<u8>), String> {
        let req = remote::request(
            backend,
            method,
            body,
            &self.creds().await,
            (self.clock)() / 1000,
        )
        .map_err(|e| format!("ERR_CLOUD_SYNC_NOT_CONFIGURED: {e}"))?;
        let resp = self
            .kernel
            .call("http_request", req, remote::TIMEOUT_MS + 5_000)
            .await
            .map_err(|e| format!("ERR_CLOUD_SYNC_REMOTE: {e}"))?;
        let status = resp["status"].as_u64().unwrap_or(0);
        let text = resp["body"].as_str().unwrap_or_default();
        let bytes = if resp["body_encoding"].as_str() == Some("base64") {
            base64::engine::general_purpose::STANDARD
                .decode(text)
                .map_err(|e| format!("ERR_CLOUD_SYNC_REMOTE: bad base64 body: {e}"))?
        } else {
            text.as_bytes().to_vec()
        };
        Ok((status, bytes))
    }

    fn record_error<T>(&self, r: Result<T, String>) -> Result<T, String> {
        if let Err(e) = &r {
            self.status.lock().unwrap().last_error = Some(e.clone());
        }
        r
    }

    async fn snapshot(&self) -> Result<(i64, serde_json::Map<String, Value>), String> {
        let snap = self
            .kernel
            .call("sync_get_snapshot", json!({}), SYNC_TIMEOUT_MS)
            .await
            .map_err(|e| format!("ERR_CLOUD_SYNC_LOCAL: {e}"))?;
        Ok((
            snap["version"].as_i64().unwrap_or(0),
            snap["state"].as_object().cloned().unwrap_or_default(),
        ))
    }

    /// Upload the current snapshot. Without `force`, skips when the local
    /// version equals the last pushed one.
    pub async fn push(&self, force: bool) -> Result<Value, String> {
        let _guard = self.op.lock().await;
        let r = self.push_inner(force).await;
        self.record_error(r)
    }

    async fn push_inner(&self, force: bool) -> Result<Value, String> {
        let backend = self.backend()?.clone();
        let (version, state) = self.snapshot().await?;
        if !force && self.status.lock().unwrap().last_push_version == Some(version) {
            return Ok(json!({"pushed": false, "skipped": "unchanged", "version": version}));
        }
        let key = self.key().await?;
        let keys = state.len();
        let pushed_at_ms = (self.clock)();
        let raw = blob::seal(
            &Snapshot {
                host_version: version,
                pushed_at_ms,
                state,
            },
            key.as_ref(),
        )?;
        let (status, body) = self.http(&backend, "PUT", Some(&raw)).await?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "ERR_CLOUD_SYNC_REMOTE: upload failed, {}",
                remote::status_error(&backend, status, &String::from_utf8_lossy(&body))
            ));
        }
        let mut st = self.status.lock().unwrap();
        st.last_push_ms = Some(pushed_at_ms);
        st.last_push_version = Some(version);
        st.remote_version = Some(version);
        st.last_error = None;
        Ok(json!({
            "pushed": true,
            "version": version,
            "keys": keys,
            "bytes": raw.len(),
            "encrypted": key.is_some(),
        }))
    }

    /// Download the remote snapshot and add every key the host lacks.
    /// Existing host keys are never overwritten (conflict: host wins).
    pub async fn pull(&self) -> Result<Value, String> {
        let _guard = self.op.lock().await;
        let r = self.pull_inner().await;
        self.record_error(r)
    }

    async fn pull_inner(&self) -> Result<Value, String> {
        let backend = self.backend()?.clone();
        let (status, body) = self.http(&backend, "GET", None).await?;
        if status == 404 {
            return Ok(json!({"pulled": false, "reason": "no remote snapshot yet", "added": 0}));
        }
        if !(200..300).contains(&status) {
            return Err(format!(
                "ERR_CLOUD_SYNC_REMOTE: download failed, {}",
                remote::status_error(&backend, status, &String::from_utf8_lossy(&body))
            ));
        }
        let key = self.key().await?;
        let remote_snap =
            blob::open(&body, key.as_ref()).map_err(|e| format!("ERR_CLOUD_SYNC_BLOB: {e}"))?;
        let (_, local) = self.snapshot().await?;
        let mut added = Vec::new();
        for (k, v) in &remote_snap.state {
            if local.contains_key(k) {
                continue;
            }
            self.kernel
                .call("sync_set", json!({"key": k, "value": v}), SYNC_TIMEOUT_MS)
                .await
                .map_err(|e| format!("ERR_CLOUD_SYNC_LOCAL: sync_set {k}: {e}"))?;
            added.push(k.clone());
        }
        let kept = remote_snap.state.len() - added.len();
        let mut st = self.status.lock().unwrap();
        st.last_pull_ms = Some((self.clock)());
        st.last_pull_added = Some(added.len() as u64);
        st.remote_version = Some(remote_snap.host_version);
        st.last_error = None;
        Ok(json!({
            "pulled": true,
            "added": added.len(),
            "added_keys": added.iter().take(50).collect::<Vec<_>>(),
            "kept_local": kept,
            "remote_version": remote_snap.host_version,
            "remote_pushed_at_ms": remote_snap.pushed_at_ms,
        }))
    }

    pub fn status(&self) -> Value {
        let st = self.status.lock().unwrap().clone();
        let backend = match &self.cfg.backend {
            Ok(Backend::WebDav { .. }) => json!("webdav"),
            Ok(Backend::S3 { .. }) => json!("s3"),
            Err(_) => Value::Null,
        };
        json!({
            "configured": self.cfg.backend.is_ok(),
            "backend": backend,
            "config_error": self.cfg.backend.as_ref().err(),
            "interval_s": self.cfg.interval_s,
            "last_push_ms": st.last_push_ms,
            "last_push_version": st.last_push_version,
            "last_pull_ms": st.last_pull_ms,
            "last_pull_added": st.last_pull_added,
            "remote_version": st.remote_version,
            "last_error": st.last_error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::fake::FakeKernel;

    fn cfg(allow_plaintext: bool) -> Config {
        Config {
            backend: Ok(Backend::WebDav {
                url: "https://dav.x/vyn/state.bin".into(),
                username: Some("u".into()),
            }),
            interval_s: 0,
            pull_on_start: true,
            allow_plaintext,
        }
    }

    fn kernel_with(state: &[(&str, Value)], key: bool) -> Arc<FakeKernel> {
        let k = Arc::new(FakeKernel::default());
        for (n, v) in state {
            k.state.lock().unwrap().insert(n.to_string(), v.clone());
        }
        *k.version.lock().unwrap() = 3;
        if key {
            k.secrets
                .lock()
                .unwrap()
                .insert(ENCRYPTION_KEY_HANDLE.into(), "ab".repeat(32));
        }
        k
    }

    #[tokio::test]
    async fn push_encrypts_then_pull_restores_onto_an_empty_host() {
        let src = kernel_with(&[("theme", json!("dark")), ("vol", json!(40))], true);
        let up = CloudSync::with_clock(src.clone(), cfg(false), || 1_700_000_000_000);
        let r = up.push(false).await.unwrap();
        assert_eq!(r["pushed"], true);
        assert_eq!(r["encrypted"], true);
        let obj = src
            .objects
            .lock()
            .unwrap()
            .get("https://dav.x/vyn/state.bin")
            .cloned()
            .unwrap();
        assert!(!obj.windows(4).any(|w| w == b"dark"));
        assert_eq!(up.push(false).await.unwrap()["skipped"], "unchanged");

        // A fresh host sharing the same remote + key.
        let dst = kernel_with(&[("vol", json!(70))], true);
        dst.objects
            .lock()
            .unwrap()
            .insert("https://dav.x/vyn/state.bin".into(), obj);
        let down = CloudSync::new(dst.clone(), cfg(false));
        let r = down.pull().await.unwrap();
        assert_eq!(r["added"], 1);
        assert_eq!(r["kept_local"], 1);
        assert_eq!(dst.state.lock().unwrap()["theme"], "dark");
        assert_eq!(
            dst.state.lock().unwrap()["vol"],
            70,
            "host wins on conflict"
        );
        assert_eq!(down.status()["remote_version"], 3);
    }

    #[tokio::test]
    async fn refuses_plaintext_without_opt_in() {
        let k = kernel_with(&[("a", json!(1))], false);
        let e = CloudSync::new(k.clone(), cfg(false))
            .push(true)
            .await
            .unwrap_err();
        assert!(e.starts_with("ERR_CLOUD_SYNC_KEY"), "{e}");
        assert!(k.requests.lock().unwrap().is_empty(), "nothing uploaded");
        let r = CloudSync::new(k, cfg(true)).push(true).await.unwrap();
        assert_eq!(r["encrypted"], false);
    }

    #[tokio::test]
    async fn remote_errors_and_missing_snapshot() {
        let k = kernel_with(&[], true);
        let s = CloudSync::new(k.clone(), cfg(false));
        assert_eq!(s.pull().await.unwrap()["reason"], "no remote snapshot yet");
        *k.http_status.lock().unwrap() = Some(401);
        let e = s.push(true).await.unwrap_err();
        assert!(e.contains("credentials rejected"), "{e}");
        assert_eq!(s.status()["last_error"], e);
    }

    #[tokio::test]
    async fn vault_password_feeds_basic_auth() {
        let k = kernel_with(&[], true);
        k.secrets
            .lock()
            .unwrap()
            .insert(PASSWORD_HANDLE.into(), "pw".into());
        CloudSync::new(k.clone(), cfg(false))
            .push(true)
            .await
            .unwrap();
        let req = k.requests.lock().unwrap()[0].clone();
        assert_eq!(req["headers"]["Authorization"], "Basic dTpwdw==");
    }

    #[tokio::test]
    async fn unconfigured_backend_is_reported() {
        let k = kernel_with(&[], true);
        let mut c = cfg(false);
        c.backend = Err("CLOUD_SYNC_PLUGIN_BACKEND is not set".into());
        let s = CloudSync::new(k, c);
        assert!(s
            .push(true)
            .await
            .unwrap_err()
            .starts_with("ERR_CLOUD_SYNC_NOT_CONFIGURED"));
        assert_eq!(s.status()["configured"], false);
    }
}
