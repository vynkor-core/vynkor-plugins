mod detail;
pub mod request;

use request::{encode, GithubRequest};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone)]
pub struct Config {
    pub fetch_timeout_ms: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            fetch_timeout_ms: 10000,
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        let fetch_timeout_ms = std::env::var("GITHUB_PLUGIN_FETCH_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(10000);
        Self { fetch_timeout_ms }
    }
}

pub struct RpcCall {
    pub action: String,
    pub params_json: Vec<u8>,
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
        let params_json = serde_json::to_vec(&params)
            .map_err(|e| format!("failed to encode {action} params: {e}"))?;
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(RpcCall {
                action: action.to_string(),
                params_json,
                timeout_ms,
                reply,
            })
            .await
            .map_err(|_| format!("{action} aborted: serve loop is shutting down"))?;
        let effective = if timeout_ms == 0 { 30_000 } else { timeout_ms };
        match tokio::time::timeout(std::time::Duration::from_millis(effective as u64), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!("{action} aborted: serve loop is shutting down")),
            Err(_) => Err(format!("{action} timed out after {effective} ms")),
        }
    }
}

#[derive(Debug)]
pub struct ActionResult {
    pub data: Vec<u8>,
    pub event: Option<(String, Value)>,
}

const GITHUB_API: &str = "https://api.github.com";

fn allowed_pat_envs() -> Vec<String> {
    std::env::var("GITHUB_PLUGIN_ALLOWED_PAT_ENVS")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn is_allowed_pat_env(name: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|a| a == name)
}

async fn resolve_pat(rpc: &Rpc, pat_env: Option<String>) -> Result<String, String> {
    let configured =
        std::env::var("GITHUB_PLUGIN_PAT_ENV").unwrap_or_else(|_| "GITHUB_TOKEN".into());
    let name = pat_env.unwrap_or_else(|| configured.clone());
    let mut allowed = allowed_pat_envs();
    if allowed.is_empty() {
        // Without a list only the configured account: `pat_env` comes from the
        // model and must not pick an arbitrary secret.
        allowed.push(configured);
    }
    if name.trim().is_empty() || name.contains(['\0', '=']) || !is_allowed_pat_env(&name, &allowed)
    {
        return Err("ERR_GITHUB_PAT_NAME choose an allowed GitHub secret name".into());
    }
    let vault = rpc
        .call("secret_get", json!({"name":name}), 5000)
        .await
        .unwrap_or_default();
    let token = vault["value"]
        .as_str()
        .or_else(|| vault["secret"].as_str())
        .filter(|s| vault["found"] != false && !s.trim().is_empty())
        .map(str::to_owned)
        // Preserve the original operator-configured env fallback.
        .or_else(|| std::env::var(name).ok());
    token
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !s.contains(char::is_control))
        .ok_or_else(|| {
            "ERR_GITHUB_NO_PAT store a GitHub token under the configured name in secrets".into()
        })
}

pub async fn handle_action(
    rpc: Rpc,
    config: &Config,
    action: &str,
    params_json: &[u8],
    _start: std::time::Instant,
) -> Result<ActionResult, String> {
    let result = if action == "github_status" {
        json!({"ok":true,"version":env!("CARGO_PKG_VERSION")})
    } else {
        let (req, name) = request::parse_request(action, params_json)?;
        let pat = resolve_pat(&rpc, name).await?;
        Api {
            rpc,
            pat,
            timeout: config.fetch_timeout_ms,
        }
        .execute(req)
        .await?
    };
    Ok(ActionResult {
        data: serde_json::to_vec(&result)
            .map_err(|_| "ERR_GITHUB_RESPONSE retry with fewer results")?,
        event: None,
    })
}

struct Api {
    rpc: Rpc,
    pat: String,
    timeout: u32,
}
const INVALID: &str = "ERR_GITHUB_RESPONSE unexpected GitHub response, retry later";
const RATE: &str = "ERR_GITHUB_RATE_LIMIT GitHub request limit reached, wait for it to reset";
const SCOPE: &str = "ERR_GITHUB_SCOPE check token scopes and repository access";
const MISSING: &str = "ERR_GITHUB_NOT_FOUND check the resource and token access";

impl Api {
    async fn request(
        &self,
        method: &str,
        path: &str,
        payload: Option<Value>,
        log: bool,
    ) -> Result<String, String> {
        let mut params = json!({"method":method,"url":format!("{GITHUB_API}/{path}"),"timeout_ms":self.timeout,"follow_redirects":log,
 "headers":{"Authorization":format!("Bearer {}",self.pat),"User-Agent":concat!("vynkor-github/",env!("CARGO_PKG_VERSION")),"Accept":"application/vnd.github+json","X-GitHub-Api-Version":"2022-11-28"}});
        if let Some(body) = payload {
            params["body"] = body.to_string().into();
            params["headers"]["Content-Type"] = "application/json".into();
        }
        let res = self
            .rpc
            .call("http_request", params, self.timeout)
            .await
            .map_err(|_| {
                "ERR_GITHUB_NETWORK check network and request size, verify writes before retrying"
            })?;
        extract_body(res)
    }
    async fn json(
        &self,
        method: &str,
        path: &str,
        payload: Option<Value>,
    ) -> Result<Value, String> {
        let body = self.request(method, path, payload, false).await?;
        serde_json::from_str(&body).map_err(|_| INVALID.into())
    }
    async fn get(&self, path: &str) -> Result<Value, String> {
        self.json("GET", path, None).await
    }
    async fn search(&self, q: &str, repos: bool, limit: u32) -> Result<Value, String> {
        let kind = if repos { "repositories" } else { "issues" };
        let mut result = self
            .get(&format!("search/{kind}?q={}&per_page={limit}", encode(q)))
            .await?;
        if !result["items"].is_array() {
            return Err(INVALID.into());
        }
        Ok(result["items"].take())
    }
    async fn execute(&self, req: GithubRequest) -> Result<Value, String> {
        use GithubRequest::*;
        Ok(match req {
            ListIssues { repo, state, limit } => {
                json!({"issues":self.get(&format!("repos/{repo}/issues?state={state}&per_page={limit}")).await?})
            }
            ListPrs { repo, state, limit } => {
                json!({"prs":self.get(&format!("repos/{repo}/pulls?state={state}&per_page={limit}")).await?})
            }
            ListRuns {
                repo,
                branch,
                limit,
            } => {
                let runs = self
                    .get(&format!(
                        "repos/{repo}/actions/runs?per_page={limit}{}",
                        branch_query(branch)
                    ))
                    .await?;
                json!({"runs":runs.get("workflow_runs").unwrap_or(&runs)})
            }
            CreateIssue { repo, title, body } => {
                json!({"issue":self.json("POST",&format!("repos/{repo}/issues"),Some(json!({"title":title,"body":body.unwrap_or_default()}))).await?})
            }
            Detail { repo, number, pr } => self.detail(&repo, number, pr).await?,
            Failure {
                repo,
                run_id,
                branch,
            } => self.failure(&repo, run_id, branch).await?,
            Notifications { unread, limit } => {
                json!({"notifications":self.get(&format!("notifications?all={}&per_page={limit}",!unread)).await?})
            }
            Releases { repo, limit } => {
                json!({"releases":self.get(&format!("repos/{repo}/releases?per_page={limit}")).await?})
            }
            Search {
                query,
                repos,
                limit,
            } => json!({"items":self.search(&query,repos,limit).await?}),
            MyWork => {
                let user = self.get("user").await?;
                let login = user["login"]
                    .as_str()
                    .filter(|s| !s.is_empty() && !s.contains(char::is_whitespace))
                    .ok_or(INVALID)?;
                let review_requested = self
                    .search(
                        &format!("is:open is:pr review-requested:{login}"),
                        false,
                        20,
                    )
                    .await?;
                let prs = self
                    .search(&format!("is:open is:pr author:{login}"), false, 20)
                    .await?;
                let issues = self
                    .search(&format!("is:open is:issue assignee:{login}"), false, 20)
                    .await?;
                json!({"review_requested":review_requested,"prs":prs,"issues":issues})
            }
            Comment { repo, number, body } => {
                json!({"comment":self.json("POST",&format!("repos/{repo}/issues/{number}/comments"),Some(json!({"body":body}))).await?})
            }
            State { repo, number, open } => {
                let path = format!("repos/{repo}/issues/{number}");
                // The issues endpoint also accepts PR numbers. Do not close a PR by accident.
                let issue = self.get(&path).await?;
                if issue.get("pull_request").is_some() {
                    return Err(
                        "ERR_GITHUB_INPUT choose an issue number, this is a pull request".into(),
                    );
                }
                if issue["number"].as_u64() != Some(number) {
                    return Err(INVALID.into());
                }
                let state = if open { "open" } else { "closed" };
                json!({"issue":self.json("PATCH",&path,Some(json!({"state":state}))).await?})
            }
            Label {
                repo,
                number,
                label,
                remove,
            } => {
                let path = format!("repos/{repo}/issues/{number}/labels");
                let labels = if remove {
                    self.json("DELETE", &format!("{path}/{}", encode(&label)), None)
                        .await?
                } else {
                    self.json("POST", &path, Some(json!({"labels":[label]})))
                        .await?
                };
                json!({"labels":labels})
            }
            Rerun { repo, run_id } => {
                self.request(
                    "POST",
                    &format!("repos/{repo}/actions/runs/{run_id}/rerun"),
                    None,
                    false,
                )
                .await?;
                json!({"run_id":run_id,"requested":true})
            }
        })
    }
}

fn branch_query(branch: Option<String>) -> String {
    branch
        .map(|s| format!("&branch={}", encode(&s)))
        .unwrap_or_default()
}

fn extract_body(v: Value) -> Result<String, String> {
    let status = v["status"].as_u64().ok_or(INVALID)?;
    let body = v["body"].as_str().unwrap_or_default();
    let decoded = if v["body_encoding"] == "base64" {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(body)
            .map_err(|_| INVALID)?;
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        body.into()
    };
    let headers = &v["headers"];
    match status {
        200..=299 => Ok(decoded),
        429 => Err(RATE.into()),
        403 if headers["x-ratelimit-remaining"] == "0"
            || headers.get("retry-after").is_some()
            || decoded.to_ascii_lowercase().contains("rate limit") =>
        {
            Err(RATE.into())
        }
        401 => Err("ERR_GITHUB_AUTH update the GitHub token in secrets".into()),
        403 => Err(SCOPE.into()),
        404 => Err(MISSING.into()),
        _ => Err(format!(
            "ERR_GITHUB_HTTP GitHub returned HTTP {status}, check inputs and access"
        )),
    }
}

#[cfg(test)]
mod tests;
