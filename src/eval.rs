use std::collections::HashSet;
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::client::SophieClient;
use crate::server::{ServerOptions, run_server_with_options};
use crate::types::{
    HarvestBatchRequest, HarvestBatchResponse, LearnRequest, LearnResponse, LessonView,
    RawEventInput, RawEventView, RecallRequest, RecallResponse, RepoMeta, SearchRequest,
    SearchResponse, SqlQueryRequest, SqlQueryResponse, authority,
};

#[derive(Debug, Clone, Serialize)]
pub struct EvalOptions {
    pub repo: Option<String>,
    pub scale_events: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SuiteScore {
    pub cases: usize,
    pub recall_at_1: f64,
    pub recall_at_k: f64,
    pub k: usize,
    pub mrr: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub avg_est_tokens: i64,
    pub misses: Vec<EvalMiss>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EvalMiss {
    pub target_id: String,
    pub title: String,
    pub query: String,
    pub paths: Vec<String>,
    pub rank: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SupersessionCheck {
    pub superseded_tested: usize,
    pub leaked_count: usize,
    pub winner_recalled_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct AbstentionCheck {
    pub unrelated_lessons_returned: usize,
    pub unrelated_scent_returned: usize,
    pub response_est_tokens: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScaleBenchReport {
    pub events_seeded: usize,
    pub lessons_seeded: usize,
    pub ingest_ms: f64,
    pub ingest_events_per_sec: f64,
    pub store_bytes: u64,
    pub recall_p50_ms: f64,
    pub recall_p95_ms: f64,
    pub recall_at_1: f64,
    pub recall_mrr: f64,
    pub search_p50_ms: f64,
    pub search_p95_ms: f64,
    pub search_at_5: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct EvalReport {
    pub repo_filter: Option<String>,
    pub live_lessons_total: usize,
    pub live_events_sampled: usize,
    pub l0_path_only: SuiteScore,
    pub l0_keyword_only: SuiteScore,
    pub l0_hybrid: SuiteScore,
    pub supersession: SupersessionCheck,
    pub abstention: AbstentionCheck,
    pub l2_search: SuiteScore,
    pub scale_bench: Option<ScaleBenchReport>,
}

pub async fn run_eval(client: &SophieClient, opts: EvalOptions) -> Result<EvalReport, String> {
    client.ensure_running().await?;

    let lessons = fetch_lessons(client, opts.repo.as_deref()).await?;
    let events = fetch_sample_events(client, opts.repo.as_deref()).await?;

    let active_lessons: Vec<&LessonView> = lessons
        .iter()
        .filter(|l| l.status == "active" || l.status == "codified")
        .collect();
    let superseded_lessons: Vec<&LessonView> = lessons
        .iter()
        .filter(|l| l.status == "superseded")
        .collect();

    // 1. L0 Path-Only ("unknown unknowns")
    let mut path_acc = ScoreAcc::new(3);
    for l in &active_lessons {
        let Some(first_pat) = l.paths.first() else {
            continue;
        };
        let concrete = materialize_sample_path(first_pat);
        let req = RecallRequest {
            repo: non_empty_repo(l, opts.repo.as_deref()),
            query: None,
            paths: vec![concrete.clone()],
            include_global: true,
            include_codified: true,
            limit: 10,
            scent_limit: 0,
            record_metrics: false,
        };
        let started = Instant::now();
        let resp: RecallResponse = client.post_json("/v1/recall", &req).await?;
        let lat_ms = started.elapsed().as_secs_f64() * 1000.0;
        let bytes = serde_json::to_vec(&resp).map(|b| b.len()).unwrap_or(0);
        let rank = resp.lessons.iter().position(|x| x.id == l.id).map(|i| i + 1);
        path_acc.record(l.id.clone(), l.title.clone(), String::new(), vec![concrete], rank, lat_ms, bytes);
    }

    // 2. L0 Keyword-Only (distilled body/title tokens, no path hint)
    let mut kw_acc = ScoreAcc::new(3);
    for l in &active_lessons {
        let query = extract_probe_query(&l.title, &l.body, 3);
        if query.is_empty() {
            continue;
        }
        let req = RecallRequest {
            repo: non_empty_repo(l, opts.repo.as_deref()),
            query: Some(query.clone()),
            paths: vec![],
            include_global: true,
            include_codified: true,
            limit: 10,
            scent_limit: 0,
            record_metrics: false,
        };
        let started = Instant::now();
        let resp: RecallResponse = client.post_json("/v1/recall", &req).await?;
        let lat_ms = started.elapsed().as_secs_f64() * 1000.0;
        let bytes = serde_json::to_vec(&resp).map(|b| b.len()).unwrap_or(0);
        let rank = resp.lessons.iter().position(|x| x.id == l.id).map(|i| i + 1);
        kw_acc.record(l.id.clone(), l.title.clone(), query, vec![], rank, lat_ms, bytes);
    }

    // 3. L0 Hybrid (path + keyword)
    let mut hybrid_acc = ScoreAcc::new(3);
    for l in &active_lessons {
        let query = extract_probe_query(&l.title, &l.body, 3);
        let paths: Vec<String> = l
            .paths
            .first()
            .map(|p| vec![materialize_sample_path(p)])
            .unwrap_or_default();
        if query.is_empty() && paths.is_empty() {
            continue;
        }
        let req = RecallRequest {
            repo: non_empty_repo(l, opts.repo.as_deref()),
            query: (!query.is_empty()).then_some(query.clone()),
            paths: paths.clone(),
            include_global: true,
            include_codified: true,
            limit: 10,
            scent_limit: 5,
            record_metrics: false,
        };
        let started = Instant::now();
        let resp: RecallResponse = client.post_json("/v1/recall", &req).await?;
        let lat_ms = started.elapsed().as_secs_f64() * 1000.0;
        let bytes = serde_json::to_vec(&resp).map(|b| b.len()).unwrap_or(0);
        let rank = resp.lessons.iter().position(|x| x.id == l.id).map(|i| i + 1);
        hybrid_acc.record(l.id.clone(), l.title.clone(), query, paths, rank, lat_ms, bytes);
    }

    // 4. Supersession Integrity
    let mut leaked_count = 0usize;
    let mut winner_recalled_count = 0usize;
    for l in &superseded_lessons {
        let query = extract_probe_query(&l.title, &l.body, 4);
        let paths: Vec<String> = l
            .paths
            .first()
            .map(|p| vec![materialize_sample_path(p)])
            .unwrap_or_default();
        let req = RecallRequest {
            repo: non_empty_repo(l, opts.repo.as_deref()),
            query: (!query.is_empty()).then_some(query),
            paths,
            include_global: true,
            include_codified: true,
            limit: 15,
            scent_limit: 0,
            record_metrics: false,
        };
        let resp: RecallResponse = client.post_json("/v1/recall", &req).await?;
        if resp.lessons.iter().any(|x| x.id == l.id) {
            leaked_count += 1;
        }
        if !l.superseded_by.is_empty() && resp.lessons.iter().any(|x| x.id == l.superseded_by) {
            winner_recalled_count += 1;
        }
    }

    // 5. Abstention / Noise Check (pure alphanumeric nonsense tokens so FTS doesn't split on `_` into real words)
    let abst_req = RecallRequest {
        repo: opts.repo.clone(),
        query: Some("qxjvzkwp blorfngtz mzxqplv".to_string()),
        paths: vec!["qxjvzkwp/blorfngtz.xyz".to_string()],
        include_global: true,
        include_codified: true,
        limit: 15,
        scent_limit: 5,
        record_metrics: false,
    };
    let abst_resp: RecallResponse = client.post_json("/v1/recall", &abst_req).await?;
    let abst_bytes = serde_json::to_vec(&abst_resp).map(|b| b.len()).unwrap_or(0);

    // 6. L2 Search Precision over real `raw_events`
    let mut l2_acc = ScoreAcc::new(5);
    for ev in &events {
        let query = extract_probe_query(&ev.title, &ev.body, 4);
        if query.is_empty() {
            continue;
        }
        let req = SearchRequest {
            query: Some(query.clone()),
            repo: Some(ev.repo_id.clone()),
            source_kind: None,
            paths: vec![],
            include_dismissed: false,
            limit: 10,
            record_metrics: false,
        };
        let started = Instant::now();
        let resp: SearchResponse = client.post_json("/v1/search", &req).await?;
        let lat_ms = started.elapsed().as_secs_f64() * 1000.0;
        let bytes = serde_json::to_vec(&resp).map(|b| b.len()).unwrap_or(0);
        let rank = resp.events.iter().position(|x| x.id == ev.id).map(|i| i + 1);
        l2_acc.record(ev.id.clone(), ev.title.clone(), query, vec![], rank, lat_ms, bytes);
    }

    let scale_bench = match opts.scale_events {
        Some(n) if n > 0 => Some(run_scale_benchmark(n).await?),
        _ => None,
    };

    Ok(EvalReport {
        repo_filter: opts.repo,
        live_lessons_total: active_lessons.len(),
        live_events_sampled: events.len(),
        l0_path_only: path_acc.finish(),
        l0_keyword_only: kw_acc.finish(),
        l0_hybrid: hybrid_acc.finish(),
        supersession: SupersessionCheck {
            superseded_tested: superseded_lessons.len(),
            leaked_count,
            winner_recalled_count,
        },
        abstention: AbstentionCheck {
            unrelated_lessons_returned: abst_resp.lessons.len(),
            unrelated_scent_returned: abst_resp.related_events.len(),
            response_est_tokens: (abst_bytes / 4) as i64,
        },
        l2_search: l2_acc.finish(),
        scale_bench,
    })
}

/// Runs an isolated synthetic scale stress test in a temporary directory without touching live data.
pub async fn run_scale_benchmark(num_events: usize) -> Result<ScaleBenchReport, String> {
    let tmp = std::env::temp_dir().join(format!(
        "sophie_scale_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).map_err(|e| format!("failed creating temp dir: {e}"))?;

    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    drop(listener);
    let listen = format!("127.0.0.1:{port}");
    let base_url = format!("http://{listen}");

    let srv_dir = tmp.clone();
    let srv_listen = listen.clone();
    let handle = tokio::spawn(async move {
        let _ = run_server_with_options(srv_dir, srv_listen, ServerOptions::disabled_harvest()).await;
    });

    let client = SophieClient::new(base_url, tmp.clone(), false);
    let mut ready = false;
    for _ in 0..80 {
        if client.ping().await {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !ready {
        handle.abort();
        let _ = std::fs::remove_dir_all(&tmp);
        return Err("ephemeral benchmark server failed to start".to_string());
    }

    let result = run_scale_benchmark_inner(&client, &tmp, num_events).await;
    handle.abort();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

async fn run_scale_benchmark_inner(
    client: &SophieClient,
    tmp_dir: &Path,
    num_events: usize,
) -> Result<ScaleBenchReport, String> {
    let ingest_started = Instant::now();
    let repo = RepoMeta {
        id: "bench/synthetic".to_string(),
        root_path: "/tmp/bench/synthetic".to_string(),
        remote_url: "https://github.com/bench/synthetic".to_string(),
    };

    let sources = [
        ("pr_description", authority::PR, "decision", None),
        ("pr_review", authority::PR, "correction", None),
        ("git_commit", authority::GIT_COMMIT, "fix", None),
        ("session_steer", authority::SESSION_STEER, "correction", None),
        (
            "session_message",
            authority::SESSION_STEER,
            "message",
            Some("archived".to_string()),
        ),
    ];

    let batch_size = 200usize;
    let mut seeded_targets: Vec<(String, String)> = Vec::new();
    for chunk_start in (0..num_events).step_by(batch_size) {
        let chunk_end = (chunk_start + batch_size).min(num_events);
        let mut batch = Vec::with_capacity(chunk_end - chunk_start);
        for i in chunk_start..chunk_end {
            let (sk, auth, sig, status) = &sources[i % sources.len()];
            let module = format!("mod_{:03}", i % 60);
            let needle = format!("invariant_token_{i:05}");
            let id = format!("bench_ev_{i:06}");
            if i % (num_events / 30).max(1) == 0 && seeded_targets.len() < 30 {
                seeded_targets.push((id.clone(), needle.clone()));
            }
            batch.push(RawEventInput {
                id,
                repo_id: repo.id.clone(),
                source_kind: (*sk).to_string(),
                authority: *auth,
                signal_kind: (*sig).to_string(),
                title: format!("Synthetic event #{i} touching {module}"),
                body: format!(
                    "Subsystem {module} encountered {needle} during compaction and WAL replay."
                ),
                branch: "main".to_string(),
                durable_ref: format!("sha_{i:06}"),
                paths: vec![format!("src/{module}/engine.rs")],
                occurred_at: 1_790_000_000_000 + (i as i64 * 1000),
                initial_status: status.clone(),
            });
        }
        let _: HarvestBatchResponse = client
            .post_json(
                "/v1/harvest",
                &HarvestBatchRequest {
                    repo: Some(repo.clone()),
                    events: batch,
                    watermarks: vec![],
                },
            )
            .await?;
    }
    let ingest_ms = ingest_started.elapsed().as_secs_f64() * 1000.0;
    let ingest_events_per_sec = if ingest_ms > 0.0 {
        (num_events as f64) / (ingest_ms / 1000.0)
    } else {
        0.0
    };

    // Seed 60 lessons across modules.
    let lessons_seeded = 60usize;
    let mut lesson_probes: Vec<(String, String, String)> = Vec::new();
    for i in 0..lessons_seeded {
        let module = format!("mod_{i:03}");
        let keyword = format!("guardrail_rule_{i:03}");
        let path = format!("src/{module}/engine.rs");
        let resp: LearnResponse = client
            .post_json(
                "/v1/learn",
                &LearnRequest {
                    title: format!("Always enforce {keyword} in {module}"),
                    body: format!("Keep {keyword} checked before committing changes to {path}."),
                    repo: Some(repo.id.clone()),
                    scope: "repo".to_string(),
                    kind: if i % 5 == 0 {
                        "dead_end".to_string()
                    } else {
                        "rule".to_string()
                    },
                    authority: authority::PR,
                    paths: vec![path.clone()],
                    durable_ref: String::new(),
                    consume_event_ids: vec![],
                    supersedes: vec![],
                },
            )
            .await?;
        if i % 2 == 0 {
            lesson_probes.push((resp.lesson.id, keyword, path));
        }
    }

    let mut recall_acc = ScoreAcc::new(3);
    for (id, kw, path) in &lesson_probes {
        let started = Instant::now();
        let resp: RecallResponse = client
            .post_json(
                "/v1/recall",
                &RecallRequest {
                    repo: Some(repo.id.clone()),
                    query: Some(kw.clone()),
                    paths: vec![path.clone()],
                    include_global: true,
                    include_codified: true,
                    limit: 10,
                    scent_limit: 5,
                    record_metrics: false,
                },
            )
            .await?;
        let lat_ms = started.elapsed().as_secs_f64() * 1000.0;
        let bytes = serde_json::to_vec(&resp).map(|b| b.len()).unwrap_or(0);
        let rank = resp.lessons.iter().position(|l| &l.id == id).map(|i| i + 1);
        recall_acc.record(id.clone(), kw.clone(), kw.clone(), vec![path.clone()], rank, lat_ms, bytes);
    }
    let recall_score = recall_acc.finish();

    let mut search_acc = ScoreAcc::new(5);
    for (id, needle) in &seeded_targets {
        let started = Instant::now();
        let resp: SearchResponse = client
            .post_json(
                "/v1/search",
                &SearchRequest {
                    query: Some(needle.clone()),
                    repo: Some(repo.id.clone()),
                    source_kind: None,
                    paths: vec![],
                    include_dismissed: false,
                    limit: 10,
                    record_metrics: false,
                },
            )
            .await?;
        let lat_ms = started.elapsed().as_secs_f64() * 1000.0;
        let bytes = serde_json::to_vec(&resp).map(|b| b.len()).unwrap_or(0);
        let rank = resp.events.iter().position(|e| &e.id == id).map(|i| i + 1);
        search_acc.record(id.clone(), needle.clone(), needle.clone(), vec![], rank, lat_ms, bytes);
    }
    let search_score = search_acc.finish();

    let store_bytes = dir_size_bytes(&tmp_dir.join("sql"));

    Ok(ScaleBenchReport {
        events_seeded: num_events,
        lessons_seeded,
        ingest_ms,
        ingest_events_per_sec,
        store_bytes,
        recall_p50_ms: recall_score.p50_ms,
        recall_p95_ms: recall_score.p95_ms,
        recall_at_1: recall_score.recall_at_1,
        recall_mrr: recall_score.mrr,
        search_p50_ms: search_score.p50_ms,
        search_p95_ms: search_score.p95_ms,
        search_at_5: search_score.recall_at_k,
    })
}

pub fn print_eval(report: &EvalReport) {
    let scope = report.repo_filter.as_deref().unwrap_or("all repos");
    println!(
        "sophie eval ({scope} | {} live lessons, {} sampled L2 events)\n",
        report.live_lessons_total, report.live_events_sampled
    );
    print_suite("L0 Path-only (unknown unknowns)", &report.l0_path_only);
    print_suite("L0 Keyword-only (body/title BM25)", &report.l0_keyword_only);
    print_suite("L0 Hybrid (path + keyword)", &report.l0_hybrid);
    print_suite("L2 Search (lossless raw_events)", &report.l2_search);

    println!(
        "Supersession integrity: {}/{} superseded leaked (winner recalled: {}/{})",
        report.supersession.leaked_count,
        report.supersession.superseded_tested,
        report.supersession.winner_recalled_count,
        report.supersession.superseded_tested
    );
    println!(
        "Abstention (unrelated probe): {} lessons, {} L1 scent (~{} est tokens)",
        report.abstention.unrelated_lessons_returned,
        report.abstention.unrelated_scent_returned,
        report.abstention.response_est_tokens
    );

    if let Some(sb) = &report.scale_bench {
        println!(
            "\nIsolated Scale Benchmark ({} events, {} lessons):",
            sb.events_seeded, sb.lessons_seeded
        );
        println!(
            "  Ingest:  {:.1} ms ({:.0} events/sec) | store: {:.2} MiB",
            sb.ingest_ms,
            sb.ingest_events_per_sec,
            sb.store_bytes as f64 / (1024.0 * 1024.0)
        );
        println!(
            "  Recall:  R@1={:.0}%  MRR={:.3}  p50={:.2}ms  p95={:.2}ms",
            sb.recall_at_1 * 100.0,
            sb.recall_mrr,
            sb.recall_p50_ms,
            sb.recall_p95_ms
        );
        println!(
            "  Search:  R@5={:.0}%  p50={:.2}ms  p95={:.2}ms",
            sb.search_at_5 * 100.0,
            sb.search_p50_ms,
            sb.search_p95_ms
        );
    }
}

fn print_suite(label: &str, s: &SuiteScore) {
    if s.cases == 0 {
        println!("{label}: (no eligible cases)");
        return;
    }
    println!(
        "{label} ({} cases): R@1={:.0}%  R@{}={:.0}%  MRR={:.3}  p50={:.2}ms  p95={:.2}ms  (~{} est tok)",
        s.cases,
        s.recall_at_1 * 100.0,
        s.k,
        s.recall_at_k * 100.0,
        s.mrr,
        s.p50_ms,
        s.p95_ms,
        s.avg_est_tokens
    );
    for miss in s.misses.iter().take(5) {
        let rank_str = miss
            .rank
            .map(|r| format!("rank {r}"))
            .unwrap_or_else(|| "not returned".to_string());
        println!(
            "  miss [{rank_str}] {} — {} (q={:?}, paths={:?})",
            miss.target_id, miss.title, miss.query, miss.paths
        );
    }
}

struct ScoreAcc {
    k: usize,
    cases: usize,
    hits_1: usize,
    hits_k: usize,
    rr_sum: f64,
    latencies_ms: Vec<f64>,
    bytes_sum: usize,
    misses: Vec<EvalMiss>,
}

impl ScoreAcc {
    fn new(k: usize) -> Self {
        Self {
            k,
            cases: 0,
            hits_1: 0,
            hits_k: 0,
            rr_sum: 0.0,
            latencies_ms: Vec::new(),
            bytes_sum: 0,
            misses: Vec::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        target_id: String,
        title: String,
        query: String,
        paths: Vec<String>,
        rank: Option<usize>,
        lat_ms: f64,
        bytes: usize,
    ) {
        self.cases += 1;
        self.latencies_ms.push(lat_ms);
        self.bytes_sum += bytes;
        match rank {
            Some(1) => {
                self.hits_1 += 1;
                self.hits_k += 1;
                self.rr_sum += 1.0;
            }
            Some(r) if r <= self.k => {
                self.hits_k += 1;
                self.rr_sum += 1.0 / (r as f64);
            }
            Some(r) => {
                self.rr_sum += 1.0 / (r as f64);
                self.misses.push(EvalMiss {
                    target_id,
                    title,
                    query,
                    paths,
                    rank: Some(r),
                });
            }
            None => {
                self.misses.push(EvalMiss {
                    target_id,
                    title,
                    query,
                    paths,
                    rank: None,
                });
            }
        }
    }

    fn finish(mut self) -> SuiteScore {
        let denom = self.cases.max(1) as f64;
        self.latencies_ms
            .sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let pct = |p: f64| -> f64 {
            if self.latencies_ms.is_empty() {
                return 0.0;
            }
            let idx = ((p * (self.latencies_ms.len() - 1) as f64).round() as usize)
                .min(self.latencies_ms.len() - 1);
            self.latencies_ms[idx]
        };
        let avg_est_tokens = self
            .bytes_sum
            .checked_div(self.cases)
            .map(|avg| (avg / 4) as i64)
            .unwrap_or(0);
        SuiteScore {
            cases: self.cases,
            recall_at_1: if self.cases > 0 {
                self.hits_1 as f64 / denom
            } else {
                0.0
            },
            recall_at_k: if self.cases > 0 {
                self.hits_k as f64 / denom
            } else {
                0.0
            },
            k: self.k,
            mrr: if self.cases > 0 {
                self.rr_sum / denom
            } else {
                0.0
            },
            p50_ms: pct(0.50),
            p95_ms: pct(0.95),
            avg_est_tokens,
            misses: self.misses,
        }
    }
}

fn non_empty_repo(l: &LessonView, filter: Option<&str>) -> Option<String> {
    if !l.repo_id.is_empty() {
        Some(l.repo_id.clone())
    } else {
        filter.map(ToString::to_string)
    }
}

async fn fetch_lessons(
    client: &SophieClient,
    repo_filter: Option<&str>,
) -> Result<Vec<LessonView>, String> {
    let sql = match repo_filter {
        Some(r) => {
            let escaped = r.replace('\'', "''");
            format!(
                "SELECT id, scope, repo_id, kind, authority, title, body, paths, durable_ref,
                        status, superseded_by, codified_kind, codified_path, codified_commit,
                        helpful_count, harmful_count, created_at, updated_at,
                        recall_count, last_recalled_at
                 FROM lessons
                 WHERE repo_id = '{escaped}' OR scope = 'global'
                 ORDER BY created_at ASC"
            )
        }
        None => "SELECT id, scope, repo_id, kind, authority, title, body, paths, durable_ref,
                        status, superseded_by, codified_kind, codified_path, codified_commit,
                        helpful_count, harmful_count, created_at, updated_at,
                        recall_count, last_recalled_at
                 FROM lessons
                 ORDER BY created_at ASC"
            .to_string(),
    };
    let resp: SqlQueryResponse = client
        .post_json(
            "/v1/sql",
            &SqlQueryRequest {
                sql,
                max_rows: 500,
                record_metrics: false,
            },
        )
        .await?;
    Ok(resp.rows.iter().map(parse_lesson_row).collect())
}

async fn fetch_sample_events(
    client: &SophieClient,
    repo_filter: Option<&str>,
) -> Result<Vec<RawEventView>, String> {
    let sql = match repo_filter {
        Some(r) => {
            let escaped = r.replace('\'', "''");
            format!(
                "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                        branch, durable_ref, paths, status, occurred_at
                 FROM raw_events
                 WHERE status != 'dismissed' AND repo_id = '{escaped}'
                 ORDER BY occurred_at DESC
                 LIMIT 200"
            )
        }
        None => "SELECT id, repo_id, source_kind, authority, signal_kind, title, body,
                        branch, durable_ref, paths, status, occurred_at
                 FROM raw_events
                 WHERE status != 'dismissed'
                 ORDER BY occurred_at DESC
                 LIMIT 200"
            .to_string(),
    };
    let resp: SqlQueryResponse = client
        .post_json(
            "/v1/sql",
            &SqlQueryRequest {
                sql,
                max_rows: 200,
                record_metrics: false,
            },
        )
        .await?;

    // Pick up to 5 events per source_kind (max 25 total) for balanced L2 coverage.
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut sampled = Vec::new();
    for row in &resp.rows {
        let ev = parse_event_row(row);
        let c = counts.entry(ev.source_kind.clone()).or_default();
        if *c < 5 {
            *c += 1;
            sampled.push(ev);
            if sampled.len() >= 25 {
                break;
            }
        }
    }
    Ok(sampled)
}

/// Turns a glob pattern (e.g. `.github/workflows/*.yml`, `crates/bebox-core/src/**`) into a
/// concrete sample file path matching that glob for path-only recall evaluation.
pub fn materialize_sample_path(pattern: &str) -> String {
    let mut s = pattern.trim().to_string();
    if s.contains("**") {
        s = s.replace("**", "sub/sample");
    }
    if s.contains('*') {
        s = s.replace('*', "sample");
    }
    if s.contains('?') {
        s = s.replace('?', "x");
    }
    s
}

/// Extracts distinctive non-stopword query terms from a lesson/event (preferring body tokens
/// not verbatim in the title so keyword recall tests real retrieval rather than exact title copy).
pub fn extract_probe_query(title: &str, body: &str, max_tokens: usize) -> String {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "into", "when", "where", "your",
        "have", "will", "should", "must", "only", "also", "then", "than", "before", "after",
        "about", "over", "under", "each", "more", "some", "such", "does", "dont", "never",
        "always", "keep", "make", "sure", "avoid", "prefer", "instead", "without", "using",
        "used", "uses", "been", "being", "were", "what", "which", "while", "there", "their",
        "they", "them", "these", "those", "could", "would", "session", "commit", "merged",
        "pr", "http", "https", "github", "com",
    ];
    let tokenize = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric() && c != '_')
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| t.len() >= 4 && !t.chars().all(|c| c.is_ascii_digit()) && !STOP.contains(&t.as_str()))
            .collect()
    };

    let body_tokens = tokenize(body);
    let title_tokens = tokenize(title);
    let title_set: HashSet<String> = title_tokens.iter().cloned().collect();
    let mut picked = Vec::new();
    let mut seen = HashSet::new();

    // First prefer distinctive tokens from body that aren't verbatim title words.
    for tok in &body_tokens {
        if !title_set.contains(tok) && seen.insert(tok.clone()) {
            picked.push(tok.clone());
            if picked.len() >= max_tokens {
                return picked.join(" ");
            }
        }
    }
    // Next fill from remaining body tokens (handles short session messages where
    // `title` wraps the body with a shared `Session (<thread>): ` prefix).
    for tok in &body_tokens {
        if seen.insert(tok.clone()) {
            picked.push(tok.clone());
            if picked.len() >= max_tokens {
                return picked.join(" ");
            }
        }
    }
    // Finally fill any remaining slots from title tokens.
    for tok in &title_tokens {
        if seen.insert(tok.clone()) {
            picked.push(tok.clone());
            if picked.len() >= max_tokens {
                break;
            }
        }
    }
    picked.join(" ")
}

fn parse_lesson_row(row: &Value) -> LessonView {
    let s = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let i = |k: &str| row.get(k).and_then(Value::as_i64).unwrap_or(0);
    let paths = row
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let auth = i("authority");
    LessonView {
        id: s("id"),
        scope: s("scope"),
        repo_id: s("repo_id"),
        kind: s("kind"),
        authority: auth,
        authority_label: authority::label(auth).to_string(),
        title: s("title"),
        body: s("body"),
        paths,
        durable_ref: s("durable_ref"),
        status: s("status"),
        superseded_by: s("superseded_by"),
        codified_kind: s("codified_kind"),
        codified_path: s("codified_path"),
        codified_commit: s("codified_commit"),
        helpful_count: i("helpful_count"),
        harmful_count: i("harmful_count"),
        created_at: i("created_at"),
        updated_at: i("updated_at"),
        recall_count: i("recall_count"),
        last_recalled_at: i("last_recalled_at"),
        score: 0.0,
    }
}

fn parse_event_row(row: &Value) -> RawEventView {
    let s = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let i = |k: &str| row.get(k).and_then(Value::as_i64).unwrap_or(0);
    let paths = row
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let auth = i("authority");
    RawEventView {
        id: s("id"),
        repo_id: s("repo_id"),
        source_kind: s("source_kind"),
        authority: auth,
        authority_label: authority::label(auth).to_string(),
        signal_kind: s("signal_kind"),
        title: s("title"),
        body: s("body"),
        branch: s("branch"),
        durable_ref: s("durable_ref"),
        paths,
        status: s("status"),
        occurred_at: i("occurred_at"),
    }
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn materializes_globs_into_matching_paths() {
        assert_eq!(
            materialize_sample_path(".github/workflows/*.yml"),
            ".github/workflows/sample.yml"
        );
        assert_eq!(
            materialize_sample_path("crates/bebox-core/src/**"),
            "crates/bebox-core/src/sub/sample"
        );
        assert_eq!(materialize_sample_path("README.md"), "README.md");
    }

    #[test]
    fn extracts_distinctive_body_probe_terms() {
        let q = extract_probe_query(
            "Never use unsafe in rodedb",
            "Enforce forbid unsafe_code everywhere including page cache eviction.",
            3,
        );
        assert!(q.contains("enforce") || q.contains("forbid") || q.contains("eviction"));
    }
}
