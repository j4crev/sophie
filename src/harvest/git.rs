use std::path::Path;
use std::process::Command;

use crate::harvest::{
    SourceHarvest, current_unix_ms, initial_harvest_cutoff_ms, truncate_chars,
};
use crate::types::{RawEventInput, RepoMeta, WatermarkSetRequest, authority, deterministic_id};

/// Harvests ALL git commits (feat, fix, chore, refactor, revert, etc.) since `watermark_sha`.
pub fn harvest_git(
    repo: &RepoMeta,
    watermark_sha: Option<&str>,
    limit: usize,
) -> Result<SourceHarvest, String> {
    let root = Path::new(&repo.root_path);

    // Check if repo has at least one commit.
    let head = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !head.status.success() {
        return Ok(SourceHarvest {
            note: Some("git: repository has no commits yet".to_string()),
            ..Default::default()
        });
    }
    let head_sha = String::from_utf8_lossy(&head.stdout).trim().to_string();

    if watermark_sha.is_some_and(|w| w == head_sha) {
        return Ok(SourceHarvest {
            note: Some(format!("git: up to date at {}", &head_sha[..head_sha.len().min(8)])),
            ..Default::default()
        });
    }

    let branch = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["branch", "--show-current"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    // If the watermark commit is an ancestor of HEAD, only walk `watermark..HEAD`.
    // Otherwise (initial harvest, rebase, force-push, or branch switch), walk `HEAD`
    // bounded to the last 14 days so git can never pull ancient history.
    let (range, apply_lookback_cap) = match watermark_sha {
        Some(wm) if is_ancestor(root, wm, "HEAD") => (format!("{wm}..HEAD"), false),
        _ => ("HEAD".to_string(), true),
    };

    // Custom record separator so multi-line commit bodies parse cleanly.
    let fmt = "%x1e%H%x1f%ct%x1f%s%x1f%b%x1f";
    let mut git_args = vec![
        "log".to_string(),
        range,
        format!("-n{}", limit.clamp(1, 500)),
        "--no-merges".to_string(),
        "--name-only".to_string(),
        format!("--format={fmt}"),
    ];
    if apply_lookback_cap {
        let cutoff_secs = initial_harvest_cutoff_ms(current_unix_ms()) / 1000;
        git_args.push(format!("--since={cutoff_secs}"));
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(&git_args)
        .output()
        .map_err(|e| format!("failed running git log: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git log failed: {}", stderr.trim()));
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let mut events = Vec::new();

    for rec in raw.split('\x1e') {
        let rec = rec.trim();
        if rec.is_empty() {
            continue;
        }
        let mut fields = rec.splitn(5, '\x1f');
        let sha = fields.next().unwrap_or("").trim();
        let ts_sec: i64 = fields.next().unwrap_or("0").trim().parse().unwrap_or(0);
        let subject = fields.next().unwrap_or("").trim();
        let body_raw = fields.next().unwrap_or("").trim();
        let files_raw = fields.next().unwrap_or("");

        if sha.is_empty() || subject.is_empty() {
            continue;
        }

        let paths: Vec<String> = files_raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(40)
            .map(ToString::to_string)
            .collect();

        let signal_kind = classify_commit_signal(subject);
        let short_sha = &sha[..sha.len().min(10)];
        let body = if body_raw.is_empty() {
            if paths.is_empty() {
                subject.to_string()
            } else {
                format!("{subject}\n\nFiles: {}", paths.join(", "))
            }
        } else {
            truncate_chars(&format!("{subject}\n\n{body_raw}"), 2400)
        };

        events.push(RawEventInput {
            id: deterministic_id("git", &[&repo.id, sha]),
            repo_id: repo.id.clone(),
            source_kind: "git_commit".to_string(),
            authority: authority::GIT_COMMIT,
            signal_kind: signal_kind.to_string(),
            title: truncate_chars(&format!("[{short_sha}] {subject}"), 180),
            body,
            branch: branch.clone(),
            durable_ref: sha.to_string(),
            paths,
            occurred_at: ts_sec * 1000,
            initial_status: if is_distill_worthy_commit(signal_kind) {
                None
            } else {
                Some("archived".to_string())
            },
        });
    }

    Ok(SourceHarvest {
        events,
        watermark: Some(WatermarkSetRequest {
            key: format!("git:{}", repo.id),
            cursor: head_sha,
        }),
        note: None,
    })
}

fn is_ancestor(root: &Path, ancestor: &str, descendant: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()
        .is_ok_and(|s| s.success())
}

pub fn classify_commit_signal(subject: &str) -> &'static str {
    let lower = subject.to_ascii_lowercase();
    if lower.starts_with("revert") || lower.contains("revert \"") {
        "revert"
    } else if lower.starts_with("fix") || lower.contains("bugfix") || lower.contains("hotfix") {
        "fix"
    } else if lower.starts_with("chore") || lower.starts_with("build") || lower.starts_with("ci") {
        "chore"
    } else if lower.starts_with("refactor") {
        "refactor"
    } else if lower.starts_with("perf") {
        "perf"
    } else if lower.starts_with("test") {
        "test"
    } else if lower.starts_with("docs") {
        "docs"
    } else if lower.starts_with("feat") {
        "feat"
    } else {
        "commit"
    }
}

/// Returns whether a harvested git commit should enter the `pending` queue for distillation.
/// High-signal failure/correction commits (`revert`, `fix`, `perf`, `refactor`) enter `pending`;
/// routine commits (`feat`, `chore`, `docs`, `test`, `commit`) archive directly into L2 so they
/// remain fully searchable via `sophie search` / `sophie sql` without bloating the pending queue.
pub fn is_distill_worthy_commit(signal_kind: &str) -> bool {
    matches!(signal_kind, "revert" | "fix" | "perf" | "refactor")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_commit_split_keeps_high_signal_pending_and_archives_routine() {
        for subject in [
            "fix(wal): handle truncated frame",
            "Revert \"enable experimental cache\"",
            "perf: avoid extra clone in hot loop",
            "refactor(parser): unify token scanner",
            "hotfix for release pipeline",
        ] {
            let kind = classify_commit_signal(subject);
            assert!(
                is_distill_worthy_commit(kind),
                "expected `{subject}` ({kind}) to enter pending"
            );
        }

        for subject in [
            "feat: add --offset flag",
            "chore: bump dependencies",
            "docs: update reference table",
            "test: add pagination coverage",
            "initial commit",
        ] {
            let kind = classify_commit_signal(subject);
            assert!(
                !is_distill_worthy_commit(kind),
                "expected `{subject}` ({kind}) to archive directly into L2"
            );
        }
    }

    #[test]
    fn non_ancestor_watermark_still_applies_14d_lookback_cap() {
        let dir = std::env::temp_dir().join(format!(
            "sophie_git_rebased_{}_{}",
            std::process::id(),
            current_unix_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let now_secs = current_unix_ms() / 1000;
        let old_date = format!("{} +0000", now_secs - 30 * 86_400);
        let recent_date = format!("{} +0000", now_secs - 2 * 86_400);

        let run_git = |args: &[&str], date: Option<&str>| {
            let mut cmd = Command::new("git");
            cmd.arg("-C").arg(&dir).args(args);
            if let Some(d) = date {
                cmd.env("GIT_AUTHOR_DATE", d).env("GIT_COMMITTER_DATE", d);
            }
            let out = cmd.output().expect("git command");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_git(&["init", "-b", "main"], None);
        run_git(&["config", "user.email", "test@example.com"], None);
        run_git(&["config", "user.name", "Test User"], None);

        std::fs::write(dir.join("old.rs"), "fn old() {}\n").unwrap();
        run_git(&["add", "old.rs"], None);
        run_git(&["commit", "-m", "fix: ancient commit"], Some(&old_date));

        std::fs::write(dir.join("recent.rs"), "fn recent() {}\n").unwrap();
        run_git(&["add", "recent.rs"], None);
        run_git(&["commit", "-m", "fix: recent commit"], Some(&recent_date));

        let repo = RepoMeta {
            id: "local/rebased".to_string(),
            root_path: dir.display().to_string(),
            remote_url: String::new(),
        };

        // Pass a non-existent/rebased watermark SHA so `is_ancestor` is false.
        let res = harvest_git(&repo, Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"), 50)
            .expect("harvest_git succeeds");
        assert_eq!(res.events.len(), 1);
        assert!(res.events[0].title.contains("recent commit"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
