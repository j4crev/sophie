# Architecture

`sophie` is designed around two core principles:

1. **The bitter lesson for agent memory:** [ref](https://hatchery.build/blog/the-bitter-lesson-for-agent-memory) Don't burn LLM calls doing lossy fact extraction at ingest time. Store an immutable, lossless SQL + full-text event log (`L2`), expose compact pointers (`L1`), and reserve curated memory (`L0`) for zero-hop invariants, dead-ends, and hardened code guardrails. sophie was already doing some of this, but appreciate the article for making it better!
2. **One binary, strict internal boundary:** `sophie` ships as a single Rust executable combining deterministic local harvesters with an embedded [`bebox`](https://github.com/j4crev/bebox) + [`rodedb`](https://github.com/j4crev/rodedb) server—keeping the CLI client and embedded server decoupled over plain HTTP and MCP.

---

## Process & Runtime Model

```text
  sophie harvest / recall / search / sql / learn     MCP clients (Claude, Codex, Antigravity, OpenCode, T3)
                        │                                            │
                        │ HTTP JSON (/v1/*)                          │ Streamable HTTP (`/mcp`)
                        │ (auto-starts local `serve` if down)        │ (MCP 2025-xx & 2026-07-28)
                        ▼                                            ▼
  ┌───────────────────────────────────────────────────────────────────────────┐
  │  sophie serve  (bebox-runtime, SQL-only: features = ["sql"])              │
  │                                                                           │
  │  • Embedded Cartridge (`config/bebox.toml` + `config/schema.sql`)         │
  │  • Tier 2 Native Rust Handlers (`src/handlers.rs`, ~50 ns dispatch)       │
  │  • Background Auto-Harvester (15m interval, zero DB writes when idle)     │
  │  • Native Streamable HTTP `/mcp` + `[branches.mcp]` CoW Branches          │
  │  • Single-owner global `rodedb` store (`~/.local/share/sophie/sql`)       │
  │    with wait-free MVCC reads, ACID SSI writes & CoW BM25 FULLTEXT indexes │
  └───────────────────────────────────────────────────────────────────────────┘
```

---

## Three-Tier Memory Hierarchy (L0 → L1 → L2)

| Tier | Table / Surface | Hop Cost | Purpose |
| :--- | :--- | :---: | :--- |
| **L0 — Hot Cache** | `lessons` (`sophie recall`) | **0–1 hop** | High-leverage rules, pitfalls, `dead_end`s, and `CODIFIED` guardrails scoped by repo/global and file globs. Sized and ranked by path match, BM25 relevance, authority, net helpfulness votes, and access frequency (`recall_count`). |
| **L1 — High-Scent Index** | `related_events` returned inside `sophie recall` | **1 hop** | Compact pointers (`id`, `source_kind`, `authority`, `title`, `paths`, `durable_ref`, `snippet`) into matching `raw_events` across all statuses (`pending`, `processed`, `archived`). Tells an agent *where* to look without flooding context. |
| **L2 — Lossless Event Log** | `raw_events` (`sophie search`, `sophie sql`) | **1–2 hops** | Complete verbatim history of harvested PR descriptions/reviews, git commits, and local coding-agent session messages—queried dynamically at query time via BM25 or read-only SQL. |

### Why keep L0 when L2 exists?
Raw event logs scale with model intelligence when an agent *knows* to search for something, but L0 solves two things raw logs cannot:
1. **Unknown unknowns (zero-hop warnings):** Stopping an agent from tripping on a subtle invariant or retrying a known `dead_end` before it touches a file.
2. **Hardening into code (`sophie codify`):** Tracking which lessons have graduated from soft memory into deterministic repo guardrails (`test`, `script`, `ci`, `skill`, `doc`).

---

## Truth Precedence & Conflict Hints

Every raw event and distilled lesson carries an explicit numeric `authority` tier (lower wins):

| Authority | Source | Role |
| :---: | :--- | :--- |
| **0** | `manual` | Explicit user-authored rules or global conventions |
| **1** | `pr_description`, `pr_review` | **Highest harvested truth** — final merged decisions and human code-review feedback |
| **2** | `git_commit` | All commits (`feat`, `fix`, `chore`, `refactor`, `revert`, `docs`, `test`, etc.) |
| **3** | `session_steer`, `session_message` | Lowest authority — rich *why* and friction, superseded whenever contradicted by a PR |

- **`pending` ordering, episode clusters, decay & conflict hints:** `sophie pending` orders unprocessed events by `authority ASC, occurred_at DESC`, supports `limit`/`offset` pagination alongside `total_pending`, groups related events on the same repo + non-default branch, durable ref, or file paths into cohesive `clusters`, and cross-checks Authority-1 PR events against Authority-3 session steers across the full pending set for the scoped repo(s). Whenever they share a non-default branch or overlap on file paths, `sophie` emits an explicit `ConflictHint` reminding the agent to prefer the PR decision over earlier session brainstorming—even when paginated or filtered by `source_kind`. To keep the queue fresh for `$0`, `sophie serve` (and `sophie pending --decay` / `sophie distill`) losslessly archives untouched Authority-3 `session_steer` signals after 14 days and non-`revert` Authority-2 commits after 30 days (`status = 'archived'`, remaining 100% searchable in L2), while keeping Authority-1 PR decisions and `revert` commits sticky.
- **Zero-friction agent distillation & codification (`pending_hint`, `/sophie-distill`, `/sophie-codify`, `sophie distill`):** `sophie_recall` attaches a compact `pending_hint` whenever matching pending signals appear in L1 scent or when a repo's backlog crosses threshold (gated by an in-memory 4-hour per-repo cooldown, zero DB writes). `sophie init` installs both `/sophie-distill` (pending triage) and `/sophie-codify` (hardening active lessons into tests, scripts, or CI checks) across detected harnesses, refreshes fenced global instruction blocks (including T3 Code provider directories), and `sophie distill` provides a threshold- and cooldown-gated runner that invokes your already-authenticated local agent CLI (`claude`, `codex`, `opencode`, `agy`) or emits a prompt (`--runner print`) for scheduled tasks—still with zero API keys in `sophie`.
- **Supersession:** `sophie learn --supersedes <old_id>` or `sophie supersede <old_id> <new_id>` retires older lessons (`status = 'superseded'`), immediately excluding them from `sophie recall`.
- **Self-contained memory:** Lessons never depend on ephemeral local session or thread IDs (which disappear when threads are pruned or when moving machines). They store self-contained text plus optional durable git commit SHAs or PR URLs.

---

## Deterministic Harvesters (`src/harvest/`)

All harvesters are 100% deterministic, zero-LLM, and **watermarked** in the `watermarks` table so repeat runs only fetch deltas. When a source has **no saved watermark yet** (first harvest of a repo or `--full`), `sophie` strictly caps the lookback to the **last 14 days** and routes all backfilled events straight to `status = 'archived'` (searchable in L2 without flooding `pending`); subsequent incremental runs route new high-signal events to `pending` normally:

1. **GitHub PRs & reviews (`github.rs`):** Queries `gh pr list` and `gh api repos/{owner}/{repo}/pulls/{num}/comments` for PR descriptions, top-level reviews, issue comments, and file-scoped inline review comments. Filters out bot PRs/comments (`dependabot`, `renovate`, `github-actions`, `*[bot]`) and trivial one-word approvals (`LGTM`, `+1`).
2. **All Git commits (`git.rs`):** Walks `watermark..HEAD` (`--no-merges --name-only`) capturing commit subjects, bodies, touched paths, and signal classification (`revert`, `fix`, `chore`, `refactor`, `perf`, `test`, `docs`, `feat`, `commit`). High-signal commits (`revert`, `fix`, `perf`, `refactor`) enter `status = 'pending'`; routine commits (`feat`, `chore`, `docs`, `test`, `commit`) archive directly into L2 (`status = 'archived'`) so they stay searchable without bloating the pending queue.
3. **Local coding-agent sessions (`src/harvest/sessions/`):** Auto-detects whichever harnesses are installed locally (all optional, strictly read-only):
   - **Claude Code (`claude.rs`):** `~/.claude/projects/*/*.jsonl`
   - **Codex CLI (`codex.rs`):** `~/.codex/sessions/**/*.jsonl`
   - **Antigravity (`antigravity.rs`):** `~/.gemini/antigravity/brain` and `~/.gemini/antigravity-cli/brain` (`transcript.jsonl`)
   - **OpenCode (`opencode.rs`):** `~/.local/share/opencode/opencode.db` (both legacy `session`/`message`/`part` and v2 `session_v2`/`session_message`/`session_part` schemas)
   - **Cursor (`cursor.rs`):** Cursor IDE `workspaceStorage`/`globalStorage/state.vscdb` (`composerData` + `bubbleId` + legacy `aichat`) and `~/.cursor/projects/*/agent-transcripts/**/*.jsonl`
   - **T3 Code (`t3.rs`):** `~/.t3/userdata/statev2.sqlite`
   - Shared pipeline strips harness wrapper tags, ignores automated wakeup/system messages, maps multi-folder workspaces cleanly to the target repository, and extracts only repo-relative paths.
   - **Lossless split:** Messages matching steer heuristics enter `status = 'pending'` (`session_steer`); all other substantive messages enter `status = 'archived'` (`session_message`) so they stay out of `pending` while remaining searchable in L2.

---

## Storage Schema (`config/schema.sql`)

Stored in a single global `rodedb` database (`~/.local/share/sophie/sql`) with online additive DDL evolution on startup:

- **`repos`:** Tracked repositories (`id`, `root_path`, `remote_url`, `updated_at`).
- **`watched_dirs`:** Persisted repository or parent workspace directories (`path`, `created_at`) managed via `sophie watch` and scanned automatically by background sweeps.
- **`watermarks`:** Per-source incremental cursors (`git:<repo>`, `gh_pr:<repo>`, `claude:<repo>`, `codex:<repo>`, `antigravity:<repo>`, `opencode:<repo>`, `cursor:<repo>`, `t3:<repo>`).
- **`raw_events`:** Harvested L2 event log with composite index `(repo_id, status, authority, occurred_at DESC)` and `FULLTEXT` BM25 index on `search_text`.
- **`lessons`:** L0 distilled rules and `dead_end`s with repo/scope indexes, `FULLTEXT` BM25 index on `search_text`, `superseded_by`, `codified_{kind,path,commit}`, `helpful_count`/`harmful_count`, and `recall_count`/`last_recalled_at`.

### L0 Recall Scoring (`src/handlers.rs`)
`sophie recall` combines:
- `rodedb` `BM25(search_text, $query)` relevance (with substring fallback)
- Surgical path matching (`exact file` > `glob/prefix` > `same parent directory`, with penalty for unrelated path-scoped rules)
- Authority tier weight (`manual` > `pr` > `git_commit` > `session`)
- Net helpfulness votes (`helpful_count - 2 * harmful_count`)
- Codified & `dead_end` boosts + logarithmic access-frequency hotness (`ln_1p(recall_count)`)

---

## Read-Only SQL Guardrails (`sophie_sql`)

`sophie sql` / `sophie_sql` lets frontier models run ad-hoc SQL (including `WHERE search_text MATCH '...'` and `BM25(...)`) directly over `rodedb`. Before execution, `validate_readonly_sql` (`src/types.rs`) lexes the query outside string literals and comments to enforce:
- Single statement only (rejects chained `;` statements)
- Must begin with `SELECT`, `WITH`, or `EXPLAIN`
- Rejects all write/DDL/transaction keywords (`INSERT`, `UPDATE`, `DELETE`, `DROP`, `ALTER`, `CREATE`, `TRUNCATE`, `REPLACE`, `BEGIN`, `COMMIT`, `ROLLBACK`, etc.)
- Clamps output to `max_rows` (default `100`, hard cap `500`) to protect agent context windows

---

## MCP Transport & Ephemeral CoW Branches

- **Native `/mcp` (`bebox`):** Serves stateless Streamable HTTP MCP (`2025-03-26`, `2025-06-18`, `2025-11-25`, and `2026-07-28`) directly with JSON Schema validation on every tool. `sophie init` registers this endpoint directly in detected harnesses.
- **Ephemeral CoW Branches (`[branches.mcp]`):** Enabled with `allow_cartridge = false`, `default_outbound = "block"`, and `max_batch_calls = 64`. Agents can call `branch_create`, run a multi-step speculative distillation (`sophie_learn` + `sophie_codify` + `sophie_recall`) in one batched `branch_call`, inspect `branch_diff`, and clean up with `branch_rm`—leaving main's `rodedb` store completely untouched.
