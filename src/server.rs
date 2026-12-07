use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bebox_abi::{Cartridge, CartridgeManifest};
use bebox_core::CartridgeSource;
use bebox_runtime::{BeboxEngine, HyperOutbound, SystemClock, SystemRng, serve_engine};

use crate::client::SophieClient;
use crate::handlers;
use crate::harvest::sessions::SessionPaths;
use crate::harvest::{
    HarvestOptions, discover_git_repos, fetch_tracked_repo_roots, fetch_watched_dirs, harvest_repo,
};
use crate::types::{
    DEFAULT_COMMIT_PENDING_TTL_DAYS, DEFAULT_PR_PENDING_TTL_DAYS,
    DEFAULT_SESSION_PENDING_TTL_DAYS, DecayPendingRequest, DecayPendingResponse,
};

const BEBOX_TOML_TEMPLATE: &str = include_str!("../config/bebox.toml");
const SCHEMA_SQL: &str = include_str!("../config/schema.sql");

pub const DEFAULT_LISTEN: &str = "127.0.0.1:47291";
pub const DEFAULT_HARVEST_INTERVAL_SECS: u64 = 900;

/// MCP `instructions` advertised by `sophie serve`'s native `/mcp` endpoint.
pub const MCP_INSTRUCTIONS: &str = "3-tier institutional engineering memory (L0 hot cache -> L1 high-scent index -> L2 lossless event log) and self-improving flywheel backed by bebox + rodedb. Call sophie_recall before editing unfamiliar or sensitive files for L0 rules/dead-ends plus L1 raw-event scent pointers; drill down into L2 history with sophie_search or read-only sophie_sql (BM25 + SQL over raw_events & lessons). Record zero-hop invariants, PR decisions, and dead-ends with sophie_learn (PR decisions trump earlier session brainstorms), harden recurring pitfalls into tests/CI/scripts with sophie_codify (or /sophie-codify), and after finishing a task where a recalled lesson helped, misled you, or proved obsolete, rate it with sophie_feedback (helpful/harmful/dismiss). When sophie_recall returns a pending_hint matching the files you are editing, distill durable invariants with sophie_learn(consume_event_ids=...) or dismiss noise once done; for repo-wide pending backlogs, do not interrupt the user's current task—briefly offer to run /sophie-distill at the end of your reply. Use branch_create + batched branch_call + branch_diff + branch_rm to dry-run speculative distillation passes without mutating main.";

#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// Background harvest sweep interval in seconds (`0` disables background harvesting).
    pub harvest_interval_secs: u64,
    /// Delay after server boot before the first background harvest sweep.
    pub harvest_initial_delay_secs: u64,
    /// Additional repository paths or parent workspace directories to scan for git repos.
    pub watch_dirs: Vec<PathBuf>,
    /// Optional explicit session storage paths for repo discovery (defaults to auto-detection).
    pub session_paths: Option<SessionPaths>,
    /// Enable git commit harvesting in background sweeps.
    pub include_git: bool,
    /// Enable GitHub PR/review harvesting in background sweeps.
    pub include_pr: bool,
    /// Enable local coding-agent session harvesting in background sweeps.
    pub include_sessions: bool,
    /// Max items per source per repo per background sweep.
    pub harvest_limit: usize,
    /// Auto-archive Authority-3 `session_steer` pending events older than this many days (`0` disables).
    pub pending_ttl_session_days: u64,
    /// Auto-archive Authority-2 `git_commit` pending events (excluding `revert`) older than this many days (`0` disables).
    pub pending_ttl_commit_days: u64,
    /// Auto-archive Authority-1 PR pending events older than this many days (`0` disables; default never decays PRs).
    pub pending_ttl_pr_days: u64,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            harvest_interval_secs: DEFAULT_HARVEST_INTERVAL_SECS,
            harvest_initial_delay_secs: 5,
            watch_dirs: Vec::new(),
            session_paths: None,
            include_git: true,
            include_pr: true,
            include_sessions: true,
            harvest_limit: 50,
            pending_ttl_session_days: DEFAULT_SESSION_PENDING_TTL_DAYS,
            pending_ttl_commit_days: DEFAULT_COMMIT_PENDING_TTL_DAYS,
            pending_ttl_pr_days: DEFAULT_PR_PENDING_TTL_DAYS,
        }
    }
}

impl ServerOptions {
    pub fn disabled_harvest() -> Self {
        Self {
            harvest_interval_secs: 0,
            ..Self::default()
        }
    }
}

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
        .replace("__SOPHIE_SQL_DIR__", &sql_dir_str)
        .replace("__SOPHIE_VERSION__", env!("CARGO_PKG_VERSION"))
        .replace("__SOPHIE_MCP_INSTRUCTIONS__", MCP_INSTRUCTIONS);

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

/// Starts the embedded `bebox` HTTP + native `/mcp` server for `sophie` without background harvesting.
pub async fn run_server(data_dir: PathBuf, listen: String) -> Result<(), String> {
    run_server_with_options(data_dir, listen, ServerOptions::disabled_harvest()).await
}

/// Starts the embedded `bebox` HTTP + native `/mcp` server for `sophie` with full `ServerOptions`,
/// including optional background auto-discovery and periodic harvesting.
pub async fn run_server_with_options(
    data_dir: PathBuf,
    listen: String,
    opts: ServerOptions,
) -> Result<(), String> {
    let (engine, client) = open_engine(&data_dir, &listen)?;
    tracing::info!(
        listen = %listen,
        data_dir = %data_dir.display(),
        mcp = %format!("http://{listen}/mcp"),
        harvest_interval_secs = opts.harvest_interval_secs,
        watch_dirs = opts.watch_dirs.len(),
        "sophie server ready (bebox + rodedb)"
    );

    let bg_guard = if opts.harvest_interval_secs > 0 {
        let base_url = loopback_url_for_listen(&listen);
        let handle = spawn_background_harvester(base_url, data_dir.clone(), opts);
        Some(AbortOnDrop(handle))
    } else {
        None
    };

    let res = serve_engine(engine, client, None, Some(listen)).await;
    drop(bg_guard);
    res
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn spawn_background_harvester(
    base_url: String,
    data_dir: PathBuf,
    opts: ServerOptions,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let client = SophieClient::new(base_url, data_dir, false);
        if opts.harvest_initial_delay_secs > 0 {
            tokio::time::sleep(Duration::from_secs(opts.harvest_initial_delay_secs)).await;
        }
        // Wait until the local HTTP listener is accepting requests.
        for _ in 0..30 {
            if client.ping().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let mut ticker = tokio::time::interval(Duration::from_secs(opts.harvest_interval_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            ticker.tick().await;
            run_background_sweep(&client, &opts).await;
        }
    })
}

async fn run_background_sweep(client: &SophieClient, opts: &ServerOptions) {
    let tracked = fetch_tracked_repo_roots(client).await;
    let mut watch_dirs = fetch_watched_dirs(client).await;
    watch_dirs.extend(opts.watch_dirs.iter().cloned());
    let explicit_sessions = opts.session_paths.clone();

    let repos = tokio::task::spawn_blocking(move || {
        let detected = explicit_sessions.unwrap_or_else(SessionPaths::detect);
        discover_git_repos(&tracked, &watch_dirs, Some(&detected))
    })
    .await
    .unwrap_or_default();

    if repos.is_empty() {
        tracing::debug!("background harvest sweep: no repositories discovered");
        return;
    }

    let mut total_inserted = 0usize;
    let mut total_updated = 0usize;
    let mut total_errors = 0usize;

    for repo_path in &repos {
        let res = harvest_repo(
            client,
            HarvestOptions {
                repo_path: repo_path.clone(),
                include_git: opts.include_git,
                include_pr: opts.include_pr,
                include_sessions: opts.include_sessions,
                limit: opts.harvest_limit,
                full: false,
            },
        )
        .await;
        match res {
            Ok(summary) => {
                total_inserted += summary.result.inserted;
                total_updated += summary.result.updated;
            }
            Err(err) => {
                total_errors += 1;
                tracing::warn!(
                    repo = %repo_path.display(),
                    error = %err,
                    "background harvest failed for repository"
                );
            }
        }
    }

    if total_inserted > 0 || total_updated > 0 || total_errors > 0 {
        tracing::info!(
            repos = repos.len(),
            inserted = total_inserted,
            updated = total_updated,
            errors = total_errors,
            "background harvest sweep finished"
        );
    } else {
        tracing::debug!(
            repos = repos.len(),
            "background harvest sweep: all repositories up to date"
        );
    }

    // Losslessly decay stale A3/A2 pending signals into L2 `archived` (zero DB writes when idle).
    if opts.pending_ttl_session_days > 0
        || opts.pending_ttl_commit_days > 0
        || opts.pending_ttl_pr_days > 0
    {
        match client
            .post_json::<DecayPendingRequest, DecayPendingResponse>(
                "/v1/pending/decay",
                &DecayPendingRequest {
                    repo: None,
                    session_ttl_days: opts.pending_ttl_session_days,
                    commit_ttl_days: opts.pending_ttl_commit_days,
                    pr_ttl_days: opts.pending_ttl_pr_days,
                    dry_run: false,
                },
            )
            .await
        {
            Ok(decayed) if decayed.archived_total > 0 => {
                tracing::info!(
                    archived_total = decayed.archived_total,
                    archived_session = decayed.archived_session,
                    archived_commit = decayed.archived_commit,
                    archived_pr = decayed.archived_pr,
                    "background pending TTL decay archived stale events into L2"
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "background pending TTL decay failed");
            }
        }
    }
}

/// Converts a server listen address (e.g., `0.0.0.0:47291` or `[::]:47291`) into a local
/// loopback HTTP base URL reachable from inside the same host.
pub fn loopback_url_for_listen(listen: &str) -> String {
    if let Some(port) = listen.strip_prefix("0.0.0.0:") {
        format!("http://127.0.0.1:{port}")
    } else if let Some(port) = listen.strip_prefix("[::]:") {
        format!("http://[::1]:{port}")
    } else if let Some(port) = listen.strip_prefix("::") {
        format!("http://[::1]{port}")
    } else {
        format!("http://{listen}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_wildcard_listen_addresses_to_loopback() {
        assert_eq!(
            loopback_url_for_listen("127.0.0.1:47291"),
            "http://127.0.0.1:47291"
        );
        assert_eq!(
            loopback_url_for_listen("0.0.0.0:47291"),
            "http://127.0.0.1:47291"
        );
        assert_eq!(
            loopback_url_for_listen("[::]:47291"),
            "http://[::1]:47291"
        );
    }
}
