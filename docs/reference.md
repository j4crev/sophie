# `sophie` CLI & MCP Reference

Complete reference for every `sophie` command, flag, environment variable, and MCP tool—what each option does, its default, and when you'd want to use it.

Run `sophie --help` or `sophie <command> --help` for built-in usage output.

---

## Table of Contents

- [Conventions & Environment Variables](#conventions--environment-variables)
- [Global Flags](#global-flags)
- **Setup, Diagnostics & Lifecycle**
  - [`sophie init`](#sophie-init)
  - [`sophie service`](#sophie-service)
  - [`sophie watch`](#sophie-watch)
  - [`sophie doctor`](#sophie-doctor)
  - [`sophie upgrade`](#sophie-upgrade)
- **Server & MCP**
  - [`sophie serve`](#sophie-serve)
- **Harvesting & Triage**
  - [`sophie harvest`](#sophie-harvest)
  - [`sophie pending`](#sophie-pending)
- **Querying Memory (L0 → L1 → L2)**
  - [`sophie recall`](#sophie-recall)
  - [`sophie search`](#sophie-search)
  - [`sophie sql`](#sophie-sql)
- **Recording, Hardening & Maintenance**
  - [`sophie learn`](#sophie-learn)
  - [`sophie codify`](#sophie-codify)
  - [`sophie supersede`](#sophie-supersede)
  - [`sophie feedback`](#sophie-feedback)
  - [`sophie status`](#sophie-status)
  - [`sophie metrics`](#sophie-metrics)
  - [`sophie eval`](#sophie-eval)
- [MCP Tool Mapping (including CoW Branches)](#mcp-tool-mapping-including-cow-branches)

---

## Conventions & Environment Variables

- **Auto-starting local server:** Every client command (`harvest`, `watch`, `recall`, `search`, `sql`, `pending`, `learn`, `codify`, `supersede`, `feedback`, `status`, `metrics`, `eval`, and `mcp`) pings `<url>/health`. If `--url` points to `127.0.0.1` or `localhost` and `sophie serve` isn't running, `sophie` spawns it detached in the background automatically unless `--no-autostart` is passed. Remote `--url` targets are never auto-started (`sophie doctor` is strictly read-only and never auto-starts).
- **Repository resolution (`--repo`):** When omitted, most commands detect the git repository from the current working directory and derive its canonical slug (`owner/repo` from `origin`, or `local/<dirname>` if no remote exists). Passing a local git path resolves its slug and auto-registers the repo for background harvesting; passing a slug like `owner/repo` directly queries that repo from anywhere.
- **Path matching (`--path` / `-p`):** Repeatable. Supports exact repo-relative paths (`src/wal.rs`), directory prefixes (`src/wal`), and globs (`src/wal*.rs`, `consensus/src/**`, `.github/workflows/*.yml`).
- **Authority tiers (`--authority`):** Lower numbers win on conflict: `0` = `manual`, `1` = `pr` (PR descriptions & human review comments), `2` = `git_commit`, `3` = `session` (local coding-agent session steers/messages).
- **Machine-readable output (`--json`):** Available on all client commands for scripting and agent consumption.

### Environment Variables

| Variable | Default | Description |
| :--- | :--- | :--- |
| `SOPHIE_URL` | `http://127.0.0.1:47291` | Default server base URL (`--url`). Set this to point a laptop CLI at a remote/shared `sophie serve` host. |
| `SOPHIE_DATA_DIR` | `$XDG_DATA_HOME/sophie` or `~/.local/share/sophie` | Directory for the global `rodedb` database (`--data-dir`). |
| `SOPHIE_HARVEST_INTERVAL_SECS` | `900` | Background auto-harvest sweep interval in seconds for `sophie serve` (`0` disables). |
| `SOPHIE_WATCH_DIRS` | *(unset)* | Comma-separated repo or parent workspace directories to scan for git repos during background sweeps or `sophie harvest --all`. |
| `SOPHIE_INSTALL_DIR` | current binary dir / `~/.local/bin` | Destination directory used by `install.sh` and `sophie upgrade`. |
| `CLAUDE_PROJECTS_DIR` | `~/.claude/projects` | Override directory for Claude Code JSONL transcripts (auto-detected if present). |
| `CODEX_SESSIONS_DIR` | `~/.codex/sessions` | Override directory for Codex CLI JSONL rollouts (auto-detected if present). |
| `ANTIGRAVITY_BRAIN_DIR` | `~/.gemini/antigravity/brain`, `~/.gemini/antigravity-cli/brain` | Override directory for Antigravity conversation brain transcripts (auto-detected if present). |
| `OPENCODE_DB` | `~/.local/share/opencode/opencode.db` | Override path to OpenCode's SQLite database (auto-detected if present). |
| `CURSOR_USER_DIR` | `~/.config/Cursor/User`, `~/Library/Application Support/Cursor/User`, `%APPDATA%/Cursor/User` | Override path to Cursor IDE's `User` storage directory (`workspaceStorage` / `globalStorage/state.vscdb`, auto-detected if present). |
| `CURSOR_PROJECTS_DIR` | `~/.cursor/projects` | Override directory for Cursor agent JSONL transcripts (auto-detected if present). |
| `T3_STATE_DB` | `~/.t3/userdata/statev2.sqlite` | Override path to T3 Code's local SQLite state database (auto-detected if present). |
| `RUST_LOG` | `info` | Log filter used by `sophie serve` (e.g., `RUST_LOG=debug sophie serve`). |

---

## Global Flags

Accepted before or after any subcommand.

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--url <URL>` | string | `http://127.0.0.1:47291` (`SOPHIE_URL`) | Base URL of the `sophie` HTTP + `/mcp` server. |
| `--data-dir <PATH>` | path | `~/.local/share/sophie` (`SOPHIE_DATA_DIR`) | Directory storing the global `rodedb` database (`<dir>/sql`). Used by `serve` and local auto-start. |
| `--no-autostart` | bool | `false` | Fail immediately if the server isn't reachable instead of spawning a background `sophie serve` process. Useful in CI or when managing `sophie.service` strictly via `systemd`. |

---

## `sophie init`

One-command, idempotent local setup. Safe to run multiple times: if you install a new coding agent later, re-running `sophie init` registers only the newly detected harness and leaves every already-configured harness, service unit, and instruction file untouched.

```sh
# Preview what init will configure without modifying anything
sophie init --dry-run

# Install user service, register MCP in detected harnesses, and watch ~/code
sophie init --watch ~/code

# Register MCP only (skip user service and global instruction snippets)
sophie init --no-service --no-instructions
```

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--listen <ADDR>` | string | `127.0.0.1:47291` | Listen address written into a newly created user service unit and used to build the `/mcp` URL registered in detected harnesses. |
| `--watch <PATH>` | path | *(none)* | Repeatable repo or parent workspace directory to persist in `watched_dirs` and harvest immediately. |
| `--no-service` | bool | `false` | Skip installing/starting the persistent user service. |
| `--no-mcp` | bool | `false` | Skip registering `sophie`'s `/mcp` endpoint in detected harness configs. |
| `--no-instructions` | bool | `false` | Skip appending global agent instruction snippets (`CLAUDE.md` / `AGENTS.md` / `GEMINI.md`). |
| `--dry-run` | bool | `false` | Preview all actions without modifying any files or services. |
| `--json` | bool | `false` | Print machine-readable JSON report. |

---

## `sophie service`

Manages the persistent user service (`systemd --user` on Linux at `~/.config/systemd/user/sophie.service`, `launchd` on macOS at `~/Library/LaunchAgents/dev.sophie.server.plist`).

```sh
sophie service install            # install & start (never overwrites existing unit unless --force)
sophie service install --dry-run  # preview unit path without modifying anything
sophie service status             # check installed/enabled/active state
sophie service restart            # restart background daemon
sophie service uninstall          # stop, disable, and remove unit file
```

`install` accepts `--listen <ADDR>` (default `127.0.0.1:47291`), `--force`, `--dry-run`, and `--json`; `uninstall` accepts `--dry-run` and `--json`; `restart` and `status` accept `--json`.

---

## `sophie watch`

Manages persisted workspace or repository directories stored in `sophie`'s `watched_dirs` table. `sophie serve` and `sophie harvest --all` automatically include every persisted watched directory (scanning 1 level deep if a path is a parent workspace folder).

```sh
sophie watch add ~/code           # persist ~/code and run an immediate harvest sweep
sophie watch add ~/code --no-harvest
sophie watch list                 # show persisted watched directories
sophie watch remove ~/code        # stop watching ~/code
```

All subcommands accept `--json`.

---

## `sophie doctor`

Read-only diagnostic check covering server reachability and version, user service state, MCP registration status across all 6 supported harnesses, auto-detected local session stores and watermark counts, `gh` CLI auth status, watched directories, store disk size, and flywheel stats.

```sh
sophie doctor
sophie doctor --json
```

---

## `sophie upgrade`

Checks for or installs a newer `sophie` release from GitHub Releases (verifying SHA-256 and optional build attestation via `install.sh`), and automatically restarts the installed user service afterwards.

```sh
sophie upgrade --check            # check if a newer release is available
sophie upgrade                    # upgrade to latest release + restart service
sophie upgrade --version v0.2.0   # install a specific tag
sophie upgrade --from-source      # build & install via `cargo install --git`
```

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--version <TAG>` | string | latest | Specific release tag (e.g., `v0.2.0`). |
| `--install-dir <DIR>` | path | current binary dir / `~/.local/bin` | Destination directory for the upgraded binary (`SOPHIE_INSTALL_DIR`). |
| `--check` | bool | `false` | Only check whether a newer release exists. |
| `--from-source` | bool | `false` | Install from GitHub source with `cargo install --git`. |
| `--verify <MODE>` | string | `auto` | Build attestation verification mode (`auto`, `1`, or `0`). |
| `--force` | bool | `false` | Reinstall even if the target version is already installed. |
| `--no-restart` | bool | `false` | Skip restarting the installed user service after upgrading. |

---

## `sophie serve`

Runs the embedded `bebox` HTTP + native Streamable HTTP `/mcp` server over the global `rodedb` store, with built-in periodic background harvesting.

**Why use it:** Run persistently via `systemd --user` or `launchd` so MCP clients always find `sophie` running with warm caches and fresh history. Every `--harvest-interval` seconds (default 15 minutes), `sophie serve` automatically discovers git repositories from previously tracked `repos`, installed coding-agent workspaces (Claude Code, Codex, Antigravity, OpenCode, T3 Code), and any `--watch` directories, harvesting only new signals since saved watermarks (zero DB writes when idle).

```sh
# Default local daemon (auto-harvests every 15m)
sophie serve

# Also watch a workspace directory for new git repos
sophie serve --watch ~/code --harvest-interval 600

# Remote/shared server with background local harvesting disabled
sophie serve --listen 127.0.0.1:48000 --data-dir /srv/sophie --harvest-interval 0
```

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--listen <ADDR>` | string | `127.0.0.1:47291` | TCP `host:port` to bind for HTTP (`/v1/*`, `/health`) and native `/mcp`. |
| `--harvest-interval <SECS>` | integer | `900` (`SOPHIE_HARVEST_INTERVAL_SECS`) | Background harvest sweep interval in seconds. Set to `0` to disable automatic background harvesting. |
| `--watch <PATH>` | path | *(none)* (`SOPHIE_WATCH_DIRS`) | Repeatable repo path or parent workspace directory to scan (1 level deep) for git repos. |

---

## `sophie harvest`

Deterministically sweeps new signals from GitHub PRs/reviews (via `gh`), all git commits, and local coding-agent session logs (auto-detecting Claude Code, Codex, Antigravity, OpenCode, and T3 Code when installed) into `raw_events`. Incremental via saved watermarks—zero LLM calls and zero API keys.

**Why use it:** Run manually anytime to pull fresh commits/PRs/sessions immediately, backfill deeper history with `--full`, or sweep every discovered repository with `--all`. (When `sophie serve` is running with its default `--harvest-interval`, incremental harvesting also happens automatically in the background.)

```sh
# Incremental harvest of the current repo (all sources)
sophie harvest

# Auto-discover & harvest all tracked repos, local agent workspaces, and watched dirs
sophie harvest --all

# Harvest a specific repo
sophie harvest --repo /path/to/repo

# Backfill deeper history ignoring saved watermarks (e.g., first setup or after a parser upgrade)
sophie harvest --repo /path/to/repo --full --limit 200

# Offline mode: git + local agent sessions only, skip GitHub API calls
sophie harvest --no-pr
```

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--repo <PATH>` | path | `.` | Path inside the target git repository to harvest (ignored when `--all` is set). |
| `--all` | bool | `false` | Auto-discover and harvest all tracked `repos`, local agent workspaces, and `--watch` directories. |
| `--watch <PATH>` | path | *(none)* (`SOPHIE_WATCH_DIRS`) | Repeatable repo path or parent workspace directory to include with `--all`. |
| `--no-git` | bool | `false` | Skip git commit harvesting. |
| `--no-pr` | bool | `false` | Skip GitHub PR description & review harvesting (`gh`). Useful offline or for local-only repos. |
| `--no-sessions` | bool | `false` | Skip local coding-agent session log harvesting (Claude Code, Codex, Antigravity, OpenCode, T3 Code). Useful in CI. |
| `--limit <N>` | integer | `50` | Maximum items fetched per source in a single run. |
| `--full` | bool | `false` | Ignore saved watermarks and re-scan the latest `--limit` items per source (existing event statuses like `processed`/`dismissed` are preserved). |
| `--json` | bool | `false` | Print structured JSON summary (`repo`, `result`, `notes`). |

---

## `sophie pending`

Lists uncodified harvested signals (`status = 'pending'`) ordered by truth precedence (**Authority 1 PRs → Authority 2 git commits → Authority 3 session steers**), along with automatic **conflict hints** whenever a PR overlaps a session steer's branch or file paths. Conflict hints cross-check the full pending PR/session set for the scoped repo(s), so `--limit`, `--offset`, or `--source` never hides an overlap for events on the returned page.

**Why use it:** Starting point for a manual or scheduled retro pass—lets you or an agent triage what's worth distilling into L0 `lessons` or hardening into tests/CI/scripts, and dismiss low-signal noise.

```sh
# Review pending items for the current repo
sophie pending

# Page across all tracked repos
sophie pending --all --limit 80 --offset 0

# Focus only on high-authority PR review comments (still emits PR-vs-session conflict hints)
sophie pending --all --source pr_review
```

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--repo <PATH\|ID>` | string | current dir | Filter to a specific repo path or canonical ID (`owner/repo`). |
| `--all` | bool | `false` | Show pending events across all tracked repositories. |
| `--source <KIND>` | string | none | Filter by `pr_description`, `pr_review`, `git_commit`, or `session_steer`. |
| `--limit <N>` | integer | `40` | Maximum pending events to return (capped at 200). |
| `--offset <N>` | integer | `0` | Row offset for paginating through pending events. |
| `--json` | bool | `false` | Print machine-readable JSON (`events`, `total_pending`, `offset`, `conflict_hints`, `precedence_rule`). |

---

## `sophie recall`

Retrieves **L0** active/codified `lessons` and `dead_end`s (automatically excluding `superseded` and `dismissed` entries), ranked by BM25 relevance, file path match, authority, net helpfulness votes, and recall frequency—alongside **L1** high-scent pointers into matching `raw_events`.

**Why use it:** Run right before editing unfamiliar or sensitive subsystems. All arguments are optional: pass a keyword query when you know the topic, `--path` when you want file-scoped warnings for *unknown unknowns* you wouldn't know to search for, or neither for a repo overview.

```sh
# Top lessons for the current repo + global rules
sophie recall

# Keyword search (BM25) + L1 raw-event scent
sophie recall "wal recovery"

# Unknown-unknowns check for specific file(s) before editing
sophie recall --path .github/workflows/release.yml
sophie recall "raft compaction" --repo j4crev/dimedb -p consensus/src/node.rs

# L0 lessons only (no L1 raw-event scent pointers)
sophie recall "unsafe" --scent-limit 0
```

| Arg / Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `[QUERY]` | string | none | Optional keyword query searched against `lessons` and L1 `raw_events` via `rodedb` BM25. |
| `--repo <PATH\|ID>` | string | current dir | Scope recall to a repo path or canonical ID (`owner/repo`). |
| `--all` | bool | `false` | Recall across every tracked repository instead of scoping to one repo. |
| `-p, --path <PATH>` | string (repeatable) | `[]` | Repo-relative file path(s) being edited or investigated. Strongly boosts matching path/glob lessons, demotes unrelated path-scoped lessons, and surfaces L1 scent for events touching those files. |
| `--no-global` | bool | `false` | Exclude `scope = 'global'` cross-repo lessons. |
| `--no-codified` | bool | `false` | Show only uncodified `active` lessons (useful when looking for pitfalls that still need tests/CI). |
| `--limit <N>` | integer | `15` | Maximum L0 lessons to return (capped at 100). |
| `--scent-limit <N>` | integer | `5` | Maximum L1 raw-event scent pointers to include alongside lessons (`0` disables, capped at 25). |
| `--json` | bool | `false` | Print machine-readable JSON (`lessons`, `total_matched`, `related_events`). |

---

## `sophie search`

Full-text BM25 + metadata search directly across the **L2** lossless `raw_events` log (PR descriptions/reviews, all git commits, and *all* harvested local agent session messages—including `pending`, `processed`, and `archived` non-steer messages).

**Why use it:** When L0 `recall` doesn't have the full detail—or when an L1 scent pointer catches your eye—use `search` to retrieve verbatim historical context without waiting for anything to be distilled into a lesson.

```sh
# Search all history in the current repo
sophie search "SIEVE eviction"

# Search across all repos for past PR reviews mentioning auth
sophie search "admin token" --all --source pr_review

# Find historical events touching a specific file
sophie search --repo j4crev/dimedb -p consensus/src/node.rs
```

| Arg / Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `[QUERY]` | string | none | Keyword query searched via `rodedb` BM25 over title, body, and paths. |
| `--repo <PATH\|ID>` | string | current dir | Scope search to a repo path or canonical ID. |
| `--all` | bool | `false` | Search across all repositories. |
| `--source <KIND>` | string | none | Filter by `pr_description`, `pr_review`, `git_commit`, `session_steer`, or `session_message`. |
| `-p, --path <PATH>` | string (repeatable) | `[]` | Boost/filter events that touched the given file path(s). |
| `--include-dismissed` | bool | `false` | Include events previously marked `dismissed`. |
| `--limit <N>` | integer | `20` | Maximum events to return (capped at 100). |
| `--json` | bool | `false` | Print machine-readable JSON (`events`, `total_matched`). |

---

## `sophie sql`

Runs a strictly read-only SQL query (`SELECT`, `WITH`, or `EXPLAIN`) directly over `sophie`'s `rodedb` store. Supports full `rodedb` SQL including `GROUP BY`, joins, JSONB operators, `WHERE search_text MATCH '...'`, and `BM25(search_text, '...')`.

**Why use it:** Gives frontier models and power users arbitrary ad-hoc analytics, timeline reconstruction, and multi-condition queries over the lossless L2 event log and L0 lessons—with hard read-only guardrails rejecting any writes, DDL, or chained statements.

```sh
# Breakdown of harvested events by source and status
sophie sql "SELECT source_kind, status, COUNT(*) AS n FROM raw_events GROUP BY source_kind, status ORDER BY n DESC"

# BM25 full-text query with date/repo filtering
sophie sql "SELECT id, repo_id, title, BM25(search_text, 'raft snapshot') AS score
            FROM raw_events
            WHERE search_text MATCH 'raft snapshot'
            ORDER BY score DESC LIMIT 10"

# Inspect hottest L0 lessons by recall count
sophie sql "SELECT id, title, recall_count, status FROM lessons ORDER BY recall_count DESC LIMIT 10" --json
```

**Available tables:**
- `raw_events(id, repo_id, source_kind, authority, signal_kind, title, body, search_text, branch, durable_ref, paths, status, occurred_at, ingested_at)`
- `lessons(id, scope, repo_id, kind, authority, title, body, search_text, paths, durable_ref, status, superseded_by, codified_kind, codified_path, codified_commit, helpful_count, harmful_count, created_at, updated_at, recall_count, last_recalled_at)`
- `repos(id, root_path, remote_url, updated_at)`
- `watched_dirs(path, created_at)`
- `watermarks(key, cursor, updated_at)`
- `tool_events(id, tool, repo_id, query, paths, l0_hits, l1_hits, latency_ms, response_bytes, created_at)`

| Arg / Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `<SQL>` | string (required) | — | Single read-only SQL statement (`SELECT`, `WITH`, or `EXPLAIN`). Write/DDL keywords and multi-statement `;` chains are rejected with HTTP 400. |
| `--max-rows <N>` | integer | `100` | Maximum rows returned (hard cap `500`; sets `truncated: true` if exceeded). |
| `--json` | bool | `false` | Print structured JSON (`rows`, `row_count`, `truncated`). |

---

## `sophie learn`

Saves a distilled, self-contained L0 lesson or `dead_end` (idempotent on `(scope, repo, kind, title)`). Can atomically mark consumed pending events as `processed` and retire conflicting older lessons via `--supersedes`.

**Why use it:** Call in real time whenever you hit a subtle pitfall, establish an architectural rule, rule out a `dead_end`, or distill a PR decision during a retro. Keep L0 crisp—save zero-hop invariants rather than routine summaries that already live in L2.

```sh
# Repo-scoped rule backed by a PR decision, consuming raw events
sophie learn \
  --repo j4crev/rodedb \
  --kind rule \
  --authority 1 \
  --path "src/engine.rs" --path "src/store.rs" \
  --ref "https://github.com/j4crev/rodedb/pull/4" \
  --consume pr_5adbcb9c589f17c8 \
  --title "rodedb CoW branches must share refcounted StoreSnapshot pins" \
  --body "Pin StoreSnapshot via SnapshotTracker::pin/unpin, layer writes in the 3-way overlay, and never fsync WAL."

# Global cross-repo rule overriding an older lesson
sophie learn --global --kind rule --authority 1 \
  --path ".github/workflows/*.yml" \
  --supersedes les_old1234567890 \
  --title "Never reference secrets.* directly in GitHub Actions step-level if:" \
  --body "Pass the secret check through env: in an earlier step and gate downstream steps on step outputs."
```

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--title <TEXT>` | string (required) | — | Short imperative headline (also part of the deterministic lesson ID hash). |
| `--body <TEXT>` | string (required) | — | Self-contained actionable guidance, rationale, or failure mode. |
| `--repo <PATH\|ID>` | string | current dir | Target repo path or canonical ID (ignored when `--global` is set). |
| `--global` | bool | `false` | Store as a cross-repo lesson (`scope = 'global'`), recalled across every repository. |
| `--kind <KIND>` | enum | `rule` | Memory type: `rule`, `dead_end`, `decision`, or `pitfall`. |
| `--authority <0..3>` | integer | `0` | Truth tier: `0` = manual, `1` = PR review/desc, `2` = git commit, `3` = session steer. On update of an existing lesson, higher authority (lower number) is preserved. |
| `-p, --path <GLOB>` | string (repeatable) | `[]` | Repo-relative file path(s) or glob pattern(s) this lesson applies to. |
| `--ref <REF>` | string | `""` | Optional durable PR URL or git commit SHA (never store ephemeral local session/thread IDs). |
| `--consume <EVENT_ID>` | string (repeatable) | `[]` | Mark the specified pending `raw_events` IDs as `processed` atomically. |
| `--supersedes <LESSON_ID>` | string (repeatable) | `[]` | Mark older conflicting lesson ID(s) as `superseded` pointing to this lesson. |
| `--json` | bool | `false` | Print machine-readable JSON (`lesson`, `consumed_events`, `superseded_lessons`). |

---

## `sophie codify`

Marks an L0 lesson as permanently hardened (`status = 'codified'`) and records the durable repo artifact that enforces it.

**Why use it:** Tracks the core flywheel goal—turning soft prose rules into deterministic code (`test`, `script`, `ci`, `skill`, or `doc`) so errors become structurally impossible and `sophie status` reflects your real codification ratio.

```sh
sophie codify les_269e508a824afe2d \
  --kind ci \
  --path .github/workflows/release.yml \
  --commit 83122fd9ab28efe5ded3d439f29e4cd159e70386
```

| Arg / Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `<LESSON_ID>` | string (required) | — | Lesson ID (`les_...`) to mark codified. |
| `--kind <KIND>` | enum (required) | — | Guardrail kind: `test`, `script`, `ci`, `skill`, or `doc`. |
| `--path <PATH>` | string (required) | — | Repo-relative path to the test, script, CI workflow, skill, or doc file. |
| `--commit <SHA>` | string | `""` | Optional commit SHA where the guardrail landed. |
| `--json` | bool | `false` | Print machine-readable JSON (`lesson`). |

---

## `sophie supersede`

Retires an older or conflicting lesson (`status = 'superseded'`, `superseded_by = <new_id>`) so it is immediately excluded from future `sophie recall` calls.

**Why use it:** When a later PR decision or architecture change invalidates an earlier lesson and you didn't pass `--supersedes` during `sophie learn`.

```sh
sophie supersede les_old_brainstorm les_winning_pr_decision
```

| Arg / Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `<OLD_LESSON_ID>` | string (required) | — | Lesson ID being retired. |
| `<NEW_LESSON_ID>` | string (required) | — | Winning replacement lesson ID. |
| `--json` | bool | `false` | Print machine-readable JSON (`old_lesson_id`, `new_lesson_id`, `updated`). |

---

## `sophie feedback`

Records `helpful`, `harmful`, or `dismiss` feedback on a lesson, or dismisses noisy pending `raw_events`.

**Why use it:** Keeps L0 memory sharp over time—helpful votes boost proven lessons in `recall`, harmful votes demote misleading ones (weighted `-2×`), and `dismiss` removes obsolete lessons or low-signal pending events from retros.

```sh
# Upvote a lesson that saved you from a bug
sophie feedback --lesson les_269e508a824afe2d --vote helpful

# Downvote a misleading lesson
sophie feedback --lesson les_abc123 --vote harmful

# Dismiss noisy pending events during a retro
sophie feedback --vote dismiss --event t3_111 --event t3_222
```

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--vote <VOTE>` | enum (required) | — | `helpful` (increments `helpful_count`), `harmful` (increments `harmful_count`), or `dismiss` (sets status to `dismissed`). |
| `--lesson <LESSON_ID>` | string | none | Lesson ID to rate or dismiss. |
| `--event <EVENT_ID>` | string (repeatable) | `[]` | Pending `raw_events` ID(s) to mark `dismissed` (applied when `--vote dismiss`). |
| `--json` | bool | `false` | Print machine-readable JSON (`lesson_updated`, `events_dismissed`). |

---

## `sophie status`

Shows global or per-repo flywheel metrics: tracked repositories, harvested & pending events, active/codified/dead-end/superseded lessons, and overall **codification ratio** (`codified / (active + codified)`).

**Why use it:** Quick health check of `sophie serve` and progress check on how much of your engineering memory has been hardened into permanent code/CI guardrails.

```sh
# Global metrics across all repos
sophie status --all

# Metrics for a single repository
sophie status --repo j4crev/rodedb
```

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--repo <PATH\|ID>` | string | none | Filter metrics to a specific repo path or canonical ID. |
| `--all` | bool | `false` | Explicitly show global metrics across all repositories. |
| `--json` | bool | `false` | Print machine-readable JSON (`StatusResponse`). |

---

## `sophie metrics`

Shows live telemetry and longitudinal ROI metrics from `tool_events`, `lessons`, and `raw_events`: tool call counts, `recall` L0 and L0+L1 hit rates, p50/p95 latency, average response bytes and estimated tokens per recall, recent zero-hit recalls, lesson utilization and codification ratio, weekly human steer-ratio trend (`session_steer / (session_steer + session_message)`), and a repeat-mistake detector flagging steers or PR reviews that occurred *after* an L0 lesson was saved and touched overlapping file paths.

Telemetry is recorded only on real CLI/MCP invocations (internal queries, background harvest sweeps, and `sophie eval` pass `record_metrics: false` to preserve zero idle writes).

```sh
# 30-day telemetry & ROI across all repos
sophie metrics

# All-time metrics for a single repository
sophie metrics --repo j4crev/rodedb --days 0
```

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--repo <PATH\|ID>` | string | none | Filter telemetry and trends to a specific repo path or canonical ID. |
| `--all` | bool | `false` | Explicitly show metrics across all repositories. |
| `--days <N>` | integer | `30` | Lookback window in days for `tool_events` and weekly trends (`0` = all time). |
| `--json` | bool | `false` | Print machine-readable JSON (`MetricsResponse`). |

---

## `sophie eval`

Runs a deterministic, zero-LLM-cost retrieval quality and optional scale benchmark against your live `sophie` store without polluting telemetry or `lessons.recall_count`:

- **L0 Path-Only ("unknown unknowns"):** Materializes each lesson's path/glob patterns into concrete probe paths and measures Recall@1, Recall@3, MRR, latency, and estimated token cost.
- **L0 Keyword-Only (BM25):** Extracts distinctive body terms from each lesson and measures BM25 ranking quality.
- **L0 Hybrid (Path + Keyword):** Combines concrete path probes with distinctive query terms.
- **Supersession integrity:** Verifies superseded lessons never leak into `recall` results and checks whether winning lessons surface.
- **Abstention / noise probe:** Queries an unrelated phrase + unrelated path to check false-positive behavior.
- **L2 Search precision:** Samples `raw_events` across `source_kind`s and measures Recall@1, Recall@5, MRR, and latency.
- **Synthetic scale benchmark (`--scale <N>`):** Spins up an isolated ephemeral `sophie` server in a temp directory, ingests `N` synthetic events + lessons, and measures ingest throughput and L0/L2 query p50/p95 latency without touching your live store.

```sh
# Evaluate retrieval quality across all live repos
sophie eval

# Evaluate a single repo + run an isolated 5,000-event synthetic scale test
sophie eval --repo j4crev/rodedb --scale 5000
```

| Flag | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `--repo <PATH\|ID>` | string | none | Scope live corpus evaluation to a single repository. |
| `--all` | bool | `false` | Explicitly evaluate across all repositories. |
| `--scale <N>` | integer | none | Run an additional isolated synthetic scale benchmark with `N` generated `raw_events`. |
| `--json` | bool | `false` | Print machine-readable JSON (`EvalReport`). |

---

## MCP Tool Mapping (including CoW Branches)

Every query and write command is exposed natively over `bebox`'s Streamable HTTP `/mcp` endpoint (supporting MCP `2025-03-26`, `2025-06-18`, `2025-11-25`, and `2026-07-28`), along with 4 Ephemeral CoW Branch tools from `bebox`:

| MCP Tool | Equivalent CLI | Read-Only | Key MCP Parameters | Purpose |
| :--- | :--- | :---: | :--- | :--- |
| `sophie_recall` | `sophie recall` | Yes | `repo`, `query`, `paths`, `include_global`, `include_codified`, `limit`, `scent_limit` | L0 hot lessons + L1 raw-event scent pointers |
| `sophie_search` | `sophie search` | Yes | `query`, `repo`, `source_kind`, `paths`, `include_dismissed`, `limit` | L2 BM25 search across all `raw_events` |
| `sophie_sql` | `sophie sql` | Yes | `sql` (req), `max_rows` | L2 strictly read-only SQL over `rodedb` |
| `sophie_pending` | `sophie pending` | Yes | `repo`, `source_kind`, `limit`, `offset` | Uncodified pending queue + PR-vs-session conflict hints |
| `sophie_learn` | `sophie learn` | No | `title` (req), `body` (req), `repo`, `scope`, `kind`, `authority`, `paths`, `durable_ref`, `consume_event_ids`, `supersedes` | Save L0 rule / `dead_end`, consume events, supersede old lessons |
| `sophie_codify` | `sophie codify` | No | `lesson_id` (req), `kind` (req), `path` (req), `commit` | Mark lesson hardened (`test`, `script`, `ci`, `skill`, `doc`) |
| `sophie_supersede` | `sophie supersede` | No | `old_lesson_id` (req), `new_lesson_id` (req) | Retire an older lesson in favor of a higher-authority one |
| `sophie_feedback` | `sophie feedback` | No | `vote` (req), `lesson_id`, `event_ids` | Vote `helpful`/`harmful` or `dismiss` lessons/events |
| `sophie_status` | `sophie status` | Yes | `repo` | Global or per-repo flywheel metrics & codification ratio |
| `sophie_metrics` | `sophie metrics` | Yes | `repo`, `days` | Live telemetry, recall hit rates, latency/token cost, steer trend & repeat-mistake alerts |
| `branch_create` | — | No | `count`, `from_branch`, `ttl_secs`, `outbound` | Fork 1+ isolated CoW branches over `rodedb` in microseconds |
| `branch_call` | — | No | `branch_id` (req), `branch_token` (req), `tool`/`arguments` or `calls` (max 64) | Execute a single inner MCP tool or an ordered sequential batch inside a branch |
| `branch_diff` | — | Yes | `branch_id` (req), `branch_token` (req) | Inspect structured `[sql]` row puts/deletes produced inside a branch |
| `branch_rm` | — | No | `branch_id` (req), `branch_token` (req) | Destroy an ephemeral branch and release its snapshot pins immediately |

> **CLI vs. MCP parameter names:** MCP inputs are validated strictly against JSON Schema ([config/bebox.toml](../config/bebox.toml)). In particular, `sophie_learn` takes `consume_event_ids` (CLI `--consume`) and `durable_ref` (CLI `--ref`), `sophie_feedback` takes `event_ids` (CLI `--event`) and `lesson_id` (CLI `--lesson`), and `branch_call` batches are capped at `max_batch_calls = 64` (branches are ephemeral dry-run sandboxes and cannot be merged back into main).
