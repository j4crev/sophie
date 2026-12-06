use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::harvest::SourceHarvest;
use crate::harvest::github::parse_iso_ms;
use crate::harvest::sessions::{
    build_session_event, home_dir, mentions_repo, normalize_path_str, repo_dir_name,
    strip_harness_wrappers,
};
use crate::types::{RepoMeta, WatermarkSetRequest};

pub fn default_t3_state_db() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("T3_STATE_DB")
        && !p.trim().is_empty()
    {
        let path = PathBuf::from(p);
        return path.exists().then_some(path);
    }
    let candidate = home_dir()?.join(".t3/userdata/statev2.sqlite");
    candidate.exists().then_some(candidate)
}

/// Discovers all non-deleted project workspace roots and tracked folders registered in T3 Code.
pub fn discover_t3_project_paths(db_path: &Path) -> Result<Vec<PathBuf>, String> {
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        format!(
            "failed opening T3 state DB `{}` read-only: {e}",
            db_path.display()
        )
    })?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(1500));

    let mut stmt = conn
        .prepare(
            "SELECT workspace_root, tracked_folders_json
             FROM projection_projects
             WHERE deleted_at IS NULL",
        )
        .map_err(|e| format!("failed querying T3 projects: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(|e| format!("T3 projects query failed: {e}"))?;

    let mut paths = Vec::new();
    for row in rows.flatten() {
        let (ws_root, tracked_json) = row;
        if !ws_root.trim().is_empty() {
            paths.push(PathBuf::from(ws_root.trim()));
        }
        if let Some(json_str) = tracked_json
            && let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(&json_str)
        {
            for entry in entries {
                if let Some(p) = entry.get("path").and_then(Value::as_str)
                    && !p.trim().is_empty()
                {
                    paths.push(PathBuf::from(p.trim()));
                }
            }
        }
    }
    Ok(paths)
}

/// Strictly read-only harvester over T3 Code's local SQLite thread database (`statev2.sqlite`).
pub fn harvest_t3_sessions_from(
    db_path: &Path,
    repo: &RepoMeta,
    watermark_iso: Option<&str>,
    limit: usize,
) -> Result<SourceHarvest, String> {
    if !db_path.exists() {
        return Ok(SourceHarvest::default());
    }

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        format!(
            "failed opening T3 state DB `{}` read-only: {e}",
            db_path.display()
        )
    })?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(1500));

    let matching_projects = find_matching_t3_projects(&conn, &repo.root_path)?;
    if matching_projects.is_empty() {
        return Ok(SourceHarvest::default());
    }

    let repo_dir = repo_dir_name(repo);
    let wm = watermark_iso.unwrap_or("");
    let mut newest_iso = wm.to_string();
    let mut events = Vec::new();

    let mut stmt = conn
        .prepare(
            "SELECT m.created_at, m.payload_json, t.project_id, t.title, t.payload_json
             FROM orchestration_v2_projection_messages m
             INNER JOIN orchestration_v2_projection_threads t ON t.thread_id = m.thread_id
             WHERE m.role = 'user'
               AND m.created_at > ?1
               AND t.deleted_at IS NULL
             ORDER BY m.created_at DESC
             LIMIT ?2",
        )
        .map_err(|e| format!("failed querying T3 messages: {e}"))?;

    let fetch_limit = (limit * 6).clamp(60, 1200) as i64;
    let rows = stmt
        .query_map(rusqlite::params![wm, fetch_limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| format!("T3 query failed: {e}"))?;

    for row in rows.flatten() {
        let (created_at, msg_json_str, project_id, thread_title, thread_json_str) = row;
        let Some(is_direct_project) = matching_projects.get(&project_id).copied() else {
            continue;
        };

        if created_at > newest_iso {
            newest_iso = created_at.clone();
        }

        let msg_val: Value = match serde_json::from_str(&msg_json_str) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let raw_text = msg_val
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("");

        let thread_val: Value = serde_json::from_str(&thread_json_str).unwrap_or(Value::Null);
        let branch = thread_val
            .get("branch")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let worktree_path = thread_val
            .get("worktreePath")
            .and_then(Value::as_str)
            .unwrap_or("");

        if !is_direct_project {
            let cleaned = strip_harness_wrappers(raw_text);
            if !mentions_repo(&cleaned, &thread_title, worktree_path, &repo_dir) {
                continue;
            }
        }

        if let Some(ev) = build_session_event(
            "t3",
            repo,
            raw_text,
            &thread_title,
            branch,
            &created_at,
            parse_iso_ms(&created_at),
        ) {
            events.push(ev);
            if events.len() >= limit {
                break;
            }
        }
    }

    let watermark = if !newest_iso.is_empty() && newest_iso != wm {
        Some(WatermarkSetRequest {
            key: format!("t3:{}", repo.id),
            cursor: newest_iso,
        })
    } else {
        None
    };

    Ok(SourceHarvest {
        events,
        watermark,
        note: None,
    })
}

/// Returns `project_id -> is_direct_match` (true if project workspace_root == repo root,
/// false if repo is one of multiple tracked folders under a parent workspace).
fn find_matching_t3_projects(
    conn: &Connection,
    repo_root: &str,
) -> Result<HashMap<String, bool>, String> {
    let mut map = HashMap::new();
    let repo_norm = normalize_path_str(repo_root);

    let mut stmt = conn
        .prepare(
            "SELECT project_id, workspace_root, tracked_folders_json
             FROM projection_projects
             WHERE deleted_at IS NULL",
        )
        .map_err(|e| format!("failed querying T3 projects: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| format!("T3 projects query failed: {e}"))?;

    for row in rows.flatten() {
        let (project_id, ws_root, tracked_json) = row;
        let ws_norm = normalize_path_str(&ws_root);
        if ws_norm == repo_norm {
            map.insert(project_id, true);
            continue;
        }
        let tracked_match = tracked_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_array().cloned())
            .is_some_and(|arr| {
                arr.iter().any(|entry| {
                    entry
                        .get("path")
                        .and_then(Value::as_str)
                        .is_some_and(|p| normalize_path_str(p) == repo_norm)
                })
            });
        let parent_match = !ws_norm.is_empty()
            && repo_norm
                .strip_prefix(&ws_norm)
                .is_some_and(|rest| rest.starts_with('/'));

        if tracked_match || parent_match {
            map.insert(project_id, false);
        }
    }

    Ok(map)
}
