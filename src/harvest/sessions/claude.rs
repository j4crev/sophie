use std::collections::BTreeSet;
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

pub fn default_claude_projects_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CLAUDE_PROJECTS_DIR")
        && !p.trim().is_empty()
    {
        let path = PathBuf::from(p);
        return path.is_dir().then_some(path);
    }
    let candidate = home_dir()?.join(".claude/projects");
    candidate.is_dir().then_some(candidate)
}

/// Discovers project working directories recorded in Claude Code's `~/.claude/projects` logs.
pub fn discover_claude_project_paths(projects_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(projects_dir) else {
        return Vec::new();
    };
    let mut found = BTreeSet::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let mut files = list_jsonl_files(&dir);
        sort_newest_first(&mut files);
        for file in files.into_iter().take(2) {
            if let Some(cwd) = read_first_cwd(&file) {
                found.insert(PathBuf::from(cwd));
                break;
            }
        }
    }
    found.into_iter().collect()
}

/// Harvests user messages from Claude Code JSONL transcripts under `projects_dir`.
pub fn harvest_claude_sessions_from(
    projects_dir: &Path,
    repo: &RepoMeta,
    watermark_iso: Option<&str>,
    limit: usize,
    skip_t3_wrapped: bool,
) -> Result<SourceHarvest, String> {
    if !projects_dir.is_dir() {
        return Ok(SourceHarvest::default());
    }
    let Ok(entries) = std::fs::read_dir(projects_dir) else {
        return Ok(SourceHarvest::default());
    };

    let mut candidate_files = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let mut files = list_jsonl_files(&dir);
        sort_newest_first(&mut files);
        // Probe the newest transcript in each project folder to skip unrelated repos quickly.
        let Some(first_cwd) = files.iter().take(3).find_map(|f| read_first_cwd(f)) else {
            continue;
        };
        let dir_match = match_cwd_to_repo(&first_cwd, &repo.root_path);
        if dir_match == RepoPathMatch::None {
            continue;
        }
        for f in files.into_iter().take(40) {
            candidate_files.push((f, dir_match));
        }
    }

    if candidate_files.is_empty() {
        return Ok(SourceHarvest::default());
    }

    candidate_files.sort_by(|a, b| file_mtime(&b.0).cmp(&file_mtime(&a.0)));

    let repo_dir = repo_dir_name(repo);
    let wm = watermark_iso.unwrap_or("");
    let mut newest_iso = wm.to_string();
    let mut events = Vec::new();

    for (file_path, default_match) in candidate_files {
        let Ok(file) = File::open(&file_path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            if !line.contains("\"user\"") {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if val.get("type").and_then(Value::as_str) != Some("user") {
                continue;
            }
            if val.get("isSidechain").and_then(Value::as_bool) == Some(true)
                || val.get("isMeta").and_then(Value::as_bool) == Some(true)
            {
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

            let cwd_match = val
                .get("cwd")
                .and_then(Value::as_str)
                .map(|c| match_cwd_to_repo(c, &repo.root_path))
                .unwrap_or(default_match);
            if cwd_match == RepoPathMatch::None {
                continue;
            }

            let Some(raw_text) = extract_claude_user_text(&val) else {
                continue;
            };
            if skip_t3_wrapped && has_t3_wrapper(&raw_text) {
                continue;
            }

            if created_at > newest_iso {
                newest_iso = created_at.clone();
            }

            if cwd_match == RepoPathMatch::Parent {
                let cleaned = strip_harness_wrappers(&raw_text);
                if !mentions_repo(&cleaned, "", "", &repo_dir) {
                    continue;
                }
            }

            let branch = val
                .get("gitBranch")
                .and_then(Value::as_str)
                .filter(|b| *b != "HEAD")
                .unwrap_or("")
                .to_string();

            if let Some(ev) = build_session_event(
                "claude",
                repo,
                &raw_text,
                "Claude Code",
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
        if events.len() >= limit {
            break;
        }
    }

    let watermark = if !newest_iso.is_empty() && newest_iso != wm {
        Some(WatermarkSetRequest {
            key: format!("claude:{}", repo.id),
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

fn extract_claude_user_text(val: &Value) -> Option<String> {
    let content = val.get("message")?.get("content")?;
    match content {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                // Skip `tool_result` blocks embedded in `type: "user"` entries.
                if item.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = item.get("text").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    parts.push(t.trim());
                }
            }
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

fn read_first_cwd(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().take(25).map_while(Result::ok) {
        if let Ok(val) = serde_json::from_str::<Value>(&line)
            && let Some(cwd) = val.get("cwd").and_then(Value::as_str)
            && !cwd.trim().is_empty()
        {
            return Some(cwd.trim().to_string());
        }
    }
    None
}

fn list_jsonl_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect()
}

fn file_mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn sort_newest_first(files: &mut [PathBuf]) {
    files.sort_by(|a, b| file_mtime(b).cmp(&file_mtime(a)));
}
