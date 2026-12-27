mod snapshot;
use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use snapshot::Summary;
use std::{
    env,
    fs::{self, DirBuilder, Permissions},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use vynkor_plugin_runtime::{Handler, Kernel, Registration};
use vynkor_sdk::{proto::PluginManifest, VynkorClient, VynkorError};

const ACTIONS: [&str; 6] = [
    "backup_status",
    "backup_create",
    "backup_list",
    "backup_verify",
    "backup_delete",
    "backup_extract",
];
const VERSION: &str = env!("CARGO_PKG_VERSION");
struct Config {
    sources: Vec<PathBuf>,
    dir: PathBuf,
    keep: usize,
    every_ms: u64,
}
impl Config {
    fn load() -> Result<Self> {
        Self::parse(
            &env::var("BACKUP_PLUGIN_SOURCES").unwrap_or_default(),
            &env::var("BACKUP_PLUGIN_DIR").unwrap_or_default(),
            &env::var("BACKUP_PLUGIN_KEEP").unwrap_or("14".into()),
            &env::var("BACKUP_PLUGIN_EVERY_HOURS").unwrap_or("24".into()),
        )
    }
    fn parse(list: &str, dir: &str, keep: &str, hours: &str) -> Result<Self> {
        let keep = keep
            .parse()
            .context("set BACKUP_PLUGIN_KEEP to a positive integer")?;
        ensure!(keep > 0, "set BACKUP_PLUGIN_KEEP above zero");
        let every_ms = hours
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(3600000))
            .context("set BACKUP_PLUGIN_EVERY_HOURS to a nonnegative hour count")?;
        let mut sources = vec![];
        for name in list.split(',') {
            let p = Path::new(name.trim());
            ensure!(
                p.is_absolute() && p.is_dir() && !p.is_symlink(),
                "set BACKUP_PLUGIN_SOURCES to absolute source directories"
            );
            sources.push(p.canonicalize()?);
        }
        let p = Path::new(dir);
        ensure!(
            p.is_absolute() && !p.is_symlink(),
            "set BACKUP_PLUGIN_DIR to a dedicated absolute directory"
        );
        let dir = p
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .zip(p.file_name())
            .map(|(parent, name)| parent.join(name))
            .context("create the parent of BACKUP_PLUGIN_DIR")?;
        for src in &sources {
            ensure!(
                !dir.starts_with(src) && !src.starts_with(&dir),
                "choose BACKUP_PLUGIN_DIR outside and separate from all sources"
            );
        }
        if !dir.try_exists()? {
            DirBuilder::new().mode(0o700).create(&dir)?;
        }
        ensure!(
            dir.is_dir() && !dir.is_symlink(),
            "choose a dedicated backup directory"
        );
        if dir.metadata()?.permissions().mode() & 0o777 != 0o700 {
            ensure!(
                dir.read_dir()?.next().is_none(),
                "set permissions on the dedicated BACKUP_PLUGIN_DIR to 0700"
            );
            fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
        }
        Ok(Self {
            sources,
            dir,
            keep,
            every_ms,
        })
    }
    fn ids(&self) -> Result<Vec<String>> {
        let mut ids = vec![];
        for entry in self.dir.read_dir()? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.strip_suffix(".tar.gz"))
                .filter(|s| timestamp(s).is_some())
            {
                ids.push(id.to_string());
            }
        }
        ids.sort_by_cached_key(|s| std::cmp::Reverse(timestamp(s)));
        Ok(ids)
    }
    fn create(&self, now: u64, automatic: bool, label: Option<String>) -> Result<Value> {
        let prefix = if automatic { "auto" } else { "manual" };
        let mut stamp = now;
        while self
            .dir
            .join(format!("{prefix}-{stamp}.tar.gz"))
            .try_exists()?
        {
            stamp = stamp.checked_add(1).context("clock overflow")?;
        }
        let summary = snapshot::create(
            &self.dir,
            Summary {
                id: format!("{prefix}-{stamp}"),
                label,
                automatic,
                created_ms: now,
                incomplete: false,
                failed: vec![],
                sources: self.sources.clone(),
            },
        )?;
        if automatic {
            self.prune()?;
        }
        Ok(json!({"ok":!summary.incomplete,"snapshot":summary}))
    }
    /// Keep the newest `keep` complete and the newest `keep` incomplete automatic
    /// snapshots. Separate counts: a source that always fails must neither push
    /// out the last good copy nor fill the disk.
    fn prune(&self) -> Result<()> {
        let (mut complete, mut incomplete) = (0, 0);
        for id in self.ids()?.iter().filter(|s| s.starts_with("auto-")) {
            let path = self.dir.join(format!("{id}.tar.gz"));
            let whole = snapshot::summary(&path, id).is_ok_and(|s| !s.incomplete);
            let seen = if whole {
                &mut complete
            } else {
                &mut incomplete
            };
            *seen += 1;
            if *seen > self.keep {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }
    fn due(&self, now: u64) -> Result<bool> {
        if self.every_ms == 0 {
            return Ok(false);
        }
        let last = self
            .ids()?
            .into_iter()
            .find(|s| s.starts_with("auto-"))
            .and_then(|s| timestamp(&s));
        Ok(last.is_none_or(|t| now.saturating_sub(t) >= self.every_ms))
    }
    fn run(&self, action: &str, params: &[u8], now: u64) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            id: Option<String>,
            label: Option<String>,
        }
        let args: Args = serde_json::from_slice(if params.is_empty() { b"{}" } else { params })
            .context("check action parameters")?;
        match action {
            "backup_create" => {
                ensure!(
                    args.label.as_ref().is_none_or(|s| s.len() <= 256),
                    "use a label up to 256 bytes"
                );
                self.create(now, false, args.label)
            }
            "backup_list" => {
                let mut snapshots = vec![];
                for id in self.ids()? {
                    let path = self.dir.join(format!("{id}.tar.gz"));
                    snapshots.push(match snapshot::summary(&path, &id) {
                        Ok(s) => json!(s),
                        Err(_) => json!({"id":id,"unreadable":true}),
                    });
                }
                Ok(json!({"snapshots":snapshots}))
            }
            "backup_verify" | "backup_extract" | "backup_delete" => {
                let id = args
                    .id
                    .filter(|s| timestamp(s).is_some())
                    .context("choose an id from backup_list")?;
                if action == "backup_delete" {
                    let deleted = match fs::remove_file(self.dir.join(format!("{id}.tar.gz"))) {
                        Ok(()) => true,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                        Err(e) => return Err(e.into()),
                    };
                    Ok(json!({"deleted":deleted}))
                } else {
                    snapshot::inspect(&self.dir, &id, action == "backup_extract")
                }
            }
            _ => anyhow::bail!("choose a declared backup action"),
        }
    }
}
fn timestamp(id: &str) -> Option<u64> {
    let (kind, t) = id.split_once('-')?;
    let n = t.parse::<u64>().ok()?;
    (matches!(kind, "manual" | "auto") && n.to_string() == t).then_some(n)
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

struct Backup {
    config: Result<Config, String>,
    kernel: Kernel,
    lock: Arc<tokio::sync::Mutex<()>>,
}
impl Backup {
    async fn work(
        self: &Arc<Self>,
        action: String,
        params: Vec<u8>,
        automatic: bool,
    ) -> Result<Value, String> {
        let guard = self.lock.clone().lock_owned().await;
        let engine = self.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let cfg = engine.config.as_ref().map_err(Clone::clone)?;
            let now = now_ms();
            if cfg.dir.canonicalize().as_ref().ok() != Some(&cfg.dir)
                || !cfg
                    .dir
                    .metadata()
                    .is_ok_and(|m| m.is_dir() && m.permissions().mode() & 0o777 == 0o700)
            {
                return Err(
                    "ERR_BACKUP_DIR: restore the private backup directory and restart".into(),
                );
            }
            if automatic
                && !cfg
                    .due(now)
                    .map_err(|_| "ERR_BACKUP_SCHEDULE: check backup directory permissions")?
            {
                return Ok(Value::Null);
            }
            let result = if automatic {
                cfg.create(now, true, None)
            } else {
                cfg.run(&action, &params, now)
            };
            if action == "backup_create" {
                let ok = result.as_ref().is_ok_and(|v| v["ok"] == true);
                engine
                    .kernel
                    .publish("plugin.backup.finished", &json!({"ok": ok}));
            }
            result.map_err(|e| {
                format!(
                    "ERR_BACKUP_ACTION: check parameters, disk access and archive integrity ({e})"
                )
            })
        })
        .await
        .map_err(|_| "ERR_BACKUP_WORKER: restart backup")?
    }
}
struct Service(Arc<Backup>);
#[async_trait]
impl Handler for Service {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        if action == "backup_status" {
            let cfg = &self.0.config;
            return Ok(json!({
                "version": VERSION,
                "ok": cfg.is_ok(),
                "checks": [{"name":"configuration", "ok":cfg.is_ok(),
                            "detail":cfg.as_ref().err().cloned().unwrap_or_default()}]
            }));
        }
        self.0.work(action.into(), params.to_vec(), false).await
    }
}
#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let client = VynkorClient::connect_from_env().await?;
    let config =
        Config::load().map_err(|e| format!("ERR_BACKUP_CONFIG: check backup settings ({e})"));
    serve(client, config).await
}
async fn serve(client: VynkorClient, config: Result<Config, String>) -> Result<(), VynkorError> {
    let manifest = PluginManifest {
        permissions: [
            "PERMISSION_FILES_READ",
            "PERMISSION_FILES_WRITE",
            "PERMISSION_EVENT_PUBLISH",
        ]
        .map(String::from)
        .to_vec(),
        actions: ACTIONS.map(String::from).to_vec(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    };
    vynkor_plugin_runtime::serve(
        client,
        Registration {
            plugin_id: "backup",
            version: VERSION,
            manifest,
        },
        |kernel| {
            let backup = Arc::new(Backup {
                kernel,
                config,
                lock: Default::default(),
            });
            if backup.config.as_ref().is_ok_and(|cfg| cfg.every_ms != 0) {
                let worker = backup.clone();
                tokio::spawn(async move {
                    loop {
                        // A failed run copies everything again, so do not repeat it every minute.
                        let mut pause = Duration::from_secs(60);
                        if let Err(error) = worker.work("backup_create".into(), vec![], true).await
                        {
                            eprintln!("{error}");
                            pause = Duration::from_secs(3600);
                        }
                        tokio::time::sleep(pause).await;
                    }
                });
            }
            Arc::new(Service(backup))
        },
    )
    .await?
    .exit()
}

#[cfg(test)]
mod tests;
