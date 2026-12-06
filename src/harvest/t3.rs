use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::harvest::github::parse_iso_ms;
use crate::harvest::{SourceHarvest, truncate_chars};
use crate::types::{RawEventInput, RepoMeta, WatermarkSetRequest, authority, deterministic_id};

pub fn default_t3_state_db() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("T3_STATE_DB")
        && !p.trim().is_empty()
    {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var("HOME").ok()?;
    let candidate = PathBuf::from(home).join(".t3/userdata/statev2.sqlite");
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

/// Strictly read-only harvester over T3 Code's unified local thread database (`statev2.sqlite`).
/// Covers every provider running inside T3 Code (Antigravity, Claude Code, Codex/ChatGPT sub, etc.).
/// Stores self-contained excerpts only—never creates durable dependencies on ephemeral T3 thread IDs.
pub fn harvest_t3_sessions(
    repo: &RepoMeta,
    watermark_iso: Option<&str>,
    limit: usize,
) -> Result<SourceHarvest, String> {
    let Some(db_path) = default_t3_state_db() else {
        return Ok(SourceHarvest {
            note: Some("t3: ~/.t3/userdata/statev2.sqlite not found, skipping session harvest".to_string()),
            ..Default::default()
        });
    };

    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("failed opening T3 state DB `{}` read-only: {e}", db_path.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(1500));

    // 1. Find T3 projects matching this repo (either directly as workspace_root or inside tracked_folders_json).
    let matching_projects = find_matching_t3_projects(&conn, &repo.root_path)?;
    if matching_projects.is_empty() {
        return Ok(SourceHarvest {
            note: Some(format!("t3: no T3 Code project matches `{}`", repo.root_path)),
            ..Default::default()
        });
    }

    let repo_dir_name = Path::new(&repo.root_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let wm = watermark_iso.unwrap_or("");
    let mut newest_iso = wm.to_string();
    let mut events = Vec::new();

    // 2. Scan recent user messages from threads in those projects.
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

    // Fetch a wider slice because multi-folder workspace projects contain messages for sibling repos too.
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
        let cleaned = strip_harness_wrappers(raw_text);
        if cleaned.len() < 20 {
            continue;
        }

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

        // If this T3 project is a shared multi-folder parent (like `/home/dev/code`), only keep
        // messages/threads that clearly belong to this specific repo.
        if !is_direct_project
            && !mentions_repo(&cleaned, &thread_title, worktree_path, &repo_dir_name)
        {
            continue;
        }

        // Skip automated T3 Code wakeup/status notifications completely.
        if is_automated_harness_message(&cleaned) {
            continue;
        }

        // Bitter Lesson L2: store ALL substantive human messages losslessly.
        // Use steer heuristics only to decide whether the item surfaces in `pending`
        // for retro triage or goes straight to `archived` for query-time BM25/SQL search.
        let (source_kind, signal_kind, initial_status) = match detect_steer_signal(&cleaned) {
            Some(sig) => ("session_steer", sig, Some("pending".to_string())),
            None => ("session_message", "message", Some("archived".to_string())),
        };

        let paths = extract_mentioned_paths(&cleaned, Path::new(&repo.root_path));
        let content_excerpt = truncate_chars(&cleaned, 2000);
        let title_prefix = if thread_title.trim().is_empty() {
            format!("Session: {}", first_line(&cleaned))
        } else {
            format!(
                "Session ({}): {}",
                truncate_chars(thread_title.trim(), 50),
                first_line(&cleaned)
            )
        };

        events.push(RawEventInput {
            // Deterministic hash of repo + timestamp + excerpt (no dependence on ephemeral T3 thread_id).
            id: deterministic_id("t3", &[&repo.id, &created_at, &content_excerpt]),
            repo_id: repo.id.clone(),
            source_kind: source_kind.to_string(),
            authority: authority::SESSION_STEER,
            signal_kind: signal_kind.to_string(),
            title: truncate_chars(&title_prefix, 180),
            body: content_excerpt,
            branch,
            durable_ref: String::new(),
            paths,
            occurred_at: parse_iso_ms(&created_at),
            initial_status,
        });

        if events.len() >= limit {
            break;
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
) -> Result<std::collections::HashMap<String, bool>, String> {
    let mut map = std::collections::HashMap::new();
    let repo_norm = repo_root.trim_end_matches('/');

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
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| format!("T3 projects query failed: {e}"))?;

    for row in rows.flatten() {
        let (project_id, ws_root, tracked_json) = row;
        let ws_norm = ws_root.trim_end_matches('/');
        if ws_norm == repo_norm {
            map.insert(project_id, true);
            continue;
        }
        // Check tracked folders or parent workspace containment.
        let tracked_match = serde_json::from_str::<Value>(&tracked_json)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .is_some_and(|arr| {
                arr.iter().any(|entry| {
                    entry
                        .get("path")
                        .and_then(Value::as_str)
                        .is_some_and(|p| p.trim_end_matches('/') == repo_norm)
                })
            });
        let parent_match = !ws_norm.is_empty()
            && repo_norm
                .strip_prefix(ws_norm)
                .is_some_and(|rest| rest.starts_with('/'));

        if tracked_match || parent_match {
            map.insert(project_id, false);
        }
    }

    Ok(map)
}

fn mentions_repo(text: &str, thread_title: &str, worktree_path: &str, repo_dir: &str) -> bool {
    if repo_dir.is_empty() {
        return true;
    }
    let wt_lower = worktree_path.to_ascii_lowercase();
    if wt_lower.ends_with(&format!("/{repo_dir}")) || wt_lower.contains(&format!("/{repo_dir}/")) {
        return true;
    }
    let hay = format!("{} {}", thread_title, text).to_ascii_lowercase();
    // Match repo name as a whole token/path component.
    hay.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .any(|tok| tok == repo_dir)
}

/// Strips harness system wrappers (`<t3_code_instructions>...</t3_code_instructions>`, etc.)
/// so we only store the human's actual text.
pub fn strip_harness_wrappers(raw: &str) -> String {
    let mut s = raw.to_string();
    for tag in ["t3_code_instructions", "runtime_info", "workspace_folders"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        while let (Some(a), Some(b)) = (s.find(&open), s.find(&close)) {
            if b >= a {
                s.replace_range(a..(b + close.len()), "");
            } else {
                break;
            }
        }
    }
    if let (Some(a), Some(b)) = (s.find("<user_request>"), s.find("</user_request>"))
        && b > a
    {
        s = s[(a + "<user_request>".len())..b].to_string();
    }
    s.trim().to_string()
}

/// Detects automated T3 Code harness wakeup/status messages injected as `role = 'user'`.
pub fn is_automated_harness_message(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower.contains("which t3 code is watching for you")
        || (lower.starts_with("update on pull request #")
            && lower.contains("this pr stays linked and watched"))
        || lower.starts_with("<system_message>")
}

/// Deterministic, zero-LLM steer/decision classifier for human session messages.
pub fn detect_steer_signal(text: &str) -> Option<&'static str> {
    if is_automated_harness_message(text) {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("#learn") || lower.contains("#rule") || lower.contains("remember:") {
        return Some("decision");
    }
    let correction_cues = [
        "don't ",
        "do not ",
        "never ",
        "instead of",
        "use ",
        "prefer ",
        "avoid ",
        "make sure",
        "always ",
        "stop ",
        "wrong",
        "revert",
        "actually,",
        "actually ",
        "no, ",
        "wait, ",
        "should not",
        "shouldn't",
        "must not",
        "not what i",
        "keep this out",
        "skip ",
        "too niche",
        "trump",
    ];
    if correction_cues.iter().any(|cue| lower.contains(cue)) {
        return Some("correction");
    }
    None
}

fn first_line(s: &str) -> &str {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
}

/// Extracts repo-relative file paths mentioned in a message (ignoring absolute system paths
/// outside `repo_root`, URLs, and bare slashes).
fn extract_mentioned_paths(text: &str, repo_root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let root_prefix = format!("{}/", repo_root.to_string_lossy().trim_end_matches('/'));

    for token in text.split_whitespace() {
        let clean = token.trim_matches(|c: char| {
            matches!(c, '`' | '\'' | '"' | ',' | '.' | ':' | ';' | '(' | ')' | '[' | ']' | '<' | '>')
        });
        if !clean.contains('/') || clean.starts_with("http://") || clean.starts_with("https://") {
            continue;
        }
        let rel = if clean.starts_with('/') {
            match clean.strip_prefix(&root_prefix) {
                Some(inner) if !inner.is_empty() => inner,
                _ => continue,
            }
        } else {
            clean.trim_start_matches("./")
        };
        if rel.is_empty() || rel.starts_with('/') || rel.contains("..") {
            continue;
        }
        let looks_like_file = rel
            .rsplit('/')
            .next()
            .is_some_and(|base| !base.is_empty() && base.contains('.'));
        if (looks_like_file || repo_root.join(rel).exists()) && seen.insert(rel.to_string()) {
            out.push(rel.to_string());
            if out.len() >= 15 {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_t3_wrappers() {
        let input = "<t3_code_instructions>ignore me</t3_code_instructions>\n<user_request>Don't use unwrap in src/wal.rs</user_request>";
        assert_eq!(strip_harness_wrappers(input), "Don't use unwrap in src/wal.rs");
    }

    #[test]
    fn detects_steers_and_skips_pr_watch_wakeups() {
        assert_eq!(
            detect_steer_signal("Don't use unsafe in rodedb; prefer safe Rust."),
            Some("correction")
        );
        assert_eq!(detect_steer_signal("#learn always run sim tests"), Some("decision"));
        assert_eq!(detect_steer_signal("hello there"), None);
        assert_eq!(
            detect_steer_signal(
                "Update on pull request #3 (https://github.com/j4crev/rodedb/pull/3), which T3 Code is watching for you:\n- All 8 checks passed.\nThis PR stays linked and watched, so do not link, watch, or list it again."
            ),
            None
        );
    }

    #[test]
    fn extracts_only_repo_relative_paths() {
        let root = Path::new("/home/dev/code/rodedb");
        let paths = extract_mentioned_paths(
            "Check `/home/dev/code/rodedb`, `/`, `/etc/hosts`, `/home/dev/code/rodedb/src/wal.rs`, and `tests/branch.rs`.",
            root,
        );
        assert_eq!(paths, vec!["src/wal.rs", "tests/branch.rs"]);
    }
}
