use std::io::{BufRead, Write};
use std::path::PathBuf;

use bytes::Bytes;
use http::{Method, Request, header};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};

use crate::client::SophieClient;

const BEBOX_MCP_PROTOCOL_VERSION: &str = "2026-07-28";

/// Runs a JSON-RPC 2.0 MCP stdio bridge that accepts standard MCP clients
/// (2024-11-05, 2025-03-26, 2025-06-18, 2025-11-25, 2026-07-28) over stdin/stdout
/// and forwards `tools/list` and `tools/call` to `sophie serve`'s native `bebox`
/// `/mcp` endpoint (MCP 2026-07-28 stateless transport).
pub async fn run_stdio_bridge(
    base_url: String,
    data_dir: PathBuf,
    autostart: bool,
) -> Result<(), String> {
    let client = SophieClient::new(base_url.clone(), data_dir, autostart);
    client.ensure_running().await?;

    let mcp_url = format!("{}/mcp", base_url.trim_end_matches('/'));
    let http = Client::builder(TokioExecutor::new()).build(HttpConnector::new());

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());

    let mut client_name = "mcp-client".to_string();
    let mut client_version = "0.0.0".to_string();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => return Err(format!("stdin read error: {e}")),
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                write_json_line(&mut out, &err)?;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications have no `id` and expect no JSON-RPC response.
        if id.is_none() {
            continue;
        }
        let id = id.unwrap();

        let response = match method {
            "initialize" => {
                if let Some(info) = params.get("clientInfo") {
                    if let Some(n) = info.get("name").and_then(Value::as_str) {
                        client_name = n.to_string();
                    }
                    if let Some(v) = info.get("version").and_then(Value::as_str) {
                        client_version = v.to_string();
                    }
                }
                let requested_ver = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2025-03-26");
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": requested_ver,
                        "capabilities": {
                            "tools": { "listChanged": false }
                        },
                        "serverInfo": {
                            "name": "sophie",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": "3-tier institutional engineering memory (L0 hot cache -> L1 high-scent index -> L2 lossless event log) and self-improving flywheel backed by bebox + rodedb. Call sophie_recall before editing unfamiliar or sensitive files for L0 rules/dead-ends plus L1 raw-event scent pointers; drill down into L2 history with sophie_search or read-only sophie_sql. Record zero-hop invariants, PR decisions, and dead-ends with sophie_learn (PR decisions trump earlier session brainstorms), harden recurring pitfalls into tests/CI/scripts with sophie_codify, and rate recalled lessons with sophie_feedback. Use branch_create + batched branch_call + branch_diff + branch_rm to dry-run speculative retro passes without mutating main."
                    }
                })
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => {
                forward_to_bebox_mcp(
                    &http,
                    &mcp_url,
                    id,
                    "tools/list",
                    None,
                    params,
                    &client_name,
                    &client_version,
                )
                .await
            }
            "tools/call" => {
                let tool_name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                forward_to_bebox_mcp(
                    &http,
                    &mcp_url,
                    id,
                    "tools/call",
                    tool_name.as_deref(),
                    params,
                    &client_name,
                    &client_version,
                )
                .await
            }
            "resources/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "resources": [] } }),
            "prompts/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "prompts": [] } }),
            other => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {other}") }
            }),
        };

        write_json_line(&mut out, &response)?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn forward_to_bebox_mcp(
    http: &Client<HttpConnector, Full<Bytes>>,
    mcp_url: &str,
    id: Value,
    method: &str,
    tool_name: Option<&str>,
    mut params: Value,
    client_name: &str,
    client_version: &str,
) -> Value {
    if !params.is_object() {
        params = json!({});
    }
    if let Some(obj) = params.as_object_mut() {
        obj.insert(
            "_meta".to_string(),
            json!({
                "io.modelcontextprotocol/protocolVersion": BEBOX_MCP_PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": {
                    "name": client_name,
                    "version": client_version
                }
            }),
        );
    }

    let rpc_body = json!({
        "jsonrpc": "2.0",
        "id": id.clone(),
        "method": method,
        "params": params
    });

    let body_bytes = match serde_json::to_vec(&rpc_body) {
        Ok(b) => b,
        Err(e) => {
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32603, "message": format!("encode error: {e}") }
            });
        }
    };

    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(mcp_url)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .header("MCP-Protocol-Version", BEBOX_MCP_PROTOCOL_VERSION)
        .header("Mcp-Method", method);
    if let Some(name) = tool_name {
        builder = builder.header("Mcp-Name", name);
    }

    let req = match builder.body(Full::new(Bytes::from(body_bytes))) {
        Ok(r) => r,
        Err(e) => {
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32603, "message": format!("request build error: {e}") }
            });
        }
    };

    match http.request(req).await {
        Ok(resp) => match resp.into_body().collect().await {
            Ok(collected) => {
                let bytes = collected.to_bytes();
                serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|e| {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32603, "message": format!("invalid upstream MCP response: {e}") }
                    })
                })
            }
            Err(e) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32603, "message": format!("failed reading upstream MCP response: {e}") }
            }),
        },
        Err(e) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32603, "message": format!("upstream sophie MCP unreachable at {mcp_url}: {e}") }
        }),
    }
}

fn write_json_line(out: &mut impl Write, val: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *out, val).map_err(|e| format!("stdout serialize error: {e}"))?;
    out.write_all(b"\n")
        .map_err(|e| format!("stdout write error: {e}"))?;
    out.flush().map_err(|e| format!("stdout flush error: {e}"))
}
