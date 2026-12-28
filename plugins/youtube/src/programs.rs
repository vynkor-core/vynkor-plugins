use super::{Reply, BAD_DATA, NO_CAPTIONS};
use std::{env, os::unix::fs::PermissionsExt, process::Stdio, time::Duration};
use tempfile::TempDir;
use tokio::{io::AsyncReadExt, process::Command, sync::oneshot, task::JoinHandle, time::timeout};

pub const OPENER: &str = if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};
/// An opener that fails does so at once.
const OPENER_WAIT: Duration = Duration::from_secs(5);
const CAP: u64 = 8 * 1024 * 1024;
const TOO_BIG: &str = "ERR_YOUTUBE_SIZE: metadata exceeded 8 MiB, try a shorter video";
const TEMP: &str = "ERR_YOUTUBE_TEMP: check temporary directory permissions";
const FLAGS: [&str; 6] = [
    "--ignore-config",
    "--no-plugin-dirs",
    "--no-cache-dir",
    "--no-cookies-from-browser",
    "--no-playlist",
    "--skip-download",
];

pub fn installed(name: &str) -> bool {
    env::split_paths(&env::var_os("PATH").unwrap_or_default()).any(|p| {
        p.join(name)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

fn command(name: &str) -> Command {
    let mut cmd = Command::new(name);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // The plugin's own kernel credentials are none of their business.
        .env_remove("VYN_JWT_SECRET")
        .env_remove("VYN_JWT_TOKEN")
        .kill_on_drop(true);
    cmd
}
fn missing(name: &str) -> String {
    format!("ERR_YOUTUBE_PROGRAM: install {name} and check PATH")
}

fn private(cmd: &mut Command) -> Result<TempDir, String> {
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|_| TEMP)?;
    cmd.current_dir(dir.path())
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("TMPDIR", dir.path())
        .env("XDG_CACHE_HOME", dir.path())
        .env("PYTHONDONTWRITEBYTECODE", "1");
    Ok(dir)
}

pub async fn extract(target: &str, flat: bool, lang: Option<&str>) -> Reply {
    let mut cmd = command("yt-dlp");
    let dir = private(&mut cmd)?;
    cmd.args(FLAGS);
    if flat {
        cmd.arg("--flat-playlist");
    }
    if let Some(code) = lang {
        cmd.args([
            "--write-subs",
            "--write-auto-subs",
            "--sub-format",
            "json3",
            "--sub-langs",
            code,
            "--max-filesize",
            "8M",
            "-o",
            "captions.%(ext)s",
        ]);
    } else {
        cmd.args(["--simulate", "--dump-single-json"])
            .stdout(Stdio::piped());
    }
    let mut child = cmd
        .args(["--", target])
        .spawn()
        .map_err(|_| missing("yt-dlp"))?;
    timeout(Duration::from_secs(30), async {
        let mut bytes = Vec::new();
        let fail = "ERR_YOUTUBE_EXTRACT: check the public video, connection and yt-dlp version";
        if let Some(out) = child.stdout.take() {
            out.take(CAP + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| fail)?;
            if bytes.len() as u64 > CAP {
                return Err(TOO_BIG.into());
            }
        }
        if !child.wait().await.map_err(|_| fail)?.success() {
            return Err(fail.into());
        }
        if let Some(code) = lang {
            let file = tokio::fs::File::open(dir.path().join(format!("captions.{code}.json3")))
                .await
                .map_err(|_| NO_CAPTIONS)?;
            file.take(CAP + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| NO_CAPTIONS)?;
            if bytes.len() as u64 > CAP {
                return Err(TOO_BIG.into());
            }
        }
        serde_json::from_slice(&bytes).map_err(|_| BAD_DATA.into())
    })
    .await
    .map_err(|_| "ERR_YOUTUBE_TIMEOUT: yt-dlp timed out, retry later")?
}

pub async fn open(url: &str) -> Result<(), String> {
    let mut cmd = command(OPENER);
    if cfg!(target_os = "macos") {
        cmd.arg("--");
    }
    // xdg-open takes a single URL and does not support --.
    // When no browser was open, the opener can turn into the browser itself and
    // stay for as long as its window does. It must outlive this call and the plugin.
    let mut child = cmd
        .kill_on_drop(false)
        .process_group(0)
        .arg(url)
        .spawn()
        .map_err(|_| missing(OPENER))?;
    match timeout(OPENER_WAIT, child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Err(_) => {
            tokio::spawn(async move { child.wait().await });
            Ok(())
        }
        _ => Err(format!(
            "ERR_YOUTUBE_BROWSER: check {OPENER} and the default browser"
        )),
    }
}

// The watcher owns the Child until exit. Dropping the sender also stops it.
pub struct Playback {
    cancel: oneshot::Sender<()>,
    task: JoinHandle<bool>,
}
impl Playback {
    pub fn start(url: &str, audio: bool) -> Result<Self, String> {
        if !installed("yt-dlp") {
            return Err(missing("yt-dlp"));
        }
        let mut cmd = command("mpv");
        let dir = private(&mut cmd)?;
        let opts = FLAGS.map(|f| format!("{}=", &f[2..])).join(",");
        cmd.args(["--no-config", "--script-opts=ytdl_hook-ytdl_path=yt-dlp"])
            .arg(format!("--ytdl-raw-options={opts}"));
        if audio {
            cmd.arg("--no-video");
        }
        let mut child = cmd.args(["--", url]).spawn().map_err(|_| missing("mpv"))?;
        let (cancel, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _dir = dir;
            tokio::select! {
            biased;
            _=child.wait()=>false,
            _=rx=>child.kill().await.is_ok(),
            _=tokio::time::sleep(Duration::from_secs(86400))=>false,
            }
        });
        Ok(Self { cancel, task })
    }
    pub async fn stop(self) -> bool {
        let _ = self.cancel.send(());
        self.task.await.unwrap_or(false)
    }
}
