use serde::Deserialize;

#[derive(Debug)]
pub enum GithubRequest {
    Detail {
        repo: String,
        number: i32,
        pr: bool,
    },
    Failure {
        repo: String,
        run_id: Option<u64>,
        branch: Option<String>,
    },
    Notifications {
        unread: bool,
        limit: u32,
    },
    Releases {
        repo: String,
        limit: u32,
    },
    Search {
        query: String,
        repos: bool,
        limit: u32,
    },
    MyWork,
    Comment {
        repo: String,
        number: u64,
        body: String,
    },
    State {
        repo: String,
        number: u64,
        open: bool,
    },
    Label {
        repo: String,
        number: u64,
        label: String,
        remove: bool,
    },
    Rerun {
        repo: String,
        run_id: u64,
    },
    ListIssues {
        repo: String,
        state: String,
        limit: u32,
    },
    CreateIssue {
        repo: String,
        title: String,
        body: Option<String>,
    },
    ListPrs {
        repo: String,
        state: String,
        limit: u32,
    },
    ListRuns {
        repo: String,
        branch: Option<String>,
        limit: u32,
    },
}

pub fn encode(value: &str) -> String {
    use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
    const RESERVED: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    utf8_percent_encode(value, RESERVED).to_string()
}

fn validate_repo(repo: &str) -> Result<String, String> {
    let invalid = "use owner/repo without path or query components";
    let (owner, name) = repo.trim().split_once('/').ok_or(invalid)?;
    if owner.is_empty()
        || owner.len() > 39
        || owner.starts_with('-')
        || owner.ends_with('-')
        || !owner
            .bytes()
            // Company-managed accounts have an underscore: `name_company`.
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || matches!(name, "" | "." | "..")
        || name.len() > 100
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return Err(invalid.into());
    }
    Ok(format!("{}/{}", encode(owner), encode(name)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    title: Option<String>,
    state: Option<String>,
    repo: Option<String>,
    number: Option<u64>,
    run_id: Option<u64>,
    branch: Option<String>,
    limit: Option<u32>,
    unread: Option<bool>,
    query: Option<String>,
    kind: Option<String>,
    body: Option<String>,
    label: Option<String>,
    operation: Option<String>,
    pat_env: Option<String>,
}

fn positive(id: Option<u64>) -> Result<u64, String> {
    id.filter(|n| *n > 0)
        .ok_or_else(|| "provide a positive issue, PR or run number".into())
}

fn normalize_state(s: Option<String>) -> String {
    match s.as_deref().map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if v == "closed" || v == "all" => v,
        _ => "open".to_string(),
    }
}

pub fn parse_request(
    action: &str,
    params_json: &[u8],
) -> Result<(GithubRequest, Option<String>), String> {
    parse(action, params_json).map_err(|e| format!("ERR_GITHUB_INPUT {e}"))
}

fn parse(action: &str, params_json: &[u8]) -> Result<(GithubRequest, Option<String>), String> {
    use GithubRequest::*;
    let p: Params = serde_json::from_slice(params_json)
        .map_err(|_| "check parameter types against the action schema")?;
    let repo = || {
        validate_repo(
            &p.repo
                .clone()
                .or_else(|| std::env::var("GITHUB_PLUGIN_DEFAULT_REPO").ok())
                .ok_or("provide repo or set GITHUB_PLUGIN_DEFAULT_REPO")?,
        )
    };
    let limit = p.limit.unwrap_or(20).clamp(1, 100);
    let branch = p
        .branch
        .map(|b| b.trim().to_owned())
        .filter(|b| !b.is_empty());
    let number = || positive(p.number);
    let req = match action {
        "gh_list_issues" => ListIssues {
            repo: repo()?,
            state: normalize_state(p.state),
            limit,
        },
        "gh_list_prs" => ListPrs {
            repo: repo()?,
            state: normalize_state(p.state),
            limit,
        },
        "gh_list_runs" => ListRuns {
            repo: repo()?,
            branch,
            limit: p.limit.unwrap_or(10).clamp(1, 100),
        },
        "gh_create_issue" => CreateIssue {
            repo: repo()?,
            title: p
                .title
                .filter(|t| !t.trim().is_empty() && t.len() <= 256)
                .ok_or("provide a title of 1–256 bytes")?
                .trim()
                .into(),
            body: p.body,
        },
        "gh_get_issue" | "gh_get_pr" => Detail {
            repo: repo()?,
            number: number()?.try_into().map_err(|_| "use a smaller number")?,
            pr: action == "gh_get_pr",
        },
        "gh_run_failure" => Failure {
            repo: repo()?,
            run_id: p.run_id.map(|n| positive(Some(n))).transpose()?,
            branch,
        },
        "gh_notifications" => Notifications {
            unread: p.unread.unwrap_or(true),
            limit,
        },
        "gh_list_releases" => Releases {
            repo: repo()?,
            limit,
        },
        "gh_search" => Search {
            query: p
                .query
                .filter(|q| !q.trim().is_empty() && q.chars().count() <= 256)
                .ok_or("provide 1–256 query characters")?,
            repos: match p.kind.as_deref() {
                Some("repos") => true,
                Some("issues") | None => false,
                _ => return Err("choose issues or repos".into()),
            },
            limit,
        },
        "gh_my_work" => MyWork,
        "gh_comment" => Comment {
            repo: repo()?,
            number: number()?,
            body: p
                .body
                .filter(|b| !b.trim().is_empty() && b.chars().count() <= 10000)
                .ok_or("provide 1–10000 comment characters")?,
        },
        "gh_close_issue" | "gh_reopen_issue" => State {
            repo: repo()?,
            number: number()?,
            open: action == "gh_reopen_issue",
        },
        "gh_label" => {
            let label = p.label.ok_or("provide a label")?;
            if matches!(label.as_str(), "" | "." | "..")
                || label.trim() != label
                || label.chars().count() > 50
                || label.contains(['/', '\\', '%', '?', '#'])
                || label.contains(char::is_control)
            {
                return Err(
                    "use a label of 1–50 characters without path or query delimiters".into(),
                );
            }
            let remove = match p.operation.as_deref() {
                Some("remove") => true,
                Some("add") | None => false,
                _ => return Err("choose add or remove".into()),
            };
            Label {
                repo: repo()?,
                number: number()?,
                label,
                remove,
            }
        }
        "gh_rerun_run" => Rerun {
            repo: repo()?,
            run_id: positive(p.run_id)?,
        },
        _ => return Err("choose a declared GitHub action".into()),
    };
    if p.pat_env.is_some()
        && !matches!(
            req,
            ListIssues { .. } | ListPrs { .. } | CreateIssue { .. } | ListRuns { .. }
        )
    {
        return Err("omit pat_env to use the configured GitHub account".into());
    }
    Ok((req, p.pat_env))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn list_issues_defaults() {
        let r = parse_request("gh_list_issues", br#"{"repo":"a/b"}"#).unwrap();
        match r.0 {
            GithubRequest::ListIssues {
                repo, state, limit, ..
            } => {
                assert_eq!(repo, "a/b");
                assert_eq!(state, "open");
                assert_eq!(limit, 20);
            }
            _ => panic!(),
        }
    }
    #[test]
    fn rejects_bad_repo() {
        assert!(parse_request("gh_list_issues", br#"{"repo":"jane_corp/app"}"#).is_ok());
        assert!(parse_request("gh_list_issues", br#"{"repo":"bad"}"#).is_err());
        assert!(parse_request("gh_create_issue", br#"{"repo":"a/b","title":""}"#).is_err());
    }
    #[test]
    fn create_issue_ok() {
        let r = parse_request(
            "gh_create_issue",
            br#"{"repo":"o/r","title":"hello","body":"world"}"#,
        )
        .unwrap();
        match r.0 {
            GithubRequest::CreateIssue { title, .. } => assert_eq!(title, "hello"),
            _ => panic!(),
        }
    }
}
