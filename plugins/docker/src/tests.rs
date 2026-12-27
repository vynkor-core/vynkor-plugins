use super::*;
use std::os::unix::fs::PermissionsExt;

fn fake(allowed: &str) -> (tempfile::TempDir, Docker) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fake");
    std::fs::write(
        &path,
        r#"#!/usr/bin/env python3
import sys
a=sys.argv[1:]
cid='a'*64
if a[0]=='ps':
    assert a[1:3]==['--no-trunc','--format']
    assert 'com.docker.compose.project' in a[3]
    print(cid+'|web|nginx|running|Up 2 hours (healthy)|80/tcp|"Home"')
    if '--all' in a:
        print('b'*64+'|db|postgres|exited|Exited (0)||""')
elif a[0]=='logs':
    assert a[1:] in (['--tail','100','--',cid],['--tail','1000','--since','5m','--',cid])
    print('\033[32mok\033[0m')
    print('password=hunter2',file=sys.stderr)
elif a[0] in ('start','restart','stop'):
    assert a[1:]==['--',cid]
elif a[0]=='stats':
    assert a[1:] in (['--no-stream'],['--no-stream','--',cid])
    print('CPU 5%')
elif a==['system','df']:
    print('Images 2GB')
elif a==['large']:
    print('x'*600000)
elif a!=['version']:
    sys.exit('sensitive diagnostic')
"#,
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    (
        dir,
        Docker {
            binary: Ok(path.to_str().unwrap().into()),
            allowed: allowed.into(),
        },
    )
}

#[tokio::test]
async fn reads() {
    let (_dir, d) = fake("");
    assert_eq!(d.handle("docker_status", b"{}").await.unwrap()["ok"], true);
    let list = d
        .handle("container_list", br#"{"query":"home"}"#)
        .await
        .unwrap();
    let web = &list["containers"][0];
    assert_eq!(web["health"], "healthy");
    assert_eq!(web["uptime"], "2 hours");
    assert_eq!(web["ports"], "80/tcp");
    let all = d
        .handle("container_list", br#"{"all":true}"#)
        .await
        .unwrap();
    assert_eq!(all["containers"][1]["state"], "exited");
    for p in [
        json!({"name":"web"}),
        json!({"name":"web","lines":1000,"since_minutes":5}),
    ] {
        assert_eq!(
            d.handle("container_logs", p.to_string().as_bytes())
                .await
                .unwrap()["logs"],
            "ok\n[REDACTED]"
        );
    }
    for p in [json!({}), json!({"name":"web"})] {
        assert_eq!(
            d.handle("container_stats", p.to_string().as_bytes())
                .await
                .unwrap()["stats"],
            "CPU 5%"
        );
    }
    assert_eq!(
        d.handle("docker_disk", b"{}").await.unwrap()["usage"],
        "Images 2GB"
    );
}

#[tokio::test]
async fn controls() {
    let (_dir, mut d) = fake("");
    let id = json!({"name":"a".repeat(64)}).to_string();
    for action in ["container_start", "container_stop", "container_restart"] {
        d.allowed.clear();
        assert!(d
            .handle(action, id.as_bytes())
            .await
            .unwrap_err()
            .starts_with("ERR_DOCKER_DENIED"));
        d.allowed = "db, web ".into();
        assert_eq!(
            d.handle(action, id.as_bytes()).await.unwrap()["name"],
            "web"
        );
    }
    d.allowed = "*".into();
    d.handle("container_stop", br#"{"name":"web"}"#)
        .await
        .unwrap();
    for name in ["we", "aaaaaaaaaaaa", "--help", "web;id"] {
        assert!(d
            .handle(
                "container_restart",
                json!({"name":name}).to_string().as_bytes()
            )
            .await
            .unwrap_err()
            .starts_with("ERR_DOCKER_TARGET"))
    }
}

#[tokio::test]
async fn errors() {
    let (_dir, d) = fake("*");
    for p in [
        json!({"name":"web","lines":0}),
        json!({"name":"web","lines":1001}),
        json!({"name":"web","since_minutes":0}),
        json!({}),
        json!({"name":3}),
    ] {
        assert!(d
            .handle("container_logs", p.to_string().as_bytes())
            .await
            .is_err());
    }
    assert!(d.handle("container_exec", b"{}").await.is_err());
    let bin = d.binary.unwrap();
    assert!(cli::run(&bin, &["large"])
        .await
        .unwrap_err()
        .starts_with("ERR_DOCKER_LIMIT"));
    assert!(!cli::run(&bin, &["fail"])
        .await
        .unwrap_err()
        .contains("sensitive"));
    assert!(cli::run("/missing/docker", &["version"])
        .await
        .unwrap_err()
        .contains("/missing/docker"));
    assert!(cli::binary("bash").is_err());
    assert!(parse("--help|web|image|running|Up||\"\"").is_err());
}

#[test]
fn sanitize() {
    assert_eq!(
        clean("-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----\nok"),
        "[REDACTED]\n[REDACTED]\n[REDACTED]\nok"
    );
    for s in [
        "Authorization: Bearer abc",
        "api_key: xyz",
        "to\x1b[31mken=abc",
        "https://user:pass@host",
        "secret=abc",
    ] {
        assert_eq!(clean(s), "[REDACTED]");
    }
    assert_eq!(clean("привет\x1b]0;title\x07!"), "привет!");
}

#[test]
fn manifest() {
    let m: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
    assert_eq!(m["version"], VERSION);
    let specs = vynkor_plugin_manifest::specs_from_manifest(&m);
    assert_eq!(
        specs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ACTIONS
    );
    for s in specs {
        assert_eq!(
            s.requires_confirmation,
            matches!(s.name.as_str(), "container_stop" | "container_restart")
        )
    }
}
