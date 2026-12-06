use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::harvest::SourceHarvest;
use crate::harvest::github::parse_iso_ms;
use crate::harvest::sessions::{
    RepoPathMatch, build_session_event, has_t3_wrapper, home_dir, match_cwd_to_repo, mentions_repo,
    repo_dir_name, strip_harness_wrappers,
};
use crate::types::{RepoMeta, WatermarkSetRequest};

pub fn default_codex_sessions_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CODEX_SESSIONS_DIR")
        && !p.trim().is_empty()
    {
        let path = PathBuf::from(p);
        return path.is_dir().then_some(path);
    }
    let candidate = home_dir()?.join(".codex/sessions");
    candidate.is_dir().then_some(candidate)
}

/// Discovers project working directories from recent Codex CLI session metadata headers.
pub fn discover_codex_project_paths(sessions_dir: &Path) -> Vec<PathBuf> {
    let mut files = collect_jsonl_recursive(sessions_dir);
    files.sort_by(|a, b| file_mtime(b).cmp(&file_mtime(a)));

    let mut found = BTreeSet::new();
    for file in files.into_iter().take(50) {
        if let Some((cwd, _)) = read_session_meta(&file) {
            found.insert(PathBuf::from(cwd));
        }
    }
    found.into_iter().collect()
}

/// Harvests user messages from Codex CLI JSONL rollouts under `sessions_dir`.
pub fn harvest_codex_sessions_from(
    sessions_dir: &Path,
    repo: &RepoMeta,
    watermark_iso: Option<&str>,
    limit: usize,
    skip_t3_wrapped: bool,
) -> Result<SourceHarvest, String> {
    if !sessions_dir.is_dir() {
        return Ok(SourceHarvest::default());
    }

    let mut files = collect_jsonl_recursive(sessions_dir);
    if files.is_empty() {
        return Ok(SourceHarvest::default());
    }
    files.sort_by(|a, b| file_mtime(b).cmp(&file_mtime(a)));

    let repo_dir = repo_dir_name(repo);
    let wm = watermark_iso.unwrap_or("");
    let mut newest_iso = wm.to_string();
    let mut events = Vec::new();

    for file_path in files.into_iter().take(200) {
        let Some((cwd, branch)) = read_session_meta(&file_path) else {
            continue;
        };
        let cwd_match = match_cwd_to_repo(&cwd, &repo.root_path);
        if cwd_match == RepoPathMatch::None {
            continue;
        }

        let Ok(file) = File::open(&file_path) else {
            continue;
        };
        let reader = BufReader::new(file);
        let mut seen_in_session = HashSet::new();

        for line in reader.lines().map_while(Result::ok) {
            if !line.contains("\"user\"") && !line.contains("\"user_message\"") {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(raw_text) = extract_codex_user_text(&val) else {
                continue;
            };
            if skip_t3_wrapped && has_t3_wrapper(&raw_text) {
                continue;
            }

            let created_at = val
                .get("timestamp")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if created_at.is_empty() || (!wm.is_empty() && created_at.as_str() <= wm) {
                continue;
            }

            if created_at > newest_iso {
                newest_iso = created_at.clone();
            }

            let cleaned = strip_harness_wrappers(&raw_text);
            if cleaned.len() < 20 {
                continue;
            }
            // Some Codex versions emit both `event_msg(user_message)` and `response_item(role=user)`.
            if !seen_in_session.insert(cleaned.clone()) {
                continue;
            }

            if cwd_match == RepoPathMatch::Parent && !mentions_repo(&cleaned, "", "", &repo_dir) {
                continue;
            }

            if let Some(ev) = build_session_event(
                "codex",
                repo,
                &raw_text,
                "Codex",
                branch.clone(),
                &created_at,
                parse_iso_ms(&created_at),
            ) {
                events.push(ev);
                if events.len() >= limit {
                    break;
                }
            }
        }
        if events.len() >= limit {
            break;
        }
    }

    let watermark = if !newest_iso.is_empty() && newest_iso != wm {
        Some(WatermarkSetRequest {
            key: format!("codex:{}", repo.id),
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

fn read_session_meta(path: &Path) -> Option<(String, String)> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().take(5).map_while(Result::ok) {
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) == Some("session_meta")
            && let Some(payload) = val.get("payload")
            && let Some(cwd) = payload.get("cwd").and_then(Value::as_str)
            && !cwd.trim().is_empty()
        {
            let branch = payload
                .get("git")
                .and_then(|g| g.get("branch"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            return Some((cwd.trim().to_string(), branch));
        }
    }
    None
}

fn extract_codex_user_text(val: &Value) -> Option<String> {
    let payload = val.get("payload")?;
    match val.get("type").and_then(Value::as_str)? {
        "event_msg" if payload.get("type").and_then(Value::as_str) == Some("user_message") => {
            let msg = payload.get("message").and_then(Value::as_str)?.trim();
            (!msg.is_empty()).then(|| msg.to_string())
        }
        "response_item" if payload.get("role").and_then(Value::as_str) == Some("user") => {
            let items = payload.get("content")?.as_array()?;
            let mut parts = Vec::new();
            for item in items {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                if (kind == "input_text" || kind == "text")
                    && let Some(t) = item.get("text").and_then(Value::as_str)
                {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed);
                    }
                }
            }
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

fn collect_jsonl_recursive(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file()
                && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
            {
                out.push(path);
            }
        }
    }
    out
}

fn file_mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}
