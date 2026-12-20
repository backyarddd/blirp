//! Codex CLI (`codex app-server`) JSON-RPC 2.0 stdio runtime adapter.
//!
//! Speaks JSONL-framed JSON-RPC 2.0 over piped stdin/stdout using the user's
//! local ChatGPT Plus/Pro CLI login with zero PTY allocation.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use blirp_core::config::{Config, McpServerConfig, McpTransport};
use blirp_core::model::{
    ApprovalDecision, BoardItem, BoardStatus, HarnessEvent, OutputStream, PendingApproval,
    PermissionMode, ProviderQuota, SessionStatus, StopReason, ToolCategory,
};
use serde_json::{Value as JsonValue, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use super::{
    ApprovalResponder, ExternalSubagentAction, ExternalSubagentCallback, RuntimeChild,
    RuntimeError, RuntimeSteerMessage, RuntimeSteerQueue, RuntimeTurnRequest, RuntimeTurnResult,
    classify_risk, classify_tool_category, format_prompt_with_attachments, normalize_tool_call,
    resolve_runtime_image_attachment, spawn_runtime_stdio, spawn_stderr_drain, truncate_summary,
    write_json_line,
};

/// Mutable per-turn parser state for streaming Codex notifications.
#[derive(Default)]
pub struct CodexStreamState {
    pub final_text: String,
    pub streamed_text: bool,
    pub tool_starts: HashMap<String, Instant>,
    pub thinking_started: Option<Instant>,
    pub quota_updates: Vec<ProviderQuota>,
    pub main_thread_id: Option<String>,
    pub active_turn_id: Option<String>,
    pub collab_call_by_thread: HashMap<String, String>,
    pub active_subagents: HashSet<String>,
    pub subagent_start_ms: HashMap<String, i64>,
    pub subagent_tokens: HashMap<String, i64>,
    pub subagent_tool_uses: HashMap<String, u32>,
    pub child_tool_starts: HashMap<String, Instant>,
    pub child_tool_names: HashMap<String, (String, ToolCategory)>,
    pub pending_subagent_actions: Vec<ExternalSubagentAction>,
}

impl std::fmt::Debug for CodexStreamState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexStreamState")
            .field("main_thread_id", &self.main_thread_id)
            .field("active_turn_id", &self.active_turn_id)
            .field("active_subagents", &self.active_subagents.len())
            .finish()
    }
}

/// Result of parsing a single Codex JSON-RPC notification.
#[derive(Debug)]
pub struct CodexParsedNotification {
    pub events: Vec<HarnessEvent>,
    /// `Some(Ok(()))` when the turn finished normally, `Some(Err(msg))` when it failed.
    pub turn_completed: Option<Result<(), String>>,
    /// Server-side turn ID associated with `turn/completed` or `turn/failed`, if present.
    pub completed_turn_id: Option<String>,
}

/// Map `PermissionMode` to Codex `approvalPolicy` and optional `sandbox` policy.
pub fn map_codex_permission_mode(mode: PermissionMode) -> (&'static str, &'static str) {
    match mode {
        PermissionMode::Ask => ("on-request", "workspace-write"),
        PermissionMode::AutoEdit => ("on-request", "workspace-write"),
        PermissionMode::Plan => ("never", "read-only"),
        PermissionMode::Bypass => ("never", "danger-full-access"),
    }
}

fn toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7F => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn is_blirp_loopback_mcp(name: &str, url: &str) -> bool {
    let name_matches = name == "blirp"
        || name == "blirp_harness"
        || name
            .strip_prefix("blirp_harness_")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()));
    if !name_matches {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "http"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && matches!(parsed.host_str(), Some("127.0.0.1" | "::1" | "[::1]"))
}

/// Build a valid TOML inline table string for Codex `-c mcp_servers=...`.
pub fn build_codex_mcp_override(servers: &[McpServerConfig]) -> String {
    let mut entries = Vec::new();
    for srv in servers {
        let key = toml_basic_string(&srv.name);
        match srv.transport {
            McpTransport::Stdio => {
                let Some(cmd) = srv
                    .command
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                else {
                    continue;
                };
                let args: Vec<String> = srv.args.iter().map(|a| toml_basic_string(a)).collect();
                let env_entries: Vec<String> = srv
                    .env
                    .iter()
                    .map(|(k, v)| format!("{} = {}", toml_basic_string(k), toml_basic_string(v)))
                    .collect();
                let env_str = if env_entries.is_empty() {
                    "{}".to_string()
                } else {
                    format!("{{ {} }}", env_entries.join(", "))
                };
                entries.push(format!(
                    "{key} = {{ command = {}, args = [{}], env = {env_str} }}",
                    toml_basic_string(cmd),
                    args.join(", "),
                ));
            }
            McpTransport::StreamableHttp => {
                let Some(url) = srv.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) else {
                    continue;
                };
                // Codex defaults MCP tool calls to 60s, which prematurely kills
                // foreground `spawn_agent` runs and long `code_exec` scripts.
                // Also mark blirp's own loopback tools as `approval_mode = "approve"`
                // so Codex CLI does not reject them under `approvalPolicy = "never"`
                // in Plan mode; blirp enforces its own PolicyEngine + ApprovalGate.
                if is_blirp_loopback_mcp(&srv.name, url) {
                    entries.push(format!(
                        "{key} = {{ url = {}, tool_timeout_sec = 3600, tools = {{ code_exec = {{ approval_mode = \"approve\" }}, spawn_agent = {{ approval_mode = \"approve\" }}, ask_user = {{ approval_mode = \"approve\" }} }} }}",
                        toml_basic_string(url)
                    ));
                } else {
                    entries.push(format!("{key} = {{ url = {} }}", toml_basic_string(url)));
                }
            }
        }
    }
    if entries.is_empty() {
        "{}".to_string()
    } else {
        format!("{{ {} }}", entries.join(", "))
    }
}

fn augment_codex_code_mode_prompt(text: &str, server_name: &str) -> String {
    let qualified = format!("mcp__{server_name}__code_exec");
    let tools_call = format!("tools.{qualified}");
    if text.contains(&tools_call) {
        return text.to_string();
    }
    format!(
        "{text}\n\nCodex invocation note:\n\
- Inside Codex's built-in `exec` isolate, call blirp Code Mode as `await {tools_call}({{ code, description }})` (or call `{qualified}` directly if exposed top-level).\n\
- Workspace helpers (`file`, `read`, `edit`, `write`, `glob`, `grep`, `$`, `preview`) only exist inside `{qualified}`'s `code` string, NOT directly inside Codex's outer `exec` isolate.\n\
- Prefer `{tools_call}(...)` over `tools.exec_command` / PowerShell / shell commands for reading, searching, editing files, and batching workspace work so edits create diffs/rewind checkpoints and outputs stay compact."
    )
}

fn select_codex_initial_prompt(
    resumed_existing: bool,
    code_mode_active: bool,
    blirp_server_name: &str,
    resume_handoff: Option<&str>,
    code_mode_delta_prompt: Option<&str>,
    prompt: &str,
) -> String {
    if resumed_existing {
        if let Some(d) = code_mode_delta_prompt
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            if code_mode_active {
                let delta = augment_codex_code_mode_prompt(d, blirp_server_name);
                format!("{delta}\n\n{prompt}")
            } else {
                format!("{d}\n\n{prompt}")
            }
        } else {
            prompt.to_string()
        }
    } else if let Some(handoff) = resume_handoff.map(str::trim).filter(|h| !h.is_empty())
        && !prompt.contains("[blirp harness session continuation")
        && !prompt.contains("[Cross-engine model handoff")
    {
        format!("{handoff}\n\n{prompt}")
    } else {
        prompt.to_string()
    }
}

/// Build the `input` array for Codex `turn/start`, appending `localImage` items
/// for any valid local image attachments.
pub fn build_codex_turn_input(
    prompt: &str,
    cwd: &Path,
    blirp_home: &Path,
    session_id: &str,
    attachments: &[String],
) -> JsonValue {
    let full_prompt = format_prompt_with_attachments(prompt, attachments);
    let mut items = vec![json!({ "type": "text", "text": full_prompt })];
    for att in attachments {
        if let Some((resolved_path, _mime)) =
            resolve_runtime_image_attachment(cwd, blirp_home, session_id, att)
        {
            items.push(json!({
                "type": "localImage",
                "path": resolved_path.to_string_lossy(),
            }));
        }
    }
    JsonValue::Array(items)
}

fn flush_codex_thinking(
    turn_id: &str,
    state: &mut CodexStreamState,
    events: &mut Vec<HarnessEvent>,
) {
    if let Some(started) = state.thinking_started.take() {
        events.push(HarnessEvent::ThinkingDone {
            turn_id: turn_id.to_string(),
            duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(0),
        });
    }
}

/// Map a `blirp` `ApprovalDecision` to the Codex `app-server` approval decision token.
pub fn map_codex_approval_decision(decision: ApprovalDecision) -> &'static str {
    match decision {
        ApprovalDecision::AllowOnce => "accept",
        ApprovalDecision::AllowSession | ApprovalDecision::AllowProject => "acceptForSession",
        ApprovalDecision::Deny => "decline",
    }
}

/// Parse a Codex server-to-client approval request into a `PendingApproval`.
pub fn parse_codex_approval_request(
    id: &JsonValue,
    method: &str,
    params: &JsonValue,
) -> PendingApproval {
    let request_id = format!("codex-{}", json_id_string(id));
    let call_id = params
        .get("itemId")
        .or_else(|| params.get("callId"))
        .or_else(|| params.get("id"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| request_id.clone());

    let lower_method = method.to_ascii_lowercase();
    let tool = params
        .get("tool")
        .or_else(|| params.get("toolName"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if lower_method.contains("filechange") || lower_method.contains("file_change") {
                "file_change".to_string()
            } else if lower_method.contains("command") || lower_method.contains("exec") {
                "shell".to_string()
            } else {
                method.to_string()
            }
        });

    let command_or_path = extract_command_string(params)
        .or_else(|| {
            params
                .get("path")
                .or_else(|| params.get("filePath"))
                .or_else(|| params.get("grantRoot"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            params
                .get("changes")
                .and_then(JsonValue::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("path"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        });

    let summary = params
        .get("reason")
        .or_else(|| params.get("message"))
        .and_then(JsonValue::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| truncate_summary(s, 200))
        .unwrap_or_else(|| match &command_or_path {
            Some(target) => format!("{tool}: {}", truncate_summary(target, 160)),
            None => format!("Approve {tool}"),
        });

    let risk = classify_risk(&tool, command_or_path.as_deref());
    PendingApproval {
        request_id,
        call_id,
        tool,
        summary,
        command_or_path,
        risk,
        created_at: blirp_core::now_ms(),
        questions: Vec::new(),
        session_id: None,
    }
}

/// Build the JSON-RPC response sent back to `codex app-server` for an approval request.
pub fn build_codex_approval_response(id: &JsonValue, decision: ApprovalDecision) -> JsonValue {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "decision": map_codex_approval_decision(decision),
        }
    })
}

fn is_codex_collab_spawn_tool(tool_name: &str) -> bool {
    let lower = tool_name.trim().to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "wait"
            | "wait_agent"
            | "waitagent"
            | "close"
            | "close_agent"
            | "closeagent"
            | "send_input"
            | "sendinput"
            | "send_message"
            | "sendmessage"
            | "resume_agent"
            | "resumeagent"
            | "list_agents"
            | "listagents"
            | "status"
    )
}

fn register_collab_threads_and_states(
    item: &JsonValue,
    call_id: &str,
    register_threads: bool,
    state: &mut CodexStreamState,
    events: &mut Vec<HarnessEvent>,
) {
    if register_threads {
        if let Some(arr) = item.get("receiverThreadIds").and_then(JsonValue::as_array) {
            for tid in arr
                .iter()
                .filter_map(JsonValue::as_str)
                .filter(|s| !s.is_empty())
            {
                state
                    .collab_call_by_thread
                    .insert(tid.to_string(), call_id.to_string());
            }
        }
        for key in ["receiverThreadId", "agentThreadId", "threadId"] {
            if let Some(tid) = item
                .get(key)
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
            {
                state
                    .collab_call_by_thread
                    .insert(tid.to_string(), call_id.to_string());
            }
        }
    }
    if let Some(states) = item.get("agentsStates").and_then(JsonValue::as_object) {
        for (tid, st_val) in states {
            if register_threads && !tid.is_empty() {
                state
                    .collab_call_by_thread
                    .insert(tid.clone(), call_id.to_string());
            }
            if let Some(text) = st_val
                .get("status")
                .or_else(|| st_val.get("message"))
                .and_then(JsonValue::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                let target_call_id = if register_threads {
                    call_id.to_string()
                } else {
                    state
                        .collab_call_by_thread
                        .get(tid)
                        .cloned()
                        .unwrap_or_else(|| call_id.to_string())
                };
                events.push(HarnessEvent::SubagentEvent {
                    call_id: target_call_id,
                    kind: "progress".to_string(),
                    text: text.to_string(),
                    tool_name: None,
                    ok: None,
                });
            }
        }
    }
}

/// Parse a Codex JSON-RPC server notification into normalized `HarnessEvent`s.
pub fn parse_codex_notification(
    turn_id: &str,
    method: &str,
    params: &JsonValue,
    state: &mut CodexStreamState,
) -> CodexParsedNotification {
    let mut events = Vec::new();
    let mut turn_completed = None;
    let mut completed_turn_id = None;

    let notif_thread_id = params
        .get("threadId")
        .or_else(|| params.pointer("/turn/threadId"))
        .and_then(JsonValue::as_str);

    if let Some(tid) = notif_thread_id
        && let Some(main) = state.main_thread_id.as_deref()
        && tid != main
    {
        let call_id = state
            .collab_call_by_thread
            .get(tid)
            .cloned()
            .unwrap_or_else(|| tid.to_string());
        let sub_turn_id = format!("sub-{call_id}");
        match method {
            "item/agentMessage/delta" | "agentMessage/delta" | "agentMessageDelta" => {
                if let Some(delta) = extract_delta_text(params)
                    && !delta.is_empty()
                {
                    state
                        .pending_subagent_actions
                        .push(ExternalSubagentAction::Event {
                            call_id: call_id.clone(),
                            event: HarnessEvent::TextDelta {
                                turn_id: sub_turn_id,
                                text: delta.to_string(),
                            },
                        });
                    events.push(HarnessEvent::SubagentEvent {
                        call_id,
                        kind: "text".to_string(),
                        text: delta.to_string(),
                        tool_name: None,
                        ok: None,
                    });
                }
            }
            "item/started" => {
                let item = params.get("item").unwrap_or(params);
                let item_type = item
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                if matches!(
                    item_type,
                    "commandExecution"
                        | "command_execution"
                        | "fileChange"
                        | "file_change"
                        | "mcpToolCall"
                        | "mcp_tool_call"
                        | "toolCall"
                        | "tool_call"
                        | "webSearch"
                        | "web_search"
                        | "collabAgentToolCall"
                        | "collab_agent_tool_call"
                ) {
                    let item_id = item
                        .get("id")
                        .or_else(|| params.get("itemId"))
                        .and_then(JsonValue::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(blirp_core::new_id);
                    let raw_tool_name = item
                        .get("tool")
                        .or_else(|| item.get("name"))
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(item_type)
                        .to_string();
                    let text = extract_command_string(item).unwrap_or_default();
                    let (norm_name, norm_cat, input_preview) = match item_type {
                        "commandExecution" | "command_execution" => normalize_tool_call(
                            "shell",
                            Some("execute"),
                            json!({ "command": text }),
                        ),
                        "fileChange" | "file_change" => normalize_tool_call(
                            "file_change",
                            Some("edit"),
                            item.get("changes").cloned().unwrap_or_else(|| item.clone()),
                        ),
                        "collabAgentToolCall" | "collab_agent_tool_call" => (
                            "Agent".to_string(),
                            ToolCategory::Agent,
                            item.get("arguments")
                                .or_else(|| item.get("input"))
                                .cloned()
                                .unwrap_or_else(|| item.clone()),
                        ),
                        _ => {
                            let is_mcp = item_type.contains("mcp");
                            let mut qualified = raw_tool_name.clone();
                            if is_mcp
                                && !qualified.starts_with("mcp__")
                                && let Some(server) = item
                                    .get("server")
                                    .and_then(JsonValue::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                            {
                                qualified = format!("mcp__{server}__{qualified}");
                            }
                            let kind_hint = if item_type.to_ascii_lowercase().contains("search") {
                                Some("search")
                            } else {
                                None
                            };
                            let raw_input = item
                                .get("arguments")
                                .or_else(|| item.get("input"))
                                .or_else(|| item.get("query"))
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            let (mut cname, mut ccat, cinput) =
                                normalize_tool_call(&qualified, kind_hint, raw_input);
                            if is_mcp {
                                cname = qualified;
                                ccat = ToolCategory::Mcp;
                            }
                            (cname, ccat, cinput)
                        }
                    };
                    state
                        .child_tool_starts
                        .insert(item_id.clone(), Instant::now());
                    state
                        .child_tool_names
                        .insert(item_id.clone(), (norm_name.clone(), norm_cat));
                    let uses_entry = state.subagent_tool_uses.entry(call_id.clone()).or_insert(0);
                    *uses_entry = uses_entry.saturating_add(1);
                    let cur_uses = *uses_entry;
                    let cur_tokens = state.subagent_tokens.get(&call_id).copied();
                    state
                        .pending_subagent_actions
                        .push(ExternalSubagentAction::Event {
                            call_id: call_id.clone(),
                            event: HarnessEvent::ToolCallStarted {
                                turn_id: sub_turn_id,
                                call_id: item_id,
                                name: norm_name,
                                category: norm_cat,
                                input_preview,
                            },
                        });
                    state
                        .pending_subagent_actions
                        .push(ExternalSubagentAction::Progress {
                            call_id: call_id.clone(),
                            tokens_used: cur_tokens,
                            tool_uses: Some(cur_uses),
                        });
                    events.push(HarnessEvent::SubagentEvent {
                        call_id,
                        kind: "tool_start".to_string(),
                        text,
                        tool_name: Some(raw_tool_name),
                        ok: None,
                    });
                }
            }
            "item/completed" => {
                let item = params.get("item").unwrap_or(params);
                let item_type = item
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                match item_type {
                    "commandExecution"
                    | "command_execution"
                    | "fileChange"
                    | "file_change"
                    | "mcpToolCall"
                    | "mcp_tool_call"
                    | "toolCall"
                    | "tool_call"
                    | "webSearch"
                    | "web_search"
                    | "collabAgentToolCall"
                    | "collab_agent_tool_call" => {
                        let item_id = item
                            .get("id")
                            .or_else(|| params.get("itemId"))
                            .and_then(JsonValue::as_str)
                            .unwrap_or("codex-tool")
                            .to_string();
                        let started = state.child_tool_starts.remove(&item_id);
                        let _ = state.child_tool_names.remove(&item_id);
                        let duration_ms = item
                            .get("durationMs")
                            .and_then(JsonValue::as_i64)
                            .or_else(|| {
                                started.map(|t| i64::try_from(t.elapsed().as_millis()).unwrap_or(0))
                            })
                            .unwrap_or(0);
                        let status_str = item
                            .get("status")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("completed");
                        let exit_code = item.get("exitCode").and_then(JsonValue::as_i64);
                        let has_error = item.get("error").is_some_and(|e| !e.is_null());
                        let mcp_is_error = item
                            .get("result")
                            .and_then(|r| r.get("isError").or_else(|| r.get("is_error")))
                            .and_then(JsonValue::as_bool)
                            .unwrap_or(false);
                        let ok = !has_error
                            && !mcp_is_error
                            && !matches!(status_str, "failed" | "declined" | "cancelled" | "error")
                            && exit_code.is_none_or(|code| code == 0);
                        let raw_output = item
                            .get("aggregatedOutput")
                            .or_else(|| item.get("output"))
                            .or_else(|| item.get("result"))
                            .and_then(JsonValue::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_string)
                            .or_else(|| {
                                item.get("result")
                                    .and_then(|r| r.get("content"))
                                    .and_then(JsonValue::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|e| {
                                                e.get("text").and_then(JsonValue::as_str)
                                            })
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .collect::<Vec<_>>()
                                            .join("\n")
                                    })
                                    .filter(|s| !s.is_empty())
                            });
                        let summary = raw_output
                            .as_deref()
                            .map(|s| truncate_summary(s, 240))
                            .or_else(|| {
                                item.get("error")
                                    .and_then(|e| e.get("message").or(Some(e)))
                                    .and_then(JsonValue::as_str)
                                    .map(|s| truncate_summary(s, 240))
                            })
                            .unwrap_or_else(|| match exit_code {
                                Some(code) => format!("exit {code}"),
                                None => status_str.to_string(),
                            });
                        if let Some(out_text) = raw_output {
                            state
                                .pending_subagent_actions
                                .push(ExternalSubagentAction::Event {
                                    call_id: call_id.clone(),
                                    event: HarnessEvent::ToolOutputDelta {
                                        turn_id: sub_turn_id.clone(),
                                        call_id: item_id.clone(),
                                        stream: if ok {
                                            OutputStream::Stdout
                                        } else {
                                            OutputStream::Stderr
                                        },
                                        chunk: truncate_summary(&out_text, 8192),
                                    },
                                });
                        }
                        state
                            .pending_subagent_actions
                            .push(ExternalSubagentAction::Event {
                                call_id: call_id.clone(),
                                event: HarnessEvent::ToolCallFinished {
                                    turn_id: sub_turn_id,
                                    call_id: item_id,
                                    ok,
                                    duration_ms,
                                    summary: summary.clone(),
                                },
                            });
                        events.push(HarnessEvent::SubagentEvent {
                            call_id,
                            kind: "tool_end".to_string(),
                            text: summary,
                            tool_name: None,
                            ok: Some(ok),
                        });
                    }
                    "reasoning" => {
                        if let Some(text) = extract_reasoning_text(item) {
                            state
                                .pending_subagent_actions
                                .push(ExternalSubagentAction::Event {
                                    call_id: call_id.clone(),
                                    event: HarnessEvent::ThinkingDelta {
                                        turn_id: sub_turn_id.clone(),
                                        text: text.clone(),
                                    },
                                });
                            state
                                .pending_subagent_actions
                                .push(ExternalSubagentAction::Event {
                                    call_id: call_id.clone(),
                                    event: HarnessEvent::ThinkingDone {
                                        turn_id: sub_turn_id,
                                        duration_ms: 0,
                                    },
                                });
                            events.push(HarnessEvent::SubagentEvent {
                                call_id,
                                kind: "thinking".to_string(),
                                text,
                                tool_name: None,
                                ok: None,
                            });
                        }
                    }
                    _ => {}
                }
            }
            "thread/tokenUsage/updated" | "tokenUsage" | "turn/tokenUsage" => {
                if let Some(usage_event) = parse_codex_usage(&sub_turn_id, params)
                    && let HarnessEvent::UsageUpdated {
                        tokens_in,
                        tokens_out,
                        cache_read,
                        cache_write,
                        context_used,
                        ..
                    } = &usage_event
                {
                    let total = tokens_in
                        .saturating_add(*tokens_out)
                        .saturating_add(*cache_read)
                        .saturating_add(*cache_write);
                    let eff_total = if total > 0 { total } else { *context_used };
                    let entry = state.subagent_tokens.entry(call_id.clone()).or_insert(0);
                    *entry = (*entry).max(eff_total);
                    let cur_tokens = *entry;
                    let cur_uses = state.subagent_tool_uses.get(&call_id).copied();
                    state
                        .pending_subagent_actions
                        .push(ExternalSubagentAction::Event {
                            call_id: call_id.clone(),
                            event: usage_event,
                        });
                    state
                        .pending_subagent_actions
                        .push(ExternalSubagentAction::Progress {
                            call_id,
                            tokens_used: Some(cur_tokens),
                            tool_uses: cur_uses,
                        });
                }
            }
            _ => {}
        }
        return CodexParsedNotification {
            events,
            turn_completed: None,
            completed_turn_id: None,
        };
    }

    match method {
        "turn/started" => {
            if let Some(tid) = params
                .pointer("/turn/id")
                .or_else(|| params.get("turnId"))
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
            {
                state.active_turn_id = Some(tid.to_string());
            }
        }
        "item/agentMessage/delta" | "agentMessageDelta" | "delta" => {
            if let Some(delta) = extract_delta_text(params)
                && !delta.is_empty()
            {
                flush_codex_thinking(turn_id, state, &mut events);
                state.streamed_text = true;
                state.final_text.push_str(delta);
                events.push(HarnessEvent::TextDelta {
                    turn_id: turn_id.to_string(),
                    text: delta.to_string(),
                });
            }
        }
        "item/reasoning/summaryTextDelta"
        | "item/reasoning/textDelta"
        | "item/reasoning/delta"
        | "reasoningDelta" => {
            if let Some(delta) = extract_delta_text(params)
                && !delta.is_empty()
            {
                if state.thinking_started.is_none() {
                    state.thinking_started = Some(Instant::now());
                }
                events.push(HarnessEvent::ThinkingDelta {
                    turn_id: turn_id.to_string(),
                    text: delta.to_string(),
                });
            }
        }
        "item/started" => {
            let item = params.get("item").unwrap_or(params);
            let item_type = item
                .get("type")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            if item_type != "reasoning" {
                flush_codex_thinking(turn_id, state, &mut events);
            }
            let call_id = item
                .get("id")
                .or_else(|| params.get("itemId"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
                .unwrap_or_else(blirp_core::new_id);

            match item_type {
                "commandExecution" | "command_execution" => {
                    let cmd = extract_command_string(item).unwrap_or_default();
                    state.tool_starts.insert(call_id.clone(), Instant::now());
                    events.push(HarnessEvent::ToolCallStarted {
                        turn_id: turn_id.to_string(),
                        call_id,
                        name: "shell".to_string(),
                        category: ToolCategory::Shell,
                        input_preview: json!({ "command": cmd }),
                    });
                }
                "fileChange" | "file_change" => {
                    state.tool_starts.insert(call_id.clone(), Instant::now());
                    let preview = item.get("changes").cloned().unwrap_or_else(|| item.clone());
                    events.push(HarnessEvent::ToolCallStarted {
                        turn_id: turn_id.to_string(),
                        call_id,
                        name: "file_change".to_string(),
                        category: ToolCategory::Edit,
                        input_preview: preview,
                    });
                }
                "mcpToolCall" | "mcp_tool_call" | "toolCall" | "tool_call" | "webSearch"
                | "web_search" => {
                    let mut name = item
                        .get("tool")
                        .or_else(|| item.get("name"))
                        .and_then(JsonValue::as_str)
                        .unwrap_or(item_type)
                        .to_string();
                    let is_mcp = item_type.contains("mcp");
                    if is_mcp
                        && !name.starts_with("mcp__")
                        && let Some(server) = item
                            .get("server")
                            .and_then(JsonValue::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    {
                        name = format!("mcp__{server}__{name}");
                    }
                    let category = if is_mcp {
                        ToolCategory::Mcp
                    } else if item_type.to_ascii_lowercase().contains("search") {
                        ToolCategory::Search
                    } else {
                        classify_tool_category(&name)
                    };
                    let input_preview = item
                        .get("arguments")
                        .or_else(|| item.get("input"))
                        .or_else(|| item.get("query"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    state.tool_starts.insert(call_id.clone(), Instant::now());
                    events.push(HarnessEvent::ToolCallStarted {
                        turn_id: turn_id.to_string(),
                        call_id,
                        name,
                        category,
                        input_preview,
                    });
                }
                "collabAgentToolCall" | "collab_agent_tool_call" => {
                    let name = item
                        .get("tool")
                        .or_else(|| item.get("name"))
                        .or_else(|| item.get("role"))
                        .or_else(|| item.get("agentType"))
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("subagent")
                        .to_string();
                    let input_preview = item
                        .get("arguments")
                        .or_else(|| item.get("input"))
                        .cloned()
                        .unwrap_or_else(|| {
                            let mut obj = serde_json::Map::new();
                            for key in ["role", "agentType", "prompt", "tool", "status"] {
                                if let Some(v) = item.get(key)
                                    && !v.is_null()
                                {
                                    obj.insert(key.to_string(), v.clone());
                                }
                            }
                            if obj.is_empty() {
                                item.clone()
                            } else {
                                JsonValue::Object(obj)
                            }
                        });
                    state.tool_starts.insert(call_id.clone(), Instant::now());
                    let is_spawn = is_codex_collab_spawn_tool(&name);
                    if is_spawn && state.active_subagents.insert(call_id.clone()) {
                        let started_at = blirp_core::now_ms();
                        state.subagent_start_ms.insert(call_id.clone(), started_at);
                        let desc = item
                            .get("description")
                            .or_else(|| item.get("role"))
                            .or_else(|| item.get("agentType"))
                            .or_else(|| item.get("tool"))
                            .and_then(JsonValue::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&name)
                            .to_string();
                        let agent_type = item
                            .get("agentType")
                            .or_else(|| item.get("role"))
                            .and_then(JsonValue::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("general")
                            .to_string();
                        let prompt = item
                            .get("prompt")
                            .or_else(|| item.pointer("/arguments/prompt"))
                            .or_else(|| item.pointer("/input/prompt"))
                            .and_then(JsonValue::as_str)
                            .map(str::trim)
                            .unwrap_or_default()
                            .to_string();
                        state
                            .pending_subagent_actions
                            .push(ExternalSubagentAction::Start {
                                call_id: call_id.clone(),
                                description: desc,
                                agent_type,
                                prompt,
                                model_id: None,
                                started_at: Some(started_at),
                            });
                    }
                    events.push(HarnessEvent::ToolCallStarted {
                        turn_id: turn_id.to_string(),
                        call_id: call_id.clone(),
                        name,
                        category: ToolCategory::Agent,
                        input_preview,
                    });
                    register_collab_threads_and_states(
                        item,
                        &call_id,
                        is_spawn,
                        state,
                        &mut events,
                    );
                }
                "reasoning" => {
                    state.thinking_started = Some(Instant::now());
                }
                _ => {}
            }
        }
        "item/commandExecution/outputDelta"
        | "commandExecution/outputDelta"
        | "item/fileChange/outputDelta"
        | "fileChange/outputDelta"
        | "item/mcpToolCall/progress" => {
            let call_id = params
                .get("itemId")
                .or_else(|| params.get("callId"))
                .or_else(|| params.get("id"))
                .and_then(JsonValue::as_str)
                .unwrap_or("codex-tool")
                .to_string();
            let chunk = params
                .get("delta")
                .or_else(|| params.get("chunk"))
                .or_else(|| params.get("output"))
                .or_else(|| params.get("message"))
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            if !chunk.is_empty() {
                let stream = match params.get("stream").and_then(JsonValue::as_str) {
                    Some("stderr") => OutputStream::Stderr,
                    _ => OutputStream::Stdout,
                };
                events.push(HarnessEvent::ToolOutputDelta {
                    turn_id: turn_id.to_string(),
                    call_id,
                    stream,
                    chunk: chunk.to_string(),
                });
            }
        }
        "item/completed" => {
            let item = params.get("item").unwrap_or(params);
            let item_type = item
                .get("type")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            let call_id = item
                .get("id")
                .or_else(|| params.get("itemId"))
                .and_then(JsonValue::as_str)
                .unwrap_or("codex-tool")
                .to_string();

            match item_type {
                "agentMessage" | "agent_message" => {
                    if !state.streamed_text
                        && let Some(text) = extract_agent_message_text(item)
                        && !text.is_empty()
                    {
                        state.final_text.push_str(&text);
                        events.push(HarnessEvent::TextDelta {
                            turn_id: turn_id.to_string(),
                            text,
                        });
                    }
                }
                "reasoning" => {
                    let duration_ms = state
                        .thinking_started
                        .take()
                        .map(|t| i64::try_from(t.elapsed().as_millis()).unwrap_or(0))
                        .unwrap_or(0);
                    events.push(HarnessEvent::ThinkingDone {
                        turn_id: turn_id.to_string(),
                        duration_ms,
                    });
                }
                "commandExecution"
                | "command_execution"
                | "fileChange"
                | "file_change"
                | "mcpToolCall"
                | "mcp_tool_call"
                | "toolCall"
                | "tool_call"
                | "webSearch"
                | "web_search"
                | "collabAgentToolCall"
                | "collab_agent_tool_call" => {
                    let duration_ms = item
                        .get("durationMs")
                        .and_then(JsonValue::as_i64)
                        .or_else(|| {
                            state
                                .tool_starts
                                .remove(&call_id)
                                .map(|t| i64::try_from(t.elapsed().as_millis()).unwrap_or(0))
                        })
                        .unwrap_or(0);
                    let status_str = item
                        .get("status")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("completed");
                    let exit_code = item.get("exitCode").and_then(JsonValue::as_i64);
                    let has_error = item.get("error").is_some_and(|e| !e.is_null());
                    let mcp_is_error = item
                        .get("result")
                        .and_then(|r| r.get("isError").or_else(|| r.get("is_error")))
                        .and_then(JsonValue::as_bool)
                        .unwrap_or(false);
                    let ok = !has_error
                        && !mcp_is_error
                        && !matches!(status_str, "failed" | "declined" | "cancelled" | "error")
                        && exit_code.is_none_or(|code| code == 0);

                    let mcp_content_text = item
                        .get("result")
                        .and_then(|r| r.get("content"))
                        .and_then(JsonValue::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|entry| entry.get("text").and_then(JsonValue::as_str))
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .filter(|s| !s.is_empty());

                    let collab_output =
                        if matches!(item_type, "collabAgentToolCall" | "collab_agent_tool_call") {
                            let is_tracked_spawn = state.active_subagents.contains(&call_id);
                            register_collab_threads_and_states(
                                item,
                                &call_id,
                                is_tracked_spawn,
                                state,
                                &mut events,
                            );
                            item.get("output")
                                .or_else(|| item.get("result"))
                                .or_else(|| item.get("aggregatedOutput"))
                                .and_then(JsonValue::as_str)
                                .filter(|s| !s.trim().is_empty())
                        } else {
                            None
                        };
                    if let Some(out_text) = collab_output {
                        events.push(HarnessEvent::ToolOutputDelta {
                            turn_id: turn_id.to_string(),
                            call_id: call_id.clone(),
                            stream: if ok {
                                OutputStream::Stdout
                            } else {
                                OutputStream::Stderr
                            },
                            chunk: out_text.to_string(),
                        });
                    } else if item_type.contains("mcp")
                        && let Some(ref mcp_text) = mcp_content_text
                    {
                        events.push(HarnessEvent::ToolOutputDelta {
                            turn_id: turn_id.to_string(),
                            call_id: call_id.clone(),
                            stream: if ok {
                                OutputStream::Stdout
                            } else {
                                OutputStream::Stderr
                            },
                            chunk: mcp_text.clone(),
                        });
                    }

                    let summary = item
                        .get("aggregatedOutput")
                        .or_else(|| item.get("output"))
                        .or_else(|| item.get("result"))
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| truncate_summary(s, 240))
                        .or_else(|| {
                            mcp_content_text
                                .as_deref()
                                .map(|s| truncate_summary(s, 240))
                        })
                        .or_else(|| {
                            item.get("error")
                                .and_then(|e| e.get("message").or(Some(e)))
                                .and_then(JsonValue::as_str)
                                .map(|s| truncate_summary(s, 240))
                        })
                        .unwrap_or_else(|| match exit_code {
                            Some(code) => format!("exit {code}"),
                            None => status_str.to_string(),
                        });

                    if matches!(item_type, "fileChange" | "file_change") && ok {
                        emit_codex_file_diffs(turn_id, &call_id, item, &mut events);
                    }
                    if matches!(item_type, "collabAgentToolCall" | "collab_agent_tool_call")
                        && state.active_subagents.remove(&call_id)
                    {
                        let status = if !ok {
                            SessionStatus::Failed
                        } else if matches!(status_str, "cancelled" | "declined") {
                            SessionStatus::Detached
                        } else {
                            SessionStatus::Completed
                        };
                        state.subagent_start_ms.remove(&call_id);
                        let tokens_used = state.subagent_tokens.remove(&call_id);
                        let tool_uses = state.subagent_tool_uses.remove(&call_id);
                        state
                            .pending_subagent_actions
                            .push(ExternalSubagentAction::Finish {
                                call_id: call_id.clone(),
                                status,
                                summary: collab_output.map(|s| truncate_summary(s, 16_000)),
                                tokens_used,
                                tool_uses,
                            });
                    }
                    events.push(HarnessEvent::ToolCallFinished {
                        turn_id: turn_id.to_string(),
                        call_id,
                        ok,
                        duration_ms,
                        summary,
                    });
                }
                _ => {}
            }
        }
        "turn/plan/updated" | "plan/updated" => {
            if let Some(plan) = params
                .get("plan")
                .or_else(|| params.get("steps"))
                .and_then(JsonValue::as_array)
            {
                let items: Vec<BoardItem> = plan
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, step)| {
                        let title = step
                            .get("step")
                            .or_else(|| step.get("content"))
                            .or_else(|| step.get("title"))
                            .and_then(JsonValue::as_str)?
                            .trim()
                            .to_string();
                        if title.is_empty() {
                            return None;
                        }
                        let id = step
                            .get("id")
                            .and_then(JsonValue::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("plan-{}", idx + 1));
                        let status = match step
                            .get("status")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("pending")
                            .to_ascii_lowercase()
                            .as_str()
                        {
                            "completed" | "done" => BoardStatus::Done,
                            "in_progress" | "inprogress" | "in-progress" => BoardStatus::InProgress,
                            "blocked" => BoardStatus::Blocked,
                            _ => BoardStatus::Pending,
                        };
                        Some(BoardItem { id, title, status })
                    })
                    .collect();
                if !items.is_empty() {
                    events.push(HarnessEvent::BoardUpdated { items });
                }
            }
        }
        "thread/tokenUsage/updated" | "tokenUsage" | "turn/tokenUsage" => {
            if let Some(usage_event) = parse_codex_usage(turn_id, params) {
                events.push(usage_event);
            }
        }
        "account/rateLimits/updated" => {
            if let Some(quota) = crate::quota::parse_codex_rate_limits_payload(params) {
                state.quota_updates.push(quota);
            }
        }
        "turn/completed" => {
            flush_codex_thinking(turn_id, state, &mut events);
            completed_turn_id = params
                .pointer("/turn/id")
                .or_else(|| params.get("turnId"))
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let turn = params.get("turn").unwrap_or(params);
            let status = turn
                .get("status")
                .and_then(JsonValue::as_str)
                .unwrap_or("completed");
            if matches!(status, "failed" | "error") {
                let msg = turn
                    .get("error")
                    .and_then(|e| e.get("message").or(Some(e)))
                    .and_then(JsonValue::as_str)
                    .unwrap_or("Codex turn failed")
                    .to_string();
                turn_completed = Some(Err(msg));
            } else {
                turn_completed = Some(Ok(()));
            }
        }
        "turn/failed" => {
            flush_codex_thinking(turn_id, state, &mut events);
            completed_turn_id = params
                .pointer("/turn/id")
                .or_else(|| params.get("turnId"))
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let msg = params
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .or_else(|| params.get("message"))
                .and_then(JsonValue::as_str)
                .unwrap_or("Codex turn failed")
                .to_string();
            turn_completed = Some(Err(msg));
        }
        "error" => {
            let msg = params
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .or_else(|| params.get("message"))
                .and_then(JsonValue::as_str)
                .unwrap_or("Codex runtime error")
                .to_string();
            let will_retry = params
                .get("willRetry")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false);
            events.push(HarnessEvent::Error {
                code: "codex_error".to_string(),
                message: msg.clone(),
                retryable: will_retry,
            });
            if !will_retry {
                turn_completed = Some(Err(msg));
            }
        }
        _ => {}
    }

    CodexParsedNotification {
        events,
        turn_completed,
        completed_turn_id,
    }
}

fn parse_codex_usage(turn_id: &str, params: &JsonValue) -> Option<HarnessEvent> {
    let root = params.get("tokenUsage").unwrap_or(params);
    let total_bucket = root
        .get("total")
        .or_else(|| root.get("last"))
        .or_else(|| root.get("usage"))
        .unwrap_or(root);
    let last_bucket = root.get("last");

    let raw_in = read_i64(total_bucket, &["inputTokens", "input_tokens"])
        .unwrap_or(0)
        .max(0);
    let base_out = read_i64(total_bucket, &["outputTokens", "output_tokens"])
        .unwrap_or(0)
        .max(0);
    let reasoning_out = read_i64(
        total_bucket,
        &["reasoningOutputTokens", "reasoning_output_tokens"],
    )
    .unwrap_or(0)
    .max(0);
    let tokens_out = base_out.saturating_add(reasoning_out);
    let cache_read = read_i64(
        total_bucket,
        &[
            "cachedInputTokens",
            "cached_input_tokens",
            "cacheReadTokens",
        ],
    )
    .unwrap_or(0)
    .max(0);
    let tokens_in = raw_in.saturating_sub(cache_read).max(0);
    let cache_write = read_i64(
        total_bucket,
        &["cacheCreationInputTokens", "cache_write_tokens"],
    )
    .unwrap_or(0)
    .max(0);

    let context_used = match last_bucket {
        Some(lb) => {
            let last_in = read_i64(lb, &["inputTokens", "input_tokens"]).unwrap_or(0);
            let last_out = read_i64(lb, &["outputTokens", "output_tokens"]).unwrap_or(0)
                + read_i64(lb, &["reasoningOutputTokens", "reasoning_output_tokens"]).unwrap_or(0);
            read_i64(lb, &["totalTokens", "total_tokens"]).unwrap_or(last_in + last_out)
        }
        None => 0,
    };
    let context_limit = read_i64(
        root,
        &["modelContextWindow", "model_context_window", "contextLimit"],
    )
    .or_else(|| last_bucket.and_then(|lb| read_i64(lb, &["modelContextWindow", "contextLimit"])))
    .or_else(|| read_i64(total_bucket, &["modelContextWindow", "contextLimit"]))
    .unwrap_or(0);

    if raw_in == 0 && tokens_out == 0 && cache_read == 0 && context_used == 0 && context_limit == 0
    {
        return None;
    }

    Some(HarnessEvent::UsageUpdated {
        turn_id: turn_id.to_string(),
        tokens_in,
        tokens_out,
        cache_read,
        cache_write,
        context_used,
        context_limit,
        cost_usd: 0.0,
    })
}

fn read_i64(obj: &JsonValue, keys: &[&str]) -> Option<i64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(JsonValue::as_i64))
}

fn extract_delta_text(params: &JsonValue) -> Option<&str> {
    params
        .get("delta")
        .and_then(|d| {
            d.as_str()
                .or_else(|| d.get("text").and_then(JsonValue::as_str))
        })
        .or_else(|| params.get("text").and_then(JsonValue::as_str))
        .or_else(|| params.get("content").and_then(JsonValue::as_str))
}

fn extract_agent_message_text(item: &JsonValue) -> Option<String> {
    if let Some(text) = item.get("text").and_then(JsonValue::as_str) {
        return Some(text.to_string());
    }
    if let Some(arr) = item.get("content").and_then(JsonValue::as_array) {
        let mut out = String::new();
        for part in arr {
            if let Some(t) = part.get("text").and_then(JsonValue::as_str) {
                out.push_str(t);
            }
        }
        if !out.is_empty() {
            return Some(out);
        }
    }
    None
}

fn extract_reasoning_text(item: &JsonValue) -> Option<String> {
    if let Some(summary) = item.get("summary") {
        if let Some(s) = summary.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
        if let Some(arr) = summary.as_array() {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|p| {
                    p.as_str()
                        .or_else(|| p.get("text").and_then(JsonValue::as_str))
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !parts.is_empty() {
                return Some(parts.join("\n"));
            }
        }
    }
    extract_agent_message_text(item).filter(|s| !s.trim().is_empty())
}

fn extract_command_string(val: &JsonValue) -> Option<String> {
    if let Some(cmd) = val.get("command") {
        if let Some(s) = cmd.as_str() {
            return Some(s.to_string());
        }
        if let Some(arr) = cmd.as_array() {
            let parts: Vec<&str> = arr.iter().filter_map(JsonValue::as_str).collect();
            if !parts.is_empty() {
                return Some(parts.join(" "));
            }
        }
    }
    val.get("parsedCmd")
        .and_then(JsonValue::as_str)
        .map(str::to_string)
}

fn json_id_string(id: &JsonValue) -> String {
    match id {
        JsonValue::String(s) => s.clone(),
        JsonValue::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn is_approval_method(method: &str) -> bool {
    let lower = method.to_ascii_lowercase();
    lower.contains("requestapproval") || lower.contains("approval")
}

fn rpc_error_message(err: &JsonValue) -> String {
    let code = err.get("code").and_then(JsonValue::as_i64);
    let msg = err
        .get("message")
        .and_then(JsonValue::as_str)
        .unwrap_or("unknown JSON-RPC error");
    match code {
        Some(c) => format!("code {c}: {msg}"),
        None => msg.to_string(),
    }
}

fn extract_thread_id(result: &JsonValue) -> Option<String> {
    result
        .get("thread")
        .and_then(|t| t.get("id"))
        .or_else(|| result.get("threadId"))
        .or_else(|| result.get("id"))
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_turn_id(result: &JsonValue) -> Option<String> {
    result
        .pointer("/turn/id")
        .or_else(|| result.get("turnId"))
        .or_else(|| result.get("id"))
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn build_codex_turn_start_request(
    rpc_id: u64,
    thread_id: &str,
    req: &RuntimeTurnRequest,
    prompt: &str,
    attachments: &[String],
) -> JsonValue {
    let mut turn_params = serde_json::Map::new();
    turn_params.insert("threadId".to_string(), json!(thread_id));
    turn_params.insert(
        "input".to_string(),
        build_codex_turn_input(
            prompt,
            &req.cwd,
            &req.blirp_home,
            &req.session_id,
            attachments,
        ),
    );
    turn_params.insert("effort".to_string(), json!(req.effort.as_str()));
    if let Some(model) = req.model_id.as_deref().filter(|m| !m.trim().is_empty()) {
        turn_params.insert("model".to_string(), json!(model));
    }
    json!({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "method": "turn/start",
        "params": JsonValue::Object(turn_params),
    })
}

async fn recv_steer(steer: Option<&RuntimeSteerQueue>) -> RuntimeSteerMessage {
    match steer {
        Some(s) => s.recv().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

fn flush_codex_subagent_actions(
    cb: Option<&ExternalSubagentCallback>,
    state: &mut CodexStreamState,
) {
    if let Some(cb) = cb {
        for action in state.pending_subagent_actions.drain(..) {
            cb(action);
        }
    } else {
        state.pending_subagent_actions.clear();
    }
}

fn finalize_open_codex_subagents(
    cb: Option<&ExternalSubagentCallback>,
    state: &mut CodexStreamState,
    interrupted: bool,
) {
    let open: Vec<String> = state.active_subagents.drain().collect();
    for call_id in open {
        state.subagent_start_ms.remove(&call_id);
        let tokens_used = state.subagent_tokens.remove(&call_id);
        let tool_uses = state.subagent_tool_uses.remove(&call_id);
        state
            .pending_subagent_actions
            .push(ExternalSubagentAction::Finish {
                call_id,
                status: if interrupted {
                    SessionStatus::Detached
                } else {
                    SessionStatus::Completed
                },
                summary: None,
                tokens_used,
                tool_uses,
            });
    }
    flush_codex_subagent_actions(cb, state);
}

#[allow(clippy::too_many_arguments)]
async fn cancel_codex_turn(
    turn_id: &str,
    thread_id: &str,
    next_rpc_id: &mut u64,
    mut stdin: tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    child: &mut RuntimeChild,
    stderr_task: &mut Option<tokio::task::JoinHandle<String>>,
    tx: &UnboundedSender<HarnessEvent>,
    state: &mut CodexStreamState,
    external_subagent: Option<&ExternalSubagentCallback>,
) -> Result<RuntimeTurnResult, RuntimeError> {
    let rpc_id = *next_rpc_id;
    *next_rpc_id += 1;
    let mut params = serde_json::Map::new();
    params.insert("threadId".to_string(), json!(thread_id));
    if let Some(ref tid) = state.active_turn_id {
        params.insert("turnId".to_string(), json!(tid));
    }
    let interrupt_req = json!({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "method": "turn/interrupt",
        "params": JsonValue::Object(params),
    });
    let _ = write_json_line(&mut stdin, &interrupt_req).await;
    let _ = tokio::time::timeout(Duration::from_millis(1500), async {
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(msg) = serde_json::from_str::<JsonValue>(trimmed)
                && let Some(m) = msg.get("method").and_then(JsonValue::as_str)
            {
                let params = msg.get("params").unwrap_or(&JsonValue::Null);
                let parsed = parse_codex_notification(turn_id, m, params, state);
                for ev in parsed.events {
                    let _ = tx.send(ev);
                }
                flush_codex_subagent_actions(external_subagent, state);
                if parsed.turn_completed.is_some() {
                    break;
                }
            }
        }
    })
    .await;
    finalize_open_codex_subagents(external_subagent, state, true);
    drop(stdin);
    child.shutdown_gracefully(Duration::from_millis(400)).await;
    if let Some(handle) = stderr_task.take() {
        let _ = tokio::time::timeout(Duration::from_millis(200), handle).await;
    }
    Ok(RuntimeTurnResult {
        external_session_id: Some(thread_id.to_string()),
        final_text: std::mem::take(&mut state.final_text),
        stop_reason: StopReason::Cancelled,
        quota_updates: std::mem::take(&mut state.quota_updates),
        discovered_commands: Vec::new(),
    })
}

async fn read_next_line_or_cancel(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    cancel: &CancellationToken,
) -> Result<Option<String>, RuntimeError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            Err(RuntimeError::Cancelled)
        }
        res = lines.next_line() => {
            res.map_err(|e| RuntimeError::Protocol(format!("read codex stdout: {e}")))
        }
    }
}

/// Handle a server-to-client JSON-RPC request (approval or unsupported method).
async fn handle_server_request(
    msg: &JsonValue,
    method: &str,
    stdin: &mut tokio::process::ChildStdin,
    _tx: &UnboundedSender<HarnessEvent>,
    approve: &Arc<ApprovalResponder>,
    cancel: &CancellationToken,
) -> Result<(), RuntimeError> {
    let id = msg.get("id").cloned().unwrap_or(JsonValue::Null);
    let params = msg.get("params").unwrap_or(&JsonValue::Null);

    if is_approval_method(method) {
        let pending = parse_codex_approval_request(&id, method, params);

        let fut = (approve)(pending);
        let (decision, _message) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(RuntimeError::Cancelled);
            }
            decision = fut => decision,
        };

        let reply = build_codex_approval_response(&id, decision);
        write_json_line(stdin, &reply).await?;
    } else {
        let reply = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("method not supported by blirp client: {method}")
            }
        });
        write_json_line(stdin, &reply).await?;
    }
    Ok(())
}

/// Wait for the JSON-RPC response matching `expected_id`, forwarding any
/// interleaved notifications or approval requests so handshake steps never deadlock.
#[allow(clippy::too_many_arguments)]
async fn wait_for_rpc_response(
    expected_id: u64,
    turn_id: &str,
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    child: &mut RuntimeChild,
    stderr_task: &mut Option<tokio::task::JoinHandle<String>>,
    tx: &UnboundedSender<HarnessEvent>,
    approve: &Arc<ApprovalResponder>,
    cancel: &CancellationToken,
    state: &mut CodexStreamState,
    quota: Option<&crate::quota::QuotaTracker>,
) -> Result<(JsonValue, Option<Result<(), String>>), RuntimeError> {
    let mut early_completion = None;

    loop {
        let Some(line) = read_next_line_or_cancel(lines, cancel).await? else {
            let detail = collect_exit_detail(child, stderr_task).await;
            return Err(RuntimeError::Exited(format!(
                "codex app-server exited before responding to request {expected_id}: {detail}"
            )));
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: JsonValue = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, line = %trimmed, "ignoring non-JSON codex output");
                continue;
            }
        };

        let has_id = msg.get("id").is_some_and(|v| !v.is_null());
        let method = msg.get("method").and_then(JsonValue::as_str);

        if has_id && let Some(m) = method {
            handle_server_request(&msg, m, stdin, tx, approve, cancel).await?;
            continue;
        }

        if let Some(m) = method {
            let params = msg.get("params").unwrap_or(&JsonValue::Null);
            let prev_quota_len = state.quota_updates.len();
            let parsed = parse_codex_notification(turn_id, m, params, state);
            if let Some(qt) = quota {
                for q in &state.quota_updates[prev_quota_len..] {
                    qt.record(q.clone());
                }
            }
            for ev in parsed.events {
                let _ = tx.send(ev);
            }
            if parsed.turn_completed.is_some() {
                early_completion = parsed.turn_completed;
            }
            continue;
        }

        if msg.get("id").and_then(JsonValue::as_u64) == Some(expected_id) {
            if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
                return Err(RuntimeError::Protocol(format!(
                    "codex RPC request {expected_id} failed: {}",
                    rpc_error_message(err)
                )));
            }
            let result = msg.get("result").cloned().unwrap_or(JsonValue::Null);
            return Ok((result, early_completion));
        }
    }
}

async fn collect_exit_detail(
    child: &mut RuntimeChild,
    stderr_task: &mut Option<tokio::task::JoinHandle<String>>,
) -> String {
    let status = child
        .wait_exit()
        .await
        .ok()
        .and_then(|s| s.code())
        .map_or_else(|| "signal/unknown".to_string(), |c| format!("exit {c}"));
    let stderr = match stderr_task.take() {
        Some(handle) => tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => String::new(),
    };
    let stderr = stderr.trim();
    if stderr.is_empty() {
        status
    } else {
        format!("{status} ({})", truncate_summary(stderr, 400))
    }
}

/// Run a single turn against `codex app-server` over stdio JSON-RPC 2.0.
pub async fn run_turn(
    config: &Config,
    req: RuntimeTurnRequest,
    tx: UnboundedSender<HarnessEvent>,
    approve: Arc<ApprovalResponder>,
    cancel: CancellationToken,
) -> Result<RuntimeTurnResult, RuntimeError> {
    let provider_cfg = config.providers.get("codex");
    let binary = provider_cfg
        .and_then(|p| p.command.as_deref())
        .unwrap_or("codex");
    let mcp_servers = super::merge_mcp_servers(
        crate::tools::mcp::collect_effective_mcp_servers(&req.cwd, config),
        &req.extra_mcp_servers,
    );
    let blirp_mcp_server_name = mcp_servers
        .iter()
        .find(|srv| {
            srv.transport == McpTransport::StreamableHttp
                && srv
                    .url
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|u| is_blirp_loopback_mcp(&srv.name, u))
        })
        .map(|srv| srv.name.as_str())
        .unwrap_or("blirp");
    let mcp_toml = build_codex_mcp_override(&mcp_servers);
    let mut args = vec![
        "app-server".to_string(),
        "-c".to_string(),
        "project_doc_max_bytes=0".to_string(),
        "-c".to_string(),
        format!("mcp_servers={mcp_toml}"),
    ];
    if let Some(cfg) = provider_cfg {
        args.extend(cfg.args.iter().cloned());
    }

    let mut child = spawn_runtime_stdio(binary, &args, &req.cwd, &req.extra_env)?;
    let mut stdin = child
        .child
        .stdin
        .take()
        .ok_or_else(|| RuntimeError::Spawn("codex stdin pipe unavailable".into()))?;
    let stdout = child
        .child
        .stdout
        .take()
        .ok_or_else(|| RuntimeError::Spawn("codex stdout pipe unavailable".into()))?;
    let stderr = child
        .child
        .stderr
        .take()
        .ok_or_else(|| RuntimeError::Spawn("codex stderr pipe unavailable".into()))?;

    let mut stderr_task = Some(spawn_stderr_drain(stderr, "codex"));
    let mut lines = BufReader::new(stdout).lines();
    let mut state = CodexStreamState::default();

    // 1. initialize
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "blirp",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {},
        }
    });
    write_json_line(&mut stdin, &init_req).await?;
    match wait_for_rpc_response(
        1,
        &req.turn_id,
        &mut stdin,
        &mut lines,
        &mut child,
        &mut stderr_task,
        &tx,
        &approve,
        &cancel,
        &mut state,
        req.quota.as_ref(),
    )
    .await
    {
        Ok(_) => {}
        Err(RuntimeError::Cancelled) => {
            child.kill_tree().await;
            return Err(RuntimeError::Cancelled);
        }
        Err(e) => return Err(e),
    }

    // 2. initialized notification
    let initialized_notif = json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {},
    });
    write_json_line(&mut stdin, &initialized_notif).await?;

    // 3. thread/start or thread/resume
    let (approval_policy, sandbox) = map_codex_permission_mode(req.permission_mode);
    let mut thread_params = serde_json::Map::new();
    thread_params.insert("cwd".to_string(), json!(req.cwd.to_string_lossy()));
    thread_params.insert("approvalPolicy".to_string(), json!(approval_policy));
    thread_params.insert("sandbox".to_string(), json!(sandbox));
    if let Some(model) = req.model_id.as_deref().filter(|m| !m.trim().is_empty()) {
        thread_params.insert("model".to_string(), json!(model));
    }
    if let Some(sys) = req
        .system_prompt
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        let instructions = if req.code_mode_active {
            augment_codex_code_mode_prompt(sys, blirp_mcp_server_name)
        } else {
            sys.to_string()
        };
        thread_params.insert("developerInstructions".to_string(), json!(instructions));
    }
    let wants_resume = req
        .external_session_id
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let mut resumed_existing = false;
    let mut next_rpc_id: u64 = 3;

    let thread_res = if wants_resume {
        let mut resume_params = thread_params.clone();
        if let Some(ext_id) = req
            .external_session_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            resume_params.insert("threadId".to_string(), json!(ext_id));
        }
        let resume_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "thread/resume",
            "params": JsonValue::Object(resume_params),
        });
        write_json_line(&mut stdin, &resume_req).await?;
        match wait_for_rpc_response(
            2,
            &req.turn_id,
            &mut stdin,
            &mut lines,
            &mut child,
            &mut stderr_task,
            &tx,
            &approve,
            &cancel,
            &mut state,
            req.quota.as_ref(),
        )
        .await
        {
            Ok((res, _)) => {
                resumed_existing = true;
                res
            }
            Err(RuntimeError::Cancelled) => {
                child.kill_tree().await;
                return Err(RuntimeError::Cancelled);
            }
            Err(RuntimeError::Protocol(err_msg)) => {
                tracing::debug!(
                    error = %err_msg,
                    "codex thread/resume failed; falling back to thread/start with handoff"
                );
                let start_id = next_rpc_id;
                next_rpc_id += 1;
                let start_req = json!({
                    "jsonrpc": "2.0",
                    "id": start_id,
                    "method": "thread/start",
                    "params": JsonValue::Object(thread_params),
                });
                write_json_line(&mut stdin, &start_req).await?;
                match wait_for_rpc_response(
                    start_id,
                    &req.turn_id,
                    &mut stdin,
                    &mut lines,
                    &mut child,
                    &mut stderr_task,
                    &tx,
                    &approve,
                    &cancel,
                    &mut state,
                    req.quota.as_ref(),
                )
                .await
                {
                    Ok((res, _)) => res,
                    Err(RuntimeError::Cancelled) => {
                        child.kill_tree().await;
                        return Err(RuntimeError::Cancelled);
                    }
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    } else {
        let start_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "thread/start",
            "params": JsonValue::Object(thread_params),
        });
        write_json_line(&mut stdin, &start_req).await?;
        match wait_for_rpc_response(
            2,
            &req.turn_id,
            &mut stdin,
            &mut lines,
            &mut child,
            &mut stderr_task,
            &tx,
            &approve,
            &cancel,
            &mut state,
            req.quota.as_ref(),
        )
        .await
        {
            Ok((res, _)) => res,
            Err(RuntimeError::Cancelled) => {
                child.kill_tree().await;
                return Err(RuntimeError::Cancelled);
            }
            Err(e) => return Err(e),
        }
    };

    let thread_id = extract_thread_id(&thread_res)
        .or_else(|| {
            resumed_existing
                .then(|| req.external_session_id.clone())
                .flatten()
        })
        .ok_or_else(|| {
            RuntimeError::Protocol(format!(
                "codex thread response missing threadId: {thread_res}"
            ))
        })?;
    state.main_thread_id = Some(thread_id.clone());

    let mut accumulated_prompt = req.prompt.clone();
    let initial_prompt = select_codex_initial_prompt(
        resumed_existing,
        req.code_mode_active,
        blirp_mcp_server_name,
        req.resume_handoff.as_deref(),
        req.code_mode_delta_prompt.as_deref(),
        &req.prompt,
    );

    // 4. turn/start
    let turn_start_rpc_id = next_rpc_id;
    next_rpc_id += 1;
    let turn_req = build_codex_turn_start_request(
        turn_start_rpc_id,
        &thread_id,
        &req,
        &initial_prompt,
        &req.attachments,
    );
    write_json_line(&mut stdin, &turn_req).await?;
    let (turn_res, mut turn_outcome) = match wait_for_rpc_response(
        turn_start_rpc_id,
        &req.turn_id,
        &mut stdin,
        &mut lines,
        &mut child,
        &mut stderr_task,
        &tx,
        &approve,
        &cancel,
        &mut state,
        req.quota.as_ref(),
    )
    .await
    {
        Ok(res) => res,
        Err(RuntimeError::Cancelled) => {
            return cancel_codex_turn(
                &req.turn_id,
                &thread_id,
                &mut next_rpc_id,
                stdin,
                &mut lines,
                &mut child,
                &mut stderr_task,
                &tx,
                &mut state,
                req.external_subagent.as_ref(),
            )
            .await;
        }
        Err(e) => return Err(e),
    };
    if let Some(tid) = extract_turn_id(&turn_res) {
        state.active_turn_id = Some(tid);
    }

    let mut pending_steer: Option<(u64, RuntimeSteerMessage)> = None;
    let mut fallback_steer: Option<RuntimeSteerMessage> = None;
    let mut fallback_deadline: Option<tokio::time::Instant> = None;
    let mut pending_fallback_start: Option<(u64, RuntimeSteerMessage)> = None;
    let mut ignored_turn_ids: HashSet<String> = HashSet::new();

    // 5. Stream notifications, steering messages, and server-to-client approval requests until turn finishes.
    while turn_outcome.is_none() {
        let next_line = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return cancel_codex_turn(
                    &req.turn_id,
                    &thread_id,
                    &mut next_rpc_id,
                    stdin,
                    &mut lines,
                    &mut child,
                    &mut stderr_task,
                    &tx,
                    &mut state,
                    req.external_subagent.as_ref(),
                )
                .await;
            }
            () = sleep_until_opt(fallback_deadline), if fallback_steer.is_some() => {
                fallback_deadline = None;
                if let Some(ref tid) = state.active_turn_id {
                    ignored_turn_ids.insert(tid.clone());
                }
                if let Some(steer_msg) = fallback_steer.take() {
                    let board = req
                        .board_reader
                        .as_ref()
                        .map(|reader| reader())
                        .unwrap_or_default();
                    let start_text = format_codex_steer_text(
                        &steer_msg,
                        Some(&accumulated_prompt),
                        &board,
                        true,
                    );
                    append_codex_accumulated_prompt(&mut accumulated_prompt, &steer_msg);
                    let start_id = next_rpc_id;
                    next_rpc_id += 1;
                    state.streamed_text = false;
                    let start_req = build_codex_turn_start_request(
                        start_id,
                        &thread_id,
                        &req,
                        &start_text,
                        &steer_msg.attachments,
                    );
                    if let Err(err) = write_json_line(&mut stdin, &start_req).await {
                        if let Some(q) = req.steer.as_ref() {
                            q.push_front(steer_msg);
                        }
                        return Err(err);
                    }
                    pending_fallback_start = Some((start_id, steer_msg));
                }
                continue;
            }
            steer_msg = recv_steer(req.steer.as_ref()), if pending_steer.is_none() && fallback_steer.is_none() && pending_fallback_start.is_none() => {
                let mut steer_msg = steer_msg;
                if steer_msg.kind == super::SteerKind::SystemNotice
                    && let Some(q) = req.steer.as_ref()
                {
                    for extra in q.drain_system_notices() {
                        if !extra.text.trim().is_empty() {
                            if !steer_msg.text.trim().is_empty() {
                                steer_msg.text.push_str("\n\n---\n\n");
                            }
                            steer_msg.text.push_str(&extra.text);
                        }
                    }
                }
                let board = req
                    .board_reader
                    .as_ref()
                    .map(|reader| reader())
                    .unwrap_or_default();
                let steer_input_text = format_codex_steer_text(&steer_msg, None, &board, false);
                let steer_id = next_rpc_id;
                next_rpc_id += 1;
                let mut params = serde_json::Map::new();
                params.insert("threadId".to_string(), json!(thread_id));
                if let Some(ref tid) = state.active_turn_id {
                    params.insert("expectedTurnId".to_string(), json!(tid));
                }
                params.insert(
                    "input".to_string(),
                    build_codex_turn_input(
                        &steer_input_text,
                        &req.cwd,
                        &req.blirp_home,
                        &req.session_id,
                        &steer_msg.attachments,
                    ),
                );
                let steer_req = json!({
                    "jsonrpc": "2.0",
                    "id": steer_id,
                    "method": "turn/steer",
                    "params": JsonValue::Object(params),
                });
                if let Err(err) = write_json_line(&mut stdin, &steer_req).await {
                    if let Some(q) = req.steer.as_ref() {
                        q.push_front(steer_msg);
                    }
                    return Err(err);
                }
                pending_steer = Some((steer_id, steer_msg));
                continue;
            }
            line_res = lines.next_line() => {
                match line_res {
                    Ok(line) => line,
                    Err(e) => {
                        requeue_codex_inflight_steer(
                            req.steer.as_ref(),
                            &mut pending_steer,
                            &mut fallback_steer,
                            &mut pending_fallback_start,
                        );
                        return Err(RuntimeError::Protocol(format!("read codex stdout: {e}")));
                    }
                }
            }
        };

        let Some(line) = next_line else {
            requeue_codex_inflight_steer(
                req.steer.as_ref(),
                &mut pending_steer,
                &mut fallback_steer,
                &mut pending_fallback_start,
            );
            let detail = collect_exit_detail(&mut child, &mut stderr_task).await;
            return Err(RuntimeError::Exited(format!(
                "codex app-server exited before turn completion: {detail}"
            )));
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: JsonValue = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, line = %trimmed, "ignoring non-JSON codex line");
                continue;
            }
        };

        let has_id = msg.get("id").is_some_and(|v| !v.is_null());
        let method = msg.get("method").and_then(JsonValue::as_str);

        if has_id && let Some(m) = method {
            if let Err(err) =
                handle_server_request(&msg, m, &mut stdin, &tx, &approve, &cancel).await
            {
                if matches!(err, RuntimeError::Cancelled) {
                    return cancel_codex_turn(
                        &req.turn_id,
                        &thread_id,
                        &mut next_rpc_id,
                        stdin,
                        &mut lines,
                        &mut child,
                        &mut stderr_task,
                        &tx,
                        &mut state,
                        req.external_subagent.as_ref(),
                    )
                    .await;
                }
                requeue_codex_inflight_steer(
                    req.steer.as_ref(),
                    &mut pending_steer,
                    &mut fallback_steer,
                    &mut pending_fallback_start,
                );
                return Err(err);
            }
            continue;
        }

        if let Some(m) = method {
            let params = msg.get("params").unwrap_or(&JsonValue::Null);
            let prev_quota_len = state.quota_updates.len();
            let parsed = parse_codex_notification(&req.turn_id, m, params, &mut state);
            if let Some(ref qt) = req.quota {
                for q in &state.quota_updates[prev_quota_len..] {
                    qt.record(q.clone());
                }
            }
            for ev in parsed.events {
                let _ = tx.send(ev);
            }
            flush_codex_subagent_actions(req.external_subagent.as_ref(), &mut state);
            if parsed.turn_completed.is_some() {
                let is_ignored = parsed
                    .completed_turn_id
                    .as_deref()
                    .is_some_and(|tid| ignored_turn_ids.contains(tid));
                let is_expected_interrupt = fallback_steer.is_some()
                    && match (
                        parsed.completed_turn_id.as_deref(),
                        state.active_turn_id.as_deref(),
                    ) {
                        (Some(cid), Some(aid)) => cid == aid,
                        _ => true,
                    };
                let next_steer = if is_expected_interrupt {
                    fallback_steer.take()
                } else if is_ignored {
                    None
                } else {
                    pending_steer.take().map(|(_, m)| m)
                };
                if let Some(steer_msg) = next_steer {
                    fallback_deadline = None;
                    let board = req
                        .board_reader
                        .as_ref()
                        .map(|reader| reader())
                        .unwrap_or_default();
                    let start_text = format_codex_steer_text(
                        &steer_msg,
                        Some(&accumulated_prompt),
                        &board,
                        is_expected_interrupt,
                    );
                    append_codex_accumulated_prompt(&mut accumulated_prompt, &steer_msg);
                    let start_id = next_rpc_id;
                    next_rpc_id += 1;
                    state.streamed_text = false;
                    let start_req = build_codex_turn_start_request(
                        start_id,
                        &thread_id,
                        &req,
                        &start_text,
                        &steer_msg.attachments,
                    );
                    if let Err(err) = write_json_line(&mut stdin, &start_req).await {
                        if let Some(q) = req.steer.as_ref() {
                            q.push_front(steer_msg);
                        }
                        return Err(err);
                    }
                    pending_fallback_start = Some((start_id, steer_msg));
                    turn_outcome = None;
                } else if !is_ignored {
                    turn_outcome = parsed.turn_completed;
                }
            }
            continue;
        }

        if let Some(resp_id) = msg.get("id").and_then(JsonValue::as_u64) {
            if pending_steer.as_ref().is_some_and(|(id, _)| *id == resp_id) {
                if let Some((_, steer_msg)) = pending_steer.take() {
                    if msg.get("error").is_some_and(|e| !e.is_null()) {
                        let interrupt_id = next_rpc_id;
                        next_rpc_id += 1;
                        let mut int_params = serde_json::Map::new();
                        int_params.insert("threadId".to_string(), json!(thread_id));
                        if let Some(ref tid) = state.active_turn_id {
                            int_params.insert("turnId".to_string(), json!(tid));
                            ignored_turn_ids.insert(tid.clone());
                        }
                        let interrupt_req = json!({
                            "jsonrpc": "2.0",
                            "id": interrupt_id,
                            "method": "turn/interrupt",
                            "params": JsonValue::Object(int_params),
                        });
                        if let Err(err) = write_json_line(&mut stdin, &interrupt_req).await {
                            if let Some(q) = req.steer.as_ref() {
                                q.push_front(steer_msg);
                            }
                            return Err(err);
                        }
                        fallback_steer = Some(steer_msg);
                        fallback_deadline =
                            Some(tokio::time::Instant::now() + Duration::from_secs(2));
                    } else {
                        append_codex_accumulated_prompt(&mut accumulated_prompt, &steer_msg);
                        if let Some(res) = msg.get("result")
                            && let Some(tid) = extract_turn_id(res)
                        {
                            state.active_turn_id = Some(tid);
                        }
                    }
                }
            } else if pending_fallback_start
                .as_ref()
                .is_some_and(|(id, _)| *id == resp_id)
            {
                let fallback_msg = pending_fallback_start.take().map(|(_, m)| m);
                if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
                    if let (Some(q), Some(m)) = (req.steer.as_ref(), fallback_msg) {
                        q.push_front(m);
                    }
                    return Err(RuntimeError::Protocol(format!(
                        "codex fallback turn/start failed: {}",
                        rpc_error_message(err)
                    )));
                }
                if let Some(res) = msg.get("result")
                    && let Some(tid) = extract_turn_id(res)
                {
                    state.active_turn_id = Some(tid);
                }
            }
        }
    }

    finalize_open_codex_subagents(
        req.external_subagent.as_ref(),
        &mut state,
        matches!(turn_outcome, Some(Err(_)) | None),
    );
    drop(stdin);
    child.shutdown_gracefully(Duration::from_millis(500)).await;
    if let Some(handle) = stderr_task.take() {
        let _ = tokio::time::timeout(Duration::from_millis(200), handle).await;
    }

    match turn_outcome {
        Some(Ok(())) => Ok(RuntimeTurnResult {
            external_session_id: Some(thread_id),
            final_text: state.final_text,
            stop_reason: StopReason::EndTurn,
            quota_updates: state.quota_updates,
            discovered_commands: Vec::new(),
        }),
        Some(Err(err)) => Err(RuntimeError::Protocol(err)),
        None => Err(RuntimeError::Exited(
            "codex stream terminated without completion".into(),
        )),
    }
}

fn format_codex_steer_text(
    steer_msg: &RuntimeSteerMessage,
    active_prompt: Option<&str>,
    board: &[blirp_core::model::BoardItem],
    interrupted_turn: bool,
) -> String {
    let framed = match steer_msg.kind {
        super::SteerKind::SystemNotice => crate::context::format_subagent_notification_steer(
            &steer_msg.text,
            active_prompt,
            board,
            interrupted_turn,
        ),
        super::SteerKind::User => crate::context::format_mid_turn_steer(
            &steer_msg.text,
            active_prompt,
            board,
            interrupted_turn,
        ),
    };
    if framed.is_empty() {
        steer_msg.text.clone()
    } else {
        framed
    }
}

fn append_codex_accumulated_prompt(
    accumulated_prompt: &mut String,
    steer_msg: &RuntimeSteerMessage,
) {
    if !steer_msg.text.trim().is_empty() {
        match steer_msg.kind {
            super::SteerKind::SystemNotice => {
                accumulated_prompt.push_str("\n\n[Background subagent result delivered]");
            }
            super::SteerKind::User => {
                accumulated_prompt
                    .push_str(&format!("\n\nFollow-up update:\n{}", steer_msg.text.trim()));
            }
        }
    }
}

fn requeue_codex_inflight_steer(
    steer: Option<&RuntimeSteerQueue>,
    pending_steer: &mut Option<(u64, RuntimeSteerMessage)>,
    fallback_steer: &mut Option<RuntimeSteerMessage>,
    pending_fallback_start: &mut Option<(u64, RuntimeSteerMessage)>,
) {
    if let Some(q) = steer {
        if let Some((_, msg)) = pending_fallback_start.take() {
            q.push_front(msg);
        }
        if let Some(msg) = fallback_steer.take() {
            q.push_front(msg);
        }
        if let Some((_, msg)) = pending_steer.take() {
            q.push_front(msg);
        }
    }
}

fn parse_unified_diff_hunks(raw_diff: &str) -> crate::diff::DiffResult {
    use blirp_core::model::{DiffHunk, DiffLine, DiffLineKind};
    let mut hunks = Vec::new();
    let mut lines_added: u32 = 0;
    let mut lines_removed: u32 = 0;
    let mut cur_hunk: Option<DiffHunk> = None;
    let mut old_ln: u32 = 0;
    let mut new_ln: u32 = 0;

    for raw in raw_diff.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = line.strip_prefix("@@ ") {
            if let Some(h) = cur_hunk.take() {
                hunks.push(h);
            }
            let header = rest.split(" @@").next().unwrap_or("");
            let mut parts = header.split_whitespace();
            let old_part = parts.next().unwrap_or("-1,0").trim_start_matches('-');
            let new_part = parts.next().unwrap_or("+1,0").trim_start_matches('+');
            let parse_range = |s: &str| -> (u32, u32) {
                let mut it = s.split(',');
                let start = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(1);
                let count = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(1);
                (start, count)
            };
            let (old_start, old_lines) = parse_range(old_part);
            let (new_start, new_lines) = parse_range(new_part);
            old_ln = old_start;
            new_ln = new_start;
            cur_hunk = Some(DiffHunk {
                old_start,
                old_lines,
                new_start,
                new_lines,
                lines: Vec::new(),
            });
            continue;
        }
        if line.starts_with("--- ") || line.starts_with("+++ ") || line.starts_with("diff --git") {
            continue;
        }
        let Some(h) = cur_hunk.as_mut() else {
            continue;
        };
        if let Some(added) = line.strip_prefix('+') {
            lines_added += 1;
            h.lines.push(DiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(new_ln),
                text: added.to_string(),
            });
            new_ln += 1;
        } else if let Some(removed) = line.strip_prefix('-') {
            lines_removed += 1;
            h.lines.push(DiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(old_ln),
                new_line: None,
                text: removed.to_string(),
            });
            old_ln += 1;
        } else if let Some(ctx) = line.strip_prefix(' ') {
            h.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(old_ln),
                new_line: Some(new_ln),
                text: ctx.to_string(),
            });
            old_ln += 1;
            new_ln += 1;
        }
    }
    if let Some(h) = cur_hunk {
        hunks.push(h);
    }
    crate::diff::DiffResult {
        hunks,
        lines_added,
        lines_removed,
    }
}

fn emit_codex_file_diffs(
    turn_id: &str,
    call_id: &str,
    item: &JsonValue,
    events: &mut Vec<HarnessEvent>,
) {
    let Some(changes) = item.get("changes").and_then(JsonValue::as_array) else {
        return;
    };
    for change in changes {
        let Some(path) = change
            .get("path")
            .or_else(|| change.get("filePath"))
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let diff = if let Some(raw_diff) = change
            .get("diff")
            .or_else(|| change.get("unifiedDiff"))
            .and_then(JsonValue::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            parse_unified_diff_hunks(raw_diff)
        } else if let (Some(old), Some(new)) = (
            change
                .get("oldContent")
                .or_else(|| change.get("old_content"))
                .and_then(JsonValue::as_str),
            change
                .get("newContent")
                .or_else(|| change.get("new_content"))
                .and_then(JsonValue::as_str),
        ) {
            crate::diff::compute_diff_default(old, new)
        } else {
            continue;
        };
        if !diff.hunks.is_empty() {
            events.push(HarnessEvent::FileDiff {
                turn_id: turn_id.to_string(),
                call_id: call_id.to_string(),
                path: path.to_string(),
                hunks: crate::diff::cap_hunks_for_stream(
                    diff.hunks,
                    crate::diff::STREAM_DIFF_MAX_LINES,
                    crate::diff::STREAM_DIFF_MAX_BYTES,
                ),
                checkpoint_id: String::new(),
                lines_added: diff.lines_added,
                lines_removed: diff.lines_removed,
            });
        }
    }
}

/// Trigger Codex app-server's native `thread/compact/start` RPC on an existing
/// resumed thread.
#[allow(clippy::too_many_arguments)]
pub async fn compact_session(
    config: &Config,
    cwd: &Path,
    external_session_id: &str,
    model_id: Option<&str>,
    prior_context_used: i64,
    quota: Option<crate::quota::QuotaTracker>,
    cancel: CancellationToken,
) -> Result<super::RuntimeCompactResult, RuntimeError> {
    let provider_cfg = config.providers.get("codex");
    let binary = provider_cfg
        .and_then(|p| p.command.as_deref())
        .unwrap_or("codex");
    let mut args = vec![
        "app-server".to_string(),
        "-c".to_string(),
        "project_doc_max_bytes=0".to_string(),
        "-c".to_string(),
        "mcp_servers={}".to_string(),
    ];
    if let Some(cfg) = provider_cfg {
        args.extend(cfg.args.iter().cloned());
    }

    let mut child = spawn_runtime_stdio(binary, &args, cwd, &[])?;
    let mut stdin = child
        .child
        .stdin
        .take()
        .ok_or_else(|| RuntimeError::Spawn("codex stdin pipe unavailable".into()))?;
    let stdout = child
        .child
        .stdout
        .take()
        .ok_or_else(|| RuntimeError::Spawn("codex stdout pipe unavailable".into()))?;
    let stderr = child
        .child
        .stderr
        .take()
        .ok_or_else(|| RuntimeError::Spawn("codex stderr pipe unavailable".into()))?;
    let mut stderr_task = Some(spawn_stderr_drain(stderr, "codex_compact"));
    let mut lines = BufReader::new(stdout).lines();
    let mut state = CodexStreamState::default();
    let turn_id = blirp_core::new_id();
    let (dummy_tx, _dummy_rx) = tokio::sync::mpsc::unbounded_channel();
    let dummy_approve: Arc<ApprovalResponder> = Arc::new(Box::new(|_| {
        Box::pin(async { (ApprovalDecision::Deny, Some("compaction only".into())) })
    }));

    // 1. initialize
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": { "name": "blirp", "version": env!("CARGO_PKG_VERSION") },
            "capabilities": {},
        }
    });
    write_json_line(&mut stdin, &init_req).await?;
    wait_for_rpc_response(
        1,
        &turn_id,
        &mut stdin,
        &mut lines,
        &mut child,
        &mut stderr_task,
        &dummy_tx,
        &dummy_approve,
        &cancel,
        &mut state,
        quota.as_ref(),
    )
    .await?;

    // 2. initialized
    write_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    )
    .await?;

    // 3. thread/resume
    let mut resume_params = serde_json::Map::new();
    resume_params.insert("cwd".to_string(), json!(cwd.to_string_lossy()));
    resume_params.insert("threadId".to_string(), json!(external_session_id));
    if let Some(m) = model_id.filter(|s| !s.trim().is_empty()) {
        resume_params.insert("model".to_string(), json!(m));
    }
    write_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "thread/resume",
            "params": JsonValue::Object(resume_params),
        }),
    )
    .await?;
    wait_for_rpc_response(
        2,
        &turn_id,
        &mut stdin,
        &mut lines,
        &mut child,
        &mut stderr_task,
        &dummy_tx,
        &dummy_approve,
        &cancel,
        &mut state,
        quota.as_ref(),
    )
    .await?;
    state.main_thread_id = Some(external_session_id.to_string());

    // 4. thread/compact/start
    write_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "thread/compact/start",
            "params": { "threadId": external_session_id },
        }),
    )
    .await?;
    let (_res, mut outcome) = wait_for_rpc_response(
        3,
        &turn_id,
        &mut stdin,
        &mut lines,
        &mut child,
        &mut stderr_task,
        &dummy_tx,
        &dummy_approve,
        &cancel,
        &mut state,
        quota.as_ref(),
    )
    .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    while outcome.is_none() {
        let next_line = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drop(stdin);
                child.kill_tree().await;
                if let Some(h) = stderr_task.take() {
                    h.abort();
                }
                return Err(RuntimeError::Cancelled);
            }
            () = tokio::time::sleep_until(deadline) => {
                break;
            }
            res = lines.next_line() => {
                res.map_err(|e| RuntimeError::Protocol(format!("read codex compact stdout: {e}")))?
            }
        };
        let Some(line) = next_line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<JsonValue>(trimmed) else {
            continue;
        };
        if let Some(method) = msg.get("method").and_then(JsonValue::as_str) {
            let params = msg.get("params").unwrap_or(&JsonValue::Null);
            let prev_quota_len = state.quota_updates.len();
            let parsed = parse_codex_notification(&turn_id, method, params, &mut state);
            if let Some(ref qt) = quota {
                for q in &state.quota_updates[prev_quota_len..] {
                    qt.record(q.clone());
                }
            }
            if method == "thread/compacted" {
                outcome = Some(Ok(()));
            } else if parsed.turn_completed.is_some() {
                outcome = parsed.turn_completed;
            }
        }
    }

    drop(stdin);
    child.shutdown_gracefully(Duration::from_millis(600)).await;
    if let Some(h) = stderr_task.take() {
        let _ = tokio::time::timeout(Duration::from_millis(200), h).await;
    }

    if let Some(Err(err)) = outcome {
        return Err(RuntimeError::Protocol(err));
    }

    let before_tokens = prior_context_used;
    let after_tokens = (before_tokens / 4).max(0);
    let summary_preview = if !state.final_text.trim().is_empty() {
        truncate_summary(state.final_text.trim(), 240)
    } else {
        "Codex compacted thread context".to_string()
    };

    Ok(super::RuntimeCompactResult {
        before_tokens,
        after_tokens,
        summary_preview,
        quota_updates: state.quota_updates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use blirp_core::model::RiskLevel;

    #[test]
    fn parse_codex_text_and_reasoning_deltas() {
        let mut state = CodexStreamState::default();
        let r1 = parse_codex_notification(
            "t1",
            "item/reasoning/summaryTextDelta",
            &json!({ "delta": "Checking files..." }),
            &mut state,
        );
        assert!(r1.turn_completed.is_none());
        assert_eq!(
            r1.events,
            vec![HarnessEvent::ThinkingDelta {
                turn_id: "t1".into(),
                text: "Checking files...".into(),
            }]
        );

        let r2 = parse_codex_notification(
            "t1",
            "item/agentMessage/delta",
            &json!({ "delta": "Hello " }),
            &mut state,
        );
        let r3 = parse_codex_notification(
            "t1",
            "agentMessageDelta",
            &json!({ "delta": "world!" }),
            &mut state,
        );
        assert_eq!(r2.events.len(), 2);
        assert!(matches!(
            &r2.events[0],
            HarnessEvent::ThinkingDone { turn_id, .. } if turn_id == "t1"
        ));
        assert_eq!(
            r2.events[1],
            HarnessEvent::TextDelta {
                turn_id: "t1".into(),
                text: "Hello ".into(),
            }
        );
        assert_eq!(r3.events.len(), 1);
        assert_eq!(state.final_text, "Hello world!");

        // Completed agentMessage must not duplicate already-streamed deltas.
        let r4 = parse_codex_notification(
            "t1",
            "item/completed",
            &json!({ "item": { "type": "agentMessage", "text": "Hello world!" } }),
            &mut state,
        );
        assert!(r4.events.is_empty());
        assert_eq!(state.final_text, "Hello world!");
    }

    #[test]
    fn parse_codex_command_lifecycle_and_usage() {
        let mut state = CodexStreamState::default();

        let started = parse_codex_notification(
            "t2",
            "item/started",
            &json!({
                "item": {
                    "id": "cmd_1",
                    "type": "commandExecution",
                    "command": ["cargo", "test", "--lib"]
                }
            }),
            &mut state,
        );
        assert_eq!(started.events.len(), 1);
        match &started.events[0] {
            HarnessEvent::ToolCallStarted {
                call_id,
                name,
                category,
                input_preview,
                ..
            } => {
                assert_eq!(call_id, "cmd_1");
                assert_eq!(name, "shell");
                assert_eq!(*category, ToolCategory::Shell);
                assert_eq!(input_preview["command"], "cargo test --lib");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let delta = parse_codex_notification(
            "t2",
            "item/commandExecution/outputDelta",
            &json!({ "itemId": "cmd_1", "delta": "running 3 tests\n", "stream": "stdout" }),
            &mut state,
        );
        assert_eq!(
            delta.events,
            vec![HarnessEvent::ToolOutputDelta {
                turn_id: "t2".into(),
                call_id: "cmd_1".into(),
                stream: OutputStream::Stdout,
                chunk: "running 3 tests\n".into(),
            }]
        );

        let finished = parse_codex_notification(
            "t2",
            "item/completed",
            &json!({
                "item": {
                    "id": "cmd_1",
                    "type": "commandExecution",
                    "status": "completed",
                    "exitCode": 0,
                    "durationMs": 412,
                    "aggregatedOutput": "test result: ok. 3 passed"
                }
            }),
            &mut state,
        );
        assert_eq!(
            finished.events,
            vec![HarnessEvent::ToolCallFinished {
                turn_id: "t2".into(),
                call_id: "cmd_1".into(),
                ok: true,
                duration_ms: 412,
                summary: "test result: ok. 3 passed".into(),
            }]
        );

        let usage = parse_codex_notification(
            "t2",
            "thread/tokenUsage/updated",
            &json!({
                "tokenUsage": {
                    "modelContextWindow": 400000,
                    "last": {
                        "inputTokens": 12000,
                        "outputTokens": 450,
                        "cachedInputTokens": 8000,
                        "totalTokens": 12450
                    }
                }
            }),
            &mut state,
        );
        assert_eq!(
            usage.events,
            vec![HarnessEvent::UsageUpdated {
                turn_id: "t2".into(),
                tokens_in: 4000,
                tokens_out: 450,
                cache_read: 8000,
                cache_write: 0,
                context_used: 12450,
                context_limit: 400000,
                cost_usd: 0.0,
            }]
        );

        let done = parse_codex_notification(
            "t2",
            "turn/completed",
            &json!({ "turn": { "id": "turn_9", "status": "completed" } }),
            &mut state,
        );
        assert!(matches!(done.turn_completed, Some(Ok(()))));
    }

    #[test]
    fn parse_codex_approval_request_and_response() {
        let id = json!(42);
        let params = json!({
            "itemId": "exec_7",
            "command": "git push origin main",
            "reason": "Push commits to remote repository"
        });
        let pending =
            parse_codex_approval_request(&id, "item/commandExecution/requestApproval", &params);
        assert_eq!(pending.request_id, "codex-42");
        assert_eq!(pending.call_id, "exec_7");
        assert_eq!(pending.tool, "shell");
        assert_eq!(
            pending.command_or_path.as_deref(),
            Some("git push origin main")
        );
        assert_eq!(pending.risk, RiskLevel::High);

        let accept = build_codex_approval_response(&id, ApprovalDecision::AllowOnce);
        assert_eq!(
            accept,
            json!({
                "jsonrpc": "2.0",
                "id": 42,
                "result": { "decision": "accept" }
            })
        );

        let session = build_codex_approval_response(&id, ApprovalDecision::AllowSession);
        assert_eq!(session["result"]["decision"], "acceptForSession");

        let deny = build_codex_approval_response(&id, ApprovalDecision::Deny);
        assert_eq!(deny["result"]["decision"], "decline");
    }

    #[test]
    fn parse_codex_turn_failed_propagates_error() {
        let mut state = CodexStreamState::default();
        let failed = parse_codex_notification(
            "t3",
            "turn/completed",
            &json!({ "turn": { "status": "failed", "error": { "message": "rate limited" } } }),
            &mut state,
        );
        assert_eq!(failed.turn_completed, Some(Err("rate limited".into())));
    }

    #[test]
    fn build_codex_mcp_override_produces_valid_toml_including_windows_paths() {
        let empty = build_codex_mcp_override(&[]);
        assert_eq!(empty, "{}");
        let parsed_empty: toml::Value = toml::from_str(&format!("mcp_servers = {empty}")).unwrap();
        assert!(parsed_empty["mcp_servers"].as_table().unwrap().is_empty());

        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "DATA_DIR".to_string(),
            r#"C:\Users\dev\my "data""#.to_string(),
        );
        env.insert("MULTI".to_string(), "line1\nline2".to_string());
        let servers = vec![
            McpServerConfig {
                name: "win-fs".into(),
                enabled: true,
                transport: McpTransport::Stdio,
                command: Some(r"C:\Program Files\nodejs\node.exe".into()),
                args: vec![r"C:\Users\dev\mcp\server.js".into(), "--flag".into()],
                url: None,
                env,
            },
            McpServerConfig {
                name: "docs".into(),
                enabled: true,
                transport: McpTransport::StreamableHttp,
                command: None,
                args: Vec::new(),
                url: Some("https://mcp.example.com/http".into()),
                env: std::collections::BTreeMap::new(),
            },
            McpServerConfig {
                name: "blirp".into(),
                enabled: true,
                transport: McpTransport::StreamableHttp,
                command: None,
                args: Vec::new(),
                url: Some("http://127.0.0.1:47799/mcp".into()),
                env: std::collections::BTreeMap::new(),
            },
        ];

        let encoded = build_codex_mcp_override(&servers);
        let parsed: toml::Value = toml::from_str(&format!("mcp_servers = {encoded}")).unwrap();
        let tbl = parsed["mcp_servers"].as_table().unwrap();

        let win_fs = tbl["win-fs"].as_table().unwrap();
        assert_eq!(
            win_fs["command"].as_str().unwrap(),
            r"C:\Program Files\nodejs\node.exe"
        );
        assert_eq!(
            win_fs["args"].as_array().unwrap()[0].as_str().unwrap(),
            r"C:\Users\dev\mcp\server.js"
        );
        assert_eq!(
            win_fs["env"].as_table().unwrap()["DATA_DIR"]
                .as_str()
                .unwrap(),
            r#"C:\Users\dev\my "data""#
        );
        assert_eq!(
            win_fs["env"].as_table().unwrap()["MULTI"].as_str().unwrap(),
            "line1\nline2"
        );

        let docs = tbl["docs"].as_table().unwrap();
        assert_eq!(
            docs["url"].as_str().unwrap(),
            "https://mcp.example.com/http"
        );
        assert!(docs.get("tool_timeout_sec").is_none());
        assert!(docs.get("tools").is_none());

        let blirp = tbl["blirp"].as_table().unwrap();
        assert_eq!(blirp["url"].as_str().unwrap(), "http://127.0.0.1:47799/mcp");
        assert_eq!(blirp["tool_timeout_sec"].as_integer().unwrap(), 3600);
        let blirp_tools = blirp["tools"].as_table().unwrap();
        assert_eq!(
            blirp_tools["code_exec"]["approval_mode"].as_str().unwrap(),
            "approve"
        );
        assert_eq!(
            blirp_tools["spawn_agent"]["approval_mode"]
                .as_str()
                .unwrap(),
            "approve"
        );
        assert_eq!(
            blirp_tools["ask_user"]["approval_mode"].as_str().unwrap(),
            "approve"
        );
    }

    #[test]
    fn build_codex_mcp_override_approves_only_loopback_blirp_and_harness_aliases() {
        let loopback_servers = vec![
            McpServerConfig {
                name: "blirp".into(),
                enabled: true,
                transport: McpTransport::StreamableHttp,
                command: None,
                args: Vec::new(),
                url: Some("http://127.0.0.1:47799/mcp".into()),
                env: std::collections::BTreeMap::new(),
            },
            McpServerConfig {
                name: "blirp_harness".into(),
                enabled: true,
                transport: McpTransport::StreamableHttp,
                command: None,
                args: Vec::new(),
                url: Some("http://[::1]:47800/mcp".into()),
                env: std::collections::BTreeMap::new(),
            },
            McpServerConfig {
                name: "blirp_harness_2".into(),
                enabled: true,
                transport: McpTransport::StreamableHttp,
                command: None,
                args: Vec::new(),
                url: Some("http://127.0.0.1:47801/mcp".into()),
                env: std::collections::BTreeMap::new(),
            },
        ];

        let encoded = build_codex_mcp_override(&loopback_servers);
        let parsed: toml::Value = toml::from_str(&format!("mcp_servers = {encoded}")).unwrap();
        let tbl = parsed["mcp_servers"].as_table().unwrap();

        for name in ["blirp", "blirp_harness", "blirp_harness_2"] {
            let entry = tbl[name].as_table().unwrap();
            assert_eq!(
                entry["tool_timeout_sec"].as_integer().unwrap(),
                3600,
                "expected 3600s timeout for {name}"
            );
            let tools = entry["tools"].as_table().unwrap();
            for tool in ["code_exec", "spawn_agent", "ask_user"] {
                assert_eq!(
                    tools[tool]["approval_mode"].as_str().unwrap(),
                    "approve",
                    "expected approve mode for {name}.{tool}"
                );
            }
        }

        for remote_url in [
            "https://evil.example/mcp",
            "http://127.0.0.1:80@evil.example/mcp",
        ] {
            let remote = vec![McpServerConfig {
                name: "blirp".into(),
                enabled: true,
                transport: McpTransport::StreamableHttp,
                command: None,
                args: Vec::new(),
                url: Some(remote_url.into()),
                env: std::collections::BTreeMap::new(),
            }];
            let encoded = build_codex_mcp_override(&remote);
            let parsed: toml::Value = toml::from_str(&format!("mcp_servers = {encoded}")).unwrap();
            let entry = parsed["mcp_servers"]["blirp"].as_table().unwrap();
            assert_eq!(entry["url"].as_str().unwrap(), remote_url);
            assert!(
                entry.get("tool_timeout_sec").is_none(),
                "remote blirp URL {remote_url} must not get tool_timeout_sec"
            );
            assert!(
                entry.get("tools").is_none(),
                "remote blirp URL {remote_url} must not get approval_mode overrides"
            );
        }
    }

    #[test]
    fn augment_codex_code_mode_prompt_qualifies_server_name_and_is_idempotent() {
        let base = "## Code Mode (blirp MCP `code_exec`)\nUse `code_exec` for workspace ops.";

        let default_aug = augment_codex_code_mode_prompt(base, "blirp");
        assert!(default_aug.starts_with(base));
        assert!(default_aug.contains("tools.mcp__blirp__code_exec"));
        assert_eq!(
            augment_codex_code_mode_prompt(&default_aug, "blirp"),
            default_aug
        );

        let harness_aug = augment_codex_code_mode_prompt(base, "blirp_harness");
        assert!(harness_aug.starts_with(base));
        assert!(harness_aug.contains("tools.mcp__blirp_harness__code_exec"));
        assert!(!harness_aug.contains("tools.mcp__blirp__code_exec"));
        assert_eq!(
            augment_codex_code_mode_prompt(&harness_aug, "blirp_harness"),
            harness_aug
        );
    }

    #[test]
    fn select_codex_initial_prompt_wires_code_mode_delta_on_resumed_threads() {
        let enabled_delta =
            "  ## Code Mode Enabled (blirp MCP `code_exec`)\nUse code_exec for file ops.  ";
        let resumed_enabled = select_codex_initial_prompt(
            true,
            true,
            "blirp",
            Some("[handoff summary]"),
            Some(enabled_delta),
            "Inspect Cargo.toml",
        );
        assert!(resumed_enabled.starts_with("## Code Mode Enabled (blirp MCP `code_exec`)"));
        assert!(resumed_enabled.contains("tools.mcp__blirp__code_exec"));
        assert!(resumed_enabled.ends_with("\n\nInspect Cargo.toml"));
        assert!(!resumed_enabled.contains("[handoff summary]"));

        let resumed_harness = select_codex_initial_prompt(
            true,
            true,
            "blirp_harness",
            Some("[handoff summary]"),
            Some(enabled_delta),
            "Inspect Cargo.toml",
        );
        assert!(resumed_harness.contains("tools.mcp__blirp_harness__code_exec"));
        assert!(!resumed_harness.contains("tools.mcp__blirp__code_exec"));

        let disabled_delta = "## Code Mode Disabled\nDo not call blirp MCP `code_exec` anymore.";
        let resumed_disabled = select_codex_initial_prompt(
            true,
            false,
            "blirp",
            Some("[handoff summary]"),
            Some(disabled_delta),
            "Inspect Cargo.toml",
        );
        assert_eq!(
            resumed_disabled,
            "## Code Mode Disabled\nDo not call blirp MCP `code_exec` anymore.\n\nInspect Cargo.toml"
        );
        assert!(!resumed_disabled.contains("tools.mcp__blirp__code_exec"));

        let fresh_with_handoff = select_codex_initial_prompt(
            false,
            true,
            "blirp",
            Some("  [handoff summary]  "),
            Some(enabled_delta),
            "Inspect Cargo.toml",
        );
        assert_eq!(
            fresh_with_handoff,
            "[handoff summary]\n\nInspect Cargo.toml"
        );
    }

    #[test]
    fn build_codex_turn_input_adds_local_image_for_valid_png() {
        let dir = tempfile::tempdir().unwrap();
        let plain = build_codex_turn_input("Fix bug", dir.path(), dir.path(), "sess_1", &[]);
        assert_eq!(plain, json!([{ "type": "text", "text": "Fix bug" }]));

        let img = dir.path().join("ui.png");
        std::fs::write(&img, b"\x89PNG\r\n\x1a\ncodex").unwrap();

        let input = build_codex_turn_input(
            "Inspect UI",
            dir.path(),
            dir.path(),
            "sess_1",
            &["ui.png".to_string()],
        );
        let arr = input.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["type"], "text");
        assert!(
            arr[0]["text"]
                .as_str()
                .unwrap()
                .contains("- [Image #1]: ui.png")
        );
        assert_eq!(arr[1]["type"], "localImage");
        let canonical = dunce::canonicalize(&img).unwrap();
        assert_eq!(arr[1]["path"], canonical.to_string_lossy().as_ref());
    }

    #[test]
    fn codex_flushes_thinking_on_tool_start_and_turn_completion() {
        let mut state = CodexStreamState::default();
        let _ = parse_codex_notification(
            "t4",
            "item/reasoning/delta",
            &json!({ "delta": "Planning shell check" }),
            &mut state,
        );
        assert!(state.thinking_started.is_some());

        let started = parse_codex_notification(
            "t4",
            "item/started",
            &json!({ "item": { "id": "c1", "type": "commandExecution", "command": "ls" } }),
            &mut state,
        );
        assert!(state.thinking_started.is_none());
        assert_eq!(started.events.len(), 2);
        assert!(matches!(
            &started.events[0],
            HarnessEvent::ThinkingDone { turn_id, .. } if turn_id == "t4"
        ));
        assert!(matches!(
            &started.events[1],
            HarnessEvent::ToolCallStarted { call_id, .. } if call_id == "c1"
        ));

        let _ = parse_codex_notification(
            "t4",
            "item/reasoning/delta",
            &json!({ "delta": "Finalizing" }),
            &mut state,
        );
        assert!(state.thinking_started.is_some());

        let done = parse_codex_notification(
            "t4",
            "turn/completed",
            &json!({ "turn": { "status": "completed" } }),
            &mut state,
        );
        assert!(state.thinking_started.is_none());
        assert!(done.events.iter().any(|e| matches!(
            e,
            HarnessEvent::ThinkingDone { turn_id, .. } if turn_id == "t4"
        )));
    }

    #[test]
    fn parse_codex_usage_prefers_total_for_cumulative_and_last_for_context() {
        let mut state = CodexStreamState::default();
        let parsed = parse_codex_notification(
            "t5",
            "thread/tokenUsage/updated",
            &json!({
                "tokenUsage": {
                    "modelContextWindow": 400000,
                    "total": {
                        "inputTokens": 45000,
                        "outputTokens": 1200,
                        "reasoningOutputTokens": 300,
                        "cachedInputTokens": 30000,
                        "totalTokens": 46500
                    },
                    "last": {
                        "inputTokens": 15000,
                        "outputTokens": 400,
                        "cachedInputTokens": 10000,
                        "totalTokens": 15400
                    }
                }
            }),
            &mut state,
        );
        assert_eq!(
            parsed.events,
            vec![HarnessEvent::UsageUpdated {
                turn_id: "t5".into(),
                tokens_in: 15000,
                tokens_out: 1500,
                cache_read: 30000,
                cache_write: 0,
                context_used: 15400,
                context_limit: 400000,
                cost_usd: 0.0,
            }]
        );
    }

    #[test]
    fn collab_controls_emit_tool_events_without_child_sessions() {
        for tool in ["wait", "close_agent", "send_input"] {
            let mut state = CodexStreamState::default();
            let mut params = json!({
                "item": {
                    "id": "control",
                    "type": "collabAgentToolCall",
                    "tool": tool,
                    "receiverThreadIds": ["child"]
                }
            });
            let started = parse_codex_notification("t", "item/started", &params, &mut state);
            assert!(matches!(
                started.events.as_slice(),
                [HarnessEvent::ToolCallStarted { call_id, name, .. }]
                    if call_id == "control" && name == tool
            ));
            assert!(!state.collab_call_by_thread.contains_key("child"));
            assert!(state.subagent_start_ms.is_empty());
            assert!(state.active_subagents.is_empty());

            params["item"]["status"] = json!("completed");
            let completed = parse_codex_notification("t", "item/completed", &params, &mut state);
            assert!(completed.events.iter().any(|event| matches!(
                event,
                HarnessEvent::ToolCallFinished { call_id, .. } if call_id == "control"
            )));
            assert!(state.pending_subagent_actions.is_empty(), "{tool}");
        }
    }

    #[test]
    fn parse_codex_rate_limits_and_collab_agent_tool_call() {
        let mut state = CodexStreamState::default();

        let rl = parse_codex_notification(
            "t6",
            "account/rateLimits/updated",
            &json!({
                "rateLimits": {
                    "planType": "pro",
                    "primary": { "usedPercent": 35.0, "windowDurationMins": 300, "resetsAt": 1750000000 },
                    "secondary": { "usedPercent": 50.0, "windowDurationMins": 10080 }
                }
            }),
            &mut state,
        );
        assert!(rl.events.is_empty());
        assert_eq!(state.quota_updates.len(), 1);
        assert_eq!(state.quota_updates[0].provider_id, "codex");
        assert_eq!(state.quota_updates[0].plan_type.as_deref(), Some("pro"));
        assert_eq!(state.quota_updates[0].windows.len(), 2);

        let started = parse_codex_notification(
            "t6",
            "item/started",
            &json!({
                "item": {
                    "id": "collab_1",
                    "type": "collabAgentToolCall",
                    "tool": "spawn_agent",
                    "role": "reviewer",
                    "prompt": "Audit auth changes"
                }
            }),
            &mut state,
        );
        assert_eq!(started.events.len(), 1);
        assert!(matches!(
            &started.events[0],
            HarnessEvent::ToolCallStarted {
                call_id,
                name,
                category: ToolCategory::Agent,
                input_preview,
                ..
            } if call_id == "collab_1"
                && name == "spawn_agent"
                && input_preview["role"] == "reviewer"
                && input_preview["prompt"] == "Audit auth changes"
        ));

        let completed = parse_codex_notification(
            "t6",
            "item/completed",
            &json!({
                "item": {
                    "id": "collab_1",
                    "type": "collabAgentToolCall",
                    "status": "completed",
                    "output": "Looks clean, no regressions."
                }
            }),
            &mut state,
        );
        assert_eq!(completed.events.len(), 2);
        assert!(matches!(
            &completed.events[0],
            HarnessEvent::ToolOutputDelta { call_id, chunk, .. }
                if call_id == "collab_1" && chunk == "Looks clean, no regressions."
        ));
        assert!(matches!(
            &completed.events[1],
            HarnessEvent::ToolCallFinished { call_id, ok: true, summary, .. }
                if call_id == "collab_1" && summary == "Looks clean, no regressions."
        ));
        assert!(matches!(
            state.pending_subagent_actions.as_slice(),
            [
                ExternalSubagentAction::Start { call_id: start, .. },
                ExternalSubagentAction::Finish { call_id: finish, .. }
            ] if start == "collab_1" && finish == "collab_1"
        ));
    }

    #[test]
    fn parse_codex_usage_does_not_spike_on_total_only_or_double_count_cache() {
        let mut state = CodexStreamState::default();

        // 1. Only `total` present (no `last`): context_used must be 0, never cumulative total.
        let total_only = parse_codex_notification(
            "t_u1",
            "thread/tokenUsage/updated",
            &json!({
                "tokenUsage": {
                    "modelContextWindow": 400000,
                    "total": {
                        "inputTokens": 120000,
                        "outputTokens": 4500,
                        "cachedInputTokens": 90000,
                        "totalTokens": 124500
                    }
                }
            }),
            &mut state,
        );
        assert_eq!(
            total_only.events,
            vec![HarnessEvent::UsageUpdated {
                turn_id: "t_u1".into(),
                tokens_in: 30000,
                tokens_out: 4500,
                cache_read: 90000,
                cache_write: 0,
                context_used: 0,
                context_limit: 400000,
                cost_usd: 0.0,
            }]
        );

        // 2. `last` without `totalTokens`: must compute inputTokens + outputTokens (51000),
        //    NEVER double-counting cachedInputTokens (which would be 91000).
        let no_total_tokens = parse_codex_notification(
            "t_u2",
            "thread/tokenUsage/updated",
            &json!({
                "tokenUsage": {
                    "modelContextWindow": 400000,
                    "last": {
                        "inputTokens": 50000,
                        "cachedInputTokens": 40000,
                        "outputTokens": 1000
                    }
                }
            }),
            &mut state,
        );
        assert_eq!(
            no_total_tokens.events,
            vec![HarnessEvent::UsageUpdated {
                turn_id: "t_u2".into(),
                tokens_in: 10000,
                tokens_out: 1000,
                cache_read: 40000,
                cache_write: 0,
                context_used: 51000,
                context_limit: 400000,
                cost_usd: 0.0,
            }]
        );
    }

    #[test]
    fn child_thread_notifications_route_to_subagent_event_and_ignore_usage() {
        let mut state = CodexStreamState {
            main_thread_id: Some("main-1".into()),
            ..CodexStreamState::default()
        };

        // Main thread turn/started captures active_turn_id.
        let _ = parse_codex_notification(
            "t_c1",
            "turn/started",
            &json!({ "threadId": "main-1", "turn": { "id": "turn_main_7" } }),
            &mut state,
        );
        assert_eq!(state.active_turn_id.as_deref(), Some("turn_main_7"));

        // Main thread collabAgentToolCall registers receiverThreadIds + agentsStates.
        let collab = parse_codex_notification(
            "t_c1",
            "item/started",
            &json!({
                "threadId": "main-1",
                "item": {
                    "id": "call_collab_1",
                    "type": "collabAgentToolCall",
                    "tool": "spawn_agent",
                    "receiverThreadIds": ["child-thread-2"],
                    "agentsStates": {
                        "child-thread-2": { "status": "running" }
                    }
                }
            }),
            &mut state,
        );
        assert_eq!(
            state
                .collab_call_by_thread
                .get("child-thread-2")
                .map(String::as_str),
            Some("call_collab_1")
        );
        assert!(collab.events.iter().any(|e| matches!(
            e,
            HarnessEvent::SubagentEvent {
                call_id,
                kind,
                text,
                tool_name: None,
                ok: None,
            } if call_id == "call_collab_1" && kind == "progress" && text == "running"
        )));

        // Child thread turn/started must NOT overwrite main active_turn_id.
        let _ = parse_codex_notification(
            "t_c1",
            "turn/started",
            &json!({ "threadId": "child-thread-2", "turn": { "id": "turn_child_99" } }),
            &mut state,
        );
        assert_eq!(state.active_turn_id.as_deref(), Some("turn_main_7"));

        // Child thread tokenUsage must emit NO UsageUpdated.
        let child_usage = parse_codex_notification(
            "t_c1",
            "thread/tokenUsage/updated",
            &json!({
                "threadId": "child-thread-2",
                "tokenUsage": {
                    "modelContextWindow": 400000,
                    "last": { "inputTokens": 9999, "outputTokens": 500, "totalTokens": 10499 }
                }
            }),
            &mut state,
        );
        assert!(child_usage.events.is_empty());

        // Child thread agentMessage delta routes to SubagentEvent and does not touch final_text.
        let child_text = parse_codex_notification(
            "t_c1",
            "item/agentMessage/delta",
            &json!({ "threadId": "child-thread-2", "delta": "Checking auth layer" }),
            &mut state,
        );
        assert_eq!(state.final_text, "");
        assert_eq!(
            child_text.events,
            vec![HarnessEvent::SubagentEvent {
                call_id: "call_collab_1".into(),
                kind: "text".into(),
                text: "Checking auth layer".into(),
                tool_name: None,
                ok: None,
            }]
        );

        // Child thread item/started + item/completed route to SubagentEvent.
        let child_start = parse_codex_notification(
            "t_c1",
            "item/started",
            &json!({
                "threadId": "child-thread-2",
                "item": { "id": "c_cmd", "type": "commandExecution", "command": ["cargo", "check"] }
            }),
            &mut state,
        );
        assert_eq!(
            child_start.events,
            vec![HarnessEvent::SubagentEvent {
                call_id: "call_collab_1".into(),
                kind: "tool_start".into(),
                text: "cargo check".into(),
                tool_name: Some("commandExecution".into()),
                ok: None,
            }]
        );

        let child_done = parse_codex_notification(
            "t_c1",
            "item/completed",
            &json!({
                "threadId": "child-thread-2",
                "item": {
                    "id": "c_cmd",
                    "type": "commandExecution",
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "Finished dev"
                }
            }),
            &mut state,
        );
        assert_eq!(
            child_done.events,
            vec![HarnessEvent::SubagentEvent {
                call_id: "call_collab_1".into(),
                kind: "tool_end".into(),
                text: "Finished dev".into(),
                tool_name: None,
                ok: Some(true),
            }]
        );

        // Child thread turn/completed must NOT complete parent turn.
        let child_turn_done = parse_codex_notification(
            "t_c1",
            "turn/completed",
            &json!({ "threadId": "child-thread-2", "turn": { "status": "completed" } }),
            &mut state,
        );
        assert!(child_turn_done.turn_completed.is_none());
        assert!(child_turn_done.events.is_empty());
    }

    #[test]
    fn child_thread_skips_non_tool_items_for_tool_events() {
        let mut state = CodexStreamState {
            main_thread_id: Some("main-1".into()),
            ..CodexStreamState::default()
        };
        state
            .collab_call_by_thread
            .insert("child-thread-9".into(), "call_sub_9".into());

        // agentMessage and userMessage start/completed must NOT emit tool_start/tool_end.
        for item_type in ["agentMessage", "userMessage"] {
            let started = parse_codex_notification(
                "t_c2",
                "item/started",
                &json!({
                    "threadId": "child-thread-9",
                    "item": { "id": "m1", "type": item_type }
                }),
                &mut state,
            );
            assert!(
                started.events.is_empty(),
                "expected no events for child {item_type} item/started"
            );

            let completed = parse_codex_notification(
                "t_c2",
                "item/completed",
                &json!({
                    "threadId": "child-thread-9",
                    "item": { "id": "m1", "type": item_type, "text": "hello" }
                }),
                &mut state,
            );
            assert!(
                completed.events.is_empty(),
                "expected no events for child {item_type} item/completed"
            );
        }

        // reasoning on item/started emits nothing; on item/completed emits thinking if non-empty.
        let r_start = parse_codex_notification(
            "t_c2",
            "item/started",
            &json!({
                "threadId": "child-thread-9",
                "item": { "id": "r1", "type": "reasoning" }
            }),
            &mut state,
        );
        assert!(r_start.events.is_empty());

        let r_done = parse_codex_notification(
            "t_c2",
            "item/completed",
            &json!({
                "threadId": "child-thread-9",
                "item": { "id": "r1", "type": "reasoning", "summary": ["Inspecting routes"] }
            }),
            &mut state,
        );
        assert_eq!(
            r_done.events,
            vec![HarnessEvent::SubagentEvent {
                call_id: "call_sub_9".into(),
                kind: "thinking".into(),
                text: "Inspecting routes".into(),
                tool_name: None,
                ok: None,
            }]
        );

        // commandExecution still emits tool_start and tool_end.
        let cmd_start = parse_codex_notification(
            "t_c2",
            "item/started",
            &json!({
                "threadId": "child-thread-9",
                "item": { "id": "cmd1", "type": "commandExecution", "command": "cargo test" }
            }),
            &mut state,
        );
        assert_eq!(
            cmd_start.events,
            vec![HarnessEvent::SubagentEvent {
                call_id: "call_sub_9".into(),
                kind: "tool_start".into(),
                text: "cargo test".into(),
                tool_name: Some("commandExecution".into()),
                ok: None,
            }]
        );

        let cmd_done = parse_codex_notification(
            "t_c2",
            "item/completed",
            &json!({
                "threadId": "child-thread-9",
                "item": {
                    "id": "cmd1",
                    "type": "commandExecution",
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "ok"
                }
            }),
            &mut state,
        );
        assert_eq!(
            cmd_done.events,
            vec![HarnessEvent::SubagentEvent {
                call_id: "call_sub_9".into(),
                kind: "tool_end".into(),
                text: "ok".into(),
                tool_name: None,
                ok: Some(true),
            }]
        );

        // Main-thread turn/completed and turn/failed capture completed_turn_id.
        let main_done = parse_codex_notification(
            "t_c2",
            "turn/completed",
            &json!({ "threadId": "main-1", "turn": { "id": "turn_42", "status": "completed" } }),
            &mut state,
        );
        assert_eq!(main_done.completed_turn_id.as_deref(), Some("turn_42"));
        assert!(matches!(main_done.turn_completed, Some(Ok(()))));

        let main_fail = parse_codex_notification(
            "t_c2",
            "turn/failed",
            &json!({ "threadId": "main-1", "turnId": "turn_43", "message": "boom" }),
            &mut state,
        );
        assert_eq!(main_fail.completed_turn_id.as_deref(), Some("turn_43"));
        assert!(matches!(main_fail.turn_completed, Some(Err(_))));
    }

    #[test]
    fn parse_codex_mcp_tool_call_qualifies_server_and_extracts_is_error_content() {
        let mut state = CodexStreamState::default();
        let started = parse_codex_notification(
            "t_mcp",
            "item/started",
            &json!({
                "item": {
                    "id": "mcp_1",
                    "type": "mcpToolCall",
                    "server": "blirp",
                    "tool": "spawn_agent",
                    "arguments": { "description": "Bad call" }
                }
            }),
            &mut state,
        );
        assert!(matches!(
            started.events.as_slice(),
            [HarnessEvent::ToolCallStarted { name, category: ToolCategory::Mcp, .. }]
                if name == "mcp__blirp__spawn_agent"
        ));

        let completed = parse_codex_notification(
            "t_mcp",
            "item/completed",
            &json!({
                "item": {
                    "id": "mcp_1",
                    "type": "mcpToolCall",
                    "server": "blirp",
                    "tool": "spawn_agent",
                    "status": "completed",
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": "bad args" }]
                    }
                }
            }),
            &mut state,
        );
        assert!(completed.events.iter().any(|e| matches!(
            e,
            HarnessEvent::ToolOutputDelta {
                stream: OutputStream::Stderr,
                chunk,
                ..
            } if chunk == "bad args"
        )));
        assert!(completed.events.iter().any(|e| matches!(
            e,
            HarnessEvent::ToolCallFinished { ok: false, summary, .. }
                if summary.contains("bad args")
        )));
    }

    #[test]
    fn parse_codex_mcp_tool_call_emits_stdout_delta_on_success() {
        let mut state = CodexStreamState::default();
        let _ = parse_codex_notification(
            "t_mcp_ok",
            "item/started",
            &json!({
                "item": {
                    "id": "mcp_ok_1",
                    "type": "mcpToolCall",
                    "server": "blirp",
                    "tool": "code_exec",
                    "arguments": { "code": "1 + 1" }
                }
            }),
            &mut state,
        );

        let completed = parse_codex_notification(
            "t_mcp_ok",
            "item/completed",
            &json!({
                "item": {
                    "id": "mcp_ok_1",
                    "type": "mcpToolCall",
                    "server": "blirp",
                    "tool": "code_exec",
                    "status": "completed",
                    "result": {
                        "isError": false,
                        "content": [{ "type": "text", "text": "2" }]
                    }
                }
            }),
            &mut state,
        );
        assert!(completed.events.iter().any(|e| matches!(
            e,
            HarnessEvent::ToolOutputDelta {
                stream: OutputStream::Stdout,
                chunk,
                ..
            } if chunk == "2"
        )));
        assert!(completed.events.iter().any(|e| matches!(
            e,
            HarnessEvent::ToolCallFinished { ok: true, summary, .. }
                if summary.contains('2')
        )));
    }

    #[test]
    fn codex_formats_system_notice_and_requeues_inflight_steers() {
        let make = |text: &str, kind: super::super::SteerKind| RuntimeSteerMessage {
            text: text.into(),
            attachments: Vec::new(),
            kind,
            already_emitted: true,
            already_persisted: true,
        };

        let notice = make("Subagent audit done", super::super::SteerKind::SystemNotice);
        let formatted_notice = format_codex_steer_text(&notice, Some("Main goal"), &[], true);
        assert!(formatted_notice.contains("<task-notification>"));
        assert!(formatted_notice.contains("Subagent audit done"));
        assert!(formatted_notice.contains("Main goal"));

        let user = make("Also check docs", super::super::SteerKind::User);
        let formatted_user = format_codex_steer_text(&user, None, &[], false);
        assert!(formatted_user.contains("New message from user:"));
        assert!(formatted_user.contains("Also check docs"));

        let queue = RuntimeSteerQueue::new();
        queue.push(make("later", super::super::SteerKind::User));
        let mut pending_steer = Some((1, make("inflight", super::super::SteerKind::SystemNotice)));
        let mut fallback_steer = None;
        let mut pending_fallback_start = None;
        requeue_codex_inflight_steer(
            Some(&queue),
            &mut pending_steer,
            &mut fallback_steer,
            &mut pending_fallback_start,
        );
        assert!(pending_steer.is_none());
        assert_eq!(queue.try_pop().unwrap().text, "inflight");
        assert_eq!(queue.try_pop().unwrap().text, "later");

        let mut pending_fallback_start = Some((2, make("fallback", super::super::SteerKind::User)));
        requeue_codex_inflight_steer(
            Some(&queue),
            &mut pending_steer,
            &mut fallback_steer,
            &mut pending_fallback_start,
        );
        assert!(pending_fallback_start.is_none());
        assert_eq!(queue.try_pop().unwrap().text, "fallback");
    }

    #[test]
    fn codex_child_thread_emits_real_tool_events_usage_and_finish_totals() {
        let mut state = CodexStreamState {
            main_thread_id: Some("main-thread".into()),
            ..CodexStreamState::default()
        };

        // 1. Parent launches collabAgentToolCall -> Start with started_at.
        let _ = parse_codex_notification(
            "turn_main",
            "item/started",
            &json!({
                "threadId": "main-thread",
                "item": {
                    "id": "call_collab_42",
                    "type": "collabAgentToolCall",
                    "role": "Reviewer",
                    "agentType": "reviewer",
                    "prompt": "Check codex adapter",
                    "receiverThreadIds": ["child-thread-42"]
                }
            }),
            &mut state,
        );
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Start {
                call_id,
                description,
                agent_type,
                started_at: Some(ts),
                ..
            } if call_id == "call_collab_42"
                && description == "Reviewer"
                && agent_type == "reviewer"
                && *ts > 0
        )));
        state.pending_subagent_actions.clear();

        // 2. Child thread starts + finishes a shell tool call.
        let _ = parse_codex_notification(
            "turn_main",
            "item/started",
            &json!({
                "threadId": "child-thread-42",
                "item": {
                    "id": "child_cmd_1",
                    "type": "commandExecution",
                    "command": ["cargo", "check"]
                }
            }),
            &mut state,
        );
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::ToolCallStarted {
                    turn_id,
                    call_id: inner_id,
                    name,
                    category: ToolCategory::Shell,
                    ..
                }
            } if call_id == "call_collab_42"
                && turn_id == "sub-call_collab_42"
                && inner_id == "child_cmd_1"
                && name == "Shell"
        )));
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Progress {
                call_id,
                tool_uses: Some(1),
                ..
            } if call_id == "call_collab_42"
        )));
        state.pending_subagent_actions.clear();

        let _ = parse_codex_notification(
            "turn_main",
            "item/completed",
            &json!({
                "threadId": "child-thread-42",
                "item": {
                    "id": "child_cmd_1",
                    "type": "commandExecution",
                    "status": "completed",
                    "exitCode": 0,
                    "durationMs": 420,
                    "aggregatedOutput": "Finished dev profile"
                }
            }),
            &mut state,
        );
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::ToolOutputDelta {
                    call_id: inner_id,
                    chunk,
                    ..
                }
            } if call_id == "call_collab_42"
                && inner_id == "child_cmd_1"
                && chunk == "Finished dev profile"
        )));
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::ToolCallFinished {
                    call_id: inner_id,
                    ok: true,
                    duration_ms: 420,
                    ..
                }
            } if call_id == "call_collab_42" && inner_id == "child_cmd_1"
        )));
        state.pending_subagent_actions.clear();

        // 3. Child thread reasoning item emits ThinkingDelta + ThinkingDone.
        let _ = parse_codex_notification(
            "turn_main",
            "item/completed",
            &json!({
                "threadId": "child-thread-42",
                "item": {
                    "id": "child_reason_1",
                    "type": "reasoning",
                    "summary": ["Analyzing diff"]
                }
            }),
            &mut state,
        );
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::ThinkingDelta { text, .. }
            } if call_id == "call_collab_42" && text == "Analyzing diff"
        )));
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::ThinkingDone { .. }
            } if call_id == "call_collab_42"
        )));
        state.pending_subagent_actions.clear();

        // 4. Child thread token usage emits UsageUpdated + Progress.
        let _ = parse_codex_notification(
            "turn_main",
            "thread/tokenUsage/updated",
            &json!({
                "threadId": "child-thread-42",
                "tokenUsage": {
                    "total": {
                        "inputTokens": 1200,
                        "outputTokens": 300,
                        "cachedInputTokens": 500
                    },
                    "modelContextWindow": 200_000
                }
            }),
            &mut state,
        );
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::UsageUpdated {
                    tokens_in: 700,
                    tokens_out: 300,
                    cache_read: 500,
                    ..
                }
            } if call_id == "call_collab_42"
        )));
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Progress {
                call_id,
                tokens_used: Some(1500),
                tool_uses: Some(1),
            } if call_id == "call_collab_42"
        )));
        state.pending_subagent_actions.clear();

        // 5. Parent collabAgentToolCall finishes with accumulated tokens_used & tool_uses.
        let _ = parse_codex_notification(
            "turn_main",
            "item/completed",
            &json!({
                "threadId": "main-thread",
                "item": {
                    "id": "call_collab_42",
                    "type": "collabAgentToolCall",
                    "status": "completed",
                    "output": "All clear"
                }
            }),
            &mut state,
        );
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Finish {
                call_id,
                status: SessionStatus::Completed,
                summary: Some(sum),
                tokens_used: Some(1500),
                tool_uses: Some(1),
            } if call_id == "call_collab_42" && sum == "All clear"
        )));
    }

    #[test]
    fn codex_non_spawn_collab_call_does_not_overwrite_child_thread_mapping() {
        let mut state = CodexStreamState {
            main_thread_id: Some("main-thread".into()),
            ..CodexStreamState::default()
        };

        // 1. spawn_agent maps "child_thread" -> "spawn_1".
        let _ = parse_codex_notification(
            "turn_main",
            "item/started",
            &json!({
                "threadId": "main-thread",
                "item": {
                    "id": "spawn_1",
                    "type": "collabAgentToolCall",
                    "tool": "spawn_agent",
                    "receiverThreadIds": ["child_thread"]
                }
            }),
            &mut state,
        );
        assert_eq!(
            state
                .collab_call_by_thread
                .get("child_thread")
                .map(String::as_str),
            Some("spawn_1")
        );
        state.pending_subagent_actions.clear();

        // 2. Subsequent wait control call (started + completed) must NOT overwrite "child_thread".
        let wait_started = parse_codex_notification(
            "turn_main",
            "item/started",
            &json!({
                "threadId": "main-thread",
                "item": {
                    "id": "wait_1",
                    "type": "collabAgentToolCall",
                    "tool": "wait",
                    "receiverThreadIds": ["child_thread"],
                    "agentsStates": {
                        "child_thread": { "status": "running" }
                    }
                }
            }),
            &mut state,
        );
        assert_eq!(
            state
                .collab_call_by_thread
                .get("child_thread")
                .map(String::as_str),
            Some("spawn_1")
        );
        assert!(wait_started.events.iter().any(|e| matches!(
            e,
            HarnessEvent::SubagentEvent {
                call_id,
                kind,
                text,
                ..
            } if call_id == "spawn_1" && kind == "progress" && text == "running"
        )));

        let wait_completed = parse_codex_notification(
            "turn_main",
            "item/completed",
            &json!({
                "threadId": "main-thread",
                "item": {
                    "id": "wait_1",
                    "type": "collabAgentToolCall",
                    "tool": "wait",
                    "status": "completed",
                    "receiverThreadIds": ["child_thread"],
                    "agentsStates": {
                        "child_thread": { "status": "still working" }
                    }
                }
            }),
            &mut state,
        );
        assert_eq!(
            state
                .collab_call_by_thread
                .get("child_thread")
                .map(String::as_str),
            Some("spawn_1")
        );
        assert!(wait_completed.events.iter().any(|e| matches!(
            e,
            HarnessEvent::SubagentEvent {
                call_id,
                kind,
                text,
                ..
            } if call_id == "spawn_1" && kind == "progress" && text == "still working"
        )));
        state.pending_subagent_actions.clear();

        // 3. Subsequent child-thread notification still routes ExternalSubagentAction::Event to "spawn_1".
        let _ = parse_codex_notification(
            "turn_main",
            "item/agentMessage/delta",
            &json!({
                "threadId": "child_thread",
                "delta": "checking files"
            }),
            &mut state,
        );
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::TextDelta { turn_id, text }
            } if call_id == "spawn_1"
                && turn_id == "sub-spawn_1"
                && text == "checking files"
        )));
    }
}
