use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde_json::Value;

use crate::harvest::SourceHarvest;
use crate::harvest::github::parse_iso_ms;
use crate::harvest::sessions::{
    RepoPathMatch, build_session_event, home_dir, match_cwd_to_repo, mentions_repo,
    normalize_path_str, repo_dir_name, strip_harness_wrappers,
};
use crate::types::{RepoMeta, WatermarkSetRequest};

/// Returns Cursor IDE's `User` directory (`$CURSOR_USER_DIR`, `~/.config/Cursor/User`,
/// `~/Library/Application Support/Cursor/User`, or `%APPDATA%/Cursor/User`) when it
/// contains `workspaceStorage` or `globalStorage/state.vscdb`.
pub fn default_cursor_user_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CURSOR_USER_DIR")
        && !p.trim().is_empty()
    {
        let path = PathBuf::from(p);
        return path.is_dir().then_some(path);
    }

    let mut candidates = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        candidates.push(PathBuf::from(xdg).join("Cursor/User"));
    }
    if let Some(home) = home_dir() {
        candidates.push(home.join(".config/Cursor/User"));
        candidates.push(home.join("Library/Application Support/Cursor/User"));
    }
    if let Ok(app_data) = std::env::var("APPDATA")
        && !app_data.trim().is_empty()
    {
        candidates.push(PathBuf::from(app_data).join("Cursor/User"));
    }

    candidates
        .into_iter()
        .find(|dir| dir.is_dir() && has_cursor_storage(dir))
}

/// Returns Cursor's local agent-transcripts projects directory (`$CURSOR_PROJECTS_DIR`
/// or `~/.cursor/projects`).
pub fn default_cursor_projects_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CURSOR_PROJECTS_DIR")
        && !p.trim().is_empty()
    {
        let path = PathBuf::from(p);
        return path.is_dir().then_some(path);
    }
    let candidate = home_dir()?.join(".cursor/projects");
    candidate.is_dir().then_some(candidate)
}

fn has_cursor_storage(user_dir: &Path) -> bool {
    user_dir.join("workspaceStorage").is_dir()
        || user_dir.join("globalStorage/state.vscdb").is_file()
}

/// Discovers workspace/repository paths from Cursor's `workspaceStorage/*/workspace.json`
/// and `~/.cursor/projects/<slug>` directories.
pub fn discover_cursor_project_paths(
    user_dir: Option<&Path>,
    projects_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();

    if let Some(ud) = user_dir {
        let ws_root = ud.join("workspaceStorage");
        if let Ok(entries) = std::fs::read_dir(&ws_root) {
            for entry in entries.flatten() {
                let ws_dir = entry.path();
                if !ws_dir.is_dir() {
                    continue;
                }
                for folder in read_workspace_folders(&ws_dir.join("workspace.json")) {
                    found.insert(PathBuf::from(folder));
                }
            }
        }
    }

    if let Some(pd) = projects_dir
        && let Ok(entries) = std::fs::read_dir(pd)
    {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let transcripts_dir = dir.join("agent-transcripts");
            if !transcripts_dir.is_dir() {
                continue;
            }
            if let Some(cwd) = probe_transcript_cwd(&transcripts_dir) {
                found.insert(PathBuf::from(cwd));
            } else if let Some(slug) = dir.file_name().and_then(|n| n.to_str())
                && let Some(resolved) = resolve_cursor_slug_to_existing_path(slug)
            {
                found.insert(resolved);
            }
        }
    }

    found.into_iter().collect()
}

/// Strictly read-only harvester over Cursor's local SQLite stores (`workspaceStorage` +
/// `globalStorage/state.vscdb`) and agent JSONL transcripts (`~/.cursor/projects`).
pub fn harvest_cursor_sessions_from(
    user_dir: Option<&Path>,
    projects_dir: Option<&Path>,
    repo: &RepoMeta,
    watermark_ms_str: Option<&str>,
    limit: usize,
) -> Result<SourceHarvest, String> {
    let wm_ms: i64 = watermark_ms_str
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);

    let mut newest_ms = wm_ms;
    let mut events = Vec::new();
    let mut seen_texts = HashSet::new();
    let repo_dir = repo_dir_name(repo);

    if let Some(ud) = user_dir
        && ud.is_dir()
    {
        harvest_cursor_vscdb(
            ud,
            repo,
            &repo_dir,
            wm_ms,
            limit,
            &mut newest_ms,
            &mut events,
            &mut seen_texts,
        )?;
    }

    if events.len() < limit
        && let Some(pd) = projects_dir
        && pd.is_dir()
    {
        harvest_cursor_agent_transcripts(
            pd,
            repo,
            &repo_dir,
            wm_ms,
            limit,
            &mut newest_ms,
            &mut events,
            &mut seen_texts,
        );
    }

    let watermark = if newest_ms > wm_ms {
        Some(WatermarkSetRequest {
            key: format!("cursor:{}", repo.id),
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

struct ComposerRef {
    composer_id: String,
    title: String,
    created_at_ms: i64,
    last_updated_ms: Option<i64>,
    ws_match: RepoPathMatch,
}

#[allow(clippy::too_many_arguments)]
fn harvest_cursor_vscdb(
    user_dir: &Path,
    repo: &RepoMeta,
    repo_dir: &str,
    wm_ms: i64,
    limit: usize,
    newest_ms: &mut i64,
    events: &mut Vec<crate::types::RawEventInput>,
    seen_texts: &mut HashSet<String>,
) -> Result<(), String> {
    let ws_storage = user_dir.join("workspaceStorage");
    if !ws_storage.is_dir() {
        return Ok(());
    }

    let mut composer_refs: Vec<ComposerRef> = Vec::new();
    let mut seen_composer_ids = HashSet::new();

    if let Ok(entries) = std::fs::read_dir(&ws_storage) {
        for entry in entries.flatten() {
            let ws_dir = entry.path();
            if !ws_dir.is_dir() {
                continue;
            }
            let folders = read_workspace_folders(&ws_dir.join("workspace.json"));
            let ws_match = best_repo_match(&folders, &repo.root_path);
            if ws_match == RepoPathMatch::None {
                continue;
            }

            let ws_db = ws_dir.join("state.vscdb");
            if !ws_db.is_file() {
                continue;
            }
            let Ok(conn) = open_readonly(&ws_db) else {
                continue;
            };
            if !table_exists(&conn, "ItemTable") {
                continue;
            }

            // 1. Collect Composer/Agent session IDs linked to this workspace.
            if let Some(raw_json) = query_kv_text(&conn, "ItemTable", "composer.composerData")
                && let Ok(val) = serde_json::from_str::<Value>(&raw_json)
            {
                let items = val
                    .get("allComposers")
                    .and_then(Value::as_array)
                    .or_else(|| val.as_array());
                if let Some(arr) = items {
                    for item in arr {
                        let Some(cid) = item.get("composerId").and_then(Value::as_str) else {
                            continue;
                        };
                        if cid.trim().is_empty() || !seen_composer_ids.insert(cid.to_string()) {
                            continue;
                        }
                        let title = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        let created_at_ms = parse_ts_value(item.get("createdAt")).unwrap_or(0);
                        let last_updated_ms = parse_ts_value(item.get("lastUpdatedAt"));
                        composer_refs.push(ComposerRef {
                            composer_id: cid.to_string(),
                            title,
                            created_at_ms,
                            last_updated_ms,
                            ws_match,
                        });
                    }
                }
            }

            // 2. Harvest legacy workspace-scoped AI chat tabs when present.
            if events.len() < limit
                && let Some(raw_chat) = query_kv_text(
                    &conn,
                    "ItemTable",
                    "workbench.panel.aichat.view.aichat.chatdata",
                )
                && let Ok(val) = serde_json::from_str::<Value>(&raw_chat)
                && let Some(tabs) = val.get("tabs").and_then(Value::as_array)
            {
                for tab in tabs {
                    let tab_title = tab
                        .get("chatTitle")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Cursor");
                    let tab_ts = parse_ts_value(tab.get("lastSendTime")).unwrap_or(0);
                    let Some(bubbles) = tab.get("bubbles").and_then(Value::as_array) else {
                        continue;
                    };
                    for (idx, bubble) in bubbles.iter().enumerate() {
                        if !is_user_bubble(bubble) {
                            continue;
                        }
                        let ts_ms = extract_bubble_ts(bubble).unwrap_or(tab_ts);
                        if ts_ms == 0 || ts_ms <= wm_ms {
                            continue;
                        }
                        let Some(raw_text) = extract_bubble_text(bubble) else {
                            continue;
                        };
                        if ts_ms > *newest_ms {
                            *newest_ms = ts_ms;
                        }
                        let cleaned = strip_harness_wrappers(&raw_text);
                        if cleaned.len() < 20 || !seen_texts.insert(cleaned.clone()) {
                            continue;
                        }
                        if ws_match == RepoPathMatch::Parent
                            && !mentions_repo(&cleaned, tab_title, "", repo_dir)
                        {
                            continue;
                        }
                        let ts_key = format!("aichat:{ts_ms}:{idx}");
                        if let Some(ev) = build_session_event(
                            "cursor",
                            repo,
                            &raw_text,
                            tab_title,
                            String::new(),
                            &ts_key,
                            ts_ms,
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
            }
        }
    }

    if composer_refs.is_empty() || events.len() >= limit {
        return Ok(());
    }

    let global_db = user_dir.join("globalStorage/state.vscdb");
    if !global_db.is_file() {
        return Ok(());
    }
    let conn = open_readonly(&global_db)?;
    let kv_table = if table_exists(&conn, "cursorDiskKV") {
        "cursorDiskKV"
    } else if table_exists(&conn, "ItemTable") {
        "ItemTable"
    } else {
        return Ok(());
    };

    composer_refs.sort_by_key(|c| {
        std::cmp::Reverse(c.last_updated_ms.unwrap_or(0).max(c.created_at_ms))
    });

    let query_sql = format!("SELECT value FROM {kv_table} WHERE key = ?1 LIMIT 1");
    let mut kv_stmt = conn
        .prepare(&query_sql)
        .map_err(|e| format!("failed preparing Cursor KV query: {e}"))?;

    for cref in composer_refs.into_iter().take(100) {
        if let Some(updated) = cref.last_updated_ms
            && updated > 0
            && updated <= wm_ms
        {
            continue;
        }
        let high_ts = cref.last_updated_ms.unwrap_or(0).max(cref.created_at_ms);

        let comp_key = format!("composerData:{}", cref.composer_id);
        let Some(comp_json) = query_stmt_text(&mut kv_stmt, &comp_key) else {
            continue;
        };
        let Ok(comp_val) = serde_json::from_str::<Value>(&comp_json) else {
            continue;
        };

        let title = comp_val
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| (!cref.title.is_empty()).then_some(cref.title.as_str()))
            .unwrap_or("Cursor")
            .to_string();
        let fallback_ts = parse_ts_value(comp_val.get("lastUpdatedAt"))
            .or_else(|| parse_ts_value(comp_val.get("createdAt")))
            .unwrap_or(high_ts);

        // Modern Cursor layout: `fullConversationHeadersOnly` + separate `bubbleId:<cid>:<bid>` rows.
        if let Some(headers) = comp_val
            .get("fullConversationHeadersOnly")
            .and_then(Value::as_array)
            && !headers.is_empty()
        {
            for hdr in headers {
                if let Some(t) = hdr.get("type").and_then(Value::as_i64)
                    && t != 1
                {
                    continue;
                }
                let Some(bid) = hdr.get("bubbleId").and_then(Value::as_str) else {
                    continue;
                };
                let bkey = format!("bubbleId:{}:{bid}", cref.composer_id);
                let Some(bjson) = query_stmt_text(&mut kv_stmt, &bkey) else {
                    continue;
                };
                let Ok(bval) = serde_json::from_str::<Value>(&bjson) else {
                    continue;
                };
                if !is_user_bubble(&bval) {
                    continue;
                }
                let ts_ms = extract_bubble_ts(&bval).unwrap_or(fallback_ts);
                if ts_ms == 0 || ts_ms <= wm_ms {
                    continue;
                }
                let Some(raw_text) = extract_bubble_text(&bval) else {
                    continue;
                };
                if ts_ms > *newest_ms {
                    *newest_ms = ts_ms;
                }
                let cleaned = strip_harness_wrappers(&raw_text);
                if cleaned.len() < 20 || !seen_texts.insert(cleaned.clone()) {
                    continue;
                }
                if cref.ws_match == RepoPathMatch::Parent
                    && !mentions_repo(&cleaned, &title, "", repo_dir)
                {
                    continue;
                }
                let ts_key = format!("{}:{bid}:{ts_ms}", cref.composer_id);
                if let Some(ev) = build_session_event(
                    "cursor",
                    repo,
                    &raw_text,
                    &title,
                    String::new(),
                    &ts_key,
                    ts_ms,
                ) {
                    events.push(ev);
                    if events.len() >= limit {
                        return Ok(());
                    }
                }
            }
        } else if let Some(conv) = comp_val.get("conversation").and_then(Value::as_array) {
            // Older inline `conversation` array inside `composerData:<id>`.
            for (idx, bval) in conv.iter().enumerate() {
                if !is_user_bubble(bval) {
                    continue;
                }
                let ts_ms = extract_bubble_ts(bval).unwrap_or(fallback_ts);
                if ts_ms == 0 || ts_ms <= wm_ms {
                    continue;
                }
                let Some(raw_text) = extract_bubble_text(bval) else {
                    continue;
                };
                if ts_ms > *newest_ms {
                    *newest_ms = ts_ms;
                }
                let cleaned = strip_harness_wrappers(&raw_text);
                if cleaned.len() < 20 || !seen_texts.insert(cleaned.clone()) {
                    continue;
                }
                if cref.ws_match == RepoPathMatch::Parent
                    && !mentions_repo(&cleaned, &title, "", repo_dir)
                {
                    continue;
                }
                let bid = bval
                    .get("bubbleId")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| idx.to_string());
                let ts_key = format!("{}:{bid}:{ts_ms}", cref.composer_id);
                if let Some(ev) = build_session_event(
                    "cursor",
                    repo,
                    &raw_text,
                    &title,
                    String::new(),
                    &ts_key,
                    ts_ms,
                ) {
                    events.push(ev);
                    if events.len() >= limit {
                        return Ok(());
                    }
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn harvest_cursor_agent_transcripts(
    projects_dir: &Path,
    repo: &RepoMeta,
    repo_dir: &str,
    wm_ms: i64,
    limit: usize,
    newest_ms: &mut i64,
    events: &mut Vec<crate::types::RawEventInput>,
    seen_texts: &mut HashSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(projects_dir) else {
        return;
    };

    let mut candidate_files: Vec<(PathBuf, RepoPathMatch)> = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let transcripts_dir = dir.join("agent-transcripts");
        if !transcripts_dir.is_dir() {
            continue;
        }
        let dir_match = if let Some(cwd) = probe_transcript_cwd(&transcripts_dir) {
            match_cwd_to_repo(&cwd, &repo.root_path)
        } else if let Some(slug) = dir.file_name().and_then(|n| n.to_str()) {
            match_cursor_slug_to_repo(slug, &repo.root_path)
        } else {
            RepoPathMatch::None
        };
        if dir_match == RepoPathMatch::None {
            continue;
        }
        for file in collect_transcript_jsonl(&transcripts_dir) {
            candidate_files.push((file, dir_match));
        }
    }

    if candidate_files.is_empty() {
        return;
    }
    candidate_files.sort_by_key(|a| std::cmp::Reverse(file_mtime(&a.0)));

    for (file_path, dir_match) in candidate_files.into_iter().take(60) {
        let file_mtime_ms = system_time_to_ms(file_mtime(&file_path));
        let file_stem = file_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session");

        let Ok(file) = File::open(&file_path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for (line_idx, line) in reader.lines().map_while(Result::ok).enumerate() {
            if !line.contains("\"user\"") {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let is_user = val.get("role").and_then(Value::as_str) == Some("user")
                || val.get("type").and_then(Value::as_str) == Some("user");
            if !is_user {
                continue;
            }
            let Some(raw_text) = extract_transcript_user_text(&val) else {
                continue;
            };

            let ts_ms = parse_ts_value(val.get("timestamp"))
                .or_else(|| parse_ts_value(val.get("createdAt")))
                .or_else(|| parse_ts_value(val.get("created_at")))
                .or_else(|| extract_inline_timestamp_ms(&raw_text))
                .unwrap_or(file_mtime_ms);
            if ts_ms == 0 || ts_ms <= wm_ms {
                continue;
            }

            if ts_ms > *newest_ms {
                *newest_ms = ts_ms;
            }

            let cleaned = strip_harness_wrappers(&raw_text);
            if cleaned.len() < 20 || !seen_texts.insert(cleaned.clone()) {
                continue;
            }
            if dir_match == RepoPathMatch::Parent
                && !mentions_repo(&cleaned, "Cursor", "", repo_dir)
            {
                continue;
            }

            let ts_key = format!("transcript:{file_stem}:{line_idx}:{ts_ms}");
            if let Some(ev) = build_session_event(
                "cursor",
                repo,
                &raw_text,
                "Cursor",
                String::new(),
                &ts_key,
                ts_ms,
            ) {
                events.push(ev);
                if events.len() >= limit {
                    return;
                }
            }
        }
    }
}

fn best_repo_match(folders: &[String], repo_root: &str) -> RepoPathMatch {
    let mut best = RepoPathMatch::None;
    for f in folders {
        match match_cwd_to_repo(f, repo_root) {
            RepoPathMatch::Direct => return RepoPathMatch::Direct,
            RepoPathMatch::Parent => best = RepoPathMatch::Parent,
            RepoPathMatch::None => {}
        }
    }
    best
}

fn read_workspace_folders(workspace_json: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(workspace_json) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(folder_uri) = val.get("folder").and_then(Value::as_str)
        && let Some(path) = decode_file_uri(folder_uri)
    {
        out.push(path);
    }
    if let Some(ws_uri) = val.get("workspace").and_then(Value::as_str)
        && let Some(ws_file_str) = decode_file_uri(ws_uri)
    {
        let ws_file = Path::new(&ws_file_str);
        if let Ok(ws_raw) = std::fs::read_to_string(ws_file)
            && let Ok(ws_val) = serde_json::from_str::<Value>(&ws_raw)
            && let Some(folders) = ws_val.get("folders").and_then(Value::as_array)
        {
            let base = ws_file.parent().unwrap_or_else(|| Path::new("/"));
            for f in folders {
                if let Some(p) = f.get("path").and_then(Value::as_str)
                    && !p.trim().is_empty()
                {
                    let candidate = Path::new(p.trim());
                    let resolved = if candidate.is_absolute() {
                        candidate.to_path_buf()
                    } else {
                        base.join(candidate)
                    };
                    out.push(resolved.to_string_lossy().to_string());
                } else if let Some(uri) = f.get("uri").and_then(Value::as_str)
                    && let Some(decoded) = decode_file_uri(uri)
                {
                    out.push(decoded);
                }
            }
        }
    }
    out
}

fn decode_file_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rest = if let Some(s) = trimmed.strip_prefix("file://") {
        s
    } else if trimmed.starts_with('/') {
        return Some(trimmed.to_string());
    } else {
        return None;
    };
    let decoded = percent_decode(rest);
    // Strip leading slash before Windows drive letters like `/c:/Users/...` or `/C:/Users/...`.
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        Some(decoded[1..].to_string())
    } else if !decoded.is_empty() {
        Some(decoded)
    } else {
        None
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_user_bubble(val: &Value) -> bool {
    match val.get("type") {
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        Some(Value::String(s)) => s.eq_ignore_ascii_case("user"),
        _ => val
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("user")),
    }
}

fn extract_bubble_text(val: &Value) -> Option<String> {
    for key in ["text", "rawText"] {
        if let Some(s) = val.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    if let Some(rich_str) = val.get("richText").and_then(Value::as_str)
        && let Ok(rich_val) = serde_json::from_str::<Value>(rich_str)
    {
        let mut parts = Vec::new();
        collect_lexical_text(&rich_val, &mut parts);
        let joined = parts.join(" ").trim().to_string();
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    None
}

fn collect_lexical_text(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::Object(map) => {
            if let Some(t) = map.get("text").and_then(Value::as_str)
                && !t.trim().is_empty()
            {
                out.push(t.trim().to_string());
            }
            if let Some(root) = map.get("root") {
                collect_lexical_text(root, out);
            }
            if let Some(children) = map.get("children") {
                collect_lexical_text(children, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_lexical_text(item, out);
            }
        }
        _ => {}
    }
}

fn extract_bubble_ts(val: &Value) -> Option<i64> {
    parse_ts_value(val.get("createdAt"))
        .or_else(|| parse_ts_value(val.get("timestamp")))
        .or_else(|| {
            val.get("timingInfo")
                .and_then(|ti| {
                    parse_ts_value(ti.get("clientRpcSendTime"))
                        .or_else(|| parse_ts_value(ti.get("clientStartTime")))
                })
        })
}

fn parse_ts_value(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(n) = v.as_i64() {
        return (n > 0).then_some(n);
    }
    if let Some(f) = v.as_f64() {
        let n = f as i64;
        return (n > 0).then_some(n);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if let Ok(n) = trimmed.parse::<i64>() {
            return (n > 0).then_some(n);
        }
        let ms = parse_iso_ms(trimmed);
        return (ms > 0).then_some(ms);
    }
    None
}

fn extract_transcript_user_text(val: &Value) -> Option<String> {
    let content = val
        .get("message")
        .and_then(|m| m.get("content"))
        .or_else(|| val.get("content"))
        .or_else(|| val.get("text"))?;
    match content {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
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

fn extract_inline_timestamp_ms(raw: &str) -> Option<i64> {
    let open = "<timestamp>";
    let close = "</timestamp>";
    let a = raw.find(open)?;
    let b = raw[a + open.len()..].find(close)?;
    let inner = raw[a + open.len()..a + open.len() + b].trim();
    if let Ok(n) = inner.parse::<i64>() {
        return (n > 0).then_some(n);
    }
    let ms = parse_iso_ms(inner);
    (ms > 0).then_some(ms)
}

fn collect_transcript_jsonl(transcripts_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(transcripts_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(path);
        } else if path.is_dir() {
            // Skip nested subagent transcripts; harvest top-level session JSONL files.
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("subagents"))
            {
                continue;
            }
            if let Ok(sub_entries) = std::fs::read_dir(&path) {
                for sub in sub_entries.flatten() {
                    let sp = sub.path();
                    if sp.is_file() && sp.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                        out.push(sp);
                    }
                }
            }
        }
    }
    out
}

fn probe_transcript_cwd(transcripts_dir: &Path) -> Option<String> {
    let mut files = collect_transcript_jsonl(transcripts_dir);
    files.sort_by_key(|a| std::cmp::Reverse(file_mtime(a)));
    for file_path in files.into_iter().take(2) {
        let Ok(file) = File::open(&file_path) else {
            continue;
        };
        let reader = BufReader::new(file);
        for line in reader.lines().take(10).map_while(Result::ok) {
            if let Ok(val) = serde_json::from_str::<Value>(&line)
                && let Some(cwd) = val.get("cwd").and_then(Value::as_str)
                && !cwd.trim().is_empty()
            {
                return Some(cwd.trim().to_string());
            }
        }
    }
    None
}

fn cursor_slug_for_path(path: &str) -> String {
    let norm = normalize_path_str(path);
    let trimmed = norm.trim_start_matches('/');
    trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn match_cursor_slug_to_repo(slug: &str, repo_root: &str) -> RepoPathMatch {
    if let Some(resolved) = resolve_cursor_slug_to_existing_path(slug) {
        return match_cwd_to_repo(&resolved.to_string_lossy(), repo_root);
    }
    let dir_slug = slug.trim().trim_start_matches('-');
    let repo_slug = cursor_slug_for_path(repo_root);
    let repo_slug = repo_slug.trim_start_matches('-');
    if dir_slug.is_empty() || repo_slug.is_empty() {
        return RepoPathMatch::None;
    }
    if dir_slug == repo_slug {
        RepoPathMatch::Direct
    } else {
        RepoPathMatch::None
    }
}

/// Attempts to map a Cursor project slug (e.g. `home-dev-code-sophie`) back to an existing
/// directory on disk by greedily matching real directory entries from `/`.
fn resolve_cursor_slug_to_existing_path(slug: &str) -> Option<PathBuf> {
    let remaining = slug.trim().trim_start_matches('-');
    if remaining.is_empty() {
        return None;
    }
    let root = Path::new("/");
    if !root.is_dir() {
        return None;
    }
    resolve_slug_recursive(root, remaining, 0)
}

fn resolve_slug_recursive(cur: &Path, remaining: &str, depth: usize) -> Option<PathBuf> {
    if remaining.is_empty() {
        return cur.is_dir().then(|| cur.to_path_buf());
    }
    if depth >= 16 {
        return None;
    }
    let Ok(entries) = std::fs::read_dir(cur) else {
        return None;
    };
    let mut matches: Vec<(usize, PathBuf, &str)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(ToString::to_string) else {
            continue;
        };
        let seg_slug = cursor_slug_for_path(&name);
        if seg_slug.is_empty() {
            continue;
        }
        if remaining == seg_slug {
            matches.push((seg_slug.len(), path, ""));
        } else if let Some(rest) = remaining
            .strip_prefix(&seg_slug)
            .and_then(|r| r.strip_prefix('-'))
        {
            matches.push((seg_slug.len(), path, rest));
        }
    }
    // Prefer longer directory names first (e.g. `my-repo` before `my`/`repo`).
    matches.sort_by_key(|m| std::cmp::Reverse(m.0));
    for (_, next_dir, rest) in matches {
        if let Some(found) = resolve_slug_recursive(&next_dir, rest, depth + 1) {
            return Some(found);
        }
    }
    None
}

fn open_readonly(db_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        format!(
            "failed opening Cursor DB `{}` read-only: {e}",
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

fn query_kv_text(conn: &Connection, table: &str, key: &str) -> Option<String> {
    let sql = format!("SELECT value FROM {table} WHERE key = ?1 LIMIT 1");
    let mut stmt = conn.prepare(&sql).ok()?;
    query_stmt_text(&mut stmt, key)
}

fn query_stmt_text(stmt: &mut rusqlite::Statement<'_>, key: &str) -> Option<String> {
    stmt.query_row([key], |row| {
        match row.get_ref(0)? {
            ValueRef::Text(bytes) => Ok(Some(String::from_utf8_lossy(bytes).to_string())),
            ValueRef::Blob(bytes) => Ok(Some(String::from_utf8_lossy(bytes).to_string())),
            _ => Ok(None),
        }
    })
    .ok()
    .flatten()
}

fn file_mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn system_time_to_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use crate::harvest::sessions::{SessionPaths, discover_session_project_paths, harvest_all_sessions};

    #[test]
    fn decodes_file_uris_across_platforms() {
        assert_eq!(
            decode_file_uri("file:///home/dev/code/my%20repo").as_deref(),
            Some("/home/dev/code/my repo")
        );
        assert_eq!(
            decode_file_uri("file:///c%3A/Users/dev/code/sophie").as_deref(),
            Some("c:/Users/dev/code/sophie")
        );
        assert_eq!(decode_file_uri("vscode-remote://ssh-remote/foo"), None);
    }

    #[test]
    fn harvests_cursor_vscdb_and_agent_transcripts_incrementally() {
        let base = std::env::temp_dir().join(format!(
            "sophie_cursor_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo_root = base.join("demo-repo");
        let sibling_root = base.join("demo-repo-other");
        let sub_dir = repo_root.join("crates");
        std::fs::create_dir_all(repo_root.join(".git")).unwrap();
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::create_dir_all(sibling_root.join(".git")).unwrap();

        let repo_str = repo_root.to_string_lossy().to_string();
        let repo = RepoMeta {
            id: "owner/demo-repo".to_string(),
            root_path: repo_str.clone(),
            remote_url: "https://github.com/owner/demo-repo".to_string(),
        };

        // 1. Cursor IDE storage: workspaceStorage + globalStorage/state.vscdb
        let user_dir = base.join("Cursor/User");
        let ws_dir = user_dir.join("workspaceStorage/abc123");
        let global_dir = user_dir.join("globalStorage");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::create_dir_all(&global_dir).unwrap();

        std::fs::write(
            ws_dir.join("workspace.json"),
            serde_json::json!({ "folder": format!("file://{repo_str}") }).to_string(),
        )
        .unwrap();

        let ws_db = ws_dir.join("state.vscdb");
        let ws_conn = Connection::open(&ws_db).unwrap();
        ws_conn
            .execute_batch("CREATE TABLE ItemTable (key TEXT UNIQUE, value BLOB);")
            .unwrap();
        let composer_index = serde_json::json!({
            "allComposers": [
                {
                    "composerId": "comp-1",
                    "name": "Fix WAL recovery",
                    "createdAt": 1796000001000i64,
                    "lastUpdatedAt": 1796000003000i64
                },
                {
                    "composerId": "comp-legacy",
                    "name": "Legacy inline chat",
                    "createdAt": 1796000004000i64
                }
            ]
        });
        ws_conn
            .execute(
                "INSERT INTO ItemTable VALUES ('composer.composerData', ?1)",
                rusqlite::params![composer_index.to_string()],
            )
            .unwrap();
        let aichat_legacy = serde_json::json!({
            "tabs": [{
                "chatTitle": "Old AI Chat",
                "lastSendTime": 1796000005000i64,
                "bubbles": [
                    { "type": "user", "text": "Avoid blocking the event loop in src/server.rs.", "timestamp": 1796000005000i64 },
                    { "type": "ai", "text": "Sure, I will make it async.", "timestamp": 1796000005500i64 }
                ]
            }]
        });
        ws_conn
            .execute(
                "INSERT INTO ItemTable VALUES ('workbench.panel.aichat.view.aichat.chatdata', ?1)",
                rusqlite::params![aichat_legacy.to_string()],
            )
            .unwrap();
        drop(ws_conn);

        let global_db = global_dir.join("state.vscdb");
        let g_conn = Connection::open(&global_db).unwrap();
        g_conn
            .execute_batch("CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);")
            .unwrap();
        let comp1_data = serde_json::json!({
            "composerId": "comp-1",
            "name": "Fix WAL recovery",
            "createdAt": 1796000001000i64,
            "lastUpdatedAt": 1796000003000i64,
            "fullConversationHeadersOnly": [
                { "bubbleId": "b-1", "type": 1 },
                { "bubbleId": "b-2", "type": 2 }
            ]
        });
        g_conn
            .execute(
                "INSERT INTO cursorDiskKV VALUES ('composerData:comp-1', ?1)",
                rusqlite::params![comp1_data.to_string().into_bytes()],
            )
            .unwrap();
        let b1 = serde_json::json!({
            "bubbleId": "b-1",
            "type": 1,
            "text": "Never use unwrap when decoding frames in src/wal.rs.",
            "timingInfo": { "clientRpcSendTime": 1796000002000i64 }
        });
        let b2 = serde_json::json!({
            "bubbleId": "b-2",
            "type": 2,
            "text": "I replaced unwrap with explicit error propagation."
        });
        g_conn
            .execute(
                "INSERT INTO cursorDiskKV VALUES ('bubbleId:comp-1:b-1', ?1)",
                rusqlite::params![b1.to_string().into_bytes()],
            )
            .unwrap();
        g_conn
            .execute(
                "INSERT INTO cursorDiskKV VALUES ('bubbleId:comp-1:b-2', ?1)",
                rusqlite::params![b2.to_string()],
            )
            .unwrap();
        let comp_legacy = serde_json::json!({
            "composerId": "comp-legacy",
            "name": "Legacy inline chat",
            "createdAt": 1796000004000i64,
            "conversation": [
                { "bubbleId": "leg-1", "type": 1, "text": "Exploring alternative query plans for this repository today.", "createdAt": 1796000004100i64 }
            ]
        });
        g_conn
            .execute(
                "INSERT INTO cursorDiskKV VALUES ('composerData:comp-legacy', ?1)",
                rusqlite::params![comp_legacy.to_string()],
            )
            .unwrap();

        // 2. Cursor Agent Transcripts JSONL (matching repo + sibling repo that must NOT match)
        let projects_dir = base.join("cursor_projects");
        let repo_slug = cursor_slug_for_path(&repo_str);
        let sibling_slug = cursor_slug_for_path(&sibling_root.to_string_lossy());
        let repo_tx_dir = projects_dir.join(&repo_slug).join("agent-transcripts/conv-1");
        let subagent_dir = projects_dir
            .join(&repo_slug)
            .join("agent-transcripts/subagents");
        let sibling_tx_dir = projects_dir
            .join(&sibling_slug)
            .join("agent-transcripts/conv-other");
        std::fs::create_dir_all(&repo_tx_dir).unwrap();
        std::fs::create_dir_all(&subagent_dir).unwrap();
        std::fs::create_dir_all(&sibling_tx_dir).unwrap();

        let tx_jsonl = format!(
            "{}\n{}\n{}\n",
            serde_json::json!({
                "role": "user",
                "message": {
                    "content": [{
                        "type": "text",
                        "text": "<timestamp>2026-11-29T10:00:00Z</timestamp>\n<user_query>\nAlways run SimDir tests before merging changes to src/store.rs.\n</user_query>"
                    }]
                }
            }),
            // Duplicate of b-1 from state.vscdb — must be deduplicated!
            serde_json::json!({
                "role": "user",
                "timestamp": 1796000006000i64,
                "message": {
                    "content": "Never use unwrap when decoding frames in src/wal.rs."
                }
            }),
            serde_json::json!({
                "role": "assistant",
                "message": { "content": [{ "type": "text", "text": "Will do." }] }
            }),
        );
        std::fs::write(repo_tx_dir.join("conv-1.jsonl"), tx_jsonl).unwrap();

        // Subagent transcript must be ignored.
        std::fs::write(
            subagent_dir.join("sub-1.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({
                    "role": "user",
                    "timestamp": 1796000006500i64,
                    "message": { "content": "Never leak subagent prompts into top-level session history." }
                })
            ),
        )
        .unwrap();

        // Sibling repo (`demo-repo-other`) must NOT match `demo-repo`.
        std::fs::write(
            sibling_tx_dir.join("conv-other.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({
                    "role": "user",
                    "timestamp": 1796000007000i64,
                    "message": { "content": "Never touch unrelated sibling repository files." }
                })
            ),
        )
        .unwrap();

        let paths = SessionPaths {
            cursor_user_dir: Some(user_dir),
            cursor_projects_dir: Some(projects_dir),
            ..SessionPaths::empty()
        };

        // Project discovery finds repo_root (from workspace.json and slug resolution).
        let discovered = discover_session_project_paths(&paths);
        assert!(
            discovered.iter().any(|p| p == &repo_root),
            "expected {repo_root:?} in discovered paths: {discovered:?}"
        );

        // Pass 1: should harvest 4 unique user messages:
        //   1. b-1 (steer, from globalStorage cursorDiskKV BLOB)
        //   2. leg-1 (archived message, from inline conversation)
        //   3. legacy aichat (steer, from workspaceStorage ItemTable)
        //   4. conv-1.jsonl (steer, from agent-transcripts; duplicate b-1 skipped, subagent skipped, sibling skipped)
        let results = harvest_all_sessions(&repo, &paths, &HashMap::new(), 50).unwrap();
        let events: Vec<_> = results.iter().flat_map(|r| r.events.iter()).collect();
        let watermarks: Vec<_> = results.iter().filter_map(|r| r.watermark.as_ref()).collect();

        assert_eq!(events.len(), 4, "unexpected events: {events:#?}");
        assert_eq!(watermarks.len(), 1);
        assert_eq!(watermarks[0].key, "cursor:owner/demo-repo");
        assert!(events.iter().all(|e| e.id.starts_with("cursor_")));
        assert!(events.iter().any(|e| e.body.contains("src/wal.rs") && e.source_kind == "session_steer"));
        assert!(events.iter().any(|e| e.body.contains("query plans") && e.source_kind == "session_message"));
        assert!(events.iter().any(|e| e.body.contains("src/server.rs") && e.source_kind == "session_steer"));
        assert!(events.iter().any(|e| e.body.contains("src/store.rs") && e.source_kind == "session_steer"));
        assert!(!events.iter().any(|e| e.body.contains("sibling")));
        assert!(!events.iter().any(|e| e.body.contains("subagent")));

        // Pass 2 with saved watermark -> 0 events, 0 watermark updates.
        let mut wm_map = HashMap::new();
        wm_map.insert(watermarks[0].key.clone(), watermarks[0].cursor.clone());
        let second = harvest_all_sessions(&repo, &paths, &wm_map, 50).unwrap();
        assert_eq!(second.iter().map(|r| r.events.len()).sum::<usize>(), 0);
        assert_eq!(second.iter().filter(|r| r.watermark.is_some()).count(), 0);

        // Pass 3: add a new bubble in `comp-legacy` (which had no lastUpdatedAt in allComposers!)
        let comp_legacy_updated = serde_json::json!({
            "composerId": "comp-legacy",
            "name": "Legacy inline chat",
            "createdAt": 1796000004000i64,
            "conversation": [
                { "bubbleId": "leg-1", "type": 1, "text": "Exploring alternative query plans for this repository today.", "createdAt": 1796000004100i64 },
                { "bubbleId": "leg-2", "type": 1, "text": "Prefer zero-copy parsing in src/codec.rs instead of cloning.", "createdAt": 1796000009000i64 }
            ]
        });
        g_conn
            .execute(
                "INSERT OR REPLACE INTO cursorDiskKV VALUES ('composerData:comp-legacy', ?1)",
                rusqlite::params![comp_legacy_updated.to_string()],
            )
            .unwrap();
        drop(g_conn);

        let third = harvest_all_sessions(&repo, &paths, &wm_map, 50).unwrap();
        let third_events: Vec<_> = third.iter().flat_map(|r| r.events.iter()).collect();
        assert_eq!(third_events.len(), 1, "unexpected pass 3 events: {third_events:#?}");
        assert!(third_events[0].body.contains("src/codec.rs"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
