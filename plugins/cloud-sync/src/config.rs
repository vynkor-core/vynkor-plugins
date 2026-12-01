//! Operator configuration from `CLOUD_SYNC_PLUGIN_*` env vars.
//!
//! Secrets are *handles*: the engine asks the `secrets` vault for the
//! handle name first and falls back to the env var of the same name, at
//! every push/pull, so rotating a vault entry needs no restart.

pub const BACKEND_ENV: &str = "CLOUD_SYNC_PLUGIN_BACKEND";
pub const URL_ENV: &str = "CLOUD_SYNC_PLUGIN_URL";
pub const USERNAME_ENV: &str = "CLOUD_SYNC_PLUGIN_USERNAME";
pub const S3_BUCKET_ENV: &str = "CLOUD_SYNC_PLUGIN_S3_BUCKET";
pub const S3_KEY_ENV: &str = "CLOUD_SYNC_PLUGIN_S3_KEY";
pub const S3_REGION_ENV: &str = "CLOUD_SYNC_PLUGIN_S3_REGION";
pub const S3_PATH_STYLE_ENV: &str = "CLOUD_SYNC_PLUGIN_S3_PATH_STYLE";
pub const INTERVAL_ENV: &str = "CLOUD_SYNC_PLUGIN_INTERVAL_S";
pub const PULL_ON_START_ENV: &str = "CLOUD_SYNC_PLUGIN_PULL_ON_START";
pub const ALLOW_PLAINTEXT_ENV: &str = "CLOUD_SYNC_PLUGIN_ALLOW_PLAINTEXT";

/// Secret handles (vault name == env fallback name).
pub const PASSWORD_HANDLE: &str = "CLOUD_SYNC_PLUGIN_PASSWORD";
pub const S3_ACCESS_KEY_HANDLE: &str = "CLOUD_SYNC_PLUGIN_S3_ACCESS_KEY_ID";
pub const S3_SECRET_KEY_HANDLE: &str = "CLOUD_SYNC_PLUGIN_S3_SECRET_ACCESS_KEY";
pub const ENCRYPTION_KEY_HANDLE: &str = "CLOUD_SYNC_PLUGIN_ENCRYPTION_KEY";

/// Below this, a timer would hammer the remote for no benefit.
pub const MIN_INTERVAL_S: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// Full URL of the snapshot file; its folder must exist.
    WebDav {
        url: String,
        username: Option<String>,
    },
    S3 {
        endpoint: String,
        bucket: String,
        key: String,
        region: String,
        path_style: bool,
    },
}

#[derive(Debug, Clone)]
pub struct Config {
    /// `Err` explains what is missing; actions report it.
    pub backend: Result<Backend, String>,
    /// 0 = manual only; otherwise push-if-changed every N seconds.
    pub interval_s: u64,
    pub pull_on_start: bool,
    pub allow_plaintext: bool,
}

fn flag(v: Option<String>, default: bool) -> bool {
    match v.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("1" | "true" | "on" | "yes") => true,
        Some("0" | "false" | "off" | "no") => false,
        _ => default,
    }
}

fn http_url(raw: &str, what: &str) -> Result<String, String> {
    let u = raw.trim().trim_end_matches('/');
    if (u.starts_with("https://") || u.starts_with("http://")) && u.len() > 8 {
        Ok(u.to_string())
    } else {
        Err(format!("{what} must be an http(s) URL"))
    }
}

impl Config {
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let get = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let mut warnings = Vec::new();
        let backend = match get(BACKEND_ENV).as_deref() {
            None => Err(format!("{BACKEND_ENV} is not set (webdav or s3)")),
            Some("webdav") => get(URL_ENV)
                .ok_or_else(|| format!("{URL_ENV} is required for webdav"))
                .and_then(|u| http_url(&u, URL_ENV))
                .map(|url| Backend::WebDav {
                    url,
                    username: get(USERNAME_ENV),
                }),
            Some("s3") => (|| {
                let endpoint = http_url(
                    &get(URL_ENV)
                        .ok_or_else(|| format!("{URL_ENV} (S3 endpoint) is required for s3"))?,
                    URL_ENV,
                )?;
                let bucket = get(S3_BUCKET_ENV)
                    .ok_or_else(|| format!("{S3_BUCKET_ENV} is required for s3"))?;
                if !bucket
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
                {
                    return Err(format!(
                        "{S3_BUCKET_ENV} has characters S3 bucket names can't"
                    ));
                }
                let key = get(S3_KEY_ENV).unwrap_or_else(|| "vynkor/sync-state.bin".into());
                let key = key.trim_start_matches('/').to_string();
                if key.is_empty() || key.split('/').any(|s| s == "..") {
                    return Err(format!("{S3_KEY_ENV} is not a usable object key"));
                }
                Ok(Backend::S3 {
                    endpoint,
                    bucket,
                    key,
                    region: get(S3_REGION_ENV).unwrap_or_else(|| "us-east-1".into()),
                    path_style: flag(get(S3_PATH_STYLE_ENV), true),
                })
            })(),
            Some(other) => Err(format!("{BACKEND_ENV}='{other}' is not webdav or s3")),
        };
        let interval_s = match get(INTERVAL_ENV) {
            None => 0,
            Some(raw) => match raw.parse::<u64>() {
                Ok(0) => 0,
                Ok(n) if n >= MIN_INTERVAL_S => n,
                _ => {
                    warnings.push(format!(
                        "{INTERVAL_ENV}={raw}: use 0 or >= {MIN_INTERVAL_S}; timer off"
                    ));
                    0
                }
            },
        };
        (
            Self {
                backend,
                interval_s,
                pull_on_start: flag(get(PULL_ON_START_ENV), true),
                allow_plaintext: flag(get(ALLOW_PLAINTEXT_ENV), false),
            },
            warnings,
        )
    }

    pub fn from_env() -> (Self, Vec<String>) {
        Self::from_lookup(|k| std::env::var(k).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> (Config, Vec<String>) {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|k| m.get(k).cloned())
    }

    #[test]
    fn unconfigured_is_an_explained_error_and_safe_defaults() {
        let (c, _) = cfg(&[]);
        assert!(c.backend.unwrap_err().contains(BACKEND_ENV));
        assert_eq!(c.interval_s, 0);
        assert!(c.pull_on_start && !c.allow_plaintext);
    }

    #[test]
    fn webdav_and_s3_parse() {
        let (c, _) = cfg(&[
            (BACKEND_ENV, "webdav"),
            (URL_ENV, "https://dav.example/v/state.bin"),
            (USERNAME_ENV, "me"),
        ]);
        assert_eq!(
            c.backend.unwrap(),
            Backend::WebDav {
                url: "https://dav.example/v/state.bin".into(),
                username: Some("me".into())
            }
        );
        let (c, _) = cfg(&[
            (BACKEND_ENV, "s3"),
            (URL_ENV, "https://s3.example.com/"),
            (S3_BUCKET_ENV, "b1"),
            (S3_REGION_ENV, "auto"),
        ]);
        assert_eq!(
            c.backend.unwrap(),
            Backend::S3 {
                endpoint: "https://s3.example.com".into(),
                bucket: "b1".into(),
                key: "vynkor/sync-state.bin".into(),
                region: "auto".into(),
                path_style: true
            }
        );
    }

    #[test]
    fn bad_values_are_rejected() {
        assert!(cfg(&[
            (BACKEND_ENV, "s3"),
            (URL_ENV, "https://x.y"),
            (S3_BUCKET_ENV, "a/b")
        ])
        .0
        .backend
        .is_err());
        assert!(cfg(&[
            (BACKEND_ENV, "s3"),
            (URL_ENV, "https://x.y"),
            (S3_BUCKET_ENV, "b"),
            (S3_KEY_ENV, "a/../c")
        ])
        .0
        .backend
        .is_err());
        assert!(cfg(&[(BACKEND_ENV, "webdav"), (URL_ENV, "file:///etc")])
            .0
            .backend
            .is_err());
        assert!(cfg(&[(BACKEND_ENV, "ftp")]).0.backend.is_err());
        let (c, w) = cfg(&[(INTERVAL_ENV, "5")]);
        assert_eq!(c.interval_s, 0);
        assert_eq!(w.len(), 1);
        assert_eq!(cfg(&[(INTERVAL_ENV, "900")]).0.interval_s, 900);
    }
}
