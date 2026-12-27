use super::{branch_query, Api, INVALID, MISSING, RATE, SCOPE};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;

const ISSUE: &str = r#"query($owner:String!,$name:String!,$number:Int!){
 repository(owner:$owner,name:$name){
 issue(number:$number){number title url state body author{login}
 comments(last:5){totalCount nodes{author{login} body createdAt url}}}
 }}"#;
const PR: &str = r#"query($owner:String!,$name:String!,$number:Int!){
 repository(owner:$owner,name:$name){
 pr:pullRequest(number:$number){number title url state body author{login}
 review_state:reviewDecision mergeable
 files(first:50){totalCount nodes{path additions deletions}}
 commits(last:1){nodes{commit{statusCheckRollup{state contexts{totalCount}}}}}}
 }}"#;

fn cap(body: &mut Value, max: usize) {
    if let Some(text) = body.as_str() {
        if let Some((end, _)) = text.char_indices().nth(max) {
            *body = format!("{}…", &text[..end]).into();
        }
    }
}

impl Api {
    pub(super) async fn detail(&self, repo: &str, number: i32, pr: bool) -> Result<Value, String> {
        let (owner, name) = repo.split_once('/').ok_or(INVALID)?;
        let query = if pr { PR } else { ISSUE };
        let response = self
            .json(
                "POST",
                "graphql",
                Some(
                    json!({"query":query,"variables":{"owner":owner,"name":name,"number":number}}),
                ),
            )
            .await?;
        if let Some(error) = response["errors"].as_array().and_then(|a| a.first()) {
            let message = error["message"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            return Err(
                if error["type"] == "RATE_LIMITED" || message.contains("rate limit") {
                    RATE
                } else if error["type"] == "NOT_FOUND" {
                    MISSING
                } else if error["type"] == "FORBIDDEN"
                    || message.contains("scope")
                    || message.contains("accessible")
                {
                    SCOPE
                } else {
                    INVALID
                }
                .into(),
            );
        }
        let key = if pr { "pr" } else { "issue" };
        let mut item = response["data"]["repository"][key]
            .as_object()
            .ok_or(MISSING)?
            .to_owned();
        if let Some(body) = item.get_mut("body") {
            cap(body, 8000)
        }
        if pr {
            let commits = item.remove("commits").unwrap_or_default();
            let rollup = &commits["nodes"][0]["commit"]["statusCheckRollup"];
            item.insert(
                "checks".into(),
                json!({"state":rollup["state"],"total":rollup["contexts"]["totalCount"]}),
            );
        } else if let Some(comments) = item
            .get_mut("comments")
            .and_then(|v| v.get_mut("nodes"))
            .and_then(Value::as_array_mut)
        {
            for comment in comments {
                if let Some(body) = comment.get_mut("body") {
                    cap(body, 2000)
                }
            }
        }
        Ok(json!({(key):item}))
    }

    pub(super) async fn failure(
        &self,
        repo: &str,
        run_id: Option<u64>,
        branch: Option<String>,
    ) -> Result<Value, String> {
        let run_id = if let Some(id) = run_id {
            id
        } else {
            let branch = match branch {
                Some(b) => b,
                None => self.get(&format!("repos/{repo}")).await?["default_branch"]
                    .as_str()
                    .ok_or(INVALID)?
                    .to_owned(),
            };
            let runs = self
                .get(&format!(
                    "repos/{repo}/actions/runs?status=failure&per_page=1{}",
                    branch_query(Some(branch))
                ))
                .await?;
            runs["workflow_runs"][0]["id"]
                .as_u64()
                .ok_or("ERR_GITHUB_NO_FAILURE no failed run found, try another branch or run_id")?
        };
        let result = self
            .get(&format!(
                "repos/{repo}/actions/runs/{run_id}/jobs?per_page=100"
            ))
            .await?;
        let jobs = result["jobs"].as_array().ok_or(INVALID)?;
        let mut failed = Vec::new();
        let mut truncated = result["total_count"]
            .as_u64()
            .is_some_and(|n| n > jobs.len() as u64);
        for job in jobs.iter().filter(|j| is_failure(j)) {
            if failed.len() == 5 {
                truncated = true;
                break;
            }
            let id = job["id"].as_u64().ok_or(INVALID)?;
            let steps: Vec<_> = job["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|s| is_failure(s))
                .map(
                    |s| json!({"number":s["number"],"name":s["name"],"conclusion":s["conclusion"]}),
                )
                .collect();
            let mut summary = json!({"id":id,"name":job["name"],"conclusion":job["conclusion"],"failed_steps":steps});
            match self
                .request(
                    "GET",
                    &format!("repos/{repo}/actions/jobs/{id}/logs"),
                    None,
                    true,
                )
                .await
            {
                Ok(log) => summary["log_tail"] = log_tail(&log).into(),
                Err(e) if e == RATE || e == SCOPE || e.starts_with("ERR_GITHUB_AUTH") => {
                    return Err(e)
                }
                Err(e) => summary["log_error"] = e.into(),
            }
            failed.push(summary);
        }
        Ok(json!({"run_id":run_id,"failed_jobs":failed,"truncated":truncated}))
    }
}

fn is_failure(item: &Value) -> bool {
    matches!(
        item["conclusion"].as_str(),
        Some("failure" | "timed_out" | "startup_failure" | "action_required")
    )
}

fn log_tail(log: &str) -> String {
    static ESC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\|$)|(?:\x1b\[|\x9b)[0-?]*[ -/]*[@-~]|\x1b[ -/]*[@-~]",
        )
        .unwrap()
    });
    static TIME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z ?").unwrap());
    let mut lines = Vec::new();
    let mut left = 4000;
    for line in log.lines().rev().take(60) {
        let clean = ESC.replace_all(line, "");
        let line = TIME.replace(&clean, "");
        let tail: Vec<_> = line
            .chars()
            .rev()
            .filter(|c| !c.is_control() || *c == '\t')
            .take(left)
            .collect();
        left -= tail.len();
        lines.push(tail.into_iter().rev().collect::<String>());
        if left <= 1 {
            break;
        }
        left -= 1;
    }
    lines.reverse();
    lines.join("\n")
}
