use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::harvest::SourceHarvest;
use crate::harvest::sessions::{
    RepoPathMatch, build_session_event, home_dir, match_cwd_to_repo, mentions_repo, repo_dir_name,
    strip_harness_wrappers,
};
use crate::types::{RepoMeta, WatermarkSetRequest};

pub fn default_opencode_db() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("OPENCODE_DB")
        && !p.trim().is_empty()
    {
        let path = PathBuf::from(p);
        return path.exists().then_some(path);
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        let candidate = PathBuf::from(xdg).join("opencode/opencode.db");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    if let Some(home) = home_dir() {
        let candidate = home.join(".local/share/opencode/opencode.db");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA")
        && !local_app_data.trim().is_empty()
    {
        let candidate = PathBuf::from(local_app_data).join("opencode/opencode.db");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

/// Discovers project worktree and session directories from OpenCode's `opencode.db`.
pub fn discover_opencode_project_paths(db_path: &Path) -> Result<Vec<PathBuf>, String> {
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let conn = open_readonly(db_path)?;
    let mut found = BTreeSet::new();

    if table_exists(&conn, "project")
        && let Ok(mut stmt) = conn.prepare("SELECT worktree FROM project WHERE worktree IS NOT NULL")
        && let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0))
    {
        for wt in rows.flatten() {
            if !wt.trim().is_empty() {
                found.insert(PathBuf::from(wt.trim()));
            }
        }
    }

    for table in ["session", "session_v2"] {
        if table_exists(&conn, table)
            && column_exists(&conn, table, "directory")
            && let Ok(mut stmt) = conn.prepare(&format!(
                "SELECT DISTINCT directory FROM {table} WHERE directory IS NOT NULL"
            ))
            && let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0))
        {
            for dir in rows.flatten() {
                if !dir.trim().is_empty() {
                    found.insert(PathBuf::from(dir.trim()));
                }
            }
        }
    }

    Ok(found.into_iter().collect())
}

/// Strictly read-only harvester over OpenCode's `opencode.db` (supports both legacy
/// `session`/`message`/`part` and v2 `session_v2`/`session_message`/`session_part` layouts).
pub fn harvest_opencode_sessions_from(
    db_path: &Path,
    repo: &RepoMeta,
    watermark_ms_str: Option<&str>,
    limit: usize,
) -> Result<SourceHarvest, String> {
    if !db_path.exists() {
        return Ok(SourceHarvest::default());
    }
    let conn = open_readonly(db_path)?;
    let wm_ms: i64 = watermark_ms_str
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);

    let mut newest_ms = wm_ms;
    let mut events = Vec::new();
    let repo_dir = repo_dir_name(repo);

    if table_exists(&conn, "session")
        && table_exists(&conn, "message")
        && table_exists(&conn, "part")
    {
        harvest_legacy_schema(
            &conn,
            repo,
            &repo_dir,
            wm_ms,
            limit,
            &mut newest_ms,
            &mut events,
        )?;
    }

    if events.len() < limit
        && table_exists(&conn, "session_v2")
        && table_exists(&conn, "session_message")
    {
        harvest_v2_schema(
            &conn,
            repo,
            &repo_dir,
            wm_ms,
            limit - events.len(),
            &mut newest_ms,
            &mut events,
        )?;
    }

    let watermark = if newest_ms > wm_ms {
        Some(WatermarkSetRequest {
            key: format!("opencode:{}", repo.id),
            cursor: newest_ms.to_string(),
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

fn harvest_legacy_schema(
    conn: &Connection,
    repo: &RepoMeta,
    repo_dir: &str,
    wm_ms: i64,
    limit: usize,
    newest_ms: &mut i64,
    events: &mut Vec<crate::types::RawEventInput>,
) -> Result<(), String> {
    let mut project_worktrees: HashMap<String, String> = HashMap::new();
    if table_exists(conn, "project")
        && let Ok(mut stmt) = conn.prepare("SELECT id, worktree FROM project WHERE worktree IS NOT NULL")
        && let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
    {
        for (id, wt) in rows.flatten() {
            project_worktrees.insert(id, wt);
        }
    }

    // Find sessions matching this repository.
    let mut session_matches: HashMap<String, (RepoPathMatch, String)> = HashMap::new();
    let has_dir = column_exists(conn, "session", "directory");
    let has_title = column_exists(conn, "session", "title");
    let has_proj = column_exists(conn, "session", "project_id");
    let sql = format!(
        "SELECT id, {}, {}, {} FROM session",
        if has_dir { "COALESCE(directory, '')" } else { "''" },
        if has_title { "COALESCE(title, '')" } else { "''" },
        if has_proj { "COALESCE(project_id, '')" } else { "''" },
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("failed querying OpenCode sessions: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|e| format!("OpenCode session query failed: {e}"))?;

    for (sid, dir, title, proj_id) in rows.flatten() {
        let mut m = match_cwd_to_repo(&dir, &repo.root_path);
        if m == RepoPathMatch::None
            && let Some(wt) = project_worktrees.get(&proj_id)
        {
            m = match_cwd_to_repo(wt, &repo.root_path);
        }
        if m != RepoPathMatch::None {
            session_matches.insert(sid, (m, title));
        }
    }
    if session_matches.is_empty() {
        return Ok(());
    }

    let fetch_limit = (limit * 6).clamp(60, 1200) as i64;
    let mut msg_stmt = conn
        .prepare(
            "SELECT id, session_id, time_created, data
             FROM message
             WHERE time_created > ?1
             ORDER BY time_created DESC
             LIMIT ?2",
        )
        .map_err(|e| format!("failed querying OpenCode messages: {e}"))?;
    let mut part_stmt = conn
        .prepare("SELECT data FROM part WHERE message_id = ?1 ORDER BY time_created ASC")
        .map_err(|e| format!("failed preparing OpenCode part query: {e}"))?;

    let msg_rows = msg_stmt
        .query_map(rusqlite::params![wm_ms, fetch_limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|e| format!("OpenCode message query failed: {e}"))?;

    for (msg_id, session_id, time_created, data_json) in msg_rows.flatten() {
        let Some((sess_match, title)) = session_matches.get(&session_id) else {
            continue;
        };
        let Ok(msg_val) = serde_json::from_str::<Value>(&data_json) else {
            continue;
        };
        if msg_val.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }

        if time_created > *newest_ms {
            *newest_ms = time_created;
        }

        let mut text_parts = Vec::new();
        if let Ok(parts) = part_stmt.query_map([&msg_id], |row| row.get::<_, String>(0)) {
            for p_str in parts.flatten() {
                if let Ok(pv) = serde_json::from_str::<Value>(&p_str)
                    && pv.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = pv.get("text").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    text_parts.push(t.trim().to_string());
                }
            }
        }
        let raw_text = if text_parts.is_empty() {
            msg_val
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        } else {
            text_parts.join("\n")
        };

        if *sess_match == RepoPathMatch::Parent {
            let cleaned = strip_harness_wrappers(&raw_text);
            if !mentions_repo(&cleaned, title, "", repo_dir) {
                continue;
            }
        }

        let label = if title.trim().is_empty() {
            "OpenCode"
        } else {
            title.as_str()
        };
        let ts_key = time_created.to_string();
        if let Some(ev) = build_session_event(
            "opencode",
            repo,
            &raw_text,
            label,
            String::new(),
            &ts_key,
            time_created,
        ) {
            events.push(ev);
            if events.len() >= limit {
                break;
            }
        }
    }

    Ok(())
}

fn harvest_v2_schema(
    conn: &Connection,
    repo: &RepoMeta,
    repo_dir: &str,
    wm_ms: i64,
    limit: usize,
    newest_ms: &mut i64,
    events: &mut Vec<crate::types::RawEventInput>,
) -> Result<(), String> {
    let mut session_matches: HashMap<String, (RepoPathMatch, String)> = HashMap::new();
    let has_dir = column_exists(conn, "session_v2", "directory");
    let has_title = column_exists(conn, "session_v2", "title");
    if !has_dir {
        return Ok(());
    }

    let sql = format!(
        "SELECT id, COALESCE(directory, ''), {} FROM session_v2",
        if has_title { "COALESCE(title, '')" } else { "''" }
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("failed querying OpenCode session_v2: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| format!("OpenCode session_v2 query failed: {e}"))?;

    for (sid, dir, title) in rows.flatten() {
        let m = match_cwd_to_repo(&dir, &repo.root_path);
        if m != RepoPathMatch::None {
            session_matches.insert(sid, (m, title));
        }
    }
    if session_matches.is_empty() {
        return Ok(());
    }

    let has_time = column_exists(conn, "session_message", "time_created");
    let has_type = column_exists(conn, "session_message", "type");
    let has_parts = table_exists(conn, "session_part");
    let fetch_limit = (limit * 6).clamp(60, 1200) as i64;
    let msg_sql = format!(
        "SELECT id, session_id, {}, {}, data FROM session_message {} ORDER BY {} DESC LIMIT ?2",
        if has_time { "time_created" } else { "0" },
        if has_type { "COALESCE(type, '')" } else { "''" },
        if has_time { "WHERE time_created > ?1" } else { "WHERE 1 = 1 AND ?1 >= 0" },
        if has_time { "time_created" } else { "rowid" },
    );

    let mut msg_stmt = conn
        .prepare(&msg_sql)
        .map_err(|e| format!("failed querying OpenCode session_message: {e}"))?;
    let mut part_stmt = if has_parts {
        conn.prepare("SELECT data FROM session_part WHERE message_id = ?1")
            .ok()
    } else {
        None
    };

    let msg_rows = msg_stmt
        .query_map(rusqlite::params![wm_ms, fetch_limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| format!("OpenCode session_message query failed: {e}"))?;

    for (msg_id, session_id, time_created, msg_type, data_json) in msg_rows.flatten() {
        let Some((sess_match, title)) = session_matches.get(&session_id) else {
            continue;
        };
        let Ok(msg_val) = serde_json::from_str::<Value>(&data_json) else {
            continue;
        };
        let is_user = msg_type.eq_ignore_ascii_case("user")
            || msg_val.get("role").and_then(Value::as_str) == Some("user");
        if !is_user {
            continue;
        }
        if time_created > *newest_ms {
            *newest_ms = time_created;
        }

        let mut text_parts = Vec::new();
        if let Some(t) = msg_val.get("text").and_then(Value::as_str)
            && !t.trim().is_empty()
        {
            text_parts.push(t.trim().to_string());
        }
        if text_parts.is_empty()
            && let Some(ps) = part_stmt.as_mut()
            && let Ok(parts) = ps.query_map([&msg_id], |row| row.get::<_, String>(0))
        {
            for p_str in parts.flatten() {
                if let Ok(pv) = serde_json::from_str::<Value>(&p_str)
                    && pv.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = pv.get("text").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    text_parts.push(t.trim().to_string());
                }
            }
        }
        let raw_text = text_parts.join("\n");

        if *sess_match == RepoPathMatch::Parent {
            let cleaned = strip_harness_wrappers(&raw_text);
            if !mentions_repo(&cleaned, title, "", repo_dir) {
                continue;
            }
        }

        let label = if title.trim().is_empty() {
            "OpenCode"
        } else {
            title.as_str()
        };
        let ts_key = if time_created > 0 {
            time_created.to_string()
        } else {
            msg_id.clone()
        };
        if let Some(ev) = build_session_event(
            "opencode",
            repo,
            &raw_text,
            label,
            String::new(),
            &ts_key,
            time_created,
        ) {
            events.push(ev);
            if events.len() >= limit {
                break;
            }
        }
    }

    Ok(())
}

fn open_readonly(db_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        format!(
            "failed opening OpenCode DB `{}` read-only: {e}",
            db_path.display()
        )
    })?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(1500));
    Ok(conn)
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

fn column_exists(conn: &Connection, table: &str, col: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    rows.flatten().any(|name| name == col)
}
