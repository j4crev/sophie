pub mod git;
pub mod github;
pub mod t3;

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::types::{RawEventInput, RepoMeta, WatermarkSetRequest};

#[derive(Debug, Clone)]
pub struct HarvestOptions {
    pub repo_path: PathBuf,
    pub include_git: bool,
    pub include_pr: bool,
    pub include_t3: bool,
    pub limit: usize,
    pub full: bool,
}

#[derive(Debug, Default)]
pub struct SourceHarvest {
    pub events: Vec<RawEventInput>,
    pub watermark: Option<WatermarkSetRequest>,
    pub note: Option<String>,
}

/// Resolves canonical `RepoMeta` for `path` (git toplevel + normalized `owner/repo` slug if remote exists).
pub fn resolve_repo_meta(path: &Path) -> Result<RepoMeta, String> {
    let abs = std::fs::canonicalize(path)
        .map_err(|e| format!("cannot resolve path `{}`: {e}", path.display()))?;

    let toplevel = Command::new("git")
        .arg("-C")
        .arg(&abs)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let root_path = toplevel.unwrap_or_else(|| abs.to_string_lossy().into_owned());

    let remote_url = Command::new("git")
        .arg("-C")
        .arg(&root_path)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let id = parse_repo_slug(&remote_url).unwrap_or_else(|| {
        let dirname = Path::new(&root_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repo");
        format!("local/{dirname}")
    });

    Ok(RepoMeta {
        id,
        root_path,
        remote_url,
    })
}

/// Parses `owner/repo` from SSH or HTTPS git remote URLs.
pub fn parse_repo_slug(remote: &str) -> Option<String> {
    let trimmed = remote.trim().trim_end_matches('/').trim_end_matches(".git");
    if trimmed.is_empty() {
        return None;
    }
    // SSH: git@github.com:owner/repo
    if let Some((_, rest)) = trimmed.split_once(':')
        && !trimmed.starts_with("http://")
        && !trimmed.starts_with("https://")
        && !trimmed.starts_with("ssh://")
    {
        let slug = rest.trim_start_matches('/');
        if slug.split('/').count() == 2 {
            return Some(slug.to_string());
        }
    }
    // HTTPS/SSH URL: https://github.com/owner/repo
    if let Some((_, after_scheme)) = trimmed.split_once("://") {
        let parts: Vec<&str> = after_scheme.split('/').collect();
        if parts.len() >= 3 {
            let owner = parts[parts.len() - 2];
            let repo = parts[parts.len() - 1];
            if !owner.is_empty() && !repo.is_empty() {
                return Some(format!("{owner}/{repo}"));
            }
        }
    }
    None
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let taken: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_remotes() {
        assert_eq!(
            parse_repo_slug("git@github.com:j4crev/rodedb.git").as_deref(),
            Some("j4crev/rodedb")
        );
        assert_eq!(
            parse_repo_slug("https://github.com/j4crev/bebox.git").as_deref(),
            Some("j4crev/bebox")
        );
        assert_eq!(
            parse_repo_slug("https://github.com/j4crev/dimedb/").as_deref(),
            Some("j4crev/dimedb")
        );
        assert_eq!(parse_repo_slug(""), None);
    }
}
