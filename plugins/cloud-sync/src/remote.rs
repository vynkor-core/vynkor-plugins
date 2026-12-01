//! Build `http_request` params for one GET/PUT of the snapshot object.

use base64::Engine;
use serde_json::{json, Value};

use crate::config::Backend;
use crate::sigv4::{self, Credentials};

#[derive(Debug, Default, Clone)]
pub struct Creds {
    pub password: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
}

pub const TIMEOUT_MS: u32 = 60_000;

/// Split `https://host[:port][/base]` into (scheme, authority, base path).
fn split_endpoint(endpoint: &str) -> (&str, &str, &str) {
    let (scheme, rest) = endpoint.split_once("://").unwrap_or(("https", endpoint));
    match rest.find('/') {
        Some(i) => (scheme, &rest[..i], &rest[i..]),
        None => (scheme, rest, ""),
    }
}

/// `method` is GET or PUT; `body` only for PUT.
pub fn request(
    backend: &Backend,
    method: &str,
    body: Option<&[u8]>,
    creds: &Creds,
    now_secs: u64,
) -> Result<Value, String> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut req = json!({"method": method, "timeout_ms": TIMEOUT_MS});
    if let Some(b) = body {
        req["body_base64"] = json!(b64.encode(b));
    }
    match backend {
        Backend::WebDav { url, username } => {
            req["url"] = json!(url);
            let mut headers = serde_json::Map::new();
            if let Some(user) = username {
                let pass = creds.password.as_deref().unwrap_or_default();
                headers.insert(
                    "Authorization".into(),
                    json!(format!("Basic {}", b64.encode(format!("{user}:{pass}")))),
                );
            } else if let Some(token) = &creds.password {
                headers.insert("Authorization".into(), json!(format!("Bearer {token}")));
            }
            if body.is_some() {
                headers.insert("Content-Type".into(), json!("application/octet-stream"));
            }
            req["headers"] = Value::Object(headers);
        }
        Backend::S3 {
            endpoint,
            bucket,
            key,
            region,
            path_style,
        } => {
            let akid = creds
                .access_key_id
                .as_deref()
                .ok_or("S3 access key id is not configured (vault or env CLOUD_SYNC_PLUGIN_S3_ACCESS_KEY_ID)")?;
            let secret = creds
                .secret_access_key
                .as_deref()
                .ok_or("S3 secret key is not configured (vault or env CLOUD_SYNC_PLUGIN_S3_SECRET_ACCESS_KEY)")?;
            let (scheme, authority, base) = split_endpoint(endpoint);
            let (host, path) = if *path_style {
                (authority.to_string(), format!("{base}/{bucket}/{key}"))
            } else {
                (format!("{bucket}.{authority}"), format!("{base}/{key}"))
            };
            let canonical_uri = sigv4::uri_encode_path(&path);
            let payload_hash = sigv4::sha256_hex(body.unwrap_or_default());
            let date = sigv4::amz_date(now_secs);
            let auth = sigv4::authorization(
                method,
                &canonical_uri,
                &[
                    ("host", &host),
                    ("x-amz-content-sha256", &payload_hash),
                    ("x-amz-date", &date),
                ],
                &payload_hash,
                &date,
                &Credentials {
                    access_key_id: akid,
                    secret_access_key: secret,
                    region,
                },
            );
            req["url"] = json!(format!("{scheme}://{host}{canonical_uri}"));
            req["headers"] = json!({
                "Authorization": auth,
                "x-amz-content-sha256": payload_hash,
                "x-amz-date": date,
            });
        }
    }
    Ok(req)
}

/// Turn a non-2xx status into an operator-facing hint.
pub fn status_error(backend: &Backend, status: u64, body: &str) -> String {
    let hint = match (status, backend) {
        (0, _) => "no response (network blocked or unreachable; private/LAN hosts need the network plugin's SSRF allowlist)",
        (401 | 403, _) => "credentials rejected",
        (404, _) => "not found",
        (409, Backend::WebDav { .. }) => "the parent folder does not exist; create it first",
        (409, Backend::S3 { .. }) => "conflict",
        _ => "unexpected status",
    };
    let snippet: String = body.chars().take(200).collect();
    format!(
        "HTTP {status}: {hint}{}",
        if snippet.trim().is_empty() {
            String::new()
        } else {
            format!(" ({})", snippet.trim())
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webdav_uses_basic_auth_with_a_user_and_bearer_without() {
        let b = Backend::WebDav {
            url: "https://dav.x/f.bin".into(),
            username: Some("u".into()),
        };
        let c = Creds {
            password: Some("p".into()),
            ..Default::default()
        };
        let r = request(&b, "PUT", Some(b"abc"), &c, 0).unwrap();
        assert_eq!(r["headers"]["Authorization"], "Basic dTpw");
        assert_eq!(r["body_base64"], "YWJj");
        let b = Backend::WebDav {
            url: "https://dav.x/f.bin".into(),
            username: None,
        };
        let r = request(&b, "GET", None, &c, 0).unwrap();
        assert_eq!(r["headers"]["Authorization"], "Bearer p");
        assert!(r.get("body_base64").is_none());
    }

    #[test]
    fn s3_signs_path_and_virtual_host_styles() {
        let c = Creds {
            access_key_id: Some("AK".into()),
            secret_access_key: Some("SK".into()),
            ..Default::default()
        };
        let mut b = Backend::S3 {
            endpoint: "https://s3.eu.example:9000".into(),
            bucket: "bk".into(),
            key: "vyn/state.bin".into(),
            region: "eu-1".into(),
            path_style: true,
        };
        let r = request(&b, "PUT", Some(b"x"), &c, 1_369_353_600).unwrap();
        assert_eq!(r["url"], "https://s3.eu.example:9000/bk/vyn/state.bin");
        let auth = r["headers"]["Authorization"].as_str().unwrap();
        assert!(
            auth.starts_with("AWS4-HMAC-SHA256 Credential=AK/20130524/eu-1/s3/aws4_request"),
            "{auth}"
        );
        assert_eq!(
            r["headers"]["x-amz-content-sha256"],
            sigv4::sha256_hex(b"x")
        );
        if let Backend::S3 { path_style, .. } = &mut b {
            *path_style = false;
        }
        let r = request(&b, "GET", None, &c, 0).unwrap();
        assert_eq!(r["url"], "https://bk.s3.eu.example:9000/vyn/state.bin");
        let missing = request(&b, "GET", None, &Creds::default(), 0).unwrap_err();
        assert!(missing.contains("access key id"), "{missing}");
    }

    #[test]
    fn status_hints() {
        let b = Backend::WebDav {
            url: "https://x/y".into(),
            username: None,
        };
        assert!(status_error(&b, 409, "").contains("parent folder"));
        assert!(status_error(&b, 0, "").contains("SSRF"));
    }
}
