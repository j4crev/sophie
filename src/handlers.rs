use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use bebox_abi::{BoxHost, HandlerRequest, HandlerResponse};
use bebox_runtime::BeboxEngine;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::harvest::{resolve_repo_meta, truncate_chars};
use crate::types::{
    CodifyRequest, CodifyResponse, ConflictHint, DecayPendingRequest, DecayPendingResponse,
    EventScent, FeedbackRequest, FeedbackResponse, HarvestBatchRequest, HarvestBatchResponse,
    LearnRequest, LearnResponse, LessonView, MetricsRequest, MetricsResponse, MissedRecallEntry,
    PendingCluster, PendingHint, PendingRequest, PendingResponse, RawEventView, RecallRequest,
    RecallResponse, RegisterRepoResponse, RepeatMistakeEntry, RepoMeta, SearchRequest,
    SearchResponse, SqlQueryRequest, SqlQueryResponse, StatusRequest, StatusResponse,
    SupersedeRequest, SupersedeResponse, ToolCountEntry, WatchDirEntry, WatchListResponse,
    WatchMutateRequest, WatchMutateResponse, WatermarkGetRequest, WatermarkResponse,
    WatermarkSetRequest, WeeklySteerBucket, authority, build_search_text, deterministic_id,
    path_match_score, sanitize_fts_query, validate_readonly_sql,
};

static TELEMETRY_SEQ: AtomicU64 = AtomicU64::new(1);
static PENDING_NUDGE_COOLDOWN: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();

const PENDING_BACKLOG_NUDGE_THRESHOLD: usize = 10;
const PENDING_PR_NUDGE_THRESHOLD: usize = 3;
const PENDING_NUDGE_COOLDOWN_MS: i64 = 4 * 60 * 60 * 1000;
const MS_PER_DAY: i64 = 86_400_000;

pub fn register_all(engine: &BeboxEngine) {
    engine.native.register("handlers/sophie.rs#register_repo", register_repo);
    engine.native.register("handlers/sophie.rs#watch_list", watch_list);
    engine.native.register("handlers/sophie.rs#watch_add", watch_add);
    engine.native.register("handlers/sophie.rs#watch_remove", watch_remove);
    engine.native.register("handlers/sophie.rs#get_watermark", get_watermark);
    engine.native.register("handlers/sophie.rs#set_watermark", set_watermark);
    engine.native.register("handlers/sophie.rs#ingest_harvest", ingest_harvest);
    engine.native.register("handlers/sophie.rs#recall", recall);
    engine.native.register("handlers/sophie.rs#search", search);
    engine.native.register("handlers/sophie.rs#sql_query", sql_query);
    engine.native.register("handlers/sophie.rs#pending", pending);
    engine.native.register("handlers/sophie.rs#decay_pending", decay_pending);
    engine.native.register("handlers/sophie.rs#learn", learn);
    engine.native.register("handlers/sophie.rs#codify", codify);
    engine.native.register("handlers/sophie.rs#supersede", supersede);
    engine.native.register("handlers/sophie.rs#feedback", feedback);
    engine.native.register("handlers/sophie.rs#status", status);
    engine.native.register("handlers/sophie.rs#metrics", metrics);
}

#[allow(clippy::too_many_arguments)]
fn record_tool_event(
    host: &dyn BoxHost,
    tool: &str,
    repo_id: Option<&str>,
    query: &str,
    paths: &[String],
    l0_hits: usize,
    l1_hits: usize,
    l2_hits: usize,
    response_bytes: usize,
    latency_us: u128,
) {
    let now = host.now_ms() as i64;
    let seq = TELEMETRY_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!("tev_{now}_{seq}");
    let _ = host.sql_exec(
        "INSERT INTO tool_events (
            id, tool, repo_id, query, paths, l0_hits, l1_hits, l2_hits,
            response_bytes, latency_us, created_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        &[
            Value::String(id),
            Value::String(tool.to_string()),
            Value::String(repo_id.unwrap_or("").to_string()),
            Value::String(truncate_chars(query, 240)),
            json!(paths),
            json!(l0_hits as i64),
            json!(l1_hits as i64),
            json!(l2_hits as i64),
            json!(response_bytes as i64),
            json!(latency_us.min(i64::MAX as u128) as i64),
            json!(now),
        ],
    );
}

fn parse_body<T: DeserializeOwned>(req: &HandlerRequest) -> Result<T, HandlerResponse> {
    let body = if req.body.is_null() {
        json!({})
    } else {
        req.body.clone()
    };
    serde_json::from_value(body)
        .map_err(|e| HandlerResponse::json(400, json!({ "error": format!("invalid request body: {e}") })))
}

fn err_500(msg: impl Into<String>) -> HandlerResponse {
    HandlerResponse::json(500, json!({ "error": msg.into() }))
}

fn err_400(msg: impl Into<String>) -> HandlerResponse {
    HandlerResponse::json(400, json!({ "error": msg.into() }))
}

fn err_404(msg: impl Into<String>) -> HandlerResponse {
    HandlerResponse::json(404, json!({ "error": msg.into() }))
}

fn rows_from(val: &Value) -> &[Value] {
    val.get("rows")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn col_str(row: &Value, name: &str) -> String {
    row.get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn col_i64(row: &Value, name: &str) -> i64 {
    row.get(name).and_then(Value::as_i64).unwrap_or(0)
}

fn col_f64(row: &Value, name: &str) -> f64 {
    row.get(name).and_then(Value::as_f64).unwrap_or(0.0)
}

fn col_str_vec(row: &Value, name: &str) -> Vec<String> {
    row.get(name)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn row_to_raw_event(row: &Value) -> RawEventView {
    let auth = col_i64(row, "authority");
    RawEventView {
        id: col_str(row, "id"),
        repo_id: col_str(row, "repo_id"),
        source_kind: col_str(row, "source_kind"),
        authority: auth,
        authority_label: authority::label(auth).to_string(),
        signal_kind: col_str(row, "signal_kind"),
        title: col_str(row, "title"),
        body: col_str(row, "body"),
        branch: col_str(row, "branch"),
        durable_ref: col_str(row, "durable_ref"),
        paths: col_str_vec(row, "paths"),
        status: col_str(row, "status"),
        occurred_at: col_i64(row, "occurred_at"),
    }
}

fn row_to_lesson(row: &Value) -> LessonView {
    let auth = col_i64(row, "authority");
    LessonView {
        id: col_str(row, "id"),
        scope: col_str(row, "scope"),
        repo_id: col_str(row, "repo_id"),
        kind: col_str(row, "kind"),
        authority: auth,
        authority_label: authority::label(auth).to_string(),
        title: col_str(row, "title"),
        body: col_str(row, "body"),
        paths: col_str_vec(row, "paths"),
        durable_ref: col_str(row, "durable_ref"),
        status: col_str(row, "status"),
        superseded_by: col_str(row, "superseded_by"),
        codified_kind: col_str(row, "codified_kind"),
        codified_path: col_str(row, "codified_path"),
        codified_commit: col_str(row, "codified_commit"),
        helpful_count: col_i64(row, "helpful_count"),
        harmful_count: col_i64(row, "harmful_count"),
        created_at: col_i64(row, "created_at"),
        updated_at: col_i64(row, "updated_at"),
        recall_count: col_i64(row, "recall_count"),
        last_recalled_at: col_i64(row, "last_recalled_at"),
        score: col_f64(row, "score"),
    }
}

fn upsert_repo_if_changed(repo: &RepoMeta, host: &dyn BoxHost) -> Result<bool, String> {
    let unchanged = host
        .sql_query(
            "SELECT root_path, remote_url FROM repos WHERE id = $1 LIMIT 1",
            &[Value::String(repo.id.clone())],
        )
        .ok()
        .and_then(|v| rows_from(&v).first().cloned())
        .is_some_and(|row| {
            col_str(&row, "root_path") == repo.root_path
                && col_str(&row, "remote_url") == repo.remote_url
        });
    if unchanged {
        return Ok(false);
    }
    let now = host.now_ms() as i64;
    host.sql_exec(
        "INSERT INTO repos (id, root_path, remote_url, updated_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (id) DO UPDATE SET
           root_path = excluded.root_path,
           remote_url = excluded.remote_url,
           updated_at = excluded.updated_at",
        &[
            Value::String(repo.id.clone()),
            Value::String(repo.root_path.clone()),
            Value::String(repo.remote_url.clone()),
            json!(now),
        ],
    )?;
    Ok(true)
}

fn normalize_and_register_repo(raw_repo: Option<&str>, host: &dyn BoxHost) -> Option<String> {
    let raw = raw_repo?.trim();
    if raw.is_empty() {
        return None;
    }
    let path = std::path::Path::new(raw);
    if path.is_dir()
        && let Ok(meta) = resolve_repo_meta(path)
    {
        let _ = upsert_repo_if_changed(&meta, host);
        return Some(meta.id);
    }
    Some(raw.to_string())
}

pub fn register_repo(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let repo: RepoMeta = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if repo.id.trim().is_empty() {
        return err_400("repo `id` must not be empty");
    }
    match upsert_repo_if_changed(&repo, host) {
        Ok(changed) => HandlerResponse::json(200, json!(RegisterRepoResponse { repo, changed })),
        Err(e) => err_500(e),
    }
}

pub fn watch_list(_req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let res = match host.sql_query(
        "SELECT path, created_at FROM watched_dirs ORDER BY path ASC",
        &[],
    ) {
        Ok(v) => v,
        Err(e) => return err_500(e),
    };
    let dirs = rows_from(&res)
        .iter()
        .map(|row| WatchDirEntry {
            path: col_str(row, "path"),
            created_at: col_i64(row, "created_at"),
        })
        .collect();
    HandlerResponse::json(200, json!(WatchListResponse { dirs }))
}

pub fn watch_add(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let input: WatchMutateRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let path = input.path.trim().to_string();
    if path.is_empty() {
        return err_400("`path` must not be empty");
    }
    let already_exists = host
        .sql_query(
            "SELECT path FROM watched_dirs WHERE path = $1 LIMIT 1",
            &[Value::String(path.clone())],
        )
        .map(|v| !rows_from(&v).is_empty())
        .unwrap_or(false);
    if already_exists {
        return HandlerResponse::json(
            200,
            json!(WatchMutateResponse {
                path,
                changed: false,
            }),
        );
    }
    let now = host.now_ms() as i64;
    if let Err(e) = host.sql_exec(
        "INSERT INTO watched_dirs (path, created_at) VALUES ($1, $2)",
        &[Value::String(path.clone()), json!(now)],
    ) {
        return err_500(e);
    }
    HandlerResponse::json(
        200,
        json!(WatchMutateResponse {
            path,
            changed: true,
        }),
    )
}

pub fn watch_remove(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let input: WatchMutateRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let path = input.path.trim().to_string();
    if path.is_empty() {
        return err_400("`path` must not be empty");
    }
    let existed = host
        .sql_query(
            "SELECT path FROM watched_dirs WHERE path = $1 LIMIT 1",
            &[Value::String(path.clone())],
        )
        .map(|v| !rows_from(&v).is_empty())
        .unwrap_or(false);
    if existed
        && let Err(e) = host.sql_exec(
            "DELETE FROM watched_dirs WHERE path = $1",
            &[Value::String(path.clone())],
        )
    {
        return err_500(e);
    }
    HandlerResponse::json(
        200,
        json!(WatchMutateResponse {
            path,
            changed: existed,
        }),
    )
}

pub fn get_watermark(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let input: WatermarkGetRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let res = match host.sql_query(
        "SELECT cursor FROM watermarks WHERE key = $1 LIMIT 1",
        &[Value::String(input.key.clone())],
    ) {
        Ok(v) => v,
        Err(e) => return err_500(e),
    };
    let cursor = rows_from(&res)
        .first()
        .and_then(|r| r.get("cursor"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    HandlerResponse::json(200, json!(WatermarkResponse { key: input.key, cursor }))
}

pub fn set_watermark(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let input: WatermarkSetRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let now = host.now_ms() as i64;
    if let Err(e) = host.sql_exec(
        "INSERT INTO watermarks (key, cursor, updated_at)
         VALUES ($1, $2, $3)
         ON CONFLICT (key) DO UPDATE SET cursor = excluded.cursor, updated_at = excluded.updated_at",
        &[
            Value::String(input.key.clone()),
            Value::String(input.cursor.clone()),
            json!(now),
        ],
    ) {
        return err_500(e);
    }
    HandlerResponse::json(
        200,
        json!(WatermarkResponse {
            key: input.key,
            cursor: Some(input.cursor),
        }),
    )
}

pub fn ingest_harvest(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let input: HarvestBatchRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let now = host.now_ms() as i64;

    if let Some(repo) = &input.repo {
        let is_noop_repo_touch = input.events.is_empty()
            && input.watermarks.is_empty()
            && host
                .sql_query(
                    "SELECT root_path, remote_url FROM repos WHERE id = $1 LIMIT 1",
                    &[Value::String(repo.id.clone())],
                )
                .ok()
                .and_then(|v| rows_from(&v).first().cloned())
                .is_some_and(|row| {
                    col_str(&row, "root_path") == repo.root_path
                        && col_str(&row, "remote_url") == repo.remote_url
                });

        if is_noop_repo_touch {
            return HandlerResponse::json(
                200,
                json!(HarvestBatchResponse {
                    inserted: 0,
                    updated: 0,
                    total_received: 0,
                    watermarks_saved: 0,
                }),
            );
        }

        if let Err(e) = host.sql_exec(
            "INSERT INTO repos (id, root_path, remote_url, updated_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (id) DO UPDATE SET
               root_path = excluded.root_path,
               remote_url = excluded.remote_url,
               updated_at = excluded.updated_at",
            &[
                Value::String(repo.id.clone()),
                Value::String(repo.root_path.clone()),
                Value::String(repo.remote_url.clone()),
                json!(now),
            ],
        ) {
            return err_500(e);
        }
    }

    let mut inserted = 0usize;
    let mut updated = 0usize;

    for ev in &input.events {
        let exists = host
            .sql_query(
                "SELECT id FROM raw_events WHERE id = $1 LIMIT 1",
                &[Value::String(ev.id.clone())],
            )
            .map(|v| !rows_from(&v).is_empty())
            .unwrap_or(false);

        let search_text = build_search_text(&ev.title, &ev.body, &ev.paths);
        let paths_val = json!(ev.paths);
        let initial_status = match ev.initial_status.as_deref() {
            Some("archived") => "archived",
            _ => "pending",
        };

        if let Err(e) = host.sql_exec(
            "INSERT INTO raw_events (
                id, repo_id, source_kind, authority, signal_kind,
                title, body, search_text, branch, durable_ref,
                paths, status, occurred_at, ingested_at
             )
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
             ON CONFLICT (id) DO UPDATE SET
                title = excluded.title,
                body = excluded.body,
                search_text = excluded.search_text,
                branch = excluded.branch,
                durable_ref = excluded.durable_ref,
                paths = excluded.paths,
                occurred_at = excluded.occurred_at,
                ingested_at = excluded.ingested_at",
            &[
                Value::String(ev.id.clone()),
                Value::String(ev.repo_id.clone()),
                Value::String(ev.source_kind.clone()),
                json!(ev.authority),
                Value::String(ev.signal_kind.clone()),
                Value::String(ev.title.clone()),
                Value::String(ev.body.clone()),
                Value::String(search_text),
                Value::String(ev.branch.clone()),
                Value::String(ev.durable_ref.clone()),
                paths_val,
                Value::String(initial_status.to_string()),
                json!(ev.occurred_at),
                json!(now),
            ],
        ) {
            return err_500(format!("failed inserting raw_event `{}`: {e}", ev.id));
        }

        if exists {
            updated += 1;
        } else {
            inserted += 1;
        }
    }

    let mut watermarks_saved = 0usize;
    for wm in &input.watermarks {
        if let Err(e) = host.sql_exec(
            "INSERT INTO watermarks (key, cursor, updated_at)
             VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET cursor = excluded.cursor, updated_at = excluded.updated_at",
            &[
                Value::String(wm.key.clone()),
                Value::String(wm.cursor.clone()),
                json!(now),
            ],
        ) {
            return err_500(format!("failed saving watermark `{}`: {e}", wm.key));
        }
        watermarks_saved += 1;
    }

    HandlerResponse::json(
        200,
        json!(HarvestBatchResponse {
            inserted,
            updated,
            total_received: input.events.len(),
            watermarks_saved,
        }),
    )
}

pub fn recall(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let started = Instant::now();
    let mut input: RecallRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    input.repo = normalize_and_register_repo(input.repo.as_deref(), host);
    let limit = input.limit.clamp(1, 100);
    let sanitized_query = input
        .query
        .as_deref()
        .map(sanitize_fts_query)
        .filter(|q| !q.is_empty());

    let mut candidates: Vec<LessonView> = Vec::new();
    let mut seen = HashSet::new();

    // 1. If a keyword query is provided, use rodedb's native BM25 FULLTEXT index first.
    if let Some(q) = &sanitized_query
        && let Ok(val) = host.sql_query(
            "SELECT id, scope, repo_id, kind, authority, title, body, paths, durable_ref,
                    status, superseded_by, codified_kind, codified_path, codified_commit,
                    helpful_count, harmful_count, created_at, updated_at,
                    recall_count, last_recalled_at,
                    BM25(search_text, $1) AS score
             FROM lessons
             WHERE search_text MATCH $1
             ORDER BY score DESC
             LIMIT 100",
            &[Value::String(q.clone())],
        )
    {
        for row in rows_from(&val) {
            let l = row_to_lesson(row);
            if seen.insert(l.id.clone()) {
                candidates.push(l);
            }
        }
    }

    // 2. Also load repo-scoped and global lessons so path-scoped / no-query recall works cleanly.
    if let Some(repo) = &input.repo
        && !repo.is_empty()
        && let Ok(val) = host.sql_query(
            "SELECT id, scope, repo_id, kind, authority, title, body, paths, durable_ref,
                    status, superseded_by, codified_kind, codified_path, codified_commit,
                    helpful_count, harmful_count, created_at, updated_at,
                    recall_count, last_recalled_at
             FROM lessons
             WHERE repo_id = $1
             LIMIT 200",
            &[Value::String(repo.clone())],
        )
    {
        for row in rows_from(&val) {
            let l = row_to_lesson(row);
            if seen.insert(l.id.clone()) {
                candidates.push(l);
            }
        }
    }

    if input.include_global || input.repo.as_deref().unwrap_or("").is_empty() {
        let sql = if input.repo.as_deref().unwrap_or("").is_empty() {
            "SELECT id, scope, repo_id, kind, authority, title, body, paths, durable_ref,
                    status, superseded_by, codified_kind, codified_path, codified_commit,
                    helpful_count, harmful_count, created_at, updated_at,
                    recall_count, last_recalled_at
             FROM lessons
             LIMIT 200"
        } else {
            "SELECT id, scope, repo_id, kind, authority, title, body, paths, durable_ref,
                    status, superseded_by, codified_kind, codified_path, codified_commit,
                    helpful_count, harmful_count, created_at, updated_at,
                    recall_count, last_recalled_at
             FROM lessons
             WHERE scope = 'global'
             LIMIT 200"
        };
        if let Ok(val) = host.sql_query(sql, &[]) {
            for row in rows_from(&val) {
                let l = row_to_lesson(row);
                if seen.insert(l.id.clone()) {
                    candidates.push(l);
                }
            }
        }
    }

    // Filter out superseded/dismissed and enforce repo/scope/codified filters.
    let filtered: Vec<LessonView> = candidates
        .into_iter()
        .filter(|l| {
            if l.status == "superseded" || l.status == "dismissed" {
                return false;
            }
            if !input.include_codified && l.status == "codified" {
                return false;
            }
            if let Some(repo) = &input.repo
                && !repo.is_empty()
            {
                let matches_repo = l.repo_id == *repo;
                let matches_global = input.include_global && l.scope == "global";
                if !matches_repo && !matches_global {
                    return false;
                }
            }
            true
        })
        .collect();

    // Rank: BM25 relevance + surgical path match + authority precedence + net helpfulness + codified bonus.
    // Track whether each candidate actually matched the caller's query or path filter so we
    // can cleanly abstain instead of leaking unrelated lessons into the agent's context window.
    let mut scored_lessons: Vec<(LessonView, bool, bool)> = Vec::with_capacity(filtered.len());
    for mut l in filtered {
        let bm25_bonus = l.score * 4.0;
        let path_bonus = path_match_score(&l.paths, &input.paths);
        // If caller asked for specific paths and lesson has non-empty paths that don't match at all, demote it.
        let path_mismatch = !input.paths.is_empty() && !l.paths.is_empty() && path_bonus == 0.0;
        let path_mismatch_penalty = if path_mismatch { -5.0 } else { 0.0 };
        let authority_bonus = match l.authority {
            0 => 3.5, // manual
            1 => 3.0, // PR decision
            2 => 2.0, // git commit
            3 => 1.0, // session steer
            _ => 0.5,
        };
        let net_votes = (l.helpful_count - l.harmful_count * 2).clamp(-10, 20) as f64 * 0.5;
        let codified_bonus = if l.status == "codified" { 0.75 } else { 0.0 };
        let dead_end_bonus = if l.kind == "dead_end" { 0.4 } else { 0.0 };
        let hotness_bonus = (l.recall_count.max(0) as f64).ln_1p() * 0.4;

        // Lightweight substring fallback when query had tokens BM25 didn't score.
        let query_fallback = if bm25_bonus == 0.0 {
            if let Some(q) = &sanitized_query {
                let hay = format!("{} {}", l.title, l.body).to_ascii_lowercase();
                let hits = q
                    .split_whitespace()
                    .filter(|tok| hay.contains(&tok.to_ascii_lowercase()))
                    .count();
                hits as f64 * 1.5
            } else {
                0.0
            }
        } else {
            0.0
        };

        let matched_query_or_path = bm25_bonus > 0.0 || query_fallback > 0.0 || path_bonus > 0.0;
        l.score = bm25_bonus
            + query_fallback
            + path_bonus
            + path_mismatch_penalty
            + authority_bonus
            + net_votes
            + codified_bonus
            + dead_end_bonus
            + hotness_bonus;
        scored_lessons.push((l, matched_query_or_path, path_mismatch));
    }

    // Abstention & surgical path filtering:
    // - If a query was supplied, keep only lessons with actual textual or path relevance
    //   (cleanly returns 0 lessons on zero-match queries instead of leaking unrelated rules).
    // - If only paths were supplied (no query), drop lessons scoped to *other* paths while
    //   keeping matching-path lessons and unscoped repo/global invariants.
    let mut filtered: Vec<LessonView> = scored_lessons
        .into_iter()
        .filter(|(_, matched_query_or_path, path_mismatch)| {
            if sanitized_query.is_some() {
                *matched_query_or_path
            } else if !input.paths.is_empty() {
                !*path_mismatch
            } else {
                true
            }
        })
        .map(|(l, _, _)| l)
        .collect();

    filtered.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.authority.cmp(&b.authority))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });

    let total_matched = filtered.len();
    filtered.truncate(limit);

    // Update L0 hot-cache access counters for returned lessons (skipped during `sophie eval`).
    if input.record_metrics {
        let now = host.now_ms() as i64;
        for l in &mut filtered {
            if host
                .sql_exec(
                    "UPDATE lessons
                     SET recall_count = recall_count + 1, last_recalled_at = $2
                     WHERE id = $1",
                    &[Value::String(l.id.clone()), json!(now)],
                )
                .is_ok()
            {
                l.recall_count += 1;
                l.last_recalled_at = now;
            }
        }
    }

    // L1 high-scent pointers into the L2 lossless raw_events log (one hop to drill down).
    let scent_limit = input.scent_limit.min(25);
    let related_events = if scent_limit > 0
        && (sanitized_query.is_some() || !input.paths.is_empty())
    {
        search_raw_events_internal(
            host,
            sanitized_query.as_deref(),
            input.repo.as_deref(),
            None,
            &input.paths,
            false,
            scent_limit,
        )
        .0
        .into_iter()
        .map(|(ev, score)| EventScent {
            id: ev.id,
            repo_id: ev.repo_id,
            source_kind: ev.source_kind,
            authority: ev.authority,
            authority_label: ev.authority_label,
            title: ev.title,
            snippet: truncate_chars(ev.body.lines().next().unwrap_or(&ev.body).trim(), 200),
            paths: ev.paths,
            durable_ref: ev.durable_ref,
            status: ev.status,
            occurred_at: ev.occurred_at,
            score,
        })
        .collect()
    } else {
        Vec::new()
    };

    let l0_hits = filtered.len();
    let l1_hits = related_events.len();
    let pending_hint = if input.record_metrics {
        compute_pending_hint(host, input.repo.as_deref(), &related_events)
    } else {
        None
    };
    let body = json!(RecallResponse {
        lessons: filtered,
        total_matched,
        related_events,
        pending_hint,
    });
    if input.record_metrics {
        let resp_bytes = serde_json::to_vec(&body).map(|b| b.len()).unwrap_or(0);
        record_tool_event(
            host,
            "recall",
            input.repo.as_deref(),
            input.query.as_deref().unwrap_or(""),
            &input.paths,
            l0_hits,
            l1_hits,
            0,
            resp_bytes,
            started.elapsed().as_micros(),
        );
    }

    HandlerResponse::json(200, body)
}

/// Shared L2 raw_events search helper (BM25 + path/repo/source filters across pending, processed, and archived events).
fn search_raw_events_internal(
    host: &dyn BoxHost,
    sanitized_query: Option<&str>,
    repo: Option<&str>,
    source_kind: Option<&str>,
    target_paths: &[String],
    include_dismissed: bool,
    limit: usize,
) -> (Vec<(RawEventView, f64)>, usize) {
    let mut candidates: Vec<(RawEventView, f64)> = Vec::new();
    let mut seen = HashSet::new();

    if let Some(q) = sanitized_query
        && !q.is_empty()
        && let Ok(val) = host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at,
                    BM25(search_text, $1) AS score
             FROM raw_events
             WHERE search_text MATCH $1
             ORDER BY score DESC
             LIMIT 150",
            &[Value::String(q.to_string())],
        )
    {
        for row in rows_from(&val) {
            let ev = row_to_raw_event(row);
            let s = col_f64(row, "score");
            if seen.insert(ev.id.clone()) {
                candidates.push((ev, s));
            }
        }
    }

    // Also pull recent repo-scoped (or global) events so path-only or empty-query searches work.
    if candidates.len() < limit || sanitized_query.is_none() || !target_paths.is_empty() {
        let res = match repo {
            Some(r) if !r.is_empty() => host.sql_query(
                "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                        branch, durable_ref, paths, status, occurred_at
                 FROM raw_events
                 WHERE repo_id = $1
                 ORDER BY occurred_at DESC
                 LIMIT 200",
                &[Value::String(r.to_string())],
            ),
            _ => host.sql_query(
                "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                        branch, durable_ref, paths, status, occurred_at
                 FROM raw_events
                 ORDER BY occurred_at DESC
                 LIMIT 200",
                &[],
            ),
        };
        if let Ok(val) = res {
            for row in rows_from(&val) {
                let ev = row_to_raw_event(row);
                if seen.insert(ev.id.clone()) {
                    candidates.push((ev, 0.0));
                }
            }
        }
    }

    let mut scored: Vec<(RawEventView, f64)> = candidates
        .into_iter()
        .filter(|(ev, _)| {
            if !include_dismissed && ev.status == "dismissed" {
                return false;
            }
            if let Some(r) = repo
                && !r.is_empty()
                && ev.repo_id != r
            {
                return false;
            }
            if let Some(sk) = source_kind
                && !sk.is_empty()
                && ev.source_kind != sk
            {
                return false;
            }
            true
        })
        .map(|(ev, bm25)| {
            let bm25_bonus = bm25 * 4.0;
            let path_bonus = path_match_score(&ev.paths, target_paths);
            let auth_bonus = match ev.authority {
                1 => 2.5,
                2 => 1.5,
                3 => 0.8,
                _ => 0.5,
            };
            let query_fallback = if bm25_bonus == 0.0 {
                if let Some(q) = sanitized_query {
                    let hay = format!("{} {}", ev.title, ev.body).to_ascii_lowercase();
                    let hits = q
                        .split_whitespace()
                        .filter(|tok| hay.contains(&tok.to_ascii_lowercase()))
                        .count();
                    hits as f64 * 1.5
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let total = bm25_bonus + query_fallback + path_bonus + auth_bonus;
            (ev, total)
        })
        .collect();

    // If a query or paths filter was provided, drop totally unrelated rows.
    if sanitized_query.is_some() || !target_paths.is_empty() {
        scored.retain(|(ev, score)| {
            let base_auth = match ev.authority {
                1 => 2.5,
                2 => 1.5,
                3 => 0.8,
                _ => 0.5,
            };
            *score > base_auth + 0.01
        });
    }

    scored.sort_by(|(a, sa), (b, sb)| {
        sb.partial_cmp(sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.authority.cmp(&b.authority))
            .then_with(|| b.occurred_at.cmp(&a.occurred_at))
    });

    let total_matched = scored.len();
    scored.truncate(limit);
    (scored, total_matched)
}

pub fn search(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let started = Instant::now();
    let mut input: SearchRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    input.repo = normalize_and_register_repo(input.repo.as_deref(), host);
    let limit = input.limit.clamp(1, 100);
    let sanitized_query = input
        .query
        .as_deref()
        .map(sanitize_fts_query)
        .filter(|q| !q.is_empty());

    let (scored, total_matched) = search_raw_events_internal(
        host,
        sanitized_query.as_deref(),
        input.repo.as_deref(),
        input.source_kind.as_deref(),
        &input.paths,
        input.include_dismissed,
        limit,
    );

    let events: Vec<RawEventView> = scored.into_iter().map(|(ev, _)| ev).collect();
    let l2_hits = events.len();
    let body = json!(SearchResponse {
        events,
        total_matched,
    });
    if input.record_metrics {
        let resp_bytes = serde_json::to_vec(&body).map(|b| b.len()).unwrap_or(0);
        record_tool_event(
            host,
            "search",
            input.repo.as_deref(),
            input.query.as_deref().unwrap_or(""),
            &input.paths,
            0,
            0,
            l2_hits,
            resp_bytes,
            started.elapsed().as_micros(),
        );
    }
    HandlerResponse::json(200, body)
}

pub fn sql_query(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let started = Instant::now();
    let input: SqlQueryRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let clean_sql = match validate_readonly_sql(&input.sql) {
        Ok(s) => s,
        Err(msg) => return err_400(msg),
    };
    let max_rows = input.max_rows.clamp(1, 500);

    let val = match host.sql_query(&clean_sql, &[]) {
        Ok(v) => v,
        Err(e) => return err_400(format!("SQL error: {e}")),
    };

    let all_rows = rows_from(&val);
    let truncated = all_rows.len() > max_rows;
    let rows: Vec<Value> = all_rows.iter().take(max_rows).cloned().collect();
    let row_count = rows.len();

    let body = json!(SqlQueryResponse {
        rows,
        row_count,
        truncated,
    });
    if input.record_metrics {
        let resp_bytes = serde_json::to_vec(&body).map(|b| b.len()).unwrap_or(0);
        record_tool_event(
            host,
            "sql",
            None,
            &clean_sql,
            &[],
            0,
            0,
            row_count,
            resp_bytes,
            started.elapsed().as_micros(),
        );
    }
    HandlerResponse::json(200, body)
}

pub fn pending(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let mut input: PendingRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    input.repo = normalize_and_register_repo(input.repo.as_deref(), host);
    let limit = input.limit.clamp(1, 200) as i64;
    let offset = input.offset as i64;

    let repo_filter = input.repo.as_deref().filter(|s| !s.is_empty());
    let kind_filter = input.source_kind.as_deref().filter(|s| !s.is_empty());

    let count_res = match (repo_filter, kind_filter) {
        (Some(repo), Some(kind)) => host.sql_query(
            "SELECT COUNT(*) AS cnt
             FROM raw_events
             WHERE repo_id = $1 AND status = 'pending' AND source_kind = $2",
            &[Value::String(repo.to_string()), Value::String(kind.to_string())],
        ),
        (Some(repo), None) => host.sql_query(
            "SELECT COUNT(*) AS cnt
             FROM raw_events
             WHERE repo_id = $1 AND status = 'pending'",
            &[Value::String(repo.to_string())],
        ),
        (None, Some(kind)) => host.sql_query(
            "SELECT COUNT(*) AS cnt
             FROM raw_events
             WHERE status = 'pending' AND source_kind = $1",
            &[Value::String(kind.to_string())],
        ),
        (None, None) => host.sql_query(
            "SELECT COUNT(*) AS cnt
             FROM raw_events
             WHERE status = 'pending'",
            &[],
        ),
    };
    let total_pending = count_res
        .ok()
        .and_then(|v| {
            rows_from(&v)
                .first()
                .and_then(|r| r.get("cnt"))
                .and_then(Value::as_i64)
        })
        .unwrap_or(0)
        .max(0) as usize;

    let res = match (repo_filter, kind_filter) {
        (Some(repo), Some(kind)) => host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at
             FROM raw_events
             WHERE repo_id = $1 AND status = 'pending' AND source_kind = $2
             ORDER BY authority ASC, occurred_at DESC
             LIMIT $3 OFFSET $4",
            &[
                Value::String(repo.to_string()),
                Value::String(kind.to_string()),
                json!(limit),
                json!(offset),
            ],
        ),
        (Some(repo), None) => host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at
             FROM raw_events
             WHERE repo_id = $1 AND status = 'pending'
             ORDER BY authority ASC, occurred_at DESC
             LIMIT $2 OFFSET $3",
            &[Value::String(repo.to_string()), json!(limit), json!(offset)],
        ),
        (None, Some(kind)) => host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at
             FROM raw_events
             WHERE status = 'pending' AND source_kind = $1
             ORDER BY authority ASC, occurred_at DESC
             LIMIT $2 OFFSET $3",
            &[Value::String(kind.to_string()), json!(limit), json!(offset)],
        ),
        (None, None) => host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at
             FROM raw_events
             WHERE status = 'pending'
             ORDER BY authority ASC, occurred_at DESC
             LIMIT $1 OFFSET $2",
            &[json!(limit), json!(offset)],
        ),
    };

    let val = match res {
        Ok(v) => v,
        Err(e) => return err_500(e),
    };

    let events: Vec<RawEventView> = rows_from(&val).iter().map(row_to_raw_event).collect();
    let conflict_hints = detect_pr_session_conflicts_for_page(host, repo_filter, &events);
    let clusters = cluster_pending_events(&events, &conflict_hints);

    HandlerResponse::json(
        200,
        json!(PendingResponse {
            events,
            total_pending,
            offset: input.offset,
            clusters,
            conflict_hints,
            precedence_rule: "Authority 1 (PR descriptions & review comments) trumps Authority 2 (git commits) and Authority 3 (session steers) whenever they conflict on the same topic, branch, or files.".to_string(),
        }),
    )
}

/// Computes an optional, low-noise `PendingHint` for `sophie_recall`:
/// - Always surfaces file/query-local `matching_pending_ids` already returned in L1 scent.
/// - Surfaces repo-wide backlog pressure when `repo_pending >= 10` or `pr_pending >= 3`,
///   gated by an in-memory 4-hour per-repo cooldown (zero DB writes).
fn compute_pending_hint(
    host: &dyn BoxHost,
    repo: Option<&str>,
    related_events: &[EventScent],
) -> Option<PendingHint> {
    let matching_pending_ids: Vec<String> = related_events
        .iter()
        .filter(|ev| ev.status == "pending")
        .map(|ev| ev.id.clone())
        .collect();

    let count_res = match repo.filter(|r| !r.is_empty()) {
        Some(r) => host.sql_query(
            "SELECT authority, COUNT(*) AS cnt
             FROM raw_events
             WHERE repo_id = $1 AND status = 'pending'
             GROUP BY authority",
            &[Value::String(r.to_string())],
        ),
        None => host.sql_query(
            "SELECT authority, COUNT(*) AS cnt
             FROM raw_events
             WHERE status = 'pending'
             GROUP BY authority",
            &[],
        ),
    };

    let mut repo_pending = 0usize;
    let mut pr_pending = 0usize;
    if let Ok(val) = count_res {
        for row in rows_from(&val) {
            let auth = col_i64(row, "authority");
            let cnt = col_i64(row, "cnt").max(0) as usize;
            repo_pending += cnt;
            if auth == authority::PR {
                pr_pending += cnt;
            }
        }
    }

    if !matching_pending_ids.is_empty() {
        let count = matching_pending_ids.len();
        let nudge = format!(
            "{count} pending signal{} match{} this query/path ({repo_pending} total pending, {pr_pending} PR). If any represent a durable invariant or dead-end, distill via `sophie_learn(consume_event_ids=...)` or dismiss noise once your task is done.",
            if count == 1 { "" } else { "s" },
            if count == 1 { "es" } else { "" },
        );
        return Some(PendingHint {
            repo_pending,
            pr_pending,
            matching_pending_ids,
            nudge,
        });
    }

    if repo_pending < PENDING_BACKLOG_NUDGE_THRESHOLD && pr_pending < PENDING_PR_NUDGE_THRESHOLD {
        return None;
    }

    let now = host.now_ms() as i64;
    let key = repo
        .filter(|r| !r.is_empty())
        .unwrap_or("*")
        .to_string();
    let map = PENDING_NUDGE_COOLDOWN.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        if let Some(&last_ts) = guard.get(&key)
            && now.saturating_sub(last_ts) < PENDING_NUDGE_COOLDOWN_MS
        {
            return None;
        }
        guard.insert(key.clone(), now);
    }

    let scope = repo
        .filter(|r| !r.is_empty())
        .map(|r| format!("`{r}`"))
        .unwrap_or_else(|| "tracked repos".to_string());
    let nudge = format!(
        "sophie has {repo_pending} pending signal(s) ({pr_pending} PR) for {scope}. Do not interrupt the current task; at the end of your reply, briefly offer to run `/sophie-distill` (or a background distill subagent)."
    );
    Some(PendingHint {
        repo_pending,
        pr_pending,
        matching_pending_ids: Vec::new(),
        nudge,
    })
}

/// Losslessly decays stale pending events into `status = 'archived'` (keeping them 100%
/// searchable in L2 `sophie_search` / `sophie_sql` and L1 scent). Performs zero DB writes
/// when no rows qualify.
pub fn decay_pending(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let mut input: DecayPendingRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    input.repo = normalize_and_register_repo(input.repo.as_deref(), host);
    let repo_filter = input.repo.as_deref().filter(|s| !s.is_empty());

    let now = host.now_ms() as i64;
    let session_cutoff = (input.session_ttl_days > 0)
        .then(|| now.saturating_sub(input.session_ttl_days.saturating_mul(MS_PER_DAY as u64) as i64));
    let commit_cutoff = (input.commit_ttl_days > 0)
        .then(|| now.saturating_sub(input.commit_ttl_days.saturating_mul(MS_PER_DAY as u64) as i64));
    let pr_cutoff = (input.pr_ttl_days > 0)
        .then(|| now.saturating_sub(input.pr_ttl_days.saturating_mul(MS_PER_DAY as u64) as i64));

    if session_cutoff.is_none() && commit_cutoff.is_none() && pr_cutoff.is_none() {
        return HandlerResponse::json(
            200,
            json!(DecayPendingResponse {
                archived_total: 0,
                archived_session: 0,
                archived_commit: 0,
                archived_pr: 0,
                dry_run: input.dry_run,
            }),
        );
    }

    let query_res = match repo_filter {
        Some(repo) => host.sql_query(
            "SELECT id, authority, signal_kind, occurred_at
             FROM raw_events
             WHERE repo_id = $1 AND status = 'pending'",
            &[Value::String(repo.to_string())],
        ),
        None => host.sql_query(
            "SELECT id, authority, signal_kind, occurred_at
             FROM raw_events
             WHERE status = 'pending'",
            &[],
        ),
    };
    let val = match query_res {
        Ok(v) => v,
        Err(e) => return err_500(e),
    };

    let mut session_ids = Vec::new();
    let mut commit_ids = Vec::new();
    let mut pr_ids = Vec::new();

    for row in rows_from(&val) {
        let id = col_str(row, "id");
        let auth = col_i64(row, "authority");
        let signal_kind = col_str(row, "signal_kind");
        let occurred_at = col_i64(row, "occurred_at");
        match auth {
            authority::SESSION_STEER => {
                if let Some(cutoff) = session_cutoff
                    && occurred_at > 0
                    && occurred_at < cutoff
                {
                    session_ids.push(id);
                }
            }
            authority::GIT_COMMIT => {
                if signal_kind != "revert"
                    && let Some(cutoff) = commit_cutoff
                    && occurred_at > 0
                    && occurred_at < cutoff
                {
                    commit_ids.push(id);
                }
            }
            authority::PR => {
                if let Some(cutoff) = pr_cutoff
                    && occurred_at > 0
                    && occurred_at < cutoff
                {
                    pr_ids.push(id);
                }
            }
            _ => {}
        }
    }

    let mut archived_session = 0usize;
    let mut archived_commit = 0usize;
    let mut archived_pr = 0usize;

    if input.dry_run {
        archived_session = session_ids.len();
        archived_commit = commit_ids.len();
        archived_pr = pr_ids.len();
    } else {
        for id in &session_ids {
            if let Ok(res) = host.sql_exec(
                "UPDATE raw_events SET status = 'archived' WHERE id = $1 AND status = 'pending'",
                &[Value::String(id.clone())],
            ) {
                archived_session +=
                    res.get("rows_affected").and_then(Value::as_u64).unwrap_or(0) as usize;
            }
        }
        for id in &commit_ids {
            if let Ok(res) = host.sql_exec(
                "UPDATE raw_events SET status = 'archived' WHERE id = $1 AND status = 'pending'",
                &[Value::String(id.clone())],
            ) {
                archived_commit +=
                    res.get("rows_affected").and_then(Value::as_u64).unwrap_or(0) as usize;
            }
        }
        for id in &pr_ids {
            if let Ok(res) = host.sql_exec(
                "UPDATE raw_events SET status = 'archived' WHERE id = $1 AND status = 'pending'",
                &[Value::String(id.clone())],
            ) {
                archived_pr +=
                    res.get("rows_affected").and_then(Value::as_u64).unwrap_or(0) as usize;
            }
        }
    }

    HandlerResponse::json(
        200,
        json!(DecayPendingResponse {
            archived_total: archived_session + archived_commit + archived_pr,
            archived_session,
            archived_commit,
            archived_pr,
            dry_run: input.dry_run,
        }),
    )
}

/// Groups pending events on the returned page into cohesive episodes (same repo + shared
/// non-default branch, durable PR/commit ref, or overlapping file paths) so agents can
/// triage an entire PR + its commits + its session steers in one pass.
fn cluster_pending_events(
    events: &[RawEventView],
    conflict_hints: &[ConflictHint],
) -> Vec<PendingCluster> {
    let n = events.len();
    if n == 0 {
        return Vec::new();
    }

    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }

    fn union(parent: &mut [usize], a: usize, b: usize) {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra != rb {
            parent[rb] = ra;
        }
    }

    let mut parent: Vec<usize> = (0..n).collect();
    let path_sets: Vec<HashSet<&str>> = events
        .iter()
        .map(|ev| ev.paths.iter().map(String::as_str).collect())
        .collect();

    for i in 0..n {
        for j in (i + 1)..n {
            if events[i].repo_id != events[j].repo_id {
                continue;
            }
            let same_branch = is_feature_branch(&events[i].branch)
                && events[i].branch == events[j].branch;
            let same_ref = !events[i].durable_ref.is_empty()
                && events[i].durable_ref == events[j].durable_ref;
            let shared_path = !path_sets[i].is_empty()
                && !path_sets[j].is_empty()
                && path_sets[i].iter().any(|p| path_sets[j].contains(p));
            if same_branch || same_ref || shared_path {
                union(&mut parent, i, j);
            }
        }
    }

    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        let root = find(&mut parent, i);
        groups.entry(root).or_default().push(i);
    }

    let mut clusters: Vec<PendingCluster> = Vec::with_capacity(groups.len());
    for indices in groups.into_values() {
        let repo_id = events[indices[0]].repo_id.clone();
        let mut highest_authority = i64::MAX;
        let mut event_ids = Vec::with_capacity(indices.len());
        let mut event_id_set = HashSet::with_capacity(indices.len());
        let mut branch = String::new();
        let mut fallback_branch = String::new();
        let mut path_set: BTreeSet<String> = BTreeSet::new();

        for idx in indices {
            let ev = &events[idx];
            highest_authority = highest_authority.min(ev.authority);
            event_ids.push(ev.id.clone());
            event_id_set.insert(ev.id.as_str());
            if branch.is_empty() && is_feature_branch(&ev.branch) {
                branch = ev.branch.clone();
            } else if fallback_branch.is_empty() && !ev.branch.is_empty() {
                fallback_branch = ev.branch.clone();
            }
            for p in &ev.paths {
                path_set.insert(p.clone());
            }
        }

        let effective_branch = if !branch.is_empty() {
            branch
        } else {
            fallback_branch
        };
        let paths: Vec<String> = path_set.into_iter().take(12).collect();
        let conflict_count = conflict_hints
            .iter()
            .filter(|h| {
                event_id_set.contains(h.pr_event_id.as_str())
                    || event_id_set.contains(h.session_event_id.as_str())
            })
            .count();

        let (key, label) = if is_feature_branch(&effective_branch) {
            (
                format!("{repo_id}#{effective_branch}"),
                format!("branch `{effective_branch}`"),
            )
        } else if let Some(first_path) = paths.first() {
            (
                format!("{repo_id}@{first_path}"),
                format!("path `{first_path}`"),
            )
        } else {
            (
                format!("{repo_id}:{}", event_ids[0]),
                format!("event `{}`", event_ids[0]),
            )
        };

        clusters.push(PendingCluster {
            key,
            repo_id,
            label,
            branch: effective_branch,
            paths,
            highest_authority,
            event_ids,
            conflict_count,
        });
    }

    clusters.sort_by(|a, b| {
        a.highest_authority
            .cmp(&b.highest_authority)
            .then_with(|| b.conflict_count.cmp(&a.conflict_count))
            .then_with(|| b.event_ids.len().cmp(&a.event_ids.len()))
            .then_with(|| a.key.cmp(&b.key))
    });
    clusters
}

fn is_feature_branch(branch: &str) -> bool {
    let b = branch.trim();
    !b.is_empty() && b != "main" && b != "master"
}

struct ConflictEventStub {
    id: String,
    repo_id: String,
    branch: String,
    paths: Vec<String>,
}

fn load_pending_stubs(
    host: &dyn BoxHost,
    repo_filter: Option<&str>,
    authority_tier: i64,
) -> Vec<ConflictEventStub> {
    let res = match repo_filter {
        Some(repo) => host.sql_query(
            "SELECT id, repo_id, branch, paths
             FROM raw_events
             WHERE repo_id = $1 AND status = 'pending' AND authority = $2",
            &[Value::String(repo.to_string()), json!(authority_tier)],
        ),
        None => host.sql_query(
            "SELECT id, repo_id, branch, paths
             FROM raw_events
             WHERE status = 'pending' AND authority = $1",
            &[json!(authority_tier)],
        ),
    };
    let Ok(val) = res else {
        return Vec::new();
    };
    rows_from(&val)
        .iter()
        .map(|row| ConflictEventStub {
            id: col_str(row, "id"),
            repo_id: col_str(row, "repo_id"),
            branch: col_str(row, "branch"),
            paths: col_str_vec(row, "paths"),
        })
        .collect()
}

/// Cross-checks PR (Authority 1) and session-steer (Authority 3) overlaps across the full
/// pending set for the scoped repo(s), returning any conflicts that involve an event on the
/// current page so `--limit`, `--offset`, or `--source` never hides PR-vs-session overlaps.
fn detect_pr_session_conflicts_for_page(
    host: &dyn BoxHost,
    repo_filter: Option<&str>,
    page_events: &[RawEventView],
) -> Vec<ConflictHint> {
    let page_has_pr_or_session = page_events
        .iter()
        .any(|e| e.authority == authority::PR || e.authority == authority::SESSION_STEER);
    if !page_has_pr_or_session {
        return Vec::new();
    }

    let page_ids: HashSet<&str> = page_events.iter().map(|e| e.id.as_str()).collect();
    let pr_events = load_pending_stubs(host, repo_filter, authority::PR);
    let session_events = load_pending_stubs(host, repo_filter, authority::SESSION_STEER);

    let mut hints = Vec::new();
    for pr in &pr_events {
        let pr_paths: HashSet<&str> = pr.paths.iter().map(String::as_str).collect();
        for sess in &session_events {
            if pr.repo_id != sess.repo_id {
                continue;
            }
            if !page_ids.contains(pr.id.as_str()) && !page_ids.contains(sess.id.as_str()) {
                continue;
            }
            let same_branch = !pr.branch.is_empty()
                && !sess.branch.is_empty()
                && pr.branch == sess.branch
                && pr.branch != "main"
                && pr.branch != "master";
            let shared_path = sess
                .paths
                .iter()
                .find(|p| pr_paths.contains(p.as_str()))
                .cloned();

            if same_branch || shared_path.is_some() {
                let overlap = match (same_branch, shared_path) {
                    (true, Some(p)) => format!("branch `{}` and file `{p}`", pr.branch),
                    (true, None) => format!("branch `{}`", pr.branch),
                    (false, Some(p)) => format!("file `{p}`"),
                    (false, None) => unreachable!(),
                };
                hints.push(ConflictHint {
                    pr_event_id: pr.id.clone(),
                    session_event_id: sess.id.clone(),
                    overlap: overlap.clone(),
                    guidance: format!(
                        "PR `{}` (Authority 1) overlaps with session steer `{}` (Authority 3) on {overlap}. Prefer the PR's final decision over earlier session brainstorming.",
                        pr.id, sess.id
                    ),
                });
            }
        }
    }
    hints
}

pub fn learn(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let mut input: LearnRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    input.repo = normalize_and_register_repo(input.repo.as_deref(), host);

    let title = input.title.trim();
    let body = input.body.trim();
    if title.is_empty() || body.is_empty() {
        return err_400("both `title` and `body` must be non-empty");
    }

    let scope = match input.scope.as_str() {
        "repo" | "global" => input.scope.as_str(),
        other => return err_400(format!("invalid scope `{other}` (expected `repo` or `global`)")),
    };
    let kind = match input.kind.as_str() {
        "rule" | "dead_end" | "decision" | "pitfall" => input.kind.as_str(),
        other => {
            return err_400(format!(
                "invalid kind `{other}` (expected `rule`, `dead_end`, `decision`, or `pitfall`)"
            ));
        }
    };
    let repo_id = if scope == "global" {
        String::new()
    } else {
        match input.repo.as_deref().map(str::trim) {
            Some(r) if !r.is_empty() => r.to_string(),
            _ => return err_400("`repo` is required when `scope` is `repo`"),
        }
    };

    let now = host.now_ms() as i64;
    let id = deterministic_id("les", &[scope, &repo_id, kind, title]);
    let search_text = build_search_text(title, body, &input.paths);
    let paths_val = json!(input.paths);

    if let Err(e) = host.sql_exec(
        "INSERT INTO lessons (
            id, scope, repo_id, kind, authority, title, body, search_text,
            paths, durable_ref, status, superseded_by, codified_kind,
            codified_path, codified_commit, helpful_count, harmful_count,
            created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'active', '', '', '', '', 0, 0, $11, $11)
         ON CONFLICT (id) DO UPDATE SET
            authority = CASE WHEN excluded.authority < lessons.authority THEN excluded.authority ELSE lessons.authority END,
            body = excluded.body,
            search_text = excluded.search_text,
            paths = excluded.paths,
            durable_ref = CASE WHEN excluded.durable_ref != '' THEN excluded.durable_ref ELSE lessons.durable_ref END,
            status = CASE WHEN lessons.status = 'dismissed' THEN 'active' ELSE lessons.status END,
            updated_at = excluded.updated_at",
        &[
            Value::String(id.clone()),
            Value::String(scope.to_string()),
            Value::String(repo_id),
            Value::String(kind.to_string()),
            json!(input.authority.clamp(0, 3)),
            Value::String(title.to_string()),
            Value::String(body.to_string()),
            Value::String(search_text),
            paths_val,
            Value::String(input.durable_ref),
            json!(now),
        ],
    ) {
        return err_500(format!("failed saving lesson: {e}"));
    }

    let mut consumed_events = 0usize;
    for ev_id in &input.consume_event_ids {
        if let Ok(res) = host.sql_exec(
            "UPDATE raw_events SET status = 'processed' WHERE id = $1",
            &[Value::String(ev_id.clone())],
        ) {
            consumed_events += res.get("rows_affected").and_then(Value::as_u64).unwrap_or(0) as usize;
        }
    }

    let mut superseded_lessons = 0usize;
    for old_id in &input.supersedes {
        if old_id == &id {
            continue;
        }
        if let Ok(res) = host.sql_exec(
            "UPDATE lessons SET status = 'superseded', superseded_by = $2, updated_at = $3 WHERE id = $1",
            &[Value::String(old_id.clone()), Value::String(id.clone()), json!(now)],
        ) {
            superseded_lessons +=
                res.get("rows_affected").and_then(Value::as_u64).unwrap_or(0) as usize;
        }
    }

    let fetched = match host.sql_query(
        "SELECT id, scope, repo_id, kind, authority, title, body, paths, durable_ref,
                status, superseded_by, codified_kind, codified_path, codified_commit,
                helpful_count, harmful_count, created_at, updated_at,
                recall_count, last_recalled_at
         FROM lessons WHERE id = $1 LIMIT 1",
        &[Value::String(id)],
    ) {
        Ok(v) => v,
        Err(e) => return err_500(e),
    };
    let Some(row) = rows_from(&fetched).first() else {
        return err_500("saved lesson could not be reloaded");
    };

    let lesson = row_to_lesson(row);
    let body = json!(LearnResponse {
        lesson: lesson.clone(),
        consumed_events,
        superseded_lessons,
    });
    let resp_bytes = serde_json::to_vec(&body).map(|b| b.len()).unwrap_or(0);
    record_tool_event(
        host,
        "learn",
        if lesson.repo_id.is_empty() {
            None
        } else {
            Some(lesson.repo_id.as_str())
        },
        &lesson.title,
        &lesson.paths,
        1,
        0,
        consumed_events,
        resp_bytes,
        0,
    );

    HandlerResponse::json(200, body)
}

pub fn codify(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let input: CodifyRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match input.kind.as_str() {
        "test" | "script" | "ci" | "skill" | "doc" => {}
        other => {
            return err_400(format!(
                "invalid artifact kind `{other}` (expected test, script, ci, skill, or doc)"
            ));
        }
    }
    let now = host.now_ms() as i64;
    let res = match host.sql_exec(
        "UPDATE lessons
         SET status = 'codified',
             codified_kind = $2,
             codified_path = $3,
             codified_commit = $4,
             updated_at = $5
         WHERE id = $1",
        &[
            Value::String(input.lesson_id.clone()),
            Value::String(input.kind),
            Value::String(input.path),
            Value::String(input.commit),
            json!(now),
        ],
    ) {
        Ok(v) => v,
        Err(e) => return err_500(e),
    };
    if res.get("rows_affected").and_then(Value::as_u64).unwrap_or(0) == 0 {
        return err_404(format!("lesson `{}` not found", input.lesson_id));
    }

    let fetched = match host.sql_query(
        "SELECT id, scope, repo_id, kind, authority, title, body, paths, durable_ref,
                status, superseded_by, codified_kind, codified_path, codified_commit,
                helpful_count, harmful_count, created_at, updated_at,
                recall_count, last_recalled_at
         FROM lessons WHERE id = $1 LIMIT 1",
        &[Value::String(input.lesson_id)],
    ) {
        Ok(v) => v,
        Err(e) => return err_500(e),
    };
    let Some(row) = rows_from(&fetched).first() else {
        return err_404("lesson not found after update");
    };
    let lesson = row_to_lesson(row);
    let body = json!(CodifyResponse {
        lesson: lesson.clone()
    });
    let resp_bytes = serde_json::to_vec(&body).map(|b| b.len()).unwrap_or(0);
    record_tool_event(
        host,
        "codify",
        if lesson.repo_id.is_empty() {
            None
        } else {
            Some(lesson.repo_id.as_str())
        },
        &lesson.title,
        &lesson.paths,
        1,
        0,
        0,
        resp_bytes,
        0,
    );
    HandlerResponse::json(200, body)
}

pub fn supersede(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let input: SupersedeRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if input.old_lesson_id == input.new_lesson_id {
        return err_400("old_lesson_id and new_lesson_id must differ");
    }
    let now = host.now_ms() as i64;
    let res = match host.sql_exec(
        "UPDATE lessons SET status = 'superseded', superseded_by = $2, updated_at = $3 WHERE id = $1",
        &[
            Value::String(input.old_lesson_id.clone()),
            Value::String(input.new_lesson_id.clone()),
            json!(now),
        ],
    ) {
        Ok(v) => v,
        Err(e) => return err_500(e),
    };
    let updated = res.get("rows_affected").and_then(Value::as_u64).unwrap_or(0) > 0;
    HandlerResponse::json(
        200,
        json!(SupersedeResponse {
            old_lesson_id: input.old_lesson_id,
            new_lesson_id: input.new_lesson_id,
            updated,
        }),
    )
}

pub fn feedback(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let input: FeedbackRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let now = host.now_ms() as i64;
    let mut lesson_updated = false;
    let mut events_dismissed = 0usize;

    if let Some(lesson_id) = input.lesson_id.as_deref().filter(|s| !s.is_empty()) {
        let sql = match input.vote.as_str() {
            "helpful" => {
                "UPDATE lessons SET helpful_count = helpful_count + 1, updated_at = $2 WHERE id = $1"
            }
            "harmful" => {
                "UPDATE lessons SET harmful_count = harmful_count + 1, updated_at = $2 WHERE id = $1"
            }
            "dismiss" => "UPDATE lessons SET status = 'dismissed', updated_at = $2 WHERE id = $1",
            other => {
                return err_400(format!(
                    "invalid vote `{other}` (expected helpful, harmful, or dismiss)"
                ));
            }
        };
        let res = match host.sql_exec(sql, &[Value::String(lesson_id.to_string()), json!(now)]) {
            Ok(v) => v,
            Err(e) => return err_500(e),
        };
        lesson_updated = res.get("rows_affected").and_then(Value::as_u64).unwrap_or(0) > 0;
    }

    if input.vote == "dismiss" {
        for ev_id in &input.event_ids {
            if let Ok(res) = host.sql_exec(
                "UPDATE raw_events SET status = 'dismissed' WHERE id = $1",
                &[Value::String(ev_id.clone())],
            ) {
                events_dismissed +=
                    res.get("rows_affected").and_then(Value::as_u64).unwrap_or(0) as usize;
            }
        }
    }

    let body = json!(FeedbackResponse {
        lesson_updated,
        events_dismissed,
    });
    let resp_bytes = serde_json::to_vec(&body).map(|b| b.len()).unwrap_or(0);
    record_tool_event(
        host,
        "feedback",
        None,
        &input.vote,
        &[],
        usize::from(lesson_updated),
        0,
        events_dismissed,
        resp_bytes,
        0,
    );
    HandlerResponse::json(200, body)
}

pub fn status(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let mut input: StatusRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    input.repo = normalize_and_register_repo(input.repo.as_deref(), host);

    let count_sql = |sql: &str, params: &[Value]| -> i64 {
        host.sql_query(sql, params)
            .ok()
            .and_then(|v| {
                rows_from(&v)
                    .first()
                    .and_then(|r| r.get("cnt"))
                    .and_then(Value::as_i64)
            })
            .unwrap_or(0)
    };

    let repos_tracked = count_sql("SELECT COUNT(*) AS cnt FROM repos", &[]);
    let repo = input.repo.as_deref().filter(|s| !s.is_empty());

    let (raw_events_total, raw_events_pending, lessons_active, lessons_codified, lessons_dead_ends, lessons_superseded) =
        if let Some(r) = repo {
            let p = [Value::String(r.to_string())];
            (
                count_sql("SELECT COUNT(*) AS cnt FROM raw_events WHERE repo_id = $1", &p),
                count_sql("SELECT COUNT(*) AS cnt FROM raw_events WHERE repo_id = $1 AND status = 'pending'", &p),
                count_sql("SELECT COUNT(*) AS cnt FROM lessons WHERE repo_id = $1 AND status = 'active'", &p),
                count_sql("SELECT COUNT(*) AS cnt FROM lessons WHERE repo_id = $1 AND status = 'codified'", &p),
                count_sql("SELECT COUNT(*) AS cnt FROM lessons WHERE repo_id = $1 AND kind = 'dead_end' AND status != 'superseded' AND status != 'dismissed'", &p),
                count_sql("SELECT COUNT(*) AS cnt FROM lessons WHERE repo_id = $1 AND status = 'superseded'", &p),
            )
        } else {
            (
                count_sql("SELECT COUNT(*) AS cnt FROM raw_events", &[]),
                count_sql("SELECT COUNT(*) AS cnt FROM raw_events WHERE status = 'pending'", &[]),
                count_sql("SELECT COUNT(*) AS cnt FROM lessons WHERE status = 'active'", &[]),
                count_sql("SELECT COUNT(*) AS cnt FROM lessons WHERE status = 'codified'", &[]),
                count_sql("SELECT COUNT(*) AS cnt FROM lessons WHERE kind = 'dead_end' AND status != 'superseded' AND status != 'dismissed'", &[]),
                count_sql("SELECT COUNT(*) AS cnt FROM lessons WHERE status = 'superseded'", &[]),
            )
        };

    let denom = lessons_active + lessons_codified;
    let codification_ratio = if denom > 0 {
        (lessons_codified as f64) / (denom as f64)
    } else {
        0.0
    };

    HandlerResponse::json(
        200,
        json!(StatusResponse {
            repo_filter: repo.map(ToString::to_string),
            repos_tracked,
            raw_events_total,
            raw_events_pending,
            lessons_active,
            lessons_codified,
            lessons_dead_ends,
            lessons_superseded,
            codification_ratio,
        }),
    )
}

pub fn metrics(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let mut input: MetricsRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    input.repo = normalize_and_register_repo(input.repo.as_deref(), host);
    let repo = input.repo.as_deref().filter(|s| !s.is_empty());
    let now_ms = host.now_ms() as i64;
    let min_ts = if input.days > 0 {
        now_ms.saturating_sub((input.days as i64) * 86_400_000)
    } else {
        0
    };

    // 1. Telemetry from `tool_events`
    let tev_res = match repo {
        Some(r) => host.sql_query(
            "SELECT tool, repo_id, query, paths, l0_hits, l1_hits, l2_hits,
                    response_bytes, latency_us, created_at
             FROM tool_events
             WHERE created_at >= $1 AND (repo_id = $2 OR repo_id = '')
             ORDER BY created_at DESC
             LIMIT 2000",
            &[json!(min_ts), Value::String(r.to_string())],
        ),
        None => host.sql_query(
            "SELECT tool, repo_id, query, paths, l0_hits, l1_hits, l2_hits,
                    response_bytes, latency_us, created_at
             FROM tool_events
             WHERE created_at >= $1
             ORDER BY created_at DESC
             LIMIT 2000",
            &[json!(min_ts)],
        ),
    };
    let tev_rows = tev_res.ok();
    let tev_slice = tev_rows.as_ref().map(rows_from).unwrap_or(&[]);

    let mut tool_map: BTreeMap<String, i64> = BTreeMap::new();
    let mut recall_calls = 0i64;
    let mut recall_l0_hits = 0i64;
    let mut recall_any_hits = 0i64;
    let mut recall_latencies_us: Vec<i64> = Vec::new();
    let mut recall_bytes_sum = 0i64;
    let mut recent_zero_hit_recalls: Vec<MissedRecallEntry> = Vec::new();

    for row in tev_slice {
        let tool = col_str(row, "tool");
        *tool_map.entry(tool.clone()).or_default() += 1;
        if tool == "recall" {
            recall_calls += 1;
            let l0 = col_i64(row, "l0_hits");
            let l1 = col_i64(row, "l1_hits");
            if l0 > 0 {
                recall_l0_hits += 1;
            }
            if l0 > 0 || l1 > 0 {
                recall_any_hits += 1;
            } else if recent_zero_hit_recalls.len() < 10 {
                recent_zero_hit_recalls.push(MissedRecallEntry {
                    repo_id: col_str(row, "repo_id"),
                    query: col_str(row, "query"),
                    paths: col_str_vec(row, "paths"),
                    created_at: col_i64(row, "created_at"),
                });
            }
            recall_latencies_us.push(col_i64(row, "latency_us"));
            recall_bytes_sum += col_i64(row, "response_bytes");
        }
    }

    let tool_calls_total: i64 = tool_map.values().sum();
    let mut tool_counts: Vec<ToolCountEntry> = tool_map
        .into_iter()
        .map(|(tool, calls)| ToolCountEntry { tool, calls })
        .collect();
    tool_counts.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.tool.cmp(&b.tool)));

    let recall_l0_hit_rate = if recall_calls > 0 {
        recall_l0_hits as f64 / recall_calls as f64
    } else {
        0.0
    };
    let recall_any_hit_rate = if recall_calls > 0 {
        recall_any_hits as f64 / recall_calls as f64
    } else {
        0.0
    };
    let (recall_p50_ms, recall_p95_ms) = latency_percentiles_ms(&mut recall_latencies_us);
    let recall_avg_bytes = if recall_calls > 0 {
        recall_bytes_sum / recall_calls
    } else {
        0
    };
    let recall_avg_est_tokens = recall_avg_bytes / 4;

    // 2. Lessons utilization & codification
    let lessons_res = match repo {
        Some(r) => host.sql_query(
            "SELECT id, scope, repo_id, kind, authority, title, body, paths, durable_ref,
                    status, superseded_by, codified_kind, codified_path, codified_commit,
                    helpful_count, harmful_count, created_at, updated_at,
                    recall_count, last_recalled_at
             FROM lessons
             WHERE repo_id = $1 OR scope = 'global'",
            &[Value::String(r.to_string())],
        ),
        None => host.sql_query(
            "SELECT id, scope, repo_id, kind, authority, title, body, paths, durable_ref,
                    status, superseded_by, codified_kind, codified_path, codified_commit,
                    helpful_count, harmful_count, created_at, updated_at,
                    recall_count, last_recalled_at
             FROM lessons",
            &[],
        ),
    };
    let lessons_val = lessons_res.ok();
    let all_lessons: Vec<LessonView> = lessons_val
        .as_ref()
        .map(rows_from)
        .unwrap_or(&[])
        .iter()
        .map(row_to_lesson)
        .collect();

    let live_lessons: Vec<&LessonView> = all_lessons
        .iter()
        .filter(|l| l.status == "active" || l.status == "codified")
        .collect();
    let lessons_total = all_lessons.len() as i64;
    let lessons_active = live_lessons.iter().filter(|l| l.status == "active").count() as i64;
    let lessons_codified = live_lessons.iter().filter(|l| l.status == "codified").count() as i64;
    let lessons_recalled_once_plus = live_lessons.iter().filter(|l| l.recall_count > 0).count() as i64;
    let live_count = live_lessons.len() as i64;
    let lesson_utilization_ratio = if live_count > 0 {
        lessons_recalled_once_plus as f64 / live_count as f64
    } else {
        0.0
    };
    let codification_ratio = if live_count > 0 {
        lessons_codified as f64 / live_count as f64
    } else {
        0.0
    };
    let total_lesson_recalls: i64 = all_lessons.iter().map(|l| l.recall_count).sum();
    let total_helpful_votes: i64 = all_lessons.iter().map(|l| l.helpful_count).sum();
    let total_harmful_votes: i64 = all_lessons.iter().map(|l| l.harmful_count).sum();

    // 3. Weekly human steer trend + repeat-mistake detector from `raw_events`
    let ev_res = match repo {
        Some(r) => host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at
             FROM raw_events
             WHERE repo_id = $1 AND occurred_at >= $2
             ORDER BY occurred_at DESC
             LIMIT 2000",
            &[Value::String(r.to_string()), json!(min_ts)],
        ),
        None => host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at
             FROM raw_events
             WHERE occurred_at >= $1
             ORDER BY occurred_at DESC
             LIMIT 2000",
            &[json!(min_ts)],
        ),
    };
    let ev_val = ev_res.ok();
    let raw_events: Vec<RawEventView> = ev_val
        .as_ref()
        .map(rows_from)
        .unwrap_or(&[])
        .iter()
        .map(row_to_raw_event)
        .collect();

    #[derive(Default)]
    struct WeekAgg {
        steers: i64,
        messages: i64,
        pr_reviews: i64,
        git_commits: i64,
    }
    let mut by_week: BTreeMap<String, WeekAgg> = BTreeMap::new();
    for ev in &raw_events {
        if ev.occurred_at <= 0 || ev.status == "dismissed" {
            continue;
        }
        let week = week_start_iso(ev.occurred_at);
        let entry = by_week.entry(week).or_default();
        match ev.source_kind.as_str() {
            "session_steer" => entry.steers += 1,
            "session_message" => entry.messages += 1,
            "pr_review" => entry.pr_reviews += 1,
            "git_commit" => entry.git_commits += 1,
            _ => {}
        }
    }
    let weekly_steer_trend: Vec<WeeklySteerBucket> = by_week
        .into_iter()
        .map(|(week_start, agg)| {
            let sess_total = agg.steers + agg.messages;
            let steer_ratio = if sess_total > 0 {
                agg.steers as f64 / sess_total as f64
            } else {
                0.0
            };
            WeeklySteerBucket {
                week_start,
                session_steers: agg.steers,
                session_messages: agg.messages,
                steer_ratio,
                pr_reviews: agg.pr_reviews,
                git_commits: agg.git_commits,
            }
        })
        .collect();

    // Repeat-mistake detector: steers or PR reviews occurring *after* an existing L0 lesson
    // was created and overlapping that lesson's path patterns.
    let mut repeat_mistakes: Vec<RepeatMistakeEntry> = Vec::new();
    let mut seen_pairs: HashSet<(String, String)> = HashSet::new();
    for ev in &raw_events {
        if ev.status == "dismissed"
            || (ev.source_kind != "session_steer" && ev.source_kind != "pr_review")
            || ev.paths.is_empty()
        {
            continue;
        }
        for lesson in &live_lessons {
            if lesson.paths.is_empty() || ev.occurred_at <= lesson.created_at {
                continue;
            }
            if lesson.scope != "global" && lesson.repo_id != ev.repo_id {
                continue;
            }
            let overlapping: Vec<String> = ev
                .paths
                .iter()
                .filter(|p| path_match_score(&lesson.paths, std::slice::from_ref(*p)) >= 4.0)
                .cloned()
                .collect();
            if !overlapping.is_empty()
                && seen_pairs.insert((lesson.id.clone(), ev.id.clone()))
            {
                repeat_mistakes.push(RepeatMistakeEntry {
                    lesson_id: lesson.id.clone(),
                    lesson_title: lesson.title.clone(),
                    lesson_status: lesson.status.clone(),
                    event_id: ev.id.clone(),
                    event_repo: ev.repo_id.clone(),
                    event_source: ev.source_kind.clone(),
                    event_title: ev.title.clone(),
                    overlapping_paths: overlapping,
                    event_occurred_at: ev.occurred_at,
                });
                if repeat_mistakes.len() >= 25 {
                    break;
                }
            }
        }
        if repeat_mistakes.len() >= 25 {
            break;
        }
    }

    HandlerResponse::json(
        200,
        json!(MetricsResponse {
            repo_filter: repo.map(ToString::to_string),
            days_filter: input.days,
            tool_calls_total,
            tool_counts,
            recall_calls,
            recall_l0_hit_rate,
            recall_any_hit_rate,
            recall_p50_ms,
            recall_p95_ms,
            recall_avg_bytes,
            recall_avg_est_tokens,
            recent_zero_hit_recalls,
            lessons_total,
            lessons_active,
            lessons_codified,
            lessons_recalled_once_plus,
            lesson_utilization_ratio,
            codification_ratio,
            total_lesson_recalls,
            total_helpful_votes,
            total_harmful_votes,
            weekly_steer_trend,
            repeat_mistakes,
        }),
    )
}

fn latency_percentiles_ms(samples_us: &mut [i64]) -> (f64, f64) {
    if samples_us.is_empty() {
        return (0.0, 0.0);
    }
    samples_us.sort_unstable();
    let idx = |pct: f64| -> usize {
        ((pct * (samples_us.len() - 1) as f64).round() as usize).min(samples_us.len() - 1)
    };
    let p50 = samples_us[idx(0.50)] as f64 / 1000.0;
    let p95 = samples_us[idx(0.95)] as f64 / 1000.0;
    (p50, p95)
}

/// Maps Unix epoch ms to the Monday (`YYYY-MM-DD`) starting that UTC week.
fn week_start_iso(epoch_ms: i64) -> String {
    let days = epoch_ms.div_euclid(86_400_000);
    // 1970-01-01 was a Thursday (weekday 3 when Monday = 0).
    let weekday_from_mon = (days + 3).rem_euclid(7);
    let monday_days = days - weekday_from_mon;
    civil_from_days(monday_days)
}

fn civil_from_days(z: i64) -> String {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
}
