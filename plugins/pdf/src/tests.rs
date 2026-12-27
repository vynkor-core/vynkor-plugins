use super::*;
#[test]
fn ranges() {
    assert_eq!(pages(Some(&json!("1-3,7")), 7).unwrap(), [1, 2, 3, 7]);
    for s in ["", "0", "3-2", "1,1", "1-8", "1,,3", "../1"] {
        assert!(pages(Some(&json!(s)), 7).is_err())
    }
}
#[test]
fn confinement_and_publication() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let path = root.path().join("alias");
    std::os::unix::fs::symlink(outside.path(), &path).unwrap();
    let mut pdf = Pdf {
        roots: vec![],
        start: Instant::now(),
    };
    assert!(pdf.resolve(root.path()).is_err());
    pdf.roots.push(root.path().canonicalize().unwrap());
    assert!(pdf.resolve(&path).is_err());
    assert!(pdf.resolve(&root.path().join("..")).is_err());
    assert!(pdf.resolve(Path::new("relative")).is_err());
    let src = root.path().join("src");
    let dest = root.path().join("dest");
    fs::write(&src, "first").unwrap();
    publish(&src, &dest).unwrap();
    fs::write(&src, "second").unwrap();
    assert!(publish(&src, &dest).is_err());
    assert_eq!(fs::read_to_string(dest).unwrap(), "first");
}
#[tokio::test]
async fn fake_info() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let script = d.join("pdfinfo");
    fs::write(
        &script,
        "#!/usr/bin/python3\nprint('Title: example\\nPages: 3\\nEncrypted: yes')",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(d.join("a"), "abc").unwrap();
    let data = read_info(d, "a", script.to_str().unwrap()).await.unwrap();
    assert_eq!(
        data,
        json!({"title":"example","size":3,"pages":3,"encrypted":true})
    );
    assert!(run(d, "nonexistent-pdf-test-command", &[])
        .await
        .unwrap_err()
        .contains("nonexistent-pdf-test-command"));
}
#[tokio::test]
#[ignore = "requires Poppler and Ghostscript"]
async fn local_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let pdf = Pdf {
        roots: vec![d.canonicalize().unwrap()],
        start: Instant::now(),
    };
    let p = d.join("a.pdf");
    let jpg = d.join("sample.jpg");
    fs::write(&jpg, include_bytes!("../tests/sample.jpg")).unwrap();
    pdf.execute("images_to_pdf", &json!({"paths":[jpg,jpg],"output":p}))
        .await
        .unwrap();
    assert_eq!(
        pdf.execute("pdf_info", &json!({"path":p})).await.unwrap()["pages"],
        2
    );
    for (a, v) in [
        (
            "pdf_split",
            json!({"path":p,"pages":"2","output":d.join("split.pdf")}),
        ),
        (
            "pdf_merge",
            json!({"paths":[p,p],"output":d.join("merge.pdf")}),
        ),
        (
            "pdf_compress",
            json!({"path":p,"quality":"ebook","output":d.join("small.pdf")}),
        ),
        (
            "pdf_to_images",
            json!({"path":p,"output_dir":d,"format":"png"}),
        ),
        ("pdf_text", json!({"path":p})),
    ] {
        pdf.execute(a, &v).await.unwrap();
    }
}
#[tokio::test]
#[ignore = "requires LibreOffice and Poppler"]
async fn office() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let pdf = Pdf {
        roots: vec![d.canonicalize().unwrap()],
        start: Instant::now(),
    };
    let txt = d.join("test.txt");
    fs::write(&txt, "hello").unwrap();
    pdf.execute(
        "document_to_pdf",
        &json!({"path":txt,"output":d.join("office.pdf")}),
    )
    .await
    .unwrap();
}
#[cfg(target_os = "linux")]
#[tokio::test]
async fn giving_up_also_stops_what_the_tool_started() {
    let tmp = tempfile::tempdir().unwrap();
    let args = ["-c", "sleep 60 & echo $! > pid; wait"];
    let run = run(tmp.path(), "sh", &args);
    assert!(timeout(Duration::from_millis(500), run).await.is_err());
    let pid = fs::read_to_string(tmp.path().join("pid")).unwrap();
    let stat = PathBuf::from(format!("/proc/{}/stat", pid.trim()));
    for _ in 0..50 {
        // Gone, or dead and waiting for init to collect it.
        if fs::read_to_string(&stat).map_or(true, |s| s.contains(") Z ")) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the helper process is still running");
}
#[tokio::test]
async fn rejects_invalid_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let pdf = Pdf {
        roots: vec![d.canonicalize().unwrap()],
        start: Instant::now(),
    };
    let p = d.join("bad.exe");
    fs::write(&p, [255, 216, 255, 192, 255]).unwrap();
    for (a, v) in [
        ("pdf_merge", json!({"paths":[p]})),
        (
            "images_to_pdf",
            json!({"paths":[p],"output":d.join("out.pdf")}),
        ),
        (
            "document_to_pdf",
            json!({"path":p,"output":d.join("out.pdf")}),
        ),
    ] {
        assert!(pdf
            .execute(a, &v)
            .await
            .unwrap_err()
            .starts_with("ERR_PDF_"));
    }
    assert!(!d.join("out.pdf").exists());
    for dpi in [71, 301] {
        assert!(number(&json!({"dpi":dpi}), "dpi", 150, 72, 300).is_err());
    }
}
