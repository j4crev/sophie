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

/// Returns standalone Antigravity brain directories (`$ANTIGRAVITY_BRAIN_DIR`, or
/// `~/.gemini/antigravity/brain` and `~/.gemini/antigravity-cli/brain`).
pub fn default_antigravity_brain_dirs() -> Vec<PathBuf> {
    if let Ok(p) = std::env::var("ANTIGRAVITY_BRAIN_DIR")
        && !p.trim().is_empty()
    {
        let path = PathBuf::from(p);
        return if path.is_dir() {
            vec![path]
        } else {
            Vec::new()
        };
    }
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    [
        home.join(".gemini/antigravity/brain"),
        home.join(".gemini/antigravity-cli/brain"),
    ]
    .into_iter()
    .filter(|p| p.is_dir())
    .collect()
}

/// Discovers workspace/repository paths referenced in recent Antigravity conversation logs.
pub fn discover_antigravity_project_paths(brain_dir: &Path) -> Vec<PathBuf> {
    let mut conv_dirs = list_conversation_dirs(brain_dir);
    conv_dirs.sort_by(|a, b| file_mtime(&b.1).cmp(&file_mtime(&a.1)));

    let mut found = BTreeSet::new();
    for (conv_dir, transcript) in conv_dirs.into_iter().take(50) {
        let probe = full_transcript_path(&conv_dir).unwrap_or(transcript);
        for ws in extract_conversation_workspaces(&probe) {
            found.insert(PathBuf::from(ws));
        }
    }
    found.into_iter().collect()
}

/// Harvests user messages from Antigravity `transcript.jsonl` conversation ledgers.
pub fn harvest_antigravity_sessions_from(
    brain_dirs: &[PathBuf],
    repo: &RepoMeta,
    watermark_iso: Option<&str>,
    limit: usize,
    skip_t3_wrapped: bool,
) -> Result<SourceHarvest, String> {
    let mut conv_dirs = Vec::new();
    for brain_dir in brain_dirs {
        if brain_dir.is_dir() {
            conv_dirs.extend(list_conversation_dirs(brain_dir));
        }
    }
    if conv_dirs.is_empty() {
        return Ok(SourceHarvest::default());
    }
    conv_dirs.sort_by(|a, b| file_mtime(&b.1).cmp(&file_mtime(&a.1)));

    let repo_dir = repo_dir_name(repo);
    let wm = watermark_iso.unwrap_or("");
    let mut newest_iso = wm.to_string();
    let mut events = Vec::new();

    for (conv_dir, transcript_path) in conv_dirs.into_iter().take(150) {
        let probe = full_transcript_path(&conv_dir).unwrap_or_else(|| transcript_path.clone());
        let workspaces = extract_conversation_workspaces(&probe);

        let conv_match = if workspaces.is_empty() {
            // No explicit workspace header in transcript; fall back to repo-name matching.
            RepoPathMatch::Parent
        } else {
            let mut best = RepoPathMatch::None;
            for ws in &workspaces {
                match match_cwd_to_repo(ws, &repo.root_path) {
                    RepoPathMatch::Direct => {
                        best = RepoPathMatch::Direct;
                        break;
                    }
                    RepoPathMatch::Parent => best = RepoPathMatch::Parent,
                    RepoPathMatch::None => {}
                }
            }
            best
        };
        if conv_match == RepoPathMatch::None {
            continue;
        }

        let title = std::fs::read_to_string(conv_dir.join("short_title.txt"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Antigravity".to_string());

        let Ok(file) = File::open(&transcript_path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            if !line.contains("USER_INPUT") {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if val.get("type").and_then(Value::as_str) != Some("USER_INPUT") {
                continue;
            }
            if let Some(src) = val.get("source").and_then(Value::as_str)
                && src != "USER_EXPLICIT"
            {
                continue;
            }

            let created_at = val
                .get("created_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if created_at.is_empty() || (!wm.is_empty() && created_at.as_str() <= wm) {
                continue;
            }

            let Some(raw_text) = val.get("content").and_then(Value::as_str) else {
                continue;
            };
            if skip_t3_wrapped && has_t3_wrapper(raw_text) {
                continue;
            }

            if created_at > newest_iso {
                newest_iso = created_at.clone();
            }

            if conv_match == RepoPathMatch::Parent {
                let cleaned = strip_harness_wrappers(raw_text);
                if !mentions_repo(&cleaned, &title, "", &repo_dir) {
                    continue;
                }
            }

            if let Some(ev) = build_session_event(
                "agy",
                repo,
                raw_text,
                &title,
                String::new(),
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
            key: format!("antigravity:{}", repo.id),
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

fn list_conversation_dirs(brain_dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(brain_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let conv_dir = entry.path();
        if !conv_dir.is_dir() {
            continue;
        }
        let logs = conv_dir.join(".system_generated/logs");
        let compact = logs.join("transcript.jsonl");
        let full = logs.join("transcript_full.jsonl");
        if compact.is_file() {
            out.push((conv_dir, compact));
        } else if full.is_file() {
            out.push((conv_dir, full));
        }
    }
    out
}

fn full_transcript_path(conv_dir: &Path) -> Option<PathBuf> {
    let full = conv_dir.join(".system_generated/logs/transcript_full.jsonl");
    full.is_file().then_some(full)
}

/// Extracts workspace directory paths from step 0's `<workspace_folders>` / `Active Workspaces`
/// metadata lines if present.
fn extract_conversation_workspaces(transcript_path: &Path) -> Vec<String> {
    let Ok(file) = File::open(transcript_path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut workspaces = BTreeSet::new();
    let mut in_active_workspaces = false;

    for line in reader.lines().take(5).map_while(Result::ok) {
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) != Some("USER_INPUT") {
            continue;
        }
        let Some(content) = val.get("content").and_then(Value::as_str) else {
            continue;
        };
        for l in content.lines() {
            let trimmed = l.trim();
            if trimmed == "Active Workspaces:" {
                in_active_workspaces = true;
                continue;
            }
            if in_active_workspaces {
                if let Some(rest) = trimmed.strip_prefix("- ") {
                    let p = rest.trim();
                    if looks_like_abs_path(p) {
                        workspaces.insert(p.to_string());
                    }
                    continue;
                } else {
                    in_active_workspaces = false;
                }
            }
            if let Some(rest) = trimmed.strip_prefix("- Your working directory:") {
                let p = rest.trim();
                if looks_like_abs_path(p) {
                    workspaces.insert(p.to_string());
                }
            } else if let Some((_, after)) = trimmed.split_once("(Git repository):") {
                let p = after.trim();
                if looks_like_abs_path(p) {
                    workspaces.insert(p.to_string());
                }
            }
        }
        break;
    }

    workspaces.into_iter().collect()
}

fn looks_like_abs_path(s: &str) -> bool {
    s.starts_with('/')
        || (s.len() >= 3
            && s.as_bytes()[0].is_ascii_alphabetic()
            && s.as_bytes()[1] == b':'
            && (s.as_bytes()[2] == b'\\' || s.as_bytes()[2] == b'/'))
}

fn file_mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}
