use anyhow::{ensure, Context, Result};
use flate2::{bufread::GzDecoder, write::GzEncoder, Compression};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, BufReader, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tar::{Archive, Builder, EntryType, Header};
use tempfile::NamedTempFile;

const LIMIT: u64 = 16 * 1024 * 1024;
const MANIFEST: &str = "manifest.json";

#[derive(Serialize, Deserialize, PartialEq, Debug)]
enum Kind {
    File,
    Directory,
    Link,
}
#[derive(Serialize, Deserialize)]
struct Item {
    path: String,
    kind: Kind,
    size: u64,
    sha256: String,
}
#[derive(Serialize, Deserialize)]
pub struct Summary {
    pub id: String,
    pub label: Option<String>,
    pub automatic: bool,
    pub created_ms: u64,
    pub incomplete: bool,
    pub failed: Vec<String>,
    pub sources: Vec<PathBuf>,
}
#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u8,
    #[serde(flatten)]
    summary: Summary,
    entries: Vec<Item>,
}

fn open(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    ensure!(f.metadata()?.is_file(), "expected regular file");
    Ok(f)
}
fn room(dir: &Path, bytes: u64) -> Result<()> {
    let s = rustix::fs::statvfs(dir)?;
    ensure!(
        s.f_bavail.saturating_mul(s.f_frsize) >= bytes,
        "free more space on the backup disk"
    );
    Ok(())
}
fn digest(mut input: impl Read, mut out: impl Write) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        out.write_all(&buf[..n])?;
    }
    Ok(format!("{:x}", hash.finalize()))
}
fn stage(src: &Path, dst: &Path) -> Result<(u64, String)> {
    let mut input = BufReader::new(open(src)?);
    let mut magic = Vec::new();
    (&mut input).take(16).read_to_end(&mut magic)?;
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dst)?;
    if magic == b"SQLite format 3\0" {
        drop(output);
        let db = Connection::open_with_flags(
            src,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.execute(
            "VACUUM INTO ?1",
            [dst.to_str().context("invalid destination")?],
        )?;
    } else {
        output.write_all(&magic)?;
        io::copy(&mut input, &mut output)?;
    }
    let file = open(dst)?;
    Ok((file.metadata()?.len(), digest(file, io::sink())?))
}
fn header(kind: EntryType, size: u64) -> Header {
    let mut h = Header::new_gnu();
    h.set_entry_type(kind);
    h.set_size(size);
    h.set_mode(if kind.is_dir() { 0o700 } else { 0o600 });
    h
}

pub fn create(dir: &Path, mut summary: Summary) -> Result<Summary> {
    let mut pending: Vec<_> = summary
        .sources
        .iter()
        .enumerate()
        .map(|(i, p)| (p.clone(), format!("source-{i}")))
        .collect();
    let mut files = vec![];
    let mut bytes = 0u64;
    while let Some((src, path)) = pending.pop() {
        let Ok(meta) = src.symlink_metadata() else {
            summary.failed.push(path);
            continue;
        };
        if !path.contains('/') && !meta.is_dir() {
            summary.failed.push(path);
            continue;
        }
        if meta.is_dir() {
            let Ok(children) = fs::read_dir(&src) else {
                summary.failed.push(path);
                continue;
            };
            for child in children {
                let Ok(child) = child else {
                    summary.failed.push(path.clone());
                    continue;
                };
                let name = child.file_name();
                let Some(name) = name.to_str() else {
                    summary
                        .failed
                        .push(format!("{path}/{}", name.to_string_lossy()));
                    continue;
                };
                pending.push((child.path(), format!("{path}/{name}")));
            }
        } else if meta.is_file() {
            if path.ends_with("-wal") {
                bytes = bytes.saturating_add(meta.len());
            }
            if ["-wal", "-shm", "-journal"]
                .iter()
                .any(|s| path.ends_with(s))
            {
                continue;
            }
        } else if !meta.is_symlink() {
            continue;
        }
        bytes = bytes.saturating_add(meta.len()).saturating_add(2048);
        files.push((src, path, meta.file_type()));
    }
    room(dir, bytes.saturating_mul(3).saturating_add(1024 * 1024))?;
    let temp = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in(dir)?;
    let mut entries = vec![];
    let mut payload = vec![];
    for (index, (src, path, ty)) in files.into_iter().enumerate() {
        let staged = temp.path().join(index.to_string());
        let (kind, size, sha256, data) = if ty.is_dir() {
            (Kind::Directory, 0, digest(io::empty(), io::sink())?, staged)
        } else if ty.is_symlink() {
            let Ok(target) = fs::read_link(src) else {
                summary.failed.push(path);
                continue;
            };
            let Some(t) = target.to_str() else {
                summary.failed.push(path);
                continue;
            };
            (
                Kind::Link,
                t.len() as u64,
                digest(t.as_bytes(), io::sink())?,
                target,
            )
        } else {
            let Ok((size, hash)) = stage(&src, &staged) else {
                summary.failed.push(path);
                continue;
            };
            (Kind::File, size, hash, staged)
        };
        entries.push(Item {
            path,
            kind,
            size,
            sha256,
        });
        payload.push(data);
    }
    summary.incomplete = !summary.failed.is_empty();
    let manifest = Manifest {
        version: 1,
        summary,
        entries,
    };
    let json = serde_json::to_vec(&manifest)?;
    ensure!(
        json.len() as u64 <= LIMIT,
        "reduce source count or path lengths"
    );
    let tmp = NamedTempFile::new_in(dir)?;
    let mut tar = Builder::new(GzEncoder::new(tmp.as_file(), Compression::fast()));
    tar.append_data(
        &mut header(EntryType::Regular, json.len() as u64),
        MANIFEST,
        json.as_slice(),
    )?;
    for (e, data) in manifest.entries.iter().zip(payload) {
        match e.kind {
            Kind::Directory => {
                tar.append_data(&mut header(EntryType::Directory, 0), &e.path, io::empty())?
            }
            Kind::Link => {
                // append_link normalizes dot components, changing the target bytes.
                let target = data.as_os_str().as_encoded_bytes();
                let mut h = header(EntryType::Symlink, 0);
                if target.len() > 100 {
                    let mut bytes = target.to_vec();
                    bytes.push(0);
                    tar.append_data(
                        &mut header(EntryType::GNULongLink, bytes.len() as u64),
                        "@LongLink",
                        bytes.as_slice(),
                    )?;
                } else {
                    h.set_link_name_literal(target)?;
                }
                tar.append_data(&mut h, &e.path, io::empty())?;
            }
            Kind::File => tar.append_data(
                &mut header(EntryType::Regular, e.size),
                &e.path,
                open(&data)?,
            )?,
        }
    }
    tar.into_inner()?.finish()?.sync_all()?;
    tmp.persist_noclobber(dir.join(format!("{}.tar.gz", manifest.summary.id)))?;
    File::open(dir)?.sync_all()?;
    Ok(manifest.summary)
}

type Reader = GzDecoder<BufReader<File>>;
fn read_manifest(entries: &mut tar::Entries<'_, Reader>, id: &str) -> Result<Manifest> {
    let first = entries.next().context("missing manifest")??;
    ensure!(
        first.path_bytes() == MANIFEST.as_bytes()
            && first.header().entry_type() == EntryType::Regular
            && first.size() <= LIMIT,
        "invalid manifest"
    );
    let m: Manifest = serde_json::from_reader(first)?;
    ensure!(
        m.version == 1
            && m.summary.id == id
            && m.summary.automatic == id.starts_with("auto-")
            && m.summary.incomplete != m.summary.failed.is_empty(),
        "invalid snapshot metadata"
    );
    Ok(m)
}
fn archive(path: &Path) -> Result<Archive<Reader>> {
    Ok(Archive::new(GzDecoder::new(BufReader::new(open(path)?))))
}
pub fn summary(path: &Path, id: &str) -> Result<Summary> {
    let mut tar = archive(path)?;
    let m = read_manifest(&mut tar.entries()?.raw(true), id)?;
    Ok(m.summary)
}

// Raw iteration keeps GNU long-name buffers bounded and disables sparse/PAX overrides.
fn next_entry<'a>(
    entries: &mut tar::Entries<'a, Reader>,
    expected: &str,
) -> Result<(tar::Entry<'a, Reader>, Option<Vec<u8>>)> {
    let mut name = None;
    let mut link = None;
    loop {
        let mut entry = entries.next().context("missing archive member")??;
        let slot = match entry.header().entry_type() {
            EntryType::GNULongName => &mut name,
            EntryType::GNULongLink => &mut link,
            _ => {
                let path = name.unwrap_or_else(|| entry.path_bytes().into_owned());
                ensure!(path == expected.as_bytes(), "unexpected path");
                return Ok((entry, link));
            }
        };
        ensure!(slot.is_none() && entry.size() <= 65536, "invalid long name");
        let mut bytes = vec![];
        entry.read_to_end(&mut bytes)?;
        ensure!(bytes.pop() == Some(0), "invalid name");
        *slot = Some(bytes);
    }
}

pub fn inspect(dir: &Path, id: &str, extract: bool) -> Result<serde_json::Value> {
    let mut tar = archive(&dir.join(format!("{id}.tar.gz")))?;
    let mut entries = tar.entries()?.raw(true);
    let m = read_manifest(&mut entries, id)?;
    let mut seen = std::collections::HashMap::new();
    let mut total = 0u64;
    for item in &m.entries {
        ensure!(
            item.path
                .split('/')
                .all(|p| !matches!(p, "" | "." | "..") && !p.contains('\0')),
            "unsafe path"
        );
        if let Some((parent, _)) = item.path.rsplit_once('/') {
            ensure!(
                seen.get(parent) == Some(&&Kind::Directory),
                "missing directory"
            );
        } else {
            ensure!(
                item.kind == Kind::Directory
                    && item
                        .path
                        .strip_prefix("source-")
                        .and_then(|s| s.parse::<usize>().ok())
                        .is_some_and(|n| n < m.summary.sources.len()),
                "invalid source"
            );
        }
        ensure!(
            seen.insert(&item.path[..], &item.kind).is_none(),
            "duplicate path"
        );
        total = total
            .checked_add(item.size)
            .and_then(|n| n.checked_add(4096))
            .context("size overflow")?;
    }
    ensure!(!m.summary.sources.is_empty(), "missing source mapping");
    if !m.summary.incomplete {
        for i in 0..m.summary.sources.len() {
            ensure!(
                seen.contains_key(format!("source-{i}").as_str()),
                "missing source directory"
            );
        }
    }
    let output = if extract {
        room(dir, total)?;
        Some(
            tempfile::Builder::new()
                .prefix("extract-")
                .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .tempdir_in(dir)?,
        )
    } else {
        None
    };
    let mut skipped = vec![];
    for item in &m.entries {
        let (mut entry, long_link) = next_entry(&mut entries, &item.path)?;
        let ty = entry.header().entry_type();
        let dst = output.as_ref().map(|d| d.path().join(&item.path));
        if item.kind != Kind::Link {
            ensure!(
                long_link.is_none() && entry.link_name_bytes().is_none(),
                "unexpected link"
            )
        }
        let hash = match item.kind {
            Kind::Directory => {
                ensure!(
                    ty == EntryType::Directory && entry.size() == 0 && item.size == 0,
                    "invalid directory"
                );
                if let Some(path) = dst {
                    DirBuilder::new().mode(0o700).create(path)?;
                }
                digest(io::empty(), io::sink())?
            }
            Kind::Link => {
                ensure!(
                    ty == EntryType::Symlink && entry.size() == 0,
                    "invalid link"
                );
                let target = long_link
                    .or_else(|| entry.link_name_bytes().map(|t| t.into_owned()))
                    .context("missing target")?;
                ensure!(target.len() as u64 == item.size, "incorrect link size");
                skipped.push(&item.path);
                digest(target.as_slice(), io::sink())?
            }
            Kind::File => {
                ensure!(
                    ty == EntryType::Regular && entry.size() == item.size,
                    "incorrect file size"
                );
                let mut file = dst
                    .map(|path| {
                        OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(path)
                    })
                    .transpose()?;
                let mut sink = io::sink();
                let writer: &mut dyn Write = match &mut file {
                    Some(f) => f,
                    None => &mut sink,
                };
                digest(&mut entry, writer)?
            }
        };
        ensure!(hash == item.sha256, "checksum mismatch");
    }
    ensure!(entries.next().is_none(), "extra archive member");
    // tar consumed the first end block. Require the second and check gzip CRC/EOF.
    let mut gzip = tar.into_inner();
    let mut end = [0; 512];
    gzip.read_exact(&mut end)?;
    ensure!(
        end == [0; 512] && gzip.read(&mut [0])? == 0 && gzip.into_inner().read(&mut [0])? == 0,
        "unexpected trailing data"
    );
    let mut result =
        serde_json::json!({"ok":!m.summary.incomplete,"snapshot":m.summary,"links":skipped});
    if let Some(output) = output {
        result["directory"] = serde_json::json!(output.keep());
        result["instructions"]=serde_json::json!("Stop Vynkor. Check failed paths and skipped links. Move current data aside, copy each source-N into its corresponding empty original directory (numbered from zero), then restart Vynkor. Never merge old SQLite sidecars.");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn hostile_members_leave_no_output() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("manual-1.tar.gz");
        for (name, ty, size) in [
            ("/absolute", EntryType::Regular, 1),
            ("source-0/../escape", EntryType::Regular, 1),
            ("source-0/file", EntryType::Symlink, 0),
            ("source-0/file", EntryType::Link, 0),
            ("source-0/file", EntryType::Regular, 0),
            ("source-0/file", EntryType::Regular, 1),
        ] {
            let manifest=json!({"version":1,"id":"manual-1","automatic":false,"created_ms":1,"sources":["/data"],"failed":[],"incomplete":false,"entries":[
 {"path":"source-0","kind":"Directory","size":0,"sha256":digest(io::empty(),io::sink())?},
 {"path":name,"kind":"File","size":size,"sha256":digest(&b"y"[..],io::sink())?}
 ]}).to_string();
            let mut tar = Builder::new(GzEncoder::new(File::create(&path)?, Compression::fast()));
            tar.append_data(
                &mut header(EntryType::Regular, manifest.len() as u64),
                MANIFEST,
                manifest.as_bytes(),
            )?;
            tar.append_data(
                &mut header(EntryType::Directory, 0),
                "source-0",
                io::empty(),
            )?;
            let mut h = header(ty, 1);
            h.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            if ty != EntryType::Regular {
                h.set_link_name_literal("/outside")?;
            }
            h.set_cksum();
            tar.append(&h, &b"x"[..])?;
            tar.into_inner()?.finish()?;
            assert!(inspect(dir.path(), "manual-1", true).is_err());
            assert_eq!(dir.path().read_dir()?.count(), 1);
        }
        assert!(room(dir.path(), u64::MAX).is_err());
        Ok(())
    }
}
