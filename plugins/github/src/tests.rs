use super::*;
use std::sync::Once;

fn response(body: Value) -> Value {
    json!({"status":200,"body":body.to_string()})
}

async fn run(
    action: &str,
    params: Value,
    replies: Vec<Value>,
) -> (Result<Value, String>, Vec<Value>) {
    static ENV: Once = Once::new();
    ENV.call_once(|| {
        std::env::set_var("GITHUB_PLUGIN_DEFAULT_REPO", "demo/project");
        std::env::set_var("GITHUB_PLUGIN_ALLOWED_PAT_ENVS", "TEST_PAT");
        std::env::set_var("GITHUB_PLUGIN_PAT_ENV", "TEST_PAT");
    });
    let (tx, mut rx) = mpsc::channel::<RpcCall>(4);
    let fake = async move {
        let mut requests = vec![];
        let mut responses = replies.into_iter();
        while let Some(call) = rx.recv().await {
            let p: Value = serde_json::from_slice(&call.params_json).unwrap();
            let reply = match call.action.as_str() {
                "secret_get" => {
                    assert_eq!(p, json!({"name":"TEST_PAT"}));
                    json!({"found":true,"value":"fake-token"})
                }
                "http_request" => {
                    assert_eq!(p["headers"]["Authorization"], "Bearer fake-token");
                    assert_eq!(
                        p["follow_redirects"],
                        p["url"].as_str().unwrap().ends_with("/logs")
                    );
                    requests.push(p);
                    responses.next().expect("unexpected HTTP request")
                }
                _ => panic!("unexpected call"),
            };
            call.reply.send(Ok(reply)).unwrap();
        }
        assert!(responses.next().is_none());
        requests
    };
    let bytes = params.to_string();
    let cfg = Config::default();
    let (out, calls) = tokio::join!(
        handle_action(
            Rpc::new(tx),
            &cfg,
            action,
            bytes.as_bytes(),
            std::time::Instant::now()
        ),
        fake
    );
    (out.map(|r| serde_json::from_slice(&r.data).unwrap()), calls)
}

#[test]
fn invalid_inputs() {
    for repo in [
        "../x", "a/..", "a/b/c", "a/%2f", "a/b?x", "a/b#x", "a/b\\c", "/r", "o/",
    ] {
        assert!(request::parse_request(
            "gh_list_runs",
            json!({"repo":repo}).to_string().as_bytes()
        )
        .is_err());
    }
    for label in ["", ".", "..", "x/y", "x%2Fy", "x?y", "a#b", "\n", "a\\b"] {
        assert!(request::parse_request(
            "gh_label",
            json!({"repo":"a/b","number":1,"label":label})
                .to_string()
                .as_bytes()
        )
        .is_err());
    }
    for (action, p) in [
        ("gh_comment", json!({"number":1,"body":" "})),
        ("gh_rerun_run", json!({"run_id":0})),
        ("gh_close_issue", json!({"number":-1})),
        ("gh_search", json!({"kind":"code","query":"x"})),
        (
            "gh_label",
            json!({"label":"x","number":2,"operation":"replace"}),
        ),
    ] {
        let mut params = p;
        params["repo"] = "a/b".into();
        assert!(request::parse_request(action, params.to_string().as_bytes()).is_err());
    }
}

#[tokio::test]
async fn writes() {
    let (out, calls) = run(
        "gh_label",
        json!({"number":7,"label":"ошибка: UI","operation":"remove"}),
        vec![response(json!([]))],
    )
    .await;
    out.unwrap();
    assert_eq!(calls[0]["method"], "DELETE");
    assert_eq!(calls[0]["url"],"https://api.github.com/repos/demo/project/issues/7/labels/%D0%BE%D1%88%D0%B8%D0%B1%D0%BA%D0%B0%3A%20UI");
    for (action, params, path, body) in [
        (
            "gh_comment",
            json!({"number":7,"body":"hi"}),
            "comments",
            json!({"body":"hi"}),
        ),
        (
            "gh_label",
            json!({"number":7,"label":"bug"}),
            "labels",
            json!({"labels":["bug"]}),
        ),
    ] {
        let (_, calls) = run(action, params, vec![response(json!({}))]).await;
        assert_eq!(calls[0]["method"], "POST");
        assert_eq!(
            calls[0]["url"],
            format!("{GITHUB_API}/repos/demo/project/issues/7/{path}")
        );
        assert_eq!(calls[0]["body"], body.to_string());
    }
    for (action, state) in [("gh_close_issue", "closed"), ("gh_reopen_issue", "open")] {
        let (_, calls) = run(
            action,
            json!({"number":7}),
            vec![response(json!({"number":7})), response(json!({}))],
        )
        .await;
        assert_eq!(calls[1]["method"], "PATCH");
        assert_eq!(calls[1]["body"], json!({"state":state}).to_string());
    }
    assert!(run(
        "gh_close_issue",
        json!({"number":7}),
        vec![response(json!({"pull_request":{}}))]
    )
    .await
    .0
    .is_err());
    let (out, calls) = run(
        "gh_rerun_run",
        json!({"run_id":9}),
        vec![json!({"status":201})],
    )
    .await;
    assert_eq!(out.unwrap()["requested"], true);
    assert_eq!(
        calls[0]["url"],
        format!("{GITHUB_API}/repos/demo/project/actions/runs/9/rerun")
    );
}

#[tokio::test]
async fn details() {
    let issue = json!({"body":"я".repeat(9000),"comments":{"nodes":[{"body":"好".repeat(3000)}]}});
    let (out, calls) = run(
        "gh_get_issue",
        json!({"number":5}),
        vec![response(json!({"data":{"repository":{"issue":issue}}}))],
    )
    .await;
    let result = out.unwrap();
    assert_eq!(
        result["issue"]["body"].as_str().unwrap().chars().count(),
        8001
    );
    assert_eq!(
        result["issue"]["comments"]["nodes"][0]["body"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        2001
    );
    assert!(calls[0]["body"]
        .as_str()
        .unwrap()
        .contains("comments(last:5)"));
    let pr = json!({"review_state":"APPROVED","mergeable":"UNKNOWN","commits":{"nodes":[{"commit":{"statusCheckRollup":{"state":"SUCCESS","contexts":{"totalCount":3}}}}]}});
    let (out, calls) = run(
        "gh_get_pr",
        json!({"number":3}),
        vec![response(json!({"data":{"repository":{"pr":pr}}}))],
    )
    .await;
    assert_eq!(
        out.unwrap()["pr"]["checks"],
        json!({"state":"SUCCESS","total":3})
    );
    assert!(calls[0]["body"]
        .as_str()
        .unwrap()
        .contains("files(first:50)"));
}

#[tokio::test]
async fn failure() {
    let (out,calls)=run("gh_run_failure",json!({}),vec![
 response(json!({"default_branch":"fix/a&b"})),
 response(json!({"workflow_runs":[{"id":4}]})),
 response(json!({"jobs":[{"conclusion":"success"},{"id":6,"conclusion":"failure","steps":[{"conclusion":"success"},{"name":"test","conclusion":"failure"}]}]})),
 json!({"status":200,"body":format!("{}\n2026-01-01T12:34:56.1234567Z \u{1b}[31merror\u{1b}[0m\r\n","old\n".repeat(80))})]).await;
    assert!(calls[1]["url"]
        .as_str()
        .unwrap()
        .ends_with("status=failure&per_page=1&branch=fix%2Fa%26b"));
    let result = out.unwrap();
    let job = &result["failed_jobs"][0];
    assert_eq!(job["failed_steps"][0]["name"], "test");
    let tail = job["log_tail"].as_str().unwrap();
    assert_eq!(tail.lines().count(), 60);
    assert_eq!(tail.lines().last(), Some("error"));
    let err = run(
        "gh_run_failure",
        json!({"branch":"main"}),
        vec![response(json!({"workflow_runs":[]}))],
    )
    .await
    .0
    .unwrap_err();
    assert!(err.starts_with("ERR_GITHUB_NO_FAILURE"));
}

#[tokio::test]
async fn lists_and_search() {
    for (action, p, path, body) in [
        (
            "gh_notifications",
            json!({"unread":false,"limit":3}),
            "notifications?all=true&per_page=3",
            json!([]),
        ),
        (
            "gh_list_releases",
            json!({}),
            "repos/demo/project/releases?per_page=20",
            json!([]),
        ),
        (
            "gh_search",
            json!({"query":"a&b #","kind":"repos"}),
            "search/repositories?q=a%26b%20%23&per_page=20",
            json!({"items":[]}),
        ),
    ] {
        let (out, calls) = run(action, p, vec![response(body)]).await;
        out.unwrap();
        assert_eq!(calls[0]["url"], format!("{GITHUB_API}/{path}"));
    }
    let (out, calls) = run(
        "gh_my_work",
        json!({}),
        vec![
            response(json!({"login":"demo"})),
            response(json!({"items":[]})),
            response(json!({"items":[]})),
            response(json!({"items":[]})),
        ],
    )
    .await;
    out.unwrap();
    for (call, qualifier) in calls
        .iter()
        .skip(1)
        .zip(["review-requested", "author", "assignee"])
    {
        assert!(call["url"]
            .as_str()
            .unwrap()
            .contains(&format!("{qualifier}%3Ademo")));
    }
}

#[tokio::test]
async fn safe_errors() {
    for (reply, expected) in [
        (
            json!({"status":403,"headers":{"x-ratelimit-remaining":"0"}}),
            RATE,
        ),
        (json!({"status":429}), RATE),
        (json!({"status":403,"body":"fake-token"}), SCOPE),
        (
            response(json!({"errors":[{"type":"FORBIDDEN","message":"fake-token"}]})),
            SCOPE,
        ),
    ] {
        assert_eq!(
            run("gh_get_issue", json!({"number":5}), vec![reply])
                .await
                .0
                .unwrap_err(),
            expected
        );
    }
    assert!(run("gh_list_issues", json!({"pat_env":"OTHER"}), vec![])
        .await
        .0
        .unwrap_err()
        .starts_with("ERR_GITHUB_PAT_NAME"));
}
