# sophie

`sophie` is a single-binary, zero-API-key **engineering flywheel CLI and MCP server** written in Rust on top of [`bebox`](https://github.com/j4crev/bebox) and [`rodedb`](https://github.com/j4crev/rodedb).

Every PR review, git commit, and human steer in your coding-agent sessions becomes searchable institutional memory—so your agents stop repeating the same mistakes and progressively harden fixes into tests, scripts, CI checks, and skills.

## The basics

- **Zero API keys in the binary:** `sophie` never calls an LLM or asks for API tokens. Deterministic Rust handles harvesting, deduplication, authority ordering, BM25 full-text indexing, and read-only SQL. Your coding agent (on whatever subscription or provider you already use) handles reasoning, distillation, and codification.
- **One global binary, zero per-repo dependencies:** Install `sophie` once on your `PATH`. It embeds `bebox` and `rodedb` in a single binary (auto-starting a lightweight local server on `127.0.0.1:47291` on demand, or running persistently via `systemd`) with one global store partitioned by repository plus cross-repo `global` rules.
- **Truth precedence built in:** PR descriptions and human review comments (`authority 1`) automatically trump conflicting git commits (`authority 2`) and earlier session brainstorms (`authority 3`), with explicit conflict hints whenever they overlap on the same branch or files.
- **Three-tier memory (L0 → L1 → L2):** Instead of lossy ingest-time summarization, `sophie` keeps a lossless event log you can query directly with BM25 and SQL, paired with a hot cache of zero-hop guardrails and dead-ends.
- **Safe dry-run sandboxes:** Powered by `bebox` Ephemeral CoW Branches, agents can fork `sophie`'s database in microseconds over MCP, test speculative retro passes in a single batched call, inspect the exact diff, and discard without touching main.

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
                      │ CLI (`sophie ...`)          │ MCP (`sophie mcp` / `/mcp`)
                      ▼                             ▼
        Your coding agents (Claude Code, Codex, Antigravity, OpenCode, T3 Code...)
            • recall before editing   • learn zero-hop rules & dead-ends
            • search / sql deep history • codify fixes into tests/CI/scripts
```

1. **Harvest without losing context:** `sophie harvest` incrementally pulls PR descriptions/reviews (via `gh`), all git commits (including `chore`, `fix`, `refactor`, and `revert`), and local coding-agent session history (auto-detecting **Claude Code**, **Codex**, **Antigravity**, **OpenCode**, and **T3 Code** whenever present—all optional). Likely steers enter the `pending` retro queue; all other substantive messages archive directly into L2 so nothing is thrown away at ingest time.
2. **Recall at the right altitude:** Before editing unfamiliar or sensitive code, an agent calls `sophie_recall`. It immediately gets **L0** path-scoped rules, `dead_end`s, and `CODIFIED` guardrails *plus* **L1** high-scent pointers into raw history. If it needs exact verbatim context, it drills straight into **L2** with `sophie_search` (BM25) or read-only `sophie_sql`.
3. **Compound into hard guardrails:** When an agent turns a recurring pitfall into a regression test, repo script, CI check, or skill, `sophie_codify` records the artifact path and commit SHA so you can track your real **codification ratio**—how much feedback became permanent code instead of soft prompt prose.

See [docs/architecture.md](docs/architecture.md) for the full schema, ranking model, read-only SQL guardrails, and Ephemeral CoW Branch workflow.

## Quick start

### 1. Build and install

```sh
cargo build --profile dist
install -m 755 target/dist/sophie ~/.local/bin/sophie
```

### 2. Harvest a repository

Running any CLI command automatically starts `sophie serve` in the background on `127.0.0.1:47291` if it isn't already running (data lives in `~/.local/share/sophie` by default):

```sh
# Pull PRs/reviews, all git commits, and local agent sessions incrementally
sophie harvest --repo /path/to/repo

# Or auto-discover & harvest all tracked repos, local agent workspaces, and watched folders
sophie harvest --all

# Recall L0 lessons + L1 raw-event scent (all arguments are optional)
sophie recall "wal recovery"
sophie recall --path src/wal.rs   # optional: boost lessons & scent tied to specific file(s)

# Search the L2 lossless event log via BM25
sophie search "raft compaction" --all

# Query rodedb directly with strictly read-only SQL (supports BM25 / MATCH)
sophie sql "SELECT id, source_kind, title FROM raw_events WHERE search_text MATCH 'compaction' LIMIT 10"
```

### 3. Record lessons and track codification

```sh
# Inspect uncodified pending signals (ordered PR > commit > session, with conflict hints)
sophie pending --repo /path/to/repo

# Save a self-contained zero-hop rule or dead-end
sophie learn \
  --repo owner/repo \
  --kind rule \
  --authority 1 \
  --path "src/wal*.rs" \
  --title "Always test WAL recovery with SimDir" \
  --body "Use SimDir crash-recovery tests for every WAL format change."

# Mark the lesson hardened once backed by a test, script, CI check, or skill
sophie codify les_... --kind test --path tests/wal_recovery.rs

# Check flywheel metrics and codification ratio
sophie status --all
```

## Connecting to MCP clients

`sophie` exposes all tools natively over Streamable HTTP at `http://127.0.0.1:47291/mcp` (MCP `2026-07-28`) **and** includes a built-in `sophie mcp` stdio bridge for any standard MCP client (Claude Code, Codex, Antigravity, OpenCode, T3 Code, Cursor):

- **Memory & Flywheel tools:** `sophie_recall`, `sophie_search`, `sophie_sql`, `sophie_pending`, `sophie_learn`, `sophie_codify`, `sophie_supersede`, `sophie_feedback`, `sophie_status`
- **Ephemeral CoW Branch tools:** `branch_create`, `branch_call` (single or batched), `branch_diff`, `branch_rm`

**Recommended local setup:**
1. Run `sophie serve` as a persistent user service (`systemd --user` / `launchd`). It automatically discovers and incrementally harvests all tracked repositories, local agent workspaces (Claude Code, Codex, Antigravity, OpenCode, T3 Code), and any `--watch` directories every 15 minutes (`--harvest-interval 0` disables)—no cron or custom editor hooks required.
2. Register `sophie mcp` as an MCP server in your agent harness (e.g., `command: "sophie"`, `args: ["mcp"]`).
3. Optionally pass `--watch <path>` (or set `SOPHIE_WATCH_DIRS`) on `sophie serve`—or run `sophie harvest --repo <path>` once per repo so `sophie` keeps it updated automatically.

## Documentation

- **[CLI & MCP Reference](docs/reference.md)** — Every `sophie` command, flag, environment variable, and MCP tool—what it does and when to use it.
- **[Architecture](docs/architecture.md)** — Single-binary `bebox` + `rodedb` design, 3-tier L0/L1/L2 memory hierarchy, truth precedence, schema, read-only SQL guardrails, and Ephemeral CoW Branches.

## License

Licensed under the [MIT License](LICENSE).
