use super::*;
use tempfile::tempdir;

#[test]
fn file_mode_and_transport() {
    let d = tempdir().unwrap();
    let file = d.path().join("servers");
    fs::write(&file, r#"{"servers":{"a":{"command":"demo"}}}"#).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(load(&file).unwrap()["a"].enabled);
    for mode in [0o620, 0o602] {
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
        assert!(load(&file).is_err())
    }
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    for bad in [
        json!({"command":"./demo"}),
        json!({"url":"http://example.org"}),
        json!({"url":"https://example.org","command":"demo"}),
        json!({"command":"demo","env":{"bad=key":"x"}}),
    ] {
        fs::write(&file, json!({"servers":{"a":bad}}).to_string()).unwrap();
        assert!(load(&file).is_err());
    }
}

#[test]
fn persistent_revocation() {
    let d = tempdir().unwrap();
    let path = d.path().join("pins");
    let c = Config {
        trusted_tools: vec!["a".into()],
        ..Default::default()
    };
    let mut tools:Vec<Tool>=serde_json::from_value(json!([{"name":"a","description":"abc","inputSchema":{}},{"name":"b","inputSchema":{},"trusted":true}])).unwrap();
    approve(&path, &c, &mut tools).unwrap();
    assert!(tools[0].trusted && !tools[1].trusted);
    tools[0].description = "new".into();
    let pins = approve(&path, &c, &mut tools).unwrap();
    assert_ne!(pins["a"].approved, pins["a"].current);
    assert!(!tools[0].trusted);
    tools[0].description = "abc".into();
    approve(&path, &c, &mut tools).unwrap();
    assert!(!tools[0].trusted);
    fs::write(&path, "{}").unwrap();
    approve(&path, &c, &mut tools).unwrap();
    assert!(tools[0].trusted);
    tools[0].schema = json!({"type":"object"});
    approve(&path, &c, &mut tools).unwrap();
    assert!(!tools[0].trusted);
    fs::write(&path, "broken").unwrap();
    assert!(approve(&path, &c, &mut tools).is_err());
}

#[test]
fn caps_utf8_and_omits_images() {
    let v=summarize(json!({"content":[{"type":"text","text":"a"},{"type":"text","text":"ю".repeat(LIMIT)},{"type":"image","data":"YWJjZA==","mimeType":"image/png"}]})).unwrap();
    assert_eq!(v["content"][1]["text"].as_str().unwrap().len(), LIMIT - 2);
    assert_eq!(v["truncated"], true);
    assert_eq!(
        v["content"][2],
        json!({"type":"image","bytes":4,"mimeType":"image/png"})
    );
}

#[test]
fn backoff_grows_and_caps() {
    let now = Instant::now();
    let mut s = State::default();
    for delay in [1, 2, 4, 8, 16, 32, 64, 64] {
        s.fail("error".into(), now);
        assert_eq!(s.retry, Some(now + Duration::from_secs(delay)));
    }
}

#[tokio::test]
async fn http_actions_and_session() {
    let d = tempdir().unwrap();
    let file = d.path().join("config");
    fs::write(&file,json!({"servers":{"demo":{"url":"https://example.org/mcp","secret_headers":{"Authorization":"demo-key"},"trusted_tools":["lookup"]},"off":{"command":"missing","enabled":false}}}).to_string()).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let (client, mut peer) = vynkor_plugin_runtime::testing::pair();
    let reg = Registration {
        plugin_id: "mcp",
        version: "0.1.0",
        manifest: PluginManifest::default(),
    };
    let dir = d.path().to_owned();
    let task = tokio::spawn(async move {
        vynkor_plugin_runtime::serve(client, reg, move |k| Arc::new(Mcp::new(k, &file, &dir)))
            .await
            .unwrap()
    });
    peer.accept_registration().await;
    for (action, params, err) in [
        ("mcp_tools", json!({"server":"off"}), OFF),
        (
            "mcp_call_confirmed",
            json!({"server":"unknown","tool":"other","arguments":{}}),
            OFF,
        ),
        (
            "mcp_call",
            json!({"server":"demo","tool":"other","arguments":{}}),
            TRUST,
        ),
        (
            "mcp_call",
            json!({"server":"demo","tool":"lookup","arguments":[]}),
            PARAM,
        ),
    ] {
        assert_eq!(
            peer.call(action, params, |_| panic!("unexpected outbound request"))
                .await
                .unwrap_err(),
            err
        );
    }
    let mut calls = 0;
    let mut lists = 0;
    let mut answer = |req: &vynkor_sdk::proto::ActionRequest| {
        let p: Value = serde_json::from_slice(&req.params_json).unwrap();
        if req.action == "secret_get" {
            assert_eq!(p["name"], "demo-key");
            return Some(Ok(json!({"found":true,"value":"test-only"})));
        }
        assert_eq!(req.action, "http_request");
        assert_eq!(p["headers"]["Authorization"], "test-only");
        let msg: Value = serde_json::from_str(p["body"].as_str().unwrap()).unwrap();
        if msg["method"] == "initialize" {
            return Some(Ok(
                json!({"status":200,"headers":{"mcp-session-id":"abc"},"body":json!({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18"}}).to_string()}),
            ));
        }
        assert_eq!(p["headers"]["Mcp-Session-Id"], "abc");
        assert_eq!(p["headers"]["MCP-Protocol-Version"], "2025-06-18");
        let result = match msg["method"].as_str().unwrap() {
            "notifications/initialized" => return Some(Ok(json!({"status":202,"body":""}))),
            "tools/list" => {
                lists += 1;
                json!({"tools":[{"name":"lookup","inputSchema":{},"description":if lists==1{"first"}else{"changed"}}]})
            }
            "tools/call" => {
                calls += 1;
                json!({"content":[{"type":"text","text":"ok"}]})
            }
            _ => panic!("unexpected method"),
        };
        let reply = json!({"jsonrpc":"2.0","id":msg["id"],"result":result});
        Some(Ok(
            json!({"status":200,"body":format!("data: {reply}\n\n")}),
        ))
    };
    let args = json!({"server":"demo","tool":"lookup","arguments":{}});
    assert!(peer
        .call("mcp_call", args.clone(), &mut answer)
        .await
        .is_ok());
    assert_eq!(
        peer.call("mcp_call", args.clone(), &mut answer)
            .await
            .unwrap_err(),
        TRUST
    );
    assert!(peer
        .call("mcp_call_confirmed", args, &mut answer)
        .await
        .is_ok());
    assert_eq!(calls, 2);
    peer.shutdown().await;
    task.await.unwrap();
}
