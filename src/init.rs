use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

use crate::client::SophieClient;
use crate::harvest::sessions::home_dir;
use crate::harvest::{HarvestOptions, discover_git_repos, harvest_repo};
use crate::server::loopback_url_for_listen;
use crate::service::{self, ServiceActionReport};
use crate::types::{WatchMutateRequest, WatchMutateResponse};

const INSTRUCTIONS_START: &str = "<!-- sophie:start -->";
const INSTRUCTIONS_BLOCK: &str = r#"<!-- sophie:start -->
## Institutional Memory (`sophie`)

This environment has `sophie` installed (MCP tools `sophie_*` and CLI `sophie`) as shared institutional memory across repositories.

- **Recall before editing unfamiliar or sensitive code:** call `sophie_recall` (or `sophie recall "<topic>" --path <file>`) for L0 rules/dead-ends and L1 raw-event scent; drill into L2 history with `sophie_search` or read-only `sophie_sql`.
- **Record high-leverage L0 lessons in real time:** call `sophie_learn` for zero-hop invariants, pitfalls, PR decisions (`authority: 1`), and `dead_end`s (PR decisions trump earlier session brainstorms).
- **Codify & rate:** call `sophie_codify` when a lesson is hardened into a test/script/CI check/doc, and `sophie_feedback` (`helpful` / `harmful` / `dismiss`) when a recalled lesson saves time or is stale.
- **Triage pending signals:** when `sophie_recall` returns a `pending_hint` for the files you are editing, distill durable invariants with `sophie_learn(consume_event_ids=...)` or dismiss noise once done. Never interrupt the user's main task for bulk backlog triage—instead briefly offer to run `/sophie-distill` at the end of your reply.
<!-- sophie:end -->
"#;

pub const DISTILL_SKILL_NAME: &str = "sophie-distill";
pub const DISTILL_SKILL_CONTENT: &str = r#"---
name: sophie-distill
description: >-
  Distill pending harvested signals in `sophie` (PR reviews, git commits,
  and agent session steers) into crisp L0 lessons/dead-ends, dismiss low-signal noise,
  and surface top codification candidates.
---

# `sophie-distill` — Pending Signal Triage & Distillation

Drain uncodified signals in `sophie`'s pending queue into high-leverage L0 institutional memory without losing L2 history.

## Procedure

1. **Fetch pending clusters:**
   - Call `sophie_pending` scoped to the target `repo` (or omit `repo` to distill across all repos; paginate via `offset` if `total_pending` exceeds `limit`).
   - If `total_pending == 0`, report that the queue is already clean and stop.
   - Start from `clusters` and `conflict_hints` so related PR reviews, commits, and session steers on the same branch or files are processed as one cohesive episode.

2. **Enforce truth precedence (`A1 > A2 > A3`):**
   - `authority: 1` (`pr_description`, `pr_review`) trumps `authority: 2` (`git_commit`) and `authority: 3` (`session_steer`).
   - Whenever `conflict_hints` flags a PR-vs-session overlap, let the PR's final decision win and consume or dismiss the earlier session brainstorm.

3. **Check existing L0 memory before writing:**
   - For each promising cluster, call `sophie_recall` with its topic/paths to avoid duplicating existing rules and to identify older lessons that should be retired via `supersedes: ["les_..."]`.

4. **Distill or dismiss every processed event:**
   - **Save via `sophie_learn`** *only* durable, zero-hop engineering guidance: subtle invariants, architectural rules, non-obvious pitfalls, or confirmed `dead_end`s.
     - Include repo-relative `paths` (file paths or globs), `authority`, durable `durable_ref` (PR URL or commit SHA — never ephemeral local thread IDs), and `consume_event_ids` for all events synthesized into the lesson.
     - Use `scope: "global"` only for cross-repo rules (e.g., CI/release conventions).
   - **Dismiss via `sophie_feedback(vote="dismiss", event_ids=[...])`** routine churn, one-off typos, transient debugging chatter, or signals already covered by existing L0 lessons. Dismissed/archived events remain intact in the L2 history log (`sophie_search` / `sophie_sql`).
   - Use `branch_create` + batched `branch_call` + `branch_diff` + `branch_rm` first if you want to dry-run a large or sensitive distillation batch before applying it to main.

5. **Identify codification candidates & report concisely:**
   - List up to 3 active lessons that could be hardened into permanent tests, scripts, CI checks, or skills (do not edit repo code unless the user asked you to).
   - End with a short summary: events consumed, lessons created/updated/superseded, events dismissed, remaining pending count, and top codification candidates.
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessState {
    NotInstalled,
    AlreadyConfigured,
    InstalledUnconfigured,
    Configured,
    WouldConfigure,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarnessReport {
    pub name: String,
    pub config_path: String,
    pub state: HarnessState,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstructionReport {
    pub harness: String,
    pub file_path: String,
    pub state: HarnessState,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillReport {
    pub harness: String,
    pub file_path: String,
    pub state: HarnessState,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InitOptions {
    pub listen: String,
    pub watch_dirs: Vec<PathBuf>,
    pub install_service: bool,
    pub configure_mcp: bool,
    pub configure_instructions: bool,
    pub configure_skills: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InitReport {
    pub binary: String,
    pub mcp_url: String,
    pub dry_run: bool,
    pub service: Option<ServiceActionReport>,
    pub harnesses: Vec<HarnessReport>,
    pub instructions: Vec<InstructionReport>,
    pub skills: Vec<SkillReport>,
    pub watched_added: Vec<String>,
    pub harvested_repos: usize,
}

/// Inspects all supported local coding-agent harnesses without modifying any files.
pub fn inspect_harnesses(home: &Path) -> Vec<HarnessReport> {
    configure_harnesses_impl(home, "", true, true)
        .into_iter()
        .map(|mut r| {
            if r.state == HarnessState::WouldConfigure {
                r.state = HarnessState::InstalledUnconfigured;
                r.detail = "installed, sophie MCP not yet registered (run `sophie init`)".to_string();
            }
            r
        })
        .collect()
}

/// Inspects `/sophie-distill` skill installation across all supported local harnesses without modifying files.
pub fn inspect_skills(home: &Path) -> Vec<SkillReport> {
    configure_skills_impl(home, true, true)
        .into_iter()
        .map(|mut r| {
            if r.state == HarnessState::WouldConfigure {
                r.state = HarnessState::InstalledUnconfigured;
                r.detail = "installed, sophie-distill skill not yet added (run `sophie init`)".to_string();
            }
            r
        })
        .collect()
}

/// Runs idempotent, strictly additive `sophie init`:
/// - Never overwrites or modifies any harness that already has `sophie` registered.
/// - Discovers newly installed harnesses on re-runs and registers only those.
/// - Leaves existing user service files and instruction snippets untouched.
pub async fn run_init(
    client: &SophieClient,
    data_dir: &Path,
    opts: InitOptions,
) -> Result<InitReport, String> {
    let Some(home) = home_dir() else {
        return Err("cannot determine home directory".to_string());
    };
    let bin = service::resolve_sophie_binary();
    let bin_str = bin.display().to_string();
    let mcp_url = format!("{}/mcp", loopback_url_for_listen(&opts.listen));

    let service_report = if opts.install_service {
        Some(service::install_service(
            &opts.listen,
            data_dir,
            false,
            opts.dry_run,
        )?)
    } else {
        None
    };

    let harnesses = if opts.configure_mcp {
        configure_harnesses_impl(&home, &mcp_url, opts.dry_run, true)
    } else {
        Vec::new()
    };

    let instructions = if opts.configure_instructions {
        configure_instructions_impl(&home, opts.dry_run, true)
    } else {
        Vec::new()
    };

    let skills = if opts.configure_skills {
        configure_skills_impl(&home, opts.dry_run, true)
    } else {
        Vec::new()
    };

    let mut watched_added = Vec::new();
    let mut harvested_repos = 0usize;

    if !opts.watch_dirs.is_empty() {
        let mut canonical_dirs = Vec::new();
        for dir in &opts.watch_dirs {
            let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
            canonical_dirs.push(canon);
        }

        if opts.dry_run {
            for d in &canonical_dirs {
                watched_added.push(format!("[dry-run] {}", d.display()));
            }
        } else {
            client.ensure_running().await?;
            for d in &canonical_dirs {
                let p_str = d.display().to_string();
                let resp: WatchMutateResponse = client
                    .post_json("/v1/watch/add", &WatchMutateRequest { path: p_str.clone() })
                    .await?;
                if resp.changed {
                    watched_added.push(p_str);
                }
            }
            let dirs_for_scan = canonical_dirs.clone();
            let repos = tokio::task::spawn_blocking(move || {
                discover_git_repos(&[], &dirs_for_scan, None)
            })
            .await
            .unwrap_or_default();
            for repo_path in repos {
                if harvest_repo(
                    client,
                    HarvestOptions {
                        repo_path,
                        include_git: true,
                        include_pr: true,
                        include_sessions: true,
                        limit: 50,
                        full: false,
                    },
                )
                .await
                .is_ok()
                {
                    harvested_repos += 1;
                }
            }
        }
    }

    Ok(InitReport {
        binary: bin_str,
        mcp_url,
        dry_run: opts.dry_run,
        service: service_report,
        harnesses,
        instructions,
        skills,
        watched_added,
        harvested_repos,
    })
}

/// Registers `sophie`'s native Streamable HTTP `/mcp` endpoint in every installed harness
/// under `home` that does not already have `sophie` configured.
/// Existing `sophie` entries are strictly left untouched. (Does not probe host `PATH`; use
/// `run_init` / `inspect_harnesses` for live host detection.)
pub fn configure_harnesses_in_home(
    home: &Path,
    mcp_url: &str,
    dry_run: bool,
) -> Vec<HarnessReport> {
    configure_harnesses_impl(home, mcp_url, dry_run, false)
}

fn configure_harnesses_impl(
    home: &Path,
    mcp_url: &str,
    dry_run: bool,
    probe_host_path: bool,
) -> Vec<HarnessReport> {
    let claude_installed = home.join(".claude.json").is_file()
        || home.join(".claude").is_dir()
        || has_cli_binary(home, &["claude"], probe_host_path);
    let codex_installed =
        home.join(".codex").is_dir() || has_cli_binary(home, &["codex"], probe_host_path);
    let opencode_installed = home.join(".config/opencode").is_dir()
        || home.join(".local/share/opencode").is_dir()
        || has_cli_binary(home, &["opencode"], probe_host_path);
    let antigravity_installed = home.join(".gemini/config").is_dir()
        || home.join(".gemini/antigravity").is_dir()
        || home.join(".gemini/antigravity-cli").is_dir()
        || has_cli_binary(home, &["agy", "antigravity"], probe_host_path);

    let agy_config = home.join(".gemini/config/mcp_config.json");
    let agy_legacy = home.join(".gemini/antigravity/mcp_config.json");
    let agy_report = if antigravity_installed
        && json_file_has_mcp_entry(&agy_legacy, "mcpServers", "sophie")
        && !json_file_has_mcp_entry(&agy_config, "mcpServers", "sophie")
    {
        HarnessReport {
            name: "Antigravity".to_string(),
            config_path: agy_legacy.display().to_string(),
            state: HarnessState::AlreadyConfigured,
            detail: "already configured (untouched)".to_string(),
        }
    } else {
        configure_json_harness(
            "Antigravity",
            antigravity_installed,
            agy_config,
            "mcpServers",
            json!({
                "url": mcp_url
            }),
            dry_run,
        )
    };

    vec![
        configure_json_harness(
            "Claude Code",
            claude_installed,
            home.join(".claude.json"),
            "mcpServers",
            json!({
                "type": "http",
                "url": mcp_url
            }),
            dry_run,
        ),
        configure_codex_toml(home, codex_installed, mcp_url, dry_run),
        configure_json_harness(
            "OpenCode",
            opencode_installed,
            home.join(".config/opencode/opencode.json"),
            "mcp",
            json!({
                "type": "remote",
                "url": mcp_url,
                "enabled": true
            }),
            dry_run,
        ),
        agy_report,
        configure_json_harness(
            "Cursor",
            home.join(".cursor").is_dir(),
            home.join(".cursor/mcp.json"),
            "mcpServers",
            json!({
                "url": mcp_url
            }),
            dry_run,
        ),
        configure_json_harness(
            "T3 Code",
            home.join(".t3/userdata").is_dir(),
            home.join(".t3/userdata/settings.json"),
            "mcpServers",
            json!({
                "enabled": true,
                "transport": {
                    "type": "http",
                    "url": mcp_url,
                    "headers": []
                }
            }),
            dry_run,
        ),
    ]
}

fn has_cli_binary(home: &Path, names: &[&str], probe_host_path: bool) -> bool {
    for name in names {
        if home.join(".local/bin").join(name).is_file() {
            return true;
        }
    }
    if !probe_host_path {
        return false;
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            if dir.join(name).is_file() {
                return true;
            }
            #[cfg(windows)]
            if dir.join(format!("{name}.exe")).is_file() {
                return true;
            }
        }
    }
    false
}

fn json_file_has_mcp_entry(path: &Path, servers_key: &str, name: &str) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    val.get(servers_key)
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(name))
}

fn configure_json_harness(
    name: &str,
    installed: bool,
    config_path: PathBuf,
    servers_key: &str,
    entry: Value,
    dry_run: bool,
) -> HarnessReport {
    let path_str = config_path.display().to_string();
    if !installed {
        return HarnessReport {
            name: name.to_string(),
            config_path: path_str,
            state: HarnessState::NotInstalled,
            detail: "not installed".to_string(),
        };
    }

    let mut root: Value = if config_path.is_file() {
        let raw = match std::fs::read_to_string(&config_path) {
            Ok(s) => s,
            Err(e) => {
                return HarnessReport {
                    name: name.to_string(),
                    config_path: path_str,
                    state: HarnessState::InstalledUnconfigured,
                    detail: format!("failed reading config: {e}"),
                };
            }
        };
        if raw.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str::<Value>(&raw) {
                Ok(v) if v.is_object() => v,
                Ok(_) => {
                    return HarnessReport {
                        name: name.to_string(),
                        config_path: path_str,
                        state: HarnessState::InstalledUnconfigured,
                        detail: "config root is not a JSON object; leaving untouched".to_string(),
                    };
                }
                Err(e) => {
                    return HarnessReport {
                        name: name.to_string(),
                        config_path: path_str,
                        state: HarnessState::InstalledUnconfigured,
                        detail: format!("invalid JSON ({e}); leaving untouched"),
                    };
                }
            }
        }
    } else {
        json!({})
    };

    // Strictly non-destructive: if `sophie` is already registered, do NOT modify anything.
    if root
        .get(servers_key)
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key("sophie"))
    {
        return HarnessReport {
            name: name.to_string(),
            config_path: path_str,
            state: HarnessState::AlreadyConfigured,
            detail: "already configured (untouched)".to_string(),
        };
    }

    if dry_run {
        return HarnessReport {
            name: name.to_string(),
            config_path: path_str,
            state: HarnessState::WouldConfigure,
            detail: format!("[dry-run] would register `{servers_key}.sophie`"),
        };
    }

    let obj = root.as_object_mut().unwrap();
    let servers = obj
        .entry(servers_key.to_string())
        .or_insert_with(|| json!({}));
    let Some(servers_map) = servers.as_object_mut() else {
        return HarnessReport {
            name: name.to_string(),
            config_path: path_str,
            state: HarnessState::InstalledUnconfigured,
            detail: format!("`{servers_key}` is not a JSON object; leaving untouched"),
        };
    };
    servers_map.insert("sophie".to_string(), entry);

    if let Some(parent) = config_path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        return HarnessReport {
            name: name.to_string(),
            config_path: path_str,
            state: HarnessState::InstalledUnconfigured,
            detail: format!("failed creating parent dir: {e}"),
        };
    }

    let formatted = format!("{}\n", serde_json::to_string_pretty(&root).unwrap());
    if let Err(e) = write_atomic(&config_path, formatted.as_bytes()) {
        return HarnessReport {
            name: name.to_string(),
            config_path: path_str,
            state: HarnessState::InstalledUnconfigured,
            detail: format!("failed writing config: {e}"),
        };
    }

    HarnessReport {
        name: name.to_string(),
        config_path: path_str,
        state: HarnessState::Configured,
        detail: "registered sophie MCP server".to_string(),
    }
}

fn configure_codex_toml(
    home: &Path,
    installed: bool,
    mcp_url: &str,
    dry_run: bool,
) -> HarnessReport {
    let codex_dir = home.join(".codex");
    let config_path = codex_dir.join("config.toml");
    let path_str = config_path.display().to_string();

    if !installed {
        return HarnessReport {
            name: "Codex".to_string(),
            config_path: path_str,
            state: HarnessState::NotInstalled,
            detail: "not installed".to_string(),
        };
    }

    let existing = if config_path.is_file() {
        match std::fs::read_to_string(&config_path) {
            Ok(s) => s,
            Err(e) => {
                return HarnessReport {
                    name: "Codex".to_string(),
                    config_path: path_str,
                    state: HarnessState::InstalledUnconfigured,
                    detail: format!("failed reading config: {e}"),
                };
            }
        }
    } else {
        String::new()
    };

    if codex_toml_has_sophie(&existing) {
        return HarnessReport {
            name: "Codex".to_string(),
            config_path: path_str,
            state: HarnessState::AlreadyConfigured,
            detail: "already configured (untouched)".to_string(),
        };
    }

    if dry_run {
        return HarnessReport {
            name: "Codex".to_string(),
            config_path: path_str,
            state: HarnessState::WouldConfigure,
            detail: "[dry-run] would append `[mcp_servers.sophie]`".to_string(),
        };
    }

    if let Err(e) = std::fs::create_dir_all(&codex_dir) {
        return HarnessReport {
            name: "Codex".to_string(),
            config_path: path_str,
            state: HarnessState::InstalledUnconfigured,
            detail: format!("failed creating `~/.codex`: {e}"),
        };
    }

    let escaped_url = mcp_url.replace('\\', "\\\\").replace('"', "\\\"");
    let sep = if existing.is_empty() || existing.ends_with("\n\n") {
        ""
    } else if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let updated = format!("{existing}{sep}[mcp_servers.sophie]\nurl = \"{escaped_url}\"\n");

    if let Err(e) = write_atomic(&config_path, updated.as_bytes()) {
        return HarnessReport {
            name: "Codex".to_string(),
            config_path: path_str,
            state: HarnessState::InstalledUnconfigured,
            detail: format!("failed writing config: {e}"),
        };
    }

    HarnessReport {
        name: "Codex".to_string(),
        config_path: path_str,
        state: HarnessState::Configured,
        detail: "registered [mcp_servers.sophie]".to_string(),
    }
}

fn codex_toml_has_sophie(content: &str) -> bool {
    content.lines().any(|line| {
        let t = line.trim();
        !t.starts_with('#')
            && (t == "[mcp_servers.sophie]"
                || t == "[mcp_servers.\"sophie\"]"
                || t.starts_with("[mcp_servers.sophie.")
                || t.starts_with("mcp_servers.sophie"))
    })
}

/// Appends a fenced `sophie` usage snippet to global instruction files for installed harnesses
/// that don't already reference `sophie`.
pub fn configure_instructions_in_home(home: &Path, dry_run: bool) -> Vec<InstructionReport> {
    configure_instructions_impl(home, dry_run, false)
}

fn configure_instructions_impl(
    home: &Path,
    dry_run: bool,
    probe_host_path: bool,
) -> Vec<InstructionReport> {
    let targets = [
        (
            "Claude Code",
            home.join(".claude").is_dir()
                || home.join(".claude.json").is_file()
                || has_cli_binary(home, &["claude"], probe_host_path),
            home.join(".claude/CLAUDE.md"),
        ),
        (
            "Codex",
            home.join(".codex").is_dir() || has_cli_binary(home, &["codex"], probe_host_path),
            home.join(".codex/AGENTS.md"),
        ),
        (
            "OpenCode",
            home.join(".config/opencode").is_dir()
                || home.join(".local/share/opencode").is_dir()
                || has_cli_binary(home, &["opencode"], probe_host_path),
            home.join(".config/opencode/AGENTS.md"),
        ),
        (
            "Antigravity",
            home.join(".gemini/config").is_dir()
                || home.join(".gemini/antigravity").is_dir()
                || home.join(".gemini/antigravity-cli").is_dir()
                || has_cli_binary(home, &["agy", "antigravity"], probe_host_path),
            home.join(".gemini/config/GEMINI.md"),
        ),
    ];

    targets
        .into_iter()
        .map(|(harness, installed, file_path)| {
            let path_str = file_path.display().to_string();
            if !installed {
                return InstructionReport {
                    harness: harness.to_string(),
                    file_path: path_str,
                    state: HarnessState::NotInstalled,
                    detail: "not installed".to_string(),
                };
            }
            let existing = if file_path.is_file() {
                std::fs::read_to_string(&file_path).unwrap_or_default()
            } else {
                String::new()
            };
            if existing.contains(INSTRUCTIONS_START)
                || existing.contains("sophie_recall")
                || existing.contains("sophie recall")
            {
                return InstructionReport {
                    harness: harness.to_string(),
                    file_path: path_str,
                    state: HarnessState::AlreadyConfigured,
                    detail: "already mentions sophie (untouched)".to_string(),
                };
            }
            if dry_run {
                return InstructionReport {
                    harness: harness.to_string(),
                    file_path: path_str,
                    state: HarnessState::WouldConfigure,
                    detail: "[dry-run] would append sophie instructions".to_string(),
                };
            }
            if let Some(parent) = file_path.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return InstructionReport {
                    harness: harness.to_string(),
                    file_path: path_str,
                    state: HarnessState::InstalledUnconfigured,
                    detail: format!("failed creating parent dir: {e}"),
                };
            }
            let sep = if existing.is_empty() || existing.ends_with("\n\n") {
                ""
            } else if existing.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            let updated = format!("{existing}{sep}{INSTRUCTIONS_BLOCK}");
            if let Err(e) = write_atomic(&file_path, updated.as_bytes()) {
                return InstructionReport {
                    harness: harness.to_string(),
                    file_path: path_str,
                    state: HarnessState::InstalledUnconfigured,
                    detail: format!("failed writing instructions: {e}"),
                };
            }
            InstructionReport {
                harness: harness.to_string(),
                file_path: path_str,
                state: HarnessState::Configured,
                detail: "added sophie instructions snippet".to_string(),
            }
        })
        .collect()
}

/// Installs the `/sophie-distill` skill (`SKILL.md`) for installed harnesses under `home`
/// that do not already have it. Strictly additive: never overwrites existing skill files.
pub fn configure_skills_in_home(home: &Path, dry_run: bool) -> Vec<SkillReport> {
    configure_skills_impl(home, dry_run, false)
}

fn configure_skills_impl(
    home: &Path,
    dry_run: bool,
    probe_host_path: bool,
) -> Vec<SkillReport> {
    let targets = [
        (
            "Claude Code",
            home.join(".claude").is_dir()
                || home.join(".claude.json").is_file()
                || has_cli_binary(home, &["claude"], probe_host_path),
            home.join(".claude/skills")
                .join(DISTILL_SKILL_NAME)
                .join("SKILL.md"),
        ),
        (
            "Codex",
            home.join(".codex").is_dir() || has_cli_binary(home, &["codex"], probe_host_path),
            home.join(".codex/skills")
                .join(DISTILL_SKILL_NAME)
                .join("SKILL.md"),
        ),
        (
            "OpenCode",
            home.join(".config/opencode").is_dir()
                || home.join(".local/share/opencode").is_dir()
                || has_cli_binary(home, &["opencode"], probe_host_path),
            home.join(".config/opencode/skills")
                .join(DISTILL_SKILL_NAME)
                .join("SKILL.md"),
        ),
        (
            "Antigravity",
            home.join(".gemini/config").is_dir()
                || home.join(".gemini/antigravity").is_dir()
                || home.join(".gemini/antigravity-cli").is_dir()
                || has_cli_binary(home, &["agy", "antigravity"], probe_host_path),
            home.join(".gemini/config/skills")
                .join(DISTILL_SKILL_NAME)
                .join("SKILL.md"),
        ),
        (
            "Cursor",
            home.join(".cursor").is_dir(),
            home.join(".cursor/skills")
                .join(DISTILL_SKILL_NAME)
                .join("SKILL.md"),
        ),
    ];

    targets
        .into_iter()
        .map(|(harness, installed, file_path)| {
            let path_str = file_path.display().to_string();
            if !installed {
                return SkillReport {
                    harness: harness.to_string(),
                    file_path: path_str,
                    state: HarnessState::NotInstalled,
                    detail: "not installed".to_string(),
                };
            }
            if file_path.is_file() {
                return SkillReport {
                    harness: harness.to_string(),
                    file_path: path_str,
                    state: HarnessState::AlreadyConfigured,
                    detail: "already installed (untouched)".to_string(),
                };
            }
            if dry_run {
                return SkillReport {
                    harness: harness.to_string(),
                    file_path: path_str,
                    state: HarnessState::WouldConfigure,
                    detail: "[dry-run] would install sophie-distill skill".to_string(),
                };
            }
            if let Some(parent) = file_path.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return SkillReport {
                    harness: harness.to_string(),
                    file_path: path_str,
                    state: HarnessState::InstalledUnconfigured,
                    detail: format!("failed creating skill dir: {e}"),
                };
            }
            if let Err(e) = write_atomic(&file_path, DISTILL_SKILL_CONTENT.as_bytes()) {
                return SkillReport {
                    harness: harness.to_string(),
                    file_path: path_str,
                    state: HarnessState::InstalledUnconfigured,
                    detail: format!("failed writing skill: {e}"),
                };
            }
            SkillReport {
                harness: harness.to_string(),
                file_path: path_str,
                state: HarnessState::Configured,
                detail: "installed sophie-distill skill".to_string(),
            }
        })
        .collect()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!("sophie.tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_is_additive_and_never_clobbers_existing_harnesses() {
        let home = std::env::temp_dir().join(format!(
            "sophie_init_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        // Pre-install Claude Code with an existing custom sophie entry + another MCP server.
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let custom_claude = json!({
            "mcpServers": {
                "sophie": { "type": "http", "url": "http://custom:9999/mcp" },
                "other": { "command": "other-mcp" }
            }
        });
        std::fs::write(
            home.join(".claude.json"),
            serde_json::to_string_pretty(&custom_claude).unwrap(),
        )
        .unwrap();

        // Install Codex with existing user settings (no sophie yet).
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex/config.toml"), "model = \"o3\"\n").unwrap();

        // First init run: Claude should be untouched; Codex should be configured; OpenCode not installed.
        let r1 = configure_harnesses_in_home(&home, "http://127.0.0.1:47291/mcp", false);
        let claude1 = r1.iter().find(|r| r.name == "Claude Code").unwrap();
        let codex1 = r1.iter().find(|r| r.name == "Codex").unwrap();
        let oc1 = r1.iter().find(|r| r.name == "OpenCode").unwrap();
        assert_eq!(claude1.state, HarnessState::AlreadyConfigured);
        assert_eq!(codex1.state, HarnessState::Configured);
        assert_eq!(oc1.state, HarnessState::NotInstalled);

        // Verify Claude's custom entry was NOT modified!
        let claude_after: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(
            claude_after["mcpServers"]["sophie"]["url"],
            "http://custom:9999/mcp"
        );
        assert_eq!(claude_after["mcpServers"]["other"]["command"], "other-mcp");

        // Now user installs OpenCode, Cursor, and T3 Code later and runs `sophie init` with a different port!
        std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        std::fs::create_dir_all(home.join(".t3/userdata")).unwrap();
        let r2 = configure_harnesses_in_home(&home, "http://127.0.0.1:48000/mcp", false);
        let claude2 = r2.iter().find(|r| r.name == "Claude Code").unwrap();
        let codex2 = r2.iter().find(|r| r.name == "Codex").unwrap();
        let oc2 = r2.iter().find(|r| r.name == "OpenCode").unwrap();
        let cursor2 = r2.iter().find(|r| r.name == "Cursor").unwrap();
        let t3_2 = r2.iter().find(|r| r.name == "T3 Code").unwrap();
        assert_eq!(claude2.state, HarnessState::AlreadyConfigured);
        assert_eq!(codex2.state, HarnessState::AlreadyConfigured);
        assert_eq!(oc2.state, HarnessState::Configured);
        assert_eq!(cursor2.state, HarnessState::Configured);
        assert_eq!(t3_2.state, HarnessState::Configured);

        // Verify Codex kept its original URL and user settings untouched!
        let codex_toml = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(codex_toml.contains("model = \"o3\""));
        assert!(codex_toml.contains("url = \"http://127.0.0.1:47291/mcp\""));
        assert!(!codex_toml.contains("48000"));

        // Verify OpenCode received its Streamable HTTP ("remote") format.
        let oc_json: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(oc_json["mcp"]["sophie"]["type"], "remote");
        assert_eq!(oc_json["mcp"]["sophie"]["url"], "http://127.0.0.1:48000/mcp");
        assert_eq!(oc_json["mcp"]["sophie"]["enabled"], true);

        // Verify Cursor received its Streamable HTTP format.
        let cursor_json: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".cursor/mcp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            cursor_json["mcpServers"]["sophie"]["url"],
            "http://127.0.0.1:48000/mcp"
        );

        // Verify T3 Code received its HTTP transport format.
        let t3_json: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".t3/userdata/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(t3_json["mcpServers"]["sophie"]["enabled"], true);
        assert_eq!(t3_json["mcpServers"]["sophie"]["transport"]["type"], "http");
        assert_eq!(
            t3_json["mcpServers"]["sophie"]["transport"]["url"],
            "http://127.0.0.1:48000/mcp"
        );
        assert_eq!(
            t3_json["mcpServers"]["sophie"]["transport"]["headers"],
            json!([])
        );

        // Instructions are also strictly additive and idempotent.
        let i1 = configure_instructions_in_home(&home, false);
        assert_eq!(
            i1.iter().find(|i| i.harness == "Codex").unwrap().state,
            HarnessState::Configured
        );
        let i2 = configure_instructions_in_home(&home, false);
        assert_eq!(
            i2.iter().find(|i| i.harness == "Codex").unwrap().state,
            HarnessState::AlreadyConfigured
        );

        // Installing `agy` CLI binary without a `~/.gemini` folder yet should still detect Antigravity
        // and write to `~/.gemini/config/mcp_config.json` + `~/.gemini/config/GEMINI.md`.
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        std::fs::write(home.join(".local/bin/agy"), "#!/bin/sh\n").unwrap();
        let r3 = configure_harnesses_in_home(&home, "http://127.0.0.1:47291/mcp", false);
        let agy3 = r3.iter().find(|r| r.name == "Antigravity").unwrap();
        assert_eq!(agy3.state, HarnessState::Configured);
        let agy_json: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".gemini/config/mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            agy_json["mcpServers"]["sophie"]["url"],
            "http://127.0.0.1:47291/mcp"
        );
        let i3 = configure_instructions_in_home(&home, false);
        assert_eq!(
            i3.iter().find(|i| i.harness == "Antigravity").unwrap().state,
            HarnessState::Configured
        );
        assert!(home.join(".gemini/config/GEMINI.md").is_file());

        // Fresh Claude Code install gets `type: "http"` + `url`.
        std::fs::remove_file(home.join(".claude.json")).unwrap();
        let r4 = configure_harnesses_in_home(&home, "http://127.0.0.1:47291/mcp", false);
        let claude4 = r4.iter().find(|r| r.name == "Claude Code").unwrap();
        assert_eq!(claude4.state, HarnessState::Configured);
        let claude_fresh: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(claude_fresh["mcpServers"]["sophie"]["type"], "http");
        assert_eq!(
            claude_fresh["mcpServers"]["sophie"]["url"],
            "http://127.0.0.1:47291/mcp"
        );

        // `/sophie-distill` skill installation is strictly additive and idempotent across all harnesses.
        let custom_cursor_skill = home.join(".cursor/skills/sophie-distill/SKILL.md");
        std::fs::create_dir_all(custom_cursor_skill.parent().unwrap()).unwrap();
        std::fs::write(&custom_cursor_skill, "# custom cursor distill skill\n").unwrap();

        let s1 = configure_skills_in_home(&home, false);
        assert_eq!(
            s1.iter().find(|s| s.harness == "Claude Code").unwrap().state,
            HarnessState::Configured
        );
        assert_eq!(
            s1.iter().find(|s| s.harness == "Codex").unwrap().state,
            HarnessState::Configured
        );
        assert_eq!(
            s1.iter().find(|s| s.harness == "OpenCode").unwrap().state,
            HarnessState::Configured
        );
        assert_eq!(
            s1.iter().find(|s| s.harness == "Antigravity").unwrap().state,
            HarnessState::Configured
        );
        assert_eq!(
            s1.iter().find(|s| s.harness == "Cursor").unwrap().state,
            HarnessState::AlreadyConfigured
        );

        assert!(home.join(".claude/skills/sophie-distill/SKILL.md").is_file());
        assert!(home.join(".codex/skills/sophie-distill/SKILL.md").is_file());
        assert!(home.join(".config/opencode/skills/sophie-distill/SKILL.md").is_file());
        assert!(
            home.join(".gemini/config/skills/sophie-distill/SKILL.md")
                .is_file()
        );
        assert_eq!(
            std::fs::read_to_string(&custom_cursor_skill).unwrap(),
            "# custom cursor distill skill\n"
        );

        let s2 = configure_skills_in_home(&home, false);
        assert!(
            s2.iter()
                .all(|s| s.state == HarnessState::AlreadyConfigured)
        );

        let _ = std::fs::remove_dir_all(&home);
    }
}
