use super::*;
use serde_json::json;
use vynkor_plugin_runtime::testing::{self, Peer};
use vynkor_sdk::proto::ActionRequest;

async fn started(writable: bool) -> Peer {
    let (plugin, mut peer) = testing::pair();
    tokio::spawn(serve(
        plugin,
        Config {
            scan_secs: 0,
            ..Config::default()
        },
        GoogleCalendar::new(true, writable, "primary".into()),
    ));
    let registration = peer.accept_registration().await;
    assert_eq!(registration.plugin_id, "calendar");
    peer
}

fn outbound(req: &ActionRequest) -> Value {
    assert_eq!(req.action, "http_request");
    let params: Value = serde_json::from_slice(&req.params_json).unwrap();
    assert_eq!(params["max_retries"], 0);
    assert_eq!(params["follow_redirects"], false);
    params
}

fn creds() -> Value {
    json!({"found":true,"value":json!({
        "client_id":"client", "client_secret":"fake-secret", "refresh_token":"r+a&b"
    }).to_string()})
}

fn reply(status: u16, body: Value) -> Value {
    json!({"status":status,"body":body.to_string()})
}

#[tokio::test]
async fn reads_recurring_occurrences_and_refreshes_on_a_stale_token() {
    let mut peer = started(false).await;
    let mut refreshes = 0;
    let mut api_calls = 0;
    let data = peer.call("google_event_list", json!({
        "calendar_id":"private+a@example.com",
        "range":{"from":"2026-12-22T09:00:00+05:00","to":"2026-12-22T18:00:00+05:00"},
        "query":"план & review","page":{"limit":5,"page_token":"next+one"}
    }), |req| {
        if req.action == "secret_get" { return Some(Ok(creds())); }
        let p = outbound(req);
        let url = p["url"].as_str().unwrap();
        if url == "https://oauth2.googleapis.com/token" {
            refreshes += 1;
            assert_eq!(p["method"], "POST");
            assert!(p["body"].as_str().unwrap().contains("refresh_token=r%2Ba%26b"));
            return Some(Ok(reply(200, json!({"access_token":format!("fake-{refreshes}"),"expires_in":3600}))));
        }
        api_calls += 1;
        assert_eq!(p["headers"]["Authorization"], format!("Bearer fake-{refreshes}"));
        assert!(url.starts_with("https://www.googleapis.com/calendar/v3/calendars/private%2Ba%40example.com/events?"));
        assert!(url.contains("singleEvents=true"));
        assert!(url.contains("timeMin=2026-12-22T04%3A00%3A00Z"));
        assert!(url.contains("pageToken=next%2Bone"));
        assert!(url.contains("q=%D0%BF%D0%BB%D0%B0%D0%BD%20%26%20review"));
        let result = if api_calls == 1 {
            reply(401, json!({"error":"fake token rejected"}))
        } else {
            reply(200, json!({"items":[{"id":"series_20261222","recurringEventId":"series"}],"nextPageToken":"page-2"}))
        };
        Some(Ok(result))
    }).await.unwrap();
    assert_eq!(refreshes, 2);
    assert_eq!(api_calls, 2);
    assert_eq!(data["events"][0]["id"], "series_20261222");
    assert_eq!(data["next_page_token"], "page-2");

    let denied = peer
        .call(
            "google_event_delete",
            json!({
                "target":{"event_id":"series_20261222"}, "etag":"\"rev-1\""
            }),
            |_| panic!("read-only writes must never leave the plugin"),
        )
        .await
        .unwrap_err();
    assert!(denied.contains("read-only"));
}

#[tokio::test]
async fn finds_common_free_slots_and_fails_closed_for_missing_calendar() {
    let mut peer = started(false).await;
    let options = json!({
        "range":{"from":"2026-12-22T09:00:00Z","to":"2026-12-22T14:00:00Z"},
        "calendar_ids":["primary","shared@example.com"], "min_minutes":45
    });
    let serve_busy = |req: &ActionRequest| {
        if req.action == "secret_get" {
            return Some(Ok(creds()));
        }
        let p = outbound(req);
        let url = p["url"].as_str().unwrap();
        if url == "https://oauth2.googleapis.com/token" {
            return Some(Ok(reply(
                200,
                json!({"access_token":"fake","expires_in":3600}),
            )));
        }
        if url.contains("/calendars/primary?") {
            return Some(Ok(reply(200, json!({"id":"me@example.com"}))));
        }
        let sent: Value = serde_json::from_str(p["body"].as_str().unwrap()).unwrap();
        assert_eq!(url, "https://www.googleapis.com/calendar/v3/freeBusy");
        assert_eq!(
            sent["items"],
            json!([{"id":"me@example.com"},{"id":"shared@example.com"}])
        );
        Some(Ok(reply(
            200,
            json!({
                "calendars":{
                    "me@example.com":{"busy":[
                        {"start":"2026-12-22T10:00:00Z","end":"2026-12-22T11:00:00Z"}
                    ]},
                    "shared@example.com":{"busy":[
                        {"start":"2026-12-22T10:45:00Z","end":"2026-12-22T12:00:00Z"},
                        {"start":"2026-12-22T12:30:00Z","end":"2026-12-22T13:00:00Z"}
                    ]}
                }
            }),
        )))
    };
    let result = peer
        .call("google_calendar_free_busy", options.clone(), serve_busy)
        .await
        .unwrap();
    assert_eq!(
        result["free"],
        json!([
            {"start":"2026-12-22T09:00:00Z","end":"2026-12-22T10:00:00Z"},
            {"start":"2026-12-22T13:00:00Z","end":"2026-12-22T14:00:00Z"}
        ])
    );
    let error = peer
        .call("google_calendar_free_busy", options, |req| {
            let p = outbound(req);
            if p["url"].as_str().unwrap().contains("/calendars/primary?") {
                return Some(Ok(reply(200, json!({"id":"me@example.com"}))));
            }
            Some(Ok(reply(
                200,
                json!({"calendars":{
                    "me@example.com":{"busy":[]},
                    "shared@example.com":{"errors":[{"reason":"notFound"}]}
                }}),
            )))
        })
        .await
        .unwrap_err();
    assert!(error.contains("shared@example.com"));
}

#[tokio::test]
async fn writes_use_native_google_fields_and_preserve_newer_events() {
    let mut peer = started(true).await;
    let create = peer.call("google_event_create", json!({
        "fields":{"title":"Отпуск","start":"2026-12-23","end":"2026-12-25"}
    }), |req| {
        if req.action == "secret_get" { return Some(Ok(creds())); }
        let p = outbound(req);
        if p["url"] == "https://oauth2.googleapis.com/token" {
            return Some(Ok(reply(200, json!({"access_token":"fake","expires_in":3600}))));
        }
        assert_eq!(p["url"], "https://www.googleapis.com/calendar/v3/calendars/primary/events");
        assert_eq!(p["method"], "POST");
        let body: Value = serde_json::from_str(p["body"].as_str().unwrap()).unwrap();
        assert_eq!(body, json!({"summary":"Отпуск","start":{"date":"2026-12-23"},"end":{"date":"2026-12-25"}}));
        Some(Ok(reply(200, json!({"id":"abc","etag":"\"rev-1\""}))))
    }).await.unwrap();
    assert_eq!(create["id"], "abc");

    let error = peer
        .call(
            "google_event_update",
            json!({
                "target":{"event_id":"abc"}, "etag":"\"rev-1\"", "fields":{"title":"new title"}
            }),
            |req| {
                let p = outbound(req);
                assert_eq!(
                    p["url"],
                    "https://www.googleapis.com/calendar/v3/calendars/primary/events/abc"
                );
                assert_eq!(p["method"], "PATCH");
                assert_eq!(p["headers"]["If-Match"], "\"rev-1\"");
                assert_eq!(p["body"], r#"{"summary":"new title"}"#);
                Some(Ok(reply(412, json!({"error":"secret data from remote"}))))
            },
        )
        .await
        .unwrap_err();
    assert!(error.contains("changed since"));
    assert!(!error.contains("secret data"));

    let result = peer
        .call(
            "google_event_delete",
            json!({
                "target":{"event_id":"abc"}, "etag":"\"rev-2\""
            }),
            |req| {
                let p = outbound(req);
                assert_eq!(p["method"], "DELETE");
                assert_eq!(p["headers"]["If-Match"], "\"rev-2\"");
                Some(Ok(reply(204, Value::Null)))
            },
        )
        .await
        .unwrap();
    assert_eq!(result["deleted"], true);
}
