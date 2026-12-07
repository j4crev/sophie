pub mod git;
pub mod github;
pub mod sessions;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::client::SophieClient;
use crate::harvest::git::harvest_git;
use crate::harvest::github::harvest_github_prs;
use crate::harvest::sessions::{
    SESSION_SOURCES, SessionPaths, discover_session_project_paths, harvest_all_sessions,
};
use crate::types::{
    HarvestBatchRequest, HarvestBatchResponse, RawEventInput, RepoMeta, SqlQueryRequest,
    SqlQueryResponse, WatchListResponse, WatermarkGetRequest, WatermarkResponse,
    WatermarkSetRequest,
};

/// Fixed lookback window (in days) when a harvest source has no saved watermark yet.
/// Initial (no-watermark) harvests only pull events from the last 14 days and store them
/// straight into `status = 'archived'` (L2) so day-1 setup never floods `pending`.
pub const INITIAL_HARVEST_LOOKBACK_DAYS: u64 = 14;
const MS_PER_DAY: i64 = 86_400_000;

pub fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn initial_harvest_cutoff_ms(now_ms: i64) -> i64 {
    now_ms.saturating_sub((INITIAL_HARVEST_LOOKBACK_DAYS as i64).saturating_mul(MS_PER_DAY))
}

/// Applies the initial (no-watermark) backfill policy: drops events older than `cutoff_ms`
/// and routes all remaining events straight to `status = 'archived'` (L2 lossless history).
pub fn apply_initial_backfill_policy(events: &mut Vec<RawEventInput>, cutoff_ms: i64) {
    events.retain(|ev| ev.occurred_at >= cutoff_ms);
    for ev in events.iter_mut() {
        ev.initial_status = Some("archived".to_string());
    }
}

#[derive(Debug, Clone)]
pub struct HarvestOptions {
    pub repo_path: PathBuf,
    pub include_git: bool,
    pub include_pr: bool,
    pub include_sessions: bool,
    pub limit: usize,
    pub full: bool,
}

#[derive(Debug, Default)]
pub struct SourceHarvest {
    pub events: Vec<RawEventInput>,
    pub watermark: Option<WatermarkSetRequest>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarvestRunSummary {
    pub repo: RepoMeta,
    pub result: HarvestBatchResponse,
    pub notes: Vec<String>,
}

/// Discovers unique canonical git repository roots from:
/// 1. Previously tracked `repos.root_path` rows in sophie's DB,
/// 2. Explicitly configured `--watch` directories (either a git repo itself or a parent folder
///    containing immediate child git repos), and
/// 3. Installed local coding-agent session stores (Claude Code, Codex, Antigravity, OpenCode,
///    and T3 Code) when present on disk.
pub fn discover_git_repos(
    tracked_roots: &[PathBuf],
    watch_dirs: &[PathBuf],
    session_paths: Option<&SessionPaths>,
) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();

    for root in tracked_roots {
        collect_git_repos_from_path(root, false, &mut seen);
    }

    for dir in watch_dirs {
        collect_git_repos_from_path(dir, true, &mut seen);
    }

    if let Some(paths) = session_paths {
        for path in discover_session_project_paths(paths) {
            collect_git_repos_from_path(&path, true, &mut seen);
        }
    }

    seen.into_iter().collect()
}

fn collect_git_repos_from_path(path: &Path, scan_children_if_parent: bool, out: &mut BTreeSet<PathBuf>) {
    if !path.is_dir() {
        return;
    }
    if path.join(".git").exists() {
        if let Ok(canon) = std::fs::canonicalize(path) {
            out.insert(canon);
        }
        return;
    }
    if !scan_children_if_parent {
        return;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_str().is_some_and(|s| s.starts_with('.')) {
            continue;
        }
        let child = entry.path();
        if child.is_dir() && child.join(".git").exists()
            && let Ok(canon) = std::fs::canonicalize(&child)
        {
            out.insert(canon);
        }
    }
}

/// Queries the running sophie server for all persisted `watched_dirs` paths.
pub async fn fetch_watched_dirs(client: &SophieClient) -> Vec<PathBuf> {
    let resp: Result<WatchListResponse, String> = client
        .post_json("/v1/watch/list", &serde_json::json!({}))
        .await;
    match resp {
        Ok(r) => r.dirs.into_iter().map(|d| PathBuf::from(d.path)).collect(),
        Err(_) => Vec::new(),
    }
}

/// Queries the running sophie server for all currently tracked repository `root_path`s.
pub async fn fetch_tracked_repo_roots(client: &SophieClient) -> Vec<PathBuf> {
    let resp: Result<SqlQueryResponse, String> = client
        .post_json(
            "/v1/sql",
            &SqlQueryRequest {
                sql: "SELECT root_path FROM repos ORDER BY updated_at DESC".to_string(),
                max_rows: 500,
                record_metrics: false,
            },
        )
        .await;
    match resp {
        Ok(r) => r
            .rows
            .into_iter()
            .filter_map(|row| {
                row.get("root_path")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Harvests a single git repository across enabled sources and posts the batch to sophie.
/// Blocking subprocess (`git`, `gh`) and SQLite reads run on Tokio's blocking thread pool.
pub async fn harvest_repo(
    client: &SophieClient,
    opts: HarvestOptions,
) -> Result<HarvestRunSummary, String> {
    let repo_path = opts.repo_path.clone();
    let repo = tokio::task::spawn_blocking(move || resolve_repo_meta(&repo_path))
        .await
        .map_err(|e| format!("harvest task panicked: {e}"))??;

    client.ensure_running().await?;

    let wm_pr = if opts.include_pr && !opts.full {
        fetch_watermark(client, &format!("gh_pr:{}", repo.id)).await
    } else {
        None
    };
    let wm_git = if opts.include_git && !opts.full {
        fetch_watermark(client, &format!("git:{}", repo.id)).await
    } else {
        None
    };
    let mut session_watermarks = HashMap::new();
    if opts.include_sessions && !opts.full {
        for source in SESSION_SOURCES {
            let key = format!("{source}:{}", repo.id);
            if let Some(cursor) = fetch_watermark(client, &key).await {
                session_watermarks.insert(key, cursor);
            }
        }
    }

    let repo_for_blocking = repo.clone();
    let include_pr = opts.include_pr;
    let include_git = opts.include_git;
    let include_sessions = opts.include_sessions;
    let limit = opts.limit;

    let (all_events, all_watermarks, notes) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let mut all_events = Vec::new();
        let mut all_watermarks = Vec::new();
        let mut notes = Vec::new();
        let initial_cutoff_ms = initial_harvest_cutoff_ms(current_unix_ms());

        // 1. GitHub PRs & human reviews (Authority 1)
        if include_pr {
            let mut res = harvest_github_prs(&repo_for_blocking, wm_pr.as_deref(), limit)?;
            if wm_pr.is_none() {
                apply_initial_backfill_policy(&mut res.events, initial_cutoff_ms);
            }
            if let Some(n) = res.note {
                notes.push(n);
            }
            all_events.extend(res.events);
            if let Some(w) = res.watermark {
                all_watermarks.push(w);
            }
        }

        // 2. Git commits — ALL commit types (Authority 2)
        if include_git {
            let mut res = harvest_git(&repo_for_blocking, wm_git.as_deref(), limit)?;
            if wm_git.is_none() {
                apply_initial_backfill_policy(&mut res.events, initial_cutoff_ms);
            }
            if let Some(n) = res.note {
                notes.push(n);
            }
            all_events.extend(res.events);
            if let Some(w) = res.watermark {
                all_watermarks.push(w);
            }
        }

        // 3. Local coding-agent session logs (Authority 3: Claude Code, Codex, Antigravity, OpenCode, Cursor, T3 Code)
        if include_sessions {
            let session_paths = SessionPaths::detect();
            for mut res in harvest_all_sessions(
                &repo_for_blocking,
                &session_paths,
                &session_watermarks,
                limit,
            )? {
                let had_wm = res
                    .watermark
                    .as_ref()
                    .is_some_and(|w| session_watermarks.contains_key(&w.key));
                if !had_wm {
                    apply_initial_backfill_policy(&mut res.events, initial_cutoff_ms);
                }
                if let Some(n) = res.note {
                    notes.push(n);
                }
                all_events.extend(res.events);
                if let Some(w) = res.watermark {
                    all_watermarks.push(w);
                }
            }
        }

        Ok((all_events, all_watermarks, notes))
    })
    .await
    .map_err(|e| format!("harvest task panicked: {e}"))??;

    let result: HarvestBatchResponse = client
        .post_json(
            "/v1/harvest",
            &HarvestBatchRequest {
                repo: Some(repo.clone()),
                events: all_events,
                watermarks: all_watermarks,
            },
        )
        .await?;

    Ok(HarvestRunSummary {
        repo,
        result,
        notes,
    })
}

async fn fetch_watermark(client: &SophieClient, key: &str) -> Option<String> {
    let resp: Result<WatermarkResponse, String> = client
        .post_json(
            "/v1/watermarks/get",
            &WatermarkGetRequest {
                key: key.to_string(),
            },
        )
        .await;
    resp.ok().and_then(|r| r.cursor)
}

/// Resolves canonical `RepoMeta` for `path` (git toplevel + normalized `owner/repo` slug if remote exists).
pub fn resolve_repo_meta(path: &Path) -> Result<RepoMeta, String> {
    let abs = std::fs::canonicalize(path)
        .map_err(|e| format!("cannot resolve path `{}`: {e}", path.display()))?;

    let toplevel = Command::new("git")
        .arg("-C")
        .arg(&abs)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let root_path = toplevel.unwrap_or_else(|| abs.to_string_lossy().into_owned());

    let remote_url = Command::new("git")
        .arg("-C")
        .arg(&root_path)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let id = parse_repo_slug(&remote_url).unwrap_or_else(|| {
        let dirname = Path::new(&root_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repo");
        format!("local/{dirname}")
    });

    Ok(RepoMeta {
        id,
        root_path,
        remote_url,
    })
}

/// Parses `owner/repo` from SSH or HTTPS git remote URLs.
pub fn parse_repo_slug(remote: &str) -> Option<String> {
    let trimmed = remote.trim().trim_end_matches('/').trim_end_matches(".git");
    if trimmed.is_empty() {
        return None;
    }
    // SSH: git@github.com:owner/repo
    if let Some((_, rest)) = trimmed.split_once(':')
        && !trimmed.starts_with("http://")
        && !trimmed.starts_with("https://")
        && !trimmed.starts_with("ssh://")
    {
        let slug = rest.trim_start_matches('/');
        if slug.split('/').count() == 2 {
            return Some(slug.to_string());
        }
    }
    // HTTPS/SSH URL: https://github.com/owner/repo
    if let Some((_, after_scheme)) = trimmed.split_once("://") {
        let parts: Vec<&str> = after_scheme.split('/').collect();
        if parts.len() >= 3 {
            let owner = parts[parts.len() - 2];
            let repo = parts[parts.len() - 1];
            if !owner.is_empty() && !repo.is_empty() {
                return Some(format!("{owner}/{repo}"));
            }
        }
    }
    None
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let taken: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_remotes() {
        assert_eq!(
            parse_repo_slug("git@github.com:j4crev/rodedb.git").as_deref(),
            Some("j4crev/rodedb")
        );
        assert_eq!(
            parse_repo_slug("https://github.com/j4crev/bebox.git").as_deref(),
            Some("j4crev/bebox")
        );
        assert_eq!(
            parse_repo_slug("https://github.com/j4crev/dimedb/").as_deref(),
            Some("j4crev/dimedb")
        );
        assert_eq!(parse_repo_slug(""), None);
    }

    #[test]
    fn discovers_repos_from_tracked_watch_and_t3_db() {
        let base = std::env::temp_dir().join(format!(
            "sophie_discover_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let parent = base.join("workspace");
        let repo_a = parent.join("repo_a");
        let repo_b = parent.join("repo_b");
        let not_a_repo = parent.join("notes");
        let hidden_repo = parent.join(".hidden_repo");
        let standalone = base.join("standalone");
        let tracked_only = base.join("tracked_only");
        let watched_direct = base.join("watched_direct");
        let deleted_proj = base.join("deleted_proj");

        for dir in [
            &repo_a,
            &repo_b,
            &hidden_repo,
            &standalone,
            &tracked_only,
            &watched_direct,
            &deleted_proj,
        ] {
            std::fs::create_dir_all(dir.join(".git")).unwrap();
        }
        std::fs::create_dir_all(&not_a_repo).unwrap();

        let t3_db = base.join("statev2.sqlite");
        let conn = rusqlite::Connection::open(&t3_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                workspace_root TEXT NOT NULL,
                tracked_folders_json TEXT,
                deleted_at TEXT
            );",
        )
        .unwrap();
        let tracked_json = serde_json::json!([{ "path": repo_a.to_string_lossy() }]).to_string();
        conn.execute(
            "INSERT INTO projection_projects VALUES ('p1', ?1, ?2, NULL)",
            rusqlite::params![parent.to_string_lossy(), tracked_json],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_projects VALUES ('p2', ?1, NULL, NULL)",
            rusqlite::params![standalone.to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_projects VALUES ('p3', ?1, NULL, '2026-01-01T00:00:00Z')",
            rusqlite::params![deleted_proj.to_string_lossy()],
        )
        .unwrap();
        drop(conn);

        let session_paths = SessionPaths {
            t3_db: Some(t3_db),
            ..SessionPaths::empty()
        };
        let discovered = discover_git_repos(
            &[tracked_only.clone(), base.join("missing")],
            &[watched_direct.clone(), repo_a.clone()],
            Some(&session_paths),
        );

        let expected: BTreeSet<PathBuf> = [repo_a, repo_b, standalone, tracked_only, watched_direct]
            .into_iter()
            .map(|p| std::fs::canonicalize(p).unwrap())
            .collect();
        let actual: BTreeSet<PathBuf> = discovered.into_iter().collect();
        assert_eq!(actual, expected);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn initial_backfill_policy_keeps_last_14d_archived_and_drops_older() {
        let now_ms = 1_800_000_000_000_i64;
        let cutoff = initial_harvest_cutoff_ms(now_ms);
        let mk = |id: &str, age_days: i64, status: Option<&str>| RawEventInput {
            id: id.to_string(),
            repo_id: "owner/repo".to_string(),
            source_kind: "pr_review".to_string(),
            authority: 1,
            signal_kind: "correction".to_string(),
            title: id.to_string(),
            body: id.to_string(),
            branch: "feat/x".to_string(),
            durable_ref: String::new(),
            paths: vec![],
            occurred_at: now_ms - age_days * MS_PER_DAY,
            initial_status: status.map(ToString::to_string),
        };
        let mut events = vec![
            mk("old_pr", 20, None),
            mk("recent_pr", 3, None),
            mk("recent_steer", 10, Some("pending")),
            mk("old_steer", 15, Some("pending")),
        ];
        apply_initial_backfill_policy(&mut events, cutoff);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].id, "recent_pr");
        assert_eq!(events[0].initial_status.as_deref(), Some("archived"));
        assert_eq!(events[1].id, "recent_steer");
        assert_eq!(events[1].initial_status.as_deref(), Some("archived"));
    }
}
