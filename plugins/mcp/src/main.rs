mod transport;
type Map<T> = std::collections::BTreeMap<String, T>;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};
use transport::{Session, PROTOCOL, RPC};
use vynkor_plugin_runtime::{Handler, Kernel, Registration};
use vynkor_sdk::{proto::PluginManifest, VynkorClient, VynkorError};

const CONFIG: &str =
    "ERR_MCP_CONFIG: check MCP_PLUGIN_SERVERS_FILE and remove group/other write permissions";
const STORE: &str = "ERR_MCP_TRUST: check trust records and permissions in VYN_DATA_DIR";
const PARAM:&str="ERR_MCP_INPUT: provide a configured server, listed tool and object arguments or check search fields";
const TRUST: &str = "ERR_MCP_UNTRUSTED: use mcp_call_confirmed with user approval";
const OFF: &str = "ERR_MCP_SERVER: choose an enabled server from mcp_servers";
const IDLE: Duration = Duration::from_secs(600);
const LIMIT: usize = 100_000;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    command: String,
    args: Vec<String>,
    env: Map<String>,
    secret_env: Map<String>,
    cwd: Option<PathBuf>,
    url: Option<String>,
    secret_headers: Map<String>,
    trusted_tools: Vec<String>,
    #[serde(default = "enabled")]
    enabled: bool,
}
fn enabled() -> bool {
    true
}
#[derive(Deserialize)]
struct File {
    servers: Map<Config>,
}
fn load(path: &Path) -> Result<Map<Config>, String> {
    let f = fs::File::open(path).map_err(|_| CONFIG)?;
    let meta = f.metadata().map_err(|_| CONFIG)?;
    if !meta.is_file() || meta.permissions().mode() & 0o022 != 0 {
        return Err(CONFIG.into());
    }
    let file: File = serde_json::from_reader(f).map_err(|_| CONFIG)?;
    for (name, c) in &file.servers {
        let valid = if let Some(url) = &c.url {
            c.command.is_empty()
                && c.args.is_empty()
                && c.env.is_empty()
                && c.secret_env.is_empty()
                && c.cwd.is_none()
                && url::Url::parse(url).is_ok_and(|u| {
                    u.scheme() == "https"
                        && u.has_host()
                        && u.username().is_empty()
                        && u.password().is_none()
                })
        } else {
            !c.command.trim().is_empty()
                && (!c.command.contains('/') || Path::new(&c.command).is_absolute())
                && c.secret_headers.is_empty()
                && c.env
                    .keys()
                    .chain(c.secret_env.keys())
                    .all(|key| !key.is_empty() && !key.contains(['=', '\0']))
        };
        if name.trim().is_empty() || !valid {
            return Err(CONFIG.into());
        }
    }
    Ok(file.servers)
}

#[derive(Serialize, Deserialize, Clone)]
struct Pin {
    approved: String,
    current: String,
    revoked: bool,
}
#[derive(Serialize, Deserialize)]
struct Tool {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(rename = "inputSchema")]
    schema: Value,
    #[serde(skip_deserializing)]
    trusted: bool,
}
fn hash(data: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn approve(path: &Path, c: &Config, tools: &mut [Tool]) -> Result<Map<Pin>, String> {
    if c.trusted_tools.is_empty() {
        return Ok(Map::new());
    }
    let mut pins: Map<Pin> = match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|_| STORE)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        _ => return Err(STORE.into()),
    };
    let mut dirty = false;
    for t in tools {
        if !c.trusted_tools.contains(&t.name) {
            continue;
        }
        let current = hash(json!([t.description, t.schema]).to_string());
        let pin = pins.entry(t.name.clone()).or_insert_with(|| {
            dirty = true;
            Pin {
                approved: current.clone(),
                current: current.clone(),
                revoked: false,
            }
        });
        if pin.current != current || pin.approved != current && !pin.revoked {
            pin.current = current;
            pin.revoked = true;
            dirty = true;
        }
        t.trusted = !pin.revoked;
    }
    if dirty {
        let temp = path.with_extension("tmp");
        fs::write(&temp, json!(pins).to_string())
            .and_then(|_| fs::rename(temp, path))
            .map_err(|_| STORE)?;
    }
    Ok(pins)
}

#[derive(Default)]
struct State {
    session: Option<Session>,
    last: Option<Instant>,
    retry: Option<Instant>,
    failures: u32,
    error: Option<String>,
    count: usize,
    pins: Map<Pin>,
}
impl State {
    fn fail(&mut self, error: String, now: Instant) {
        self.session = None;
        self.error = Some(error);
        self.retry = Some(now + Duration::from_secs(1 << self.failures.min(6)));
        self.failures = self.failures.saturating_add(1);
    }
    fn expire(&mut self, now: Instant) {
        if self.session.as_ref().is_some_and(Session::closed) {
            self.fail(
                "ERR_MCP_CLOSED: check server exit and retry later".into(),
                now,
            )
        } else if self.last.is_some_and(|t| now.duration_since(t) >= IDLE) {
            if let Some(session) = self.session.take() {
                session.close();
            }
        }
    }
}
struct Server {
    name: String,
    c: Config,
    path: PathBuf,
    state: Mutex<State>,
}
impl Server {
    fn snapshot(&self) -> Value {
        let mut info = json!({"server":self.name,"state":"busy","trust_file":self.path.file_name().and_then(|s|s.to_str())});
        if let Ok(mut s) = self.state.try_lock() {
            let now = Instant::now();
            s.expire(now);
            info["state"] = json!(if !self.c.enabled {
                "disabled"
            } else if s.session.is_some() {
                "ready"
            } else if s.retry.is_some_and(|t| t > now) {
                "backoff"
            } else {
                "stopped"
            });
            info["last_error"] = json!(s.error);
            info["tool_count"] = json!(s.count);
            info["hashes"] = json!(s.pins);
        }
        info
    }
    async fn run(&self, k: &Kernel, call: Option<(&str, &Value, bool)>) -> Result<Value, String> {
        if !self.c.enabled {
            return Err(OFF.into());
        }
        if let Some((tool, _, false)) = call {
            if !self.c.trusted_tools.iter().any(|n| n == tool) {
                return Err(TRUST.into());
            }
        }
        let mut s = tokio::time::timeout(Duration::from_secs(10), self.state.lock())
            .await
            .map_err(|_| "ERR_MCP_BUSY: retry this server later")?;
        let now = Instant::now();
        s.expire(now);
        if s.retry.is_some_and(|t| t > now) {
            return Err("ERR_MCP_BACKOFF: retry later".into());
        }
        let mut session = s.session.take();
        let result = tokio::time::timeout(Duration::from_secs(30), async {
            let client = match session.as_mut() {
                Some(client) => client,
                None => session.insert(Session::open(&self.c, k).await?),
            };
            let mut tools = list(client).await?;
            s.count = tools.len();
            s.pins = approve(&self.path, &self.c, &mut tools)?;
            let Some((name, args, confirmed)) = call else {
                return Ok(json!(tools));
            };
            let tool = tools.iter().find(|t| t.name == name).ok_or(PARAM)?;
            if !confirmed && !tool.trusted {
                return Err(TRUST.to_string());
            }
            let result = client
                .request("tools/call", json!({"name":name,"arguments":args}))
                .await?;
            summarize(result)
        })
        .await
        .unwrap_or_else(|_| Err("ERR_MCP_TIMEOUT: check server before retrying".into()));
        let now = Instant::now();
        if let Err(e) = &result {
            // A server that rejects one request is still healthy.
            let healthy = e == TRUST || e == PARAM || e.starts_with(RPC);
            if !healthy || session.is_none() {
                s.fail(e.clone(), now);
                return result;
            }
        }
        s.session = session;
        s.last = Some(now);
        s.retry = None;
        s.error = None;
        s.failures = 0;
        result
    }
}
async fn list(client: &mut Session) -> Result<Vec<Tool>, String> {
    let mut params = json!({});
    let mut tools = vec![];
    let mut names = std::collections::HashSet::new();
    let mut bytes = 0;
    for _ in 0..64 {
        let page = client.request("tools/list", params).await?;
        bytes += page.to_string().len();
        if bytes > 4 * 1024 * 1024 {
            return Err(PROTOCOL.into());
        }
        for item in page["tools"].as_array().ok_or(PROTOCOL)? {
            let t: Tool = serde_json::from_value(item.clone()).map_err(|_| PROTOCOL)?;
            if t.name.is_empty() || !names.insert(t.name.clone()) || !t.schema.is_object() {
                return Err(PROTOCOL.into());
            }
            tools.push(t);
        }
        if page["nextCursor"].is_null() {
            return Ok(tools);
        }
        params = json!({"cursor":page["nextCursor"].as_str().ok_or(PROTOCOL)?});
    }
    Err(PROTOCOL.into())
}

fn summarize(result: Value) -> Result<Value, String> {
    let mut remaining = LIMIT;
    let mut content = vec![];
    let mut truncated = false;
    for block in result["content"].as_array().ok_or(PROTOCOL)? {
        if content.len() >= 256 {
            truncated = true;
            break;
        }
        let data = block.get("resource").unwrap_or(block);
        if let Some(text) = data["text"].as_str().filter(|_| block["type"] != "image") {
            let mut end = remaining.min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1
            }
            truncated |= end < text.len();
            remaining -= end;
            content.push(json!({"type":"text","text":&text[..end]}));
        } else if let Some(b64) = data["data"].as_str().or_else(|| data["blob"].as_str()) {
            let size = b64.trim_end_matches('=').len() * 3 / 4;
            let kind = block["type"]
                .as_str()
                .unwrap_or("binary")
                .chars()
                .take(32)
                .collect::<String>();
            let mime = data["mimeType"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(128)
                .collect::<String>();
            content.push(json!({"type":kind,"mimeType":mime,"bytes":size}));
        } else {
            truncated = true
        }
    }
    let mut out =
        json!({"content":content,"isError":result["isError"]==true,"truncated":truncated});
    if let Some(v) = result.get("structuredContent") {
        if v.to_string().len() <= remaining {
            out["structuredContent"] = v.clone()
        } else {
            out["truncated"] = json!(true)
        }
    }
    Ok(out)
}

struct Mcp {
    kernel: Kernel,
    servers: Map<Arc<Server>>,
    error: Option<String>,
}
impl Mcp {
    fn new(kernel: Kernel, file: &Path, dir: &Path) -> Self {
        let config = load(file).and_then(|map| {
            if dir.as_os_str().is_empty() {
                return Err(STORE.to_string());
            }
            fs::create_dir_all(dir).map_err(|_| STORE)?;
            Ok(map)
        });
        let error = config.as_ref().err().cloned();
        let servers = config
            .unwrap_or_default()
            .into_iter()
            .map(|(name, c)| {
                let path = dir.join(format!("mcp-{}.json", hash(&name)));
                let mut state = State::default();
                if let Ok(data) = fs::read(&path) {
                    state.pins = serde_json::from_slice(&data).unwrap_or_default();
                }
                (
                    name.clone(),
                    Arc::new(Server {
                        name,
                        c,
                        path,
                        state: Mutex::new(state),
                    }),
                )
            })
            .collect();
        Self {
            kernel,
            servers,
            error,
        }
    }
    async fn discover(&self, p: &Value) -> Result<Value, String> {
        let limit = p
            .get("limit")
            .map_or(Some(50), Value::as_u64)
            .filter(|n| (1..=200).contains(n))
            .ok_or(PARAM)? as usize;
        let query = p
            .get("query")
            .map_or(Some(""), Value::as_str)
            .ok_or(PARAM)?
            .to_lowercase();
        let mut jobs = tokio::task::JoinSet::new();
        for server in self.servers.values() {
            if let Some(filter) = p.get("server") {
                if filter != &server.name {
                    continue;
                }
            } else if !server.c.enabled {
                continue;
            }
            let k = self.kernel.clone();
            let server = server.clone();
            jobs.spawn(async move { (server.name.clone(), server.run(&k, None).await) });
        }
        if jobs.is_empty() && p.get("server").is_some() {
            return Err(OFF.into());
        }
        let mut tools = vec![];
        let mut errors = Map::new();
        let mut remaining = LIMIT;
        let mut truncated = false;
        while let Some(job) = jobs.join_next().await {
            let (name, result) = job.map_err(|_| PROTOCOL)?;
            match result {
                Ok(Value::Array(items)) => {
                    for mut item in items {
                        if tools.len() >= limit {
                            truncated = true;
                            break;
                        }
                        if ["name", "description"].iter().any(|field| {
                            item[field]
                                .as_str()
                                .is_some_and(|s| s.to_lowercase().contains(&query))
                        }) {
                            item["server"] = json!(name);
                            let size = item.to_string().len();
                            if size > remaining {
                                truncated = true;
                                continue;
                            }
                            remaining -= size;
                            tools.push(item);
                        }
                    }
                }
                Err(e) if p.get("server").is_some() => return Err(e),
                Err(e) => {
                    errors.insert(name, e);
                }
                _ => return Err(PROTOCOL.into()),
            }
        }
        Ok(json!({"tools":tools,"errors":errors,"truncated":truncated}))
    }
}
#[async_trait::async_trait]
impl Handler for Mcp {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        if action == "mcp_status" || action == "mcp_servers" {
            return Ok(
                json!({"configured":!self.servers.is_empty(),"error":self.error,"servers":self.servers.values().map(|s|s.snapshot()).collect::<Vec<_>>()}),
            );
        }
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        let p: Value = if params.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(params).map_err(|_| PARAM)?
        };
        if !p.is_object() {
            return Err(PARAM.into());
        }
        match action {
            "mcp_tools" => self.discover(&p).await,
            "mcp_call" | "mcp_call_confirmed" => {
                let server = self
                    .servers
                    .get(p["server"].as_str().ok_or(PARAM)?)
                    .ok_or(OFF)?;
                let tool = p["tool"].as_str().ok_or(PARAM)?;
                if !p["arguments"].is_object() {
                    return Err(PARAM.into());
                }
                server
                    .run(
                        &self.kernel,
                        Some((tool, &p["arguments"], action == "mcp_call_confirmed")),
                    )
                    .await
            }
            _ => Err("ERR_MCP_ACTION: choose an action from plugin.json".into()),
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let client = VynkorClient::connect_from_env().await?;
    let reg = Registration {
        plugin_id: "mcp",
        version: env!("CARGO_PKG_VERSION"),
        manifest: PluginManifest {
            permissions: vec!["PERMISSION_NETWORK".into(), "PERMISSION_SECRETS".into()],
            actions: [
                "mcp_status",
                "mcp_servers",
                "mcp_tools",
                "mcp_call",
                "mcp_call_confirmed",
            ]
            .map(String::from)
            .into(),
            action_specs: vynkor_plugin_manifest::action_specs(),
            ..Default::default()
        },
    };
    vynkor_plugin_runtime::serve(client, reg, |kernel| {
        let file = std::env::var_os("MCP_PLUGIN_SERVERS_FILE").unwrap_or_default();
        let dir = std::env::var_os("VYN_DATA_DIR").unwrap_or_default();
        let app = Arc::new(Mcp::new(kernel, Path::new(&file), Path::new(&dir)));
        let weak = Arc::downgrade(&app);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                let Some(app) = weak.upgrade() else { break };
                for server in app.servers.values() {
                    if let Ok(mut state) = server.state.try_lock() {
                        state.expire(Instant::now())
                    }
                }
            }
        });
        app
    })
    .await?
    .exit()
}

#[cfg(test)]
mod tests;
