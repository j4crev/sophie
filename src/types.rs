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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
}

fn default_true() -> bool {
    true
}

fn default_recall_limit() -> usize {
    15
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
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallResponse {
    pub lessons: Vec<LessonView>,
    pub total_matched: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PendingRequest {
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub source_kind: Option<String>,
    #[serde(default = "default_pending_limit")]
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConflictHint {
    pub pr_event_id: String,
    pub session_event_id: String,
    pub overlap: String,
    pub guidance: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingResponse {
    pub events: Vec<RawEventView>,
    pub conflict_hints: Vec<ConflictHint>,
    pub precedence_rule: String,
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
}
