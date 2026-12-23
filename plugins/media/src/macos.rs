//! Players on macOS: Music and Spotify, through their AppleScript
//! dictionaries. They answer under the same names as on Linux
//! (`org.mpris.MediaPlayer2.spotify`), so callers need not know the system.
//!
//! Browsers and other apps are not covered: the system-wide "now playing"
//! interface has been closed to other programs since macOS 15.4. macOS also
//! has no per-application volume.

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use tokio::process::Command;
use zvariant::{OwnedValue, Value};

use crate::mpris::MprisBackend;

const PREFIX: &str = "org.mpris.MediaPlayer2.";
/// Generous: the first call waits for the user to answer macOS's question.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Between fields; never part of a title.
const SEPARATOR: char = '\u{1f}';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum App {
    Music,
    Spotify,
}

impl App {
    const ALL: [App; 2] = [App::Music, App::Spotify];

    fn name(self) -> &'static str {
        match self {
            App::Music => "Music",
            App::Spotify => "Spotify",
        }
    }

    fn player(self) -> String {
        format!("{PREFIX}{}", self.name().to_lowercase())
    }

    fn of(player: &str) -> Result<App, String> {
        App::ALL
            .into_iter()
            .find(|a| a.player() == player)
            .ok_or_else(|| format!("ERR_MEDIA_PLAYER_NOT_FOUND: '{player}'"))
    }
}

/// The handler every script runs in. A text argument arrives in `argv`,
/// never inside the script, so it cannot be read as code.
fn script(app: App, body: &str) -> String {
    format!(
        "on run argv\ntell application \"{}\"\n{body}\nend tell\nend run",
        app.name()
    )
}

/// osascript's complaint to the plugin's error codes.
fn explain(app: App, stderr: &str) -> String {
    let name = app.name();
    if stderr.contains("-1743") {
        format!(
            "ERR_MEDIA_PERMISSION_DENIED: macOS has not allowed Vynkor to control {name}: open \
             System Settings > Privacy & Security > Automation, switch {name} on under Vynkor \
             and try again"
        )
    } else if stderr.contains("-1728") {
        // "can't get current track"
        format!("ERR_MEDIA_NO_TRACK: {name} has no track loaded")
    } else if stderr.contains("-600") {
        format!("ERR_MEDIA_PLAYER_VANISHED: {name} is not running")
    } else {
        format!("ERR_MEDIA_PLAYER_VANISHED: {name}: {}", stderr.trim())
    }
}

async fn output(program: &str, args: &[&str]) -> Result<std::process::Output, String> {
    tokio::time::timeout(
        TIMEOUT,
        Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| format!("ERR_MEDIA_PLAYER_VANISHED: {program} timed out"))?
    .map_err(|e| format!("ERR_MEDIA_PLAYER_VANISHED: {program}: {e}"))
}

/// Telling an application anything starts it, so this comes first.
async fn running(app: App) -> bool {
    output("/usr/bin/pgrep", &["-x", app.name()])
        .await
        .is_ok_and(|o| o.status.success())
}

async fn tell(app: App, body: &str, arg: Option<&str>) -> Result<String, String> {
    if !running(app).await {
        return Err(explain(app, "-600"));
    }
    let script = script(app, body);
    let mut args = vec!["-e", script.as_str()];
    if let Some(a) = arg {
        args.extend(["--", a]);
    }
    let out = output("/usr/bin/osascript", &args).await.map_err(|e| {
        if !e.ends_with("timed out") {
            return e;
        }
        // the usual reason: macOS shows its question and nobody has answered
        format!(
            "ERR_MEDIA_PLAYER_VANISHED: {0} did not answer. If macOS asks whether Vynkor may \
             control {0}, answer it and try again",
            app.name()
        )
    })?;
    if !out.status.success() {
        return Err(explain(app, &String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .trim_end_matches('\n')
        .to_string())
}

async fn number(app: App, body: &str) -> Result<i64, String> {
    let said = tell(app, body, None).await?;
    said.trim()
        .parse()
        .map_err(|_| format!("ERR_MEDIA_PLAYER_VANISHED: {}: '{said}'", app.name()))
}

fn position_script(position_us: i64) -> String {
    // integers only: a decimal point is a comma in half of the world
    format!(
        "set player position to ({} / 1000)",
        position_us.max(0) / 1000
    )
}

fn metadata_script(app: App) -> String {
    // Spotify counts milliseconds, Music seconds
    let (length, art) = match app {
        App::Spotify => ("(duration of t) as integer", "artwork url of t"),
        App::Music => ("((duration of t) * 1000) as integer", "\"\""),
    };
    format!(
        "set t to current track\nset s to character id 31\nset len to \"\"\ntry\n\
         set len to {length}\nend try\n\
         return (name of t) & s & (artist of t) & s & (album of t) & s & len & s & \
         ((id of t) as text) & s & {art}"
    )
}

fn parse_track(app: App, text: &str) -> HashMap<String, OwnedValue> {
    let mut out = HashMap::new();
    let fields: Vec<&str> = text.split(SEPARATOR).collect();
    let mut put = |key: &str, value: Value<'_>| {
        if let Ok(v) = OwnedValue::try_from(value) {
            out.insert(key.to_string(), v);
        }
    };
    let field = |i: usize| {
        fields
            .get(i)
            .map(|f| f.trim())
            .filter(|f| !f.is_empty() && *f != "missing value")
    };
    if let Some(title) = field(0) {
        put("xesam:title", Value::new(title));
    }
    if let Some(artist) = field(1) {
        put("xesam:artist", Value::new(vec![artist.to_string()]));
    }
    if let Some(album) = field(2) {
        put("xesam:album", Value::new(album));
    }
    if let Some(ms) = field(3).and_then(|f| f.parse::<i64>().ok()) {
        put("mpris:length", Value::new(ms * 1000));
    }
    if let Some(id) = field(4) {
        put("mpris:trackid", Value::new(format!("{}:{id}", app.name())));
    }
    if let Some(art) = field(5) {
        put("mpris:artUrl", Value::new(art));
    }
    out
}

pub struct RealBackend;

#[async_trait]
impl MprisBackend for RealBackend {
    async fn list_names(&self) -> Result<Vec<String>, String> {
        let mut names = Vec::new();
        let mut refused = None;
        for app in App::ALL {
            if !running(app).await {
                continue;
            }
            // a refused player would otherwise just look absent
            match tell(app, "player state as text", None).await {
                Err(e) if e.contains("PERMISSION_DENIED") => refused = Some(e),
                _ => names.push(app.player()),
            }
        }
        match refused {
            Some(e) if names.is_empty() => Err(e),
            _ => Ok(names),
        }
    }

    async fn call_player_method(
        &self,
        player: &str,
        method: &str,
        arg: Option<&str>,
    ) -> Result<(), String> {
        let app = App::of(player)?;
        let body = match (method, app) {
            ("Play", _) => "play",
            ("Pause", _) => "pause",
            ("PlayPause", _) => "playpause",
            ("Next", _) => "next track",
            ("Previous", _) => "previous track",
            ("Stop", App::Music) => "stop",
            // Spotify cannot stop, only pause
            ("Stop", App::Spotify) => "pause",
            ("OpenUri", App::Spotify) => "play track (item 1 of argv)",
            ("OpenUri", App::Music) => "open location (item 1 of argv)",
            _ => {
                return Err(format!(
                    "ERR_MEDIA_NOT_SUPPORTED: {} has no {method}",
                    app.name()
                ))
            }
        };
        tell(app, body, arg).await.map(drop)
    }

    async fn seek_offset(&self, player: &str, offset_us: i64) -> Result<(), String> {
        let now = self.get_position(player).await?;
        let app = App::of(player)?;
        tell(app, &position_script(now.saturating_add(offset_us)), None)
            .await
            .map(drop)
    }

    async fn set_position(
        &self,
        player: &str,
        _track_id: &str,
        position_us: i64,
    ) -> Result<(), String> {
        tell(App::of(player)?, &position_script(position_us), None)
            .await
            .map(drop)
    }

    async fn get_position(&self, player: &str) -> Result<i64, String> {
        let app = App::of(player)?;
        // no track, no position
        let body = "try\nreturn ((player position) * 1000) as integer\non error\nreturn 0\nend try";
        Ok(number(app, body).await? * 1000)
    }

    async fn get_volume(&self, player: &str) -> Result<f64, String> {
        Ok(number(App::of(player)?, "sound volume as integer").await? as f64 / 100.0)
    }

    async fn set_volume(&self, player: &str, volume: f64) -> Result<(), String> {
        let percent = (volume.clamp(0.0, 1.0) * 100.0).round() as i64;
        let body = format!("set sound volume to {percent}");
        tell(App::of(player)?, &body, None).await.map(drop)
    }

    async fn get_playback_status(&self, player: &str) -> Result<String, String> {
        let state = tell(App::of(player)?, "player state as text", None).await?;
        Ok(match state.trim() {
            "playing" | "fast forwarding" | "rewinding" => "Playing",
            "paused" => "Paused",
            _ => "Stopped",
        }
        .to_string())
    }

    async fn get_metadata(&self, player: &str) -> Result<HashMap<String, OwnedValue>, String> {
        let app = App::of(player)?;
        Ok(parse_track(
            app,
            &tell(app, &metadata_script(app), None).await?,
        ))
    }

    async fn get_rate(&self, player: &str) -> Result<f64, String> {
        Ok(match self.get_playback_status(player).await?.as_str() {
            "Playing" => 1.0,
            _ => 0.0,
        })
    }

    async fn get_shuffle(&self, player: &str) -> Result<bool, String> {
        let app = App::of(player)?;
        let body = match app {
            App::Music => "shuffle enabled as text",
            App::Spotify => "shuffling as text",
        };
        Ok(tell(app, body, None).await?.trim() == "true")
    }

    async fn set_shuffle(&self, player: &str, enabled: bool) -> Result<(), String> {
        let app = App::of(player)?;
        let property = match app {
            App::Music => "shuffle enabled",
            App::Spotify => "shuffling",
        };
        tell(app, &format!("set {property} to {enabled}"), None)
            .await
            .map(drop)
    }

    async fn get_loop_status(&self, player: &str) -> Result<String, String> {
        let app = App::of(player)?;
        let body = match app {
            App::Music => "song repeat as text",
            App::Spotify => "repeating as text",
        };
        Ok(match tell(app, body, None).await?.trim() {
            "one" => "Track",
            "all" | "true" => "Playlist",
            _ => "None",
        }
        .to_string())
    }

    async fn set_loop_status(&self, player: &str, status: &str) -> Result<(), String> {
        let app = App::of(player)?;
        let body = match (app, status.to_lowercase().as_str()) {
            (App::Music, "none") => "set song repeat to off",
            (App::Music, "track" | "one" | "single") => "set song repeat to one",
            (App::Music, _) => "set song repeat to all",
            (App::Spotify, "none") => "set repeating to false",
            (App::Spotify, "track" | "one" | "single") => {
                return Err(
                    "ERR_MEDIA_NOT_SUPPORTED: Spotify for macOS cannot repeat one track".into(),
                )
            }
            (App::Spotify, _) => "set repeating to true",
        };
        tell(app, body, None).await.map(drop)
    }

    async fn get_capability(&self, _player: &str, _prop: &str) -> Result<bool, String> {
        Ok(true)
    }

    async fn call_root_method(&self, player: &str, method: &str) -> Result<(), String> {
        let body = if method == "Raise" {
            "activate"
        } else {
            "quit"
        };
        tell(App::of(player)?, body, None).await.map(drop)
    }

    async fn audible(&self, _players: &[String]) -> HashMap<String, bool> {
        HashMap::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpris::parse_metadata;

    #[test]
    fn players_keep_their_linux_names() {
        assert_eq!(App::Spotify.player(), "org.mpris.MediaPlayer2.spotify");
        assert_eq!(App::of("org.mpris.MediaPlayer2.music"), Ok(App::Music));
        assert!(App::of("org.mpris.MediaPlayer2.vlc").is_err());
    }

    #[test]
    fn track_fields() {
        let text = "Song\u{1f}Band\u{1f}Album\u{1f}210000\u{1f}42\u{1f}https://e.com/a.jpg";
        let m = parse_metadata(&parse_track(App::Spotify, text));
        assert_eq!(m.title.as_deref(), Some("Song"));
        assert_eq!(m.artists, ["Band"]);
        assert_eq!(m.length_micros, Some(210_000_000));
        assert_eq!(m.track_id.as_deref(), Some("Spotify:42"));
        assert_eq!(m.art_url.as_deref(), Some("https://e.com/a.jpg"));
        let radio = "Radio\u{1f}\u{1f}\u{1f}\u{1f}7\u{1f}";
        let m = parse_metadata(&parse_track(App::Music, radio));
        assert!(m.artists.is_empty() && m.length_micros.is_none() && m.art_url.is_none());
    }

    #[test]
    fn errors_are_told_apart() {
        let e = explain(App::Music, "execution error: Not authorized. (-1743)");
        assert!(e.starts_with("ERR_MEDIA_PERMISSION_DENIED"), "{e}");
        let e = explain(App::Music, "Can't get current track. (-1728)");
        assert!(e.starts_with("ERR_MEDIA_NO_TRACK"), "{e}");
    }

    /// Every script must compile against Music's real dictionary; nothing is
    /// run, so nothing starts or asks for permission.
    #[tokio::test]
    async fn scripts_compile() {
        let dir = std::env::temp_dir().join("vynkor-media-script.scpt");
        let out = dir.to_string_lossy().into_owned();
        for body in [
            &*metadata_script(App::Music),
            &*position_script(61_500_000),
            "play",
            "pause",
            "playpause",
            "next track",
            "previous track",
            "stop",
            "open location (item 1 of argv)",
            "sound volume as integer",
            "player state as text",
            "shuffle enabled as text",
            "set shuffle enabled to true",
            "song repeat as text",
            "set song repeat to off",
            "set song repeat to one",
            "set song repeat to all",
        ] {
            let s = script(App::Music, body);
            let r = output("/usr/bin/osacompile", &["-o", &out, "-e", &s])
                .await
                .unwrap();
            assert!(
                r.status.success(),
                "{body}: {}",
                String::from_utf8_lossy(&r.stderr)
            );
        }
    }

    #[tokio::test]
    #[ignore = "starts Music"]
    async fn live_music_answers() {
        let _ = output("/usr/bin/open", &["-g", "-a", "Music"]).await;
        tokio::time::sleep(Duration::from_secs(8)).await;
        let names = RealBackend.list_names().await.unwrap();
        println!("{names:?}");
        let music = App::Music.player();
        assert!(names.contains(&music));
        assert_eq!(
            RealBackend.get_playback_status(&music).await.unwrap(),
            "Stopped"
        );
        RealBackend.set_volume(&music, 0.4).await.unwrap();
        assert!((RealBackend.get_volume(&music).await.unwrap() - 0.4).abs() < 0.02);
        assert_eq!(RealBackend.get_position(&music).await.unwrap(), 0);
        println!("{:?}", RealBackend.get_metadata(&music).await);
        RealBackend.call_root_method(&music, "Quit").await.unwrap();
    }
}
