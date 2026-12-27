use crate::kernel::Kernel;
use serde_json::{json, Value};
use std::{io::Read, net::IpAddr, time::Duration};
use url::{Host, Url};

const BAD_URL:&str="ERR_HOME_ASSISTANT_URL: set HOME_ASSISTANT_PLUGIN_URL to an HTTPS origin or an HTTP origin on localhost, a private IP or .local";
const FAILED:&str="ERR_HOME_ASSISTANT_REQUEST: check server, access and network allowlist; verify state before retrying";
const AUTH: &str =
    "ERR_HOME_ASSISTANT_TOKEN: set HOME_ASSISTANT_TOKEN in the vault or the plugin settings";
pub const DATA: &str =
    "ERR_HOME_ASSISTANT_DATA: check Home Assistant REST response and permissions";
const CAP: usize = 8 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(8);

fn private(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        // The address comes from the user's settings, never from the model, so
        // a server on this very computer is fine.
        IpAddr::V4(v) => v.is_private() || v.is_link_local() || v.is_loopback(),
        IpAddr::V6(v) => v.segments()[0] & 0xfe00 == 0xfc00 || v.is_loopback(),
    }
}

pub fn origin(raw: &str) -> Result<Url, String> {
    let u = Url::parse(raw.trim()).map_err(|_| BAD_URL)?;
    if !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || u.path() != "/"
        || u.port() == Some(0)
    {
        return Err(BAD_URL.into());
    }
    match (u.scheme(), u.host()) {
        ("https", Some(_)) => Ok(u),
        ("http", Some(host))
            if match host {
                Host::Ipv4(v) => private(v.into()),
                Host::Ipv6(v) => private(v.into()),
                Host::Domain(d) => {
                    (d == "localhost" || d.ends_with(".local"))
                        && d.split('.').all(|l| {
                            !l.is_empty()
                                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        })
                }
            } =>
        {
            Ok(u)
        }
        _ => Err(BAD_URL.into()),
    }
}

pub struct Api<'a> {
    kernel: &'a dyn Kernel,
    base: &'a Url,
    auth: String,
}

impl<'a> Api<'a> {
    pub async fn new(kernel: &'a dyn Kernel, base: &'a Url, name: &str) -> Result<Self, String> {
        let reply = kernel
            .call("secret_get", json!({"name":name}), 3000)
            .await
            .unwrap_or_default();
        // The vault first, then the plugin's settings.
        let token = reply["value"]
            .as_str()
            .filter(|s| reply["found"] == true && !s.is_empty())
            .map(str::to_owned)
            .or_else(|| std::env::var(name).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
            .ok_or(AUTH)?;
        Ok(Self {
            kernel,
            base,
            auth: format!("Bearer {token}"),
        })
    }

    pub async fn request(&self, path: &str, body: Option<Value>) -> Result<Value, String> {
        let url = format!("{}api/{path}", self.base);
        let method = if body.is_some() { "POST" } else { "GET" };
        let bytes = if self.base.scheme() == "https" {
            let mut params = json!({
                "url": url, "method": method,
                "headers": {"Authorization": self.auth, "Content-Type": "application/json"},
                "timeout_ms": 8000, "follow_redirects": false, "max_retries": 0
            });
            if let Some(b) = body {
                params["body"] = json!(b.to_string())
            }
            let reply = self
                .kernel
                .call("http_request", params, 9000)
                .await
                .map_err(|_| FAILED)?;
            let status = reply["status"].as_u64().ok_or(DATA)?;
            if matches!(status, 401 | 403) {
                return Err(AUTH.into());
            }
            if !(200..300).contains(&status) || reply["body_encoding"] == "base64" {
                return Err(FAILED.into());
            }
            reply["body"].as_str().ok_or(DATA)?.as_bytes().to_vec()
        } else {
            let host = self
                .base
                .host_str()
                .ok_or(BAD_URL)?
                .trim_matches(['[', ']']);
            let addresses = tokio::time::timeout(
                TIMEOUT,
                tokio::net::lookup_host((host, self.base.port().unwrap_or(80))),
            )
            .await
            .map_err(|_| FAILED)?
            .map_err(|_| FAILED)?
            .collect::<Vec<_>>();
            if addresses.is_empty() || addresses.iter().any(|a| !private(a.ip())) {
                return Err(BAD_URL.into());
            }
            let auth = self.auth.clone();
            tokio::task::spawn_blocking(move || {
                let agent = ureq::AgentBuilder::new()
                    .try_proxy_from_env(false)
                    .redirects(0)
                    .timeout(TIMEOUT)
                    .resolver(move |_: &str| Ok(addresses.clone()))
                    .build();
                let req = agent
                    .request(method, &url)
                    .set("Authorization", &auth)
                    .set("Content-Type", "application/json");
                let res = match body {
                    Some(v) => req.send_string(&v.to_string()),
                    None => req.call(),
                }
                .map_err(|e| match e {
                    ureq::Error::Status(401 | 403, _) => AUTH,
                    _ => FAILED,
                })?;
                if !(200..300).contains(&res.status()) {
                    return Err(FAILED);
                }
                let mut bytes = Vec::new();
                res.into_reader()
                    .take(CAP as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| FAILED)?;
                Ok(bytes)
            })
            .await
            .map_err(|_| FAILED)??
        };
        if bytes.len() > CAP {
            return Err(
                "ERR_HOME_ASSISTANT_SIZE: request a shorter history or reduce exposed entities"
                    .into(),
            );
        }
        serde_json::from_slice(&bytes).map_err(|_| DATA.into())
    }
}
