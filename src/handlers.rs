use std::collections::HashSet;

use bebox_abi::{BoxHost, HandlerRequest, HandlerResponse};
use bebox_runtime::BeboxEngine;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::harvest::{resolve_repo_meta, truncate_chars};
use crate::types::{
    CodifyRequest, CodifyResponse, ConflictHint, EventScent, FeedbackRequest, FeedbackResponse,
    HarvestBatchRequest, HarvestBatchResponse, LearnRequest, LearnResponse, LessonView,
    PendingRequest, PendingResponse, RawEventView, RecallRequest, RecallResponse,
    RegisterRepoResponse, RepoMeta, SearchRequest, SearchResponse, SqlQueryRequest,
    SqlQueryResponse, StatusRequest, StatusResponse, SupersedeRequest, SupersedeResponse,
    WatchDirEntry, WatchListResponse, WatchMutateRequest, WatchMutateResponse, WatermarkGetRequest,
    WatermarkResponse, WatermarkSetRequest, authority, build_search_text, deterministic_id,
    path_match_score, sanitize_fts_query, validate_readonly_sql,
};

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
    engine.native.register("handlers/sophie.rs#learn", learn);
    engine.native.register("handlers/sophie.rs#codify", codify);
    engine.native.register("handlers/sophie.rs#supersede", supersede);
    engine.native.register("handlers/sophie.rs#feedback", feedback);
    engine.native.register("handlers/sophie.rs#status", status);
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
    let mut filtered: Vec<LessonView> = candidates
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
    for l in &mut filtered {
        let bm25_bonus = l.score * 4.0;
        let path_bonus = path_match_score(&l.paths, &input.paths);
        // If caller asked for specific paths and lesson has non-empty paths that don't match at all, demote it.
        let path_mismatch_penalty =
            if !input.paths.is_empty() && !l.paths.is_empty() && path_bonus == 0.0 {
                -5.0
            } else {
                0.0
            };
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

        l.score = bm25_bonus
            + query_fallback
            + path_bonus
            + path_mismatch_penalty
            + authority_bonus
            + net_votes
            + codified_bonus
            + dead_end_bonus
            + hotness_bonus;
    }

    // If a query was supplied, drop rows with zero textual relevance AND zero path relevance.
    if sanitized_query.is_some() {
        let has_any_positive = filtered.iter().any(|l| l.score > 4.0);
        if has_any_positive {
            filtered.retain(|l| l.score > 3.5);
        }
    }

    filtered.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.authority.cmp(&b.authority))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });

    let total_matched = filtered.len();
    filtered.truncate(limit);

    // Update L0 hot-cache access counters for returned lessons.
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

    HandlerResponse::json(
        200,
        json!(RecallResponse {
            lessons: filtered,
            total_matched,
            related_events,
        }),
    )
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
    HandlerResponse::json(
        200,
        json!(SearchResponse {
            events,
            total_matched,
        }),
    )
}

pub fn sql_query(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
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

    HandlerResponse::json(
        200,
        json!(SqlQueryResponse {
            rows,
            row_count,
            truncated,
        }),
    )
}

pub fn pending(req: &HandlerRequest, host: &dyn BoxHost) -> HandlerResponse {
    let mut input: PendingRequest = match parse_body(req) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    input.repo = normalize_and_register_repo(input.repo.as_deref(), host);
    let limit = input.limit.clamp(1, 200) as i64;

    let res = match (&input.repo, &input.source_kind) {
        (Some(repo), Some(kind)) if !repo.is_empty() && !kind.is_empty() => host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at
             FROM raw_events
             WHERE repo_id = $1 AND status = 'pending' AND source_kind = $2
             ORDER BY authority ASC, occurred_at DESC
             LIMIT $3",
            &[
                Value::String(repo.clone()),
                Value::String(kind.clone()),
                json!(limit),
            ],
        ),
        (Some(repo), _) if !repo.is_empty() => host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at
             FROM raw_events
             WHERE repo_id = $1 AND status = 'pending'
             ORDER BY authority ASC, occurred_at DESC
             LIMIT $2",
            &[Value::String(repo.clone()), json!(limit)],
        ),
        (_, Some(kind)) if !kind.is_empty() => host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at
             FROM raw_events
             WHERE status = 'pending' AND source_kind = $1
             ORDER BY authority ASC, occurred_at DESC
             LIMIT $2",
            &[Value::String(kind.clone()), json!(limit)],
        ),
        _ => host.sql_query(
            "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                    branch, durable_ref, paths, status, occurred_at
             FROM raw_events
             WHERE status = 'pending'
             ORDER BY authority ASC, occurred_at DESC
             LIMIT $1",
            &[json!(limit)],
        ),
    };

    let val = match res {
        Ok(v) => v,
        Err(e) => return err_500(e),
    };

    let events: Vec<RawEventView> = rows_from(&val).iter().map(row_to_raw_event).collect();
    let conflict_hints = detect_pr_session_conflicts(&events);

    HandlerResponse::json(
        200,
        json!(PendingResponse {
            events,
            conflict_hints,
            precedence_rule: "Authority 1 (PR descriptions & review comments) trumps Authority 2 (git commits) and Authority 3 (session steers) whenever they conflict on the same topic, branch, or files.".to_string(),
        }),
    )
}

fn detect_pr_session_conflicts(events: &[RawEventView]) -> Vec<ConflictHint> {
    let pr_events: Vec<&RawEventView> = events
        .iter()
        .filter(|e| e.authority == authority::PR)
        .collect();
    let session_events: Vec<&RawEventView> = events
        .iter()
        .filter(|e| e.authority == authority::SESSION_STEER)
        .collect();

    let mut hints = Vec::new();
    for pr in &pr_events {
        let pr_paths: HashSet<&str> = pr.paths.iter().map(String::as_str).collect();
        for sess in &session_events {
            if pr.repo_id != sess.repo_id {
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

    HandlerResponse::json(
        200,
        json!(LearnResponse {
            lesson: row_to_lesson(row),
            consumed_events,
            superseded_lessons,
        }),
    )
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
    HandlerResponse::json(200, json!(CodifyResponse { lesson: row_to_lesson(row) }))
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

    HandlerResponse::json(
        200,
        json!(FeedbackResponse {
            lesson_updated,
            events_dismissed,
        }),
    )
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
