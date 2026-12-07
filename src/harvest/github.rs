use std::path::Path;
use std::process::Command;

use serde::Deserialize;

use crate::harvest::{
    SourceHarvest, current_unix_ms, initial_harvest_cutoff_ms, truncate_chars,
};
use crate::types::{RawEventInput, RepoMeta, WatermarkSetRequest, authority, deterministic_id};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    number: u64,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    head_ref_name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    author: Option<GhAuthor>,
    #[serde(default)]
    files: Vec<GhPrFile>,
    #[serde(default)]
    reviews: Vec<GhReview>,
    #[serde(default)]
    comments: Vec<GhComment>,
}

#[derive(Debug, Deserialize)]
struct GhPrFile {
    path: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhReview {
    #[serde(default)]
    body: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    submitted_at: String,
    #[serde(default)]
    author: Option<GhAuthor>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhComment {
    #[serde(default)]
    body: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    author: Option<GhAuthor>,
}

#[derive(Debug, Deserialize)]
struct GhAuthor {
    #[serde(default)]
    login: String,
}

#[derive(Debug, Deserialize)]
struct GhInlineComment {
    id: u64,
    #[serde(default)]
    body: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    user: Option<GhAuthor>,
}

/// Harvests GitHub PR descriptions and human review comments via `gh` CLI (Authority 1).
pub fn harvest_github_prs(
    repo: &RepoMeta,
    watermark_iso: Option<&str>,
    limit: usize,
) -> Result<SourceHarvest, String> {
    if !repo.remote_url.contains("github.com") && repo.id.starts_with("local/") {
        return Ok(SourceHarvest {
            note: Some("github: no GitHub remote detected, skipping PR harvest".to_string()),
            ..Default::default()
        });
    }

    let gh_check = Command::new("gh").arg("--version").output();
    if gh_check.is_err() {
        return Ok(SourceHarvest {
            note: Some("github: `gh` CLI not installed, skipping PR harvest".to_string()),
            ..Default::default()
        });
    }

    let root = Path::new(&repo.root_path);
    let output = Command::new("gh")
        .current_dir(root)
        .args([
            "pr",
            "list",
            "--state",
            "all",
            "--limit",
            &limit.clamp(1, 100).to_string(),
            "--json",
            "number,title,body,url,headRefName,state,updatedAt,author,files,reviews,comments",
        ])
        .output()
        .map_err(|e| format!("failed executing `gh pr list`: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Ok(SourceHarvest {
            note: Some(format!("github: skipped ({})", truncate_chars(stderr.trim(), 120))),
            ..Default::default()
        });
    }

    let prs: Vec<GhPr> = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("failed parsing `gh pr list` JSON: {e}"))?;

    let mut events = Vec::new();
    let mut newest_iso = watermark_iso.unwrap_or("").to_string();
    let now_ms = current_unix_ms();
    let initial_cutoff_ms = watermark_iso.is_none().then(|| initial_harvest_cutoff_ms(now_ms));

    for pr in prs {
        if let Some(wm) = watermark_iso
            && !wm.is_empty()
            && !pr.updated_at.is_empty()
            && pr.updated_at.as_str() <= wm
        {
            continue;
        }
        if pr.updated_at > newest_iso {
            newest_iso = pr.updated_at.clone();
        }

        let pr_ts = parse_iso_ms(&pr.updated_at);
        // On an initial (no-watermark) harvest, skip PRs older than 14 days BEFORE making
        // per-PR `gh api .../comments` calls.
        if let Some(cutoff) = initial_cutoff_ms
            && pr_ts > 0
            && pr_ts < cutoff
        {
            continue;
        }

        let pr_author = pr.author.as_ref().map(|a| a.login.as_str()).unwrap_or("");
        if is_bot_login(pr_author) || pr.head_ref_name.starts_with("dependabot/") {
            continue;
        }

        let paths: Vec<String> = pr.files.iter().take(40).map(|f| f.path.clone()).collect();

        // 1. PR description (final "we did this" decision — Authority 1).
        let desc = pr.body.trim();
        if !desc.is_empty() || pr.state.eq_ignore_ascii_case("MERGED") {
            let body = if desc.is_empty() {
                format!("PR #{} ({}): {}", pr.number, pr.state, pr.title)
            } else {
                truncate_chars(desc, 3000)
            };
            events.push(RawEventInput {
                id: deterministic_id("pr", &[&repo.id, &pr.number.to_string(), "desc"]),
                repo_id: repo.id.clone(),
                source_kind: "pr_description".to_string(),
                authority: authority::PR,
                signal_kind: "decision".to_string(),
                title: truncate_chars(&format!("PR #{} [{}]: {}", pr.number, pr.state, pr.title), 180),
                body,
                branch: pr.head_ref_name.clone(),
                durable_ref: pr.url.clone(),
                paths: paths.clone(),
                occurred_at: pr_ts,
                initial_status: None,
            });
        }

        // 2. Top-level PR reviews.
        for (idx, rev) in pr.reviews.iter().enumerate() {
            let author = rev.author.as_ref().map(|a| a.login.as_str()).unwrap_or("");
            if is_bot_login(author) {
                continue;
            }
            let body = rev.body.trim();
            if body.len() < 12 || is_trivial_comment(body) {
                continue;
            }
            events.push(RawEventInput {
                id: deterministic_id(
                    "prrev",
                    &[&repo.id, &pr.number.to_string(), &idx.to_string(), body],
                ),
                repo_id: repo.id.clone(),
                source_kind: "pr_review".to_string(),
                authority: authority::PR,
                signal_kind: "correction".to_string(),
                title: truncate_chars(
                    &format!("PR #{} review ({}, {}): {}", pr.number, author, rev.state, pr.title),
                    180,
                ),
                body: truncate_chars(body, 2400),
                branch: pr.head_ref_name.clone(),
                durable_ref: pr.url.clone(),
                paths: paths.clone(),
                occurred_at: parse_iso_ms(&rev.submitted_at).max(pr_ts),
                initial_status: None,
            });
        }

        // 3. Issue-style PR comments from humans.
        for (idx, cm) in pr.comments.iter().enumerate() {
            let author = cm.author.as_ref().map(|a| a.login.as_str()).unwrap_or("");
            if is_bot_login(author) {
                continue;
            }
            let body = cm.body.trim();
            if body.len() < 12 || is_trivial_comment(body) {
                continue;
            }
            let href = if cm.url.is_empty() {
                pr.url.clone()
            } else {
                cm.url.clone()
            };
            events.push(RawEventInput {
                id: deterministic_id(
                    "prcm",
                    &[&repo.id, &pr.number.to_string(), &idx.to_string(), body],
                ),
                repo_id: repo.id.clone(),
                source_kind: "pr_review".to_string(),
                authority: authority::PR,
                signal_kind: "correction".to_string(),
                title: truncate_chars(&format!("PR #{} comment ({author}): {}", pr.number, pr.title), 180),
                body: truncate_chars(body, 2400),
                branch: pr.head_ref_name.clone(),
                durable_ref: href,
                paths: paths.clone(),
                occurred_at: parse_iso_ms(&cm.created_at).max(pr_ts),
                initial_status: None,
            });
        }

        // 4. Inline code review comments (file-scoped, highest-precision human feedback!).
        if !repo.id.starts_with("local/")
            && let Ok(inline_out) = Command::new("gh")
                .current_dir(root)
                .args([
                    "api",
                    &format!("repos/{}/pulls/{}/comments", repo.id, pr.number),
                ])
                .output()
            && inline_out.status.success()
            && let Ok(inline_comments) =
                serde_json::from_slice::<Vec<GhInlineComment>>(&inline_out.stdout)
        {
            for ic in inline_comments {
                let author = ic.user.as_ref().map(|a| a.login.as_str()).unwrap_or("");
                if is_bot_login(author) {
                    continue;
                }
                let body = ic.body.trim();
                if body.len() < 10 || is_trivial_comment(body) {
                    continue;
                }
                let ic_paths = if ic.path.is_empty() {
                    paths.clone()
                } else {
                    vec![ic.path.clone()]
                };
                events.push(RawEventInput {
                    id: deterministic_id(
                        "pric",
                        &[&repo.id, &pr.number.to_string(), &ic.id.to_string()],
                    ),
                    repo_id: repo.id.clone(),
                    source_kind: "pr_review".to_string(),
                    authority: authority::PR,
                    signal_kind: "correction".to_string(),
                    title: truncate_chars(
                        &format!("PR #{} inline review ({author}) on {}", pr.number, ic.path),
                        180,
                    ),
                    body: truncate_chars(body, 2400),
                    branch: pr.head_ref_name.clone(),
                    durable_ref: if ic.html_url.is_empty() {
                        pr.url.clone()
                    } else {
                        ic.html_url
                    },
                    paths: ic_paths,
                    occurred_at: parse_iso_ms(&ic.created_at).max(pr_ts),
                    initial_status: None,
                });
            }
        }
    }

    // On an initial (no-watermark) harvest where the repo has no PRs yet, still seed the
    // watermark to now so future PRs are harvested incrementally into `pending`.
    if watermark_iso.is_none() && newest_iso.is_empty() {
        newest_iso = format_unix_iso_utc((now_ms / 1000).max(0));
    }

    let watermark = if !newest_iso.is_empty() && watermark_iso != Some(newest_iso.as_str()) {
        Some(WatermarkSetRequest {
            key: format!("gh_pr:{}", repo.id),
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

fn format_unix_iso_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    // Howard Hinnant's civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn is_bot_login(login: &str) -> bool {
    let l = login.to_ascii_lowercase();
    l.ends_with("[bot]")
        || l == "dependabot"
        || l == "renovate"
        || l == "github-actions"
        || l == "codecov"
}

fn is_trivial_comment(body: &str) -> bool {
    let lower = body.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "lgtm" | "lgtm!" | "+1" | "looks good" | "looks good!" | "approved" | "ship it" | "nice"
    )
}

/// Minimal RFC-3339 / ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`) parser returning Unix epoch milliseconds.
pub fn parse_iso_ms(s: &str) -> i64 {
    let s = s.trim();
    if s.len() < 19 {
        return 0;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') || b[13] != b':' || b[16] != b':' {
        return 0;
    }
    let year: i64 = s[0..4].parse().unwrap_or(1970);
    let month: i64 = s[5..7].parse().unwrap_or(1);
    let day: i64 = s[8..10].parse().unwrap_or(1);
    let hour: i64 = s[11..13].parse().unwrap_or(0);
    let min: i64 = s[14..16].parse().unwrap_or(0);
    let sec: i64 = s[17..19].parse().unwrap_or(0);

    let days = days_from_civil(year, month, day);
    ((days * 86_400) + hour * 3600 + min * 60 + sec) * 1000
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_utc_roundtrip() {
        assert_eq!(format_unix_iso_utc(0), "1970-01-01T00:00:00Z");
        let ts_secs = 1_796_612_345_i64;
        let iso = format_unix_iso_utc(ts_secs);
        assert_eq!(parse_iso_ms(&iso), ts_secs * 1000);
    }
}
