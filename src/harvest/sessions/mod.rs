pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod opencode;
pub mod t3;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::harvest::{SourceHarvest, truncate_chars};
use crate::types::{RawEventInput, RepoMeta, authority, deterministic_id};

pub const SESSION_SOURCES: &[&str] =
    &["t3", "claude", "codex", "antigravity", "opencode", "cursor"];

/// Auto-detected (or explicitly configured) local session storage locations across supported
/// coding-agent harnesses. Every field is optional; missing paths are silently skipped.
#[derive(Debug, Clone, Default)]
pub struct SessionPaths {
    pub t3_db: Option<PathBuf>,
    pub claude_projects_dir: Option<PathBuf>,
    pub codex_sessions_dir: Option<PathBuf>,
    pub antigravity_brain_dirs: Vec<PathBuf>,
    pub opencode_db: Option<PathBuf>,
    pub cursor_user_dir: Option<PathBuf>,
    pub cursor_projects_dir: Option<PathBuf>,
}

impl SessionPaths {
    /// Auto-detects whichever local session stores exist on the current machine.
    pub fn detect() -> Self {
        Self {
            t3_db: t3::default_t3_state_db(),
            claude_projects_dir: claude::default_claude_projects_dir(),
            codex_sessions_dir: codex::default_codex_sessions_dir(),
            antigravity_brain_dirs: antigravity::default_antigravity_brain_dirs(),
            opencode_db: opencode::default_opencode_db(),
            cursor_user_dir: cursor::default_cursor_user_dir(),
            cursor_projects_dir: cursor::default_cursor_projects_dir(),
        }
    }

    pub fn empty() -> Self {
        Self::default()
    }
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepoPathMatch {
    None,
    Direct,
    Parent,
}

/// Compares a session's working directory against a repository root path.
pub(crate) fn match_cwd_to_repo(cwd: &str, repo_root: &str) -> RepoPathMatch {
    let cwd_norm = normalize_path_str(cwd);
    let repo_norm = normalize_path_str(repo_root);
    if cwd_norm.is_empty() || repo_norm.is_empty() {
        return RepoPathMatch::None;
    }
    if cwd_norm == repo_norm
        || cwd_norm
            .strip_prefix(&repo_norm)
            .is_some_and(|rest| rest.starts_with('/'))
    {
        return RepoPathMatch::Direct;
    }
    if repo_norm
        .strip_prefix(&cwd_norm)
        .is_some_and(|rest| rest.starts_with('/'))
    {
        return RepoPathMatch::Parent;
    }
    RepoPathMatch::None
}

pub(crate) fn normalize_path_str(path: &str) -> String {
    let unified = path.trim().replace('\\', "/");
    let trimmed = unified.trim_end_matches('/');
    if trimmed.is_empty() && unified.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Discovers candidate repository/workspace paths across all installed coding-agent harnesses.
pub fn discover_session_project_paths(paths: &SessionPaths) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(db) = &paths.t3_db
        && let Ok(found) = t3::discover_t3_project_paths(db)
    {
        out.extend(found);
    }
    if let Some(dir) = &paths.claude_projects_dir {
        out.extend(claude::discover_claude_project_paths(dir));
    }
    if let Some(dir) = &paths.codex_sessions_dir {
        out.extend(codex::discover_codex_project_paths(dir));
    }
    for brain_dir in &paths.antigravity_brain_dirs {
        out.extend(antigravity::discover_antigravity_project_paths(brain_dir));
    }
    if let Some(db) = &paths.opencode_db
        && let Ok(found) = opencode::discover_opencode_project_paths(db)
    {
        out.extend(found);
    }
    if paths.cursor_user_dir.is_some() || paths.cursor_projects_dir.is_some() {
        out.extend(cursor::discover_cursor_project_paths(
            paths.cursor_user_dir.as_deref(),
            paths.cursor_projects_dir.as_deref(),
        ));
    }
    out
}

/// Runs all auto-detected local coding-agent session harvesters for `repo`.
pub fn harvest_all_sessions(
    repo: &RepoMeta,
    paths: &SessionPaths,
    watermarks: &HashMap<String, String>,
    limit: usize,
) -> Result<Vec<SourceHarvest>, String> {
    let mut results = Vec::new();
    let has_t3 = paths.t3_db.is_some();

    if let Some(db) = &paths.t3_db {
        let wm = watermarks.get(&format!("t3:{}", repo.id)).map(String::as_str);
        results.push(t3::harvest_t3_sessions_from(db, repo, wm, limit)?);
    }
    if let Some(dir) = &paths.claude_projects_dir {
        let wm = watermarks
            .get(&format!("claude:{}", repo.id))
            .map(String::as_str);
        results.push(claude::harvest_claude_sessions_from(
            dir, repo, wm, limit, has_t3,
        )?);
    }
    if let Some(dir) = &paths.codex_sessions_dir {
        let wm = watermarks
            .get(&format!("codex:{}", repo.id))
            .map(String::as_str);
        results.push(codex::harvest_codex_sessions_from(
            dir, repo, wm, limit, has_t3,
        )?);
    }
    if !paths.antigravity_brain_dirs.is_empty() {
        let wm = watermarks
            .get(&format!("antigravity:{}", repo.id))
            .map(String::as_str);
        results.push(antigravity::harvest_antigravity_sessions_from(
            &paths.antigravity_brain_dirs,
            repo,
            wm,
            limit,
            has_t3,
        )?);
    }
    if let Some(db) = &paths.opencode_db {
        let wm = watermarks
            .get(&format!("opencode:{}", repo.id))
            .map(String::as_str);
        results.push(opencode::harvest_opencode_sessions_from(
            db, repo, wm, limit,
        )?);
    }
    if paths.cursor_user_dir.is_some() || paths.cursor_projects_dir.is_some() {
        let wm = watermarks
            .get(&format!("cursor:{}", repo.id))
            .map(String::as_str);
        results.push(cursor::harvest_cursor_sessions_from(
            paths.cursor_user_dir.as_deref(),
            paths.cursor_projects_dir.as_deref(),
            repo,
            wm,
            limit,
        )?);
    }

    Ok(results)
}

/// Shared builder converting a raw human prompt from any harness into a lossless L2 `RawEventInput`
/// (archived by default, promoted to `pending` when steer/decision heuristics fire).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_session_event(
    id_prefix: &str,
    repo: &RepoMeta,
    raw_text: &str,
    session_title: &str,
    branch: String,
    timestamp_key: &str,
    occurred_at: i64,
) -> Option<RawEventInput> {
    let cleaned = strip_harness_wrappers(raw_text);
    if cleaned.len() < 20 || is_automated_harness_message(&cleaned) {
        return None;
    }

    let (source_kind, signal_kind, initial_status) = match detect_steer_signal(&cleaned) {
        Some(sig) => ("session_steer", sig, Some("pending".to_string())),
        None => ("session_message", "message", Some("archived".to_string())),
    };

    let paths = extract_mentioned_paths(&cleaned, Path::new(&repo.root_path));
    let content_excerpt = truncate_chars(&cleaned, 2000);
    let title_prefix = if session_title.trim().is_empty() {
        format!("Session: {}", first_line(&cleaned))
    } else {
        format!(
            "Session ({}): {}",
            truncate_chars(session_title.trim(), 50),
            first_line(&cleaned)
        )
    };

    Some(RawEventInput {
        id: deterministic_id(id_prefix, &[&repo.id, timestamp_key, &content_excerpt]),
        repo_id: repo.id.clone(),
        source_kind: source_kind.to_string(),
        authority: authority::SESSION_STEER,
        signal_kind: signal_kind.to_string(),
        title: truncate_chars(&title_prefix, 180),
        body: content_excerpt,
        branch,
        durable_ref: String::new(),
        paths,
        occurred_at,
        initial_status,
    })
}

pub(crate) fn has_t3_wrapper(raw: &str) -> bool {
    raw.contains("<t3_code_instructions>")
}

pub(crate) fn repo_dir_name(repo: &RepoMeta) -> String {
    Path::new(&repo.root_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub(crate) fn mentions_repo(
    text: &str,
    thread_title: &str,
    worktree_path: &str,
    repo_dir: &str,
) -> bool {
    if repo_dir.is_empty() {
        return true;
    }
    let wt_lower = worktree_path.replace('\\', "/").to_ascii_lowercase();
    if wt_lower.ends_with(&format!("/{repo_dir}")) || wt_lower.contains(&format!("/{repo_dir}/")) {
        return true;
    }
    let hay = format!("{} {}", thread_title, text).to_ascii_lowercase();
    hay.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .any(|tok| tok == repo_dir)
}

/// Strips harness system wrappers (`<t3_code_instructions>`, `<ADDITIONAL_METADATA>`,
/// `<system-reminder>`, `<environment_context>`, etc.) so we only store the human's actual text.
pub fn strip_harness_wrappers(raw: &str) -> String {
    let mut s = raw.to_string();
    for tag in [
        "t3_code_instructions",
        "runtime_info",
        "workspace_folders",
        "ADDITIONAL_METADATA",
        "USER_SETTINGS_CHANGE",
        "environment_context",
        "system-reminder",
        "local-command-stdout",
        "local-command-caveat",
        "command-name",
        "command-message",
        "command-args",
        "collaboration_mode",
        "permissions instructions",
        "attached_files",
        "open_and_recently_viewed_files",
        "git_status",
        "system_info",
        "timestamp",
    ] {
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
    } else if let (Some(a), Some(b)) = (s.find("<USER_REQUEST>"), s.find("</USER_REQUEST>"))
        && b > a
    {
        s = s[(a + "<USER_REQUEST>".len())..b].to_string();
    } else if let Some(a) = s.find("<user_query>") {
        let after = &s[(a + "<user_query>".len())..];
        s = match after.find("</user_query>") {
            Some(b) => after[..b].to_string(),
            None => after.to_string(),
        };
    }
    s.trim().to_string()
}

/// Detects automated harness wakeup/status/system messages injected as user turns.
pub fn is_automated_harness_message(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower.contains("which t3 code is watching for you")
        || (lower.starts_with("update on pull request #")
            && lower.contains("this pr stays linked and watched"))
        || lower.starts_with("<system_message>")
        || lower.starts_with("<environment_context>")
        || lower.starts_with("<instructions>")
        || lower.starts_with("# agents.md instructions")
        || lower.starts_with("[request interrupted by user")
        || lower.starts_with("this session is being continued from a previous conversation")
        || lower.starts_with("caveat: the messages below were generated by the user while running local commands")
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
pub(crate) fn extract_mentioned_paths(text: &str, repo_root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let root_prefix = format!("{}/", normalize_path_str(&repo_root.to_string_lossy()));

    for token in text.split_whitespace() {
        let clean = token.trim_matches(|c: char| {
            matches!(
                c,
                '`' | '\'' | '"' | ',' | '.' | ':' | ';' | '(' | ')' | '[' | ']' | '<' | '>'
            )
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
    fn strips_harness_wrappers() {
        let input = "<t3_code_instructions>ignore me</t3_code_instructions>\n<user_request>Don't use unwrap in src/wal.rs</user_request>";
        assert_eq!(strip_harness_wrappers(input), "Don't use unwrap in src/wal.rs");

        let agy = "<USER_REQUEST>\nAlways run cargo test before tagging\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>";
        assert_eq!(
            strip_harness_wrappers(agy),
            "Always run cargo test before tagging"
        );

        let cursor = "<timestamp>2026-12-01T12:00:00Z</timestamp>\n<attached_files>foo</attached_files>\n<user_query>\nNever mutate shared state in src/wal.rs\n</user_query>";
        assert_eq!(
            strip_harness_wrappers(cursor),
            "Never mutate shared state in src/wal.rs"
        );
    }

    #[test]
    fn detects_steers_and_skips_automated_messages() {
        assert_eq!(
            detect_steer_signal("Don't use unsafe in rodedb; prefer safe Rust."),
            Some("correction")
        );
        assert_eq!(
            detect_steer_signal("#learn always run sim tests"),
            Some("decision")
        );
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

    #[test]
    fn matches_cwd_to_repo_correctly() {
        assert_eq!(
            match_cwd_to_repo("/home/dev/code/bebox", "/home/dev/code/bebox"),
            RepoPathMatch::Direct
        );
        assert_eq!(
            match_cwd_to_repo("/home/dev/code/bebox/crates/bebox-core", "/home/dev/code/bebox"),
            RepoPathMatch::Direct
        );
        assert_eq!(
            match_cwd_to_repo("/home/dev/code", "/home/dev/code/bebox"),
            RepoPathMatch::Parent
        );
        assert_eq!(
            match_cwd_to_repo("/home/dev/code/bebox-run", "/home/dev/code/bebox"),
            RepoPathMatch::None
        );
    }

    #[test]
    fn harvests_claude_codex_antigravity_and_opencode_sessions() {
        let base = std::env::temp_dir().join(format!(
            "sophie_sessions_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo_root = base.join("demo-repo");
        std::fs::create_dir_all(repo_root.join(".git")).unwrap();
        let repo_str = repo_root.to_string_lossy().to_string();
        let repo = RepoMeta {
            id: "owner/demo-repo".to_string(),
            root_path: repo_str.clone(),
            remote_url: "https://github.com/owner/demo-repo".to_string(),
        };

        // 1. Claude Code JSONL (including a tool_result entry that must be ignored)
        let claude_dir = base.join("claude_projects/-demo-repo");
        std::fs::create_dir_all(&claude_dir).unwrap();
        let claude_jsonl = format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "user",
                "cwd": repo_str,
                "gitBranch": "feat/wal",
                "timestamp": "2026-12-01T10:00:00Z",
                "isSidechain": false,
                "message": {
                    "role": "user",
                    "content": "Never use unwrap in src/wal.rs when decoding WAL frames."
                }
            }),
            serde_json::json!({
                "type": "user",
                "cwd": repo_str,
                "timestamp": "2026-12-01T10:01:00Z",
                "message": {
                    "role": "user",
                    "content": [{"type": "tool_result", "content": "ok"}]
                }
            }),
        );
        std::fs::write(claude_dir.join("sess-1.jsonl"), claude_jsonl).unwrap();

        // 2. Codex CLI JSONL (with environment_context boilerplate + duplicate event_msg/response_item)
        let codex_dir = base.join("codex_sessions/2026/12/01");
        std::fs::create_dir_all(&codex_dir).unwrap();
        let codex_msg = "Always verify compaction invariants in src/compact.rs before merging.";
        let codex_jsonl = format!(
            "{}\n{}\n{}\n{}\n",
            serde_json::json!({
                "timestamp": "2026-12-01T11:00:00Z",
                "type": "session_meta",
                "payload": { "cwd": repo_str, "git": { "branch": "main" } }
            }),
            serde_json::json!({
                "timestamp": "2026-12-01T11:00:01Z",
                "type": "response_item",
                "payload": {
                    "role": "user",
                    "content": [{"type": "input_text", "text": "<environment_context><cwd>/tmp</cwd></environment_context>"}]
                }
            }),
            serde_json::json!({
                "timestamp": "2026-12-01T11:00:05Z",
                "type": "event_msg",
                "payload": { "type": "user_message", "message": codex_msg }
            }),
            serde_json::json!({
                "timestamp": "2026-12-01T11:00:05Z",
                "type": "response_item",
                "payload": {
                    "role": "user",
                    "content": [{"type": "input_text", "text": codex_msg}]
                }
            }),
        );
        std::fs::write(codex_dir.join("rollout-1.jsonl"), codex_jsonl).unwrap();

        // 3. Antigravity brain transcript.jsonl
        let agy_brain = base.join("agy_brain");
        let agy_conv = agy_brain.join("conv-1");
        std::fs::create_dir_all(agy_conv.join(".system_generated/logs")).unwrap();
        std::fs::write(agy_conv.join("short_title.txt"), "Fix WAL recovery\n").unwrap();
        let agy_jsonl = serde_json::json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "created_at": "2026-12-01T12:00:00Z",
            "content": format!(
                "<USER_REQUEST>\nPrefer SimDir tests over real filesystem timers in src/store.rs.\n<workspace_folders>\n- demo-repo (Git repository): {repo_str}\n</workspace_folders>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>"
            )
        });
        std::fs::write(
            agy_conv.join(".system_generated/logs/transcript.jsonl"),
            format!("{agy_jsonl}\n"),
        )
        .unwrap();

        // 4. OpenCode SQLite (legacy schema + v2 schema)
        let oc_db = base.join("opencode.db");
        let conn = rusqlite::Connection::open(&oc_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT);
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT, title TEXT, directory TEXT);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY, title TEXT, directory TEXT);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, time_created INTEGER, data TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project VALUES ('proj_1', ?1)",
            rusqlite::params![repo_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session VALUES ('ses_1', 'proj_1', 'Refactor cache', ?1)",
            rusqlite::params![repo_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES ('msg_1', 'ses_1', 1796000001000, ?1)",
            rusqlite::params![serde_json::json!({"role": "user"}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part VALUES ('prt_1', 'msg_1', 'ses_1', 1796000001000, ?1)",
            rusqlite::params![serde_json::json!({
                "type": "text",
                "text": "Avoid cloning the entire page cache in src/cache.rs on read paths."
            }).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 VALUES ('ses_v2', 'V2 thread', ?1)",
            rusqlite::params![repo_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_message VALUES ('msg_v2', 'ses_v2', 'user', 1796000002000, ?1)",
            rusqlite::params![serde_json::json!({
                "text": "Exploring alternative benchmark setups for this repository today."
            }).to_string()],
        )
        .unwrap();
        drop(conn);

        let paths = SessionPaths {
            t3_db: None,
            claude_projects_dir: Some(base.join("claude_projects")),
            codex_sessions_dir: Some(base.join("codex_sessions")),
            antigravity_brain_dirs: vec![agy_brain],
            opencode_db: Some(oc_db),
            cursor_user_dir: None,
            cursor_projects_dir: None,
        };

        // Project discovery should find `repo_root` across all 4 adapters.
        let discovered = discover_session_project_paths(&paths);
        assert!(
            discovered.iter().any(|p| p == &repo_root),
            "expected {repo_root:?} in discovered paths: {discovered:?}"
        );

        let results = harvest_all_sessions(&repo, &paths, &HashMap::new(), 50)
            .expect("harvest_all_sessions succeeds");
        let all_events: Vec<_> = results.iter().flat_map(|r| r.events.iter()).collect();
        let all_watermarks: Vec<_> = results.iter().filter_map(|r| r.watermark.as_ref()).collect();

        // 1 Claude + 1 Codex (deduped) + 1 Antigravity + 2 OpenCode (1 legacy steer + 1 v2 archived) = 5
        assert_eq!(all_events.len(), 5, "unexpected events: {all_events:#?}");
        assert_eq!(all_watermarks.len(), 4);
        assert!(all_events.iter().any(|e| e.id.starts_with("claude_") && e.source_kind == "session_steer"));
        assert!(all_events.iter().any(|e| e.id.starts_with("codex_") && e.source_kind == "session_steer"));
        assert!(all_events.iter().any(|e| e.id.starts_with("agy_") && e.source_kind == "session_steer"));
        assert!(all_events.iter().any(|e| e.id.starts_with("opencode_") && e.source_kind == "session_steer"));
        assert!(all_events.iter().any(|e| e.id.starts_with("opencode_") && e.source_kind == "session_message"));

        // Second pass with saved watermarks must produce 0 events and 0 watermark updates.
        let wm_map: HashMap<String, String> = all_watermarks
            .into_iter()
            .map(|w| (w.key.clone(), w.cursor.clone()))
            .collect();
        let second = harvest_all_sessions(&repo, &paths, &wm_map, 50)
            .expect("second pass succeeds");
        let second_events: usize = second.iter().map(|r| r.events.len()).sum();
        let second_wms: usize = second.iter().filter(|r| r.watermark.is_some()).count();
        assert_eq!(second_events, 0);
        assert_eq!(second_wms, 0);

        let _ = std::fs::remove_dir_all(&base);
    }
}
