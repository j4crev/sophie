use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::client::SophieClient;
use crate::harvest::sessions::home_dir;
use crate::types::{
    DEFAULT_COMMIT_PENDING_TTL_DAYS, DEFAULT_PR_PENDING_TTL_DAYS, DEFAULT_SESSION_PENDING_TTL_DAYS,
    DecayPendingRequest, DecayPendingResponse, PendingRequest, PendingResponse,
};

const CLAUDE_ALLOWED_SOPHIE_TOOLS: &str = "mcp__sophie__sophie_pending,mcp__sophie__sophie_recall,mcp__sophie__sophie_search,mcp__sophie__sophie_sql,mcp__sophie__sophie_learn,mcp__sophie__sophie_supersede,mcp__sophie__sophie_feedback,mcp__sophie__sophie_status,mcp__sophie__branch_create,mcp__sophie__branch_call,mcp__sophie__branch_diff,mcp__sophie__branch_rm";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DistillRunner {
    Auto,
    Claude,
    Codex,
    Opencode,
    Agy,
    Print,
}

impl DistillRunner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
            Self::Agy => "agy",
            Self::Print => "print",
        }
    }
}

impl FromStr for DistillRunner {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "claude" | "claude-code" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "opencode" => Ok(Self::Opencode),
            "agy" | "antigravity" => Ok(Self::Agy),
            "print" | "prompt" => Ok(Self::Print),
            other => Err(format!(
                "invalid distill runner `{other}` (expected auto, claude, codex, opencode, agy, or print)"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DistillOptions {
    pub repo: Option<String>,
    pub runner: DistillRunner,
    pub model: Option<String>,
    pub if_pending: usize,
    pub if_pr_pending: usize,
    pub cooldown_hours: u64,
    pub run_decay: bool,
    pub session_ttl_days: u64,
    pub commit_ttl_days: u64,
    pub pr_ttl_days: u64,
    pub max_events: usize,
    pub dry_run: bool,
    pub capture_output: bool,
    pub data_dir: PathBuf,
}

impl Default for DistillOptions {
    fn default() -> Self {
        Self {
            repo: None,
            runner: DistillRunner::Auto,
            model: None,
            if_pending: 1,
            if_pr_pending: 0,
            cooldown_hours: 0,
            run_decay: true,
            session_ttl_days: DEFAULT_SESSION_PENDING_TTL_DAYS,
            commit_ttl_days: DEFAULT_COMMIT_PENDING_TTL_DAYS,
            pr_ttl_days: DEFAULT_PR_PENDING_TTL_DAYS,
            max_events: 40,
            dry_run: false,
            capture_output: false,
            data_dir: crate::server::default_data_dir(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistillReport {
    pub repo: Option<String>,
    pub runner: String,
    pub ran: bool,
    pub dry_run: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decayed: Option<DecayPendingResponse>,
    pub pending_before: usize,
    pub pr_pending_before: usize,
    pub clusters_before: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_after: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_stdout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_stderr: Option<String>,
}

pub async fn run_distill(
    client: &SophieClient,
    opts: DistillOptions,
) -> Result<DistillReport, String> {
    client.ensure_running().await?;

    let scope_key = opts.repo.as_deref().unwrap_or("*").to_string();
    let now_secs = now_unix_secs();

    // Cooldown gate runs before any decay/LLM work so frequent timers stay zero-write & instant.
    if opts.cooldown_hours > 0
        && let Some(remaining_secs) =
            cooldown_remaining_secs(&opts.data_dir, &scope_key, opts.cooldown_hours, now_secs)
    {
        return Ok(DistillReport {
            repo: opts.repo,
            runner: opts.runner.as_str().to_string(),
            ran: false,
            dry_run: opts.dry_run,
            skipped_reason: Some(format!(
                "cooldown active ({} remaining; --cooldown-hours {})",
                format_duration_short(remaining_secs),
                opts.cooldown_hours
            )),
            decayed: None,
            pending_before: 0,
            pr_pending_before: 0,
            clusters_before: 0,
            pending_after: None,
            command: Vec::new(),
            exit_code: None,
            prompt: None,
            runner_stdout: None,
            runner_stderr: None,
        });
    }

    let decayed = if opts.run_decay
        && (opts.session_ttl_days > 0 || opts.commit_ttl_days > 0 || opts.pr_ttl_days > 0)
    {
        let resp: DecayPendingResponse = client
            .post_json(
                "/v1/pending/decay",
                &DecayPendingRequest {
                    repo: opts.repo.clone(),
                    session_ttl_days: opts.session_ttl_days,
                    commit_ttl_days: opts.commit_ttl_days,
                    pr_ttl_days: opts.pr_ttl_days,
                    dry_run: opts.dry_run,
                },
            )
            .await?;
        Some(resp)
    } else {
        None
    };

    let limit = opts.max_events.clamp(1, 200);
    let pending_resp: PendingResponse = client
        .post_json(
            "/v1/pending",
            &PendingRequest {
                repo: opts.repo.clone(),
                source_kind: None,
                limit,
                offset: 0,
            },
        )
        .await?;

    let pending_before = pending_resp.total_pending;
    let clusters_before = pending_resp.clusters.len();
    let pr_pending_before = count_pr_pending(client, opts.repo.as_deref()).await;

    if pending_before == 0 {
        return Ok(DistillReport {
            repo: opts.repo,
            runner: opts.runner.as_str().to_string(),
            ran: false,
            dry_run: opts.dry_run,
            skipped_reason: Some("no pending events to distill".to_string()),
            decayed,
            pending_before: 0,
            pr_pending_before: 0,
            clusters_before: 0,
            pending_after: Some(0),
            command: Vec::new(),
            exit_code: None,
            prompt: None,
            runner_stdout: None,
            runner_stderr: None,
        });
    }

    let meets_total = opts.if_pending > 0 && pending_before >= opts.if_pending;
    let meets_pr = opts.if_pr_pending > 0 && pr_pending_before >= opts.if_pr_pending;
    let threshold_active = opts.if_pending > 0 || opts.if_pr_pending > 0;
    if threshold_active && !meets_total && !meets_pr {
        let mut details = Vec::new();
        if opts.if_pending > 0 {
            details.push(format!(
                "pending={pending_before} < --if-pending {}",
                opts.if_pending
            ));
        }
        if opts.if_pr_pending > 0 {
            details.push(format!(
                "pr_pending={pr_pending_before} < --if-pr-pending {}",
                opts.if_pr_pending
            ));
        }
        return Ok(DistillReport {
            repo: opts.repo,
            runner: opts.runner.as_str().to_string(),
            ran: false,
            dry_run: opts.dry_run,
            skipped_reason: Some(format!("below threshold ({})", details.join(", "))),
            decayed,
            pending_before,
            pr_pending_before,
            clusters_before,
            pending_after: Some(pending_before),
            command: Vec::new(),
            exit_code: None,
            prompt: None,
            runner_stdout: None,
            runner_stderr: None,
        });
    }

    let prompt = build_distill_prompt(
        opts.repo.as_deref(),
        pending_before,
        pr_pending_before,
        &pending_resp,
        limit,
    );

    if opts.runner == DistillRunner::Print {
        return Ok(DistillReport {
            repo: opts.repo,
            runner: DistillRunner::Print.as_str().to_string(),
            ran: false,
            dry_run: opts.dry_run,
            skipped_reason: None,
            decayed,
            pending_before,
            pr_pending_before,
            clusters_before,
            pending_after: None,
            command: Vec::new(),
            exit_code: None,
            prompt: Some(prompt),
            runner_stdout: None,
            runner_stderr: None,
        });
    }

    let resolved = resolve_runner(opts.runner)?;
    let (program, args) = build_runner_command(resolved, &prompt, opts.model.as_deref());
    let mut command_preview = Vec::with_capacity(args.len() + 1);
    command_preview.push(program.clone());
    for arg in &args {
        if arg == &prompt {
            command_preview.push("<distill_prompt>".to_string());
        } else {
            command_preview.push(arg.clone());
        }
    }

    if opts.dry_run {
        return Ok(DistillReport {
            repo: opts.repo,
            runner: resolved.as_str().to_string(),
            ran: false,
            dry_run: true,
            skipped_reason: None,
            decayed,
            pending_before,
            pr_pending_before,
            clusters_before,
            pending_after: None,
            command: command_preview,
            exit_code: None,
            prompt: Some(prompt),
            runner_stdout: None,
            runner_stderr: None,
        });
    }

    let mut cmd = Command::new(&program);
    cmd.args(&args);
    let (exit_code, stdout, stderr) = if opts.capture_output {
        let output = cmd
            .output()
            .map_err(|e| format!("failed spawning `{program}`: {e}"))?;
        let code = output.status.code().unwrap_or(-1);
        (
            code,
            Some(String::from_utf8_lossy(&output.stdout).into_owned()),
            Some(String::from_utf8_lossy(&output.stderr).into_owned()),
        )
    } else {
        let status = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| format!("failed spawning `{program}`: {e}"))?;
        (status.code().unwrap_or(-1), None, None)
    };

    if exit_code == 0 {
        let _ = record_cooldown_run(&opts.data_dir, &scope_key, now_unix_secs());
    }

    let pending_after = client
        .post_json::<PendingRequest, PendingResponse>(
            "/v1/pending",
            &PendingRequest {
                repo: opts.repo.clone(),
                source_kind: None,
                limit: 1,
                offset: 0,
            },
        )
        .await
        .ok()
        .map(|r| r.total_pending);

    let report = DistillReport {
        repo: opts.repo,
        runner: resolved.as_str().to_string(),
        ran: true,
        dry_run: false,
        skipped_reason: None,
        decayed,
        pending_before,
        pr_pending_before,
        clusters_before,
        pending_after,
        command: command_preview,
        exit_code: Some(exit_code),
        prompt: None,
        runner_stdout: stdout,
        runner_stderr: stderr,
    };

    if exit_code != 0 && !opts.capture_output {
        return Err(format!(
            "distill runner `{}` exited with status {exit_code}",
            resolved.as_str()
        ));
    }

    Ok(report)
}

async fn count_pr_pending(client: &SophieClient, repo: Option<&str>) -> usize {
    let mut total = 0usize;
    for kind in ["pr_review", "pr_description"] {
        if let Ok(resp) = client
            .post_json::<PendingRequest, PendingResponse>(
                "/v1/pending",
                &PendingRequest {
                    repo: repo.map(ToString::to_string),
                    source_kind: Some(kind.to_string()),
                    limit: 1,
                    offset: 0,
                },
            )
            .await
        {
            total += resp.total_pending;
        }
    }
    total
}

pub fn resolve_runner(requested: DistillRunner) -> Result<DistillRunner, String> {
    match requested {
        DistillRunner::Auto => detect_available_runner(&home_dir(), true).ok_or_else(|| {
            "no supported local coding-agent CLI found on PATH (`claude`, `codex`, `opencode`, `agy`). Use `--runner print` to emit the distill prompt or run `/sophie-distill` inside your coding agent.".to_string()
        }),
        other => Ok(other),
    }
}

pub fn detect_available_runner(
    home: &Option<PathBuf>,
    probe_host_path: bool,
) -> Option<DistillRunner> {
    let candidates = [
        ("claude", DistillRunner::Claude),
        ("codex", DistillRunner::Codex),
        ("opencode", DistillRunner::Opencode),
        ("agy", DistillRunner::Agy),
    ];
    for (bin, runner) in candidates {
        if cli_binary_exists(home.as_deref(), bin, probe_host_path) {
            return Some(runner);
        }
    }
    None
}

fn cli_binary_exists(home: Option<&Path>, name: &str, probe_host_path: bool) -> bool {
    if let Some(h) = home
        && h.join(".local/bin").join(name).is_file()
    {
        return true;
    }
    if !probe_host_path {
        return false;
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        if dir.join(name).is_file() {
            return true;
        }
        #[cfg(windows)]
        if dir.join(format!("{name}.exe")).is_file() {
            return true;
        }
    }
    false
}

pub fn build_runner_command(
    runner: DistillRunner,
    prompt: &str,
    model: Option<&str>,
) -> (String, Vec<String>) {
    match runner {
        DistillRunner::Claude => {
            let mut args = vec![
                "-p".to_string(),
                prompt.to_string(),
                "--allowedTools".to_string(),
                CLAUDE_ALLOWED_SOPHIE_TOOLS.to_string(),
            ];
            if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            ("claude".to_string(), args)
        }
        DistillRunner::Codex => {
            let mut args = vec![
                "exec".to_string(),
                "--skip-git-repo-check".to_string(),
                "--sandbox".to_string(),
                "read-only".to_string(),
            ];
            if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
                args.push("-m".to_string());
                args.push(m.to_string());
            }
            args.push(prompt.to_string());
            ("codex".to_string(), args)
        }
        DistillRunner::Opencode => {
            let mut args = vec!["run".to_string()];
            if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
                args.push("-m".to_string());
                args.push(m.to_string());
            }
            args.push(prompt.to_string());
            ("opencode".to_string(), args)
        }
        DistillRunner::Agy => {
            let mut args = vec![
                "-p".to_string(),
                prompt.to_string(),
                "--mode".to_string(),
                "auto".to_string(),
            ];
            if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            ("agy".to_string(), args)
        }
        DistillRunner::Auto | DistillRunner::Print => (String::new(), Vec::new()),
    }
}

pub fn build_distill_prompt(
    repo: Option<&str>,
    total_pending: usize,
    pr_pending: usize,
    pending_resp: &PendingResponse,
    max_events: usize,
) -> String {
    let scope_desc = match repo {
        Some(r) => format!("repository `{r}` (pass `repo: \"{r}\"` to `sophie_pending`)"),
        None => "all tracked repositories (omit `repo` in `sophie_pending`)".to_string(),
    };
    let mut cluster_lines = String::new();
    let multi_clusters: Vec<_> = pending_resp
        .clusters
        .iter()
        .filter(|c| c.event_ids.len() > 1 || c.conflict_count > 0)
        .take(10)
        .collect();
    if !multi_clusters.is_empty() {
        cluster_lines.push_str("\nTop episode clusters detected on page 1:\n");
        for c in multi_clusters {
            cluster_lines.push_str(&format!(
                "- [{}] {} ({} events, highest A{}, {} conflict(s))\n",
                c.repo_id,
                c.label,
                c.event_ids.len(),
                c.highest_authority,
                c.conflict_count
            ));
        }
    }

    format!(
        "Run a `sophie` institutional-memory distillation pass for {scope_desc}.\n\
Currently pending: {total_pending} signal(s) ({pr_pending} Authority-1 PR, {} episode cluster(s) on first page). Process up to {max_events} pending events in this pass.{cluster_lines}\n\
Instructions:\n\
1. Call `sophie_pending` (with `limit: {max_events}`{repo_arg}) and triage by `clusters` and `conflict_hints`.\n\
2. Enforce truth precedence: Authority 1 (PR descriptions & review comments) > Authority 2 (git commits) > Authority 3 (session steers). Whenever `conflict_hints` flags a PR-vs-session overlap, prefer the PR decision and consume/dismiss the earlier session brainstorm.\n\
3. Before saving a lesson, call `sophie_recall` on the topic/paths to avoid duplicates and supersede conflicting older lessons via `supersedes`.\n\
4. Call `sophie_learn` ONLY for durable zero-hop invariants, architectural rules, pitfalls, or confirmed `dead_end`s (set repo-relative `paths`, `authority`, durable PR URL / commit SHA in `durable_ref`, and `consume_event_ids`). Never store ephemeral local thread/session IDs.\n\
5. Dismiss low-signal churn, transient debugging chatter, or already-covered signals via `sophie_feedback(vote=\"dismiss\", event_ids=[...])` (dismissed/archived events remain searchable in L2).\n\
6. Do NOT edit repository source files during this distillation pass.\n\
7. Output a concise summary: events consumed, lessons saved/superseded, events dismissed, remaining pending count, and up to 3 top `sophie_codify` candidates.",
        pending_resp.clusters.len(),
        repo_arg = repo
            .map(|r| format!(", repo: \"{r}\""))
            .unwrap_or_default(),
    )
}

pub fn print_distill_report(report: &DistillReport) {
    if report.runner == "print"
        && let Some(prompt) = &report.prompt
    {
        println!("{prompt}");
        return;
    }

    let scope = report.repo.as_deref().unwrap_or("all repos");
    println!(
        "sophie distill ({scope}) [runner: {}]{}",
        report.runner,
        if report.dry_run { " [dry-run]" } else { "" }
    );
    if let Some(d) = &report.decayed
        && d.archived_total > 0
    {
        println!(
            "  decayed:  {} stale pending event(s) {} into L2 (session={}, commit={}, pr={})",
            d.archived_total,
            if d.dry_run { "would archive" } else { "archived" },
            d.archived_session,
            d.archived_commit,
            d.archived_pr
        );
    }
    if let Some(reason) = &report.skipped_reason {
        println!("  skipped:  {reason}");
        return;
    }
    println!(
        "  pending:  {} before ({} PR, {} cluster(s)){}",
        report.pending_before,
        report.pr_pending_before,
        report.clusters_before,
        report
            .pending_after
            .map(|after| format!(" -> {after} after"))
            .unwrap_or_default()
    );
    if !report.command.is_empty() {
        println!("  command:  {}", report.command.join(" "));
    }
    if report.dry_run
        && let Some(prompt) = &report.prompt
    {
        println!("\n--- Distill Prompt Preview ---\n{prompt}");
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CooldownState {
    last_runs: BTreeMap<String, u64>,
}

fn cooldown_file(data_dir: &Path) -> PathBuf {
    data_dir.join("distill_cooldowns.json")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn cooldown_remaining_secs(
    data_dir: &Path,
    scope_key: &str,
    cooldown_hours: u64,
    now_secs: u64,
) -> Option<u64> {
    if cooldown_hours == 0 {
        return None;
    }
    let raw = std::fs::read_to_string(cooldown_file(data_dir)).ok()?;
    let state: CooldownState = serde_json::from_str(&raw).ok()?;
    let last = *state.last_runs.get(scope_key)?;
    let cooldown_secs = cooldown_hours.saturating_mul(3600);
    let elapsed = now_secs.saturating_sub(last);
    if elapsed < cooldown_secs {
        Some(cooldown_secs - elapsed)
    } else {
        None
    }
}

pub fn record_cooldown_run(data_dir: &Path, scope_key: &str, now_secs: u64) -> Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let path = cooldown_file(data_dir);
    let mut state: CooldownState = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    state.last_runs.insert(scope_key.to_string(), now_secs);
    let bytes = serde_json::to_vec_pretty(&state).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

fn format_duration_short(secs: u64) -> String {
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_parsing_and_command_construction() {
        assert_eq!("auto".parse::<DistillRunner>().unwrap(), DistillRunner::Auto);
        assert_eq!(
            "claude".parse::<DistillRunner>().unwrap(),
            DistillRunner::Claude
        );
        assert_eq!(
            "codex".parse::<DistillRunner>().unwrap(),
            DistillRunner::Codex
        );
        assert_eq!(
            "opencode".parse::<DistillRunner>().unwrap(),
            DistillRunner::Opencode
        );
        assert_eq!("agy".parse::<DistillRunner>().unwrap(), DistillRunner::Agy);
        assert_eq!(
            "print".parse::<DistillRunner>().unwrap(),
            DistillRunner::Print
        );
        assert!("invalid".parse::<DistillRunner>().is_err());

        let (prog, args) = build_runner_command(DistillRunner::Claude, "hello", Some("haiku"));
        assert_eq!(prog, "claude");
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"--allowedTools".to_string()));
        assert!(args.contains(&"--model".to_string()));
        assert!(args.contains(&"haiku".to_string()));

        let (prog, args) = build_runner_command(DistillRunner::Codex, "hello", Some("o4-mini"));
        assert_eq!(prog, "codex");
        assert_eq!(args[0], "exec");
        assert!(args.contains(&"--sandbox".to_string()));
        assert!(args.contains(&"read-only".to_string()));
        assert!(args.contains(&"-m".to_string()));
        assert_eq!(args.last().unwrap(), "hello");

        let (prog, args) = build_runner_command(DistillRunner::Agy, "hello", None);
        assert_eq!(prog, "agy");
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"--mode".to_string()));
        assert!(args.contains(&"auto".to_string()));
    }

    #[test]
    fn cooldown_file_roundtrip_and_expiration() {
        let dir = std::env::temp_dir().join(format!(
            "sophie_distill_cd_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(cooldown_remaining_secs(&dir, "owner/repo", 24, 10_000), None);
        record_cooldown_run(&dir, "owner/repo", 10_000).unwrap();
        assert_eq!(
            cooldown_remaining_secs(&dir, "owner/repo", 24, 13_600),
            Some(23 * 3600)
        );
        assert_eq!(
            cooldown_remaining_secs(&dir, "owner/repo", 24, 10_000 + 24 * 3600),
            None
        );
        assert_eq!(cooldown_remaining_secs(&dir, "other/repo", 24, 13_600), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
