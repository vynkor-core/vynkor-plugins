mod cli;
#[cfg(test)]
mod tests;

use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, LazyLock};
use vynkor_plugin_runtime::{Handler, Registration};
use vynkor_sdk::{proto::PluginManifest, VynkorClient, VynkorError};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 8] = [
    "docker_status",
    "container_list",
    "container_logs",
    "container_stats",
    "container_start",
    "container_stop",
    "container_restart",
    "docker_disk",
];
const INVALID: &str = "ERR_DOCKER_INPUT: check the action parameters and provide an exact container name or full ID where required";

struct Docker {
    binary: Result<String, String>,
    allowed: String,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Params {
    all: bool,
    query: String,
    name: Option<String>,
    lines: Option<u16>,
    since_minutes: Option<u32>,
}

#[derive(Serialize)]
struct Container<'a> {
    id: &'a str,
    name: &'a str,
    image: &'a str,
    state: &'a str,
    health: Option<&'a str>,
    ports: &'a str,
    uptime: Option<&'a str>,
    compose_project: String,
}

fn parse(row: &str) -> Result<Container<'_>, String> {
    let error = "ERR_DOCKER_FORMAT: verify the CLI supports formatted ps output";
    let cols: Vec<_> = row.splitn(7, '|').collect();
    let [id, name, image, state, status, ports, project] = cols[..] else {
        return Err(error.into());
    };
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || name.is_empty() {
        return Err(error.into());
    }
    let health = ["healthy", "unhealthy", "starting"]
        .into_iter()
        .find(|h| status.contains(&format!("({h})")))
        .or_else(|| status.contains("(health: starting)").then_some("starting"));
    let uptime = status
        .strip_prefix("Up ")
        .map(|s| s.split(" (").next().unwrap_or_default());
    Ok(Container {
        id,
        name,
        image,
        state,
        health,
        ports,
        uptime,
        compose_project: serde_json::from_str(project).map_err(|_| error)?,
    })
}

fn strip_escapes(text: &str) -> std::borrow::Cow<'_, str> {
    static ESC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:\x1b\[|\x{9b})[0-?]*[ -/]*[@-~]|(?:\x1b\]|\x{9d})[^\x07\x1b\n]*(?:\x07|\x1b\\)?|\x1b[ -/]*[0-~]|[\x00-\x08\x0b-\x1f\x7f-\x{9f}]").unwrap()
    });
    ESC.replace_all(text, "")
}

fn clean(text: &str) -> String {
    static SECRET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)password|passwd|passphrase|pass\b|pwd\b|auth\b|session[ _-]?id|client[ _-]?key|token|secret|api[ _-]?key|access[ _-]?key|private[ _-]?key|authorization|bearer\s|cookie|credential|://[^/\s]+@|eyJ[\w-]+\.[\w-]+\.|(?:gh[pousr]_|sk-|AKIA)[a-z0-9_-]{12,}").unwrap()
    });
    let mut private_key = false;
    strip_escapes(text)
        .lines()
        .map(|line| {
            if line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----") {
                private_key = true;
            }
            if private_key || SECRET.is_match(line) {
                if line.contains("-----END ") && line.contains("PRIVATE KEY-----") {
                    private_key = false;
                }
                "[REDACTED]"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[async_trait]
impl Handler for Docker {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        if action == "docker_status" {
            let result = match &self.binary {
                Ok(bin) => cli::run(bin, &["version"]).await,
                Err(e) => Err(e.clone()),
            };
            return Ok(
                json!({"version":VERSION,"ok":result.is_ok(),"checks":[{"name":"engine","ok":result.is_ok(),"detail":result.err().unwrap_or_default()}]}),
            );
        }
        let bin = self.binary.as_ref().map_err(Clone::clone)?;
        let p: Params = if params.is_empty() {
            Params::default()
        } else {
            serde_json::from_slice(params).map_err(|_| INVALID)?
        };
        match action {
            "docker_disk" => {
                return Ok(
                    json!({"usage":strip_escapes(&cli::run(bin,&["system","df"]).await?).trim_end()}),
                )
            }
            "container_stats" if p.name.is_none() => {
                return Ok(
                    json!({"stats":strip_escapes(&cli::run(bin,&["stats","--no-stream"]).await?).trim_end()}),
                )
            }
            "container_list" => {}
            "container_logs" | "container_start" | "container_stop" | "container_restart"
            | "container_stats" => {
                if p.name.as_deref().is_none_or(str::is_empty) {
                    return Err(INVALID.into());
                }
            }
            _ => return Err("ERR_DOCKER_ACTION: choose an action from the docker manifest".into()),
        }
        let lines = p.lines.unwrap_or(100);
        if !(1..=1000).contains(&lines) || p.since_minutes == Some(0) {
            return Err("ERR_DOCKER_RANGE: use 1..1000 lines and positive since_minutes".into());
        }
        // JSON quoting prevents a project label from introducing extra records.
        let label = if bin == "podman" {
            r#"{{json (index .Labels "com.docker.compose.project")}}"#
        } else {
            r#"{{json (.Label "com.docker.compose.project")}}"#
        };
        let format = [
            "{{.ID}}",
            "{{.Names}}",
            "{{.Image}}",
            "{{.State}}",
            "{{.Status}}",
            "{{.Ports}}",
            label,
        ]
        .join("|");
        let mut args = vec!["ps", "--no-trunc", "--format", &format];
        if action != "container_list" || p.all {
            args.push("--all")
        }
        let rows = cli::run(bin, &args).await?;
        let mut containers = rows.lines().map(parse).collect::<Result<Vec<_>, _>>()?;
        if action == "container_list" {
            let query = p.query.to_lowercase();
            containers.retain(|c| {
                [c.name, c.image, c.id, &c.compose_project]
                    .iter()
                    .any(|v| v.to_lowercase().contains(&query))
            });
            return Ok(json!({"containers":containers}));
        }
        let name = p.name.ok_or(INVALID)?;
        containers.retain(|c| c.name == name || c.id == name);
        let [c] = containers.as_slice() else {
            return Err("ERR_DOCKER_TARGET: use container_list with all=true and choose a unique exact name or full ID".into());
        };
        match action {
            "container_logs" => {
                let tail = lines.to_string();
                let mut args = vec!["logs", "--tail", &tail];
                let since;
                if let Some(m) = p.since_minutes {
                    since = format!("{m}m");
                    args.extend(["--since", &since])
                }
                args.extend(["--", c.id]);
                Ok(json!({"name":c.name,"logs":clean(&cli::run(bin,&args).await?)}))
            }
            "container_stats" => Ok(
                json!({"stats":strip_escapes(&cli::run(bin,&["stats","--no-stream","--",c.id]).await?).trim_end()}),
            ),
            "container_start" | "container_stop" | "container_restart" => {
                if self.allowed.trim() != "*"
                    && !self.allowed.split(',').any(|n| n.trim() == c.name)
                {
                    return Err("ERR_DOCKER_DENIED: ask the operator to allow this name in DOCKER_PLUGIN_ALLOWED".into());
                }
                let command = action.trim_start_matches("container_");
                cli::run(bin, &[command, "--", c.id]).await?;
                Ok(json!({"ok":true,"name":c.name,"id":c.id}))
            }
            _ => Err(INVALID.into()),
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let setting = std::env::var("DOCKER_PLUGIN_BINARY").unwrap_or_else(|_| "auto".into());
    let docker = Docker {
        binary: cli::binary(&setting).map(str::to_owned),
        allowed: std::env::var("DOCKER_PLUGIN_ALLOWED").unwrap_or_default(),
    };
    let client = VynkorClient::connect_from_env().await?;
    let reg = Registration {
        plugin_id: "docker",
        version: VERSION,
        manifest: PluginManifest {
            permissions: vec!["PERMISSION_SYSTEM".into()],
            actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
            action_specs: vynkor_plugin_manifest::action_specs(),
            ..Default::default()
        },
    };
    vynkor_plugin_runtime::serve(client, reg, move |_| Arc::new(docker))
        .await?
        .exit()
}
