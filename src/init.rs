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
const INSTRUCTIONS_END: &str = "<!-- sophie:end -->";
const INSTRUCTIONS_BLOCK: &str = r#"<!-- sophie:start -->
## Institutional Memory (`sophie`)

This environment has `sophie` installed (MCP tools `sophie_*` and CLI `sophie`) as shared institutional memory across repositories.

- **Recall before editing unfamiliar or sensitive code:** call `sophie_recall` (or `sophie recall "<topic>" --path <file>`) for L0 rules/dead-ends and L1 raw-event scent; drill into L2 history with `sophie_search` or read-only `sophie_sql`.
- **Record high-leverage L0 lessons in real time:** call `sophie_learn` for zero-hop invariants, pitfalls, PR decisions (`authority: 1`), and `dead_end`s (PR decisions trump earlier session brainstorms).
- **Codify & rate:** when fixing a bug or pitfall that matches an active `sophie` lesson, add a regression test, script, or CI check when feasible and mark it with `sophie_codify` (or use `/sophie-codify` to harden top active lessons). After finishing a task where a recalled lesson saved time, misled you, or proved obsolete, rate it with `sophie_feedback` (`helpful` / `harmful` / `dismiss`).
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
   - List up to 3 active lessons that could be hardened into permanent tests, scripts, CI checks, or skills (do not edit repo code unless the user asked you to; suggest `/sophie-codify` if the user wants to harden them now).
   - End with a short summary: events consumed, lessons created/updated/superseded, events dismissed, remaining pending count, and top codification candidates.
"#;

pub const CODIFY_SKILL_NAME: &str = "sophie-codify";
pub const CODIFY_SKILL_CONTENT: &str = r#"---
name: sophie-codify
description: >-
  Harden active uncodified `sophie` lessons into permanent repo guardrails
  (regression tests, CI checks, scripts, skills, or docs), verify them, and
  mark them codified with `sophie_codify`.
---

# `sophie-codify` — Harden Active Lessons Into Code Guardrails

Turn high-leverage soft lessons in `sophie` (`status = 'active'`) into deterministic repo guardrails so recurring mistakes become structurally impossible.

## Procedure

1. **Select uncodified candidate lesson(s):**
   - If the user named a specific lesson ID (`les_...`), file path, or topic, fetch it with `sophie_recall(include_codified=false, ...)` or `sophie_sql`.
   - Otherwise query the current repository's active uncodified lessons via `sophie_recall(repo=<current repo>, include_codified=false, limit=15)` (or `sophie_sql` ordered by `recall_count DESC, helpful_count DESC, authority ASC`).
   - Prioritize recurring pitfalls, frequently recalled rules, and Authority-1 PR invariants that are mechanically enforceable. Focus on 1–3 high-leverage lessons per pass unless the user asked for more.
   - If no active uncodified lessons exist for this repo, report that status (and mention `/sophie-distill` if `sophie_status` shows pending events).

2. **Check whether a guardrail already exists:**
   - Inspect the referenced `paths` and existing tests/CI/scripts before writing new code.
   - If an existing test, CI check, or script already enforces the lesson, verify it passes and jump straight to step 4 (`sophie_codify`) without duplicating it.
   - If the lesson is obsolete or contradicted by the current codebase, dismiss it via `sophie_feedback(lesson_id=..., vote="dismiss")` or replace it via `sophie_learn(..., supersedes=[...])` instead of codifying stale advice.

3. **Implement and verify the strongest practical guardrail:**
   - Pick the highest-enforcement `kind` that fits:
     - `test` — unit/integration/regression test that fails if the bug recurs (preferred whenever behavior is testable).
     - `ci` — CI workflow check, linter rule, or static check when the invariant spans the repository.
     - `script` — deterministic repo verification script when an operational/build check is needed.
     - `skill` — reusable agent workflow/runbook when the invariant is procedural.
     - `doc` — only when the lesson is a pure architectural decision that cannot be tested or linted.
   - Keep edits minimal and idiomatic to the repository, and do not disturb unrelated working-tree changes.
   - Run the relevant test suite, linter, or check and confirm it passes.

4. **Record codification in `sophie`:**
   - Call `sophie_codify(lesson_id="les_...", kind=..., path="<repo-relative path>", commit="<SHA if committed>")`.
   - Only commit changes if the user asked you to commit (or your workflow requires a branch/PR).

5. **Report concisely:**
   - Summarize: lesson(s) codified (ID + title), guardrail `kind` and repo-relative `path`, verification command/result, updated codification ratio (`sophie_status`), and up to 3 remaining top uncodified candidates.
"#;

const MANAGED_SKILLS: [(&str, &str); 2] = [
    (DISTILL_SKILL_NAME, DISTILL_SKILL_CONTENT),
    (CODIFY_SKILL_NAME, CODIFY_SKILL_CONTENT),
];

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
    pub skill: String,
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

/// Inspects global agent instruction files (including T3 Code provider directories)
/// without modifying any files.
pub fn inspect_instructions(home: &Path) -> Vec<InstructionReport> {
    configure_instructions_impl(home, true, true)
        .into_iter()
        .map(|mut r| {
            if r.state == HarnessState::WouldConfigure {
                r.state = HarnessState::InstalledUnconfigured;
                if r.detail.contains("stale") {
                    r.detail = "outdated sophie instructions block (run `sophie init` to refresh)"
                        .to_string();
                } else {
                    r.detail = "installed, sophie instructions not yet added (run `sophie init`)"
                        .to_string();
                }
            }
            r
        })
        .collect()
}

/// Inspects managed sophie skill installation (`/sophie-distill`, `/sophie-codify`)
/// across all supported local harnesses without modifying files.
pub fn inspect_skills(home: &Path) -> Vec<SkillReport> {
    configure_skills_impl(home, true, true)
        .into_iter()
        .map(|mut r| {
            if r.state == HarnessState::WouldConfigure {
                r.state = HarnessState::InstalledUnconfigured;
                r.detail = format!(
                    "installed, {} skill not yet added (run `sophie init`)",
                    r.skill
                );
            }
            r
        })
        .collect()
}

/// Runs idempotent, safe `sophie init`:
/// - Never overwrites or modifies any harness MCP registration that already has `sophie`.
/// - Discovers newly installed harnesses on re-runs and registers only those.
/// - Refreshes stale fenced `<!-- sophie:start -->...<!-- sophie:end -->` instruction blocks in place
///   (while leaving all user content outside the fence and custom hand-written instructions untouched),
///   including T3 Code provider config/shadow directories.
/// - Installs missing managed skills (`/sophie-distill`, `/sophie-codify`) without overwriting custom ones.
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

/// Appends or refreshes the fenced `<!-- sophie:start -->...<!-- sophie:end -->` snippet in global
/// instruction files for installed harnesses (including T3 Code provider directories).
/// Custom user content outside the fence—and hand-written `sophie` instructions without our fence—
/// are strictly preserved untouched.
pub fn configure_instructions_in_home(home: &Path, dry_run: bool) -> Vec<InstructionReport> {
    configure_instructions_impl(home, dry_run, false)
}

fn discover_t3_provider_instruction_targets(home: &Path) -> Vec<(String, bool, PathBuf)> {
    let mut targets = Vec::new();
    let providers_root = home.join(".t3/userdata/providers");
    let specs = [
        ("T3 Antigravity", "antigravity", "config", "GEMINI.md"),
        ("T3 Codex", "codex", "shadow", "AGENTS.md"),
    ];
    for (label, provider_dir, sub_dir, filename) in specs {
        let dir = providers_root.join(provider_dir);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut profiles: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join(sub_dir).is_dir())
            .collect();
        profiles.sort();
        for profile in profiles {
            targets.push((label.to_string(), true, profile.join(sub_dir).join(filename)));
        }
    }
    targets
}

fn find_fenced_block(content: &str) -> Option<(usize, usize)> {
    let start = content.find(INSTRUCTIONS_START)?;
    let search_from = start + INSTRUCTIONS_START.len();
    let rel_end = content[search_from..].find(INSTRUCTIONS_END)?;
    let end = search_from + rel_end + INSTRUCTIONS_END.len();
    Some((start, end))
}

fn configure_instructions_impl(
    home: &Path,
    dry_run: bool,
    probe_host_path: bool,
) -> Vec<InstructionReport> {
    let mut targets: Vec<(String, bool, PathBuf)> = vec![
        (
            "Claude Code".to_string(),
            home.join(".claude").is_dir()
                || home.join(".claude.json").is_file()
                || has_cli_binary(home, &["claude"], probe_host_path),
            home.join(".claude/CLAUDE.md"),
        ),
        (
            "Codex".to_string(),
            home.join(".codex").is_dir() || has_cli_binary(home, &["codex"], probe_host_path),
            home.join(".codex/AGENTS.md"),
        ),
        (
            "OpenCode".to_string(),
            home.join(".config/opencode").is_dir()
                || home.join(".local/share/opencode").is_dir()
                || has_cli_binary(home, &["opencode"], probe_host_path),
            home.join(".config/opencode/AGENTS.md"),
        ),
        (
            "Antigravity".to_string(),
            home.join(".gemini/config").is_dir()
                || home.join(".gemini/antigravity").is_dir()
                || home.join(".gemini/antigravity-cli").is_dir()
                || has_cli_binary(home, &["agy", "antigravity"], probe_host_path),
            home.join(".gemini/config/GEMINI.md"),
        ),
    ];
    targets.extend(discover_t3_provider_instruction_targets(home));

    let canonical_block = INSTRUCTIONS_BLOCK.trim_end();
    let mut seen_canonical: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    targets
        .into_iter()
        .map(|(harness, installed, file_path)| {
            let path_str = file_path.display().to_string();
            if !installed {
                return InstructionReport {
                    harness,
                    file_path: path_str,
                    state: HarnessState::NotInstalled,
                    detail: "not installed".to_string(),
                };
            }
            if let Ok(canon) = std::fs::canonicalize(&file_path)
                && !seen_canonical.insert(canon)
            {
                return InstructionReport {
                    harness,
                    file_path: path_str,
                    state: HarnessState::AlreadyConfigured,
                    detail: "linked to shared instructions (untouched)".to_string(),
                };
            }
            let existing = if file_path.is_file() {
                std::fs::read_to_string(&file_path).unwrap_or_default()
            } else {
                String::new()
            };

            if let Some((start, end)) = find_fenced_block(&existing) {
                if &existing[start..end] == canonical_block {
                    return InstructionReport {
                        harness,
                        file_path: path_str,
                        state: HarnessState::AlreadyConfigured,
                        detail: "up to date (untouched)".to_string(),
                    };
                }
                if dry_run {
                    return InstructionReport {
                        harness,
                        file_path: path_str,
                        state: HarnessState::WouldConfigure,
                        detail: "[dry-run] would update stale sophie instructions block"
                            .to_string(),
                    };
                }
                let mut updated =
                    String::with_capacity(existing.len() + canonical_block.len());
                updated.push_str(&existing[..start]);
                updated.push_str(canonical_block);
                updated.push_str(&existing[end..]);
                if let Err(e) = write_atomic(&file_path, updated.as_bytes()) {
                    return InstructionReport {
                        harness,
                        file_path: path_str,
                        state: HarnessState::InstalledUnconfigured,
                        detail: format!("failed updating instructions: {e}"),
                    };
                }
                if let Ok(canon) = std::fs::canonicalize(&file_path) {
                    seen_canonical.insert(canon);
                }
                return InstructionReport {
                    harness,
                    file_path: path_str,
                    state: HarnessState::Configured,
                    detail: "updated stale sophie instructions block".to_string(),
                };
            }

            if existing.contains(INSTRUCTIONS_START)
                || existing.contains("sophie_recall")
                || existing.contains("sophie recall")
            {
                return InstructionReport {
                    harness,
                    file_path: path_str,
                    state: HarnessState::AlreadyConfigured,
                    detail: "already mentions sophie (untouched)".to_string(),
                };
            }
            if dry_run {
                return InstructionReport {
                    harness,
                    file_path: path_str,
                    state: HarnessState::WouldConfigure,
                    detail: "[dry-run] would append sophie instructions".to_string(),
                };
            }
            if let Some(parent) = file_path.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                return InstructionReport {
                    harness,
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
                    harness,
                    file_path: path_str,
                    state: HarnessState::InstalledUnconfigured,
                    detail: format!("failed writing instructions: {e}"),
                };
            }
            if let Ok(canon) = std::fs::canonicalize(&file_path) {
                seen_canonical.insert(canon);
            }
            InstructionReport {
                harness,
                file_path: path_str,
                state: HarnessState::Configured,
                detail: "added sophie instructions snippet".to_string(),
            }
        })
        .collect()
}

/// Installs managed sophie skills (`/sophie-distill`, `/sophie-codify`) for installed harnesses
/// under `home` that do not already have them. Strictly additive: never overwrites existing skill files.
pub fn configure_skills_in_home(home: &Path, dry_run: bool) -> Vec<SkillReport> {
    configure_skills_impl(home, dry_run, false)
}

fn configure_skills_impl(
    home: &Path,
    dry_run: bool,
    probe_host_path: bool,
) -> Vec<SkillReport> {
    let harness_dirs = [
        (
            "Claude Code",
            home.join(".claude").is_dir()
                || home.join(".claude.json").is_file()
                || has_cli_binary(home, &["claude"], probe_host_path),
            home.join(".claude/skills"),
        ),
        (
            "Codex",
            home.join(".codex").is_dir() || has_cli_binary(home, &["codex"], probe_host_path),
            home.join(".codex/skills"),
        ),
        (
            "OpenCode",
            home.join(".config/opencode").is_dir()
                || home.join(".local/share/opencode").is_dir()
                || has_cli_binary(home, &["opencode"], probe_host_path),
            home.join(".config/opencode/skills"),
        ),
        (
            "Antigravity",
            home.join(".gemini/config").is_dir()
                || home.join(".gemini/antigravity").is_dir()
                || home.join(".gemini/antigravity-cli").is_dir()
                || has_cli_binary(home, &["agy", "antigravity"], probe_host_path),
            home.join(".gemini/config/skills"),
        ),
        (
            "Cursor",
            home.join(".cursor").is_dir(),
            home.join(".cursor/skills"),
        ),
    ];

    let mut reports = Vec::with_capacity(harness_dirs.len() * MANAGED_SKILLS.len());
    for (harness, installed, skills_dir) in harness_dirs {
        for (skill_name, skill_content) in MANAGED_SKILLS {
            let file_path = skills_dir.join(skill_name).join("SKILL.md");
            let path_str = file_path.display().to_string();
            if !installed {
                reports.push(SkillReport {
                    harness: harness.to_string(),
                    skill: skill_name.to_string(),
                    file_path: path_str,
                    state: HarnessState::NotInstalled,
                    detail: "not installed".to_string(),
                });
                continue;
            }
            if file_path.is_file() {
                reports.push(SkillReport {
                    harness: harness.to_string(),
                    skill: skill_name.to_string(),
                    file_path: path_str,
                    state: HarnessState::AlreadyConfigured,
                    detail: "already installed (untouched)".to_string(),
                });
                continue;
            }
            if dry_run {
                reports.push(SkillReport {
                    harness: harness.to_string(),
                    skill: skill_name.to_string(),
                    file_path: path_str,
                    state: HarnessState::WouldConfigure,
                    detail: format!("[dry-run] would install {skill_name} skill"),
                });
                continue;
            }
            if let Some(parent) = file_path.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                reports.push(SkillReport {
                    harness: harness.to_string(),
                    skill: skill_name.to_string(),
                    file_path: path_str,
                    state: HarnessState::InstalledUnconfigured,
                    detail: format!("failed creating skill dir: {e}"),
                });
                continue;
            }
            if let Err(e) = write_atomic(&file_path, skill_content.as_bytes()) {
                reports.push(SkillReport {
                    harness: harness.to_string(),
                    skill: skill_name.to_string(),
                    file_path: path_str,
                    state: HarnessState::InstalledUnconfigured,
                    detail: format!("failed writing skill: {e}"),
                });
                continue;
            }
            reports.push(SkillReport {
                harness: harness.to_string(),
                skill: skill_name.to_string(),
                file_path: path_str,
                state: HarnessState::Configured,
                detail: format!("installed {skill_name} skill"),
            });
        }
    }
    reports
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

        // Managed skills (`/sophie-distill`, `/sophie-codify`) are strictly additive and idempotent across all harnesses.
        let custom_cursor_skill = home.join(".cursor/skills/sophie-distill/SKILL.md");
        std::fs::create_dir_all(custom_cursor_skill.parent().unwrap()).unwrap();
        std::fs::write(&custom_cursor_skill, "# custom cursor distill skill\n").unwrap();

        let s1 = configure_skills_in_home(&home, false);
        assert_eq!(
            s1.iter()
                .find(|s| s.harness == "Claude Code" && s.skill == DISTILL_SKILL_NAME)
                .unwrap()
                .state,
            HarnessState::Configured
        );
        assert_eq!(
            s1.iter()
                .find(|s| s.harness == "Claude Code" && s.skill == CODIFY_SKILL_NAME)
                .unwrap()
                .state,
            HarnessState::Configured
        );
        assert_eq!(
            s1.iter()
                .find(|s| s.harness == "Codex" && s.skill == DISTILL_SKILL_NAME)
                .unwrap()
                .state,
            HarnessState::Configured
        );
        assert_eq!(
            s1.iter()
                .find(|s| s.harness == "OpenCode" && s.skill == CODIFY_SKILL_NAME)
                .unwrap()
                .state,
            HarnessState::Configured
        );
        assert_eq!(
            s1.iter()
                .find(|s| s.harness == "Antigravity" && s.skill == CODIFY_SKILL_NAME)
                .unwrap()
                .state,
            HarnessState::Configured
        );
        assert_eq!(
            s1.iter()
                .find(|s| s.harness == "Cursor" && s.skill == DISTILL_SKILL_NAME)
                .unwrap()
                .state,
            HarnessState::AlreadyConfigured
        );
        assert_eq!(
            s1.iter()
                .find(|s| s.harness == "Cursor" && s.skill == CODIFY_SKILL_NAME)
                .unwrap()
                .state,
            HarnessState::Configured
        );

        for skill in [DISTILL_SKILL_NAME, CODIFY_SKILL_NAME] {
            assert!(home.join(format!(".claude/skills/{skill}/SKILL.md")).is_file());
            assert!(home.join(format!(".codex/skills/{skill}/SKILL.md")).is_file());
            assert!(
                home.join(format!(".config/opencode/skills/{skill}/SKILL.md"))
                    .is_file()
            );
            assert!(
                home.join(format!(".gemini/config/skills/{skill}/SKILL.md"))
                    .is_file()
            );
            assert!(home.join(format!(".cursor/skills/{skill}/SKILL.md")).is_file());
        }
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

    #[test]
    fn instructions_refresh_stale_fenced_blocks_and_sync_t3_provider_dirs() {
        let home = std::env::temp_dir().join(format!(
            "sophie_init_instr_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        // 1. Stale fenced block in Claude Code surrounded by user content (must refresh in-place).
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let stale_claude = "# My Personal Rules\n\n\
            <!-- sophie:start -->\n\
            ## Old Sophie Block\n\
            - Old guidance\n\
            <!-- sophie:end -->\n\n\
            # Footer Notes\n";
        std::fs::write(home.join(".claude/CLAUDE.md"), stale_claude).unwrap();

        // 2. Hand-written custom sophie instructions in Codex WITHOUT markers (must remain untouched).
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let custom_codex = "# Custom Codex Rules\nUse `sophie_recall` when needed.\n";
        std::fs::write(home.join(".codex/AGENTS.md"), custom_codex).unwrap();

        // 3. T3 Code shadowed provider dirs (Antigravity config/ + Codex shadow/).
        let t3_agy_cfg = home.join(".t3/userdata/providers/antigravity/profile_abc/config");
        let t3_codex_shadow = home.join(".t3/userdata/providers/codex/codex_123/shadow");
        std::fs::create_dir_all(&t3_agy_cfg).unwrap();
        std::fs::create_dir_all(&t3_codex_shadow).unwrap();

        // Dry-run should report stale Claude block + missing T3 provider files without writing.
        let dry = configure_instructions_in_home(&home, true);
        let dry_claude = dry.iter().find(|i| i.harness == "Claude Code").unwrap();
        assert_eq!(dry_claude.state, HarnessState::WouldConfigure);
        assert!(dry_claude.detail.contains("stale"));
        assert_eq!(
            dry.iter().find(|i| i.harness == "Codex").unwrap().state,
            HarnessState::AlreadyConfigured
        );
        assert_eq!(
            dry.iter().find(|i| i.harness == "T3 Antigravity").unwrap().state,
            HarnessState::WouldConfigure
        );
        assert_eq!(
            dry.iter().find(|i| i.harness == "T3 Codex").unwrap().state,
            HarnessState::WouldConfigure
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".claude/CLAUDE.md")).unwrap(),
            stale_claude
        );

        // Real run updates stale block in-place, preserves surrounding user notes, leaves custom Codex untouched,
        // and writes both T3 provider instruction files.
        let applied = configure_instructions_in_home(&home, false);
        assert_eq!(
            applied.iter().find(|i| i.harness == "Claude Code").unwrap().state,
            HarnessState::Configured
        );
        assert_eq!(
            applied.iter().find(|i| i.harness == "Codex").unwrap().state,
            HarnessState::AlreadyConfigured
        );
        assert_eq!(
            applied.iter().find(|i| i.harness == "T3 Antigravity").unwrap().state,
            HarnessState::Configured
        );
        assert_eq!(
            applied.iter().find(|i| i.harness == "T3 Codex").unwrap().state,
            HarnessState::Configured
        );

        let updated_claude = std::fs::read_to_string(home.join(".claude/CLAUDE.md")).unwrap();
        assert!(updated_claude.starts_with("# My Personal Rules\n\n<!-- sophie:start -->"));
        assert!(updated_claude.contains("/sophie-distill"));
        assert!(updated_claude.contains("/sophie-codify"));
        assert!(updated_claude.ends_with("<!-- sophie:end -->\n\n# Footer Notes\n"));
        assert!(!updated_claude.contains("Old Sophie Block"));

        assert_eq!(
            std::fs::read_to_string(home.join(".codex/AGENTS.md")).unwrap(),
            custom_codex
        );
        assert!(
            std::fs::read_to_string(t3_agy_cfg.join("GEMINI.md"))
                .unwrap()
                .contains("/sophie-codify")
        );
        assert!(
            std::fs::read_to_string(t3_codex_shadow.join("AGENTS.md"))
                .unwrap()
                .contains("/sophie-distill")
        );

        // Second run is completely idempotent (`AlreadyConfigured`).
        let second = configure_instructions_in_home(&home, false);
        for name in ["Claude Code", "Codex", "T3 Antigravity", "T3 Codex"] {
            assert_eq!(
                second.iter().find(|i| i.harness == name).unwrap().state,
                HarnessState::AlreadyConfigured,
                "expected {name} to be idempotent on second run"
            );
        }

        // Symlinked T3 file pointing to ~/.gemini/config/GEMINI.md should be deduplicated and not clobbered.
        #[cfg(unix)]
        {
            std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
            let shared_gemini = home.join(".gemini/config/GEMINI.md");
            std::fs::write(
                &shared_gemini,
                "<!-- sophie:start -->\nold\n<!-- sophie:end -->\n",
            )
            .unwrap();
            let t3_symlink_cfg = home.join(".t3/userdata/providers/antigravity/profile_sym/config");
            std::fs::create_dir_all(&t3_symlink_cfg).unwrap();
            let link_path = t3_symlink_cfg.join("GEMINI.md");
            std::os::unix::fs::symlink(&shared_gemini, &link_path).unwrap();

            let sym_res = configure_instructions_in_home(&home, false);
            assert_eq!(
                sym_res.iter().find(|i| i.harness == "Antigravity").unwrap().state,
                HarnessState::Configured
            );
            assert!(
                link_path
                    .symlink_metadata()
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "symlink must not be replaced by atomic rename"
            );
            assert!(
                std::fs::read_to_string(&link_path)
                    .unwrap()
                    .contains("/sophie-codify")
            );
        }

        let _ = std::fs::remove_dir_all(&home);
    }
}
