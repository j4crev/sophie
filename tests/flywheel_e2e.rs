use std::net::TcpListener;
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, header};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use sophie::client::SophieClient;
use sophie::distill::{DistillOptions, DistillRunner, record_cooldown_run, run_distill};
use sophie::eval::{EvalOptions, run_eval};
use sophie::harvest::{HarvestOptions, harvest_repo};
use sophie::harvest::sessions::SessionPaths;
use sophie::server::{ServerOptions, run_server, run_server_with_options};
use sophie::types::{
    CodifyRequest, CodifyResponse, DecayPendingRequest, DecayPendingResponse, FeedbackRequest,
    FeedbackResponse, HarvestBatchRequest, HarvestBatchResponse, LearnRequest, LearnResponse,
    MetricsRequest, MetricsResponse, PendingRequest, PendingResponse, RawEventInput, RecallRequest,
    RecallResponse, RepoMeta, SearchRequest, SearchResponse, SqlQueryRequest, SqlQueryResponse,
    StatusRequest, StatusResponse, WatchListResponse, WatchMutateRequest, WatchMutateResponse,
    WatermarkGetRequest, WatermarkResponse, WatermarkSetRequest, authority,
};

fn free_local_addr() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("127.0.0.1:{port}")
}

#[tokio::test]
async fn end_to_end_flywheel_and_mcp() {
    let tmp = std::env::temp_dir().join(format!(
        "sophie_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();

    let listen = free_local_addr();
    let base_url = format!("http://{listen}");

    let server_dir = tmp.clone();
    let server_listen = listen.clone();
    let server_handle = tokio::spawn(async move {
        let _ = run_server(server_dir, server_listen).await;
    });

    let client = SophieClient::new(base_url.clone(), tmp.clone(), false);
    let mut ready = false;
    for _ in 0..50 {
        if client.ping().await {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "sophie embedded bebox server failed to boot");

    // 1. Harvest a PR decision (A1), a chore git commit (A2), and a conflicting session steer (A3).
    let harvest_resp: HarvestBatchResponse = client
        .post_json(
            "/v1/harvest",
            &HarvestBatchRequest {
                repo: Some(RepoMeta {
                    id: "j4crev/rodedb".to_string(),
                    root_path: "/home/dev/code/rodedb".to_string(),
                    remote_url: "https://github.com/j4crev/rodedb".to_string(),
                }),
                events: vec![
                    RawEventInput {
                        id: "t3_brainstorm_1".to_string(),
                        repo_id: "j4crev/rodedb".to_string(),
                        source_kind: "session_steer".to_string(),
                        authority: authority::SESSION_STEER,
                        signal_kind: "correction".to_string(),
                        title: "Session steer: maybe allow unsafe in page cache".to_string(),
                        body: "What if we use unsafe pointers in src/cache.rs for speed?"
                            .to_string(),
                        branch: "feat/cache-opt".to_string(),
                        durable_ref: String::new(),
                        paths: vec!["src/cache.rs".to_string()],
                        occurred_at: 1_700_000_001_000,
                        initial_status: None,
                    },
                    RawEventInput {
                        id: "t3_archived_msg_1".to_string(),
                        repo_id: "j4crev/rodedb".to_string(),
                        source_kind: "session_message".to_string(),
                        authority: authority::SESSION_STEER,
                        signal_kind: "message".to_string(),
                        title: "Session: passing remark about SIEVE cache eviction".to_string(),
                        body: "Remember we tuned SIEVE eviction threshold for bluebottle workloads."
                            .to_string(),
                        branch: "feat/cache-opt".to_string(),
                        durable_ref: String::new(),
                        paths: vec!["src/cache.rs".to_string()],
                        occurred_at: 1_700_000_001_500,
                        initial_status: Some("archived".to_string()),
                    },
                    RawEventInput {
                        id: "git_chore_1".to_string(),
                        repo_id: "j4crev/rodedb".to_string(),
                        source_kind: "git_commit".to_string(),
                        authority: authority::GIT_COMMIT,
                        signal_kind: "chore".to_string(),
                        title: "[abc123] chore: enforce forbid(unsafe_code) in CI".to_string(),
                        body: "Keep rodedb 100% safe Rust.".to_string(),
                        branch: "feat/cache-opt".to_string(),
                        durable_ref: "abc123".to_string(),
                        paths: vec!["src/lib.rs".to_string()],
                        occurred_at: 1_700_000_002_000,
                        initial_status: None,
                    },
                    RawEventInput {
                        id: "pr_final_1".to_string(),
                        repo_id: "j4crev/rodedb".to_string(),
                        source_kind: "pr_review".to_string(),
                        authority: authority::PR,
                        signal_kind: "correction".to_string(),
                        title: "PR #12 review: never introduce unsafe in src/cache.rs".to_string(),
                        body: "We decided to keep 100% safe Rust across rodedb, including cache.rs."
                            .to_string(),
                        branch: "feat/cache-opt".to_string(),
                        durable_ref: "https://github.com/j4crev/rodedb/pull/12".to_string(),
                        paths: vec!["src/cache.rs".to_string()],
                        occurred_at: 1_700_000_003_000,
                        initial_status: None,
                    },
                ],
                watermarks: vec![WatermarkSetRequest {
                    key: "git:j4crev/rodedb".to_string(),
                    cursor: "abc123".to_string(),
                }],
            },
        )
        .await
        .expect("harvest succeeds");

    assert_eq!(harvest_resp.inserted, 4);
    assert_eq!(harvest_resp.watermarks_saved, 1);

    // Verify watermark round-trip.
    let wm: WatermarkResponse = client
        .post_json(
            "/v1/watermarks/get",
            &WatermarkGetRequest {
                key: "git:j4crev/rodedb".to_string(),
            },
        )
        .await
        .expect("watermark get succeeds");
    assert_eq!(wm.cursor.as_deref(), Some("abc123"));

    // 2. Pending should order PR (A1) before git (A2) before session (A3) AND emit a conflict hint!
    let pending: PendingResponse = client
        .post_json(
            "/v1/pending",
            &PendingRequest {
                repo: Some("j4crev/rodedb".to_string()),
                source_kind: None,
                limit: 20,
                offset: 0,
            },
        )
        .await
        .expect("pending succeeds");
    assert_eq!(pending.events.len(), 3);
    assert_eq!(pending.total_pending, 3);
    assert_eq!(pending.offset, 0);
    assert_eq!(pending.events[0].id, "pr_final_1");
    assert_eq!(pending.events[1].id, "git_chore_1");
    assert_eq!(pending.events[2].id, "t3_brainstorm_1");
    assert_eq!(pending.conflict_hints.len(), 1);
    assert_eq!(pending.conflict_hints[0].pr_event_id, "pr_final_1");
    assert_eq!(pending.conflict_hints[0].session_event_id, "t3_brainstorm_1");

    // 2b. Pagination & cross-slice conflict hints: even with limit=1, source=pr_review, or offset=2,
    //     PR-vs-session conflict hints must still be detected against the full pending set.
    let page_pr_only: PendingResponse = client
        .post_json(
            "/v1/pending",
            &PendingRequest {
                repo: Some("j4crev/rodedb".to_string()),
                source_kind: Some("pr_review".to_string()),
                limit: 1,
                offset: 0,
            },
        )
        .await
        .expect("pending source filter succeeds");
    assert_eq!(page_pr_only.events.len(), 1);
    assert_eq!(page_pr_only.total_pending, 1);
    assert_eq!(page_pr_only.events[0].id, "pr_final_1");
    assert_eq!(page_pr_only.conflict_hints.len(), 1);
    assert_eq!(page_pr_only.conflict_hints[0].session_event_id, "t3_brainstorm_1");

    let page_offset_session: PendingResponse = client
        .post_json(
            "/v1/pending",
            &PendingRequest {
                repo: Some("j4crev/rodedb".to_string()),
                source_kind: None,
                limit: 1,
                offset: 2,
            },
        )
        .await
        .expect("pending offset pagination succeeds");
    assert_eq!(page_offset_session.events.len(), 1);
    assert_eq!(page_offset_session.total_pending, 3);
    assert_eq!(page_offset_session.offset, 2);
    assert_eq!(page_offset_session.events[0].id, "t3_brainstorm_1");
    assert_eq!(page_offset_session.conflict_hints.len(), 1);
    assert_eq!(page_offset_session.conflict_hints[0].pr_event_id, "pr_final_1");

    // 3. Learn an early tentative session lesson, then supersede it with the PR decision + add a global rule.
    let old_lesson: LearnResponse = client
        .post_json(
            "/v1/learn",
            &LearnRequest {
                title: "Consider unsafe pointers in cache".to_string(),
                body: "Early brainstorm about unsafe cache pointers.".to_string(),
                repo: Some("j4crev/rodedb".to_string()),
                scope: "repo".to_string(),
                kind: "decision".to_string(),
                authority: authority::SESSION_STEER,
                paths: vec!["src/cache.rs".to_string()],
                durable_ref: String::new(),
                consume_event_ids: vec![],
                supersedes: vec![],
            },
        )
        .await
        .expect("old lesson saved");

    let winning_lesson: LearnResponse = client
        .post_json(
            "/v1/learn",
            &LearnRequest {
                title: "Never use unsafe in rodedb".to_string(),
                body: "rodedb enforces #![forbid(unsafe_code)] everywhere, including src/cache.rs."
                    .to_string(),
                repo: Some("j4crev/rodedb".to_string()),
                scope: "repo".to_string(),
                kind: "rule".to_string(),
                authority: authority::PR,
                paths: vec!["src/*.rs".to_string()],
                durable_ref: "https://github.com/j4crev/rodedb/pull/12".to_string(),
                consume_event_ids: vec![
                    "pr_final_1".to_string(),
                    "t3_brainstorm_1".to_string(),
                ],
                supersedes: vec![old_lesson.lesson.id.clone()],
            },
        )
        .await
        .expect("winning lesson saved");
    assert_eq!(winning_lesson.consumed_events, 2);
    assert_eq!(winning_lesson.superseded_lessons, 1);

    let _global_dead_end: LearnResponse = client
        .post_json(
            "/v1/learn",
            &LearnRequest {
                title: "Dead end: custom per-language linter plugins in v1".to_string(),
                body: "Prefer repo tests and CI scripts before building custom AST linters."
                    .to_string(),
                repo: None,
                scope: "global".to_string(),
                kind: "dead_end".to_string(),
                authority: authority::MANUAL,
                paths: vec![],
                durable_ref: String::new(),
                consume_event_ids: vec![],
                supersedes: vec![],
            },
        )
        .await
        .expect("global dead-end saved");

    // 4. Codify the winning lesson & vote helpful.
    let codified: CodifyResponse = client
        .post_json(
            "/v1/codify",
            &CodifyRequest {
                lesson_id: winning_lesson.lesson.id.clone(),
                kind: "ci".to_string(),
                path: "src/lib.rs".to_string(),
                commit: "abc123".to_string(),
            },
        )
        .await
        .expect("codify succeeds");
    assert_eq!(codified.lesson.status, "codified");
    assert_eq!(codified.lesson.codified_kind, "ci");

    let fb: FeedbackResponse = client
        .post_json(
            "/v1/feedback",
            &FeedbackRequest {
                lesson_id: Some(winning_lesson.lesson.id.clone()),
                event_ids: vec![],
                vote: "helpful".to_string(),
            },
        )
        .await
        .expect("feedback succeeds");
    assert!(fb.lesson_updated);

    // 5. Recall with BM25 + path glob should return winning lesson first, increment recall_count,
    //    return L1 scent pointers into raw_events, and NEVER return superseded lesson.
    let recalled: RecallResponse = client
        .post_json(
            "/v1/recall",
            &RecallRequest {
                repo: Some("j4crev/rodedb".to_string()),
                query: Some("unsafe cache".to_string()),
                paths: vec!["src/cache.rs".to_string()],
                include_global: true,
                include_codified: true,
                limit: 10,
                scent_limit: 5,
                record_metrics: true,
            },
        )
        .await
        .expect("recall succeeds");
    assert!(
        !recalled
            .lessons
            .iter()
            .any(|l| l.id == old_lesson.lesson.id),
        "superseded lesson must not be recalled"
    );
    assert_eq!(recalled.lessons[0].id, winning_lesson.lesson.id);
    assert_eq!(recalled.lessons[0].helpful_count, 1);
    assert_eq!(recalled.lessons[0].recall_count, 1);
    assert!(
        !recalled.related_events.is_empty(),
        "expected L1 high-scent pointers in recall response"
    );

    // 5b. L2 lossless search & read-only SQL over ALL raw_events (including archived non-steer messages!).
    let l2_search: SearchResponse = client
        .post_json(
            "/v1/search",
            &SearchRequest {
                query: Some("bluebottle SIEVE".to_string()),
                repo: Some("j4crev/rodedb".to_string()),
                source_kind: None,
                paths: vec![],
                include_dismissed: false,
                limit: 10,
                record_metrics: true,
            },
        )
        .await
        .expect("L2 search succeeds");
    assert!(
        l2_search.events.iter().any(|e| e.id == "t3_archived_msg_1"),
        "archived non-steer L2 message must be findable via /v1/search"
    );

    let l2_sql: SqlQueryResponse = client
        .post_json(
            "/v1/sql",
            &SqlQueryRequest {
                sql: "SELECT id, status FROM raw_events WHERE search_text MATCH 'bluebottle' LIMIT 5".to_string(),
                max_rows: 10,
                record_metrics: true,
            },
        )
        .await
        .expect("L2 read-only SQL succeeds");
    assert_eq!(l2_sql.row_count, 1);
    assert_eq!(l2_sql.rows[0]["id"], Value::String("t3_archived_msg_1".to_string()));
    assert_eq!(l2_sql.rows[0]["status"], Value::String("archived".to_string()));

    let sql_write_err: Result<SqlQueryResponse, String> = client
        .post_json(
            "/v1/sql",
            &SqlQueryRequest {
                sql: "DELETE FROM raw_events".to_string(),
                max_rows: 10,
                record_metrics: true,
            },
        )
        .await;
    assert!(sql_write_err.is_err(), "write SQL must be rejected on /v1/sql");

    // 6. Status metrics.
    let st: StatusResponse = client
        .post_json(
            "/v1/status",
            &StatusRequest {
                repo: Some("j4crev/rodedb".to_string()),
            },
        )
        .await
        .expect("status succeeds");
    assert_eq!(st.raw_events_total, 4);
    assert_eq!(st.raw_events_pending, 1); // only git_chore_1 left pending (t3_archived_msg_1 is archived)
    assert_eq!(st.lessons_codified, 1);
    assert_eq!(st.lessons_superseded, 1);

    // 7. Native `bebox` Streamable HTTP `/mcp` (both 2025-xx and 2026-07-28)
    let http_client = Client::builder(TokioExecutor::new()).build(HttpConnector::new());

    // 7a. Standard Streamable HTTP (2025-06-18) stateless initialize + notifications/initialized.
    let init_req = Request::builder()
        .method(Method::POST)
        .uri(format!("{base_url}/mcp"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(Full::new(Bytes::from(
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 100,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "sophie-test", "version": "0.1.0" }
                }
            }))
            .unwrap(),
        )))
        .unwrap();
    let init_resp = http_client.request(init_req).await.expect("mcp initialize");
    assert_eq!(init_resp.status(), 200);
    let init_bytes = init_resp.into_body().collect().await.unwrap().to_bytes();
    let init_json: Value = serde_json::from_slice(&init_bytes).expect("valid initialize json");
    assert_eq!(init_json["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init_json["result"]["serverInfo"]["name"], "sophie");
    assert_eq!(
        init_json["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        init_json["result"]["instructions"],
        sophie::server::MCP_INSTRUCTIONS
    );

    let initialized_req = Request::builder()
        .method(Method::POST)
        .uri(format!("{base_url}/mcp"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-06-18")
        .body(Full::new(Bytes::from(
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .unwrap(),
        )))
        .unwrap();
    let initialized_resp = http_client
        .request(initialized_req)
        .await
        .expect("mcp notifications/initialized");
    assert_eq!(initialized_resp.status(), 202);

    // 7b. MCP 2026-07-28 tools/list & tools/call!
    let mcp_req = Request::builder()
        .method(Method::POST)
        .uri(format!("{base_url}/mcp"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .body(Full::new(Bytes::from(
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {},
                        "io.modelcontextprotocol/clientInfo": { "name": "sophie-test", "version": "0.1.0" }
                    }
                }
            }))
            .unwrap(),
        )))
        .unwrap();
    let mcp_resp = http_client.request(mcp_req).await.expect("mcp tools/list");
    let mcp_status = mcp_resp.status();
    let mcp_bytes = mcp_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        mcp_status,
        200,
        "mcp tools/list failed: {}",
        String::from_utf8_lossy(&mcp_bytes)
    );
    let mcp_json: Value = serde_json::from_slice(&mcp_bytes).expect("valid mcp json");
    let tools = mcp_json["result"]["tools"].as_array().expect("tools array");
    assert!(
        tools.iter().any(|t| t["name"] == "sophie_recall"),
        "sophie_recall tool must be listed on /mcp"
    );

    let call_req = Request::builder()
        .method(Method::POST)
        .uri(format!("{base_url}/mcp"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", "sophie_recall")
        .body(Full::new(Bytes::from(
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {},
                        "io.modelcontextprotocol/clientInfo": { "name": "sophie-test", "version": "0.1.0" }
                    },
                    "name": "sophie_recall",
                    "arguments": {
                        "repo": "j4crev/rodedb",
                        "query": "unsafe",
                        "paths": ["src/cache.rs"]
                    }
                }
            }))
            .unwrap(),
        )))
        .unwrap();
    let call_resp = http_client.request(call_req).await.expect("mcp tools/call");
    let call_status = call_resp.status();
    let call_bytes = call_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        call_status,
        200,
        "mcp tools/call failed: {}",
        String::from_utf8_lossy(&call_bytes)
    );
    let call_json: Value = serde_json::from_slice(&call_bytes).expect("valid mcp call json");
    assert!(
        call_json["result"]["isError"].is_null() || call_json["result"]["isError"] == false,
        "mcp call returned error: {call_json}"
    );
    let structured = &call_json["result"]["structuredContent"];
    assert_eq!(
        structured["lessons"][0]["id"],
        Value::String(winning_lesson.lesson.id.clone())
    );

    // 8. MCP-native Ephemeral CoW Branches (bebox v0.7.0) + L2 search/sql MCP tools
    assert!(
        tools.iter().any(|t| t["name"] == "sophie_search")
            && tools.iter().any(|t| t["name"] == "sophie_sql")
            && tools.iter().any(|t| t["name"] == "branch_create")
            && tools.iter().any(|t| t["name"] == "branch_call")
            && tools.iter().any(|t| t["name"] == "branch_diff")
            && tools.iter().any(|t| t["name"] == "branch_rm"),
        "expected sophie_search, sophie_sql, and MCP branch tools to be advertised on /mcp"
    );

    let mcp_call = |id: u64, tool: &str, arguments: Value| {
        let http_client = http_client.clone();
        let url = format!("{base_url}/mcp");
        let tool = tool.to_string();
        async move {
            let req = Request::builder()
                .method(Method::POST)
                .uri(url)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json")
                .header("MCP-Protocol-Version", "2026-07-28")
                .header("Mcp-Method", "tools/call")
                .header("Mcp-Name", &tool)
                .body(Full::new(Bytes::from(
                    serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "tools/call",
                        "params": {
                            "_meta": {
                                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                                "io.modelcontextprotocol/clientCapabilities": {},
                                "io.modelcontextprotocol/clientInfo": { "name": "sophie-test", "version": "0.1.0" }
                            },
                            "name": tool,
                            "arguments": arguments
                        }
                    }))
                    .unwrap(),
                )))
                .unwrap();
            let resp = http_client.request(req).await.expect("mcp tool call");
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                status,
                200,
                "mcp `{tool}` failed: {}",
                String::from_utf8_lossy(&bytes)
            );
            let parsed: Value = serde_json::from_slice(&bytes).expect("valid mcp json");
            assert!(
                parsed["result"]["isError"].is_null() || parsed["result"]["isError"] == false,
                "mcp `{tool}` returned isError: {parsed}"
            );
            parsed["result"]["structuredContent"].clone()
        }
    };

    let created = mcp_call(3, "branch_create", json!({ "ttl_secs": 120 })).await;
    let branch_id = created["branch"]["id"]
        .as_str()
        .expect("branch.id")
        .to_string();
    let branch_token = created["branch"]["token"]
        .as_str()
        .expect("branch.token")
        .to_string();

    // Run speculative learn + recall inside the CoW branch in a single batched `branch_call`.
    let batch = mcp_call(
        4,
        "branch_call",
        json!({
            "branch_id": branch_id,
            "branch_token": branch_token,
            "calls": [
                {
                    "tool": "sophie_learn",
                    "arguments": {
                        "repo": "j4crev/rodedb",
                        "kind": "pitfall",
                        "authority": 1,
                        "title": "Speculative branch-only pitfall",
                        "body": "Only exists inside the ephemeral CoW branch.",
                        "paths": ["src/store.rs"]
                    }
                },
                {
                    "tool": "sophie_recall",
                    "arguments": {
                        "repo": "j4crev/rodedb",
                        "query": "speculative branch-only",
                        "paths": ["src/store.rs"]
                    }
                }
            ]
        }),
    )
    .await;
    let results = batch["results"].as_array().expect("batch results array");
    assert_eq!(results.len(), 2, "expected 2 batched results: {batch}");
    assert_eq!(batch["succeeded"], 2, "both batched calls should succeed: {batch}");
    let branch_lesson_id = results[0]["result"]["lesson"]["id"]
        .as_str()
        .expect("branch lesson id in batch result")
        .to_string();
    let branch_recalled = results[1]["result"]["lessons"]
        .as_array()
        .expect("branch recall lessons");
    assert!(
        branch_recalled
            .iter()
            .any(|l| l["id"].as_str() == Some(branch_lesson_id.as_str())),
        "speculative lesson must be visible to recall inside the same branch: {batch}"
    );

    let diff = mcp_call(
        5,
        "branch_diff",
        json!({ "branch_id": branch_id, "branch_token": branch_token }),
    )
    .await;
    assert!(
        diff["sql"]["tables"]["lessons"]["puts"]
            .as_array()
            .is_some_and(|puts| !puts.is_empty()),
        "expected lessons put in branch_diff: {diff}"
    );

    let _ = mcp_call(
        6,
        "branch_rm",
        json!({ "branch_id": branch_id, "branch_token": branch_token }),
    )
    .await;

    // Main rodedb store must remain completely untouched by the speculative branch pass.
    let main_after: RecallResponse = client
        .post_json(
            "/v1/recall",
            &RecallRequest {
                repo: Some("j4crev/rodedb".to_string()),
                query: Some("speculative branch-only".to_string()),
                paths: vec!["src/store.rs".to_string()],
                include_global: false,
                include_codified: true,
                limit: 10,
                scent_limit: 0,
                record_metrics: true,
            },
        )
        .await
        .expect("main recall after branch_rm");
    assert!(
        !main_after.lessons.iter().any(|l| l.id == branch_lesson_id),
        "branch-only lesson must never leak into main rodedb store"
    );

    // 9. Verify live telemetry (/v1/metrics), non-polluting eval (record_metrics=false),
    //    and repeat-mistake detection for a steer occurring AFTER the lesson was created.
    let metrics_before_eval: MetricsResponse = client
        .post_json(
            "/v1/metrics",
            &MetricsRequest {
                repo: Some("j4crev/rodedb".to_string()),
                days: 0,
            },
        )
        .await
        .expect("metrics before eval");
    assert!(
        metrics_before_eval.recall_calls >= 3,
        "expected >=3 recorded recall calls (HTTP + MCP + post-branch), got {}",
        metrics_before_eval.recall_calls
    );
    assert!(
        metrics_before_eval.tool_calls_total >= 6,
        "expected recorded tool_events across recall/search/sql/learn/codify/feedback"
    );
    assert!(
        metrics_before_eval.repeat_mistakes.is_empty(),
        "earlier pre-lesson steer must not count as a repeat mistake"
    );

    let eval_report = run_eval(
        &client,
        EvalOptions {
            repo: Some("j4crev/rodedb".to_string()),
            scale_events: None,
        },
    )
    .await
    .expect("sophie eval succeeds");
    assert_eq!(eval_report.l0_path_only.cases, 1);
    assert_eq!(eval_report.l0_path_only.recall_at_1, 1.0);
    assert_eq!(eval_report.l0_hybrid.recall_at_1, 1.0);
    assert_eq!(eval_report.supersession.superseded_tested, 1);
    assert_eq!(eval_report.supersession.leaked_count, 0);
    assert_eq!(eval_report.supersession.winner_recalled_count, 1);
    assert_eq!(
        eval_report.abstention.unrelated_lessons_returned, 0,
        "zero-match recall query must cleanly abstain instead of leaking unrelated lessons"
    );
    assert_eq!(
        eval_report.abstention.unrelated_scent_returned, 0,
        "zero-match recall query must not return unrelated L1 scent events"
    );
    assert!(eval_report.l2_search.cases >= 1);

    // Confirm `run_eval` did NOT pollute `tool_events` or `lessons.recall_count`!
    let metrics_after_eval: MetricsResponse = client
        .post_json(
            "/v1/metrics",
            &MetricsRequest {
                repo: Some("j4crev/rodedb".to_string()),
                days: 0,
            },
        )
        .await
        .expect("metrics after eval");
    assert_eq!(
        metrics_before_eval.tool_calls_total, metrics_after_eval.tool_calls_total,
        "sophie eval must not write tool_events"
    );
    assert_eq!(
        metrics_before_eval.total_lesson_recalls, metrics_after_eval.total_lesson_recalls,
        "sophie eval must not increment lessons.recall_count"
    );

    // Harvest a new post-lesson steer touching src/cache.rs and verify repeat-mistake detector flags it.
    let future_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    let _: HarvestBatchResponse = client
        .post_json(
            "/v1/harvest",
            &HarvestBatchRequest {
                repo: None,
                events: vec![RawEventInput {
                    id: "t3_repeat_mistake_1".to_string(),
                    repo_id: "j4crev/rodedb".to_string(),
                    source_kind: "session_steer".to_string(),
                    authority: authority::SESSION_STEER,
                    signal_kind: "correction".to_string(),
                    title: "Session steer: stop adding unsafe block in src/cache.rs".to_string(),
                    body: "Please remove unsafe from cache.rs again.".to_string(),
                    branch: "main".to_string(),
                    durable_ref: String::new(),
                    paths: vec!["src/cache.rs".to_string()],
                    occurred_at: future_ts,
                    initial_status: None,
                }],
                watermarks: vec![],
            },
        )
        .await
        .expect("harvest post-lesson steer");

    let metrics_repeat: MetricsResponse = client
        .post_json(
            "/v1/metrics",
            &MetricsRequest {
                repo: Some("j4crev/rodedb".to_string()),
                days: 0,
            },
        )
        .await
        .expect("metrics with repeat mistake");
    assert_eq!(
        metrics_repeat.repeat_mistakes.len(),
        1,
        "expected repeat-mistake detector to flag post-lesson steer on overlapping path"
    );
    assert_eq!(
        metrics_repeat.repeat_mistakes[0].lesson_id,
        winning_lesson.lesson.id
    );
    assert_eq!(
        metrics_repeat.repeat_mistakes[0].event_id,
        "t3_repeat_mistake_1"
    );

    // Also verify `sophie_metrics` is advertised on /mcp.
    assert!(
        tools.iter().any(|t| t["name"] == "sophie_metrics"),
        "sophie_metrics tool must be advertised on /mcp"
    );

    server_handle.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn pending_decay_clustering_recall_hints_and_distill_runner() {
    let tmp = std::env::temp_dir().join(format!(
        "sophie_distill_e2e_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();

    let listen = free_local_addr();
    let base_url = format!("http://{listen}");

    let server_dir = tmp.clone();
    let server_listen = listen.clone();
    let server_handle = tokio::spawn(async move {
        let _ = run_server(server_dir, server_listen).await;
    });

    let client = SophieClient::new(base_url.clone(), tmp.clone(), false);
    let mut ready = false;
    for _ in 0..50 {
        if client.ping().await {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "sophie server failed to boot");

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let day_ms = 86_400_000_i64;
    let repo_id = "acme/distill-e2e".to_string();

    // Seed events with mixed ages & authorities to test clustering, decay, recall hints, and distill gates.
    let mut events = vec![
        // Episode 1 (branch `feat/wal-sync`, overlapping path `src/wal.rs`): PR + fresh steer + revert commit
        RawEventInput {
            id: "pr_old_sticky".to_string(),
            repo_id: repo_id.clone(),
            source_kind: "pr_review".to_string(),
            authority: authority::PR,
            signal_kind: "correction".to_string(),
            title: "PR #99 review: always fsync WAL header on rotate".to_string(),
            body: "Fsync both WAL header and directory entry on segment rotation.".to_string(),
            branch: "feat/wal-sync".to_string(),
            durable_ref: "https://github.com/acme/distill-e2e/pull/99".to_string(),
            paths: vec!["src/wal.rs".to_string()],
            occurred_at: now_ms - 60 * day_ms, // 60 days old, but A1 PR must NOT decay by default
            initial_status: None,
        },
        RawEventInput {
            id: "steer_fresh_wal".to_string(),
            repo_id: repo_id.clone(),
            source_kind: "session_steer".to_string(),
            authority: authority::SESSION_STEER,
            signal_kind: "correction".to_string(),
            title: "Session steer: maybe skip directory fsync on WAL rotate".to_string(),
            body: "Skip directory fsync during segment rotation?".to_string(),
            branch: "feat/wal-sync".to_string(),
            durable_ref: String::new(),
            paths: vec!["src/wal.rs".to_string()],
            occurred_at: now_ms - 2 * day_ms, // fresh A3 -> stays pending
            initial_status: None,
        },
        RawEventInput {
            id: "git_old_revert".to_string(),
            repo_id: repo_id.clone(),
            source_kind: "git_commit".to_string(),
            authority: authority::GIT_COMMIT,
            signal_kind: "revert".to_string(),
            title: "[rev123] revert: broken WAL rotation optimization".to_string(),
            body: "Reverted unsafe rotation shortcut.".to_string(),
            branch: "feat/wal-sync".to_string(),
            durable_ref: "rev123".to_string(),
            paths: vec!["src/wal.rs".to_string()],
            occurred_at: now_ms - 45 * day_ms, // 45 days old, but `revert` must stay sticky
            initial_status: None,
        },
        // Stale A3 session steer (>14d) -> should decay to `archived`
        RawEventInput {
            id: "steer_stale_old".to_string(),
            repo_id: repo_id.clone(),
            source_kind: "session_steer".to_string(),
            authority: authority::SESSION_STEER,
            signal_kind: "correction".to_string(),
            title: "Old steer about legacy metrics parser".to_string(),
            body: "Check legacy_metrics_token parsing edge case.".to_string(),
            branch: "main".to_string(),
            durable_ref: String::new(),
            paths: vec!["src/metrics.rs".to_string()],
            occurred_at: now_ms - 20 * day_ms,
            initial_status: None,
        },
        // Stale A2 non-revert commit (>30d) -> should decay to `archived`
        RawEventInput {
            id: "git_stale_fix".to_string(),
            repo_id: repo_id.clone(),
            source_kind: "git_commit".to_string(),
            authority: authority::GIT_COMMIT,
            signal_kind: "fix".to_string(),
            title: "[oldfix] fix: minor timeout tweak in retry loop".to_string(),
            body: "Adjusted retry jitter constant.".to_string(),
            branch: "main".to_string(),
            durable_ref: "oldfix".to_string(),
            paths: vec!["src/retry.rs".to_string()],
            occurred_at: now_ms - 40 * day_ms,
            initial_status: None,
        },
    ];

    // Add 8 more fresh session steers so after decay we still have >= 10 pending events for backlog nudge testing.
    for idx in 0..8 {
        events.push(RawEventInput {
            id: format!("steer_fresh_extra_{idx}"),
            repo_id: repo_id.clone(),
            source_kind: "session_steer".to_string(),
            authority: authority::SESSION_STEER,
            signal_kind: "correction".to_string(),
            title: format!("Fresh steer #{idx} on module_{idx}"),
            body: format!("Keep module_{idx} deterministic."),
            branch: "main".to_string(),
            durable_ref: String::new(),
            paths: vec![format!("src/mod_{idx}.rs")],
            occurred_at: now_ms - day_ms,
            initial_status: None,
        });
    }

    let harvest_resp: HarvestBatchResponse = client
        .post_json(
            "/v1/harvest",
            &HarvestBatchRequest {
                repo: Some(RepoMeta {
                    id: repo_id.clone(),
                    root_path: "/tmp/acme-distill-e2e".to_string(),
                    remote_url: "https://github.com/acme/distill-e2e".to_string(),
                }),
                events,
                watermarks: vec![],
            },
        )
        .await
        .expect("harvest succeeds");
    assert_eq!(harvest_resp.inserted, 13);

    // 1. Episode clustering in `/v1/pending`: PR + fresh steer + revert on `feat/wal-sync` coalesce into 1 cluster.
    let pending_before_decay: PendingResponse = client
        .post_json(
            "/v1/pending",
            &PendingRequest {
                repo: Some(repo_id.clone()),
                source_kind: None,
                limit: 40,
                offset: 0,
            },
        )
        .await
        .expect("pending succeeds");
    assert_eq!(pending_before_decay.total_pending, 13);
    let wal_cluster = pending_before_decay
        .clusters
        .iter()
        .find(|c| c.branch == "feat/wal-sync")
        .expect("feat/wal-sync cluster present");
    assert_eq!(wal_cluster.event_ids.len(), 3);
    assert_eq!(wal_cluster.highest_authority, authority::PR);
    assert_eq!(wal_cluster.conflict_count, 1);

    // 2. Pending TTL decay: dry-run reports 2 stale events without mutating, real run archives them losslessly into L2.
    let dry_decay: DecayPendingResponse = client
        .post_json(
            "/v1/pending/decay",
            &DecayPendingRequest {
                repo: Some(repo_id.clone()),
                dry_run: true,
                ..DecayPendingRequest::default()
            },
        )
        .await
        .expect("dry decay succeeds");
    assert!(dry_decay.dry_run);
    assert_eq!(dry_decay.archived_total, 2);
    assert_eq!(dry_decay.archived_session, 1);
    assert_eq!(dry_decay.archived_commit, 1);
    assert_eq!(dry_decay.archived_pr, 0);

    let real_decay: DecayPendingResponse = client
        .post_json(
            "/v1/pending/decay",
            &DecayPendingRequest {
                repo: Some(repo_id.clone()),
                dry_run: false,
                ..DecayPendingRequest::default()
            },
        )
        .await
        .expect("real decay succeeds");
    assert!(!real_decay.dry_run);
    assert_eq!(real_decay.archived_total, 2);
    assert_eq!(real_decay.archived_session, 1);
    assert_eq!(real_decay.archived_commit, 1);
    assert_eq!(real_decay.archived_pr, 0);

    // Idempotent zero-write repeat decay.
    let second_decay: DecayPendingResponse = client
        .post_json(
            "/v1/pending/decay",
            &DecayPendingRequest {
                repo: Some(repo_id.clone()),
                ..DecayPendingRequest::default()
            },
        )
        .await
        .expect("second decay succeeds");
    assert_eq!(second_decay.archived_total, 0);

    // Verify decayed event is STILL 100% searchable in L2 with `status == "archived"`.
    let l2_check: SearchResponse = client
        .post_json(
            "/v1/search",
            &SearchRequest {
                query: Some("legacy_metrics_token".to_string()),
                repo: Some(repo_id.clone()),
                source_kind: None,
                paths: vec![],
                include_dismissed: false,
                limit: 10,
                record_metrics: false,
            },
        )
        .await
        .expect("L2 search succeeds");
    assert_eq!(l2_check.events.len(), 1);
    assert_eq!(l2_check.events[0].id, "steer_stale_old");
    assert_eq!(l2_check.events[0].status, "archived");

    // 3. `sophie_recall` passive `pending_hint`:
    //    3a. File-local JIT match on `src/wal.rs` surfaces matching pending IDs.
    let jit_recall: RecallResponse = client
        .post_json(
            "/v1/recall",
            &RecallRequest {
                repo: Some(repo_id.clone()),
                query: Some("WAL header".to_string()),
                paths: vec!["src/wal.rs".to_string()],
                include_global: false,
                include_codified: true,
                limit: 10,
                scent_limit: 5,
                record_metrics: true,
            },
        )
        .await
        .expect("JIT recall succeeds");
    let jit_hint = jit_recall
        .pending_hint
        .expect("file-local pending_hint should be emitted");
    assert_eq!(jit_hint.repo_pending, 11);
    assert_eq!(jit_hint.pr_pending, 1);
    assert!(!jit_hint.matching_pending_ids.is_empty());

    //    3b. Repo-wide backlog nudge fires once (repo_pending=11 >= 10), then cools down on repeat call.
    let backlog_recall_1: RecallResponse = client
        .post_json(
            "/v1/recall",
            &RecallRequest {
                repo: Some(repo_id.clone()),
                query: Some("totally_unrelated_xyzzy".to_string()),
                paths: vec![],
                include_global: false,
                include_codified: true,
                limit: 5,
                scent_limit: 5,
                record_metrics: true,
            },
        )
        .await
        .expect("backlog recall 1 succeeds");
    let backlog_hint = backlog_recall_1
        .pending_hint
        .expect("backlog pending_hint should fire on first call");
    assert_eq!(backlog_hint.repo_pending, 11);
    assert!(backlog_hint.matching_pending_ids.is_empty());
    assert!(backlog_hint.nudge.contains("/sophie-distill"));

    let backlog_recall_2: RecallResponse = client
        .post_json(
            "/v1/recall",
            &RecallRequest {
                repo: Some(repo_id.clone()),
                query: Some("totally_unrelated_xyzzy".to_string()),
                paths: vec![],
                include_global: false,
                include_codified: true,
                limit: 5,
                scent_limit: 5,
                record_metrics: true,
            },
        )
        .await
        .expect("backlog recall 2 succeeds");
    assert!(
        backlog_recall_2.pending_hint.is_none(),
        "backlog nudge should be suppressed during 4h cooldown"
    );

    //    3c. Internal/eval recalls (`record_metrics: false`) suppress `pending_hint`.
    let eval_recall: RecallResponse = client
        .post_json(
            "/v1/recall",
            &RecallRequest {
                repo: Some(repo_id.clone()),
                query: Some("WAL header".to_string()),
                paths: vec!["src/wal.rs".to_string()],
                include_global: false,
                include_codified: true,
                limit: 5,
                scent_limit: 5,
                record_metrics: false,
            },
        )
        .await
        .expect("eval recall succeeds");
    assert!(eval_recall.pending_hint.is_none());

    // 4. `sophie distill` runner gates, prompt generation, dry-run, and cooldown.
    let skipped_threshold = run_distill(
        &client,
        DistillOptions {
            repo: Some(repo_id.clone()),
            runner: DistillRunner::Print,
            if_pending: 50,
            if_pr_pending: 0,
            data_dir: tmp.clone(),
            ..DistillOptions::default()
        },
    )
    .await
    .expect("distill threshold check succeeds");
    assert!(!skipped_threshold.ran);
    assert!(skipped_threshold.skipped_reason.is_some());
    assert!(skipped_threshold.prompt.is_none());

    // PR threshold overrides total threshold (`pr_pending=1 >= 1`).
    let print_distill = run_distill(
        &client,
        DistillOptions {
            repo: Some(repo_id.clone()),
            runner: DistillRunner::Print,
            if_pending: 50,
            if_pr_pending: 1,
            data_dir: tmp.clone(),
            ..DistillOptions::default()
        },
    )
    .await
    .expect("distill print succeeds");
    assert_eq!(print_distill.runner, "print");
    assert_eq!(print_distill.pending_before, 11);
    assert_eq!(print_distill.pr_pending_before, 1);
    let prompt = print_distill.prompt.expect("distill prompt generated");
    assert!(prompt.contains("acme/distill-e2e"));
    assert!(prompt.contains("feat/wal-sync"));

    // Dry-run with Claude runner previews command & prompt without spawning.
    let dry_claude = run_distill(
        &client,
        DistillOptions {
            repo: Some(repo_id.clone()),
            runner: DistillRunner::Claude,
            model: Some("haiku".to_string()),
            if_pending: 1,
            dry_run: true,
            data_dir: tmp.clone(),
            ..DistillOptions::default()
        },
    )
    .await
    .expect("distill dry-run succeeds");
    assert!(!dry_claude.ran);
    assert!(dry_claude.dry_run);
    assert_eq!(dry_claude.command.first().map(String::as_str), Some("claude"));
    assert!(dry_claude.command.contains(&"--model".to_string()));
    assert!(dry_claude.command.contains(&"haiku".to_string()));

    // Cooldown gate skips cleanly once a run is recorded.
    let now_secs = (now_ms / 1000) as u64;
    record_cooldown_run(&tmp, &repo_id, now_secs).unwrap();
    let cooled = run_distill(
        &client,
        DistillOptions {
            repo: Some(repo_id.clone()),
            runner: DistillRunner::Print,
            cooldown_hours: 24,
            data_dir: tmp.clone(),
            ..DistillOptions::default()
        },
    )
    .await
    .expect("distill cooldown check succeeds");
    assert!(!cooled.ran);
    assert!(
        cooled
            .skipped_reason
            .as_deref()
            .unwrap_or("")
            .contains("cooldown active")
    );

    server_handle.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn background_harvester_discovers_watch_dir_and_noop_is_idle_safe() {
    let tmp = std::env::temp_dir().join(format!(
        "sophie_bg_harvest_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let data_dir = tmp.join("data");
    let workspace = tmp.join("workspace");
    let repo_dir = workspace.join("demo-repo");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&repo_dir).unwrap();

    // Initialize a tiny local git repo with one commit.
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo_dir)
            .args(args)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test User"]);
    std::fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-m", "feat: initial commit"]);

    let listen = free_local_addr();
    let base_url = format!("http://{listen}");

    let server_dir = data_dir.clone();
    let server_listen = listen.clone();
    let watch_parent = workspace.clone();
    let server_handle = tokio::spawn(async move {
        let _ = run_server_with_options(
            server_dir,
            server_listen,
            ServerOptions {
                harvest_interval_secs: 60,
                harvest_initial_delay_secs: 0,
                watch_dirs: vec![watch_parent],
                session_paths: Some(SessionPaths::empty()),
                include_git: true,
                include_pr: false,
                include_sessions: false,
                harvest_limit: 20,
                ..ServerOptions::default()
            },
        )
        .await;
    });

    let client = SophieClient::new(base_url, data_dir, false);
    let mut harvested = false;
    for _ in 0..80 {
        if let Ok(st) = client
            .post_json::<StatusRequest, StatusResponse>("/v1/status", &StatusRequest { repo: None })
            .await
            && st.repos_tracked == 1
            && st.raw_events_total == 1
        {
            harvested = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        harvested,
        "background harvester should automatically discover and harvest demo-repo"
    );

    // Capture the repo's initial updated_at, then send an empty no-op harvest batch.
    let before: SqlQueryResponse = client
        .post_json(
            "/v1/sql",
            &SqlQueryRequest {
                sql: "SELECT id, root_path, remote_url, updated_at FROM repos LIMIT 1".to_string(),
                max_rows: 5,
                record_metrics: false,
            },
        )
        .await
        .expect("query repos");
    assert_eq!(before.row_count, 1);
    let repo_id = before.rows[0]["id"].as_str().unwrap().to_string();
    let root_path = before.rows[0]["root_path"].as_str().unwrap().to_string();
    let remote_url = before.rows[0]["remote_url"].as_str().unwrap().to_string();
    let updated_before = before.rows[0]["updated_at"].as_i64().unwrap();

    tokio::time::sleep(Duration::from_millis(20)).await;

    let noop: HarvestBatchResponse = client
        .post_json(
            "/v1/harvest",
            &HarvestBatchRequest {
                repo: Some(RepoMeta {
                    id: repo_id,
                    root_path,
                    remote_url,
                }),
                events: vec![],
                watermarks: vec![],
            },
        )
        .await
        .expect("no-op harvest succeeds");
    assert_eq!(noop.inserted, 0);
    assert_eq!(noop.updated, 0);

    let after: SqlQueryResponse = client
        .post_json(
            "/v1/sql",
            &SqlQueryRequest {
                sql: "SELECT updated_at FROM repos LIMIT 1".to_string(),
                max_rows: 5,
                record_metrics: false,
            },
        )
        .await
        .expect("query repos after noop");
    let updated_after = after.rows[0]["updated_at"].as_i64().unwrap();
    assert_eq!(
        updated_before, updated_after,
        "no-op harvest must not write to repos table while idle"
    );

    // Background harvest sweeps and record_metrics=false SQL queries must write zero tool_events.
    let te_count: SqlQueryResponse = client
        .post_json(
            "/v1/sql",
            &SqlQueryRequest {
                sql: "SELECT COUNT(*) AS n FROM tool_events".to_string(),
                max_rows: 5,
                record_metrics: false,
            },
        )
        .await
        .expect("query tool_events count");
    assert_eq!(
        te_count.rows[0]["n"].as_i64().unwrap_or(-1),
        0,
        "background harvest sweeps and internal SQL queries must not write tool_events"
    );

    // Verify /health version matches crate version.
    let health = client.health().await.expect("/health responds");
    assert_eq!(
        health["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );

    // Verify persistent watched_dirs add / list / idempotent re-add / remove.
    let w_add: WatchMutateResponse = client
        .post_json(
            "/v1/watch/add",
            &WatchMutateRequest {
                path: workspace.display().to_string(),
            },
        )
        .await
        .expect("watch add");
    assert!(w_add.changed);

    let w_add_again: WatchMutateResponse = client
        .post_json(
            "/v1/watch/add",
            &WatchMutateRequest {
                path: workspace.display().to_string(),
            },
        )
        .await
        .expect("watch add idempotent");
    assert!(!w_add_again.changed);

    let w_list: WatchListResponse = client
        .post_json("/v1/watch/list", &json!({}))
        .await
        .expect("watch list");
    assert_eq!(w_list.dirs.len(), 1);
    assert_eq!(w_list.dirs[0].path, workspace.display().to_string());

    let w_rm: WatchMutateResponse = client
        .post_json(
            "/v1/watch/remove",
            &WatchMutateRequest {
                path: workspace.display().to_string(),
            },
        )
        .await
        .expect("watch remove");
    assert!(w_rm.changed);

    // Verify auto-registering a second local git repo on recall when passed as a directory path.
    let second_repo = tmp.join("second-repo");
    std::fs::create_dir_all(&second_repo).unwrap();
    let init_out = std::process::Command::new("git")
        .arg("-C")
        .arg(&second_repo)
        .args(["init", "-b", "main"])
        .output()
        .expect("git init second repo");
    assert!(init_out.status.success());

    let _: RecallResponse = client
        .post_json(
            "/v1/recall",
            &RecallRequest {
                repo: Some(second_repo.display().to_string()),
                query: None,
                paths: vec![],
                include_global: true,
                include_codified: true,
                limit: 5,
                scent_limit: 0,
                record_metrics: true,
            },
        )
        .await
        .expect("recall with local repo path succeeds");

    let tracked_after: SqlQueryResponse = client
        .post_json(
            "/v1/sql",
            &SqlQueryRequest {
                sql: "SELECT id FROM repos ORDER BY id ASC".to_string(),
                max_rows: 10,
                record_metrics: false,
            },
        )
        .await
        .expect("query tracked repos");
    assert!(
        tracked_after
            .rows
            .iter()
            .any(|r| r["id"].as_str() == Some("local/second-repo")),
        "recall with local path must auto-register repo: {:?}",
        tracked_after.rows
    );

    server_handle.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn initial_harvest_caps_to_14d_archived_and_subsequent_harvest_enters_pending() {
    let tmp = std::env::temp_dir().join(format!(
        "sophie_init_backfill_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let data_dir = tmp.join("data");
    let repo_dir = tmp.join("sample-repo");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&repo_dir).unwrap();

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let old_date = format!("{} +0000", now_secs - 30 * 86_400);
    let recent_date = format!("{} +0000", now_secs - 2 * 86_400);

    let run_git = |args: &[&str], date: Option<&str>| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(&repo_dir).args(args);
        if let Some(d) = date {
            cmd.env("GIT_AUTHOR_DATE", d).env("GIT_COMMITTER_DATE", d);
        }
        let out = cmd.output().expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_git(&["init", "-b", "main"], None);
    run_git(&["config", "user.email", "test@example.com"], None);
    run_git(&["config", "user.name", "Test User"], None);

    std::fs::write(repo_dir.join("old.rs"), "fn old() {}\n").unwrap();
    run_git(&["add", "old.rs"], None);
    run_git(&["commit", "-m", "fix: ancient bug from 30 days ago"], Some(&old_date));

    std::fs::write(repo_dir.join("recent.rs"), "fn recent() {}\n").unwrap();
    run_git(&["add", "recent.rs"], None);
    run_git(
        &["commit", "-m", "fix: recent bug from 2 days ago"],
        Some(&recent_date),
    );

    let listen = free_local_addr();
    let base_url = format!("http://{listen}");
    let server_dir = data_dir.clone();
    let server_listen = listen.clone();
    let server_handle = tokio::spawn(async move {
        let _ = run_server(server_dir, server_listen).await;
    });

    let client = SophieClient::new(base_url, data_dir, false);
    let mut ready = false;
    for _ in 0..50 {
        if client.ping().await {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ready, "sophie server failed to boot");

    // 1. Initial harvest (no watermark): only grabs the last 14d and routes straight to `archived`.
    let first = harvest_repo(
        &client,
        HarvestOptions {
            repo_path: repo_dir.clone(),
            include_git: true,
            include_pr: false,
            include_sessions: false,
            limit: 50,
            full: false,
        },
    )
    .await
    .expect("initial harvest succeeds");
    assert_eq!(first.result.inserted, 1);

    let st1: StatusResponse = client
        .post_json("/v1/status", &StatusRequest { repo: None })
        .await
        .expect("status 1 succeeds");
    assert_eq!(st1.raw_events_total, 1);
    assert_eq!(st1.raw_events_pending, 0);

    let l2: SearchResponse = client
        .post_json(
            "/v1/search",
            &SearchRequest {
                query: Some("recent bug".to_string()),
                repo: None,
                source_kind: None,
                paths: vec![],
                include_dismissed: false,
                limit: 10,
                record_metrics: false,
            },
        )
        .await
        .expect("L2 search succeeds");
    assert_eq!(l2.events.len(), 1);
    assert_eq!(l2.events[0].status, "archived");

    // 2. Subsequent harvest (watermark exists): new `fix:` commit enters `pending` normally.
    std::fs::write(repo_dir.join("new.rs"), "fn brand_new() {}\n").unwrap();
    run_git(&["add", "new.rs"], None);
    run_git(&["commit", "-m", "fix: brand new regression fix"], None);

    let second = harvest_repo(
        &client,
        HarvestOptions {
            repo_path: repo_dir.clone(),
            include_git: true,
            include_pr: false,
            include_sessions: false,
            limit: 50,
            full: false,
        },
    )
    .await
    .expect("incremental harvest succeeds");
    assert_eq!(second.result.inserted, 1);

    let st2: StatusResponse = client
        .post_json("/v1/status", &StatusRequest { repo: None })
        .await
        .expect("status 2 succeeds");
    assert_eq!(st2.raw_events_total, 2);
    assert_eq!(st2.raw_events_pending, 1);

    server_handle.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}
