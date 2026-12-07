use std::path::Path;
use std::process::Command;

use serde::Serialize;

use crate::client::SophieClient;
use crate::harvest::sessions::{SessionPaths, home_dir};
use crate::init::{
    HarnessReport, HarnessState, InstructionReport, SkillReport, inspect_harnesses,
    inspect_instructions, inspect_skills,
};
use crate::service::{self, ServiceStatus};
use crate::types::{
    SqlQueryRequest, SqlQueryResponse, StatusRequest, StatusResponse, WatchListResponse,
};

#[derive(Debug, Clone, Serialize)]
pub struct SessionSourceDiagnostic {
    pub name: String,
    pub detected: bool,
    pub paths: Vec<String>,
    pub watermarks: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct WatchedDirDiagnostic {
    pub path: String,
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub cli_version: String,
    pub binary_path: String,
    pub server_url: String,
    pub server_reachable: bool,
    pub server_version: Option<String>,
    pub version_mismatch: bool,
    pub data_dir: String,
    pub store_bytes: u64,
    pub service: ServiceStatus,
    pub gh_installed: bool,
    pub gh_authenticated: bool,
    pub harnesses: Vec<HarnessReport>,
    pub instructions: Vec<InstructionReport>,
    pub skills: Vec<SkillReport>,
    pub session_sources: Vec<SessionSourceDiagnostic>,
    pub watched_dirs: Vec<WatchedDirDiagnostic>,
    pub flywheel: Option<StatusResponse>,
    pub suggestions: Vec<String>,
}

pub async fn run_doctor(base_url: &str, data_dir: &Path) -> DoctorReport {
    let client = SophieClient::new(base_url.to_string(), data_dir.to_path_buf(), false);
    let cli_version = env!("CARGO_PKG_VERSION").to_string();
    let binary_path = service::resolve_sophie_binary().display().to_string();

    let health = client.health().await;
    let server_reachable = health.is_some();
    let server_version = health
        .as_ref()
        .and_then(|v| v.get("version"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let version_mismatch = server_version
        .as_deref()
        .is_some_and(|sv| sv != cli_version.as_str());

    let svc = service::service_status();
    let store_bytes = dir_size_bytes(&data_dir.join("sql"));

    let (gh_installed, gh_authenticated) = check_gh_status();

    let harnesses = home_dir()
        .map(|h| inspect_harnesses(&h))
        .unwrap_or_default();
    let instructions = home_dir()
        .map(|h| inspect_instructions(&h))
        .unwrap_or_default();
    let skills = home_dir()
        .map(|h| inspect_skills(&h))
        .unwrap_or_default();

    let detected_sessions = SessionPaths::detect();
    let mut watermark_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut watched_dirs = Vec::new();
    let mut flywheel = None;

    if server_reachable {
        if let Ok(st) = client
            .post_json::<StatusRequest, StatusResponse>("/v1/status", &StatusRequest { repo: None })
            .await
        {
            flywheel = Some(st);
        }
        if let Ok(wl) = client
            .post_json::<serde_json::Value, WatchListResponse>(
                "/v1/watch/list",
                &serde_json::json!({}),
            )
            .await
        {
            for entry in wl.dirs {
                let exists = Path::new(&entry.path).is_dir();
                watched_dirs.push(WatchedDirDiagnostic {
                    path: entry.path,
                    exists,
                });
            }
        }
        if let Ok(wms) = client
            .post_json::<SqlQueryRequest, SqlQueryResponse>(
                "/v1/sql",
                &SqlQueryRequest {
                    sql: "SELECT key FROM watermarks".to_string(),
                    max_rows: 500,
                    record_metrics: false,
                },
            )
            .await
        {
            for row in wms.rows {
                if let Some(key) = row.get("key").and_then(|v| v.as_str())
                    && let Some((prefix, _)) = key.split_once(':')
                {
                    *watermark_counts.entry(prefix.to_string()).or_default() += 1;
                }
            }
        }
    }

    let session_sources = vec![
        SessionSourceDiagnostic {
            name: "Claude Code".to_string(),
            detected: detected_sessions.claude_projects_dir.is_some(),
            paths: detected_sessions
                .claude_projects_dir
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            watermarks: *watermark_counts.get("claude").unwrap_or(&0),
        },
        SessionSourceDiagnostic {
            name: "Codex".to_string(),
            detected: detected_sessions.codex_sessions_dir.is_some(),
            paths: detected_sessions
                .codex_sessions_dir
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            watermarks: *watermark_counts.get("codex").unwrap_or(&0),
        },
        SessionSourceDiagnostic {
            name: "Antigravity".to_string(),
            detected: !detected_sessions.antigravity_brain_dirs.is_empty(),
            paths: detected_sessions
                .antigravity_brain_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            watermarks: *watermark_counts.get("antigravity").unwrap_or(&0),
        },
        SessionSourceDiagnostic {
            name: "OpenCode".to_string(),
            detected: detected_sessions.opencode_db.is_some(),
            paths: detected_sessions
                .opencode_db
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            watermarks: *watermark_counts.get("opencode").unwrap_or(&0),
        },
        SessionSourceDiagnostic {
            name: "Cursor".to_string(),
            detected: detected_sessions.cursor_user_dir.is_some()
                || detected_sessions.cursor_projects_dir.is_some(),
            paths: detected_sessions
                .cursor_user_dir
                .iter()
                .chain(detected_sessions.cursor_projects_dir.iter())
                .map(|p| p.display().to_string())
                .collect(),
            watermarks: *watermark_counts.get("cursor").unwrap_or(&0),
        },
        SessionSourceDiagnostic {
            name: "T3 Code".to_string(),
            detected: detected_sessions.t3_db.is_some(),
            paths: detected_sessions
                .t3_db
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            watermarks: *watermark_counts.get("t3").unwrap_or(&0),
        },
    ];

    let mut suggestions = Vec::new();
    if !server_reachable {
        suggestions.push(
            "Server is not running; run `sophie init` (or `sophie serve`) to start it.".to_string(),
        );
    } else if version_mismatch {
        suggestions.push(format!(
            "Running server ({}) differs from CLI ({cli_version}); run `sophie service restart`.",
            server_version.as_deref().unwrap_or("unknown")
        ));
    }
    if svc.supported && !svc.installed {
        suggestions.push(
            "Background user service is not installed; run `sophie init` or `sophie service install`."
                .to_string(),
        );
    }
    let unconfigured: Vec<&str> = harnesses
        .iter()
        .filter(|h| h.state == HarnessState::InstalledUnconfigured)
        .map(|h| h.name.as_str())
        .collect();
    if !unconfigured.is_empty() {
        suggestions.push(format!(
            "Detected installed harness(es) without sophie MCP ({}): run `sophie init` to register them.",
            unconfigured.join(", ")
        ));
    }
    let outdated_instructions: Vec<&str> = instructions
        .iter()
        .filter(|i| i.state == HarnessState::InstalledUnconfigured)
        .map(|i| i.harness.as_str())
        .collect();
    if !outdated_instructions.is_empty() {
        suggestions.push(format!(
            "Installed harness(es) with missing or outdated sophie instructions ({}): run `sophie init` to update them.",
            outdated_instructions.join(", ")
        ));
    }
    let missing_skills: Vec<String> = skills
        .iter()
        .filter(|s| s.state == HarnessState::InstalledUnconfigured)
        .map(|s| format!("{} (/{})", s.harness, s.skill))
        .collect();
    if !missing_skills.is_empty() {
        suggestions.push(format!(
            "Installed harness(es) missing sophie skill(s) ({}): run `sophie init` to install them.",
            missing_skills.join(", ")
        ));
    }
    if !gh_installed {
        suggestions.push(
            "`gh` CLI not found; install GitHub CLI to harvest PR descriptions and review comments."
                .to_string(),
        );
    } else if !gh_authenticated {
        suggestions.push(
            "`gh` CLI is not authenticated; run `gh auth login` to enable PR harvesting.".to_string(),
        );
    }
    for w in &watched_dirs {
        if !w.exists {
            suggestions.push(format!(
                "Watched directory `{}` does not exist; remove it with `sophie watch remove \"{}\"`.",
                w.path, w.path
            ));
        }
    }

    DoctorReport {
        cli_version,
        binary_path,
        server_url: base_url.to_string(),
        server_reachable,
        server_version,
        version_mismatch,
        data_dir: data_dir.display().to_string(),
        store_bytes,
        service: svc,
        gh_installed,
        gh_authenticated,
        harnesses,
        instructions,
        skills,
        session_sources,
        watched_dirs,
        flywheel,
        suggestions,
    }
}

pub fn print_doctor(report: &DoctorReport) {
    println!("sophie doctor (v{})", report.cli_version);
    println!("  Binary:    {}", report.binary_path);
    println!(
        "  Server:    {} @ {}{}",
        if report.server_reachable { "reachable" } else { "unreachable" },
        report.server_url,
        report
            .server_version
            .as_deref()
            .map(|v| format!(" (v{v})"))
            .unwrap_or_default()
    );
    println!(
        "  Service:   {} ({})",
        report.service.detail, report.service.manager
    );
    println!(
        "  Store:     {} ({})",
        report.data_dir,
        format_bytes(report.store_bytes)
    );
    println!(
        "  GitHub:    {}",
        if !report.gh_installed {
            "gh CLI not installed"
        } else if report.gh_authenticated {
            "gh authenticated"
        } else {
            "gh installed (not authenticated)"
        }
    );

    if let Some(st) = &report.flywheel {
        println!(
            "  Flywheel:  {} repos, {} events ({} pending), {} active / {} codified lessons ({:.0}%)",
            st.repos_tracked,
            st.raw_events_total,
            st.raw_events_pending,
            st.lessons_active,
            st.lessons_codified,
            st.codification_ratio * 100.0
        );
    }

    println!("\nMCP Harnesses:");
    for h in &report.harnesses {
        let icon = match h.state {
            HarnessState::AlreadyConfigured | HarnessState::Configured => "ok",
            HarnessState::InstalledUnconfigured | HarnessState::WouldConfigure => "!!",
            HarnessState::NotInstalled => "--",
        };
        println!("  [{icon}] {:12} {}", h.name, h.detail);
    }

    let visible_instructions: Vec<&InstructionReport> = report
        .instructions
        .iter()
        .filter(|i| i.state != HarnessState::NotInstalled)
        .collect();
    if !visible_instructions.is_empty() {
        println!("\nAgent Instructions:");
        for i in visible_instructions {
            let icon = match i.state {
                HarnessState::AlreadyConfigured | HarnessState::Configured => "ok",
                HarnessState::InstalledUnconfigured | HarnessState::WouldConfigure => "!!",
                HarnessState::NotInstalled => "--",
            };
            println!("  [{icon}] {:15} {}", i.harness, i.detail);
        }
    }

    let visible_skills: Vec<&SkillReport> = report
        .skills
        .iter()
        .filter(|s| s.state != HarnessState::NotInstalled)
        .collect();
    if !visible_skills.is_empty() {
        println!("\nAgent Skills (`/sophie-distill`, `/sophie-codify`):");
        for s in visible_skills {
            let icon = match s.state {
                HarnessState::AlreadyConfigured | HarnessState::Configured => "ok",
                HarnessState::InstalledUnconfigured | HarnessState::WouldConfigure => "!!",
                HarnessState::NotInstalled => "--",
            };
            println!("  [{icon}] {:12} {:16} {}", s.harness, format!("/{}", s.skill), s.detail);
        }
    }

    println!("\nLocal Session Sources:");
    for s in &report.session_sources {
        if s.detected {
            println!(
                "  [ok] {:12} {} ({} repo watermark{})",
                s.name,
                s.paths.join(", "),
                s.watermarks,
                if s.watermarks == 1 { "" } else { "s" }
            );
        } else {
            println!("  [--] {:12} not detected", s.name);
        }
    }

    if !report.watched_dirs.is_empty() {
        println!("\nWatched Directories:");
        for w in &report.watched_dirs {
            let icon = if w.exists { "ok" } else { "!!" };
            println!(
                "  [{icon}] {}{}",
                w.path,
                if w.exists { "" } else { " (missing)" }
            );
        }
    }

    if !report.suggestions.is_empty() {
        println!("\nSuggestions:");
        for s in &report.suggestions {
            println!("  - {s}");
        }
    }
}

fn check_gh_status() -> (bool, bool) {
    let installed = Command::new("gh")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !installed {
        return (false, false);
    }
    let authed = Command::new("gh")
        .args(["auth", "status"])
        .output()
        .is_ok_and(|o| o.status.success());
    (true, authed)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
