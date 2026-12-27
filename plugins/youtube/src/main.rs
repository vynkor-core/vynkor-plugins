use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;
use url::Url;
use vynkor_plugin_runtime::{Handler, Registration};
use vynkor_sdk::{proto::PluginManifest, VynkorClient, VynkorError};

mod programs;
use programs::{extract, installed, Playback, OPENER};

const ACTIONS: [&str; 6] = [
    "youtube_status",
    "youtube_search",
    "youtube_info",
    "youtube_transcript",
    "youtube_play",
    "youtube_stop",
];
const VERSION: &str = env!("CARGO_PKG_VERSION");
const INVALID: &str = "ERR_YOUTUBE_INPUT: provide one YouTube video URL or 11-character id";
const BAD_DATA: &str = "ERR_YOUTUBE_DATA: invalid metadata, update yt-dlp and retry";
const NO_CAPTIONS: &str = "ERR_YOUTUBE_CAPTIONS: try another caption language or video";
type Reply = Result<Value, String>;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Params {
    url: Option<String>,
    id: Option<String>,
    query: Option<String>,
    limit: Option<usize>,
    lang: Option<String>,
    max_chars: Option<usize>,
    player: Option<String>,
    audio_only: bool,
}

fn valid(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn link(s: &str) -> Option<String> {
    let u = Url::parse(s).ok()?;
    if !matches!(u.scheme(), "http" | "https")
        || !u.username().is_empty()
        || u.password().is_some()
        || u.port().is_some()
    {
        return None;
    }
    let path = u.path().trim_start_matches('/');
    let id = match u.host_str()? {
        "youtu.be" => path.to_owned(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" => {
            if path == "watch" {
                let mut ids = u.query_pairs().filter(|(k, _)| k == "v");
                let id = ids.next()?.1.into_owned();
                if ids.next().is_some() {
                    return None;
                }
                id
            } else {
                let (kind, id) = path.split_once('/')?;
                if !matches!(kind, "shorts" | "embed" | "live") {
                    return None;
                }
                id.to_owned()
            }
        }
        _ => return None,
    };
    valid(&id).then_some(id)
}

fn target(p: &Params) -> Result<String, String> {
    match (&p.url, &p.id, &p.query) {
        (Some(url), None, None) => link(url),
        (None, Some(id), None) if valid(id) => Some(id.clone()),
        _ => None,
    }
    .ok_or_else(|| INVALID.into())
}

fn video(id: &str) -> Value {
    json!({"id":id,"url":format!("https://www.youtube.com/watch?v={id}")})
}
fn summary(v: &Value, id: &str) -> Value {
    let mut item = video(id);
    item["title"] = json!(v["title"].as_str());
    item["channel"] = json!(v["channel"].as_str().or_else(|| v["uploader"].as_str()));
    item["duration"] = json!(v["duration"].as_number());
    item
}

async fn search(p: &Params, n: usize) -> Result<Vec<Value>, String> {
    let q = p.query.as_deref().unwrap_or_default().trim();
    if q.is_empty()
        || q.len() > 2048
        || q.contains(['\0', '\n', '\r'])
        || q.contains("://")
        || p.id.is_some()
        || p.url.is_some()
        || !(1..=20).contains(&n)
    {
        return Err("ERR_YOUTUBE_SEARCH: use a text query and limit 1..20".into());
    }
    let data = extract(&format!("ytsearch{n}:{q}"), true, None).await?;
    Ok(data["entries"]
        .as_array()
        .ok_or(BAD_DATA)?
        .iter()
        .filter_map(|v| {
            let id = v["id"].as_str()?;
            valid(id).then(|| summary(v, id))
        })
        .take(n)
        .collect())
}

fn transcript(data: &Value, max: usize) -> Reply {
    let mut lines: Vec<String> = vec![];
    for event in data["events"].as_array().ok_or(NO_CAPTIONS)? {
        let Some(segs) = event["segs"].as_array() else {
            continue;
        };
        let line: String = segs.iter().filter_map(|s| s["utf8"].as_str()).collect();
        for row in line.lines() {
            let row = row.split_whitespace().collect::<Vec<_>>().join(" ");
            if row.is_empty() || lines.last() == Some(&row) {
                continue;
            }
            // Rolling cues sometimes repeat the previous cue and append words.
            if let Some(last) = lines.last_mut() {
                if row
                    .strip_prefix(last.as_str())
                    .is_some_and(|tail| tail.starts_with(' '))
                {
                    *last = row;
                    continue;
                }
            }
            lines.push(row);
        }
    }
    if lines.is_empty() {
        return Err(NO_CAPTIONS.into());
    }
    let text = lines.join(" ");
    Ok(
        json!({"text":text.chars().take(max).collect::<String>(),"truncated":text.chars().count()>max}),
    )
}

#[derive(Default)]
struct Youtube {
    playing: Mutex<Option<Playback>>,
}

#[async_trait::async_trait]
impl Handler for Youtube {
    async fn handle(&self, action: &str, params: &[u8]) -> Reply {
        let p: Params = if params.is_empty() {
            Params::default()
        } else {
            serde_json::from_slice(params)
                .map_err(|_| "ERR_YOUTUBE_INPUT: check field names and types")?
        };
        match action {
            "youtube_status" => {
                let yt = installed("yt-dlp");
                let mpv = installed("mpv");
                let browser = installed(OPENER);
                Ok(json!({
                    "version": VERSION, "ok": yt && (mpv || browser),
                    "mpv": mpv, "browser": browser,
                    "checks": [
                        {"name":"yt-dlp", "ok":yt, "detail":if yt {""} else {"Install yt-dlp"}},
                        {"name":"player", "ok":mpv || browser,
                         "detail":if mpv || browser {String::new()} else {format!("Install mpv or {OPENER}")}}
                    ]
                }))
            }
            "youtube_search" => Ok(json!({"results":search(&p,p.limit.unwrap_or(5)).await?})),
            "youtube_info" | "youtube_transcript" => {
                let id = target(&p)?;
                let url = format!("https://www.youtube.com/watch?v={id}");
                if action == "youtube_transcript" {
                    let lang = p.lang.as_deref().unwrap_or("en");
                    let max = p.max_chars.unwrap_or(12000);
                    if !(1..=50000).contains(&max)
                        || lang == "all"
                        || lang.len() > 35
                        || !lang
                            .split('-')
                            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
                    {
                        return Err("ERR_YOUTUBE_INPUT: use a language code like en or pt-BR and max_chars 1..50000".into());
                    }
                    return transcript(&extract(&url, false, Some(lang)).await?, max);
                }
                let data = extract(&url, false, None).await?;
                if data["id"] != id {
                    return Err(BAD_DATA.into());
                }
                let mut item = summary(&data, &id);
                item["description"] = json!(data["description"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(4000)
                    .collect::<String>());
                let chapters = data["chapters"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| {
                        json!({
                            "title": c["title"].as_str(),
                            "start_time": c["start_time"].as_number(),
                            "end_time": c["end_time"].as_number()
                        })
                    })
                    .collect::<Vec<_>>();
                item["chapters"] = Value::Array(chapters);
                Ok(item)
            }
            "youtube_play" => {
                let player = match p.player.as_deref().unwrap_or("auto") {
                    "auto" if !p.audio_only && !(installed("mpv") && installed("yt-dlp")) => {
                        "browser"
                    }
                    "auto" | "mpv" => "mpv",
                    "browser" if !p.audio_only => "browser",
                    _ => return Err(
                        "ERR_YOUTUBE_PLAYER: choose auto, mpv or browser. Audio only requires mpv"
                            .into(),
                    ),
                };
                let mut item = if p.query.is_some() {
                    search(&p, 1)
                        .await?
                        .into_iter()
                        .next()
                        .ok_or("ERR_YOUTUBE_EMPTY: try another query")?
                } else {
                    video(&target(&p)?)
                };
                let url = item["url"].as_str().ok_or(BAD_DATA)?;
                if player == "browser" {
                    programs::open(url).await?
                } else {
                    let mut current = self.playing.lock().await;
                    let next = Playback::start(url, p.audio_only)?;
                    if let Some(old) = current.replace(next) {
                        old.stop().await;
                    }
                }
                item["player"] = json!(player);
                item["audio_only"] = json!(p.audio_only);
                Ok(item)
            }
            "youtube_stop" => {
                let stopped = match self.playing.lock().await.take() {
                    Some(old) => old.stop().await,
                    None => false,
                };
                Ok(json!({"stopped":stopped}))
            }
            _ => Err("ERR_YOUTUBE_ACTION: select a declared YouTube action".into()),
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let reg = Registration {
        plugin_id: "youtube",
        version: VERSION,
        manifest: PluginManifest {
            permissions: vec!["PERMISSION_NETWORK".into()],
            actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
            action_specs: vynkor_plugin_manifest::action_specs(),
            ..Default::default()
        },
    };
    vynkor_plugin_runtime::serve(VynkorClient::connect_from_env().await?, reg, |_| {
        Arc::new(Youtube::default())
    })
    .await?
    .exit()
}

#[cfg(test)]
mod tests;
