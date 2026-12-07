use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Truth precedence hierarchy (lower number = higher authority).
/// PR descriptions & review comments trump conflicting earlier session brainstorms.
pub mod authority {
    pub const MANUAL: i64 = 0;
    pub const PR: i64 = 1;
    pub const GIT_COMMIT: i64 = 2;
    pub const SESSION_STEER: i64 = 3;

    pub fn label(level: i64) -> &'static str {
        match level {
            0 => "manual",
            1 => "pr",
            2 => "git_commit",
            3 => "session",
            _ => "unknown",
        }
    }
}

pub fn deterministic_id(prefix: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            hasher.update(b"\x1f");
        }
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(prefix.len() + 1 + 16);
    hex.push_str(prefix);
    hex.push('_');
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn build_search_text(title: &str, body: &str, paths: &[String]) -> String {
    let mut out = String::with_capacity(title.len() + body.len() + 64);
    out.push_str(title);
    if !body.is_empty() {
        out.push('\n');
        out.push_str(body);
    }
    if !paths.is_empty() {
        out.push('\n');
        for (i, p) in paths.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(p);
        }
    }
    out
}

/// Sanitize a free-form user query into clean alphanumeric tokens for `rodedb` BM25 `MATCH`.
pub fn sanitize_fts_query(raw: &str) -> String {
    raw.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|tok| tok.len() >= 2)
        .take(16)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Lightweight glob/prefix path matcher supporting `*`, `**`, `?`, and directory prefix matching.
pub fn path_matches_pattern(pattern: &str, candidate: &str) -> bool {
    let pat = pattern.trim().trim_start_matches("./");
    let cand = candidate.trim().trim_start_matches("./");
    if pat.is_empty() || cand.is_empty() {
        return false;
    }
    if pat == "*" || pat == "**" || pat == cand {
        return true;
    }
    // Directory prefix convenience: `src/wal` matches `src/wal/mod.rs`
    if !pat.contains('*') && !pat.contains('?') {
        let dir_prefix = pat.trim_end_matches('/');
        if cand == dir_prefix
            || cand
                .strip_prefix(dir_prefix)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            return true;
        }
        return false;
    }
    glob_match_bytes(pat.as_bytes(), cand.as_bytes())
}

fn glob_match_bytes(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star_p: Option<usize> = None;
    let mut star_t: usize = 0;

    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            // Collapse consecutive `*` (including `**`) into wildcard match.
            while p < pat.len() && pat[p] == b'*' {
                p += 1;
            }
            star_p = Some(p);
            star_t = t;
        } else if let Some(sp) = star_p {
            star_t += 1;
            t = star_t;
            p = sp;
        } else {
            return false;
        }
    }

    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// Returns how strongly a lesson's `lesson_paths` match the caller's `target_paths`.
pub fn path_match_score(lesson_paths: &[String], target_paths: &[String]) -> f64 {
    if lesson_paths.is_empty() || target_paths.is_empty() {
        return 0.0;
    }
    let mut best = 0.0_f64;
    for lp in lesson_paths {
        for tp in target_paths {
            let lp_clean = lp.trim().trim_start_matches("./");
            let tp_clean = tp.trim().trim_start_matches("./");
            if lp_clean == tp_clean {
                best = best.max(10.0);
            } else if path_matches_pattern(lp_clean, tp_clean)
                || path_matches_pattern(tp_clean, lp_clean)
            {
                best = best.max(6.0);
            } else {
                // Same parent directory bonus
                if let (Some(ld), Some(td)) = (lp_clean.rsplit_once('/'), tp_clean.rsplit_once('/'))
                    && ld.0 == td.0
                    && !ld.0.is_empty()
                {
                    best = best.max(2.5);
                }
            }
        }
    }
    best
}

/// Validates that a user/agent-supplied SQL string is a single strictly read-only
/// statement (`SELECT`, `WITH`, or `EXPLAIN`) containing no mutating/DDL keywords
/// or chained statements outside string literals and comments.
pub fn validate_readonly_sql(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("SQL query must not be empty".to_string());
    }

    // Tokenize outside single-quoted literals and `--` / `/* ... */` comments.
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut tokens: Vec<String> = Vec::new();
    let mut saw_semicolon = false;

    while i < bytes.len() {
        let b = bytes[i];
        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `-- ...`
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unterminated block comment in SQL query".to_string());
            }
            continue;
        }
        // Reject any token appearing after a semicolon (multi-statement injection).
        if saw_semicolon {
            return Err("multiple SQL statements are not allowed".to_string());
        }
        if b == b';' {
            saw_semicolon = true;
            i += 1;
            continue;
        }
        // Single-quoted string literal (skip contents, handling `''` escapes)
        if b == b'\'' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return Err("unterminated string literal in SQL query".to_string());
            }
            continue;
        }
        // Double-quoted identifier (skip contents, handling `""` escapes)
        if b == b'"' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return Err("unterminated identifier in SQL query".to_string());
            }
            continue;
        }
        // Identifier / keyword
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(trimmed[start..i].to_ascii_uppercase());
            continue;
        }
        i += 1;
    }

    let Some(first) = tokens.first() else {
        return Err("SQL query contains no statement".to_string());
    };
    if !matches!(first.as_str(), "SELECT" | "WITH" | "EXPLAIN") {
        return Err(format!(
            "only read-only SELECT, WITH, or EXPLAIN queries are permitted (got `{first}`)"
        ));
    }

    const FORBIDDEN: &[&str] = &[
        "INSERT", "UPDATE", "DELETE", "DROP", "ALTER", "CREATE", "TRUNCATE", "REPLACE", "ATTACH",
        "DETACH", "PRAGMA", "VACUUM", "REINDEX", "BEGIN", "COMMIT", "ROLLBACK",
    ];
    for tok in &tokens {
        if FORBIDDEN.contains(&tok.as_str()) {
            return Err(format!(
                "write/DDL keyword `{tok}` is forbidden in read-only sophie_sql"
            ));
        }
    }

    Ok(trimmed.trim_end_matches(';').trim().to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoMeta {
    pub id: String,
    #[serde(default)]
    pub root_path: String,
    #[serde(default)]
    pub remote_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawEventInput {
    pub id: String,
    pub repo_id: String,
    pub source_kind: String,
    pub authority: i64,
    pub signal_kind: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub durable_ref: String,
    #[serde(default)]
    pub paths: Vec<String>,
    pub occurred_at: i64,
    /// Optional initial status (`pending` default, or `archived` for lossless L2 session messages).
    #[serde(default)]
    pub initial_status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawEventView {
    pub id: String,
    pub repo_id: String,
    pub source_kind: String,
    pub authority: i64,
    pub authority_label: String,
    pub signal_kind: String,
    pub title: String,
    pub body: String,
    pub branch: String,
    pub durable_ref: String,
    pub paths: Vec<String>,
    pub status: String,
    pub occurred_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestBatchRequest {
    #[serde(default)]
    pub repo: Option<RepoMeta>,
    #[serde(default)]
    pub events: Vec<RawEventInput>,
    #[serde(default)]
    pub watermarks: Vec<WatermarkSetRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestBatchResponse {
    pub inserted: usize,
    pub updated: usize,
    pub total_received: usize,
    pub watermarks_saved: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatermarkGetRequest {
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatermarkSetRequest {
    pub key: String,
    pub cursor: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatermarkResponse {
    pub key: String,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallRequest {
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default = "default_true")]
    pub include_global: bool,
    #[serde(default = "default_true")]
    pub include_codified: bool,
    #[serde(default = "default_recall_limit")]
    pub limit: usize,
    #[serde(default = "default_scent_limit")]
    pub scent_limit: usize,
    #[serde(default = "default_true")]
    pub record_metrics: bool,
}

impl Default for RecallRequest {
    fn default() -> Self {
        Self {
            repo: None,
            query: None,
            paths: Vec::new(),
            include_global: true,
            include_codified: true,
            limit: default_recall_limit(),
            scent_limit: default_scent_limit(),
            record_metrics: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_recall_limit() -> usize {
    15
}

fn default_scent_limit() -> usize {
    5
}

fn default_search_limit() -> usize {
    20
}

fn default_sql_max_rows() -> usize {
    100
}

fn default_pending_limit() -> usize {
    40
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LessonView {
    pub id: String,
    pub scope: String,
    pub repo_id: String,
    pub kind: String,
    pub authority: i64,
    pub authority_label: String,
    pub title: String,
    pub body: String,
    pub paths: Vec<String>,
    pub durable_ref: String,
    pub status: String,
    pub superseded_by: String,
    pub codified_kind: String,
    pub codified_path: String,
    pub codified_commit: String,
    pub helpful_count: i64,
    pub harmful_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub recall_count: i64,
    #[serde(default)]
    pub last_recalled_at: i64,
    #[serde(default)]
    pub score: f64,
}

/// Compact L1 high-scent pointer into the L2 lossless `raw_events` log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventScent {
    pub id: String,
    pub repo_id: String,
    pub source_kind: String,
    pub authority: i64,
    pub authority_label: String,
    pub title: String,
    pub snippet: String,
    pub paths: Vec<String>,
    pub durable_ref: String,
    pub status: String,
    pub occurred_at: i64,
    #[serde(default)]
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingHint {
    pub repo_pending: usize,
    pub pr_pending: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matching_pending_ids: Vec<String>,
    pub nudge: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallResponse {
    pub lessons: Vec<LessonView>,
    pub total_matched: usize,
    #[serde(default)]
    pub related_events: Vec<EventScent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_hint: Option<PendingHint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchRequest {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub source_kind: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub include_dismissed: bool,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    /// Record telemetry in `tool_events` (set false during `sophie eval` benchmarks).
    #[serde(default = "default_true")]
    pub record_metrics: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub events: Vec<RawEventView>,
    pub total_matched: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlQueryRequest {
    pub sql: String,
    #[serde(default = "default_sql_max_rows")]
    pub max_rows: usize,
    #[serde(default = "default_true")]
    pub record_metrics: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlQueryResponse {
    pub rows: Vec<serde_json::Value>,
    pub row_count: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PendingRequest {
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub source_kind: Option<String>,
    #[serde(default = "default_pending_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictHint {
    pub pr_event_id: String,
    pub session_event_id: String,
    pub overlap: String,
    pub guidance: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingCluster {
    pub key: String,
    pub repo_id: String,
    pub label: String,
    pub branch: String,
    pub paths: Vec<String>,
    pub highest_authority: i64,
    pub event_ids: Vec<String>,
    pub conflict_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingResponse {
    pub events: Vec<RawEventView>,
    #[serde(default)]
    pub total_pending: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clusters: Vec<PendingCluster>,
    pub conflict_hints: Vec<ConflictHint>,
    pub precedence_rule: String,
}

pub const DEFAULT_SESSION_PENDING_TTL_DAYS: u64 = 14;
pub const DEFAULT_COMMIT_PENDING_TTL_DAYS: u64 = 30;
pub const DEFAULT_PR_PENDING_TTL_DAYS: u64 = 0;

fn default_session_ttl_days() -> u64 {
    DEFAULT_SESSION_PENDING_TTL_DAYS
}

fn default_commit_ttl_days() -> u64 {
    DEFAULT_COMMIT_PENDING_TTL_DAYS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecayPendingRequest {
    #[serde(default)]
    pub repo: Option<String>,
    /// Auto-archive Authority-3 `session_steer` pending events older than this many days (`0` disables).
    #[serde(default = "default_session_ttl_days")]
    pub session_ttl_days: u64,
    /// Auto-archive Authority-2 `git_commit` pending events (excluding `revert`) older than this many days (`0` disables).
    #[serde(default = "default_commit_ttl_days")]
    pub commit_ttl_days: u64,
    /// Auto-archive Authority-1 PR events older than this many days (`0` disables; default never decays PRs).
    #[serde(default)]
    pub pr_ttl_days: u64,
    #[serde(default)]
    pub dry_run: bool,
}

impl Default for DecayPendingRequest {
    fn default() -> Self {
        Self {
            repo: None,
            session_ttl_days: DEFAULT_SESSION_PENDING_TTL_DAYS,
            commit_ttl_days: DEFAULT_COMMIT_PENDING_TTL_DAYS,
            pr_ttl_days: DEFAULT_PR_PENDING_TTL_DAYS,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecayPendingResponse {
    pub archived_total: usize,
    pub archived_session: usize,
    pub archived_commit: usize,
    pub archived_pr: usize,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearnRequest {
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default = "default_scope")]
    pub scope: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub authority: i64,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub durable_ref: String,
    #[serde(default)]
    pub consume_event_ids: Vec<String>,
    #[serde(default)]
    pub supersedes: Vec<String>,
}

fn default_scope() -> String {
    "repo".to_string()
}

fn default_kind() -> String {
    "rule".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearnResponse {
    pub lesson: LessonView,
    pub consumed_events: usize,
    pub superseded_lessons: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodifyRequest {
    pub lesson_id: String,
    pub kind: String,
    pub path: String,
    #[serde(default)]
    pub commit: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodifyResponse {
    pub lesson: LessonView,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupersedeRequest {
    pub old_lesson_id: String,
    pub new_lesson_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupersedeResponse {
    pub old_lesson_id: String,
    pub new_lesson_id: String,
    pub updated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackRequest {
    #[serde(default)]
    pub lesson_id: Option<String>,
    #[serde(default)]
    pub event_ids: Vec<String>,
    pub vote: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedbackResponse {
    pub lesson_updated: bool,
    pub events_dismissed: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatusRequest {
    #[serde(default)]
    pub repo: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
    pub repo_filter: Option<String>,
    pub repos_tracked: i64,
    pub raw_events_total: i64,
    pub raw_events_pending: i64,
    pub lessons_active: i64,
    pub lessons_codified: i64,
    pub lessons_dead_ends: i64,
    pub lessons_superseded: i64,
    pub codification_ratio: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterRepoResponse {
    pub repo: RepoMeta,
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchDirEntry {
    pub path: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchListResponse {
    pub dirs: Vec<WatchDirEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchMutateRequest {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchMutateResponse {
    pub path: String,
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsRequest {
    #[serde(default)]
    pub repo: Option<String>,
    /// Lookback window in days for telemetry and steer trends (0 = all time).
    #[serde(default)]
    pub days: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCountEntry {
    pub tool: String,
    pub calls: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissedRecallEntry {
    pub repo_id: String,
    pub query: String,
    pub paths: Vec<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeeklySteerBucket {
    pub week_start: String,
    pub session_steers: i64,
    pub session_messages: i64,
    pub steer_ratio: f64,
    pub pr_reviews: i64,
    pub git_commits: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepeatMistakeEntry {
    pub lesson_id: String,
    pub lesson_title: String,
    pub lesson_status: String,
    pub event_id: String,
    pub event_repo: String,
    pub event_source: String,
    pub event_title: String,
    pub overlapping_paths: Vec<String>,
    pub event_occurred_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsResponse {
    pub repo_filter: Option<String>,
    pub days_filter: u64,
    pub tool_calls_total: i64,
    pub tool_counts: Vec<ToolCountEntry>,
    pub recall_calls: i64,
    pub recall_l0_hit_rate: f64,
    pub recall_any_hit_rate: f64,
    pub recall_p50_ms: f64,
    pub recall_p95_ms: f64,
    pub recall_avg_bytes: i64,
    pub recall_avg_est_tokens: i64,
    pub recent_zero_hit_recalls: Vec<MissedRecallEntry>,
    pub lessons_total: i64,
    pub lessons_active: i64,
    pub lessons_codified: i64,
    pub lessons_recalled_once_plus: i64,
    pub lesson_utilization_ratio: f64,
    pub codification_ratio: f64,
    pub total_lesson_recalls: i64,
    pub total_helpful_votes: i64,
    pub total_harmful_votes: i64,
    pub weekly_steer_trend: Vec<WeeklySteerBucket>,
    pub repeat_mistakes: Vec<RepeatMistakeEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_and_prefix_matching() {
        assert!(path_matches_pattern("src/wal*.rs", "src/wal_recovery.rs"));
        assert!(path_matches_pattern("src/**", "src/storage/page.rs"));
        assert!(path_matches_pattern("src/wal", "src/wal/mod.rs"));
        assert!(!path_matches_pattern("src/wal", "src/wallet/mod.rs"));
        assert!(!path_matches_pattern("tests/*.rs", "src/lib.rs"));
    }

    #[test]
    fn fts_sanitization_strips_punctuation() {
        assert_eq!(
            sanitize_fts_query("wal.rs: fsync/group-commit! a"),
            "wal rs fsync group-commit"
        );
    }

    #[test]
    fn readonly_sql_validator_allows_select_and_blocks_writes() {
        assert!(validate_readonly_sql("SELECT id, title FROM raw_events LIMIT 5;").is_ok());
        assert!(
            validate_readonly_sql(
                "-- comment\nWITH recent AS (SELECT id FROM raw_events WHERE body LIKE '%DROP TABLE%') SELECT * FROM recent"
            )
            .is_ok()
        );
        assert!(validate_readonly_sql("EXPLAIN SELECT * FROM lessons").is_ok());

        assert!(validate_readonly_sql("DELETE FROM raw_events").is_err());
        assert!(validate_readonly_sql("SELECT 1; DROP TABLE lessons").is_err());
        assert!(validate_readonly_sql("UPDATE lessons SET status = 'dismissed'").is_err());
        assert!(validate_readonly_sql("INSERT INTO repos VALUES ('a','b','c',0)").is_err());
        assert!(validate_readonly_sql("WITH x AS (SELECT 1) DELETE FROM lessons").is_err());
    }
}
