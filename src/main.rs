use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use sophie::client::SophieClient;
use sophie::distill::{self, DistillOptions, DistillRunner};
use sophie::doctor;
use sophie::eval::{self, EvalOptions};
use sophie::harvest::sessions::SessionPaths;
use sophie::harvest::{
    HarvestOptions, discover_git_repos, fetch_tracked_repo_roots, fetch_watched_dirs, harvest_repo,
    resolve_repo_meta,
};
use sophie::init::{self, HarnessState, InitOptions};
use sophie::server::{
    self, DEFAULT_HARVEST_INTERVAL_SECS, DEFAULT_LISTEN, ServerOptions, default_data_dir,
};
use sophie::service;
use sophie::types::{
    CodifyRequest, CodifyResponse, DEFAULT_COMMIT_PENDING_TTL_DAYS, DEFAULT_PR_PENDING_TTL_DAYS,
    DEFAULT_SESSION_PENDING_TTL_DAYS, DecayPendingRequest, DecayPendingResponse, FeedbackRequest,
    FeedbackResponse, LearnRequest, LearnResponse, MetricsRequest, MetricsResponse, PendingRequest,
    PendingResponse, RecallRequest, RecallResponse, RegisterRepoResponse, RepoMeta, SearchRequest,
    SearchResponse, SqlQueryRequest, SqlQueryResponse, StatusRequest, StatusResponse,
    SupersedeRequest, SupersedeResponse, WatchListResponse, WatchMutateRequest,
    WatchMutateResponse, authority,
};
use sophie::upgrade::{self, UpgradeOptions};

#[derive(Parser)]
#[command(
    name = "sophie",
    version,
    about = "Self-improving engineering flywheel CLI & MCP server backed by bebox + rodedb"
)]
struct Cli {
    /// Base URL of the sophie server (HTTP + native /mcp).
    #[arg(long, env = "SOPHIE_URL", default_value_t = format!("http://{DEFAULT_LISTEN}"), global = true)]
    url: String,

    /// Data directory for the global rodedb store (used by `serve` and local auto-start).
    #[arg(long, env = "SOPHIE_DATA_DIR", global = true)]
    data_dir: Option<PathBuf>,

    /// Do not auto-start a local `sophie serve` daemon when unreachable.
    #[arg(long, global = true)]
    no_autostart: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Install and enable the persistent user service (`systemd --user` on Linux, `launchd` on macOS).
    Install {
        /// Listen address (`host:port`).
        #[arg(long, default_value = DEFAULT_LISTEN)]
        listen: String,
        /// Overwrite an existing unit/plist file if already present.
        #[arg(long)]
        force: bool,
        /// Show what would be written without modifying anything.
        #[arg(long)]
        dry_run: bool,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Stop, disable, and remove the persistent user service.
    Uninstall {
        /// Show what would be removed without modifying anything.
        #[arg(long)]
        dry_run: bool,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Restart the installed user service.
    Restart {
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Show user service installation and runtime status.
    Status {
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum WatchAction {
    /// Persist a repo or parent workspace directory for automatic background harvesting.
    Add {
        /// Path to a git repository or parent workspace folder.
        path: PathBuf,
        /// Skip running an immediate harvest sweep over the newly watched directory.
        #[arg(long)]
        no_harvest: bool,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Remove a directory from the persisted watch list.
    Remove {
        /// Directory path to stop watching.
        path: PathBuf,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// List persisted watched directories.
    List {
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// One-command, idempotent setup: install background service and register `sophie`'s Streamable HTTP `/mcp` endpoint in newly detected harnesses without touching already-configured ones.
    Init {
        /// Listen address for the installed background service.
        #[arg(long, default_value = DEFAULT_LISTEN)]
        listen: String,
        /// Persist repo or parent workspace directories to watch and harvest immediately (repeatable).
        #[arg(long = "watch")]
        watch_dirs: Vec<PathBuf>,
        /// Skip installing/starting the persistent user service.
        #[arg(long)]
        no_service: bool,
        /// Skip registering `sophie`'s `/mcp` endpoint in detected coding-agent harnesses.
        #[arg(long)]
        no_mcp: bool,
        /// Skip appending global agent instruction snippets (`CLAUDE.md` / `AGENTS.md` / `GEMINI.md`).
        #[arg(long)]
        no_instructions: bool,
        /// Skip installing sophie skills (`/sophie-distill`, `/sophie-codify`) in detected harnesses.
        #[arg(long)]
        no_skills: bool,
        /// Preview all changes without modifying any files or services.
        #[arg(long)]
        dry_run: bool,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Manage the persistent user service (`systemd --user` / `launchd`).
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },

    /// Manage persisted watched directories for automatic background harvesting.
    Watch {
        #[command(subcommand)]
        action: WatchAction,
    },

    /// Diagnose server health, MCP harness registrations, session sources, and store metrics.
    Doctor {
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Upgrade `sophie` to the latest GitHub Release (and restart the user service if installed).
    Upgrade {
        /// Target release tag (e.g. `v0.2.0`; defaults to latest).
        #[arg(long)]
        version: Option<String>,
        /// Directory where the upgraded `sophie` binary will be installed.
        #[arg(long)]
        install_dir: Option<PathBuf>,
        /// Check for updates without downloading or installing anything.
        #[arg(long)]
        check: bool,
        /// Build and install from GitHub source with `cargo install --git`.
        #[arg(long)]
        from_source: bool,
        /// Attestation verification mode passed to `install.sh` (`auto`, `1`, or `0`).
        #[arg(long)]
        verify: Option<String>,
        /// Reinstall even if the target version is already installed.
        #[arg(long)]
        force: bool,
        /// Do not restart the installed user service after upgrading.
        #[arg(long)]
        no_restart: bool,
    },

    /// Run the embedded `bebox` (`rodedb` + native `/mcp`) server.
    Serve {
        /// Listen address (`host:port`).
        #[arg(long, default_value = DEFAULT_LISTEN)]
        listen: String,
        /// Periodic background harvest interval in seconds (`0` disables background harvesting).
        #[arg(
            long,
            env = "SOPHIE_HARVEST_INTERVAL_SECS",
            default_value_t = DEFAULT_HARVEST_INTERVAL_SECS
        )]
        harvest_interval: u64,
        /// Extra repository paths or parent workspace directories to scan for git repos (repeatable).
        #[arg(long = "watch", env = "SOPHIE_WATCH_DIRS", value_delimiter = ',')]
        watch_dirs: Vec<PathBuf>,
        /// Auto-archive Authority-3 `session_steer` pending events older than this many days (`0` disables).
        #[arg(
            long,
            env = "SOPHIE_PENDING_TTL_SESSION_DAYS",
            default_value_t = DEFAULT_SESSION_PENDING_TTL_DAYS
        )]
        pending_ttl_session_days: u64,
        /// Auto-archive Authority-2 `git_commit` pending events (excluding `revert`) older than this many days (`0` disables).
        #[arg(
            long,
            env = "SOPHIE_PENDING_TTL_COMMIT_DAYS",
            default_value_t = DEFAULT_COMMIT_PENDING_TTL_DAYS
        )]
        pending_ttl_commit_days: u64,
        /// Auto-archive Authority-1 PR pending events older than this many days (`0` disables; default never decays PRs).
        #[arg(
            long,
            env = "SOPHIE_PENDING_TTL_PR_DAYS",
            default_value_t = DEFAULT_PR_PENDING_TTL_DAYS
        )]
        pending_ttl_pr_days: u64,
    },

    /// Deterministically harvest git commits, GitHub PRs/reviews, and local coding-agent sessions.
    Harvest {
        /// Path inside the target git repository.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Auto-discover and harvest all tracked repos, local agent workspaces, and `--watch` directories.
        #[arg(long)]
        all: bool,
        /// Extra repository paths or parent workspace directories to include with `--all` (repeatable).
        #[arg(long = "watch", env = "SOPHIE_WATCH_DIRS", value_delimiter = ',')]
        watch_dirs: Vec<PathBuf>,
        /// Skip git commit harvesting.
        #[arg(long)]
        no_git: bool,
        /// Skip GitHub PR description & review harvesting.
        #[arg(long)]
        no_pr: bool,
        /// Skip local coding-agent session log harvesting (Claude Code, Codex, Antigravity, OpenCode, T3 Code).
        #[arg(long)]
        no_sessions: bool,
        /// Maximum items per source per run.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Ignore saved watermarks and re-harvest the last 14 days straight into L2 `archived`.
        #[arg(long)]
        full: bool,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Retrieve L0 lessons/dead-ends plus L1 raw-event scent pointers before editing.
    Recall {
        /// Optional keyword search query (BM25).
        query: Option<String>,
        /// Repository path or canonical repo ID (`owner/repo`). Defaults to current directory.
        #[arg(long)]
        repo: Option<String>,
        /// Search across all repositories instead of scoping to the current repo.
        #[arg(long)]
        all: bool,
        /// File paths being edited or investigated (repeatable).
        #[arg(long = "path", short = 'p')]
        paths: Vec<String>,
        /// Exclude global cross-repo lessons.
        #[arg(long)]
        no_global: bool,
        /// Exclude already-codified lessons.
        #[arg(long)]
        no_codified: bool,
        /// Maximum number of L0 lessons to return.
        #[arg(long, default_value_t = 15)]
        limit: usize,
        /// Maximum number of L1 raw-event scent pointers to return (0 disables).
        #[arg(long, default_value_t = 5)]
        scent_limit: usize,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Search the L2 lossless raw_events log (PRs, commits, and all local agent session messages) via BM25.
    Search {
        /// Keyword search query (BM25).
        query: Option<String>,
        /// Repository path or canonical repo ID. Defaults to current directory unless `--all`.
        #[arg(long)]
        repo: Option<String>,
        /// Search across all repositories.
        #[arg(long)]
        all: bool,
        /// Filter by source kind (`pr_description`, `pr_review`, `git_commit`, `session_steer`, `session_message`).
        #[arg(long)]
        source: Option<String>,
        /// File paths to boost/filter matching events (repeatable).
        #[arg(long = "path", short = 'p')]
        paths: Vec<String>,
        /// Include dismissed events.
        #[arg(long)]
        include_dismissed: bool,
        /// Maximum events to return.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Run a strictly read-only SQL query (SELECT / WITH / EXPLAIN) over sophie's rodedb store.
    Sql {
        /// Read-only SQL statement (supports rodedb FULLTEXT `WHERE search_text MATCH '...'`).
        sql: String,
        /// Maximum rows to return (cap 500).
        #[arg(long, default_value_t = 100)]
        max_rows: usize,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// List uncodified harvested signals ordered by authority (PR > commit > session), or decay stale pending events into L2.
    Pending {
        /// Repository path or canonical repo ID. Defaults to current directory.
        #[arg(long)]
        repo: Option<String>,
        /// Show or decay pending signals across all repositories.
        #[arg(long)]
        all: bool,
        /// Filter by source kind (`pr_description`, `pr_review`, `git_commit`, `session_steer`).
        #[arg(long)]
        source: Option<String>,
        /// Maximum pending events to return.
        #[arg(long, default_value_t = 40)]
        limit: usize,
        /// Row offset for paginating through pending events.
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Losslessly archive stale pending signals into L2 `archived` status instead of listing them.
        #[arg(long)]
        decay: bool,
        /// Preview which stale pending signals `--decay` would archive without modifying the store.
        #[arg(long)]
        dry_run: bool,
        /// TTL in days for Authority-3 `session_steer` pending events when running `--decay` (`0` disables).
        #[arg(long, default_value_t = DEFAULT_SESSION_PENDING_TTL_DAYS)]
        session_ttl_days: u64,
        /// TTL in days for Authority-2 `git_commit` pending events (excluding `revert`) when running `--decay` (`0` disables).
        #[arg(long, default_value_t = DEFAULT_COMMIT_PENDING_TTL_DAYS)]
        commit_ttl_days: u64,
        /// TTL in days for Authority-1 PR pending events when running `--decay` (`0` disables; default never decays PRs).
        #[arg(long, default_value_t = DEFAULT_PR_PENDING_TTL_DAYS)]
        pr_ttl_days: u64,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Distill pending signals via an already-authenticated local coding-agent CLI (or emit a deterministic prompt).
    Distill {
        /// Repository path or canonical repo ID. Defaults to current directory unless `--all`.
        #[arg(long)]
        repo: Option<String>,
        /// Distill pending signals across all tracked repositories.
        #[arg(long)]
        all: bool,
        /// Run an incremental harvest before checking pending counts (convenient for cron/systemd timers).
        #[arg(long)]
        harvest: bool,
        /// Runner to invoke: `auto` (default), `claude`, `codex`, `opencode`, `agy`, or `print` (emit prompt only).
        #[arg(long, default_value = "auto")]
        runner: DistillRunner,
        /// Optional model override passed through to the selected agent CLI.
        #[arg(long)]
        model: Option<String>,
        /// Minimum total pending events required to run the agent (`0` disables this threshold).
        #[arg(long, default_value_t = 1)]
        if_pending: usize,
        /// Also trigger if Authority-1 PR pending events reach this count (`0` disables).
        #[arg(long, default_value_t = 0)]
        if_pr_pending: usize,
        /// Minimum hours between successful distill runs for the same scope (`0` disables cooldown).
        #[arg(long, default_value_t = 0)]
        cooldown_hours: u64,
        /// Skip running lossless pending TTL decay before checking pending counts.
        #[arg(long)]
        no_decay: bool,
        /// TTL in days for Authority-3 `session_steer` pending decay (`0` disables).
        #[arg(long, default_value_t = DEFAULT_SESSION_PENDING_TTL_DAYS)]
        session_ttl_days: u64,
        /// TTL in days for Authority-2 `git_commit` pending decay (`0` disables).
        #[arg(long, default_value_t = DEFAULT_COMMIT_PENDING_TTL_DAYS)]
        commit_ttl_days: u64,
        /// TTL in days for Authority-1 PR pending decay (`0` disables).
        #[arg(long, default_value_t = DEFAULT_PR_PENDING_TTL_DAYS)]
        pr_ttl_days: u64,
        /// Maximum pending events to target in one distillation pass (capped at 200).
        #[arg(long, default_value_t = 40)]
        max_events: usize,
        /// Evaluate gates and preview the runner command + prompt without invoking the agent.
        #[arg(long)]
        dry_run: bool,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Save a distilled, self-contained lesson or dead-end.
    Learn {
        /// Short imperative headline.
        #[arg(long)]
        title: String,
        /// Self-contained actionable guidance or failure mode.
        #[arg(long)]
        body: String,
        /// Repository path or canonical repo ID (defaults to current directory unless `--global`).
        #[arg(long)]
        repo: Option<String>,
        /// Store as a global cross-repo lesson instead of repo-scoped.
        #[arg(long)]
        global: bool,
        /// Memory kind: `rule`, `dead_end`, `decision`, or `pitfall`.
        #[arg(long, default_value = "rule")]
        kind: String,
        /// Authority level: 0=manual, 1=pr, 2=git_commit, 3=session.
        #[arg(long, default_value_t = 0)]
        authority: i64,
        /// Repo-relative file path or glob pattern (repeatable).
        #[arg(long = "path", short = 'p')]
        paths: Vec<String>,
        /// Optional durable PR URL or commit SHA.
        #[arg(long = "ref", default_value = "")]
        durable_ref: String,
        /// Pending raw_event IDs consumed by this lesson (repeatable).
        #[arg(long = "consume")]
        consume_event_ids: Vec<String>,
        /// Older lesson IDs superseded by this lesson (repeatable).
        #[arg(long = "supersedes")]
        supersedes: Vec<String>,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Mark a lesson as hardened into a durable repo artifact (`test`, `script`, `ci`, `skill`, `doc`).
    Codify {
        /// Lesson ID (`les_...`).
        lesson_id: String,
        /// Artifact kind: `test`, `script`, `ci`, `skill`, or `doc`.
        #[arg(long)]
        kind: String,
        /// Repo-relative path to the test, script, CI check, or skill file.
        #[arg(long)]
        path: String,
        /// Optional commit SHA where the guardrail landed.
        #[arg(long, default_value = "")]
        commit: String,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Retire an older or conflicting lesson in favor of a winning higher-authority lesson.
    Supersede {
        old_lesson_id: String,
        new_lesson_id: String,
        #[arg(long)]
        json: bool,
    },

    /// Vote helpful/harmful/dismiss on a lesson, or dismiss noisy pending raw_events.
    Feedback {
        /// `helpful`, `harmful`, or `dismiss`.
        #[arg(long)]
        vote: String,
        /// Lesson ID to rate or dismiss.
        #[arg(long)]
        lesson: Option<String>,
        /// Pending raw_event IDs to dismiss (repeatable, requires `--vote dismiss`).
        #[arg(long = "event")]
        event_ids: Vec<String>,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Show flywheel metrics and codification ratio.
    Status {
        /// Repository path or canonical repo ID.
        #[arg(long)]
        repo: Option<String>,
        /// Show global metrics across all repositories.
        #[arg(long)]
        all: bool,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Show live telemetry, recall hit rates, latency/token cost, weekly steer trend, and repeat-mistake alerts.
    Metrics {
        /// Repository path or canonical repo ID.
        #[arg(long)]
        repo: Option<String>,
        /// Show telemetry across all repositories.
        #[arg(long)]
        all: bool,
        /// Lookback window in days (0 = all time).
        #[arg(long, default_value_t = 30)]
        days: u64,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Run deterministic retrieval quality (L0 path/BM25/hybrid, supersession, abstention, L2 search) and optional synthetic scale benchmarks.
    Eval {
        /// Repository path or canonical repo ID.
        #[arg(long)]
        repo: Option<String>,
        /// Evaluate across all repositories.
        #[arg(long)]
        all: bool,
        /// Optional isolated synthetic scale test with N generated raw_events (never touches live data).
        #[arg(long)]
        scale: Option<usize>,
        /// Print machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let data_dir = cli.data_dir.unwrap_or_else(default_data_dir);

    if let Err(err) = run(cli.command, cli.url, data_dir, !cli.no_autostart).await {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

async fn run(
    command: Commands,
    url: String,
    data_dir: PathBuf,
    autostart: bool,
) -> Result<(), String> {
    match command {
        Commands::Init {
            listen,
            watch_dirs,
            no_service,
            no_mcp,
            no_instructions,
            no_skills,
            dry_run,
            json,
        } => {
            let client = SophieClient::new(url, data_dir.clone(), autostart);
            let report = init::run_init(
                &client,
                &data_dir,
                InitOptions {
                    listen,
                    watch_dirs,
                    install_service: !no_service,
                    configure_mcp: !no_mcp,
                    configure_instructions: !no_instructions,
                    configure_skills: !no_skills,
                    dry_run,
                },
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                print_init_report(&report);
            }
            Ok(())
        }
        Commands::Service { action } => match action {
            ServiceAction::Install {
                listen,
                force,
                dry_run,
                json,
            } => {
                let rep = service::install_service(&listen, &data_dir, force, dry_run)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                } else {
                    println!("{}", rep.message);
                }
                Ok(())
            }
            ServiceAction::Uninstall { dry_run, json } => {
                let rep = service::uninstall_service(dry_run)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                } else {
                    println!("{}", rep.message);
                }
                Ok(())
            }
            ServiceAction::Restart { json } => {
                let rep = service::restart_service()?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&rep).unwrap());
                } else {
                    println!("{}", rep.message);
                }
                Ok(())
            }
            ServiceAction::Status { json } => {
                let st = service::service_status();
                if json {
                    println!("{}", serde_json::to_string_pretty(&st).unwrap());
                } else {
                    println!("sophie service ({}): {}", st.manager, st.detail);
                    if let Some(p) = &st.unit_path {
                        println!("  unit: {p}");
                    }
                }
                Ok(())
            }
        },
        Commands::Watch { action } => {
            let client = SophieClient::new(url, data_dir, autostart);
            match action {
                WatchAction::Add {
                    path,
                    no_harvest,
                    json,
                } => {
                    let canon = std::fs::canonicalize(&path)
                        .map_err(|e| format!("cannot resolve `{}`: {e}", path.display()))?;
                    if !canon.is_dir() {
                        return Err(format!("`{}` is not a directory", canon.display()));
                    }
                    let path_str = canon.display().to_string();
                    let resp: WatchMutateResponse = client
                        .post_json("/v1/watch/add", &WatchMutateRequest { path: path_str.clone() })
                        .await?;
                    let mut harvested = 0usize;
                    if !no_harvest {
                        let scan_dir = canon.clone();
                        let repos = tokio::task::spawn_blocking(move || {
                            discover_git_repos(&[], &[scan_dir], None)
                        })
                        .await
                        .unwrap_or_default();
                        for repo_path in repos {
                            if harvest_repo(
                                &client,
                                HarvestOptions {
                                    repo_path,
                                    include_git: true,
                                    include_pr: true,
                                    include_sessions: true,
                                    limit: 50,
                                    full: false,
                                },
                            )
                            .await
                            .is_ok()
                            {
                                harvested += 1;
                            }
                        }
                    }
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "path": resp.path,
                                "changed": resp.changed,
                                "harvested_repos": harvested,
                            }))
                            .unwrap()
                        );
                    } else if resp.changed {
                        println!(
                            "Watching `{}` (harvested {} repo{})",
                            resp.path,
                            harvested,
                            if harvested == 1 { "" } else { "s" }
                        );
                    } else {
                        println!("Already watching `{}`", resp.path);
                    }
                    Ok(())
                }
                WatchAction::Remove { path, json } => {
                    let canon_str = std::fs::canonicalize(&path)
                        .unwrap_or_else(|_| path.clone())
                        .display()
                        .to_string();
                    let mut resp: WatchMutateResponse = client
                        .post_json(
                            "/v1/watch/remove",
                            &WatchMutateRequest {
                                path: canon_str.clone(),
                            },
                        )
                        .await?;
                    // Fall back to raw path if the directory was already deleted from disk.
                    if !resp.changed && canon_str != path.display().to_string() {
                        resp = client
                            .post_json(
                                "/v1/watch/remove",
                                &WatchMutateRequest {
                                    path: path.display().to_string(),
                                },
                            )
                            .await?;
                    }
                    if json {
                        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    } else if resp.changed {
                        println!("Removed `{}` from watched directories", resp.path);
                    } else {
                        println!("`{}` was not in watched directories", resp.path);
                    }
                    Ok(())
                }
                WatchAction::List { json } => {
                    let resp: WatchListResponse = client
                        .post_json("/v1/watch/list", &serde_json::json!({}))
                        .await?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                    } else if resp.dirs.is_empty() {
                        println!("No watched directories persisted (add one with `sophie watch add <dir>`).");
                    } else {
                        for d in &resp.dirs {
                            let exists = Path::new(&d.path).is_dir();
                            println!(
                                "{}{}",
                                d.path,
                                if exists { "" } else { " (missing)" }
                            );
                        }
                    }
                    Ok(())
                }
            }
        }
        Commands::Doctor { json } => {
            let report = doctor::run_doctor(&url, &data_dir).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                doctor::print_doctor(&report);
            }
            Ok(())
        }
        Commands::Upgrade {
            version,
            install_dir,
            check,
            from_source,
            verify,
            force,
            no_restart,
        } => {
            upgrade::run_upgrade(UpgradeOptions {
                version,
                install_dir,
                check,
                from_source,
                verify,
                force,
                restart_service: !no_restart,
            })
            .await
        }
        Commands::Serve {
            listen,
            harvest_interval,
            watch_dirs,
            pending_ttl_session_days,
            pending_ttl_commit_days,
            pending_ttl_pr_days,
        } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
                )
                .init();
            server::run_server_with_options(
                data_dir,
                listen,
                ServerOptions {
                    harvest_interval_secs: harvest_interval,
                    watch_dirs,
                    pending_ttl_session_days,
                    pending_ttl_commit_days,
                    pending_ttl_pr_days,
                    ..ServerOptions::default()
                },
            )
            .await
        }
        Commands::Harvest {
            repo,
            all,
            watch_dirs,
            no_git,
            no_pr,
            no_sessions,
            limit,
            full,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            if all {
                run_harvest_all(
                    &client,
                    watch_dirs,
                    !no_git,
                    !no_pr,
                    !no_sessions,
                    limit,
                    full,
                    json,
                )
                .await
            } else {
                run_harvest(
                    &client,
                    HarvestOptions {
                        repo_path: repo,
                        include_git: !no_git,
                        include_pr: !no_pr,
                        include_sessions: !no_sessions,
                        limit,
                        full,
                    },
                    json,
                )
                .await
            }
        }
        Commands::Recall {
            query,
            repo,
            all,
            paths,
            no_global,
            no_codified,
            limit,
            scent_limit,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let repo_id = if all {
                None
            } else {
                resolve_and_register_cli_repo(&client, repo.as_deref()).await
            };
            let resp: RecallResponse = client
                .post_json(
                    "/v1/recall",
                    &RecallRequest {
                        repo: repo_id,
                        query,
                        paths,
                        include_global: !no_global,
                        include_codified: !no_codified,
                        limit,
                        scent_limit,
                        record_metrics: true,
                    },
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                print_recall(&resp);
            }
            Ok(())
        }
        Commands::Search {
            query,
            repo,
            all,
            source,
            paths,
            include_dismissed,
            limit,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let repo_id = if all {
                None
            } else {
                resolve_and_register_cli_repo(&client, repo.as_deref()).await
            };
            let resp: SearchResponse = client
                .post_json(
                    "/v1/search",
                    &SearchRequest {
                        query,
                        repo: repo_id,
                        source_kind: source,
                        paths,
                        include_dismissed,
                        limit,
                        record_metrics: true,
                    },
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                print_search(&resp);
            }
            Ok(())
        }
        Commands::Sql {
            sql,
            max_rows,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let resp: SqlQueryResponse = client
                .post_json(
                    "/v1/sql",
                    &SqlQueryRequest {
                        sql,
                        max_rows,
                        record_metrics: true,
                    },
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                println!(
                    "Rows: {}{}",
                    resp.row_count,
                    if resp.truncated { " (truncated)" } else { "" }
                );
                for row in &resp.rows {
                    println!("{}", serde_json::to_string(row).unwrap());
                }
            }
            Ok(())
        }
        Commands::Pending {
            repo,
            all,
            source,
            limit,
            offset,
            decay,
            dry_run,
            session_ttl_days,
            commit_ttl_days,
            pr_ttl_days,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let repo_id = if all {
                None
            } else {
                resolve_and_register_cli_repo(&client, repo.as_deref()).await
            };
            if decay {
                let resp: DecayPendingResponse = client
                    .post_json(
                        "/v1/pending/decay",
                        &DecayPendingRequest {
                            repo: repo_id,
                            session_ttl_days,
                            commit_ttl_days,
                            pr_ttl_days,
                            dry_run,
                        },
                    )
                    .await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                } else {
                    println!(
                        "{} {} stale pending event(s) into L2 archived (session={}, commit={}, pr={})",
                        if resp.dry_run { "Would archive" } else { "Archived" },
                        resp.archived_total,
                        resp.archived_session,
                        resp.archived_commit,
                        resp.archived_pr
                    );
                }
                return Ok(());
            }
            let resp: PendingResponse = client
                .post_json(
                    "/v1/pending",
                    &PendingRequest {
                        repo: repo_id,
                        source_kind: source,
                        limit,
                        offset,
                    },
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                print_pending(&resp);
            }
            Ok(())
        }
        Commands::Distill {
            repo,
            all,
            harvest,
            runner,
            model,
            if_pending,
            if_pr_pending,
            cooldown_hours,
            no_decay,
            session_ttl_days,
            commit_ttl_days,
            pr_ttl_days,
            max_events,
            dry_run,
            json,
        } => {
            let client = SophieClient::new(url, data_dir.clone(), autostart);
            let repo_id = if all {
                None
            } else {
                resolve_and_register_cli_repo(&client, repo.as_deref()).await
            };
            if harvest && !dry_run {
                if all {
                    harvest_all_quiet(&client).await?;
                } else {
                    let target_path = repo
                        .as_deref()
                        .map(PathBuf::from)
                        .filter(|p| p.exists())
                        .unwrap_or_else(|| PathBuf::from("."));
                    if target_path.exists() {
                        let _ = harvest_repo(
                            &client,
                            HarvestOptions {
                                repo_path: target_path,
                                include_git: true,
                                include_pr: true,
                                include_sessions: true,
                                limit: 50,
                                full: false,
                            },
                        )
                        .await;
                    }
                }
            }
            let report = distill::run_distill(
                &client,
                DistillOptions {
                    repo: repo_id,
                    runner,
                    model,
                    if_pending,
                    if_pr_pending,
                    cooldown_hours,
                    run_decay: !no_decay,
                    session_ttl_days,
                    commit_ttl_days,
                    pr_ttl_days,
                    max_events,
                    dry_run,
                    capture_output: json,
                    data_dir,
                },
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                distill::print_distill_report(&report);
            }
            Ok(())
        }
        Commands::Learn {
            title,
            body,
            repo,
            global,
            kind,
            authority: auth,
            paths,
            durable_ref,
            consume_event_ids,
            supersedes,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let scope = if global { "global" } else { "repo" }.to_string();
            let repo_id = if global {
                None
            } else {
                resolve_and_register_cli_repo(&client, repo.as_deref()).await
            };
            let resp: LearnResponse = client
                .post_json(
                    "/v1/learn",
                    &LearnRequest {
                        title,
                        body,
                        repo: repo_id,
                        scope,
                        kind,
                        authority: auth,
                        paths,
                        durable_ref,
                        consume_event_ids,
                        supersedes,
                    },
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                println!(
                    "Saved {} [{} | {} | {}] ({})",
                    resp.lesson.id,
                    resp.lesson.scope,
                    resp.lesson.kind,
                    resp.lesson.authority_label,
                    resp.lesson.title
                );
                if resp.consumed_events > 0 || resp.superseded_lessons > 0 {
                    println!(
                        "  consumed_events={} superseded_lessons={}",
                        resp.consumed_events, resp.superseded_lessons
                    );
                }
            }
            Ok(())
        }
        Commands::Codify {
            lesson_id,
            kind,
            path,
            commit,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let resp: CodifyResponse = client
                .post_json(
                    "/v1/codify",
                    &CodifyRequest {
                        lesson_id,
                        kind,
                        path,
                        commit,
                    },
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                println!(
                    "Codified {} -> {} at `{}`",
                    resp.lesson.id, resp.lesson.codified_kind, resp.lesson.codified_path
                );
            }
            Ok(())
        }
        Commands::Supersede {
            old_lesson_id,
            new_lesson_id,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let resp: SupersedeResponse = client
                .post_json(
                    "/v1/supersede",
                    &SupersedeRequest {
                        old_lesson_id,
                        new_lesson_id,
                    },
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else if resp.updated {
                println!(
                    "Superseded {} -> {}",
                    resp.old_lesson_id, resp.new_lesson_id
                );
            } else {
                println!("No lesson found with id {}", resp.old_lesson_id);
            }
            Ok(())
        }
        Commands::Feedback {
            vote,
            lesson,
            event_ids,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let resp: FeedbackResponse = client
                .post_json(
                    "/v1/feedback",
                    &FeedbackRequest {
                        lesson_id: lesson,
                        event_ids,
                        vote,
                    },
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                println!(
                    "Feedback recorded (lesson_updated={}, events_dismissed={})",
                    resp.lesson_updated, resp.events_dismissed
                );
            }
            Ok(())
        }
        Commands::Status { repo, all, json } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let repo_id = if all {
                None
            } else {
                repo.as_deref().and_then(|r| resolve_repo_arg(Some(r)))
            };
            let resp: StatusResponse = client
                .post_json("/v1/status", &StatusRequest { repo: repo_id })
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                let scope_label = resp.repo_filter.as_deref().unwrap_or("all repos");
                println!("sophie status ({scope_label}) @ {}", client.base_url());
                println!("  MCP endpoint:      {}/mcp", client.base_url());
                println!("  Repos tracked:     {}", resp.repos_tracked);
                println!(
                    "  Harvested events:  {} total ({} pending)",
                    resp.raw_events_total, resp.raw_events_pending
                );
                println!(
                    "  Lessons:           {} active, {} codified, {} dead-ends, {} superseded",
                    resp.lessons_active,
                    resp.lessons_codified,
                    resp.lessons_dead_ends,
                    resp.lessons_superseded
                );
                println!(
                    "  Codification rate: {:.0}%",
                    resp.codification_ratio * 100.0
                );
            }
            Ok(())
        }
        Commands::Metrics {
            repo,
            all,
            days,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let repo_id = if all {
                None
            } else {
                repo.as_deref().and_then(|r| resolve_repo_arg(Some(r)))
            };
            let resp: MetricsResponse = client
                .post_json(
                    "/v1/metrics",
                    &MetricsRequest {
                        repo: repo_id,
                        days,
                    },
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp).unwrap());
            } else {
                print_metrics(&resp, client.base_url());
            }
            Ok(())
        }
        Commands::Eval {
            repo,
            all,
            scale,
            json,
        } => {
            let client = SophieClient::new(url, data_dir, autostart);
            let repo_id = if all {
                None
            } else {
                repo.as_deref().and_then(|r| resolve_repo_arg(Some(r)))
            };
            let report = eval::run_eval(
                &client,
                EvalOptions {
                    repo: repo_id,
                    scale_events: scale,
                },
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                eval::print_eval(&report);
            }
            Ok(())
        }
    }
}

async fn run_harvest(
    client: &SophieClient,
    opts: HarvestOptions,
    json_out: bool,
) -> Result<(), String> {
    let summary = harvest_repo(client, opts).await?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&summary).unwrap());
    } else {
        println!(
            "Harvested `{}`: {} new, {} updated ({} total received, {} watermarks saved)",
            summary.repo.id,
            summary.result.inserted,
            summary.result.updated,
            summary.result.total_received,
            summary.result.watermarks_saved
        );
        for note in summary.notes {
            println!("  note: {note}");
        }
    }
    Ok(())
}

async fn harvest_all_quiet(client: &SophieClient) -> Result<(), String> {
    client.ensure_running().await?;
    let tracked = fetch_tracked_repo_roots(client).await;
    let watch_dirs = fetch_watched_dirs(client).await;
    let repos = tokio::task::spawn_blocking(move || {
        let session_paths = SessionPaths::detect();
        discover_git_repos(&tracked, &watch_dirs, Some(&session_paths))
    })
    .await
    .map_err(|e| format!("repo discovery task panicked: {e}"))?;

    for repo_path in repos {
        let _ = harvest_repo(
            client,
            HarvestOptions {
                repo_path,
                include_git: true,
                include_pr: true,
                include_sessions: true,
                limit: 50,
                full: false,
            },
        )
        .await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_harvest_all(
    client: &SophieClient,
    mut watch_dirs: Vec<PathBuf>,
    include_git: bool,
    include_pr: bool,
    include_sessions: bool,
    limit: usize,
    full: bool,
    json_out: bool,
) -> Result<(), String> {
    client.ensure_running().await?;
    let tracked = fetch_tracked_repo_roots(client).await;
    watch_dirs.extend(fetch_watched_dirs(client).await);
    let repos = tokio::task::spawn_blocking(move || {
        let session_paths = SessionPaths::detect();
        discover_git_repos(&tracked, &watch_dirs, Some(&session_paths))
    })
    .await
    .map_err(|e| format!("repo discovery task panicked: {e}"))?;

    if repos.is_empty() {
        if json_out {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "repos": [], "errors": [] }))
                    .unwrap()
            );
        } else {
            println!("No git repositories discovered (pass `--watch <dir>` or run `sophie harvest --repo <path>`).");
        }
        return Ok(());
    }

    let mut summaries = Vec::new();
    let mut errors = Vec::new();
    for repo_path in repos {
        match harvest_repo(
            client,
            HarvestOptions {
                repo_path: repo_path.clone(),
                include_git,
                include_pr,
                include_sessions,
                limit,
                full,
            },
        )
        .await
        {
            Ok(summary) => {
                if !json_out {
                    println!(
                        "Harvested `{}`: {} new, {} updated ({} total received, {} watermarks saved)",
                        summary.repo.id,
                        summary.result.inserted,
                        summary.result.updated,
                        summary.result.total_received,
                        summary.result.watermarks_saved
                    );
                    for note in &summary.notes {
                        println!("  note: {note}");
                    }
                }
                summaries.push(summary);
            }
            Err(err) => {
                if !json_out {
                    eprintln!("warning: failed harvesting `{}`: {err}", repo_path.display());
                }
                errors.push(serde_json::json!({
                    "path": repo_path.display().to_string(),
                    "error": err,
                }));
            }
        }
    }

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "repos": summaries,
                "errors": errors,
            }))
            .unwrap()
        );
    }
    Ok(())
}

/// Resolves `--repo` and, when it points to a local git repository on disk, auto-registers it
/// with sophie (idle-safe no-op if already registered) so background harvesting tracks it.
async fn resolve_and_register_cli_repo(
    client: &SophieClient,
    arg: Option<&str>,
) -> Option<String> {
    let local_meta: Option<RepoMeta> = match arg {
        None => resolve_repo_meta(Path::new("."))
            .ok()
            .filter(|m| Path::new(&m.root_path).join(".git").exists()),
        Some(raw) if raw.trim().is_empty() => return None,
        Some(raw) => {
            let p = Path::new(raw);
            if p.exists() {
                resolve_repo_meta(p)
                    .ok()
                    .filter(|m| Path::new(&m.root_path).join(".git").exists())
            } else {
                return Some(raw.trim().to_string());
            }
        }
    };
    if let Some(meta) = local_meta {
        let _: Result<RegisterRepoResponse, String> =
            client.post_json("/v1/repos/register", &meta).await;
        return Some(meta.id);
    }
    resolve_repo_arg(arg)
}

fn print_init_report(report: &init::InitReport) {
    println!(
        "sophie init{} (binary: {}, mcp: {})",
        if report.dry_run { " [dry-run]" } else { "" },
        report.binary,
        report.mcp_url
    );
    if let Some(svc) = &report.service {
        println!("\nService:");
        println!("  {}", svc.message);
    }
    if !report.harnesses.is_empty() {
        println!("\nMCP Harnesses:");
        for h in &report.harnesses {
            let icon = match h.state {
                HarnessState::Configured => "++",
                HarnessState::AlreadyConfigured => "ok",
                HarnessState::WouldConfigure => "->",
                HarnessState::NotInstalled => "--",
                HarnessState::InstalledUnconfigured => "!!",
            };
            println!("  [{icon}] {:12} {} ({})", h.name, h.detail, h.config_path);
        }
    }
    if !report.instructions.is_empty() {
        println!("\nAgent Instructions:");
        for i in &report.instructions {
            if i.state == HarnessState::NotInstalled {
                continue;
            }
            let icon = match i.state {
                HarnessState::Configured => "++",
                HarnessState::AlreadyConfigured => "ok",
                HarnessState::WouldConfigure => "->",
                _ => "!!",
            };
            println!("  [{icon}] {:15} {} ({})", i.harness, i.detail, i.file_path);
        }
    }
    if !report.skills.is_empty() {
        println!("\nAgent Skills (`/sophie-distill`, `/sophie-codify`):");
        for s in &report.skills {
            if s.state == HarnessState::NotInstalled {
                continue;
            }
            let icon = match s.state {
                HarnessState::Configured => "++",
                HarnessState::AlreadyConfigured => "ok",
                HarnessState::WouldConfigure => "->",
                _ => "!!",
            };
            println!(
                "  [{icon}] {:12} {:16} {} ({})",
                s.harness,
                format!("/{}", s.skill),
                s.detail,
                s.file_path
            );
        }
    }
    if !report.watched_added.is_empty() {
        println!("\nWatched Directories Added:");
        for d in &report.watched_added {
            println!("  [++] {d}");
        }
        if !report.dry_run {
            println!("  harvested {} repo(s)", report.harvested_repos);
        }
    }
}

/// Resolves `--repo`: if omitted, detects from current directory; if a path exists on disk,
/// resolves its git repo slug; otherwise treats the string directly as a canonical `owner/repo` ID.
fn resolve_repo_arg(arg: Option<&str>) -> Option<String> {
    match arg {
        None => resolve_repo_meta(Path::new(".")).ok().map(|m| m.id),
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let p = Path::new(raw);
            if p.exists() {
                resolve_repo_meta(p).ok().map(|m| m.id)
            } else {
                Some(raw.trim().to_string())
            }
        }
    }
}

fn print_recall(resp: &RecallResponse) {
    if resp.lessons.is_empty() {
        println!("No matching L0 lessons found.");
    } else {
        println!(
            "Recalled {} of {} matching L0 lessons:\n",
            resp.lessons.len(),
            resp.total_matched
        );
        for l in &resp.lessons {
            let badge = if l.status == "codified" {
                format!("CODIFIED:{}:{}", l.codified_kind, l.codified_path)
            } else {
                l.status.to_uppercase()
            };
            let scope_tag = if l.scope == "global" {
                "global".to_string()
            } else {
                l.repo_id.clone()
            };
            println!(
                "- [{}] {} ({} | {} | auth:{} | +{} -{} | recalls:{})",
                l.id,
                l.title,
                scope_tag,
                l.kind,
                l.authority_label,
                l.helpful_count,
                l.harmful_count,
                l.recall_count
            );
            println!("  status: {badge}");
            if !l.paths.is_empty() {
                println!("  paths:  {}", l.paths.join(", "));
            }
            if !l.durable_ref.is_empty() {
                println!("  ref:    {}", l.durable_ref);
            }
            for line in l.body.lines() {
                println!("  {line}");
            }
            println!();
        }
    }

    if !resp.related_events.is_empty() {
        println!(
            "Related L1 raw-event scent ({} — drill down with `sophie search` or `sophie sql`):\n",
            resp.related_events.len()
        );
        for ev in &resp.related_events {
            println!(
                "- [{}] ({} | A{} {} | {}) {}",
                ev.id, ev.repo_id, ev.authority, ev.authority_label, ev.source_kind, ev.title
            );
            if !ev.paths.is_empty() {
                println!("  paths:   {}", ev.paths.join(", "));
            }
            if !ev.durable_ref.is_empty() {
                println!("  ref:     {}", ev.durable_ref);
            }
            if !ev.snippet.is_empty() {
                println!("  snippet: {}", ev.snippet);
            }
        }
        println!();
    }

    if let Some(hint) = &resp.pending_hint {
        println!("Pending hint: {}", hint.nudge);
    }
}

fn print_search(resp: &SearchResponse) {
    if resp.events.is_empty() {
        println!("No matching raw events found.");
        return;
    }
    println!(
        "Found {} of {} matching L2 events:\n",
        resp.events.len(),
        resp.total_matched
    );
    for ev in &resp.events {
        println!(
            "- [{}] ({} | A{} {} | {} | {}) {}",
            ev.id,
            ev.repo_id,
            ev.authority,
            authority::label(ev.authority),
            ev.source_kind,
            ev.status,
            ev.title
        );
        if !ev.branch.is_empty() {
            println!("  branch: {}", ev.branch);
        }
        if !ev.paths.is_empty() {
            println!("  paths:  {}", ev.paths.join(", "));
        }
        if !ev.durable_ref.is_empty() {
            println!("  ref:    {}", ev.durable_ref);
        }
        for line in ev.body.lines().take(6) {
            println!("  > {line}");
        }
        println!();
    }
}

fn print_pending(resp: &PendingResponse) {
    if resp.events.is_empty() {
        if resp.total_pending > 0 && resp.offset > 0 {
            println!(
                "No pending events at offset {} ({} total pending).",
                resp.offset, resp.total_pending
            );
        } else {
            println!("No pending harvested events.");
        }
        return;
    }
    println!("Precedence: {}\n", resp.precedence_rule);
    if !resp.conflict_hints.is_empty() {
        println!("Conflict hints (PR trumps session):");
        for h in &resp.conflict_hints {
            println!("  ! {}", h.guidance);
        }
        println!();
    }
    let multi_clusters: Vec<_> = resp
        .clusters
        .iter()
        .filter(|c| c.event_ids.len() > 1 || c.conflict_count > 0)
        .collect();
    if !multi_clusters.is_empty() {
        println!("Episode clusters ({} grouped):", multi_clusters.len());
        for c in &multi_clusters {
            println!(
                "  * [{}] {} — {} events (highest A{}, {} conflict{}): {}",
                c.repo_id,
                c.label,
                c.event_ids.len(),
                c.highest_authority,
                c.conflict_count,
                if c.conflict_count == 1 { "" } else { "s" },
                c.event_ids.join(", ")
            );
        }
        println!();
    }
    let total = resp.total_pending.max(resp.events.len());
    if resp.offset > 0 || total > resp.events.len() {
        println!(
            "Pending events ({} of {}, offset {}):\n",
            resp.events.len(),
            total,
            resp.offset
        );
    } else {
        println!("Pending events ({}):\n", resp.events.len());
    }
    for ev in &resp.events {
        println!(
            "- [{}] (A{} {} | {}) {}",
            ev.id,
            ev.authority,
            authority::label(ev.authority),
            ev.source_kind,
            ev.title
        );
        if !ev.branch.is_empty() {
            println!("  branch: {}", ev.branch);
        }
        if !ev.paths.is_empty() {
            println!("  paths:  {}", ev.paths.join(", "));
        }
        if !ev.durable_ref.is_empty() {
            println!("  ref:    {}", ev.durable_ref);
        }
        for line in ev.body.lines().take(6) {
            println!("  > {line}");
        }
        println!();
    }
}

fn print_metrics(m: &MetricsResponse, base_url: &str) {
    let scope_label = m.repo_filter.as_deref().unwrap_or("all repos");
    let window_label = if m.days_filter == 0 {
        "all time".to_string()
    } else {
        format!("last {}d", m.days_filter)
    };
    println!("sophie metrics ({scope_label} | {window_label}) @ {base_url}");

    println!("\nTool Telemetry:");
    if m.tool_calls_total == 0 {
        println!("  No recorded tool calls in this window yet.");
    } else {
        let breakdown = m
            .tool_counts
            .iter()
            .map(|c| format!("{}={}", c.tool, c.calls))
            .collect::<Vec<_>>()
            .join(", ");
        println!("  Total calls:       {} ({breakdown})", m.tool_calls_total);
    }

    if m.recall_calls > 0 {
        println!("\nRecall Performance ({} calls):", m.recall_calls);
        println!(
            "  Hit rate:          {:.1}% L0 | {:.1}% L0+L1",
            m.recall_l0_hit_rate * 100.0,
            m.recall_any_hit_rate * 100.0
        );
        println!(
            "  Latency:           p50 {:.2}ms | p95 {:.2}ms",
            m.recall_p50_ms, m.recall_p95_ms
        );
        println!(
            "  Context cost:      avg {} bytes (~{} est tokens/recall)",
            m.recall_avg_bytes, m.recall_avg_est_tokens
        );
        if !m.recent_zero_hit_recalls.is_empty() {
            println!("  Recent zero-hit recalls:");
            for miss in m.recent_zero_hit_recalls.iter().take(5) {
                let repo = if miss.repo_id.is_empty() {
                    "*"
                } else {
                    miss.repo_id.as_str()
                };
                let query = if miss.query.is_empty() {
                    "(no query)"
                } else {
                    miss.query.as_str()
                };
                let paths = if miss.paths.is_empty() {
                    String::new()
                } else {
                    format!(" paths=[{}]", miss.paths.join(", "))
                };
                println!("    - [{repo}] {query}{paths}");
            }
        }
    }

    println!("\nLesson Utilization & Flywheel:");
    println!(
        "  Lessons:           {} active, {} codified ({:.0}% codification rate)",
        m.lessons_active,
        m.lessons_codified,
        m.codification_ratio * 100.0
    );
    let live_lessons = m.lessons_active + m.lessons_codified;
    println!(
        "  Utilization:       {}/{} recalled >=1x ({:.0}%) | {} total recalls",
        m.lessons_recalled_once_plus,
        live_lessons,
        m.lesson_utilization_ratio * 100.0,
        m.total_lesson_recalls
    );
    println!(
        "  Feedback votes:    +{} helpful | -{} harmful",
        m.total_helpful_votes, m.total_harmful_votes
    );

    if !m.weekly_steer_trend.is_empty() {
        println!("\nWeekly Signal & Human Steer-Ratio Trend:");
        println!(
            "  {:12} {:>7} {:>8} {:>11} {:>7} {:>7}",
            "Week", "Steers", "Msgs", "Steer%", "PRRev", "Commits"
        );
        for b in &m.weekly_steer_trend {
            let steer_pct = if b.session_steers + b.session_messages > 0 {
                format!("{:5.1}%", b.steer_ratio * 100.0)
            } else {
                "   -  ".to_string()
            };
            println!(
                "  {:12} {:>7} {:>8} {:>11} {:>7} {:>7}",
                b.week_start,
                b.session_steers,
                b.session_messages,
                steer_pct,
                b.pr_reviews,
                b.git_commits
            );
        }
    }

    println!("\nRepeat-Mistake Detector (post-lesson steers/PR reviews on overlapping paths):");
    if m.repeat_mistakes.is_empty() {
        println!("  [ok] No post-lesson repeat-mistake signals detected.");
    } else {
        println!(
            "  [!!] {} potential repeat-mistake signal(s) found:",
            m.repeat_mistakes.len()
        );
        for rm in m.repeat_mistakes.iter().take(10) {
            println!(
                "  - lesson [{}] ({}) \"{}\"",
                rm.lesson_id, rm.lesson_status, rm.lesson_title
            );
            println!(
                "    later {} [{}] in {}: \"{}\"",
                rm.event_source, rm.event_id, rm.event_repo, rm.event_title
            );
            println!("    overlap: {}", rm.overlapping_paths.join(", "));
        }
    }
}
