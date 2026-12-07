# sophie

`sophie` is a single-binary, zero-API-key **engineering flywheel CLI and MCP server** written in Rust on top of [`bebox`](https://github.com/j4crev/bebox) and [`rodedb`](https://github.com/j4crev/rodedb).

Every PR review, git commit, and human steer in your coding-agent sessions becomes searchable institutional memory—so your agents stop repeating the same mistakes and progressively harden fixes into tests, scripts, CI checks, and skills.

## The basics

- **Zero API keys in the binary:** `sophie` never calls LLM APIs directly or asks for API keys, but your agents could use tokens for some sophie actions. Everything it runs automatically in the background (harvesting, TTL decay, indexing, and search) is pure deterministic Rust at zero token cost. All LLM work—both lightweight in-session tool calls (`recall`, `learn`, `codify`, `feedback`) and opt-in workflows (`/sophie-distill`, `/sophie-codify`, `sophie distill`)—runs inside your existing coding agent using whatever subscription or provider you already authenticate with.
- **One global binary, zero per-repo dependencies:** Install `sophie` once on your `PATH`. It embeds `bebox` and `rodedb` in a single binary (auto-starting a lightweight local server on `127.0.0.1:47291` on demand, or running persistently via `systemd` / `launchd`) with one global store partitioned by repository plus cross-repo `global` rules.
- **Truth precedence built in:** PR descriptions and human review comments (`authority 1`) automatically trump conflicting git commits (`authority 2`) and earlier session brainstorms (`authority 3`), with explicit conflict hints whenever they overlap on the same branch or files.
- **Three-tier memory (L0 → L1 → L2):** Instead of lossy ingest-time summarization, `sophie` keeps a lossless event log you can query directly with BM25 and SQL, paired with a hot cache of zero-hop guardrails and dead-ends.
- **Safe dry-run sandboxes:** Powered by `bebox` Ephemeral CoW Branches, agents can fork `sophie`'s database in microseconds over MCP, test speculative distillation passes in a single batched call, inspect the exact diff, and discard without touching main.

## How it works

```text
  GitHub PRs & Reviews (A1)   All Git Commits (A2)   Agent Sessions (A3)
             │                         │                       │
             └─────────────────────────┼───────────────────────┘
                                       ▼
                sophie harvest (pure Rust, watermarked, $0 ingest)
                                       │
                                       ▼
          ┌────────────────────────────────────────────────────────┐
          │   sophie serve  (single binary: bebox + rodedb + /mcp) │
          │                                                        │
          │  L0 · Hot Cache    Distilled rules, dead-ends &        │
          │       (zero hops)  CODIFIED guardrails (path-scoped,   │
          │                    ranked by BM25, authority & usage)  │
          │                                                        │
          │  L1 · Scent Index  Compact matching raw-event pointers │
          │       (one hop)    returned alongside every `recall`   │
          │                                                        │
          │  L2 · Event Log    Lossless PRs, commits & session     │
          │       (unlimited)  history queried via `search` / `sql`│
          └────────────────────────────────────────────────────────┘
                      ▲                             ▲
                      │ CLI (`sophie ...`)          │ MCP (Streamable HTTP `/mcp`)
                      ▼                             ▼
        Your coding agents (Claude Code, Codex, Antigravity, OpenCode, T3 Code...)
            • recall before editing   • learn zero-hop rules & dead-ends
            • search / sql deep history • codify fixes into tests/CI/scripts
```

1. **Harvest without losing context:** `sophie harvest` incrementally pulls PR descriptions/reviews (via `gh`), all git commits (including `chore`, `fix`, `refactor`, and `revert`), and local coding-agent session history (auto-detecting **Claude Code**, **Codex**, **Antigravity**, **OpenCode**, **Cursor**, and **T3 Code** whenever present—all optional). Likely steers enter the `pending` queue; all other substantive messages archive directly into L2 so nothing is thrown away at ingest time.
2. **Recall at the right altitude:** Before editing unfamiliar or sensitive code, an agent calls `sophie_recall`. It immediately gets **L0** path-scoped rules, `dead_end`s, and `CODIFIED` guardrails *plus* **L1** high-scent pointers into raw history. If it needs exact verbatim context, it drills straight into **L2** with `sophie_search` (BM25) or read-only `sophie_sql`.
3. **Compound into hard guardrails:** When an agent turns a recurring pitfall into a regression test, repo script, CI check, or skill, `sophie_codify` records the artifact path and commit SHA so you can track your real **codification ratio**—how much feedback became permanent code instead of soft prompt prose.

See [docs/architecture.md](docs/architecture.md) for the full schema, ranking model, read-only SQL guardrails, and Ephemeral CoW Branch workflow.

## Quick start

### 1. Install and initialize

```sh
# Install prebuilt binary (Linux/macOS)
curl -fsSL https://raw.githubusercontent.com/j4crev/sophie/main/install.sh | sh

# Or build from source
cargo build --profile dist
install -m 755 target/dist/sophie ~/.local/bin/sophie

# One-command setup: install user service and register MCP in detected coding agents
sophie init
```

`sophie init` is idempotent and safe to re-run anytime—if you install a new coding agent later, running `sophie init` again registers the new harness, installs missing skills (`/sophie-distill`, `/sophie-codify`), and refreshes any stale `<!-- sophie:start -->...<!-- sophie:end -->` instruction blocks in place (including T3 Code provider directories) while leaving your custom rules and already-configured MCP entries untouched. Repositories are auto-discovered from your coding agents (and any repo you query with `sophie`), or you can add a workspace folder explicitly with `sophie watch add <dir>`. Run `sophie doctor` anytime to verify your setup, or `sophie upgrade` to update to the latest release and restart the service.

### 2. Harvest existing repositories

```sh
# Auto-discover & harvest all tracked repos, local agent workspaces, and watched folders
# Only grabs the last 14 days worth of data or 50 commits (whichever is reached first) after an initial install
sophie harvest --all
```

### 3. Let agents distill pending signals (skill & scheduled runs)

Harvested PR reviews, high-signal commits, and session steers enter `pending` automatically (stale A3 steers and A2 commits losslessly auto-archive into L2 after 14/30 days so the queue never bloats). You never have to triage them by hand:

- **In-session with `/sophie-distill` & `/sophie-codify`:** `sophie init` installs both skills in your detected coding agents (Claude Code, Codex, OpenCode, Antigravity, Cursor, plus T3 Code via symlinked skills). Whenever `sophie_recall` spots matching pending signals or a growing backlog, your agent will quietly mention it at the end of a turn—say `"yes"` or run `/sophie-distill` to distill durable L0 rules and dismiss noise, and run `/sophie-codify` whenever you want an agent to harden top active lessons into regression tests, scripts, or CI checks.
- **On-demand or scheduled with `sophie distill` (uses your existing agent subscription—no separate API keys):** `sophie distill` checks cheap Rust gates first (cooldown, lossless TTL decay, pending count) and only spawns your already-authenticated local agent CLI (`claude`, `codex`, `opencode`, or `agy`) when there's enough signal to distill. `sophie serve` never triggers distillation on its own—agent usage only happens when you run `/sophie-distill`, `sophie distill`, or a schedule you configure (use `--model` to pick a lighter tier, or `--runner print` to emit the prompt without spawning a CLI):

```sh
# Preview gates, runner command, and prompt without calling an agent
sophie distill --all --dry-run

# Run once right now using your auto-detected local agent CLI
sophie distill --all
```

**Quick scheduled-task setup (nightly, runs only if ≥10 pending or ≥2 PR reviews, max once/24h):**

- **T3 Code:** create a daily scheduled task that runs `/sophie-distill` (or calls `sophie_pending` and distills any pending clusters).
- **Cron (`crontab -e`):**
  ```cron
  0 3 * * * $HOME/.local/bin/sophie distill --all --harvest --if-pending 10 --if-pr-pending 2 --cooldown-hours 24
  ```
- **Linux (`systemd --user` timer):** create `~/.config/systemd/user/sophie-distill.service` (`ExecStart=%h/.local/bin/sophie distill --all --harvest --if-pending 10 --if-pr-pending 2 --cooldown-hours 24`) and `~/.config/systemd/user/sophie-distill.timer` (`OnCalendar=daily`, `Persistent=true`), then `systemctl --user enable --now sophie-distill.timer`.
- **macOS (`launchd`):** add a `StartCalendarInterval` agent in `~/Library/LaunchAgents/` running the same `sophie distill --all --harvest ...` command.

## Connecting to MCP clients

`sophie` exposes all tools natively over Streamable HTTP at `http://127.0.0.1:47291/mcp` (MCP `2025-03-26`, `2025-06-18`, `2025-11-25`, and `2026-07-28`) for any standard MCP client (Claude Code, Codex, Antigravity, OpenCode, T3 Code, Cursor)—registered automatically by `sophie init`:

- **Memory & Flywheel tools:** `sophie_recall`, `sophie_search`, `sophie_sql`, `sophie_pending`, `sophie_learn`, `sophie_codify`, `sophie_supersede`, `sophie_feedback`, `sophie_status`, `sophie_metrics`
- **Ephemeral CoW Branch tools:** `branch_create`, `branch_call` (single or batched), `branch_diff`, `branch_rm`

## Documentation

- **[CLI & MCP Reference](docs/reference.md)** — Every `sophie` command, flag, environment variable, and MCP tool—what it does and when to use it.
- **[Architecture](docs/architecture.md)** — Single-binary `bebox` + `rodedb` design, 3-tier L0/L1/L2 memory hierarchy, truth precedence, schema, read-only SQL guardrails, and Ephemeral CoW Branches.

## License

Licensed under the [MIT License](LICENSE).
