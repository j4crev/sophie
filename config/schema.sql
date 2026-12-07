-- Declarative rodedb [sql] schema for `sophie`.
-- Global store partitioned by `repo_id` (or `scope = 'global'`).

CREATE TABLE IF NOT EXISTS repos (
    id TEXT PRIMARY KEY,
    root_path TEXT NOT NULL,
    remote_url TEXT NOT NULL,
    updated_at INT NOT NULL
);

CREATE TABLE IF NOT EXISTS watched_dirs (
    path TEXT PRIMARY KEY,
    created_at INT NOT NULL
);

CREATE TABLE IF NOT EXISTS watermarks (
    key TEXT PRIMARY KEY,
    cursor TEXT NOT NULL,
    updated_at INT NOT NULL
);

-- Harvested raw signals (PR descriptions/reviews > git commits > agent session steers).
-- Self-contained text snippets; never depends on ephemeral local session/thread IDs.
CREATE TABLE IF NOT EXISTS raw_events (
    id TEXT PRIMARY KEY,
    repo_id TEXT NOT NULL,
    source_kind TEXT NOT NULL,
    authority INT NOT NULL,
    signal_kind TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    search_text TEXT NOT NULL,
    branch TEXT NOT NULL,
    durable_ref TEXT NOT NULL,
    paths JSON NOT NULL,
    status TEXT NOT NULL,
    occurred_at INT NOT NULL,
    ingested_at INT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_raw_events_repo_status
    ON raw_events (repo_id ASC, status ASC, authority ASC, occurred_at DESC);
CREATE FULLTEXT INDEX IF NOT EXISTS idx_raw_events_fts
    ON raw_events (search_text);

-- Distilled, self-contained lessons and dead-ends with authority, supersession,
-- path scoping, codification tracking, and helpful/harmful decay signals.
CREATE TABLE IF NOT EXISTS lessons (
    id TEXT PRIMARY KEY,
    scope TEXT NOT NULL,
    repo_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    authority INT NOT NULL,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    search_text TEXT NOT NULL,
    paths JSON NOT NULL,
    durable_ref TEXT NOT NULL,
    status TEXT NOT NULL,
    superseded_by TEXT NOT NULL,
    codified_kind TEXT NOT NULL,
    codified_path TEXT NOT NULL,
    codified_commit TEXT NOT NULL,
    helpful_count INT NOT NULL,
    harmful_count INT NOT NULL,
    created_at INT NOT NULL,
    updated_at INT NOT NULL,
    recall_count INT NOT NULL DEFAULT 0,
    last_recalled_at INT NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_lessons_repo_status
    ON lessons (repo_id ASC, status ASC, authority ASC);
CREATE INDEX IF NOT EXISTS idx_lessons_scope_status
    ON lessons (scope ASC, status ASC, authority ASC);
CREATE FULLTEXT INDEX IF NOT EXISTS idx_lessons_fts
    ON lessons (search_text);

-- Lightweight query telemetry recorded only on actual tool/CLI invocations (never while idle).
CREATE TABLE IF NOT EXISTS tool_events (
    id TEXT PRIMARY KEY,
    tool TEXT NOT NULL,
    repo_id TEXT NOT NULL,
    query TEXT NOT NULL,
    paths JSON NOT NULL,
    l0_hits INT NOT NULL,
    l1_hits INT NOT NULL,
    l2_hits INT NOT NULL,
    response_bytes INT NOT NULL,
    latency_us INT NOT NULL,
    created_at INT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_tool_events_created
    ON tool_events (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_tool_events_tool
    ON tool_events (tool ASC, created_at DESC);
