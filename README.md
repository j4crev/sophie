# sophie

A single-binary, zero-API-key **engineering flywheel CLI & MCP server** built in Rust on top of `bebox` and `rodedb`.

`sophie` harvests human decisions, PR reviews, git commits, and local T3 Code session steers into a global `rodedb` database (with built-in BM25 full-text search) and serves them over HTTP and native Streamable HTTP `/mcp` so coding agents stop making the same mistakes twice—and progressively harden lessons into tests, scripts, CI checks, and skills.

## Core Design

- **3-tier memory hierarchy (L0 → L1 → L2):**
  - **L0 (Hot Cache):** Distilled zero-hop `lessons`, `dead_end`s, and `CODIFIED` guardrails ranked by path match, BM25 relevance, authority, helpfulness, and access frequency (`recall_count`).
  - **L1 (High-Scent Index):** Compact matching `raw_events` pointers returned alongside `sophie recall` so agents can drill down in one hop instead of giving up.
  - **L2 (Lossless Event Log):** All harvested PRs, git commits, and T3 Code session messages (`pending`, `processed`, and `archived`) searchable directly at query time via `sophie search` (BM25) and strictly read-only `sophie sql` (`SELECT`/`WITH`/`EXPLAIN` over `rodedb`).
- **Zero API keys in the binary:** Deterministic Rust handles all harvesting, deduplication, authority ordering, conflict hints, and BM25/SQL retrieval. Your existing coding agent (running in T3 Code on your subscription) does the thinking—distilling zero-hop invariants, writing tests/scripts/CI/skills, and calling `sophie_learn` / `sophie_codify`.
- **Single binary (`sophie`):** Embeds `bebox-runtime` (`features = ["sql"]`, zero Wasm/JS deps) with `rodedb` and native `/mcp`. Running any CLI command automatically starts `sophie serve` on `127.0.0.1:47291` if it isn't already running, or point `--url` at a remote `sophie serve` instance.
- **Explicit Truth Precedence:**
  1. **PR descriptions & human review comments** (`authority = 1`) — trump conflicting session brainstorms.
  2. **All git commits** (`authority = 2`) — including `chore`, `fix`, `refactor`, `revert`, etc.
  3. **Local T3 Code session messages & steers** (`authority = 3`) — harvested read-only and losslessly from `~/.t3/userdata/statev2.sqlite` across every provider (Antigravity, Claude Code, Codex). Steers surface in `pending`; other messages archive into L2 for query-time search.
- **Self-contained memory:** Lessons store distilled text, path globs, authority, supersession links, dead-ends, helpful/harmful votes, recall frequency, and optional durable git/PR references—never fragile links to deletable local T3 thread IDs.

## Quick Start

```sh
cargo build --profile dist

# Harvest PRs, git commits, and T3 Code sessions for a repo
# (automatically starts `sophie serve` on 127.0.0.1:47291)
sophie harvest --repo /path/to/repo

# Recall L0 lessons + L1 raw-event scent pointers for files you're about to edit
sophie recall "wal recovery" --repo /path/to/repo --path src/wal.rs

# Search the L2 lossless event log (PRs, commits, and all session messages)
sophie search "SIEVE cache eviction" --repo /path/to/repo

# Run strictly read-only SQL (with rodedb FULLTEXT BM25) directly over the event log
sophie sql "SELECT id, source_kind, title FROM raw_events WHERE search_text MATCH 'raft compaction' LIMIT 10"

# Inspect pending signals (ordered PR > commit > session, with conflict hints)
sophie pending --repo /path/to/repo

# Save a distilled zero-hop lesson or dead-end
sophie learn \
  --repo owner/repo \
  --kind rule \
  --authority 1 \
  --path "src/wal*.rs" \
  --title "Always test WAL recovery with SimDir" \
  --body "Use SimDir crash-recovery tests for every WAL format change."

# Mark a lesson as hardened into a permanent repo guardrail
sophie codify les_... --kind test --path tests/wal_recovery.rs

# View codification ratio and flywheel metrics
sophie status
```

## Native MCP Endpoint

When `sophie serve` is running (default `http://127.0.0.1:47291`), connect any MCP client to:

```text
http://127.0.0.1:47291/mcp
```

Exposed tools:
- `sophie_recall` (L0 hot lessons + L1 raw-event scent pointers)
- `sophie_search` (L2 BM25 search across all `raw_events`)
- `sophie_sql` (L2 strictly read-only `SELECT`/`WITH`/`EXPLAIN` over `rodedb`)
- `sophie_pending`
- `sophie_learn`
- `sophie_codify`
- `sophie_supersede`
- `sophie_feedback`
- `sophie_status`
- **Ephemeral CoW Branches (`bebox` v0.7.0 `[branches.mcp]`):** `branch_create`, `branch_call` (single or batched), `branch_diff`, `branch_rm` — fork `rodedb` in microseconds to dry-run speculative retro passes or isolate per-worktree memory without touching main.

## Wiring into T3 Code & `AGENTS.md`

1. **T3 Code Project Script (`runOnSettle: true`, `async: true`):**
   ```sh
   sophie harvest --repo .
   ```
2. **Minimal `AGENTS.md` snippet:**
   ```markdown
   - Before modifying unfamiliar subsystems, call `sophie_recall` (or run `sophie recall --path <file>`) to check repo rules and known dead-ends.
   - When turning human feedback or PR reviews into permanent guardrails (tests, scripts, CI checks, or skills), record them with `sophie_learn` and `sophie_codify`.
   ```
