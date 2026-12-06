use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bebox_abi::{Cartridge, CartridgeManifest};
use bebox_core::CartridgeSource;
use bebox_runtime::{BeboxEngine, HyperOutbound, SystemClock, SystemRng, serve_engine};

use crate::handlers;

const BEBOX_TOML_TEMPLATE: &str = include_str!("../config/bebox.toml");
const SCHEMA_SQL: &str = include_str!("../config/schema.sql");

pub const DEFAULT_LISTEN: &str = "127.0.0.1:47291";

pub fn default_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("SOPHIE_DATA_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("sophie");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".local/share/sophie");
    }
    PathBuf::from(".sophie")
}

/// Builds an in-memory `bebox` Cartridge for `sophie` pointing `[sql]` at `data_dir/sql`.
pub fn build_cartridge(data_dir: &Path, listen: &str) -> Result<Cartridge, String> {
    let sql_dir = data_dir.join("sql");
    std::fs::create_dir_all(&sql_dir)
        .map_err(|e| format!("failed to create sophie sql dir `{}`: {e}", sql_dir.display()))?;

    let sql_dir_str = sql_dir
        .to_str()
        .ok_or_else(|| "sophie data dir must be valid UTF-8".to_string())?
        .replace('\\', "/");

    let config_toml = BEBOX_TOML_TEMPLATE
        .replace("__SOPHIE_LISTEN__", listen)
        .replace("__SOPHIE_SQL_DIR__", &sql_dir_str);

    let mut modules = BTreeMap::new();
    modules.insert("schema.sql".to_string(), SCHEMA_SQL.as_bytes().to_vec());
    modules.insert(
        "handlers/sophie.rs".to_string(),
        b"// Tier 2 native Rust handlers compiled into sophie\n".to_vec(),
    );

    Ok(Cartridge {
        manifest: CartridgeManifest {
            name: "sophie".to_string(),
            version: 1,
            created_at_ms: 0,
        },
        config_toml,
        lock_toml: None,
        modules,
    })
}

/// Opens an embedded `BeboxEngine` with `rodedb` `[sql]`, native `/mcp`, and all `sophie` handlers registered.
pub fn open_engine(data_dir: &Path, listen: &str) -> Result<(Arc<BeboxEngine>, bebox_runtime::HttpsClient), String> {
    let cartridge = build_cartridge(data_dir, listen)?;
    let source = CartridgeSource::new_embedded(&cartridge);

    let outbound = Arc::new(HyperOutbound::new(tokio::runtime::Handle::current()));
    let client = outbound.client().clone();

    let engine = BeboxEngine::open_from_source(
        &source,
        "bebox.toml",
        Arc::new(SystemClock::new()),
        Arc::new(SystemRng::new()),
        outbound,
        false,
    )?;

    handlers::register_all(&engine);
    Ok((engine, client))
}

/// Starts the embedded `bebox` HTTP + native `/mcp` server for `sophie`.
pub async fn run_server(data_dir: PathBuf, listen: String) -> Result<(), String> {
    let (engine, client) = open_engine(&data_dir, &listen)?;
    tracing::info!(
        listen = %listen,
        data_dir = %data_dir.display(),
        mcp = %format!("http://{listen}/mcp"),
        "sophie server ready (bebox + rodedb)"
    );
    serve_engine(engine, client, None, Some(listen)).await
}
