use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};
use vynkor_plugin_runtime::{Handler, Registration};
use vynkor_sdk::{proto::PluginManifest, VynkorClient, VynkorError};

type Res<T> = Result<T, String>;
const BAD: &str = "ERR_PDF_INPUT: check required fields, formats and ranges";
const IO: &str =
    "ERR_PDF_FILE: check files, permissions and free space; choose unused output names";
const LIMIT: &str = "ERR_PDF_LIMIT: use smaller files or fewer pages";
const TIME: &str = "ERR_PDF_TIMEOUT: retry with a smaller document";
const INVALID: &str = "ERR_PDF_DOCUMENT: supply a valid unlocked document";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX: u64 = 100 * 1024 * 1024;
fn file<T>(r: std::io::Result<T>) -> Res<T> {
    r.map_err(|_| IO.into())
}
fn field<'a>(v: &'a Value, k: &str) -> Res<&'a str> {
    v[k].as_str().ok_or(BAD.into())
}
fn number(v: &Value, k: &str, default: u64, min: u64, max: u64) -> Res<u64> {
    v.get(k)
        .map_or(Some(default), Value::as_u64)
        .filter(|x| (min..=max).contains(x))
        .ok_or(BAD.into())
}
fn pages(s: Option<&Value>, n: u64) -> Res<Vec<u64>> {
    let Some(s) = s else {
        return Ok((1..=n).collect());
    };
    let mut out = vec![];
    for part in s.as_str().ok_or(BAD)?.split(',') {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let parse = |x: &str| x.trim().parse::<u64>().map_err(|_| BAD);
        let (a, b) = (parse(a)?, parse(b)?);
        if a == 0 || a > b || b > n || a <= out.last().copied().unwrap_or_default() {
            return Err(
                "ERR_PDF_PAGES: select increasing, non-overlapping pages within the document"
                    .into(),
            );
        }
        out.extend(a..=b);
    }
    Ok(out)
}
/// Kills the whole process group of a tool that was given up on.
struct Group(Option<u32>);
impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0.and_then(|p| i32::try_from(p).ok()) {
            // SAFETY: a plain system call. The leader has not been waited for
            // yet, so its id cannot belong to another group.
            unsafe { libc::killpg(pid, libc::SIGKILL) };
        }
    }
}
async fn run(dir: &Path, tool: &str, args: &[&str]) -> Res<Vec<u8>> {
    let mut child = Command::new(tool)
        .args(args)
        .env_remove("VYN_JWT_SECRET")
        .env_remove("VYN_JWT_TOKEN")
        // LibreOffice does its work in a child that outlives a killed launcher.
        .process_group(0)
        .current_dir(dir)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| format!("ERR_PDF_TOOL: install {tool} and check PATH"))?;
    let mut group = Group(child.id());
    let mut buf = vec![];
    file(
        child
            .stdout
            .take()
            .ok_or(IO)?
            .take(2_000_001)
            .read_to_end(&mut buf)
            .await,
    )?;
    if buf.len() > 2_000_000 {
        return Err(LIMIT.into());
    }
    let status = file(child.wait().await)?;
    group.0 = None;
    if !status.success() {
        return Err(format!(
            "ERR_PDF_CONVERT: {tool} failed; check file format and encryption"
        ));
    }
    Ok(buf)
}
async fn info(dir: &Path, name: &str) -> Res<Value> {
    read_info(dir, name, "pdfinfo").await
}
async fn read_info(dir: &Path, name: &str, program: &str) -> Res<Value> {
    let bytes = run(dir, program, &[name]).await?;
    let text = String::from_utf8_lossy(&bytes);
    let get = |key: &str| {
        text.lines()
            .rev()
            .find_map(|l| l.strip_prefix(key).map(str::trim))
    };
    let n = get("Pages:")
        .and_then(|x| x.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .ok_or(INVALID)?;
    if n > 500 {
        return Err(LIMIT.into());
    }
    Ok(
        json!({"pages":n,"size":file(fs::metadata(dir.join(name)))?.len(),"title":get("Title:"),"encrypted":get("Encrypted:").is_some_and(|s|s.starts_with("yes"))}),
    )
}
fn publish(src: &Path, dest: &Path) -> Res<()> {
    let meta = file(src.symlink_metadata())?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX * 3 {
        return Err(INVALID.into());
    }
    let mut tmp = file(tempfile::NamedTempFile::new_in(dest.parent().ok_or(IO)?))?;
    file(std::io::copy(&mut file(fs::File::open(src))?, &mut tmp))?;
    // Never replaces a file, and works on disks without hard links.
    match tmp.persist_noclobber(dest) {
        Ok(_) => Ok(()),
        Err(_) => Err(IO.into()),
    }
}
struct Pdf {
    roots: Vec<PathBuf>,
    start: Instant,
}
impl Pdf {
    fn resolve(&self, p: &Path) -> Res<PathBuf> {
        if p.is_absolute() {
            if let Ok(real) = p.canonicalize() {
                if self.roots.iter().any(|r| real.starts_with(r)) {
                    return Ok(real);
                }
            }
        }
        Err("ERR_PDF_PATH: use an existing absolute path inside PDF_PLUGIN_ALLOWED_ROOTS".into())
    }
    async fn execute(&self, a: &str, v: &Value) -> Res<Value> {
        if a == "pdf_status" {
            return Ok(
                json!({"version":VERSION,"uptime_ms":self.start.elapsed().as_millis(),"engine_ready":!self.roots.is_empty(),"last_error":null,"counters":{"roots":self.roots.len()}}),
            );
        }
        let paths = match a {
            "pdf_merge" | "images_to_pdf" => v["paths"]
                .as_array()
                .filter(|x| x.len() >= if a == "pdf_merge" { 2 } else { 1 } && x.len() <= 50)
                .ok_or(BAD)?
                .iter()
                .map(|x| x.as_str().ok_or(BAD))
                .collect::<Result<Vec<_>, _>>()?,
            "pdf_info" | "pdf_text" | "pdf_split" | "pdf_compress" | "pdf_to_images"
            | "document_to_pdf" => vec![field(v, "path")?],
            _ => return Err(BAD.into()),
        };
        let tmp = file(tempfile::tempdir())?;
        let d = tmp.path();
        let mut names = vec![];
        let mut size = 0;
        let mut count = 0;
        for (i, path) in paths.iter().enumerate() {
            let p = self.resolve(Path::new(path))?;
            let m = file(p.metadata())?;
            if !m.is_file() || m.len() > MAX - size {
                return Err(LIMIT.into());
            }
            size += m.len();
            let ext = match a {
                "document_to_pdf" => {
                    let e = p
                        .extension()
                        .and_then(|x| x.to_str())
                        .ok_or(BAD)?
                        .to_ascii_lowercase();
                    if !matches!(e.as_str(), "docx" | "xlsx" | "pptx" | "odt" | "rtf" | "txt") {
                        return Err(BAD.into());
                    }
                    e
                }
                "images_to_pdf" => "jpg".into(),
                _ => "pdf".into(),
            };
            let name = format!("input{i}.{ext}");
            let mut src = std::io::Read::take(file(fs::File::open(p))?, m.len() + 1);
            let mut staged = file(fs::File::create(d.join(&name)))?;
            if file(std::io::copy(&mut src, &mut staged))? != m.len() {
                return Err(IO.into());
            }
            drop(staged);
            if ext == "pdf" {
                let data = info(d, &name).await?;
                if a == "pdf_info" {
                    return Ok(data);
                }
                count += data["pages"].as_u64().ok_or(INVALID)?;
                if count > 500 {
                    return Err(LIMIT.into());
                }
            }
            names.push(name);
        }
        let input = &names[0];
        if a == "pdf_split" {
            field(v, "pages")?;
        }
        let selected = pages(v.get("pages"), count)?;
        if a == "pdf_text" {
            let limit = number(v, "max_chars", 10000, 1, 100000)? as usize;
            let mut text = String::new();
            let mut remaining = limit;
            for page in selected {
                let n = page.to_string();
                let bytes = run(
                    d,
                    "pdftotext",
                    &["-enc", "UTF-8", "-nopgbrk", "-f", &n, "-l", &n, input, "-"],
                )
                .await?;
                let s = String::from_utf8_lossy(&bytes);
                let len = s.chars().count();
                text.extend(s.chars().take(remaining));
                if len > remaining {
                    return Ok(json!({"text":text,"truncated":true}));
                }
                remaining -= len;
            }
            return Ok(json!({"text":text,"truncated":false}));
        }
        if a == "pdf_to_images" {
            let dir = self.resolve(Path::new(field(v, "output_dir")?))?;
            let dpi = number(v, "dpi", 150, 72, 300)?.to_string();
            let (flag, ext) = match field(v, "format")? {
                "png" => ("-png", "png"),
                "jpeg" => ("-jpeg", "jpg"),
                _ => return Err(BAD.into()),
            };
            if selected.len() > 100 {
                return Err(LIMIT.into());
            }
            let mut outputs = vec![];
            for page in selected {
                let n = page.to_string();
                let dest = dir.join(format!("page-{page}.{ext}"));
                run(
                    d,
                    "pdftoppm",
                    &[
                        "-singlefile",
                        flag,
                        "-r",
                        &dpi,
                        "-f",
                        &n,
                        "-l",
                        &n,
                        input,
                        "page",
                    ],
                )
                .await?;
                publish(&d.join(format!("page.{ext}")), &dest)?;
                outputs.push(dest);
            }
            return Ok(json!({"paths":outputs}));
        }
        let out = Path::new(field(v, "output")?);
        let dest = self
            .resolve(out.parent().ok_or(BAD)?)?
            .join(out.file_name().ok_or(BAD)?);
        if dest.symlink_metadata().is_ok() {
            return Err(IO.into());
        }
        let mut result = "result.pdf";
        match a {
            "pdf_merge" | "pdf_split" => {
                if a == "pdf_split" {
                    names.clear();
                    for page in selected {
                        let n = page.to_string();
                        run(
                            d,
                            "pdfseparate",
                            &["-f", &n, "-l", &n, "input0.pdf", "part%d.pdf"],
                        )
                        .await?;
                        names.push(format!("part{n}.pdf"));
                    }
                }
                let mut args: Vec<_> = names.iter().map(String::as_str).collect();
                args.push(result);
                run(d, "pdfunite", &args).await?;
            }
            "pdf_compress" => {
                let q = field(v, "quality")?;
                if !matches!(q, "screen" | "ebook" | "printer") {
                    return Err(BAD.into());
                }
                run(
                    d,
                    "gs",
                    &[
                        "-dSAFER",
                        "-dBATCH",
                        "-dNOPAUSE",
                        "-sDEVICE=pdfwrite",
                        &format!("-dPDFSETTINGS=/{q}"),
                        "-sOutputFile=result.pdf",
                        "-f",
                        input,
                    ],
                )
                .await?;
            }
            "document_to_pdf" => {
                let profile = d.join("profile");
                file(fs::create_dir_all(profile.join("user")))?;
                file(fs::write(
                    profile.join("user/registrymodifications.xcu"),
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry"><item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="MacroSecurityLevel" oor:op="fuse"><value>3</value></prop><prop oor:name="DisableMacrosExecution" oor:op="fuse"><value>true</value></prop><prop oor:name="BlockUntrustedRefererLinks" oor:op="fuse"><value>true</value></prop></item></oor:items>"#,
                ))?;
                let url = url::Url::from_directory_path(profile).map_err(|_| IO)?;
                run(
                    d,
                    "libreoffice",
                    &[
                        &format!("-env:UserInstallation={url}"),
                        "--headless",
                        "--norestore",
                        "--convert-to",
                        "pdf",
                        "--outdir",
                        ".",
                        input,
                    ],
                )
                .await?;
                result = "input0.pdf";
            }
            "images_to_pdf" => {
                jpeg::write(d, &names)?;
                run(
                    d,
                    "gs",
                    &[
                        "-dSAFER",
                        "-dBATCH",
                        "-dNOPAUSE",
                        "-sDEVICE=pdfwrite",
                        "-sOutputFile=result.pdf",
                        "-f",
                        "images.ps",
                    ],
                )
                .await?;
            }
            _ => return Err(BAD.into()),
        }
        let data = info(d, result).await?;
        publish(&d.join(result), &dest)?;
        Ok(json!({"output":dest,"pages":data["pages"]}))
    }
}
mod jpeg;
#[async_trait::async_trait]
impl Handler for Pdf {
    async fn handle(&self, a: &str, b: &[u8]) -> Res<Value> {
        let v = if b.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(b).map_err(|_| BAD)?
        };
        timeout(Duration::from_secs(120), self.execute(a, &v))
            .await
            .map_err(|_| TIME)?
    }
}
#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let roots = std::env::var("PDF_PLUGIN_ALLOWED_ROOTS")
        .unwrap_or_default()
        .split(',')
        .map(|s| Path::new(s.trim()))
        .filter(|p| p.is_absolute() && p.is_dir())
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    let doc: Value =
        serde_json::from_str(include_str!("../plugin.json")).expect("bundled manifest");
    let manifest = PluginManifest {
        permissions: vec!["files_read".into(), "files_write".into()],
        actions: doc["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["name"].as_str().unwrap().into())
            .collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    };
    let reg = Registration {
        plugin_id: "pdf",
        version: VERSION,
        manifest,
    };
    vynkor_plugin_runtime::serve(VynkorClient::connect_from_env().await?, reg, move |_| {
        Arc::new(Pdf {
            roots,
            start: Instant::now(),
        })
    })
    .await?
    .exit()
}

#[cfg(test)]
mod tests;
