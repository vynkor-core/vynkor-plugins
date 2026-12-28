use super::*;
use std::{env, fs, os::unix::fs::PermissionsExt};

#[test]
fn manifest_matches() {
    let m: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
    assert_eq!(m["version"], VERSION);
    assert_eq!(
        m["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ACTIONS
    );
}

#[test]
fn links() {
    for u in [
        "https://youtu.be/abc_123-XYZ?t=1",
        "https://music.youtube.com/watch?list=x&v=abc_123-XYZ",
        "http://www.youtube.com/shorts/abc_123-XYZ",
        "https://m.youtube.com/watch?v=abc_123-XYZ&pp=x",
        "https://youtube.com/live/abc_123-XYZ",
    ] {
        assert_eq!(link(u).as_deref(), Some("abc_123-XYZ"));
    }
    for u in [
        "https://youtube.com.evil/watch?v=abc_123-XYZ",
        "https://foo.youtube.com/watch?v=abc_123-XYZ",
        "file:///abc_123-XYZ",
        "https://evil@youtu.be/abc_123-XYZ",
        "https://youtu.be/abc_123-XY!",
        "https://youtube.com/watch?v=abc_123-XYZ&v=abc_123-XYZ",
        "https://youtu.be/abc_123-XYZ/more",
    ] {
        assert_eq!(link(u), None);
    }
}

#[tokio::test]
async fn rejects_invalid_input() {
    for (action, p) in [
        ("youtube_search", json!({"query":"a","limit":0})),
        ("youtube_search", json!({"query":"a","limit":21})),
        ("youtube_play", json!({"query":"https://evil.example"})),
        (
            "youtube_play",
            json!({"query":"a","player":"browser","audio_only":true}),
        ),
        ("youtube_play", json!({"query":"a","id":"abc_123-XYZ"})),
        ("youtube_info", json!({"id":"short"})),
        (
            "youtube_transcript",
            json!({"id":"abc_123-XYZ","lang":"../../foo"}),
        ),
        (
            "youtube_transcript",
            json!({"id":"abc_123-XYZ","max_chars":0}),
        ),
    ] {
        assert!(Youtube::default()
            .handle(action, p.to_string().as_bytes())
            .await
            .unwrap_err()
            .starts_with("ERR_YOUTUBE_"));
    }
}

#[tokio::test]
async fn fake_programs() {
    let tmp = tempfile::tempdir().unwrap();
    let old = env::var_os("PATH").unwrap();
    for (name, script) in [
        (
            "yt-dlp",
            r#"
import os,sys,json
a=sys.argv
assert os.getcwd()==os.environ['HOME']==os.environ['TMPDIR']
assert os.stat('.').st_mode & 0o077 == 0
assert {'--ignore-config','--no-plugin-dirs','--no-cache-dir','--no-cookies-from-browser','--skip-download','--no-playlist'} <= set(a)
assert a[-2]=='--'
v=dict(id='abc_123-XYZ',title='Chosen',uploader='Channel',duration=42,url='file:///bad')
if a[-1].startswith('ytsearch'):
 assert a[-1] in ['ytsearch1:-hello','ytsearch20:-hello']
 print(json.dumps(dict(entries=[v,dict(id='invalid')])))
else:
 assert a[-1]=='https://www.youtube.com/watch?v=abc_123-XYZ'
 if '--write-subs' in a:
  lang=a[a.index('--sub-langs')+1]
  if lang=='ru':
   json.dump(dict(events=[dict(tStartMs=10,segs=[dict(utf8=s)]) for s in ['Привет','\n','Привет','мир']]),open('captions.ru.json3','w'))
 else:
  print(json.dumps(dict(v,description='Я'*5000,chapters=[dict(title='Start',start_time=0,end_time=42)])))
"#,
        ),
        (
            OPENER,
            r#"
import sys
assert sys.argv[-1]=='https://www.youtube.com/watch?v=abc_123-XYZ'
"#,
        ),
        (
            "mpv",
            r#"
import signal
signal.pause()
"#,
        ),
    ] {
        let path = tmp.path().join(name);
        fs::write(&path, format!("#!/usr/bin/python3\n{script}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    env::set_var("PATH", tmp.path());
    let y = Youtube::default();
    let hit = y
        .handle("youtube_search", br#"{"query":"-hello","limit":20}"#)
        .await
        .unwrap();
    assert_eq!(hit["results"].as_array().unwrap().len(), 1);
    assert_eq!(hit["results"][0]["channel"], "Channel");
    let info = y
        .handle(
            "youtube_info",
            br#"{"url":"https://youtu.be/abc_123-XYZ?list=bad"}"#,
        )
        .await
        .unwrap();
    assert_eq!(info["description"].as_str().unwrap().chars().count(), 4000);
    assert_eq!(info["chapters"][0]["title"], "Start");
    assert_eq!(
        y.handle(
            "youtube_transcript",
            br#"{"id":"abc_123-XYZ","lang":"ru","max_chars":8}"#
        )
        .await
        .unwrap(),
        json!({"text":"Привет м","truncated":true})
    );
    assert_eq!(
        y.handle("youtube_transcript", br#"{"id":"abc_123-XYZ"}"#)
            .await
            .unwrap_err(),
        NO_CAPTIONS
    );
    let hit = y
        .handle("youtube_play", br#"{"query":"-hello","audio_only":true}"#)
        .await
        .unwrap();
    assert_eq!(hit["player"], "mpv");
    assert_eq!(hit["title"], "Chosen");
    assert_eq!(hit["url"], "https://www.youtube.com/watch?v=abc_123-XYZ");
    let other = Youtube::default();
    assert_eq!(
        other.handle("youtube_stop", b"{}").await.unwrap()["stopped"],
        false
    );
    for expected in [true, false] {
        assert_eq!(
            y.handle("youtube_stop", b"{}").await.unwrap()["stopped"],
            expected
        );
    }
    fs::remove_file(tmp.path().join("mpv")).unwrap();
    assert_eq!(
        y.handle("youtube_play", br#"{"id":"abc_123-XYZ"}"#)
            .await
            .unwrap()["player"],
        "browser"
    );
    fs::remove_file(tmp.path().join("yt-dlp")).unwrap();
    assert!(y
        .handle("youtube_search", br#"{"query":"test"}"#)
        .await
        .unwrap_err()
        .contains("yt-dlp"));
    env::set_var("PATH", old);
}

#[test]
fn rolling_captions() {
    let data = json!({"events":[
    {"segs":[{"utf8":"one"}]},
    {"segs":[{"utf8":"one "},{"utf8":"two"}]},
    {"segs":[{"utf8":"one two\nthree"}]}
    ]});
    assert_eq!(transcript(&data, 100).unwrap()["text"], "one two three");
    assert!(transcript(&json!({"events":[]}), 100).is_err());
}
