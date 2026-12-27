use super::*;
use rusqlite::Connection;
use std::os::unix::fs::symlink;

fn setup() -> (tempfile::TempDir, Config) {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("data");
    fs::create_dir(&src).unwrap();
    let cfg = Config::parse(
        src.to_str().unwrap(),
        t.path().join("backups").to_str().unwrap(),
        "1",
        "1",
    )
    .unwrap();
    (t, cfg)
}
#[test]
fn config_and_id_rejections() {
    let (_t, c) = setup();
    let src = c.sources[0].to_str().unwrap();
    for (s, d) in [
        ("", src),
        ("relative", src),
        (src, "relative"),
        (src, src),
        (src, &format!("{src}/child")),
        (src, c.dir.parent().unwrap().to_str().unwrap()),
    ] {
        assert!(Config::parse(s, d, "1", "0").is_err());
    }
    for id in [
        "../manual-1",
        "manual-1/../../x",
        "/tmp/foo",
        "auto-01",
        "auto--1",
    ] {
        assert!(c
            .run("backup_delete", json!({"id":id}).to_string().as_bytes(), 0)
            .is_err());
    }
    assert!(c.run("backup_extract", b"{}", 0).is_err());
}
#[test]
fn live_database_and_links() -> Result<()> {
    let (_t, c) = setup();
    let root = &c.sources[0];
    let db = Connection::open(root.join("memory"))?;
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE notes(v); INSERT INTO notes VALUES(42); BEGIN; INSERT INTO notes VALUES(99);")?;
    let long = "x".repeat(150);
    fs::write(root.join(&long), "text")?;
    fs::create_dir(root.join("empty"))?;
    fs::write(root.join("other-journal"), "skip")?;
    symlink("/outside", root.join("link"))?;
    symlink(".././target", root.join("relative"))?;
    symlink("z".repeat(180), root.join("longlink"))?;
    let v = c.run("backup_create", r#"{"label":"昨日"}"#.as_bytes(), 5)?;
    assert_eq!(v["ok"], true);
    assert_eq!(v["snapshot"]["label"], "昨日");
    let args = br#"{"id":"manual-5"}"#;
    assert_eq!(c.run("backup_verify", args, 6)?["ok"], true);
    let out = c.run("backup_extract", args, 7)?;
    let dest = Path::new(out["directory"].as_str().unwrap()).join("source-0");
    assert_eq!(fs::read_to_string(dest.join(long))?, "text");
    assert!(dest.join("empty").is_dir());
    for name in [
        "memory-wal",
        "memory-shm",
        "other-journal",
        "link",
        "relative",
    ] {
        assert!(dest.join(name).symlink_metadata().is_err());
    }
    for (path, mode) in [
        (&dest, 0o700),
        (&c.dir, 0o700),
        (&dest.join("memory"), 0o600),
        (&c.dir.join("manual-5.tar.gz"), 0o600),
    ] {
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, mode);
    }
    let copy = Connection::open(dest.join("memory"))?;
    assert_eq!(
        copy.query_row("SELECT sum(v) FROM notes", [], |r| r.get::<_, i32>(0))?,
        42
    );
    Ok(())
}
#[test]
fn retention_downtime_and_incomplete() -> Result<()> {
    let (_t, mut c) = setup();
    c.create(1, false, None)?;
    assert!(c.due(2)?);
    c.create(2, true, None)?;
    assert!(!c.due(3)?);
    assert!(c.due(50000000)?);
    c.create(50000000, true, None)?;
    assert!(!c.due(50000000)?);
    assert_eq!(c.ids()?, ["auto-50000000", "manual-1"]);
    c.every_ms = 0;
    assert!(!c.due(u64::MAX)?);
    fs::write(c.sources[0].join("bad"), b"SQLite format 3\0not sqlite")?;
    let r = c.create(50000001, true, None)?;
    assert_eq!(r["ok"], false);
    assert_eq!(r["snapshot"]["failed"], json!(["source-0/bad"]));
    assert_eq!(
        c.run("backup_list", b"{}", 0)?["snapshots"][0]["incomplete"],
        true
    );
    // Repeated failures keep the last complete copy and do not pile up.
    c.create(50000002, true, None)?;
    assert_eq!(c.ids()?, ["auto-50000002", "auto-50000000", "manual-1"]);
    let args = br#"{"id":"manual-1"}"#;
    assert_eq!(c.run("backup_delete", args, 0)?["deleted"], true);
    assert_eq!(c.run("backup_delete", args, 0)?["deleted"], false);
    Ok(())
}

#[tokio::test]
async fn event_over_fake_kernel() {
    use vynkor_sdk::proto::envelope;
    let (_t, mut c) = setup();
    c.every_ms = 0;
    let (client, mut peer) = vynkor_plugin_runtime::testing::pair();
    tokio::spawn(async move { serve(client, Ok(c)).await.unwrap() });
    assert_eq!(peer.accept_registration().await.plugin_id, "backup");
    let r = peer
        .call("backup_create", json!({}), |_| None)
        .await
        .unwrap();
    assert_eq!(r["ok"], true);
    let event = peer
        .take_other()
        .into_iter()
        .find_map(|e| match e.payload {
            Some(envelope::Payload::EventPublish(p)) => Some(p),
            _ => None,
        })
        .unwrap();
    assert_eq!(event.event_type, "plugin.backup.finished");
    assert_eq!(
        serde_json::from_slice::<Value>(&event.payload_json).unwrap(),
        json!({"ok":true})
    );
}
