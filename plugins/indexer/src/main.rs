//! `indexer` plugin binary — keeps chosen folders searchable by meaning.
//!
//! Served by `vynkor-plugin-runtime`; the engine and the scan timer reach
//! `vector-db` through its `Kernel` handle.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use indexer_plugin::config::Config;
use indexer_plugin::engine::Indexer;
use indexer_plugin::kernel::Kernel;
use serde_json::{json, Value};
use vynkor_plugin_runtime::Registration;
use vynkor_sdk::proto::PluginManifest;
use vynkor_sdk::{VynkorClient, VynkorError};

const PLUGIN_ID: &str = "indexer";
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");
const ACTIONS: [&str; 4] = [
    "index_search",
    "index_status",
    "index_rescan",
    "indexer_status",
];

fn manifest() -> PluginManifest {
    PluginManifest {
        // FILES_READ: reads the configured roots. STORAGE: vector-db's
        // actions are gated on it (caller and provider).
        permissions: vec!["PERMISSION_FILES_READ".into(), "PERMISSION_STORAGE".into()],
        actions: ACTIONS.iter().map(|s| s.to_string()).collect(),
        action_specs: vynkor_plugin_manifest::action_specs(),
        ..Default::default()
    }
}

struct RpcKernel(vynkor_plugin_runtime::Kernel);

#[async_trait]
impl Kernel for RpcKernel {
    async fn call(&self, action: &str, params: Value, timeout_ms: u32) -> Result<Value, String> {
        self.0.call(action, params, timeout_ms).await
    }
}

struct IndexerHandler(Arc<Indexer>);

#[async_trait]
impl vynkor_plugin_runtime::Handler for IndexerHandler {
    async fn handle(&self, action: &str, params: &[u8]) -> Result<Value, String> {
        handle_action(&self.0, action, params).await
    }
}

/// First scan shortly after boot (vector-db and ai may still be starting),
/// then every interval.
async fn background(engine: Arc<Indexer>) {
    if engine.config().roots.is_empty() {
        return;
    }
    tokio::time::sleep(Duration::from_secs(15)).await;
    let every = engine.config().interval_s;
    loop {
        match engine.scan(false).await {
            Ok(r) => println!(
                "[{PLUGIN_ID}] scan: {} indexed, {} unchanged, {} removed, {} failed in {} ms{}",
                r.indexed,
                r.unchanged,
                r.removed,
                r.failed,
                r.duration_ms,
                r.stopped.map(|s| format!(" ({s})")).unwrap_or_default()
            ),
            Err(e) => eprintln!("[{PLUGIN_ID}] scan: {e}"),
        }
        if every == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_secs(every)).await;
    }
}

async fn handle_action(
    engine: &Arc<Indexer>,
    action: &str,
    params_json: &[u8],
) -> Result<Value, String> {
    let params: Value = if params_json.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(params_json)
            .map_err(|e| format!("ERR_INDEXER_BAD_PARAMS: invalid JSON: {e}"))?
    };
    match action {
        "index_search" => {
            let query = params["query"]
                .as_str()
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .ok_or("ERR_INDEXER_BAD_PARAMS: query is required")?;
            if query.chars().count() > 2000 {
                return Err("ERR_INDEXER_BAD_PARAMS: query longer than 2000 characters".into());
            }
            let top_k = match &params["top_k"] {
                Value::Null => 5,
                v => v
                    .as_u64()
                    .filter(|k| (1..=25).contains(k))
                    .ok_or("ERR_INDEXER_BAD_PARAMS: top_k must be 1..25")?
                    as usize,
            };
            let prefix = match &params["path_prefix"] {
                Value::Null => None,
                Value::String(s) if s.starts_with('/') => Some(s.as_str()),
                _ => {
                    return Err(
                        "ERR_INDEXER_BAD_PARAMS: path_prefix must be an absolute path".into(),
                    )
                }
            };
            engine.search(query, top_k, prefix).await
        }
        "index_status" | "indexer_status" => Ok(engine.status()),
        "index_rescan" => {
            let full = match &params["full"] {
                Value::Null => false,
                Value::Bool(b) => *b,
                _ => return Err("ERR_INDEXER_BAD_PARAMS: full must be a boolean".into()),
            };
            if engine.config().roots.is_empty() {
                return Err(
                    "ERR_INDEXER_NOT_CONFIGURED: set INDEXER_PLUGIN_ROOTS to the folders to index"
                        .into(),
                );
            }
            if engine.status()["scanning"] == true {
                return Err("ERR_INDEXER_BUSY: a scan is already running".into());
            }
            // Scans can take minutes (embedding); run in the background.
            let e = engine.clone();
            tokio::spawn(async move {
                if let Err(err) = e.scan(full).await {
                    eprintln!("[{PLUGIN_ID}] rescan: {err}");
                }
            });
            Ok(json!({ "started": true, "full": full }))
        }
        other => Err(format!("unknown action: {other}")),
    }
}

async fn serve(client: VynkorClient, cfg: Config) -> Result<(), VynkorError> {
    if cfg.roots.is_empty() {
        eprintln!("[{PLUGIN_ID}] not configured: set INDEXER_PLUGIN_ROOTS");
    }
    let state_path = std::env::var("VYN_DATA_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .map(|d| std::path::Path::new(&d).join("index.json"));
    let reg = Registration {
        plugin_id: PLUGIN_ID,
        version: PLUGIN_VERSION,
        manifest: manifest(),
    };
    let served = vynkor_plugin_runtime::serve(client, reg, |kernel| {
        let engine = Arc::new(Indexer::new(Arc::new(RpcKernel(kernel)), cfg, state_path));
        println!("[{PLUGIN_ID}] registered with kernel");
        tokio::spawn(background(engine.clone()));
        Arc::new(IndexerHandler(engine))
    })
    .await?;
    println!("[{PLUGIN_ID}] shutting down");
    served.exit()
}

#[tokio::main]
async fn main() -> Result<(), VynkorError> {
    let (cfg, warnings) = Config::from_env();
    for w in warnings {
        eprintln!("[{PLUGIN_ID}] config: {w}");
    }
    let client = VynkorClient::connect_from_env().await?;
    serve(client, cfg).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use vynkor_plugin_runtime::testing;

    #[test]
    fn shipped_manifest_matches() {
        let shipped: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let names: Vec<&str> = shipped["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ACTIONS.to_vec());
        assert_eq!(shipped["version"], PLUGIN_VERSION);
        assert_eq!(shipped["plugin_id"], PLUGIN_ID);
    }

    /// Registration, then a search that round-trips vec_query through the
    /// kernel.
    #[tokio::test]
    async fn e2e_search_goes_through_the_kernel() {
        let (plugin, mut kernel) = testing::pair();
        let cfg = Config {
            roots: vec![],
            ..Config::default()
        };
        tokio::spawn(serve(plugin, cfg));
        assert_eq!(kernel.accept_registration().await.plugin_id, PLUGIN_ID);
        let r = kernel
            .call(
                "index_search",
                json!({"query": "beets", "top_k": 2}),
                |req| {
                    assert_eq!(req.action, "vec_query");
                    let p: Value = serde_json::from_slice(&req.params_json).unwrap();
                    assert_eq!(p["collection"], "files");
                    Some(Ok(
                        json!({"results": [{"id": "x:0", "score": 0.9, "text": "Soup\n\nbeets",
                    "metadata": {"path": "/d/soup.md", "chunk": 0, "title": "Soup"}}]}),
                    ))
                },
            )
            .await
            .unwrap();
        assert_eq!(r["results"][0]["path"], "/d/soup.md");
        assert_eq!(r["results"][0]["text"], "beets");
    }
}
