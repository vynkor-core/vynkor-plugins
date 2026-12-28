//! Gets the model and `llama-server`, once, when the person asks for them.
//!
//! Both are pinned: the version tested with the card list and its SHA-256.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// A file to download. `size` is what the progress is counted from.
#[derive(Debug, Clone, Copy)]
pub struct Source {
    pub url: &'static str,
    pub sha256: &'static str,
    pub size: u64,
}

const MODEL: Source = Source {
    url: "https://dl.vynkor.win/reflex/reflex-s02-small-Q4_K_M.gguf",
    sha256: "fbb5b5cc9dfd2bfef24f378dcf56821f04cd37be00a983d51e3084cfc59aa76f",
    size: 534_707_168,
};
const MODEL_FILE: &str = "reflex-s02-small-Q4_K_M.gguf";
const RUNTIME_DIR: &str = "llama-b13691";
const SERVER_FILE: &str = "llama-server";

/// `llama.cpp` for this computer, if there is a build of the tested version.
fn runtime() -> Option<Source> {
    let (url, sha256, size) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => (
            "https://github.com/ggml-org/llama.cpp/releases/download/b13691/llama-b13691-bin-ubuntu-x64.tar.gz",
            "da24a3feb72fefded66cdf2f5ba6c397bcd859836ab17a051cf8606a58c2a532",
            24_821_617,
        ),
        ("linux", "aarch64") => (
            "https://github.com/ggml-org/llama.cpp/releases/download/b13691/llama-b13691-bin-ubuntu-arm64.tar.gz",
            "693f2101ed965d13ef016f21e8cee09c5620a23c36c10d618c70cc9252229007",
            20_254_236,
        ),
        ("macos", "aarch64") => (
            "https://github.com/ggml-org/llama.cpp/releases/download/b13691/llama-b13691-bin-macos-arm64.tar.gz",
            "c5b336a1c5f40f747e706a44837195e8382eb075d06d8126f9292ecd08f2ad9d",
            17_910_719,
        ),
        _ => return None,
    };
    Some(Source { url, sha256, size })
}

#[derive(Default)]
struct Progress {
    running: bool,
    error: Option<String>,
}

/// The plugin's own folder with what it downloaded.
pub struct Files {
    dir: Option<PathBuf>,
    progress: Mutex<Progress>,
    done: AtomicU64,
}

impl Files {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            progress: Mutex::default(),
            done: AtomicU64::new(0),
        }
    }

    pub fn model(&self) -> Option<PathBuf> {
        let file = self.dir.as_ref()?.join(MODEL_FILE);
        file.is_file().then_some(file)
    }

    pub fn server(&self) -> Option<PathBuf> {
        let file = self.dir.as_ref()?.join(RUNTIME_DIR).join(SERVER_FILE);
        file.is_file().then_some(file)
    }

    /// `true`: the caller is the one to run `fetch` now.
    pub fn begin(&self) -> Result<bool, String> {
        if self.dir.is_none() {
            return Err("VYN_DATA_DIR is not set".into());
        }
        if runtime().is_none() {
            return Err("there is no Reflex for this kind of computer".into());
        }
        let mut p = self.lock();
        if p.running || (self.model().is_some() && self.server().is_some()) {
            return Ok(false);
        }
        *p = Progress {
            running: true,
            error: None,
        };
        self.done.store(0, Ordering::Relaxed);
        Ok(true)
    }

    /// Blocks until both files are there or something failed; what was
    /// downloaded before a break is used by the next try.
    pub fn fetch(&self) -> Result<(), String> {
        let result = self.fetch_all();
        let mut p = self.lock();
        p.running = false;
        p.error = result.clone().err();
        result
    }

    fn fetch_all(&self) -> Result<(), String> {
        let dir = self.dir.as_ref().ok_or("VYN_DATA_DIR is not set")?;
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        if self.server().is_none() {
            let source = runtime().ok_or("there is no Reflex for this kind of computer")?;
            let archive = dir.join("llama.tar.gz");
            download(&source, &archive, &self.done, PAUSE)?;
            let unpacked = unpack(&archive, dir);
            let _ = std::fs::remove_file(&archive);
            unpacked?;
        }
        if self.model().is_none() {
            self.done
                .store(runtime().map_or(0, |r| r.size), Ordering::Relaxed);
            download(&MODEL, &dir.join(MODEL_FILE), &self.done, PAUSE)?;
        }
        Ok(())
    }

    /// For the settings page: `ready`, `missing`, `fetching` or `unsupported`.
    pub fn status(&self) -> Value {
        let ready = self.model().is_some() && self.server().is_some();
        let p = self.lock();
        let state = match (ready, p.running, runtime()) {
            (true, ..) => "ready",
            (_, true, _) => "fetching",
            (_, _, None) => "unsupported",
            _ => "missing",
        };
        json!({
            "state": state,
            "done": self.done.load(Ordering::Relaxed),
            "total": MODEL.size + runtime().map_or(0, |r| r.size),
            "error": p.error,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Between tries, and how many of them may bring nothing: five minutes without a network.
const PAUSE: Duration = Duration::from_secs(10);
const EMPTY_TRIES: u32 = 30;

struct Broken {
    text: String,
    /// the network went away; the same request may work later
    again: bool,
}

impl From<String> for Broken {
    fn from(text: String) -> Self {
        Self { text, again: false }
    }
}

fn lost(text: String) -> Broken {
    Broken { text, again: true }
}

/// Into `<to>.part` first; `to` appears only when the sum is right. A network that
/// comes and goes only makes it longer.
fn download(source: &Source, to: &Path, done: &AtomicU64, pause: Duration) -> Result<(), String> {
    let mut part = to.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let before = done.load(Ordering::Relaxed);
    let mut empty = 0;
    loop {
        let had = std::fs::metadata(&part).map_or(0, |m| m.len());
        done.store(before, Ordering::Relaxed);
        let Err(e) = get(source, &part, done) else {
            break;
        };
        let grew = std::fs::metadata(&part).map_or(0, |m| m.len()) > had;
        empty = if grew { 0 } else { empty + 1 };
        if !e.again || empty >= EMPTY_TRIES {
            return Err(e.text);
        }
        std::thread::sleep(pause);
    }
    if sum(&part)? != source.sha256 {
        let _ = std::fs::remove_file(&part);
        return Err("the downloaded file is damaged, try again".into());
    }
    std::fs::rename(&part, to).map_err(|e| format!("{}: {e}", to.display()))
}

/// What is missing of the file, in one request.
fn get(source: &Source, part: &Path, done: &AtomicU64) -> Result<(), Broken> {
    let have = std::fs::metadata(part).map_or(0, |m| m.len());
    if have < source.size {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(20))
            .timeout_read(Duration::from_secs(60))
            .build();
        let mut request = agent.get(source.url);
        if have > 0 {
            request = request.set("Range", &format!("bytes={have}-"));
        }
        let response = request.call().map_err(|e| match e {
            ureq::Error::Status(code, _) => Broken {
                text: format!("the server answered {code}"),
                again: code >= 500,
            },
            ureq::Error::Transport(t) => lost(format!("no connection: {t}")),
        })?;
        // a server that ignores the range sends the file from its start
        let resumed = response.status() == 206;
        let start = if resumed { have } else { 0 };
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(resumed)
            .truncate(!resumed)
            .open(part)
            .map_err(|e| format!("{}: {e}", part.display()))?;
        done.fetch_add(start, Ordering::Relaxed);
        // one byte more than expected is enough to know it is another file
        let mut body = response.into_reader().take(source.size - start + 1);
        let mut buf = vec![0; 1 << 16];
        loop {
            let n = body
                .read(&mut buf)
                .map_err(|e| lost(format!("the download stopped: {e}")))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .map_err(|e| format!("cannot write the file: {e}"))?;
            done.fetch_add(n as u64, Ordering::Relaxed);
        }
        file.sync_all()
            .map_err(|e| format!("cannot write the file: {e}"))?;
    }
    if std::fs::metadata(part).map_or(0, |m| m.len()) < source.size {
        return Err(lost("the download stopped early".into()));
    }
    Ok(())
}

fn sum(path: &Path) -> Result<String, String> {
    let fail = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut file = std::fs::File::open(path).map_err(fail)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).map_err(fail)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// The archive holds one folder, `RUNTIME_DIR`; it is moved in whole, so a
/// half-unpacked one is never used.
fn unpack(archive: &Path, dir: &Path) -> Result<(), String> {
    let temp = tempfile::tempdir_in(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(temp.path())
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("tar: {e}"))?;
    if !status.success() {
        return Err(format!("tar: {status}"));
    }
    let target = dir.join(RUNTIME_DIR);
    let _ = std::fs::remove_dir_all(&target);
    std::fs::rename(temp.path().join(RUNTIME_DIR), &target)
        .map_err(|e| format!("{}: {e}", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    /// Answers requests with `body`, from the asked place if there is one; each answer
    /// breaks off after `piece` bytes.
    fn serve(body: &'static [u8], piece: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/f", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut from = None;
                for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                    let line = line.unwrap().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(r) = line.strip_prefix("range: bytes=") {
                        from = r.trim_end_matches('-').parse::<usize>().ok();
                    }
                }
                let (code, rest) = match from {
                    Some(n) => ("206 Partial Content", &body[n..]),
                    None => ("200 OK", body),
                };
                let head = format!(
                    "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    rest.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&rest[..piece.min(rest.len())]).unwrap();
            }
        });
        url
    }

    fn source(body: &'static [u8]) -> Source {
        broken_source(body, usize::MAX)
    }

    fn broken_source(body: &'static [u8], piece: usize) -> Source {
        Source {
            url: Box::leak(serve(body, piece).into_boxed_str()),
            sha256: Box::leak(format!("{:x}", Sha256::digest(body)).into_boxed_str()),
            size: body.len() as u64,
        }
    }

    #[test]
    fn a_broken_download_goes_on_where_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("f");
        std::fs::write(dir.path().join("f.part"), b"hello ").unwrap();
        let done = AtomicU64::new(0);
        download(&source(b"hello world"), &to, &done, Duration::ZERO).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"hello world");
        assert_eq!(done.load(Ordering::Relaxed), 11);
        assert!(!dir.path().join("f.part").exists());
    }

    #[test]
    fn a_network_that_comes_and_goes_only_takes_longer() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("f");
        let done = AtomicU64::new(100);
        let s = broken_source(b"hello world", 3);
        download(&s, &to, &done, Duration::ZERO).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"hello world");
        assert_eq!(done.load(Ordering::Relaxed), 111, "nothing counted twice");
        let e = download(&broken_source(b"x", 0), &to, &done, Duration::ZERO);
        assert!(e.is_err(), "it does not try for ever");
    }

    #[test]
    fn another_file_is_refused_and_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("f");
        let mut s = source(b"hello world");
        s.sha256 = "00";
        let e = download(&s, &to, &AtomicU64::new(0), Duration::ZERO).unwrap_err();
        assert!(e.contains("damaged"), "{e}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn nothing_is_fetched_twice_or_without_a_folder() {
        assert!(Files::new(None).begin().is_err());
        if runtime().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(Some(dir.path().into()));
        assert_eq!(files.status()["state"], "missing");
        assert_eq!(files.begin(), Ok(true));
        assert_eq!(files.begin(), Ok(false), "already running");
        assert_eq!(files.status()["state"], "fetching");
        files.lock().running = false;
        std::fs::write(dir.path().join(MODEL_FILE), "").unwrap();
        std::fs::create_dir(dir.path().join(RUNTIME_DIR)).unwrap();
        std::fs::write(dir.path().join(RUNTIME_DIR).join(SERVER_FILE), "").unwrap();
        assert_eq!(files.begin(), Ok(false), "all there");
        assert_eq!(files.status()["state"], "ready");
    }
}
