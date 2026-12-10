//! Ephemeral in-process loopback Streamable HTTP MCP server exposing blirp's
//! cross-model `spawn_agent` tool to every connected CLI / ACP runtime.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use blirp_core::config::{McpServerConfig, McpTransport};
use serde_json::{Value as JsonValue, json};
use tokio_util::sync::CancellationToken;

use crate::tools::SubagentSpawner;

const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

/// Async callback executing a `code_exec` JavaScript snippet inside the
/// parent session's persistent [`crate::code_mode::CodeModeRuntime`].
pub type CodeModeExecutor = Arc<
    dyn Fn(
            String,
            Option<String>,
            Option<u64>,
        ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

/// Async callback executing an `ask_user` interactive prompt against the
/// parent session's approval gate.
pub type AskUserExecutor = Arc<
    dyn Fn(JsonValue) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync,
>;

struct BlirpMcpState {
    secret: String,
    session_id: String,
    spawner: Option<SubagentSpawner>,
    providers_hint: String,
    code_mode_executor: Option<CodeModeExecutor>,
    ask_user_executor: Option<AskUserExecutor>,
    shutdown: CancellationToken,
}

/// Per-turn loopback Streamable HTTP MCP server backed by blirp's unified
/// [`SubagentSpawner`]. Automatically shuts down when dropped.
pub struct BlirpMcpServer {
    url: String,
    shutdown: CancellationToken,
}

impl std::fmt::Debug for BlirpMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlirpMcpServer")
            .field("active", &!self.shutdown.is_cancelled())
            .finish()
    }
}

impl BlirpMcpServer {
    /// Start an ephemeral loopback Streamable HTTP MCP server bound to
    /// `127.0.0.1:0` with a random per-turn secret path. Dropping the returned
    /// handle cancels `shutdown` (unblocking in-flight foreground subagents).
    pub async fn start(
        spawner: SubagentSpawner,
        providers_hint: String,
        shutdown: CancellationToken,
    ) -> Result<Self, String> {
        Self::start_with_tools(Some(spawner), providers_hint, None, None, shutdown).await
    }

    /// Start an ephemeral loopback Streamable HTTP MCP server exposing
    /// `spawn_agent` and, when `code_mode_executor` is `Some`, `code_exec`.
    pub async fn start_with_code_mode(
        spawner: SubagentSpawner,
        providers_hint: String,
        code_mode_executor: Option<CodeModeExecutor>,
        shutdown: CancellationToken,
    ) -> Result<Self, String> {
        Self::start_with_tools(
            Some(spawner),
            providers_hint,
            code_mode_executor,
            None,
            shutdown,
        )
        .await
    }

    /// Start an ephemeral loopback Streamable HTTP MCP server exposing
    /// optional `spawn_agent`, optional `code_exec`, and optional `ask_user`.
    pub async fn start_with_tools(
        spawner: Option<SubagentSpawner>,
        providers_hint: String,
        code_mode_executor: Option<CodeModeExecutor>,
        ask_user_executor: Option<AskUserExecutor>,
        shutdown: CancellationToken,
    ) -> Result<Self, String> {
        let secret = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let session_id = uuid::Uuid::new_v4().to_string();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("failed to bind blirp MCP server: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("failed to read blirp MCP server addr: {e}"))?;
        let url = format!("http://{addr}/mcp/{secret}");

        let state = Arc::new(BlirpMcpState {
            secret,
            session_id,
            spawner,
            providers_hint,
            code_mode_executor,
            ask_user_executor,
            shutdown: shutdown.clone(),
        });
        let app = axum::Router::new()
            .route(
                "/mcp/{secret}",
                axum::routing::post(handle_mcp_post)
                    .delete(handle_mcp_delete)
                    .get(handle_mcp_get),
            )
            .with_state(state);

        let shutdown_task = shutdown.clone();
        tokio::spawn(async move {
            let server =
                axum::serve(listener, app).with_graceful_shutdown(shutdown_task.cancelled_owned());
            if let Err(e) = server.await {
                tracing::debug!(error = %e, "blirp MCP server stopped");
            }
        });

        Ok(Self { url, shutdown })
    }

    /// Full loopback URL (e.g. `http://127.0.0.1:54321/mcp/<secret>`).
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Build a [`McpServerConfig`] pointing at this ephemeral server.
    pub fn mcp_config(&self) -> McpServerConfig {
        McpServerConfig {
            name: "blirp".to_string(),
            enabled: true,
            transport: McpTransport::StreamableHttp,
            command: None,
            args: Vec::new(),
            url: Some(self.url.clone()),
            env: BTreeMap::new(),
        }
    }
}

impl Drop for BlirpMcpServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn secrets_match(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn json_rpc_response(body: &JsonValue, session_id: Option<&str>) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(axum::body::Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Some(sid) = session_id
        && let Ok(val) = HeaderValue::from_str(sid)
    {
        resp.headers_mut()
            .insert(HeaderName::from_static("mcp-session-id"), val);
    }
    resp
}

async fn handle_mcp_get(
    State(state): State<Arc<BlirpMcpState>>,
    Path(secret): Path<String>,
) -> StatusCode {
    if !secrets_match(&secret, &state.secret) {
        return StatusCode::NOT_FOUND;
    }
    StatusCode::METHOD_NOT_ALLOWED
}

async fn handle_mcp_delete(
    State(state): State<Arc<BlirpMcpState>>,
    Path(secret): Path<String>,
) -> StatusCode {
    if !secrets_match(&secret, &state.secret) {
        return StatusCode::NOT_FOUND;
    }
    StatusCode::OK
}

async fn handle_mcp_post(
    State(state): State<Arc<BlirpMcpState>>,
    Path(secret): Path<String>,
    body: Bytes,
) -> Response {
    if !secrets_match(&secret, &state.secret) {
        return StatusCode::NOT_FOUND.into_response();
    }

    let payload: JsonValue = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return json_rpc_response(
                &json!({
                    "jsonrpc": "2.0",
                    "id": JsonValue::Null,
                    "error": {
                        "code": -32700,
                        "message": format!("Parse error: {e}"),
                    }
                }),
                None,
            );
        }
    };

    // JSON-RPC notifications (missing or null `id`) receive 202 Accepted with an empty body.
    let id = match payload.get("id") {
        Some(v) if !v.is_null() => v.clone(),
        _ => return StatusCode::ACCEPTED.into_response(),
    };

    let method = payload
        .get("method")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    let params = payload.get("params").unwrap_or(&JsonValue::Null);

    match method {
        "initialize" => {
            let protocol_version = params
                .get("protocolVersion")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": protocol_version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "blirp",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }
            });
            json_rpc_response(&resp, Some(&state.session_id))
        }
        "ping" => json_rpc_response(
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            }),
            None,
        ),
        "tools/list" => {
            let mut tools = Vec::new();
            if state.spawner.is_some() {
                let description =
                    crate::tools::spawn_agent_description(Some(&state.providers_hint));
                let schema = crate::tools::spawn_agent_input_schema();
                tools.push(json!({
                    "name": "spawn_agent",
                    "description": description,
                    "inputSchema": schema,
                }));
            }
            if state.code_mode_executor.is_some() {
                tools.push(json!({
                    "name": "code_exec",
                    "description": crate::code_mode::code_exec_description(),
                    "inputSchema": crate::code_mode::code_exec_input_schema(),
                }));
            }
            if state.ask_user_executor.is_some() {
                tools.push(json!({
                    "name": "ask_user",
                    "description": crate::tools::ask_user_description(),
                    "inputSchema": crate::tools::ask_user_input_schema(),
                }));
            }
            json_rpc_response(
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": tools
                    }
                }),
                None,
            )
        }
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if name == "code_exec" {
                let Some(exec) = state.code_mode_executor.as_ref() else {
                    return json_rpc_response(
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32602,
                                "message": "code_exec is disabled on this session",
                            }
                        }),
                        None,
                    );
                };
                let code = args
                    .get("code")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                let description = args
                    .get("description")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string);
                let timeout_ms = args.get("timeout_ms").and_then(JsonValue::as_u64);
                let result = if code.trim().is_empty() {
                    json!({
                        "content": [{ "type": "text", "text": "missing required string argument `code`" }],
                        "isError": true,
                    })
                } else {
                    let call_res = tokio::select! {
                        biased;
                        () = state.shutdown.cancelled() => {
                            Err("parent turn cancelled before code_exec completed".to_string())
                        }
                        res = (exec)(code, description, timeout_ms) => res,
                    };
                    match call_res {
                        Ok(out_text) => json!({
                            "content": [{ "type": "text", "text": out_text }],
                            "isError": false,
                        }),
                        Err(err_msg) => json!({
                            "content": [{ "type": "text", "text": err_msg }],
                            "isError": true,
                        }),
                    }
                };
                return json_rpc_response(
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result,
                    }),
                    None,
                );
            }
            if name == "ask_user" {
                let Some(exec) = state.ask_user_executor.as_ref() else {
                    return json_rpc_response(
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32602,
                                "message": "ask_user is disabled on this session",
                            }
                        }),
                        None,
                    );
                };
                let call_res = tokio::select! {
                    biased;
                    () = state.shutdown.cancelled() => {
                        Err("parent turn cancelled before ask_user completed".to_string())
                    }
                    res = (exec)(args) => res,
                };
                let result = match call_res {
                    Ok(text) => json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": false,
                    }),
                    Err(err_msg) => json!({
                        "content": [{ "type": "text", "text": err_msg }],
                        "isError": true,
                    }),
                };
                return json_rpc_response(
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result,
                    }),
                    None,
                );
            }
            if name != "spawn_agent" {
                return json_rpc_response(
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32602,
                            "message": format!("unknown tool: {name}"),
                        }
                    }),
                    None,
                );
            }
            let Some(spawner) = state.spawner.as_ref() else {
                return json_rpc_response(
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32602,
                            "message": "spawn_agent is disabled on this session",
                        }
                    }),
                    None,
                );
            };
            let call_id = format!("blirp-mcp-{}", blirp_core::new_id());
            let result = match crate::tools::parse_spawn_agent_args(&args, call_id) {
                Err(msg) => json!({
                    "content": [{ "type": "text", "text": msg }],
                    "isError": true,
                }),
                Ok(req) => {
                    let call_res = tokio::select! {
                        biased;
                        () = state.shutdown.cancelled() => {
                            Err("parent turn ended before subagent completed".to_string())
                        }
                        res = (spawner)(req) => res,
                    };
                    match call_res {
                        Ok(final_text) => json!({
                            "content": [{ "type": "text", "text": final_text }],
                            "isError": false,
                        }),
                        Err(err_msg) => json!({
                            "content": [{ "type": "text", "text": err_msg }],
                            "isError": true,
                        }),
                    }
                }
            };
            json_rpc_response(
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                }),
                None,
            )
        }
        _ => json_rpc_response(
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not found: {method}"),
                }
            }),
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::SubagentRequest;
    use std::sync::Mutex;

    #[tokio::test]
    async fn mcp_initialize_list_and_call_spawn_agent_roundtrip() {
        let seen = Arc::new(Mutex::new(Vec::<SubagentRequest>::new()));
        let seen_clone = seen.clone();
        let spawner: SubagentSpawner = Arc::new(move |req: SubagentRequest| {
            let seen_clone = seen_clone.clone();
            Box::pin(async move {
                let should_fail = req.prompt.contains("FAIL");
                seen_clone.lock().unwrap().push(req);
                if should_fail {
                    Err("simulated child failure".to_string())
                } else {
                    Ok("child final answer".to_string())
                }
            })
        });

        let hint = "codex (gpt-5.4); antigravity (gemini-3.1-pro-high)".to_string();
        let server = BlirpMcpServer::start(spawner, hint.clone(), CancellationToken::new())
            .await
            .unwrap();
        let url = server.url().to_string();
        let cfg = server.mcp_config();
        assert_eq!(cfg.name, "blirp");
        assert!(cfg.enabled);
        assert_eq!(cfg.transport, McpTransport::StreamableHttp);
        assert_eq!(cfg.url.as_deref(), Some(url.as_str()));

        let client = reqwest::Client::new();

        // Wrong secret -> 404.
        let wrong_url = format!("{}/wrongsecret", url.rsplit_once('/').unwrap().0);
        let res = client
            .post(&wrong_url)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::NOT_FOUND);

        // GET with valid secret -> 405.
        let res = client.get(&url).send().await.unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);

        // initialize -> 200 with Mcp-Session-Id and capabilities.
        let res = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        let session_hdr = res
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        assert!(session_hdr.is_some_and(|s| !s.is_empty()));
        let init_body: JsonValue = res.json().await.unwrap();
        assert_eq!(init_body["result"]["protocolVersion"], "2025-06-18");
        assert!(init_body["result"]["capabilities"]["tools"].is_object());
        assert_eq!(init_body["result"]["serverInfo"]["name"], "blirp");

        // notifications/initialized -> 202.
        let res = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::ACCEPTED);

        // server/discover -> JSON-RPC -32601 with HTTP 200.
        let res = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "server/discover"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        let disc_body: JsonValue = res.json().await.unwrap();
        assert_eq!(disc_body["error"]["code"], -32601);

        // tools/list -> returns spawn_agent with providers_hint and shared schema.
        let res = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/list"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        let list_body: JsonValue = res.json().await.unwrap();
        let tools = list_body["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "spawn_agent");
        assert!(tools[0]["description"].as_str().unwrap().contains(&hint));
        assert_eq!(
            tools[0]["inputSchema"],
            crate::tools::spawn_agent_input_schema()
        );

        // tools/call -> invokes spawner and returns isError: false with final text.
        let res = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "spawn_agent",
                    "arguments": {
                        "description": "Audit module",
                        "prompt": "Check error handling",
                        "agent_type": "reviewer",
                        "provider_id": "antigravity",
                        "model": "gemini-3.1-pro-high"
                    }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        let call_body: JsonValue = res.json().await.unwrap();
        assert_eq!(call_body["result"]["isError"], false);
        assert_eq!(
            call_body["result"]["content"][0]["text"],
            "child final answer"
        );
        {
            let recorded = seen.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].description, "Audit module");
            assert_eq!(recorded[0].agent_type, "reviewer");
            assert_eq!(recorded[0].provider_id.as_deref(), Some("antigravity"));
            assert_eq!(recorded[0].model_id.as_deref(), Some("gemini-3.1-pro-high"));
            assert!(recorded[0].call_id.starts_with("blirp-mcp-"));
        }

        // tools/call on spawner error -> returns isError: true.
        let res = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "spawn_agent",
                    "arguments": {
                        "description": "Will fail",
                        "prompt": "Please FAIL"
                    }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        let err_body: JsonValue = res.json().await.unwrap();
        assert_eq!(err_body["result"]["isError"], true);
        assert_eq!(
            err_body["result"]["content"][0]["text"],
            "simulated child failure"
        );

        // tools/call missing prompt -> returns isError: true.
        let res = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "spawn_agent",
                    "arguments": { "description": "No prompt" }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        let missing_body: JsonValue = res.json().await.unwrap();
        assert_eq!(missing_body["result"]["isError"], true);
        assert!(
            missing_body["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("prompt")
        );

        // Drop server -> connection refused.
        drop(server);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let err = client
            .post(&url)
            .json(&json!({ "jsonrpc": "2.0", "id": 7, "method": "ping" }))
            .send()
            .await;
        assert!(
            err.is_err(),
            "server should stop accepting connections after drop"
        );
    }

    #[tokio::test]
    async fn dropping_server_cancels_shutdown_and_unblocks_inflight_call() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_clone = entered.clone();
        let shutdown = CancellationToken::new();
        let spawner: SubagentSpawner = Arc::new(move |_req: SubagentRequest| {
            let entered_clone = entered_clone.clone();
            Box::pin(async move {
                entered_clone.notify_one();
                std::future::pending::<Result<String, String>>().await
            })
        });

        let server = BlirpMcpServer::start(spawner, String::new(), shutdown.clone())
            .await
            .unwrap();
        let url = server.url().to_string();

        let client = reqwest::Client::new();
        let inflight = tokio::spawn(async move {
            client
                .post(&url)
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 99,
                    "method": "tools/call",
                    "params": {
                        "name": "spawn_agent",
                        "arguments": {
                            "description": "Long running task",
                            "prompt": "Wait forever"
                        }
                    }
                }))
                .send()
                .await
        });

        // Wait until the spawner is executing, then drop the server.
        entered.notified().await;
        assert!(!shutdown.is_cancelled());
        drop(server);
        assert!(shutdown.is_cancelled());

        let completed = tokio::time::timeout(std::time::Duration::from_secs(2), inflight)
            .await
            .expect("in-flight tools/call must unblock promptly when BlirpMcpServer is dropped")
            .unwrap();
        if let Ok(resp) = completed {
            let body: JsonValue = resp.json().await.unwrap();
            assert_eq!(body["result"]["isError"], true);
            assert!(
                body["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("parent turn ended")
            );
        }
    }

    #[tokio::test]
    async fn mcp_exposes_and_executes_code_exec_when_enabled() {
        let spawner: SubagentSpawner =
            Arc::new(|_req| Box::pin(async { Ok("unused".to_string()) }));
        let exec: CodeModeExecutor = Arc::new(|code, desc, _timeout| {
            Box::pin(async move {
                if code.contains("THROW") {
                    Err("script error".to_string())
                } else {
                    Ok(format!("ran:{}:{code}", desc.unwrap_or_default()))
                }
            })
        });
        let server = BlirpMcpServer::start_with_code_mode(
            spawner,
            String::new(),
            Some(exec),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let url = server.url().to_string();
        let client = reqwest::Client::new();

        // tools/list includes both spawn_agent and code_exec
        let list: JsonValue = client
            .post(&url)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names, vec!["spawn_agent", "code_exec"]);

        // tools/call code_exec succeeds
        let ok_res: JsonValue = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "code_exec",
                    "arguments": { "code": "1 + 1", "description": "math" }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ok_res["result"]["isError"], false);
        assert_eq!(ok_res["result"]["content"][0]["text"], "ran:math:1 + 1");

        // tools/call code_exec error returns isError: true
        let err_res: JsonValue = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "code_exec",
                    "arguments": { "code": "THROW" }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(err_res["result"]["isError"], true);
        assert_eq!(err_res["result"]["content"][0]["text"], "script error");
    }

    #[tokio::test]
    async fn mcp_exposes_and_executes_ask_user_when_enabled() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_clone = entered.clone();
        let spawner: SubagentSpawner =
            Arc::new(|_req| Box::pin(async { Ok("unused".to_string()) }));
        let ask_exec: AskUserExecutor = Arc::new(move |args| {
            let entered_clone = entered_clone.clone();
            Box::pin(async move {
                if args.get("hang").and_then(JsonValue::as_bool) == Some(true) {
                    entered_clone.notify_one();
                    return std::future::pending::<Result<String, String>>().await;
                }
                if args.get("fail").and_then(JsonValue::as_bool) == Some(true) {
                    return Err("user cancelled".to_string());
                }
                let q = args
                    .get("question")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                Ok(format!("answered:{q}"))
            })
        });
        let shutdown = CancellationToken::new();
        let server = BlirpMcpServer::start_with_tools(
            Some(spawner),
            String::new(),
            None,
            Some(ask_exec),
            shutdown.clone(),
        )
        .await
        .unwrap();
        let url = server.url().to_string();
        let client = reqwest::Client::new();

        // tools/list includes spawn_agent and ask_user
        let list: JsonValue = client
            .post(&url)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names, vec!["spawn_agent", "ask_user"]);

        // tools/call ask_user passes arguments through and returns isError: false
        let ok_res: JsonValue = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "ask_user",
                    "arguments": { "question": "Pick database?" }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ok_res["result"]["isError"], false);
        assert_eq!(
            ok_res["result"]["content"][0]["text"],
            "answered:Pick database?"
        );

        // tools/call ask_user error path returns isError: true
        let err_res: JsonValue = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "ask_user",
                    "arguments": { "fail": true }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(err_res["result"]["isError"], true);
        assert_eq!(err_res["result"]["content"][0]["text"], "user cancelled");

        // Dropping the server unblocks an in-flight ask_user call promptly
        let hang_client = client.clone();
        let hang_url = url.clone();
        let inflight = tokio::spawn(async move {
            hang_client
                .post(&hang_url)
                .json(&json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "ask_user",
                        "arguments": { "hang": true }
                    }
                }))
                .send()
                .await
        });

        entered.notified().await;
        assert!(!shutdown.is_cancelled());
        drop(server);
        assert!(shutdown.is_cancelled());

        let completed = tokio::time::timeout(std::time::Duration::from_secs(2), inflight)
            .await
            .expect("in-flight ask_user call must unblock promptly when BlirpMcpServer is dropped")
            .unwrap();
        if let Ok(resp) = completed {
            let body: JsonValue = resp.json().await.unwrap();
            assert_eq!(body["result"]["isError"], true);
            assert!(
                body["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("parent turn cancelled before ask_user completed")
            );
        }
    }

    #[tokio::test]
    async fn mcp_exposes_code_exec_without_spawn_agent_when_spawner_is_none() {
        let exec: CodeModeExecutor = Arc::new(|code, desc, _timeout| {
            Box::pin(async move { Ok(format!("ran:{}:{code}", desc.unwrap_or_default())) })
        });
        let server = BlirpMcpServer::start_with_tools(
            None,
            String::new(),
            Some(exec),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let url = server.url().to_string();
        let client = reqwest::Client::new();

        // tools/list returns ONLY ["code_exec"]
        let list: JsonValue = client
            .post(&url)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names, vec!["code_exec"]);

        // tools/call code_exec succeeds
        let ok_res: JsonValue = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "code_exec",
                    "arguments": { "code": "2 + 2", "description": "sum" }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ok_res["result"]["isError"], false);
        assert_eq!(ok_res["result"]["content"][0]["text"], "ran:sum:2 + 2");

        // tools/call spawn_agent returns JSON-RPC error -32602
        let spawn_err: JsonValue = client
            .post(&url)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "spawn_agent",
                    "arguments": { "description": "Nested", "prompt": "Do work" }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(spawn_err["error"]["code"], -32602);
        assert!(
            spawn_err["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("spawn_agent is disabled")
        );
    }
}
