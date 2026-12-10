//! `blirp acp`: Agent Client Protocol (ACP) v1 JSON-RPC 2.0 server over stdio
//! backed by a local `HarnessManager` + `Store`.

use anyhow::Context as _;
use blirp_agent::{HarnessManager, StartHarnessSession};
use blirp_core::config::Config;
use blirp_core::model::{
    ApprovalDecision, EngineKind, HarnessEvent, PermissionMode, PromptQueueMode, Session,
    SessionOrigin, SessionStatus, StopReason,
};
use blirp_core::paths::Paths;
use blirp_core::store::{NonProjectDirs, Store};
use serde_json::{Value as JsonValue, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Mutex, oneshot};

#[derive(clap::Args)]
pub struct AcpArgs {
    /// Default working directory for sessions when `session/new` omits `cwd`.
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Default provider id (defaults to `harness.default_provider`).
    #[arg(long)]
    pub provider: Option<String>,
    /// Default model id (defaults to `harness.default_model`).
    #[arg(long)]
    pub model: Option<String>,
}

/// Build the ACP v1 `initialize` JSON-RPC 2.0 response payload.
pub fn build_initialize_response(id: JsonValue) -> JsonValue {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": false,
                "promptCapabilities": {
                    "image": false,
                    "audio": false,
                    "embeddedContext": true,
                }
            },
            "agentInfo": {
                "name": "blirp",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    })
}

fn jsonrpc_error(id: JsonValue, code: i64, message: impl Into<String>) -> JsonValue {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn acp_stop_reason(reason: StopReason) -> &'static str {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::Cancelled => "cancelled",
        StopReason::Error => "end_turn",
    }
}

fn parse_permission_response(msg: &JsonValue) -> ApprovalDecision {
    if msg.get("error").is_some() {
        return ApprovalDecision::Deny;
    }
    let outcome = msg.pointer("/result/outcome");
    if outcome
        .and_then(|o| o.get("outcome"))
        .and_then(JsonValue::as_str)
        != Some("selected")
    {
        return ApprovalDecision::Deny;
    }
    match outcome
        .and_then(|o| o.get("optionId"))
        .and_then(JsonValue::as_str)
    {
        Some("allow_once") => ApprovalDecision::AllowOnce,
        Some("allow_always") | Some("allow_session") => ApprovalDecision::AllowSession,
        Some("allow_project") => ApprovalDecision::AllowProject,
        _ => ApprovalDecision::Deny,
    }
}

async fn write_frame(stdout: &Arc<Mutex<tokio::io::Stdout>>, frame: &JsonValue) {
    let Ok(mut line) = serde_json::to_string(frame) else {
        return;
    };
    line.push('\n');
    let mut out = stdout.lock().await;
    let _ = out.write_all(line.as_bytes()).await;
    let _ = out.flush().await;
}

fn extract_prompt_text(params: &JsonValue) -> String {
    if let Some(arr) = params.get("prompt").and_then(JsonValue::as_array) {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(text) = item.get("text").and_then(JsonValue::as_str) {
                parts.push(text.to_string());
            } else if let Some(text) = item
                .get("resource")
                .and_then(|r| r.get("text"))
                .and_then(JsonValue::as_str)
            {
                parts.push(text.to_string());
            }
        }
        return parts.join("\n");
    }
    params
        .get("prompt")
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .unwrap_or_default()
}

pub async fn run(paths: &Paths, args: AcpArgs) -> anyhow::Result<ExitCode> {
    paths.ensure_dirs()?;
    let config = Config::load_or_init(&paths.config_file())?;
    let store = Arc::new(
        Store::open(&paths.db_file())
            .with_context(|| format!("open database {}", paths.db_file().display()))?,
    );
    let machine_id = super::run::resolve_machine_id(&store, &config)?;
    let harness = HarnessManager::new(paths.clone(), store.clone(), config.clone(), None)
        .context("initialize harness manager")?;
    harness.sync_mcp().await;

    let default_dir = match args.dir {
        Some(d) => dunce::canonicalize(&d).unwrap_or(d),
        None => std::env::current_dir().unwrap_or_else(|_| paths.home().to_path_buf()),
    };
    let default_provider = args
        .provider
        .unwrap_or_else(|| config.harness.default_provider.clone());
    let default_model = args
        .model
        .unwrap_or_else(|| config.harness.default_model.clone());

    let stdout = Arc::new(Mutex::new(tokio::io::stdout()));
    let pending_perms: Arc<Mutex<HashMap<u64, oneshot::Sender<ApprovalDecision>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let next_rpc_id = Arc::new(AtomicU64::new(1));
    let mut session_locks: HashMap<String, Arc<Mutex<()>>> = HashMap::new();
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: JsonValue = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_frame(
                    &stdout,
                    &jsonrpc_error(JsonValue::Null, -32700, format!("parse error: {e}")),
                )
                .await;
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(JsonValue::as_str) else {
            // Client JSON-RPC response to a server-initiated request (e.g. `session/request_permission`).
            if let Some(rpc_id) = id.as_ref().and_then(JsonValue::as_u64) {
                let tx = pending_perms.lock().await.remove(&rpc_id);
                if let Some(tx) = tx {
                    let _ = tx.send(parse_permission_response(&msg));
                }
            }
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => {
                if let Some(id) = id {
                    write_frame(&stdout, &build_initialize_response(id)).await;
                }
            }
            "session/new" => {
                let Some(id) = id else { continue };
                let cwd = params
                    .get("cwd")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| default_dir.clone());
                let cwd = dunce::canonicalize(&cwd).unwrap_or(cwd);

                let dirs = NonProjectDirs::launch().with_workspaces(&paths.workspaces_dir());
                let resolved = match store.resolve_project_with(
                    &machine_id,
                    &config.machine.name,
                    &cwd,
                    &dirs,
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        write_frame(
                            &stdout,
                            &jsonrpc_error(id, -32000, format!("resolve project failed: {e}")),
                        )
                        .await;
                        continue;
                    }
                };

                let engine_kind =
                    if blirp_agent::catalog::is_native_provider(&default_provider, &config) {
                        EngineKind::Native
                    } else {
                        EngineKind::Runtime
                    };
                let context_limit =
                    blirp_agent::catalog::lookup_model(&default_provider, &default_model)
                        .map_or(0, |m| m.context_limit);
                let now = blirp_core::now_ms();
                let session = Session {
                    id: blirp_core::new_id(),
                    project_id: resolved.project.id,
                    machine_id: machine_id.clone(),
                    agent: default_provider.clone(),
                    agent_session_id: None,
                    origin: SessionOrigin::Blirp,
                    cwd: cwd.display().to_string(),
                    title: None,
                    status: SessionStatus::Idle,
                    branch: blirp_core::git::current_branch(&cwd),
                    worktree: None,
                    transcript_path: None,
                    started_at: now,
                    ended_at: None,
                    last_activity_at: now,
                    exit_code: None,
                    summary: None,
                    distilled_through_seq: blirp_core::model::NOT_DISTILLED,
                    tokens_in: 0,
                    tokens_out: 0,
                    cost_usd: 0.0,
                    parent_session_id: None,
                    stopped_by_user: false,
                    title_updated_at: 0,
                    project_updated_at: 0,
                    compacted_at: None,
                    context_near_full_at: None,
                    engine_kind,
                    provider_id: Some(default_provider.clone()),
                    model_id: Some(default_model.clone()),
                    effort: Some(config.harness.default_effort),
                    permission_mode: Some(PermissionMode::AutoEdit),
                    context_used: 0,
                    context_limit,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    spawned_by_tool_call_id: None,
                    agent_type: None,
                    code_mode: config.harness.code_mode,
                };
                if let Err(e) = store.insert_session(&session) {
                    write_frame(
                        &stdout,
                        &jsonrpc_error(id, -32000, format!("create session failed: {e}")),
                    )
                    .await;
                    continue;
                }
                let inject_memory = config.memory.inject_enabled(&default_provider);
                if let Err(e) = harness.start_session(StartHarnessSession {
                    session: session.clone(),
                    cwd,
                    initial_prompt: None,
                    inject_memory,
                    handoff_markdown: None,
                    extra_env: Vec::new(),
                }) {
                    write_frame(
                        &stdout,
                        &jsonrpc_error(id, -32000, format!("start session failed: {e}")),
                    )
                    .await;
                    continue;
                }
                write_frame(
                    &stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "sessionId": session.id,
                            "models": {
                                "currentModelId": format!("{default_provider}/{default_model}"),
                            }
                        }
                    }),
                )
                .await;
            }
            "session/set_model" => {
                let Some(id) = id else { continue };
                let session_id = params
                    .get("sessionId")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let raw_model = params
                    .get("modelId")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .trim();
                if session_id.is_empty() || raw_model.is_empty() {
                    write_frame(
                        &stdout,
                        &jsonrpc_error(id, -32602, "sessionId and modelId are required"),
                    )
                    .await;
                    continue;
                }
                let (provider, model) = match raw_model.split_once('/') {
                    Some((p, m)) if !p.is_empty() && !m.is_empty() => (p, m),
                    _ => (default_provider.as_str(), raw_model),
                };
                match harness.switch_model(session_id, provider, model) {
                    Ok(_) => {
                        write_frame(
                            &stdout,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {}
                            }),
                        )
                        .await;
                    }
                    Err(e) => {
                        write_frame(&stdout, &jsonrpc_error(id, -32000, e.to_string())).await;
                    }
                }
            }
            "session/prompt" => {
                let Some(id) = id else { continue };
                let session_id = params
                    .get("sessionId")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                let text = extract_prompt_text(&params);
                if session_id.is_empty() || text.trim().is_empty() {
                    write_frame(
                        &stdout,
                        &jsonrpc_error(id, -32602, "sessionId and prompt text are required"),
                    )
                    .await;
                    continue;
                }
                let live = match harness.ensure_live_session(&session_id) {
                    Ok(l) => l,
                    Err(e) => {
                        write_frame(&stdout, &jsonrpc_error(id, -32000, e.to_string())).await;
                        continue;
                    }
                };
                let session_lock = session_locks
                    .entry(session_id.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(())))
                    .clone();
                let out = stdout.clone();
                let perms = pending_perms.clone();
                let rpc_ids = next_rpc_id.clone();
                tokio::spawn(async move {
                    let _turn_guard = session_lock.lock().await;
                    let mut rx = live.subscribe();
                    live.enqueue_prompt(text, Vec::new(), PromptQueueMode::Queue);

                    let mut active_turn_id: Option<String> = None;
                    let mut turn_perm_ids: Vec<u64> = Vec::new();
                    let mut stop_reason = StopReason::EndTurn;
                    loop {
                        match rx.recv().await {
                            Ok(entry) => match entry.event {
                                HarnessEvent::UserMessage { turn_id, .. }
                                | HarnessEvent::TurnStarted { turn_id, .. } => {
                                    if active_turn_id.is_none() {
                                        active_turn_id = Some(turn_id);
                                    }
                                }
                                HarnessEvent::TextDelta { turn_id, text } => {
                                    if active_turn_id.as_deref() != Some(turn_id.as_str()) {
                                        continue;
                                    }
                                    write_frame(
                                        &out,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "method": "session/update",
                                            "params": {
                                                "sessionId": session_id,
                                                "update": {
                                                    "sessionUpdate": "agent_message_chunk",
                                                    "content": {
                                                        "type": "text",
                                                        "text": text,
                                                    }
                                                }
                                            }
                                        }),
                                    )
                                    .await;
                                }
                                HarnessEvent::ThinkingDelta { turn_id, text } => {
                                    if active_turn_id.as_deref() != Some(turn_id.as_str()) {
                                        continue;
                                    }
                                    write_frame(
                                        &out,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "method": "session/update",
                                            "params": {
                                                "sessionId": session_id,
                                                "update": {
                                                    "sessionUpdate": "agent_thought_chunk",
                                                    "content": {
                                                        "type": "text",
                                                        "text": text,
                                                    }
                                                }
                                            }
                                        }),
                                    )
                                    .await;
                                }
                                HarnessEvent::ToolCallStarted {
                                    turn_id,
                                    call_id,
                                    name,
                                    input_preview,
                                    ..
                                } => {
                                    if active_turn_id.as_deref() != Some(turn_id.as_str()) {
                                        continue;
                                    }
                                    write_frame(
                                        &out,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "method": "session/update",
                                            "params": {
                                                "sessionId": session_id,
                                                "update": {
                                                    "sessionUpdate": "tool_call",
                                                    "toolCallId": call_id,
                                                    "title": name,
                                                    "status": "in_progress",
                                                    "rawInput": input_preview,
                                                }
                                            }
                                        }),
                                    )
                                    .await;
                                }
                                HarnessEvent::ToolCallFinished {
                                    turn_id,
                                    call_id,
                                    ok,
                                    summary,
                                    ..
                                } => {
                                    if active_turn_id.as_deref() != Some(turn_id.as_str()) {
                                        continue;
                                    }
                                    write_frame(
                                        &out,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "method": "session/update",
                                            "params": {
                                                "sessionId": session_id,
                                                "update": {
                                                    "sessionUpdate": "tool_call_update",
                                                    "toolCallId": call_id,
                                                    "status": if ok { "completed" } else { "failed" },
                                                    "content": [{
                                                        "type": "content",
                                                        "content": {
                                                            "type": "text",
                                                            "text": summary,
                                                        }
                                                    }]
                                                }
                                            }
                                        }),
                                    )
                                    .await;
                                }
                                HarnessEvent::ApprovalRequested { approval } => {
                                    let rpc_id = rpc_ids.fetch_add(1, Ordering::Relaxed);
                                    let (perm_tx, perm_rx) = oneshot::channel();
                                    perms.lock().await.insert(rpc_id, perm_tx);
                                    turn_perm_ids.push(rpc_id);
                                    write_frame(
                                        &out,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "id": rpc_id,
                                            "method": "session/request_permission",
                                            "params": {
                                                "sessionId": session_id,
                                                "toolCall": {
                                                    "toolCallId": approval.call_id,
                                                    "title": approval.summary,
                                                    "kind": approval.tool,
                                                    "status": "pending",
                                                },
                                                "options": [
                                                    {
                                                        "optionId": "allow_once",
                                                        "name": "Allow once",
                                                        "kind": "allow_once",
                                                    },
                                                    {
                                                        "optionId": "allow_always",
                                                        "name": "Allow for session",
                                                        "kind": "allow_always",
                                                    },
                                                    {
                                                        "optionId": "reject_once",
                                                        "name": "Reject",
                                                        "kind": "reject_once",
                                                    },
                                                ],
                                            }
                                        }),
                                    )
                                    .await;
                                    let live_perm = live.clone();
                                    let req_id = approval.request_id;
                                    tokio::spawn(async move {
                                        let (decision, note) = match perm_rx.await {
                                            Ok(d) => (d, None),
                                            Err(_) => (
                                                ApprovalDecision::Deny,
                                                Some("ACP permission request cancelled".into()),
                                            ),
                                        };
                                        live_perm.resolve_approval(&req_id, decision, note);
                                    });
                                }
                                HarnessEvent::TurnFinished {
                                    turn_id,
                                    stop_reason: sr,
                                    ..
                                } => {
                                    if active_turn_id
                                        .as_deref()
                                        .is_some_and(|active| active != turn_id.as_str())
                                    {
                                        continue;
                                    }
                                    stop_reason = sr;
                                    break;
                                }
                                _ => {}
                            },
                            Err(RecvError::Lagged(_)) => continue,
                            Err(RecvError::Closed) => break,
                        }
                    }
                    if !turn_perm_ids.is_empty() {
                        let mut map = perms.lock().await;
                        for rpc_id in turn_perm_ids {
                            map.remove(&rpc_id);
                        }
                    }
                    write_frame(
                        &out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "stopReason": acp_stop_reason(stop_reason),
                            }
                        }),
                    )
                    .await;
                });
            }
            "session/cancel" => {
                if let Some(session_id) = params.get("sessionId").and_then(JsonValue::as_str)
                    && let Some(live) = harness.get_live(session_id)
                {
                    live.cancel_turn();
                }
                if let Some(id) = id {
                    write_frame(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {}
                        }),
                    )
                    .await;
                }
            }
            other => {
                if let Some(id) = id {
                    write_frame(
                        &stdout,
                        &jsonrpc_error(id, -32601, format!("method not found: {other}")),
                    )
                    .await;
                }
            }
        }
    }

    pending_perms.lock().await.clear();
    harness.shutdown_all().await;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_response_shape() {
        let resp = build_initialize_response(json!(1));
        assert_eq!(resp.get("jsonrpc").and_then(JsonValue::as_str), Some("2.0"));
        assert_eq!(resp.get("id").and_then(JsonValue::as_i64), Some(1));
        assert_eq!(
            resp.pointer("/result/protocolVersion")
                .and_then(JsonValue::as_i64),
            Some(1)
        );
        assert_eq!(
            resp.pointer("/result/agentInfo/name")
                .and_then(JsonValue::as_str),
            Some("blirp")
        );
        assert!(resp.pointer("/result/agentCapabilities").is_some());
    }

    #[test]
    fn permission_response_parsing() {
        assert_eq!(
            parse_permission_response(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } }
            })),
            ApprovalDecision::AllowOnce
        );
        assert_eq!(
            parse_permission_response(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": { "outcome": { "outcome": "selected", "optionId": "allow_always" } }
            })),
            ApprovalDecision::AllowSession
        );
        assert_eq!(
            parse_permission_response(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "result": { "outcome": { "outcome": "selected", "optionId": "reject_once" } }
            })),
            ApprovalDecision::Deny
        );
        assert_eq!(
            parse_permission_response(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "result": { "outcome": { "outcome": "cancelled" } }
            })),
            ApprovalDecision::Deny
        );
        assert_eq!(
            parse_permission_response(&json!({
                "jsonrpc": "2.0",
                "id": 5,
                "error": { "code": -32601, "message": "method not found" }
            })),
            ApprovalDecision::Deny
        );
    }
}
