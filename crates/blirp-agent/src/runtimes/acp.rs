//! Universal Agent Client Protocol (ACP) JSON-RPC 2.0 stdio runtime adapter.
//!
//! Drives any ACP-compliant coding agent (`opencode acp`, `copilot --acp`,
//! `gemini --acp`, or user-configured custom ACP binaries) over piped stdio
//! with zero PTY allocation.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use blirp_core::config::{Config, McpServerConfig, McpTransport};
use blirp_core::model::{
    ApprovalDecision, BackgroundShellOrigin, BackgroundShellStatus, BoardItem, BoardStatus,
    CustomCommandItem, EffortLevel, HarnessEvent, OutputStream, PendingApproval, SessionStatus,
    StopReason, ToolCategory,
};
use serde_json::{Value as JsonValue, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use super::{
    ApprovalResponder, ExternalShellAction, ExternalShellCallback, ExternalSubagentAction,
    ExternalSubagentCallback, ExternalSubagentTranscriptSource, RuntimeChild, RuntimeError,
    RuntimeSteerMessage, RuntimeSteerQueue, RuntimeTurnRequest, RuntimeTurnResult, classify_risk,
    classify_tool_category, compact_tool_summary, format_prompt_with_attachments,
    load_runtime_image_attachment, normalize_tool_call, spawn_runtime_stdio, spawn_stderr_drain,
    truncate_summary, write_json_line,
};

/// Mutable per-turn parser state for ACP `session/update` notifications.
#[derive(Default)]
pub struct AcpStreamState {
    pub final_text: String,
    pub started_tools: HashSet<String>,
    pub tool_starts: HashMap<String, Instant>,
    pub tool_start_ms: HashMap<String, i64>,
    pub tool_categories: HashMap<String, ToolCategory>,
    pub tool_commands: HashMap<String, (String, Option<String>)>,
    pub update_steps_tools: HashSet<String>,
    pub board_emitted_tools: HashSet<String>,
    pub last_tool_output: HashMap<String, String>,
    pub finished_tools: HashSet<String>,
    pub thinking_started: Option<Instant>,
    pub last_context_used: i64,
    pub last_context_limit: i64,
    pub subagent_calls: HashSet<String>,
    pub active_subagents: HashSet<String>,
    pub attached_subagents: Arc<AtomicUsize>,
    pub parent_transcript_path: Option<PathBuf>,
    pub parent_transcript_offset: u64,
    pub invoke_subagent_calls: HashSet<String>,
    pub subagent_prompts: HashMap<String, String>,
    pub has_blirp_mcp: bool,
    pub blirp_mcp_calls: HashSet<String>,
    pub active_blirp_mcp_calls: HashSet<String>,
    pub child_sid_to_call_id: HashMap<String, String>,
    pub active_bg_tasks: HashMap<String, String>,
    pub pending_subagent_actions: Vec<ExternalSubagentAction>,
    pub pending_shell_actions: Vec<ExternalShellAction>,
    pub external_subagent: Option<ExternalSubagentCallback>,
    pub external_shell: Option<ExternalShellCallback>,
    pub discovered_commands: Vec<CustomCommandItem>,
}

impl std::fmt::Debug for AcpStreamState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpStreamState")
            .field("started_tools", &self.started_tools.len())
            .field("finished_tools", &self.finished_tools.len())
            .field("active_subagents", &self.active_subagents.len())
            .field(
                "attached_subagents",
                &self.attached_subagents.load(Ordering::Relaxed),
            )
            .field("last_context_used", &self.last_context_used)
            .field("last_context_limit", &self.last_context_limit)
            .finish()
    }
}

/// One selectable option advertised in an ACP `session/request_permission` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpPermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

/// Build the ACP `initialize` JSON-RPC request frame.
pub fn build_acp_initialize_request(id: u64) -> JsonValue {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": {
                    "readTextFile": false,
                    "writeTextFile": false,
                },
                "terminal": false,
            },
            "clientInfo": {
                "name": "blirp",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    })
}

/// Build an ACP `session/new` or `session/load` JSON-RPC request frame.
pub fn build_acp_session_request(
    id: u64,
    cwd: &str,
    external_session_id: Option<&str>,
    mcp_servers: &[McpServerConfig],
) -> JsonValue {
    let acp_mcp: Vec<JsonValue> = mcp_servers
        .iter()
        .filter_map(|srv| match srv.transport {
            McpTransport::Stdio => {
                let cmd = srv
                    .command
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty())?;
                let env: Vec<JsonValue> = srv
                    .env
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect();
                Some(json!({
                    "name": srv.name,
                    "command": cmd,
                    "args": srv.args,
                    "env": env,
                }))
            }
            McpTransport::StreamableHttp => {
                let url = srv
                    .url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())?;
                Some(json!({
                    "type": "http",
                    "name": srv.name,
                    "url": url,
                    "headers": [],
                }))
            }
        })
        .collect();

    if let Some(sid) = external_session_id.filter(|s| !s.trim().is_empty()) {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/load",
            "params": {
                "sessionId": sid,
                "cwd": cwd,
                "mcpServers": acp_mcp,
            }
        })
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/new",
            "params": {
                "cwd": cwd,
                "mcpServers": acp_mcp,
            }
        })
    }
}

/// Select the system directive to attach to an ACP `session/prompt` request.
///
/// Fresh sessions (`!loaded_existing`) receive the full `system_prompt` on the
/// first prompt of the turn; resumed sessions (`loaded_existing`) receive any
/// incremental `code_mode_delta_prompt` on the first prompt of the turn.
/// Follow-up steer prompts within the same turn receive `None`.
fn select_acp_prompt_system_directive<'a>(
    loaded_existing: bool,
    is_first_prompt_in_turn: bool,
    system_prompt: Option<&'a str>,
    code_mode_delta_prompt: Option<&'a str>,
) -> Option<&'a str> {
    if is_first_prompt_in_turn {
        if !loaded_existing {
            system_prompt
        } else {
            code_mode_delta_prompt
        }
    } else {
        None
    }
}

/// Build an ACP `session/prompt` JSON-RPC request frame.
#[allow(clippy::too_many_arguments)]
pub fn build_acp_prompt_request(
    id: u64,
    session_id: &str,
    prompt: &str,
    system_prompt: Option<&str>,
    cwd: &Path,
    blirp_home: &Path,
    blirp_session_id: &str,
    attachments: &[String],
) -> JsonValue {
    let user_text = format_prompt_with_attachments(prompt, attachments);
    let mut blocks = match system_prompt.filter(|s| !s.trim().is_empty()) {
        Some(sys) if prompt.trim_start().starts_with('/') => vec![
            json!({
                "type": "text",
                "text": user_text,
            }),
            json!({
                "type": "text",
                "text": sys,
            }),
        ],
        Some(sys) => vec![json!({
            "type": "text",
            "text": format!("{sys}\n\n{user_text}"),
        })],
        None => vec![json!({
            "type": "text",
            "text": user_text,
        })],
    };
    for att in attachments {
        if let Some((_path, mime, b64)) =
            load_runtime_image_attachment(cwd, blirp_home, blirp_session_id, att)
        {
            blocks.push(json!({
                "type": "image",
                "data": b64,
                "mimeType": mime,
            }));
        }
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": blocks,
        }
    })
}

fn flush_acp_thinking(turn_id: &str, state: &mut AcpStreamState, events: &mut Vec<HarnessEvent>) {
    if let Some(started) = state.thinking_started.take() {
        events.push(HarnessEvent::ThinkingDone {
            turn_id: turn_id.to_string(),
            duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(0),
        });
    }
}

fn is_acp_blirp_mcp_spawn(name: &str, input_preview: &JsonValue, has_blirp_mcp: bool) -> bool {
    if super::is_blirp_mcp_spawn_tool(name) {
        return true;
    }
    if !has_blirp_mcp {
        return false;
    }
    let lower = name.trim().to_ascii_lowercase();
    let stripped = lower.strip_prefix("run ").unwrap_or(&lower).trim();
    if stripped == "spawn_agent" || stripped == "mcp tool spawn_agent" {
        return true;
    }
    input_preview
        .get("ServerName")
        .and_then(JsonValue::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("blirp") || s.eq_ignore_ascii_case("blirp_harness"))
        && input_preview
            .get("ToolName")
            .and_then(JsonValue::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("spawn_agent"))
}

fn antigravity_parent_transcript_path(session_id: &str) -> Option<PathBuf> {
    let sid = session_id.trim();
    if sid.is_empty()
        || sid == "."
        || sid.contains('/')
        || sid.contains('\\')
        || sid.contains("..")
        || sid.contains('\0')
        || sid.contains(':')
    {
        return None;
    }
    let mut comps = Path::new(sid).components();
    if !matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return None;
    }
    let home = blirp_core::paths::user_home()?;
    Some(
        home.join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(sid)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl"),
    )
}

fn is_invoke_subagent_name(raw_name: &str) -> bool {
    let trimmed = raw_name.trim();
    let stripped = trimmed
        .strip_prefix("Run ")
        .or_else(|| trimmed.strip_prefix("run "))
        .unwrap_or(trimmed)
        .trim();
    stripped.eq_ignore_ascii_case("invoke_subagent")
}

fn update_is_invoke_subagent(update: &JsonValue, raw_name: &str) -> bool {
    is_invoke_subagent_name(raw_name)
        || update
            .get("name")
            .and_then(JsonValue::as_str)
            .is_some_and(is_invoke_subagent_name)
}

fn is_acp_subagent_tool(kind: Option<&str>, name: &str, input_preview: &JsonValue) -> bool {
    if super::is_blirp_mcp_spawn_tool(name) {
        return false;
    }
    let norm_kind = kind.map(|k| k.trim().to_ascii_lowercase());
    if matches!(
        norm_kind.as_deref(),
        Some("read" | "search" | "edit" | "delete" | "move" | "fetch")
    ) {
        return false;
    }
    let has_explicit_subagent_input = (input_preview.get("Role").is_some()
        && input_preview.get("TypeName").is_some())
        || input_preview.get("subagent_type").is_some();
    if norm_kind.as_deref() == Some("execute") {
        return has_explicit_subagent_input;
    }
    classify_tool_category(name) == ToolCategory::Agent || has_explicit_subagent_input
}

/// Parse an ACP `session/update` notification payload into normalized `HarnessEvent`s.
pub fn parse_acp_session_update(
    turn_id: &str,
    params: &JsonValue,
    state: &mut AcpStreamState,
) -> Vec<HarnessEvent> {
    let mut events = Vec::new();
    let update = params.get("update").unwrap_or(params);
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))
        .and_then(JsonValue::as_str)
        .unwrap_or_default();

    match kind {
        "agent_message_chunk" => {
            if let Some(text) = extract_acp_chunk_text(update)
                && !text.is_empty()
            {
                flush_acp_thinking(turn_id, state, &mut events);
                state.final_text.push_str(&text);
                events.push(HarnessEvent::TextDelta {
                    turn_id: turn_id.to_string(),
                    text,
                });
            }
        }
        "agent_thought_chunk" => {
            if let Some(text) = extract_acp_chunk_text(update)
                && !text.is_empty()
            {
                state.thinking_started.get_or_insert_with(Instant::now);
                events.push(HarnessEvent::ThinkingDelta {
                    turn_id: turn_id.to_string(),
                    text,
                });
            }
        }
        "tool_call" => {
            flush_acp_thinking(turn_id, state, &mut events);
            let call_id = update
                .get("toolCallId")
                .or_else(|| update.get("id"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
                .unwrap_or_else(blirp_core::new_id);
            let raw_name = update
                .get("title")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("kind"))
                .and_then(JsonValue::as_str)
                .unwrap_or("tool");
            if update_is_invoke_subagent(update, raw_name) {
                state.invoke_subagent_calls.insert(call_id.clone());
            }
            let raw_input = update
                .get("rawInput")
                .or_else(|| update.get("input"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let kind_opt = update.get("kind").and_then(JsonValue::as_str);
            let (mut name, mut category, input_preview) =
                normalize_tool_call(raw_name, kind_opt, raw_input);
            let is_blirp_spawn =
                is_acp_blirp_mcp_spawn(raw_name, &input_preview, state.has_blirp_mcp);
            if is_blirp_spawn {
                state.blirp_mcp_calls.insert(call_id.clone());
                if !state.finished_tools.contains(&call_id) {
                    state.active_blirp_mcp_calls.insert(call_id.clone());
                }
            }
            if is_blirp_spawn && category == ToolCategory::Agent {
                category = ToolCategory::Mcp;
                name = raw_name.trim().to_string();
            }
            if !state.blirp_mcp_calls.contains(&call_id)
                && is_acp_subagent_tool(kind_opt, raw_name, &input_preview)
            {
                category = ToolCategory::Agent;
                name = "Agent".to_string();
            }
            if category == ToolCategory::Agent && !state.blirp_mcp_calls.contains(&call_id) {
                state.subagent_calls.insert(call_id.clone());
            }

            if state.started_tools.insert(call_id.clone()) {
                state.tool_starts.insert(call_id.clone(), Instant::now());
                state
                    .tool_start_ms
                    .insert(call_id.clone(), blirp_core::now_ms());
                state.tool_categories.insert(call_id.clone(), category);
                let is_steps = is_acp_update_steps_tool(&name);
                if is_steps {
                    state.update_steps_tools.insert(call_id.clone());
                }
                if category == ToolCategory::Shell {
                    let cmd = input_preview
                        .get("command")
                        .and_then(JsonValue::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let desc = input_preview
                        .get("toolSummary")
                        .or_else(|| input_preview.get("description"))
                        .and_then(JsonValue::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    if !cmd.is_empty() {
                        state.tool_commands.insert(call_id.clone(), (cmd, desc));
                    }
                }
                if category == ToolCategory::Agent
                    && !state.blirp_mcp_calls.contains(&call_id)
                    && !super::is_blirp_mcp_spawn_tool(&name)
                    && state.active_subagents.insert(call_id.clone())
                {
                    queue_acp_subagent_start(&call_id, &input_preview, state);
                }
                let steps_args = is_steps.then(|| (name.clone(), input_preview.clone()));
                events.push(HarnessEvent::ToolCallStarted {
                    turn_id: turn_id.to_string(),
                    call_id: call_id.clone(),
                    name,
                    category,
                    input_preview,
                });
                if let Some((steps_name, steps_input)) = steps_args
                    && maybe_emit_acp_update_steps_board(&steps_name, &steps_input, &mut events)
                {
                    state.board_emitted_tools.insert(call_id.clone());
                }
            }

            emit_acp_tool_diffs(turn_id, &call_id, update, &mut events);

            let raw_output = extract_acp_tool_output(update);
            if let Some(ref output) = raw_output
                && let Some(delta) = compute_output_delta(&call_id, output, state)
            {
                events.push(HarnessEvent::ToolOutputDelta {
                    turn_id: turn_id.to_string(),
                    call_id: call_id.clone(),
                    stream: OutputStream::Stdout,
                    chunk: delta,
                });
            }

            if let Some(status) = update.get("status").and_then(JsonValue::as_str)
                && is_terminal_tool_status(status)
                && state.finished_tools.insert(call_id.clone())
            {
                let duration_ms = state
                    .tool_starts
                    .remove(&call_id)
                    .map(|t| i64::try_from(t.elapsed().as_millis()).unwrap_or(0))
                    .unwrap_or(0);
                let ok = status == "completed";
                let cat = state
                    .tool_categories
                    .get(&call_id)
                    .copied()
                    .unwrap_or(category);
                let summary = compact_tool_summary(cat, ok, raw_output.as_deref(), status);
                maybe_track_acp_background_shell(
                    &call_id,
                    cat,
                    ok,
                    raw_output.as_deref(),
                    update,
                    state,
                );
                if state.active_subagents.remove(&call_id) {
                    queue_acp_subagent_finish(&call_id, status, raw_output.as_deref(), state);
                }
                state.tool_start_ms.remove(&call_id);
                state.update_steps_tools.remove(&call_id);
                state.board_emitted_tools.remove(&call_id);
                state.active_blirp_mcp_calls.remove(&call_id);
                events.push(HarnessEvent::ToolCallFinished {
                    turn_id: turn_id.to_string(),
                    call_id,
                    ok,
                    duration_ms,
                    summary,
                });
            }
        }
        "tool_call_update" => {
            flush_acp_thinking(turn_id, state, &mut events);
            let call_id = update
                .get("toolCallId")
                .or_else(|| update.get("id"))
                .and_then(JsonValue::as_str)
                .unwrap_or("acp-tool")
                .to_string();

            let update_raw_name = update
                .get("title")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("kind"))
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            if update_is_invoke_subagent(update, update_raw_name) {
                state.invoke_subagent_calls.insert(call_id.clone());
            }
            if state.invoke_subagent_calls.contains(&call_id)
                && state
                    .subagent_prompts
                    .get(&call_id)
                    .is_none_or(String::is_empty)
                && let Some(p) = update
                    .get("rawInput")
                    .or_else(|| update.get("input"))
                    .and_then(|i| i.get("prompt").or_else(|| i.get("Prompt")))
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                state
                    .subagent_prompts
                    .insert(call_id.clone(), p.to_string());
            }

            // If an update arrives before `tool_call`, synthesize ToolCallStarted.
            if state.started_tools.insert(call_id.clone()) {
                let raw_name = update
                    .get("title")
                    .or_else(|| update.get("name"))
                    .or_else(|| update.get("kind"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or("tool");
                let raw_input = update
                    .get("rawInput")
                    .or_else(|| update.get("input"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let kind_opt = update.get("kind").and_then(JsonValue::as_str);
                let (mut name, mut category, input_preview) =
                    normalize_tool_call(raw_name, kind_opt, raw_input);
                let is_blirp_spawn =
                    is_acp_blirp_mcp_spawn(raw_name, &input_preview, state.has_blirp_mcp);
                if is_blirp_spawn {
                    state.blirp_mcp_calls.insert(call_id.clone());
                    if !state.finished_tools.contains(&call_id) {
                        state.active_blirp_mcp_calls.insert(call_id.clone());
                    }
                }
                if is_blirp_spawn && category == ToolCategory::Agent {
                    category = ToolCategory::Mcp;
                    name = raw_name.trim().to_string();
                }
                if !state.blirp_mcp_calls.contains(&call_id)
                    && is_acp_subagent_tool(kind_opt, raw_name, &input_preview)
                {
                    category = ToolCategory::Agent;
                    name = "Agent".to_string();
                }
                if category == ToolCategory::Agent && !state.blirp_mcp_calls.contains(&call_id) {
                    state.subagent_calls.insert(call_id.clone());
                }
                state.tool_starts.insert(call_id.clone(), Instant::now());
                state
                    .tool_start_ms
                    .insert(call_id.clone(), blirp_core::now_ms());
                state.tool_categories.insert(call_id.clone(), category);
                let is_steps = is_acp_update_steps_tool(&name);
                if is_steps {
                    state.update_steps_tools.insert(call_id.clone());
                }
                if category == ToolCategory::Shell {
                    let cmd = input_preview
                        .get("command")
                        .and_then(JsonValue::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let desc = input_preview
                        .get("toolSummary")
                        .or_else(|| input_preview.get("description"))
                        .and_then(JsonValue::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    if !cmd.is_empty() {
                        state.tool_commands.insert(call_id.clone(), (cmd, desc));
                    }
                }
                if category == ToolCategory::Agent
                    && !state.blirp_mcp_calls.contains(&call_id)
                    && !super::is_blirp_mcp_spawn_tool(&name)
                    && state.active_subagents.insert(call_id.clone())
                {
                    queue_acp_subagent_start(&call_id, &input_preview, state);
                }
                let steps_args = is_steps.then(|| (name.clone(), input_preview.clone()));
                events.push(HarnessEvent::ToolCallStarted {
                    turn_id: turn_id.to_string(),
                    call_id: call_id.clone(),
                    name,
                    category,
                    input_preview,
                });
                if let Some((steps_name, steps_input)) = steps_args
                    && maybe_emit_acp_update_steps_board(&steps_name, &steps_input, &mut events)
                {
                    state.board_emitted_tools.insert(call_id.clone());
                }
            } else if !state.subagent_calls.contains(&call_id)
                && !state.blirp_mcp_calls.contains(&call_id)
            {
                let kind_opt = update.get("kind").and_then(JsonValue::as_str);
                let name_hint = update
                    .get("title")
                    .or_else(|| update.get("name"))
                    .or_else(|| update.get("kind"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let input_hint = update
                    .get("rawInput")
                    .or_else(|| update.get("input"))
                    .unwrap_or(&JsonValue::Null);
                if is_acp_blirp_mcp_spawn(name_hint, input_hint, state.has_blirp_mcp) {
                    state.blirp_mcp_calls.insert(call_id.clone());
                    if !state.finished_tools.contains(&call_id) {
                        state.active_blirp_mcp_calls.insert(call_id.clone());
                    }
                } else if is_acp_subagent_tool(kind_opt, name_hint, input_hint) {
                    state.subagent_calls.insert(call_id.clone());
                    state
                        .tool_categories
                        .insert(call_id.clone(), ToolCategory::Agent);
                    if state.active_subagents.insert(call_id.clone()) {
                        queue_acp_subagent_start(&call_id, input_hint, state);
                    }
                }
            }

            if !state.board_emitted_tools.contains(&call_id) {
                let name_hint = update
                    .get("title")
                    .or_else(|| update.get("name"))
                    .or_else(|| update.get("kind"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let is_steps = is_acp_update_steps_tool(name_hint)
                    || state.update_steps_tools.contains(&call_id);
                if is_steps
                    && let Some(input_hint) = update.get("rawInput").or_else(|| update.get("input"))
                {
                    let eff_name = if is_acp_update_steps_tool(name_hint) {
                        name_hint
                    } else {
                        "update_steps"
                    };
                    if maybe_emit_acp_update_steps_board(eff_name, input_hint, &mut events) {
                        state.board_emitted_tools.insert(call_id.clone());
                    }
                }
            }

            emit_acp_tool_diffs(turn_id, &call_id, update, &mut events);

            let output = extract_acp_tool_output(update);
            let status = update
                .get("status")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();

            if let Some(ref text) = output
                && let Some(delta) = compute_output_delta(&call_id, text, state)
            {
                events.push(HarnessEvent::ToolOutputDelta {
                    turn_id: turn_id.to_string(),
                    call_id: call_id.clone(),
                    stream: if status == "failed" {
                        OutputStream::Stderr
                    } else {
                        OutputStream::Stdout
                    },
                    chunk: delta.clone(),
                });
                let is_transcript_launch = is_terminal_tool_status(status)
                    && status == "completed"
                    && extract_acp_subagent_transcript_path(text).is_some();
                if state.subagent_calls.contains(&call_id) && !is_transcript_launch {
                    events.push(HarnessEvent::SubagentEvent {
                        call_id: call_id.clone(),
                        kind: "progress".into(),
                        text: delta.clone(),
                        tool_name: None,
                        ok: if is_terminal_tool_status(status) {
                            Some(status == "completed")
                        } else {
                            None
                        },
                    });
                    state
                        .pending_subagent_actions
                        .push(ExternalSubagentAction::Event {
                            call_id: call_id.clone(),
                            event: HarnessEvent::TextDelta {
                                turn_id: turn_id.to_string(),
                                text: delta,
                            },
                        });
                }
            }

            if is_terminal_tool_status(status) && state.finished_tools.insert(call_id.clone()) {
                let duration_ms = state
                    .tool_starts
                    .remove(&call_id)
                    .map(|t| i64::try_from(t.elapsed().as_millis()).unwrap_or(0))
                    .unwrap_or(0);
                let ok = status == "completed";
                let cat = state
                    .tool_categories
                    .get(&call_id)
                    .copied()
                    .unwrap_or(ToolCategory::Other);
                let summary = compact_tool_summary(cat, ok, output.as_deref(), status);
                maybe_track_acp_background_shell(
                    &call_id,
                    cat,
                    ok,
                    output.as_deref(),
                    update,
                    state,
                );
                if state.active_subagents.remove(&call_id) {
                    queue_acp_subagent_finish(&call_id, status, output.as_deref(), state);
                }
                state.tool_start_ms.remove(&call_id);
                state.update_steps_tools.remove(&call_id);
                state.board_emitted_tools.remove(&call_id);
                state.active_blirp_mcp_calls.remove(&call_id);
                events.push(HarnessEvent::ToolCallFinished {
                    turn_id: turn_id.to_string(),
                    call_id,
                    ok,
                    duration_ms,
                    summary,
                });
            }
        }
        "plan" => {
            flush_acp_thinking(turn_id, state, &mut events);
            if let Some(entries) = update.get("entries").and_then(JsonValue::as_array) {
                let items: Vec<BoardItem> = entries
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, entry)| {
                        let title = entry
                            .get("content")
                            .or_else(|| entry.get("title"))
                            .and_then(JsonValue::as_str)?
                            .to_string();
                        let id = entry
                            .get("id")
                            .and_then(JsonValue::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("plan-{}", idx + 1));
                        let status = match entry
                            .get("status")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("pending")
                        {
                            "in_progress" | "running" => BoardStatus::InProgress,
                            "completed" | "done" => BoardStatus::Done,
                            "blocked" | "failed" | "cancelled" => BoardStatus::Blocked,
                            _ => BoardStatus::Pending,
                        };
                        Some(BoardItem { id, title, status })
                    })
                    .collect();
                events.push(HarnessEvent::BoardUpdated { items });
            }
        }
        "usage_update" => {
            let tokens_in = update
                .get("inputTokens")
                .and_then(JsonValue::as_i64)
                .unwrap_or(0);
            let base_out = update
                .get("outputTokens")
                .and_then(JsonValue::as_i64)
                .unwrap_or(0);
            let thought_tokens = update
                .get("thoughtTokens")
                .and_then(JsonValue::as_i64)
                .unwrap_or(0);
            let tokens_out = base_out + thought_tokens;
            let cache_read = update
                .get("cachedReadTokens")
                .or_else(|| update.get("cacheReadTokens"))
                .and_then(JsonValue::as_i64)
                .unwrap_or(0);
            let cache_write = update
                .get("cachedWriteTokens")
                .or_else(|| update.get("cacheWriteTokens"))
                .and_then(JsonValue::as_i64)
                .unwrap_or(0);
            let context_used = update.get("used").and_then(JsonValue::as_i64).unwrap_or(0);
            let context_limit = update
                .get("size")
                .or_else(|| update.get("contextLimit"))
                .and_then(JsonValue::as_i64)
                .unwrap_or(0);
            if context_used > 0 {
                state.last_context_used = context_used;
            }
            if context_limit > 0 {
                state.last_context_limit = context_limit;
            }
            let effective_limit = if context_limit > 0 {
                context_limit
            } else {
                state.last_context_limit
            };
            let cost_usd = update
                .get("cost")
                .and_then(|c| c.get("amount"))
                .and_then(JsonValue::as_f64)
                .unwrap_or(0.0);
            if tokens_in > 0
                || tokens_out > 0
                || cache_read > 0
                || cache_write > 0
                || context_used > 0
                || effective_limit > 0
                || cost_usd > 0.0
            {
                events.push(HarnessEvent::UsageUpdated {
                    turn_id: turn_id.to_string(),
                    tokens_in,
                    tokens_out,
                    cache_read,
                    cache_write,
                    context_used,
                    context_limit: effective_limit,
                    cost_usd,
                });
            }
        }
        "available_commands_update" => {
            if let Some(cmds) = update
                .get("availableCommands")
                .or_else(|| update.get("commands"))
                .and_then(JsonValue::as_array)
            {
                for item in cmds {
                    let Some(raw_name) = item.get("name").and_then(JsonValue::as_str) else {
                        continue;
                    };
                    let clean_name = raw_name.trim().trim_start_matches('/').trim();
                    if clean_name.is_empty() {
                        continue;
                    }
                    let name = format!("/{clean_name}");
                    if state
                        .discovered_commands
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(&name))
                    {
                        continue;
                    }
                    let description = item
                        .get("description")
                        .and_then(JsonValue::as_str)
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_string();
                    let has_hint = item
                        .get("input")
                        .and_then(|inp| inp.get("hint"))
                        .and_then(JsonValue::as_str)
                        .is_some_and(|h| !h.trim().is_empty());
                    let prompt = if has_hint {
                        format!("/{clean_name} $ARGUMENTS")
                    } else {
                        format!("/{clean_name}")
                    };
                    state.discovered_commands.push(CustomCommandItem {
                        name,
                        description,
                        source: "cli:acp".to_string(),
                        prompt,
                    });
                }
            }
        }
        _ => {}
    }

    events
}

/// Parse an ACP `session/prompt` response (`PromptResponse`) for final token usage,
/// cost metadata, and normalized `StopReason`.
pub fn parse_acp_prompt_response(
    turn_id: &str,
    val: &JsonValue,
) -> (Option<HarnessEvent>, StopReason) {
    let stop_reason = match val.get("stopReason").and_then(JsonValue::as_str) {
        Some("cancelled" | "canceled") => StopReason::Cancelled,
        Some("max_tokens" | "maxTokens") => StopReason::MaxTokens,
        _ => StopReason::EndTurn,
    };

    let usage = val.get("usage");
    let tokens_in = usage
        .and_then(|u| u.get("inputTokens"))
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);
    let base_out = usage
        .and_then(|u| u.get("outputTokens"))
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);
    let thought_tokens = usage
        .and_then(|u| u.get("thoughtTokens"))
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);
    let tokens_out = base_out + thought_tokens;
    let cache_read = usage
        .and_then(|u| {
            u.get("cachedReadTokens")
                .or_else(|| u.get("cacheReadTokens"))
        })
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);
    let cache_write = usage
        .and_then(|u| {
            u.get("cachedWriteTokens")
                .or_else(|| u.get("cacheWriteTokens"))
        })
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);
    let cost_usd = val
        .get("_meta")
        .and_then(|m| m.get("cost"))
        .and_then(|c| c.get("amount"))
        .and_then(JsonValue::as_f64)
        .unwrap_or(0.0);

    let usage_event =
        if tokens_in > 0 || tokens_out > 0 || cache_read > 0 || cache_write > 0 || cost_usd > 0.0 {
            Some(HarnessEvent::UsageUpdated {
                turn_id: turn_id.to_string(),
                tokens_in,
                tokens_out,
                cache_read,
                cache_write,
                context_used: 0,
                context_limit: 0,
                cost_usd,
            })
        } else {
            None
        };

    (usage_event, stop_reason)
}

/// Parse an ACP `session/update` belonging to a child/subagent session into a
/// `HarnessEvent::SubagentEvent` keyed by `child_sid`, ignoring `usage_update`
/// so child tokens and text never corrupt parent turn state.
pub fn parse_acp_child_update(child_sid: &str, params: &JsonValue) -> Option<HarnessEvent> {
    let update = params.get("update").unwrap_or(params);
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))
        .and_then(JsonValue::as_str)
        .unwrap_or_default();

    match kind {
        "agent_message_chunk" => {
            let text = extract_acp_chunk_text(update).filter(|t| !t.is_empty())?;
            Some(HarnessEvent::SubagentEvent {
                call_id: child_sid.to_string(),
                kind: "text".into(),
                text,
                tool_name: None,
                ok: None,
            })
        }
        "agent_thought_chunk" => {
            let text = extract_acp_chunk_text(update).filter(|t| !t.is_empty())?;
            Some(HarnessEvent::SubagentEvent {
                call_id: child_sid.to_string(),
                kind: "thinking".into(),
                text,
                tool_name: None,
                ok: None,
            })
        }
        "tool_call" => {
            let tool_name = update
                .get("title")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("kind"))
                .and_then(JsonValue::as_str)
                .unwrap_or("tool")
                .to_string();
            let status = update
                .get("status")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            let text = extract_acp_tool_output(update)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| tool_name.clone());
            let ok = if is_terminal_tool_status(status) {
                Some(status == "completed")
            } else {
                None
            };
            Some(HarnessEvent::SubagentEvent {
                call_id: child_sid.to_string(),
                kind: "tool_start".into(),
                text,
                tool_name: Some(tool_name),
                ok,
            })
        }
        "tool_call_update" => {
            let tool_name = update
                .get("title")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("kind"))
                .and_then(JsonValue::as_str)
                .map(str::to_string);
            let status = update
                .get("status")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            let output = extract_acp_tool_output(update).filter(|s| !s.is_empty());
            let terminal = is_terminal_tool_status(status);
            let text = match output {
                Some(t) => t,
                None if terminal => status.to_string(),
                None => return None,
            };
            let ok = if terminal {
                Some(status == "completed")
            } else {
                None
            };
            Some(HarnessEvent::SubagentEvent {
                call_id: child_sid.to_string(),
                kind: if terminal {
                    "tool_end".into()
                } else {
                    "tool_output".into()
                },
                text,
                tool_name,
                ok,
            })
        }
        _ => None,
    }
}

/// Parse an ACP `session/request_permission` server-to-client request into a
/// `PendingApproval` plus the list of selectable ACP permission options.
pub fn parse_acp_permission_request(
    id: &JsonValue,
    params: &JsonValue,
) -> (PendingApproval, Vec<AcpPermissionOption>) {
    let request_id = format!("acp-{}", json_id_string(id));
    let tool_call = params.get("toolCall").unwrap_or(params);
    let call_id = tool_call
        .get("toolCallId")
        .or_else(|| tool_call.get("id"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| request_id.clone());
    let tool = tool_call
        .get("title")
        .or_else(|| tool_call.get("kind"))
        .and_then(JsonValue::as_str)
        .unwrap_or("tool")
        .to_string();

    let raw_input = tool_call.get("rawInput").unwrap_or(&JsonValue::Null);
    let command_or_path = ["command", "path", "file_path", "filePath", "url"]
        .iter()
        .find_map(|k| {
            raw_input
                .get(*k)
                .and_then(JsonValue::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            tool_call
                .get("locations")
                .and_then(JsonValue::as_array)
                .and_then(|arr| arr.first())
                .and_then(|l| l.get("path"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        });

    let summary = match &command_or_path {
        Some(target) => format!("{tool}: {}", truncate_summary(target, 160)),
        None => truncate_summary(&tool, 200),
    };
    let kind_hint = tool_call
        .get("kind")
        .and_then(JsonValue::as_str)
        .unwrap_or(&tool);
    let risk = classify_risk(kind_hint, command_or_path.as_deref());

    let options = params
        .get("options")
        .and_then(JsonValue::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|opt| {
                    let option_id = opt.get("optionId")?.as_str()?.to_string();
                    let name = opt
                        .get("name")
                        .and_then(JsonValue::as_str)
                        .unwrap_or(&option_id)
                        .to_string();
                    let kind = opt
                        .get("kind")
                        .and_then(JsonValue::as_str)
                        .unwrap_or_default()
                        .to_string();
                    Some(AcpPermissionOption {
                        option_id,
                        name,
                        kind,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let pending = PendingApproval {
        request_id,
        call_id,
        tool,
        summary,
        command_or_path,
        risk,
        created_at: blirp_core::now_ms(),
        questions: Vec::new(),
        session_id: None,
    };
    (pending, options)
}

/// Build the JSON-RPC response for an ACP `session/request_permission` request,
/// picking the matching `optionId` (`allow_once` / `allow_always` / `reject_once`).
pub fn build_acp_permission_response(
    id: &JsonValue,
    options: &[AcpPermissionOption],
    decision: ApprovalDecision,
) -> JsonValue {
    let find_kind = |target: &str| {
        options
            .iter()
            .find(|o| o.kind == target || o.option_id == target)
            .map(|o| o.option_id.clone())
    };

    let selected = match decision {
        ApprovalDecision::AllowOnce => find_kind("allow_once")
            .or_else(|| find_kind("allow_always"))
            .or_else(|| {
                options
                    .iter()
                    .find(|o| o.kind.starts_with("allow"))
                    .map(|o| o.option_id.clone())
            }),
        ApprovalDecision::AllowSession | ApprovalDecision::AllowProject => {
            find_kind("allow_always")
                .or_else(|| find_kind("allow_once"))
                .or_else(|| {
                    options
                        .iter()
                        .find(|o| o.kind.starts_with("allow"))
                        .map(|o| o.option_id.clone())
                })
        }
        ApprovalDecision::Deny => find_kind("reject_once")
            .or_else(|| find_kind("reject_always"))
            .or_else(|| {
                options
                    .iter()
                    .find(|o| o.kind.starts_with("reject"))
                    .map(|o| o.option_id.clone())
            }),
    };

    match selected {
        Some(option_id) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "outcome": {
                    "outcome": "selected",
                    "optionId": option_id,
                }
            }
        }),
        None => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "outcome": {
                    "outcome": "cancelled",
                }
            }
        }),
    }
}

fn extract_acp_chunk_text(update: &JsonValue) -> Option<String> {
    if let Some(content) = update.get("content") {
        if let Some(text) = content.get("text").and_then(JsonValue::as_str) {
            return Some(text.to_string());
        }
        if let Some(s) = content.as_str() {
            return Some(s.to_string());
        }
    }
    update
        .get("text")
        .and_then(JsonValue::as_str)
        .map(str::to_string)
}

fn compute_output_delta(
    call_id: &str,
    new_text: &str,
    state: &mut AcpStreamState,
) -> Option<String> {
    if new_text.is_empty() {
        return None;
    }
    if let Some(prev) = state.last_tool_output.get(call_id) {
        if prev == new_text {
            return None;
        }
        if let Some(suffix) = new_text.strip_prefix(prev.as_str()) {
            let delta = suffix.to_string();
            state
                .last_tool_output
                .insert(call_id.to_string(), new_text.to_string());
            return (!delta.is_empty()).then_some(delta);
        }
    }
    state
        .last_tool_output
        .insert(call_id.to_string(), new_text.to_string());
    Some(new_text.to_string())
}

fn emit_acp_tool_diffs(
    turn_id: &str,
    call_id: &str,
    update: &JsonValue,
    events: &mut Vec<HarnessEvent>,
) {
    let Some(arr) = update.get("content").and_then(JsonValue::as_array) else {
        return;
    };
    for item in arr {
        if item.get("type").and_then(JsonValue::as_str) != Some("diff") {
            continue;
        }
        let Some(path) = item
            .get("path")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let old_text = item
            .get("oldText")
            .or_else(|| item.get("old_text"))
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let new_text = item
            .get("newText")
            .or_else(|| item.get("new_text"))
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let diff = crate::diff::compute_diff_default(old_text, new_text);
        if diff.hunks.is_empty() {
            continue;
        }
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

fn is_acp_update_steps_tool(name: &str) -> bool {
    let trimmed = name.trim();
    let stripped = trimmed
        .strip_prefix("Run ")
        .or_else(|| trimmed.strip_prefix("run "))
        .unwrap_or(trimmed)
        .trim();
    stripped.eq_ignore_ascii_case("update_steps")
        || stripped.eq_ignore_ascii_case("update_board")
        || stripped.eq_ignore_ascii_case("todowrite")
}

fn maybe_emit_acp_update_steps_board(
    name: &str,
    input: &JsonValue,
    events: &mut Vec<HarnessEvent>,
) -> bool {
    if !is_acp_update_steps_tool(name) {
        return false;
    }
    let Some(entries) = input
        .get("steps")
        .or_else(|| input.get("Steps"))
        .or_else(|| input.get("items"))
        .or_else(|| input.get("Items"))
        .or_else(|| input.get("todos"))
        .or_else(|| input.get("Todos"))
        .and_then(JsonValue::as_array)
    else {
        return false;
    };
    let items: Vec<BoardItem> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let title = entry
                .get("title")
                .or_else(|| entry.get("Title"))
                .or_else(|| entry.get("content"))
                .or_else(|| entry.get("Content"))
                .or_else(|| entry.get("step"))
                .or_else(|| entry.get("Step"))
                .and_then(JsonValue::as_str)?
                .trim()
                .to_string();
            if title.is_empty() {
                return None;
            }
            let id = entry
                .get("id")
                .or_else(|| entry.get("Id"))
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("step-{}", idx + 1));
            let status = match entry
                .get("status")
                .or_else(|| entry.get("Status"))
                .and_then(JsonValue::as_str)
                .unwrap_or("pending")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "done" | "completed" => BoardStatus::Done,
                "in_progress" | "inprogress" | "in-progress" | "active" | "working" => {
                    BoardStatus::InProgress
                }
                "blocked" | "failed" | "skipped" => BoardStatus::Blocked,
                _ => BoardStatus::Pending,
            };
            Some(BoardItem { id, title, status })
        })
        .collect();
    if items.is_empty() {
        return false;
    }
    events.push(HarnessEvent::BoardUpdated { items });
    true
}

fn percent_decode_uri_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let b = u8::try_from((hi << 4) | lo).ok()?;
            if b == 0 {
                return None;
            }
            out.push(b);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn extract_log_absolute_uri(raw_output: &str) -> Option<String> {
    if let (Some(start), Some(end)) = (raw_output.find('{'), raw_output.rfind('}'))
        && start < end
        && let Ok(val) = serde_json::from_str::<JsonValue>(&raw_output[start..=end])
        && let Some(uri) = val.get("logAbsoluteUri").and_then(JsonValue::as_str)
    {
        return Some(uri.to_string());
    }
    let key = "\"logAbsoluteUri\"";
    let key_idx = raw_output.find(key)?;
    let rest = raw_output[key_idx + key.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut i = 1;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            return serde_json::from_str::<String>(&rest[..=i]).ok();
        }
        i += 1;
    }
    None
}

pub(crate) fn extract_acp_subagent_transcript_path(raw_output: &str) -> Option<PathBuf> {
    let uri = extract_log_absolute_uri(raw_output)?;
    let rest = uri.strip_prefix("file://")?;
    if !rest.starts_with('/') {
        return None;
    }
    let decoded = percent_decode_uri_path(rest)?;
    if decoded.starts_with("//") || decoded.starts_with("\\\\") || decoded.starts_with("/\\\\") {
        return None;
    }
    let bytes = decoded.as_bytes();
    let local_str = if bytes.len() >= 4
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes[3] == b'/' || bytes[3] == b'\\')
    {
        &decoded[1..]
    } else {
        decoded.as_str()
    };
    if local_str.starts_with("\\\\") || local_str.starts_with("//") {
        return None;
    }
    let path = PathBuf::from(local_str);
    for comp in path.components() {
        match comp {
            Component::ParentDir => return None,
            Component::Prefix(p)
                if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)) =>
            {
                return None;
            }
            _ => {}
        }
    }
    if path.file_name().and_then(|n| n.to_str()) != Some("transcript.jsonl") {
        return None;
    }
    Some(path)
}

fn queue_acp_subagent_start(call_id: &str, input: &JsonValue, state: &mut AcpStreamState) {
    let description = input
        .get("description")
        .or_else(|| input.get("Role"))
        .or_else(|| input.get("role"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Subagent")
        .to_string();
    let agent_type = input
        .get("subagent_type")
        .or_else(|| input.get("TypeName"))
        .or_else(|| input.get("agent_type"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("general")
        .to_string();
    let prompt = input
        .get("prompt")
        .or_else(|| input.get("Prompt"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let model_id = input
        .get("model")
        .or_else(|| input.get("Model"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("inherit"))
        .map(str::to_string);
    let started_at = state
        .tool_start_ms
        .get(call_id)
        .copied()
        .or_else(|| Some(blirp_core::now_ms()));
    state
        .subagent_prompts
        .insert(call_id.to_string(), prompt.clone());
    state
        .pending_subagent_actions
        .push(ExternalSubagentAction::Start {
            call_id: call_id.to_string(),
            description,
            agent_type,
            prompt,
            model_id,
            started_at,
        });
}

fn queue_acp_subagent_finish(
    call_id: &str,
    status: &str,
    raw_output: Option<&str>,
    state: &mut AcpStreamState,
) {
    let sess_status = match status {
        "failed" | "error" => SessionStatus::Failed,
        "cancelled" | "canceled" => SessionStatus::Detached,
        _ => SessionStatus::Completed,
    };
    if sess_status == SessionStatus::Completed {
        if let Some(transcript_path) = raw_output.and_then(extract_acp_subagent_transcript_path) {
            state
                .pending_subagent_actions
                .push(ExternalSubagentAction::AttachTranscript {
                    call_id: call_id.to_string(),
                    source: ExternalSubagentTranscriptSource::Direct(transcript_path),
                });
            return;
        }
        if state.invoke_subagent_calls.contains(call_id)
            && let Some(parent_transcript_path) = state.parent_transcript_path.clone()
        {
            let prompt_hint = state
                .subagent_prompts
                .get(call_id)
                .cloned()
                .unwrap_or_default();
            state
                .pending_subagent_actions
                .push(ExternalSubagentAction::AttachTranscript {
                    call_id: call_id.to_string(),
                    source: ExternalSubagentTranscriptSource::ParentDiscovery {
                        parent_transcript_path,
                        start_offset: state.parent_transcript_offset,
                        prompt_hint,
                    },
                });
            return;
        }
    }
    let summary = raw_output
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_summary(s, 16_000));
    state
        .pending_subagent_actions
        .push(ExternalSubagentAction::Finish {
            call_id: call_id.to_string(),
            status: sess_status,
            summary,
            tokens_used: None,
            tool_uses: None,
        });
}

fn extract_bg_task_id(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(idx) = line.find("task id:") {
            let rest = line[idx + "task id:".len()..].trim();
            let id = rest
                .split_whitespace()
                .next()
                .map(|s| s.trim_matches(|c: char| c == '"' || c == '\'' || c == '.' || c == ','))
                .unwrap_or_default();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn maybe_track_acp_background_shell(
    call_id: &str,
    category: ToolCategory,
    ok: bool,
    raw_output: Option<&str>,
    update: &JsonValue,
    state: &mut AcpStreamState,
) {
    let Some(out) = raw_output else {
        return;
    };
    if category == ToolCategory::Shell
        && out.contains("running as a background task")
        && let Some(task_id) = extract_bg_task_id(out)
    {
        let (cmd, desc) = state
            .tool_commands
            .get(call_id)
            .cloned()
            .unwrap_or_else(|| (task_id.clone(), None));
        state
            .active_bg_tasks
            .insert(task_id.clone(), task_id.clone());
        state
            .pending_shell_actions
            .push(ExternalShellAction::Upsert {
                id: task_id,
                command: cmd,
                description: desc,
                origin: BackgroundShellOrigin::Acp,
                status: BackgroundShellStatus::Running,
                exit_code: None,
                output_chunk: Some(truncate_summary(out, 2000)),
                call_id: Some(call_id.to_string()),
                can_kill: false,
            });
        return;
    }

    // Track `manage_task` kill/status updates against previously registered ACP background shells.
    let input = update.get("rawInput").or_else(|| update.get("input"));
    if let Some(tid) = input
        .and_then(|i| i.get("TaskId").or_else(|| i.get("task_id")))
        .and_then(JsonValue::as_str)
        && state.active_bg_tasks.contains_key(tid)
    {
        let action = input
            .and_then(|i| i.get("Action").or_else(|| i.get("action")))
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        if action.eq_ignore_ascii_case("kill") {
            state.active_bg_tasks.remove(tid);
            state
                .pending_shell_actions
                .push(ExternalShellAction::Finish {
                    id: tid.to_string(),
                    status: BackgroundShellStatus::Killed,
                    exit_code: None,
                    summary: Some(truncate_summary(out, 2000)),
                });
        } else if out.contains("exited")
            || out.contains("finished")
            || out.contains("completed")
            || !ok
        {
            state.active_bg_tasks.remove(tid);
            let status = if !ok || out.contains("failed") {
                BackgroundShellStatus::Failed
            } else {
                BackgroundShellStatus::Completed
            };
            state
                .pending_shell_actions
                .push(ExternalShellAction::Finish {
                    id: tid.to_string(),
                    status,
                    exit_code: None,
                    summary: Some(truncate_summary(out, 2000)),
                });
        } else {
            state
                .pending_shell_actions
                .push(ExternalShellAction::AppendOutput {
                    id: tid.to_string(),
                    chunk: truncate_summary(out, 2000),
                });
        }
    }
}

fn flush_acp_external_actions(state: &mut AcpStreamState) {
    if let Some(ref cb) = state.external_subagent {
        for action in state.pending_subagent_actions.drain(..) {
            cb(action);
        }
    } else {
        state.pending_subagent_actions.clear();
    }
    if let Some(ref cb) = state.external_shell {
        for action in state.pending_shell_actions.drain(..) {
            cb(action);
        }
    } else {
        state.pending_shell_actions.clear();
    }
}

fn finalize_open_acp_subagents(state: &mut AcpStreamState, interrupted: bool) {
    let open: Vec<String> = state.active_subagents.drain().collect();
    let status = if interrupted {
        "cancelled"
    } else {
        "completed"
    };
    for call_id in open {
        queue_acp_subagent_finish(&call_id, status, None, state);
    }
    flush_acp_external_actions(state);
}

fn clear_open_acp_tools_on_steer(
    turn_id: &str,
    state: &mut AcpStreamState,
    tx: &UnboundedSender<HarnessEvent>,
) {
    let open_tools: Vec<(String, Instant)> = state.tool_starts.drain().collect();
    state.tool_start_ms.clear();
    state.update_steps_tools.clear();
    state.board_emitted_tools.clear();
    for (call_id, started) in open_tools {
        if state.finished_tools.insert(call_id.clone()) {
            let _ = tx.send(HarnessEvent::ToolCallFinished {
                turn_id: turn_id.to_string(),
                call_id,
                ok: false,
                duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                summary: "cancelled".into(),
            });
        }
    }
    state.active_blirp_mcp_calls.clear();
    finalize_open_acp_subagents(state, true);
}

fn extract_acp_tool_output(update: &JsonValue) -> Option<String> {
    if let Some(arr) = update.get("content").and_then(JsonValue::as_array) {
        let mut out = String::new();
        for item in arr {
            let text = item
                .get("content")
                .and_then(|c| c.get("text"))
                .or_else(|| item.get("text"))
                .and_then(JsonValue::as_str);
            if let Some(t) = text {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        if !out.is_empty() {
            return Some(out);
        }
    }
    if let Some(raw) = update.get("rawOutput") {
        if let Some(s) = raw.as_str()
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
        if let Some(s) = raw
            .get("stdout")
            .or_else(|| raw.get("output"))
            .or_else(|| raw.get("text"))
            .and_then(JsonValue::as_str)
        {
            if !s.is_empty() {
                return Some(s.to_string());
            }
            if let Some(err) = raw
                .get("stderr")
                .and_then(JsonValue::as_str)
                .filter(|e| !e.is_empty())
            {
                return Some(err.to_string());
            }
            return None;
        }
        if let Some(map) = raw.as_object()
            && !map.is_empty()
        {
            return serde_json::to_string_pretty(raw).ok();
        }
    }
    None
}

fn is_terminal_tool_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "error")
}

fn json_id_string(id: &JsonValue) -> String {
    match id {
        JsonValue::String(s) => s.clone(),
        JsonValue::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn rpc_error_code(err: &JsonValue) -> Option<i64> {
    err.get("code").and_then(JsonValue::as_i64)
}

fn rpc_error_message(err: &JsonValue) -> String {
    let code = rpc_error_code(err);
    let msg = err
        .get("message")
        .and_then(JsonValue::as_str)
        .unwrap_or("unknown JSON-RPC error");
    match code {
        Some(c) => format!("code {c}: {msg}"),
        None => msg.to_string(),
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

fn extract_acp_session_context_limit(res: &JsonValue) -> Option<i64> {
    res.get("models")
        .and_then(|m| m.get("currentModel"))
        .and_then(|cm| cm.get("contextLimit").or_else(|| cm.get("contextWindow")))
        .or_else(|| res.get("contextLimit"))
        .or_else(|| res.get("contextWindow"))
        .and_then(JsonValue::as_i64)
        .filter(|&v| v > 0)
}

fn extract_acp_available_model_ids(res: &JsonValue) -> Vec<String> {
    res.pointer("/models/availableModels")
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.get("modelId")
                        .or_else(|| item.get("id"))
                        .and_then(JsonValue::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn strip_acp_effort_suffix(model_id: &str) -> (&str, bool) {
    let trimmed = model_id.trim();
    for suffix in ["-xhigh", "-high", "-medium", "-low"] {
        let len = suffix.len();
        if trimmed.len() > len && trimmed.is_char_boundary(trimmed.len() - len) {
            let (prefix, tail) = trimmed.split_at(trimmed.len() - len);
            if tail.eq_ignore_ascii_case(suffix) {
                return (prefix, true);
            }
        }
    }
    (trimmed, false)
}

/// Resolve the wire `modelId` sent to ACP `session/set_model`, translating
/// Antigravity canonical base model IDs + `EffortLevel` into the concrete
/// effort-suffixed variant advertised by `agy acp`.
pub fn resolve_acp_model_id(
    provider_id: &str,
    model_id: &str,
    effort: EffortLevel,
    available_ids: &[String],
) -> String {
    if provider_id != "antigravity" {
        return model_id.to_string();
    }
    let trimmed = model_id.trim();
    let (base, had_suffix) = strip_acp_effort_suffix(trimmed);
    let effort_slug = match effort {
        EffortLevel::Low => "low",
        EffortLevel::Medium => "medium",
        EffortLevel::High => "high",
        EffortLevel::Xhigh => "xhigh",
    };
    let candidate = format!("{base}-{effort_slug}");

    if !available_ids.is_empty() {
        if let Some(found) = available_ids
            .iter()
            .find(|id| id.eq_ignore_ascii_case(&candidate))
        {
            return found.clone();
        }
        if !had_suffix
            && let Some(found) = available_ids
                .iter()
                .find(|id| id.eq_ignore_ascii_case(trimmed))
        {
            return found.clone();
        }
        let fallbacks: [&str; 3] = match effort {
            EffortLevel::Xhigh => ["high", "medium", "low"],
            EffortLevel::High => ["medium", "xhigh", "low"],
            EffortLevel::Medium => ["high", "low", "xhigh"],
            EffortLevel::Low => ["medium", "high", "xhigh"],
        };
        for fb in fallbacks {
            let fb_candidate = format!("{base}-{fb}");
            if let Some(found) = available_ids
                .iter()
                .find(|id| id.eq_ignore_ascii_case(&fb_candidate))
            {
                return found.clone();
            }
        }
        if let Some(found) = available_ids
            .iter()
            .find(|id| id.eq_ignore_ascii_case(trimmed))
        {
            return found.clone();
        }
        return trimmed.to_string();
    }

    if had_suffix {
        return candidate;
    }
    let lower_model = trimmed.to_ascii_lowercase();
    let lower_base = base.to_ascii_lowercase();
    if !lower_model.contains("orchestrator")
        && (lower_base.starts_with("gemini-")
            || lower_base.starts_with("claude-")
            || lower_base.starts_with("gpt-"))
    {
        return candidate;
    }
    trimmed.to_string()
}

async fn send_acp_session_cancel(
    stdin: &mut tokio::process::ChildStdin,
    session_id: &str,
) -> Result<(), RuntimeError> {
    let cancel_notif = json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id }
    });
    write_json_line(stdin, &cancel_notif).await
}

fn capture_suppressed_acp_update(turn_id: &str, params: &JsonValue, state: &mut AcpStreamState) {
    let update = params.get("update").unwrap_or(params);
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))
        .and_then(JsonValue::as_str);
    if kind == Some("available_commands_update") {
        let _ = parse_acp_session_update(turn_id, params, state);
    }
}

fn dispatch_acp_session_update(
    turn_id: &str,
    active_session_id: Option<&str>,
    params: &JsonValue,
    tx: &UnboundedSender<HarnessEvent>,
    state: &mut AcpStreamState,
) {
    let notif_sid = params.get("sessionId").and_then(JsonValue::as_str);
    if let (Some(nsid), Some(main)) = (notif_sid, active_session_id)
        && nsid != main
    {
        if let Some(ev) = parse_acp_child_update(nsid, params) {
            // Also route child session text/tool updates to the active external subagent child session.
            let mapped_call = state.child_sid_to_call_id.get(nsid).cloned().or_else(|| {
                if state.active_subagents.len() == 1 {
                    let cid = state.active_subagents.iter().next().cloned()?;
                    state
                        .child_sid_to_call_id
                        .insert(nsid.to_string(), cid.clone());
                    Some(cid)
                } else {
                    None
                }
            });
            if let (Some(call_id), HarnessEvent::SubagentEvent { text, .. }) = (mapped_call, &ev)
                && !text.is_empty()
            {
                state
                    .pending_subagent_actions
                    .push(ExternalSubagentAction::Event {
                        call_id,
                        event: HarnessEvent::TextDelta {
                            turn_id: turn_id.to_string(),
                            text: text.clone(),
                        },
                    });
                flush_acp_external_actions(state);
            }
            let _ = tx.send(ev);
        }
        return;
    }
    for ev in parse_acp_session_update(turn_id, params, state) {
        let _ = tx.send(ev);
    }
    flush_acp_external_actions(state);
}

#[allow(clippy::too_many_arguments)]
async fn handle_acp_server_request(
    msg: &JsonValue,
    method: &str,
    active_session_id: Option<&str>,
    stdin: &mut tokio::process::ChildStdin,
    _tx: &UnboundedSender<HarnessEvent>,
    approve: &Arc<ApprovalResponder>,
    child: &mut RuntimeChild,
    cancel: &CancellationToken,
) -> Result<(), RuntimeError> {
    let id = msg.get("id").cloned().unwrap_or(JsonValue::Null);
    let params = msg.get("params").unwrap_or(&JsonValue::Null);

    if method == "session/request_permission" {
        let (pending, options) = parse_acp_permission_request(&id, params);

        let fut = (approve)(pending);
        let (decision, _message) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                if let Some(sid) = active_session_id {
                    let _ = send_acp_session_cancel(stdin, sid).await;
                }
                child.kill_tree().await;
                return Err(RuntimeError::Cancelled);
            }
            decision = fut => decision,
        };

        let reply = build_acp_permission_response(&id, &options, decision);
        write_json_line(stdin, &reply).await?;
    } else {
        let reply = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("client capability not enabled for `{method}`")
            }
        });
        write_json_line(stdin, &reply).await?;
    }
    Ok(())
}

enum AcpWaitOutcome {
    Response(Result<JsonValue, JsonValue>),
    Steered(RuntimeSteerMessage),
    Cancelled,
}

enum DrainCancelOutcome {
    GotResponse,
    TimedOut,
    Cancelled,
    Eof,
}

fn acp_steer_gate(state: &AcpStreamState) -> (bool, bool) {
    let busy = !state.tool_starts.is_empty()
        || !state.active_subagents.is_empty()
        || !state.active_blirp_mcp_calls.is_empty()
        || !state.active_bg_tasks.is_empty()
        || state.attached_subagents.load(Ordering::Acquire) > 0;
    if busy { (false, false) } else { (true, true) }
}

async fn recv_optional_steer_matching(
    steer: Option<&RuntimeSteerQueue>,
    allow_system_notice: bool,
) -> RuntimeSteerMessage {
    match steer {
        Some(q) => q.recv_matching(allow_system_notice).await,
        None => std::future::pending().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn drain_acp_after_cancel(
    expected_id: u64,
    active_session_id: Option<&str>,
    turn_id: &str,
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    tx: &UnboundedSender<HarnessEvent>,
    cancel: Option<&CancellationToken>,
    state: &mut AcpStreamState,
    suppress_updates: bool,
    timeout: Duration,
) -> Result<DrainCancelOutcome, RuntimeError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let next_line = match cancel {
            Some(tok) => tokio::select! {
                biased;
                () = tok.cancelled() => return Ok(DrainCancelOutcome::Cancelled),
                () = tokio::time::sleep_until(deadline) => return Ok(DrainCancelOutcome::TimedOut),
                res = lines.next_line() => {
                    res.map_err(|e| RuntimeError::Protocol(format!("read ACP stdout: {e}")))?
                }
            },
            None => tokio::select! {
                biased;
                () = tokio::time::sleep_until(deadline) => return Ok(DrainCancelOutcome::TimedOut),
                res = lines.next_line() => {
                    res.map_err(|e| RuntimeError::Protocol(format!("read ACP stdout: {e}")))?
                }
            },
        };

        let Some(line) = next_line else {
            return Ok(DrainCancelOutcome::Eof);
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<JsonValue>(trimmed) else {
            continue;
        };

        let has_id = msg.get("id").is_some_and(|v| !v.is_null());
        let method = msg.get("method").and_then(JsonValue::as_str);

        if has_id && let Some(m) = method {
            let id = msg.get("id").cloned().unwrap_or(JsonValue::Null);
            let reply = if m == "session/request_permission" {
                build_acp_permission_response(&id, &[], ApprovalDecision::Deny)
            } else {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32601,
                        "message": format!("client capability not enabled for `{m}`")
                    }
                })
            };
            let _ = write_json_line(stdin, &reply).await;
            continue;
        }

        if let Some(m) = method {
            if m == "session/update" {
                let params = msg.get("params").unwrap_or(&JsonValue::Null);
                if suppress_updates {
                    capture_suppressed_acp_update(turn_id, params, state);
                } else {
                    dispatch_acp_session_update(turn_id, active_session_id, params, tx, state);
                }
            }
            continue;
        }

        if msg.get("id").and_then(JsonValue::as_u64) == Some(expected_id) {
            return Ok(DrainCancelOutcome::GotResponse);
        }
    }
}

/// Wait for an ACP JSON-RPC response matching `expected_id`, streaming any
/// interleaved `session/update` notifications (unless `suppress_updates` is set)
/// and `session/request_permission` requests along the way.
#[allow(clippy::too_many_arguments)]
async fn wait_for_acp_response(
    expected_id: u64,
    active_session_id: Option<&str>,
    turn_id: &str,
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    child: &mut RuntimeChild,
    stderr_task: &mut Option<tokio::task::JoinHandle<String>>,
    tx: &UnboundedSender<HarnessEvent>,
    approve: &Arc<ApprovalResponder>,
    cancel: &CancellationToken,
    state: &mut AcpStreamState,
    suppress_updates: bool,
) -> Result<Result<JsonValue, JsonValue>, RuntimeError> {
    loop {
        let next_line = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                if let Some(sid) = active_session_id {
                    let _ = send_acp_session_cancel(stdin, sid).await;
                }
                child.kill_tree().await;
                return Err(RuntimeError::Cancelled);
            }
            res = lines.next_line() => {
                res.map_err(|e| RuntimeError::Protocol(format!("read ACP stdout: {e}")))?
            }
        };

        let Some(line) = next_line else {
            let detail = collect_exit_detail(child, stderr_task).await;
            return Err(RuntimeError::Exited(format!(
                "ACP runtime exited before responding to request {expected_id}: {detail}"
            )));
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: JsonValue = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, line = %trimmed, "ignoring non-JSON ACP stdout line");
                continue;
            }
        };

        let has_id = msg.get("id").is_some_and(|v| !v.is_null());
        let method = msg.get("method").and_then(JsonValue::as_str);

        if has_id && let Some(m) = method {
            handle_acp_server_request(
                &msg,
                m,
                active_session_id,
                stdin,
                tx,
                approve,
                child,
                cancel,
            )
            .await?;
            continue;
        }

        if let Some(m) = method {
            if m == "session/update" {
                let params = msg.get("params").unwrap_or(&JsonValue::Null);
                if suppress_updates {
                    capture_suppressed_acp_update(turn_id, params, state);
                } else {
                    dispatch_acp_session_update(turn_id, active_session_id, params, tx, state);
                }
            }
            continue;
        }

        if msg.get("id").and_then(JsonValue::as_u64) == Some(expected_id) {
            if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
                return Ok(Err(err.clone()));
            }
            let result = msg.get("result").cloned().unwrap_or(JsonValue::Null);
            return Ok(Ok(result));
        }
    }
}

/// Wait for an ACP `session/prompt` response matching `expected_id`, listening
/// for mid-turn steering messages and explicit cancellation without tearing down
/// the live ACP process on steer.
#[allow(clippy::too_many_arguments)]
async fn wait_for_acp_response_with_steer(
    expected_id: u64,
    active_session_id: Option<&str>,
    turn_id: &str,
    stdin: &mut tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    child: &mut RuntimeChild,
    stderr_task: &mut Option<tokio::task::JoinHandle<String>>,
    tx: &UnboundedSender<HarnessEvent>,
    approve: &Arc<ApprovalResponder>,
    cancel: &CancellationToken,
    steer: Option<&RuntimeSteerQueue>,
    state: &mut AcpStreamState,
    suppress_updates: bool,
) -> Result<AcpWaitOutcome, RuntimeError> {
    enum SelectEvent {
        Cancelled,
        Steer(RuntimeSteerMessage),
        Line(Option<String>),
    }

    loop {
        // Never interrupt active tools, shells, background shell tasks, active ACP
        // subagents, active blirp MCP calls, or attached subagent transcript tailers
        // on steer. Buffered steers drain cleanly via a fresh `session/prompt` once
        // the current prompt completes (zero `session/cancel`).
        let (allow_any_steer, allow_system_notice) = acp_steer_gate(state);
        let steer_for_select = if allow_any_steer { steer } else { None };
        let ev = tokio::select! {
            biased;
            () = cancel.cancelled() => SelectEvent::Cancelled,
            msg = recv_optional_steer_matching(steer_for_select, allow_system_notice) => SelectEvent::Steer(msg),
            res = lines.next_line() => {
                let line = res.map_err(|e| RuntimeError::Protocol(format!("read ACP stdout: {e}")))?;
                SelectEvent::Line(line)
            }
        };

        let next_line = match ev {
            SelectEvent::Cancelled => {
                if let Some(sid) = active_session_id {
                    let _ = send_acp_session_cancel(stdin, sid).await;
                }
                let drained = drain_acp_after_cancel(
                    expected_id,
                    active_session_id,
                    turn_id,
                    stdin,
                    lines,
                    tx,
                    None,
                    state,
                    suppress_updates,
                    Duration::from_millis(1500),
                )
                .await;
                if !matches!(drained, Ok(DrainCancelOutcome::GotResponse)) {
                    child.kill_tree().await;
                }
                return Ok(AcpWaitOutcome::Cancelled);
            }
            SelectEvent::Steer(mut steer_msg) => {
                if steer_msg.kind == super::SteerKind::SystemNotice
                    && let Some(q) = steer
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
                if let Some(sid) = active_session_id
                    && let Err(e) = send_acp_session_cancel(stdin, sid).await
                {
                    if let Some(q) = steer {
                        q.push_front(steer_msg);
                    }
                    return Err(e);
                }
                let drain_outcome = match drain_acp_after_cancel(
                    expected_id,
                    active_session_id,
                    turn_id,
                    stdin,
                    lines,
                    tx,
                    Some(cancel),
                    state,
                    suppress_updates,
                    Duration::from_secs(5),
                )
                .await
                {
                    Ok(o) => o,
                    Err(e) => {
                        if let Some(q) = steer {
                            q.push_front(steer_msg);
                        }
                        return Err(e);
                    }
                };
                match drain_outcome {
                    DrainCancelOutcome::GotResponse => {
                        return Ok(AcpWaitOutcome::Steered(steer_msg));
                    }
                    DrainCancelOutcome::TimedOut => {
                        // Avoid sending an overlapping `session/prompt` onto a wedged ACP
                        // process; put the steer back at the front so `finish_turn` runs it
                        // cleanly on a fresh turn with full handoff context.
                        if let Some(q) = steer {
                            q.push_front(steer_msg);
                        }
                        child.kill_tree().await;
                        return Ok(AcpWaitOutcome::Cancelled);
                    }
                    DrainCancelOutcome::Cancelled => {
                        child.kill_tree().await;
                        return Ok(AcpWaitOutcome::Cancelled);
                    }
                    DrainCancelOutcome::Eof => {
                        if let Some(q) = steer {
                            q.push_front(steer_msg);
                        }
                        let detail = collect_exit_detail(child, stderr_task).await;
                        return Err(RuntimeError::Exited(format!(
                            "ACP runtime exited while cancelling request {expected_id} for steer: {detail}"
                        )));
                    }
                }
            }
            SelectEvent::Line(line) => line,
        };

        let Some(line) = next_line else {
            let detail = collect_exit_detail(child, stderr_task).await;
            return Err(RuntimeError::Exited(format!(
                "ACP runtime exited before responding to request {expected_id}: {detail}"
            )));
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: JsonValue = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, line = %trimmed, "ignoring non-JSON ACP stdout line");
                continue;
            }
        };

        let has_id = msg.get("id").is_some_and(|v| !v.is_null());
        let method = msg.get("method").and_then(JsonValue::as_str);

        if has_id && let Some(m) = method {
            match handle_acp_server_request(
                &msg,
                m,
                active_session_id,
                stdin,
                tx,
                approve,
                child,
                cancel,
            )
            .await
            {
                Ok(()) => continue,
                Err(RuntimeError::Cancelled) => return Ok(AcpWaitOutcome::Cancelled),
                Err(e) => return Err(e),
            }
        }

        if let Some(m) = method {
            if m == "session/update" {
                let params = msg.get("params").unwrap_or(&JsonValue::Null);
                if suppress_updates {
                    capture_suppressed_acp_update(turn_id, params, state);
                } else {
                    dispatch_acp_session_update(turn_id, active_session_id, params, tx, state);
                }
            }
            continue;
        }

        if msg.get("id").and_then(JsonValue::as_u64) == Some(expected_id) {
            if let Some(err) = msg.get("error").filter(|e| !e.is_null()) {
                return Ok(AcpWaitOutcome::Response(Err(err.clone())));
            }
            let result = msg.get("result").cloned().unwrap_or(JsonValue::Null);
            return Ok(AcpWaitOutcome::Response(Ok(result)));
        }
    }
}

/// Resolve the argv passed to an ACP binary, preserving `extra_args` (such as
/// permission-bypass flags) even when `provider_cfg.args` overrides defaults.
pub fn resolve_acp_args(
    provider_cfg: Option<&blirp_core::config::ProviderConfig>,
    default_args: &[&str],
    extra_args: &[&str],
) -> Vec<String> {
    let mut args: Vec<String> = match provider_cfg {
        Some(cfg) if !cfg.args.is_empty() => cfg.args.clone(),
        _ => default_args.iter().map(|s| (*s).to_string()).collect(),
    };
    for flag in extra_args {
        if !args.iter().any(|a| a == flag) {
            args.push((*flag).to_string());
        }
    }
    args
}

/// Run a single turn against an ACP-compliant agent over stdio JSON-RPC 2.0.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn(
    provider_id: &str,
    default_binary: &str,
    default_args: &[&str],
    extra_args: &[&str],
    config: &Config,
    req: RuntimeTurnRequest,
    tx: UnboundedSender<HarnessEvent>,
    approve: Arc<ApprovalResponder>,
    cancel: CancellationToken,
) -> Result<RuntimeTurnResult, RuntimeError> {
    let provider_cfg = config.providers.get(provider_id);
    let binary = provider_cfg
        .and_then(|p| p.command.as_deref())
        .filter(|c| !c.trim().is_empty())
        .unwrap_or(default_binary);
    let args = resolve_acp_args(provider_cfg, default_args, extra_args);

    let mut child = spawn_runtime_stdio(binary, &args, &req.cwd, &req.extra_env)?;
    let mut stdin = child
        .child
        .stdin
        .take()
        .ok_or_else(|| RuntimeError::Spawn(format!("{provider_id} stdin pipe unavailable")))?;
    let stdout = child
        .child
        .stdout
        .take()
        .ok_or_else(|| RuntimeError::Spawn(format!("{provider_id} stdout pipe unavailable")))?;
    let stderr = child
        .child
        .stderr
        .take()
        .ok_or_else(|| RuntimeError::Spawn(format!("{provider_id} stderr pipe unavailable")))?;

    let mut stderr_task = Some(spawn_stderr_drain(stderr, "acp"));
    let mut lines = BufReader::new(stdout).lines();
    let mut state = AcpStreamState {
        last_context_limit: req
            .model_id
            .as_deref()
            .map(|m| crate::catalog::infer_context_limit(provider_id, m))
            .unwrap_or(0),
        external_subagent: req.external_subagent.clone(),
        external_shell: req.external_shell.clone(),
        has_blirp_mcp: req
            .extra_mcp_servers
            .iter()
            .any(|s| s.enabled && s.name.to_ascii_lowercase().contains("blirp")),
        attached_subagents: req
            .active_attached_subagents
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicUsize::new(0))),
        ..AcpStreamState::default()
    };
    let mut next_id: u64 = 1;

    // 1. initialize
    let mcp_servers = super::merge_mcp_servers(
        crate::tools::mcp::collect_effective_mcp_servers(&req.cwd, config),
        &req.extra_mcp_servers,
    );
    let init_id = next_id;
    next_id += 1;
    let init_req = build_acp_initialize_request(init_id);
    write_json_line(&mut stdin, &init_req).await?;
    let init_res = wait_for_acp_response(
        init_id,
        None,
        &req.turn_id,
        &mut stdin,
        &mut lines,
        &mut child,
        &mut stderr_task,
        &tx,
        &approve,
        &cancel,
        &mut state,
        true,
    )
    .await?
    .map_err(|err| {
        RuntimeError::Protocol(format!(
            "ACP `{provider_id}` initialize failed: {}",
            rpc_error_message(&err)
        ))
    })?;

    let supports_load_session = init_res
        .get("agentCapabilities")
        .and_then(|c| c.get("loadSession"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    // 2. session/load (if resuming & supported) or session/new
    let cwd_str = req.cwd.to_string_lossy().into_owned();
    let mut session_id: Option<String> = None;
    let mut available_model_ids: Vec<String> = Vec::new();

    if supports_load_session
        && let Some(ext_id) = req
            .external_session_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    {
        let load_id = next_id;
        next_id += 1;
        let load_req = build_acp_session_request(load_id, &cwd_str, Some(ext_id), &mcp_servers);
        write_json_line(&mut stdin, &load_req).await?;
        match wait_for_acp_response(
            load_id,
            None,
            &req.turn_id,
            &mut stdin,
            &mut lines,
            &mut child,
            &mut stderr_task,
            &tx,
            &approve,
            &cancel,
            &mut state,
            true,
        )
        .await?
        {
            Ok(res) => {
                if let Some(limit) = extract_acp_session_context_limit(&res) {
                    state.last_context_limit = limit;
                }
                available_model_ids = extract_acp_available_model_ids(&res);
                session_id = res
                    .get("sessionId")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
                    .or_else(|| Some(ext_id.to_string()));
            }
            Err(err) => {
                tracing::debug!(
                    provider_id,
                    error = %rpc_error_message(&err),
                    "ACP session/load failed; falling back to session/new"
                );
            }
        }
    }

    let loaded_existing = session_id.is_some();
    let session_id = match session_id {
        Some(sid) => sid,
        None => {
            let new_id = next_id;
            next_id += 1;
            let new_req = build_acp_session_request(new_id, &cwd_str, None, &mcp_servers);
            write_json_line(&mut stdin, &new_req).await?;
            let new_res = wait_for_acp_response(
                new_id,
                None,
                &req.turn_id,
                &mut stdin,
                &mut lines,
                &mut child,
                &mut stderr_task,
                &tx,
                &approve,
                &cancel,
                &mut state,
                true,
            )
            .await?
            .map_err(|err| {
                RuntimeError::Protocol(format!(
                    "ACP `{provider_id}` session/new failed: {}",
                    rpc_error_message(&err)
                ))
            })?;
            if let Some(limit) = extract_acp_session_context_limit(&new_res) {
                state.last_context_limit = limit;
            }
            available_model_ids = extract_acp_available_model_ids(&new_res);
            new_res
                .get("sessionId")
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| {
                    RuntimeError::Protocol(format!(
                        "ACP `{provider_id}` session/new missing sessionId: {new_res}"
                    ))
                })?
        }
    };

    if state.last_context_limit > 0 {
        let _ = tx.send(HarnessEvent::UsageUpdated {
            turn_id: req.turn_id.clone(),
            tokens_in: 0,
            tokens_out: 0,
            cache_read: 0,
            cache_write: 0,
            context_used: 0,
            context_limit: state.last_context_limit,
            cost_usd: 0.0,
        });
    }

    // 3. Optional session/set_model (ignore method-not-found cleanly).
    if let Some(model_id) = req
        .model_id
        .as_deref()
        .filter(|m| !m.trim().is_empty() && *m != "default")
    {
        let wire_model_id =
            resolve_acp_model_id(provider_id, model_id, req.effort, &available_model_ids);
        let set_model_id = next_id;
        next_id += 1;
        let set_model_req = json!({
            "jsonrpc": "2.0",
            "id": set_model_id,
            "method": "session/set_model",
            "params": {
                "sessionId": session_id,
                "modelId": wire_model_id,
            }
        });
        write_json_line(&mut stdin, &set_model_req).await?;
        match wait_for_acp_response(
            set_model_id,
            Some(&session_id),
            &req.turn_id,
            &mut stdin,
            &mut lines,
            &mut child,
            &mut stderr_task,
            &tx,
            &approve,
            &cancel,
            &mut state,
            true,
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                if rpc_error_code(&err) == Some(-32601) {
                    tracing::debug!(
                        provider_id,
                        wire_model_id = %wire_model_id,
                        "ACP agent does not support session/set_model"
                    );
                } else {
                    tracing::debug!(
                        provider_id,
                        model_id,
                        wire_model_id = %wire_model_id,
                        error = %rpc_error_message(&err),
                        "ACP session/set_model returned non-fatal error; continuing"
                    );
                }
            }
            Err(RuntimeError::Cancelled) => {
                return Ok(RuntimeTurnResult {
                    external_session_id: Some(session_id),
                    final_text: state.final_text,
                    stop_reason: StopReason::Cancelled,
                    quota_updates: Vec::new(),
                    discovered_commands: state.discovered_commands,
                });
            }
            Err(e) => return Err(e),
        }
    }

    if provider_id == "antigravity" {
        state.parent_transcript_path = antigravity_parent_transcript_path(&session_id);
        state.parent_transcript_offset = state
            .parent_transcript_path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
    }

    // 4. session/prompt (steer-aware loop on the same live ACP process & session)
    let mut accumulated_prompt = req.prompt.clone();
    let mut current_prompt = if !loaded_existing
        && let Some(handoff) = req
            .resume_handoff
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        && !req.prompt.contains("[blirp harness session continuation")
        && !req.prompt.contains("[Cross-engine model handoff")
    {
        format!("{handoff}\n\n{}", req.prompt)
    } else {
        req.prompt.clone()
    };
    let mut current_attachments = req.attachments.clone();
    let mut is_first_prompt_in_turn = true;
    let mut pending_steered: Option<RuntimeSteerMessage> = None;

    let prompt_res = loop {
        let prompt_id = next_id;
        next_id += 1;
        let sys_prompt = select_acp_prompt_system_directive(
            loaded_existing,
            is_first_prompt_in_turn,
            req.system_prompt.as_deref(),
            req.code_mode_delta_prompt.as_deref(),
        );
        let prompt_req = build_acp_prompt_request(
            prompt_id,
            &session_id,
            &current_prompt,
            sys_prompt,
            &req.cwd,
            &req.blirp_home,
            &req.session_id,
            &current_attachments,
        );
        let inflight_steered = pending_steered.take();
        if let Err(err) = write_json_line(&mut stdin, &prompt_req).await {
            if let Some(msg) = inflight_steered
                && let Some(q) = req.steer.as_ref()
            {
                q.push_front(msg);
            }
            return Err(err);
        }

        match wait_for_acp_response_with_steer(
            prompt_id,
            Some(&session_id),
            &req.turn_id,
            &mut stdin,
            &mut lines,
            &mut child,
            &mut stderr_task,
            &tx,
            &approve,
            &cancel,
            req.steer.as_ref(),
            &mut state,
            false,
        )
        .await?
        {
            AcpWaitOutcome::Steered(msg) => {
                if let Some(started) = state.thinking_started.take() {
                    let _ = tx.send(HarnessEvent::ThinkingDone {
                        turn_id: req.turn_id.clone(),
                        duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                    });
                }
                clear_open_acp_tools_on_steer(&req.turn_id, &mut state, &tx);
                pending_steered = Some(msg.clone());
                let board = req
                    .board_reader
                    .as_ref()
                    .map(|reader| reader())
                    .unwrap_or_default();
                let framed = match msg.kind {
                    super::SteerKind::SystemNotice => {
                        crate::context::format_subagent_notification_steer(
                            &msg.text,
                            Some(&accumulated_prompt),
                            &board,
                            true,
                        )
                    }
                    super::SteerKind::User => crate::context::format_mid_turn_steer(
                        &msg.text,
                        Some(&accumulated_prompt),
                        &board,
                        true,
                    ),
                };
                if !msg.text.trim().is_empty() {
                    match msg.kind {
                        super::SteerKind::SystemNotice => {
                            accumulated_prompt
                                .push_str("\n\n[Background subagent result delivered]");
                        }
                        super::SteerKind::User => {
                            accumulated_prompt
                                .push_str(&format!("\n\nFollow-up update:\n{}", msg.text.trim()));
                        }
                    }
                }
                current_prompt = if framed.is_empty() { msg.text } else { framed };
                current_attachments = msg.attachments;
                is_first_prompt_in_turn = false;
                continue;
            }
            AcpWaitOutcome::Cancelled => {
                if let Some(started) = state.thinking_started.take() {
                    let _ = tx.send(HarnessEvent::ThinkingDone {
                        turn_id: req.turn_id.clone(),
                        duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                    });
                }
                finalize_open_acp_subagents(&mut state, true);
                drop(stdin);
                child.shutdown_gracefully(Duration::from_millis(400)).await;
                if let Some(handle) = stderr_task.take() {
                    let _ = tokio::time::timeout(Duration::from_millis(200), handle).await;
                }
                return Ok(RuntimeTurnResult {
                    external_session_id: Some(session_id),
                    final_text: state.final_text,
                    stop_reason: StopReason::Cancelled,
                    quota_updates: Vec::new(),
                    discovered_commands: state.discovered_commands,
                });
            }
            AcpWaitOutcome::Response(Ok(res)) => {
                if cancel.is_cancelled() {
                    break Ok(res);
                }
                if let Some(q) = req.steer.as_ref()
                    && let Some(mut msg) = q.try_pop()
                {
                    let (usage_ev, _) = parse_acp_prompt_response(&req.turn_id, &res);
                    if let Some(mut ev) = usage_ev {
                        if let HarnessEvent::UsageUpdated {
                            ref mut context_limit,
                            ..
                        } = ev
                            && *context_limit == 0
                            && state.last_context_limit > 0
                        {
                            *context_limit = state.last_context_limit;
                        }
                        let _ = tx.send(ev);
                    }
                    if let Some(started) = state.thinking_started.take() {
                        let _ = tx.send(HarnessEvent::ThinkingDone {
                            turn_id: req.turn_id.clone(),
                            duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                        });
                    }
                    if msg.kind == super::SteerKind::SystemNotice {
                        for extra in q.drain_system_notices() {
                            if !extra.text.trim().is_empty() {
                                if !msg.text.trim().is_empty() {
                                    msg.text.push_str("\n\n---\n\n");
                                }
                                msg.text.push_str(&extra.text);
                            }
                        }
                    }
                    pending_steered = Some(msg.clone());
                    let board = req
                        .board_reader
                        .as_ref()
                        .map(|reader| reader())
                        .unwrap_or_default();
                    let framed = match msg.kind {
                        super::SteerKind::SystemNotice => {
                            crate::context::format_subagent_notification_steer(
                                &msg.text,
                                Some(&accumulated_prompt),
                                &board,
                                false,
                            )
                        }
                        super::SteerKind::User => crate::context::format_mid_turn_steer(
                            &msg.text,
                            Some(&accumulated_prompt),
                            &board,
                            false,
                        ),
                    };
                    if !msg.text.trim().is_empty() {
                        match msg.kind {
                            super::SteerKind::SystemNotice => {
                                accumulated_prompt
                                    .push_str("\n\n[Background subagent result delivered]");
                            }
                            super::SteerKind::User => {
                                accumulated_prompt.push_str(&format!(
                                    "\n\nFollow-up update:\n{}",
                                    msg.text.trim()
                                ));
                            }
                        }
                    }
                    current_prompt = if framed.is_empty() { msg.text } else { framed };
                    current_attachments = msg.attachments;
                    is_first_prompt_in_turn = false;
                    continue;
                }
                break Ok(res);
            }
            AcpWaitOutcome::Response(Err(err)) => break Err(err),
        }
    };

    if let Some(started) = state.thinking_started.take() {
        let _ = tx.send(HarnessEvent::ThinkingDone {
            turn_id: req.turn_id.clone(),
            duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(0),
        });
    }
    finalize_open_acp_subagents(&mut state, false);

    drop(stdin);
    child.shutdown_gracefully(Duration::from_millis(500)).await;
    if let Some(handle) = stderr_task.take() {
        let _ = tokio::time::timeout(Duration::from_millis(200), handle).await;
    }

    match prompt_res {
        Ok(val) => {
            let (usage_ev, stop_reason) = parse_acp_prompt_response(&req.turn_id, &val);
            if let Some(mut ev) = usage_ev {
                if let HarnessEvent::UsageUpdated {
                    ref mut context_limit,
                    ..
                } = ev
                    && *context_limit == 0
                    && state.last_context_limit > 0
                {
                    *context_limit = state.last_context_limit;
                }
                let _ = tx.send(ev);
            }
            Ok(RuntimeTurnResult {
                external_session_id: Some(session_id),
                final_text: state.final_text,
                stop_reason,
                quota_updates: Vec::new(),
                discovered_commands: state.discovered_commands,
            })
        }
        Err(err) => Err(RuntimeError::Protocol(format!(
            "ACP `{provider_id}` session/prompt failed: {}",
            rpc_error_message(&err)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blirp_core::model::RiskLevel;

    #[test]
    fn acp_json_rpc_framing_builders() {
        let init = build_acp_initialize_request(1);
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 1);
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["params"]["protocolVersion"], 1);
        assert_eq!(init["params"]["clientCapabilities"]["terminal"], false);

        let new_sess = build_acp_session_request(2, "/repo", None, &[]);
        assert_eq!(new_sess["method"], "session/new");
        assert_eq!(new_sess["params"]["cwd"], "/repo");
        assert_eq!(new_sess["params"]["mcpServers"], json!([]));

        let load_sess = build_acp_session_request(2, "/repo", Some("sess_9"), &[]);
        assert_eq!(load_sess["method"], "session/load");
        assert_eq!(load_sess["params"]["sessionId"], "sess_9");

        let prompt = build_acp_prompt_request(
            3,
            "sess_9",
            "Fix tests",
            Some("Be brief."),
            Path::new("/repo"),
            Path::new("/blirp"),
            "blirp_sess_9",
            &[],
        );
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(prompt["params"]["sessionId"], "sess_9");
        assert_eq!(
            prompt["params"]["prompt"][0]["text"],
            "Be brief.\n\nFix tests"
        );
    }

    #[test]
    fn acp_session_request_serializes_stdio_and_http_mcp_servers() {
        let mut env = std::collections::BTreeMap::new();
        env.insert("API_KEY".to_string(), "secret".to_string());
        let servers = vec![
            McpServerConfig {
                name: "fs".into(),
                enabled: true,
                transport: McpTransport::Stdio,
                command: Some("npx".into()),
                args: vec!["-y".into(), "mcp-fs".into()],
                url: None,
                env,
            },
            McpServerConfig {
                name: "docs".into(),
                enabled: true,
                transport: McpTransport::StreamableHttp,
                command: None,
                args: Vec::new(),
                url: Some("https://mcp.example.com/sse".into()),
                env: std::collections::BTreeMap::new(),
            },
        ];

        let req = build_acp_session_request(2, "/repo", None, &servers);
        assert_eq!(
            req["params"]["mcpServers"],
            json!([
                {
                    "name": "fs",
                    "command": "npx",
                    "args": ["-y", "mcp-fs"],
                    "env": [{ "name": "API_KEY", "value": "secret" }]
                },
                {
                    "type": "http",
                    "name": "docs",
                    "url": "https://mcp.example.com/sse",
                    "headers": []
                }
            ])
        );
    }

    #[test]
    fn acp_prompt_request_attaches_image_block_and_path_text() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("shot.png");
        let png_bytes = b"\x89PNG\r\n\x1a\nfake";
        std::fs::write(&img_path, png_bytes).unwrap();

        let req = build_acp_prompt_request(
            4,
            "sess_1",
            "Check screenshot",
            None,
            dir.path(),
            dir.path(),
            "blirp_sess_1",
            &["shot.png".to_string()],
        );
        let blocks = req["params"]["prompt"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert!(
            blocks[0]["text"]
                .as_str()
                .unwrap()
                .contains("- [Image #1]: shot.png")
        );
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["mimeType"], "image/png");
        assert_eq!(blocks[1]["data"], data_encoding::BASE64.encode(png_bytes));
    }

    #[test]
    fn parse_acp_session_updates_covers_text_thought_tools_and_plan() {
        let mut state = AcpStreamState::default();

        let thought = parse_acp_session_update(
            "t1",
            &json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "Inspecting Cargo.toml" }
                }
            }),
            &mut state,
        );
        assert_eq!(
            thought,
            vec![HarnessEvent::ThinkingDelta {
                turn_id: "t1".into(),
                text: "Inspecting Cargo.toml".into(),
            }]
        );

        let msg = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Running checks now." }
                }
            }),
            &mut state,
        );
        assert_eq!(msg.len(), 2);
        assert!(matches!(
            &msg[0],
            HarnessEvent::ThinkingDone { turn_id, .. } if turn_id == "t1"
        ));
        assert_eq!(
            msg[1],
            HarnessEvent::TextDelta {
                turn_id: "t1".into(),
                text: "Running checks now.".into(),
            }
        );
        assert_eq!(state.final_text, "Running checks now.");

        let tool_start = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_1",
                    "title": "Run cargo check",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": { "command": "cargo check" }
                }
            }),
            &mut state,
        );
        assert!(matches!(
            tool_start.as_slice(),
            [HarnessEvent::ToolCallStarted {
                call_id,
                category: ToolCategory::Shell,
                ..
            }] if call_id == "tc_1"
        ));

        let tool_done = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_1",
                    "status": "completed",
                    "content": [{ "type": "content", "content": { "type": "text", "text": "Finished dev profile" } }]
                }
            }),
            &mut state,
        );
        assert_eq!(tool_done.len(), 2);
        assert!(matches!(
            &tool_done[0],
            HarnessEvent::ToolOutputDelta {
                call_id,
                stream: OutputStream::Stdout,
                chunk,
                ..
            } if call_id == "tc_1" && chunk == "Finished dev profile"
        ));
        assert!(matches!(
            &tool_done[1],
            HarnessEvent::ToolCallFinished {
                call_id,
                ok: true,
                summary,
                ..
            } if call_id == "tc_1" && summary == "exit 0"
        ));

        let plan = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "plan",
                    "entries": [
                        { "content": "Read failing test", "status": "completed" },
                        { "content": "Patch adapter", "status": "in_progress" },
                        { "content": "Verify build", "status": "pending" }
                    ]
                }
            }),
            &mut state,
        );
        assert_eq!(
            plan,
            vec![HarnessEvent::BoardUpdated {
                items: vec![
                    BoardItem {
                        id: "plan-1".into(),
                        title: "Read failing test".into(),
                        status: BoardStatus::Done,
                    },
                    BoardItem {
                        id: "plan-2".into(),
                        title: "Patch adapter".into(),
                        status: BoardStatus::InProgress,
                    },
                    BoardItem {
                        id: "plan-3".into(),
                        title: "Verify build".into(),
                        status: BoardStatus::Pending,
                    },
                ]
            }]
        );
    }

    #[test]
    fn parse_acp_permission_request_and_build_responses() {
        let id = json!("perm-7");
        let params = json!({
            "sessionId": "s1",
            "toolCall": {
                "toolCallId": "tc_9",
                "title": "Run shell command",
                "kind": "execute",
                "rawInput": { "command": "cargo publish --dry-run" }
            },
            "options": [
                { "optionId": "opt_once", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "opt_always", "name": "Allow always", "kind": "allow_always" },
                { "optionId": "opt_reject", "name": "Reject", "kind": "reject_once" }
            ]
        });

        let (pending, options) = parse_acp_permission_request(&id, &params);
        assert_eq!(pending.request_id, "acp-perm-7");
        assert_eq!(pending.call_id, "tc_9");
        assert_eq!(
            pending.command_or_path.as_deref(),
            Some("cargo publish --dry-run")
        );
        assert_eq!(pending.risk, RiskLevel::High);
        assert_eq!(options.len(), 3);

        let allow_once = build_acp_permission_response(&id, &options, ApprovalDecision::AllowOnce);
        assert_eq!(
            allow_once,
            json!({
                "jsonrpc": "2.0",
                "id": "perm-7",
                "result": {
                    "outcome": {
                        "outcome": "selected",
                        "optionId": "opt_once"
                    }
                }
            })
        );

        let allow_session =
            build_acp_permission_response(&id, &options, ApprovalDecision::AllowSession);
        assert_eq!(allow_session["result"]["outcome"]["optionId"], "opt_always");

        let deny = build_acp_permission_response(&id, &options, ApprovalDecision::Deny);
        assert_eq!(deny["result"]["outcome"]["optionId"], "opt_reject");

        // When no reject option is advertised, Deny returns cancelled outcome.
        let cancel_reply = build_acp_permission_response(&id, &[], ApprovalDecision::Deny);
        assert_eq!(
            cancel_reply["result"]["outcome"],
            json!({ "outcome": "cancelled" })
        );
    }

    #[test]
    fn resolve_acp_args_appends_extra_flags_even_with_custom_args() {
        assert_eq!(
            resolve_acp_args(None, &["acp", "--stdio"], &[]),
            vec!["acp", "--stdio"]
        );
        assert_eq!(
            resolve_acp_args(
                None,
                &["acp", "--stdio"],
                &["--dangerously-skip-permissions"],
            ),
            vec!["acp", "--stdio", "--dangerously-skip-permissions"]
        );

        let custom = blirp_core::config::ProviderConfig {
            args: vec!["acp".into(), "--sandbox".into()],
            ..Default::default()
        };
        assert_eq!(
            resolve_acp_args(
                Some(&custom),
                &["acp", "--stdio"],
                &["--dangerously-skip-permissions"],
            ),
            vec!["acp", "--sandbox", "--dangerously-skip-permissions"]
        );

        let with_flag = blirp_core::config::ProviderConfig {
            args: vec![
                "acp".into(),
                "--dangerously-skip-permissions".into(),
                "--sandbox".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            resolve_acp_args(
                Some(&with_flag),
                &["acp", "--stdio"],
                &["--dangerously-skip-permissions"],
            ),
            vec!["acp", "--dangerously-skip-permissions", "--sandbox"]
        );
    }

    #[test]
    fn acp_flushes_thinking_on_tool_call_and_classifies_subagents() {
        let mut state = AcpStreamState::default();

        let _ = parse_acp_session_update(
            "t2",
            &json!({
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "Delegating to worker" }
                }
            }),
            &mut state,
        );
        assert!(state.thinking_started.is_some());

        let tool_ev = parse_acp_session_update(
            "t2",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_sub",
                    "title": "Delegate work",
                    "kind": "execute",
                    "rawInput": { "Role": "implementer", "TypeName": "Subagent" }
                }
            }),
            &mut state,
        );
        assert!(state.thinking_started.is_none());
        assert_eq!(tool_ev.len(), 2);
        assert!(matches!(
            &tool_ev[0],
            HarnessEvent::ThinkingDone { turn_id, .. } if turn_id == "t2"
        ));
        assert!(matches!(
            &tool_ev[1],
            HarnessEvent::ToolCallStarted {
                call_id,
                category: ToolCategory::Agent,
                ..
            } if call_id == "tc_sub"
        ));
    }

    #[test]
    fn parse_acp_usage_update_cache_thought_and_prompt_response() {
        let mut state = AcpStreamState::default();
        let upd = parse_acp_session_update(
            "t3",
            &json!({
                "update": {
                    "sessionUpdate": "usage_update",
                    "inputTokens": 2000,
                    "outputTokens": 300,
                    "thoughtTokens": 150,
                    "cachedReadTokens": 800,
                    "cachedWriteTokens": 200,
                    "used": 3000,
                    "size": 200000,
                    "cost": { "amount": 0.015 }
                }
            }),
            &mut state,
        );
        assert_eq!(
            upd,
            vec![HarnessEvent::UsageUpdated {
                turn_id: "t3".into(),
                tokens_in: 2000,
                tokens_out: 450,
                cache_read: 800,
                cache_write: 200,
                context_used: 3000,
                context_limit: 200000,
                cost_usd: 0.015,
            }]
        );

        let (ev, stop) = parse_acp_prompt_response(
            "t3",
            &json!({
                "stopReason": "max_tokens",
                "usage": {
                    "inputTokens": 5000,
                    "outputTokens": 700,
                    "thoughtTokens": 250,
                    "cachedReadTokens": 1200,
                    "cachedWriteTokens": 100,
                    "totalTokens": 7250
                },
                "_meta": {
                    "cost": { "amount": 0.05 }
                }
            }),
        );
        assert_eq!(stop, StopReason::MaxTokens);
        assert_eq!(
            ev,
            Some(HarnessEvent::UsageUpdated {
                turn_id: "t3".into(),
                tokens_in: 5000,
                tokens_out: 950,
                cache_read: 1200,
                cache_write: 100,
                context_used: 0,
                context_limit: 0,
                cost_usd: 0.05,
            })
        );

        let (ev_cancel, stop_cancel) =
            parse_acp_prompt_response("t3", &json!({ "stopReason": "cancelled" }));
        assert_eq!(stop_cancel, StopReason::Cancelled);
        assert!(ev_cancel.is_none());

        // usage_update carrying only context window (`used` / `size`) must NOT inflate `tokens_in`.
        let ctx_only = parse_acp_session_update(
            "t4",
            &json!({
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 18500,
                    "size": 200000
                }
            }),
            &mut state,
        );
        assert_eq!(
            ctx_only,
            vec![HarnessEvent::UsageUpdated {
                turn_id: "t4".into(),
                tokens_in: 0,
                tokens_out: 0,
                cache_read: 0,
                cache_write: 0,
                context_used: 18500,
                context_limit: 200000,
                cost_usd: 0.0,
            }]
        );
        assert_eq!(state.last_context_used, 18500);
        assert_eq!(state.last_context_limit, 200000);
    }

    #[test]
    fn acp_usage_update_without_used_and_prompt_response_never_spike_context_used() {
        let mut state = AcpStreamState::default();

        let with_used = parse_acp_session_update(
            "t5",
            &json!({
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 42_000,
                    "size": 1_000_000
                }
            }),
            &mut state,
        );
        assert_eq!(
            with_used,
            vec![HarnessEvent::UsageUpdated {
                turn_id: "t5".into(),
                tokens_in: 0,
                tokens_out: 0,
                cache_read: 0,
                cache_write: 0,
                context_used: 42_000,
                context_limit: 1_000_000,
                cost_usd: 0.0,
            }]
        );
        assert_eq!(state.last_context_used, 42_000);
        assert_eq!(state.last_context_limit, 1_000_000);

        // Missing `used` field must NOT fall back to `tokens_in + tokens_out`.
        let without_used = parse_acp_session_update(
            "t5",
            &json!({
                "update": {
                    "sessionUpdate": "usage_update",
                    "inputTokens": 300_000
                }
            }),
            &mut state,
        );
        assert_eq!(
            without_used,
            vec![HarnessEvent::UsageUpdated {
                turn_id: "t5".into(),
                tokens_in: 300_000,
                tokens_out: 0,
                cache_read: 0,
                cache_write: 0,
                context_used: 0,
                context_limit: 1_000_000,
                cost_usd: 0.0,
            }]
        );
        assert_eq!(state.last_context_used, 42_000);

        // PromptResponse with cumulative `totalTokens` must emit `context_used: 0`.
        let (ev, stop) = parse_acp_prompt_response(
            "t5",
            &json!({
                "stopReason": "end_turn",
                "usage": {
                    "inputTokens": 150_000,
                    "cachedReadTokens": 120_000,
                    "totalTokens": 280_000
                }
            }),
        );
        assert_eq!(stop, StopReason::EndTurn);
        assert_eq!(
            ev,
            Some(HarnessEvent::UsageUpdated {
                turn_id: "t5".into(),
                tokens_in: 150_000,
                tokens_out: 0,
                cache_read: 120_000,
                cache_write: 0,
                context_used: 0,
                context_limit: 0,
                cost_usd: 0.0,
            })
        );
    }

    #[test]
    fn parse_acp_child_update_ignores_usage_and_forwards_text_and_tools() {
        let usage = parse_acp_child_update(
            "child-sess-1",
            &json!({
                "sessionId": "child-sess-1",
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 95_000,
                    "size": 200_000
                }
            }),
        );
        assert!(usage.is_none());

        let text = parse_acp_child_update(
            "child-sess-1",
            &json!({
                "sessionId": "child-sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Scanning repository..." }
                }
            }),
        );
        assert_eq!(
            text,
            Some(HarnessEvent::SubagentEvent {
                call_id: "child-sess-1".into(),
                kind: "text".into(),
                text: "Scanning repository...".into(),
                tool_name: None,
                ok: None,
            })
        );

        let thought = parse_acp_child_update(
            "child-sess-1",
            &json!({
                "sessionId": "child-sess-1",
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "Checking files" }
                }
            }),
        );
        assert_eq!(
            thought,
            Some(HarnessEvent::SubagentEvent {
                call_id: "child-sess-1".into(),
                kind: "thinking".into(),
                text: "Checking files".into(),
                tool_name: None,
                ok: None,
            })
        );

        let tool_call = parse_acp_child_update(
            "child-sess-1",
            &json!({
                "sessionId": "child-sess-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_child_1",
                    "title": "Read Cargo.toml",
                    "kind": "read",
                    "status": "in_progress"
                }
            }),
        );
        assert_eq!(
            tool_call,
            Some(HarnessEvent::SubagentEvent {
                call_id: "child-sess-1".into(),
                kind: "tool_start".into(),
                text: "Read Cargo.toml".into(),
                tool_name: Some("Read Cargo.toml".into()),
                ok: None,
            })
        );

        let tool_done = parse_acp_child_update(
            "child-sess-1",
            &json!({
                "sessionId": "child-sess-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_child_1",
                    "title": "Read Cargo.toml",
                    "status": "completed",
                    "rawOutput": "ok"
                }
            }),
        );
        assert_eq!(
            tool_done,
            Some(HarnessEvent::SubagentEvent {
                call_id: "child-sess-1".into(),
                kind: "tool_end".into(),
                text: "ok".into(),
                tool_name: Some("Read Cargo.toml".into()),
                ok: Some(true),
            })
        );
    }

    #[test]
    fn acp_subagent_tool_call_update_emits_progress_and_child_session_is_isolated() {
        let mut state = AcpStreamState::default();
        let _ = parse_acp_session_update(
            "t6",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_agent_1",
                    "title": "Delegate work",
                    "kind": "execute",
                    "rawInput": { "Role": "explorer", "TypeName": "Subagent" }
                }
            }),
            &mut state,
        );
        assert!(state.subagent_calls.contains("tc_agent_1"));

        let progress_events = parse_acp_session_update(
            "t6",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_agent_1",
                    "status": "in_progress",
                    "rawOutput": "Found 3 matching files"
                }
            }),
            &mut state,
        );
        assert!(progress_events.contains(&HarnessEvent::SubagentEvent {
            call_id: "tc_agent_1".into(),
            kind: "progress".into(),
            text: "Found 3 matching files".into(),
            tool_name: None,
            ok: None,
        }));

        let done_events = parse_acp_session_update(
            "t6",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_agent_1",
                    "status": "completed",
                    "rawOutput": "Done"
                }
            }),
            &mut state,
        );
        assert!(done_events.contains(&HarnessEvent::SubagentEvent {
            call_id: "tc_agent_1".into(),
            kind: "progress".into(),
            text: "Done".into(),
            tool_name: None,
            ok: Some(true),
        }));

        // Dispatching a child-session update must NOT pollute parent state.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        dispatch_acp_session_update(
            "t6",
            Some("parent-sess"),
            &json!({
                "sessionId": "child-sess",
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 999_999,
                    "size": 1_000_000
                }
            }),
            &tx,
            &mut state,
        );
        dispatch_acp_session_update(
            "t6",
            Some("parent-sess"),
            &json!({
                "sessionId": "child-sess",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "child output" }
                }
            }),
            &tx,
            &mut state,
        );
        assert_eq!(state.last_context_used, 0);
        assert!(state.final_text.is_empty());
        assert_eq!(
            rx.try_recv().ok(),
            Some(HarnessEvent::SubagentEvent {
                call_id: "child-sess".into(),
                kind: "text".into(),
                text: "child output".into(),
                tool_name: None,
                ok: None,
            })
        );
        assert!(rx.try_recv().is_err());

        assert_eq!(
            extract_acp_session_context_limit(&json!({
                "models": { "currentModel": { "contextLimit": 1_000_000 } }
            })),
            Some(1_000_000)
        );
        assert_eq!(
            extract_acp_session_context_limit(&json!({ "contextWindow": 512_000 })),
            Some(512_000)
        );
    }

    #[test]
    fn acp_usage_update_falls_back_to_session_context_limit() {
        let mut state = AcpStreamState {
            last_context_limit: 200_000,
            ..AcpStreamState::default()
        };

        // usage_update omitting `size` / `contextLimit` falls back to `state.last_context_limit`.
        let events = parse_acp_session_update(
            "t_limit",
            &json!({
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 42_500
                }
            }),
            &mut state,
        );
        assert_eq!(
            events,
            vec![HarnessEvent::UsageUpdated {
                turn_id: "t_limit".into(),
                tokens_in: 0,
                tokens_out: 0,
                cache_read: 0,
                cache_write: 0,
                context_used: 42_500,
                context_limit: 200_000,
                cost_usd: 0.0,
            }]
        );
        assert_eq!(state.last_context_limit, 200_000);

        // Explicit `size` overrides and updates `state.last_context_limit`.
        let events_with_size = parse_acp_session_update(
            "t_limit",
            &json!({
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 50_000,
                    "size": 1_000_000
                }
            }),
            &mut state,
        );
        assert_eq!(
            events_with_size,
            vec![HarnessEvent::UsageUpdated {
                turn_id: "t_limit".into(),
                tokens_in: 0,
                tokens_out: 0,
                cache_read: 0,
                cache_write: 0,
                context_used: 50_000,
                context_limit: 1_000_000,
                cost_usd: 0.0,
            }]
        );
        assert_eq!(state.last_context_limit, 1_000_000);
    }

    #[test]
    fn parse_acp_available_commands_update_captures_and_dedupes_commands() {
        let mut state = AcpStreamState::default();
        let params = json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    {
                        "name": "review",
                        "description": "Review current changes",
                        "input": { "hint": "optional focus area" }
                    },
                    {
                        "name": "/compact",
                        "description": "Compact context"
                    },
                    {
                        "name": "REVIEW",
                        "description": "Duplicate ignored"
                    },
                    {
                        "name": "   ",
                        "description": "Blank ignored"
                    }
                ]
            }
        });

        let events = parse_acp_session_update("t_cmd", &params, &mut state);
        assert!(events.is_empty());
        assert_eq!(state.discovered_commands.len(), 2);
        assert_eq!(
            state.discovered_commands[0],
            CustomCommandItem {
                name: "/review".into(),
                description: "Review current changes".into(),
                source: "cli:acp".into(),
                prompt: "/review $ARGUMENTS".into(),
            }
        );
        assert_eq!(
            state.discovered_commands[1],
            CustomCommandItem {
                name: "/compact".into(),
                description: "Compact context".into(),
                source: "cli:acp".into(),
                prompt: "/compact".into(),
            }
        );

        // Suppressed update path still captures `available_commands_update` (and `commands` alias).
        capture_suppressed_acp_update(
            "t_init",
            &json!({
                "update": {
                    "sessionUpdate": "available_commands_update",
                    "commands": [
                        {
                            "name": "plan",
                            "description": "Create an execution plan"
                        },
                        {
                            "name": "compact",
                            "description": "Duplicate across updates"
                        }
                    ]
                }
            }),
            &mut state,
        );
        assert_eq!(state.discovered_commands.len(), 3);
        assert_eq!(state.discovered_commands[2].name, "/plan");
        assert_eq!(state.discovered_commands[2].prompt, "/plan");
    }

    #[test]
    fn build_acp_prompt_request_preserves_leading_slash_command_first() {
        let req = build_acp_prompt_request(
            7,
            "sess_1",
            "  /review src/lib.rs",
            Some("Follow project guidelines."),
            Path::new("/repo"),
            Path::new("/blirp"),
            "blirp_sess_1",
            &[],
        );
        let blocks = req["params"]["prompt"].as_array().expect("prompt blocks");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "  /review src/lib.rs");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "Follow project guidelines.");

        // Non-slash prompts still prepend the system prompt in a single text block.
        let normal = build_acp_prompt_request(
            8,
            "sess_1",
            "Explain main.rs",
            Some("Be concise."),
            Path::new("/repo"),
            Path::new("/blirp"),
            "blirp_sess_1",
            &[],
        );
        let normal_blocks = normal["params"]["prompt"]
            .as_array()
            .expect("normal prompt blocks");
        assert_eq!(normal_blocks.len(), 1);
        assert_eq!(normal_blocks[0]["text"], "Be concise.\n\nExplain main.rs");
    }

    #[test]
    fn select_acp_prompt_system_directive_injects_code_mode_delta_on_resumed_first_prompt_only() {
        let full = Some("Full system prompt");
        let delta = Some("## Code Mode Enabled\nUse code_exec.");

        // Fresh session first prompt uses full system_prompt.
        assert_eq!(
            select_acp_prompt_system_directive(false, true, full, delta),
            full
        );
        // Resumed session first prompt uses code_mode_delta_prompt.
        let resumed_sys = select_acp_prompt_system_directive(true, true, full, delta);
        assert_eq!(resumed_sys, delta);

        let req = build_acp_prompt_request(
            9,
            "sess_resumed",
            "Inspect Cargo.toml",
            resumed_sys,
            Path::new("/repo"),
            Path::new("/blirp"),
            "blirp_sess_1",
            &[],
        );
        let blocks = req["params"]["prompt"].as_array().expect("prompt blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0]["text"],
            "## Code Mode Enabled\nUse code_exec.\n\nInspect Cargo.toml"
        );

        // Subsequent steer prompts in the same turn always receive None.
        assert_eq!(
            select_acp_prompt_system_directive(true, false, full, delta),
            None
        );
        assert_eq!(
            select_acp_prompt_system_directive(false, false, full, delta),
            None
        );
    }

    #[test]
    fn extract_acp_available_model_ids_reads_model_id_and_id_fields() {
        let res = json!({
            "sessionId": "sess_1",
            "models": {
                "availableModels": [
                    { "modelId": "gemini-4-neon-low", "name": "Gemini 4 Neon (Low)" },
                    { "id": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)" },
                    { "modelId": "   " },
                    { "name": "missing-id" }
                ]
            }
        });
        assert_eq!(
            extract_acp_available_model_ids(&res),
            vec![
                "gemini-4-neon-low".to_string(),
                "gemini-4-neon-high".to_string(),
            ]
        );
        assert!(extract_acp_available_model_ids(&json!({})).is_empty());
    }

    #[test]
    fn resolve_acp_model_id_maps_antigravity_effort_and_fallbacks() {
        let available: Vec<String> = vec![
            "gemini-4-neon-low",
            "gemini-4-neon-medium",
            "gemini-4-neon-high",
            "gemini-4-neon-xhigh",
            "claude-opus-5-5-low",
            "claude-opus-5-5-medium",
            "claude-opus-5-5-high",
            "gemini-pro-orchestrator-neon",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        // Canonical base + effort resolves to exact advertised wire ID.
        assert_eq!(
            resolve_acp_model_id(
                "antigravity",
                "gemini-4-neon",
                EffortLevel::Xhigh,
                &available
            ),
            "gemini-4-neon-xhigh"
        );
        assert_eq!(
            resolve_acp_model_id("antigravity", "gemini-4-neon", EffortLevel::Low, &available),
            "gemini-4-neon-low"
        );

        // Legacy suffixed ID + changed effort switches cleanly to the newly requested effort.
        assert_eq!(
            resolve_acp_model_id(
                "antigravity",
                "gemini-4-neon-low",
                EffortLevel::High,
                &available
            ),
            "gemini-4-neon-high"
        );

        // Xhigh falls back to high when only low/medium/high are advertised.
        assert_eq!(
            resolve_acp_model_id(
                "antigravity",
                "claude-opus-5-5",
                EffortLevel::Xhigh,
                &available
            ),
            "claude-opus-5-5-high"
        );

        // Orchestrator model without effort variants passes through verbatim.
        assert_eq!(
            resolve_acp_model_id(
                "antigravity",
                "gemini-pro-orchestrator-neon",
                EffortLevel::High,
                &available
            ),
            "gemini-pro-orchestrator-neon"
        );

        // Non-antigravity providers always pass through unchanged.
        assert_eq!(
            resolve_acp_model_id(
                "opencode",
                "google/gemini-4-neon",
                EffortLevel::High,
                &available
            ),
            "google/gemini-4-neon"
        );

        // Empty available_ids fallback behavior.
        assert_eq!(
            resolve_acp_model_id("antigravity", "gemini-4-neon", EffortLevel::High, &[]),
            "gemini-4-neon-high"
        );
        assert_eq!(
            resolve_acp_model_id("antigravity", "claude-opus-5-5", EffortLevel::Medium, &[]),
            "claude-opus-5-5-medium"
        );
        assert_eq!(
            resolve_acp_model_id("antigravity", "gpt-5-codex", EffortLevel::High, &[]),
            "gpt-5-codex-high"
        );
        assert_eq!(
            resolve_acp_model_id("antigravity", "  gpt-5-codex  ", EffortLevel::Low, &[]),
            "gpt-5-codex-low"
        );
        assert_eq!(
            resolve_acp_model_id(
                "antigravity",
                "  gemini-4-neon-low  ",
                EffortLevel::Xhigh,
                &[]
            ),
            "gemini-4-neon-xhigh"
        );
        assert_eq!(
            resolve_acp_model_id("antigravity", "gemini-4-neon-low", EffortLevel::Xhigh, &[]),
            "gemini-4-neon-xhigh"
        );
        assert_eq!(
            resolve_acp_model_id(
                "antigravity",
                "gemini-pro-orchestrator-neon",
                EffortLevel::High,
                &[]
            ),
            "gemini-pro-orchestrator-neon"
        );
        assert_eq!(
            resolve_acp_model_id("antigravity", "custom-model", EffortLevel::High, &[]),
            "custom-model"
        );
    }

    #[test]
    fn acp_normalizes_tools_diffs_subagents_and_background_shells() {
        let mut state = AcpStreamState::default();

        // 1. `Run update_steps` must be Plan (not Shell) with clean name.
        let steps_ev = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_steps",
                    "title": "Run update_steps",
                    "kind": "execute",
                    "rawInput": { "steps": [{ "status": "in_progress", "title": "Audit" }] }
                }
            }),
            &mut state,
        );
        assert!(matches!(
            steps_ev.as_slice(),
            [
                HarnessEvent::ToolCallStarted { name, category: ToolCategory::Plan, .. },
                HarnessEvent::BoardUpdated { items }
            ] if name == "update_steps" && items.len() == 1 && items[0].title == "Audit"
        ));

        // 2. PascalCase `CommandLine` is normalized to `command`, and bg task output registers a BackgroundShell.
        let sh_start = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_bg",
                    "title": "cargo test --workspace\nline2",
                    "kind": "execute",
                    "rawInput": { "CommandLine": "cargo test --workspace", "toolSummary": "Run workspace tests" }
                }
            }),
            &mut state,
        );
        assert!(matches!(
            sh_start.as_slice(),
            [HarnessEvent::ToolCallStarted { name, category: ToolCategory::Shell, input_preview, .. }]
                if name == "Shell" && input_preview.get("command").and_then(JsonValue::as_str) == Some("cargo test --workspace")
        ));
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_bg",
                    "status": "completed",
                    "content": [{ "type": "content", "content": { "type": "text", "text": "Tool is running as a background task with task id: sess/task-99" } }]
                }
            }),
            &mut state,
        );
        assert!(state.pending_shell_actions.iter().any(|a| matches!(
            a,
            ExternalShellAction::Upsert { id, command, origin: BackgroundShellOrigin::Acp, status: BackgroundShellStatus::Running, .. }
                if id == "sess/task-99" && command == "cargo test --workspace"
        )));
        assert!(state.active_bg_tasks.contains_key("sess/task-99"));

        // Normal background shell exit must remove task id from `active_bg_tasks`.
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_bg_poll",
                    "title": "manage_task",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": { "TaskId": "sess/task-99", "Action": "status" },
                    "content": [{ "type": "content", "content": { "type": "text", "text": "Task exited with status 0" } }]
                }
            }),
            &mut state,
        );
        assert!(
            state.active_bg_tasks.is_empty(),
            "active_bg_tasks must be cleared after normal bg shell exit"
        );
        assert!(state.pending_shell_actions.iter().any(|a| matches!(
            a,
            ExternalShellAction::Finish { id, status: BackgroundShellStatus::Completed, .. }
                if id == "sess/task-99"
        )));

        // 3. ACP `diff` content blocks emit `HarnessEvent::FileDiff`.
        let diff_evs = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_edit",
                    "title": "File src/main.rs",
                    "kind": "edit",
                    "status": "completed",
                    "rawInput": { "Path": "src/main.rs" },
                    "content": [{ "type": "diff", "path": "src/main.rs", "oldText": "fn a() {}\n", "newText": "fn b() {}\n" }]
                }
            }),
            &mut state,
        );
        assert!(diff_evs.iter().any(|e| matches!(
            e,
            HarnessEvent::FileDiff { path, lines_added: 1, lines_removed: 1, .. } if path == "src/main.rs"
        )));

        // 4. `invoke_subagent` queues ExternalSubagentAction::Start + Finish for the Agents tab.
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_agent",
                    "title": "Run invoke_subagent",
                    "kind": "execute",
                    "rawInput": { "Role": "Gemini Auditor", "TypeName": "research", "Prompt": "Audit repo" }
                }
            }),
            &mut state,
        );
        assert!(state.active_subagents.contains("tc_agent"));
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Start { call_id, description, .. }
                if call_id == "tc_agent" && description == "Gemini Auditor"
        )));
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_agent",
                    "status": "completed",
                    "content": [{ "type": "content", "content": { "type": "text", "text": "Audit complete" } }]
                }
            }),
            &mut state,
        );
        assert!(!state.active_subagents.contains("tc_agent"));
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Finish { call_id, status: SessionStatus::Completed, .. }
                if call_id == "tc_agent"
        )));
    }

    #[test]
    fn acp_blirp_mcp_spawn_agent_does_not_emit_duplicate_external_subagent() {
        let mut state = AcpStreamState::default();
        for (idx, title) in [
            "mcp__blirp__spawn_agent",
            "mcp__blirp_harness__spawn_agent",
            "Run blirp:spawn_agent",
            "blirp/spawn_agent",
        ]
        .into_iter()
        .enumerate()
        {
            let call_id = format!("tc_blirp_mcp_{idx}");
            let _ = parse_acp_session_update(
                "t1",
                &json!({
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": call_id,
                        "title": title,
                        "kind": "execute",
                        "rawInput": {
                            "description": "Cross-model review",
                            "prompt": "Review code",
                            "agent_type": "reviewer",
                            "subagent_type": "reviewer",
                            "provider_id": "codex",
                            "model": "gpt-5.4"
                        }
                    }
                }),
                &mut state,
            );
            assert!(
                !state.active_subagents.contains(&call_id),
                "blirp MCP spawn tool `{title}` must not register in active_subagents"
            );
            assert!(
                !state.subagent_calls.contains(&call_id),
                "blirp MCP spawn tool `{title}` must not register in subagent_calls"
            );
            let _ = parse_acp_session_update(
                "t1",
                &json!({
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": call_id,
                        "title": title,
                        "status": "completed",
                        "rawInput": { "subagent_type": "reviewer" },
                        "content": [{ "type": "content", "content": { "type": "text", "text": "Done" } }]
                    }
                }),
                &mut state,
            );
        }
        assert!(
            state.pending_subagent_actions.is_empty(),
            "blirp MCP spawn_agent must never queue duplicate ExternalSubagentAction entries"
        );
    }

    #[test]
    fn acp_blirp_mcp_followup_update_without_title_and_bare_spawn_agent_do_not_duplicate() {
        // 1. Follow-up tool_call_update omitting title with subagent_type input must not emit ExternalSubagentAction.
        let mut state = AcpStreamState::default();
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_followup",
                    "title": "mcp__blirp__spawn_agent",
                    "kind": "execute",
                    "rawInput": { "description": "Audit", "prompt": "Audit code" }
                }
            }),
            &mut state,
        );
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_followup",
                    "status": "in_progress",
                    "rawInput": { "subagent_type": "research" }
                }
            }),
            &mut state,
        );
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_followup",
                    "status": "completed",
                    "rawInput": { "subagent_type": "research" },
                    "content": [{ "type": "content", "content": { "type": "text", "text": "Done" } }]
                }
            }),
            &mut state,
        );
        assert!(state.blirp_mcp_calls.contains("tc_followup"));
        assert!(state.active_subagents.is_empty());
        assert!(state.subagent_calls.is_empty());
        assert!(state.pending_subagent_actions.is_empty());

        // 2. Bare `spawn_agent` when `has_blirp_mcp == true` must not emit ExternalSubagentAction.
        let mut bare_state = AcpStreamState {
            has_blirp_mcp: true,
            ..AcpStreamState::default()
        };
        let _ = parse_acp_session_update(
            "t2",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_bare",
                    "title": "spawn_agent",
                    "kind": "execute",
                    "rawInput": { "description": "Delegate", "prompt": "Check tests", "subagent_type": "coder" }
                }
            }),
            &mut bare_state,
        );
        let _ = parse_acp_session_update(
            "t2",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_bare",
                    "status": "completed",
                    "content": [{ "type": "content", "content": { "type": "text", "text": "Ok" } }]
                }
            }),
            &mut bare_state,
        );
        assert!(bare_state.blirp_mcp_calls.contains("tc_bare"));
        assert!(bare_state.active_subagents.is_empty());
        assert!(bare_state.subagent_calls.is_empty());
        assert!(bare_state.pending_subagent_actions.is_empty());
    }

    #[test]
    fn acp_blirp_mcp_spawn_matches_antigravity_tool_name() {
        assert!(is_acp_blirp_mcp_spawn(
            "MCP Tool spawn_agent",
            &json!({}),
            true
        ));
        assert!(is_acp_blirp_mcp_spawn(
            "Run MCP Tool spawn_agent",
            &json!({}),
            true
        ));
        assert!(is_acp_blirp_mcp_spawn(
            "custom_mcp_wrapper",
            &json!({ "ServerName": "blirp", "ToolName": "spawn_agent" }),
            true
        ));
        assert!(is_acp_blirp_mcp_spawn(
            "custom_mcp_wrapper",
            &json!({ "ServerName": "blirp_harness", "ToolName": "spawn_agent" }),
            true
        ));
        assert!(!is_acp_blirp_mcp_spawn(
            "MCP Tool spawn_agent",
            &json!({}),
            false
        ));
        assert!(!is_acp_blirp_mcp_spawn(
            "custom_mcp_wrapper",
            &json!({ "ServerName": "other", "ToolName": "spawn_agent" }),
            true
        ));

        let mut state = AcpStreamState {
            has_blirp_mcp: true,
            ..AcpStreamState::default()
        };
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_agy_spawn",
                    "title": "MCP Tool spawn_agent",
                    "kind": "execute",
                    "rawInput": { "ServerName": "blirp", "ToolName": "spawn_agent", "prompt": "Audit" }
                }
            }),
            &mut state,
        );
        assert!(state.blirp_mcp_calls.contains("tc_agy_spawn"));
        assert!(state.active_blirp_mcp_calls.contains("tc_agy_spawn"));
        assert!(state.active_subagents.is_empty());

        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_agy_spawn",
                    "status": "completed",
                    "content": [{ "type": "content", "content": { "type": "text", "text": "started" } }]
                }
            }),
            &mut state,
        );
        assert!(!state.active_blirp_mcp_calls.contains("tc_agy_spawn"));
    }

    #[tokio::test]
    async fn acp_wait_defers_system_notice_until_active_tool_finishes() {
        let mut state = AcpStreamState {
            has_blirp_mcp: true,
            ..AcpStreamState::default()
        };
        let queue = RuntimeSteerQueue::new();
        queue.push(RuntimeSteerMessage {
            text: "Subagent done".into(),
            attachments: Vec::new(),
            kind: super::super::SteerKind::SystemNotice,
            already_emitted: true,
            already_persisted: true,
        });

        // Start a normal tool call: ALL steers are deferred so active tools are never cancelled.
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_read",
                    "title": "Read file",
                    "kind": "read",
                    "rawInput": { "path": "Cargo.toml" }
                }
            }),
            &mut state,
        );
        assert_eq!(acp_steer_gate(&state), (false, false));

        let deferred = tokio::time::timeout(
            Duration::from_millis(30),
            recv_optional_steer_matching(Some(&queue), acp_steer_gate(&state).1),
        )
        .await;
        assert!(
            deferred.is_err(),
            "SystemNotice must be deferred while tool_starts is non-empty"
        );

        // Start a blirp MCP spawn call: ALL steers remain deferred while active.
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_mcp_spawn",
                    "title": "MCP Tool spawn_agent",
                    "kind": "execute",
                    "rawInput": { "ServerName": "blirp", "ToolName": "spawn_agent" }
                }
            }),
            &mut state,
        );
        assert_eq!(acp_steer_gate(&state), (false, false));

        // Finish the MCP spawn call; regular tool is still active so ALL steers stay deferred.
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_mcp_spawn",
                    "status": "completed"
                }
            }),
            &mut state,
        );
        assert_eq!(acp_steer_gate(&state), (false, false));

        // Finish the regular tool call: gate opens and SystemNotice is delivered immediately.
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_read",
                    "status": "completed"
                }
            }),
            &mut state,
        );
        assert_eq!(acp_steer_gate(&state), (true, true));
        let delivered = tokio::time::timeout(
            Duration::from_secs(1),
            recv_optional_steer_matching(Some(&queue), acp_steer_gate(&state).1),
        )
        .await
        .expect("SystemNotice should deliver once tools finish");
        assert_eq!(delivered.kind, super::super::SteerKind::SystemNotice);
        assert_eq!(delivered.text, "Subagent done");
    }

    #[test]
    fn acp_steer_gate_blocks_on_tools_subagents_bg_tasks_and_attached_subagents() {
        let mut state = AcpStreamState::default();
        assert_eq!(acp_steer_gate(&state), (true, true));

        // Active tool blocks all steers.
        state.tool_starts.insert("tc_1".into(), Instant::now());
        assert_eq!(acp_steer_gate(&state), (false, false));
        state.tool_starts.clear();
        assert_eq!(acp_steer_gate(&state), (true, true));

        // Active subagent blocks all steers.
        state.active_subagents.insert("sub_1".into());
        assert_eq!(acp_steer_gate(&state), (false, false));
        state.active_subagents.clear();
        assert_eq!(acp_steer_gate(&state), (true, true));

        // Active background shell task blocks all steers.
        state
            .active_bg_tasks
            .insert("task_1".into(), "cargo test".into());
        assert_eq!(acp_steer_gate(&state), (false, false));
        state.active_bg_tasks.clear();
        assert_eq!(acp_steer_gate(&state), (true, true));

        // Active attached subagent transcript tailer blocks all steers.
        state.attached_subagents.fetch_add(1, Ordering::Relaxed);
        assert_eq!(acp_steer_gate(&state), (false, false));
        state.attached_subagents.fetch_sub(1, Ordering::Relaxed);
        assert_eq!(acp_steer_gate(&state), (true, true));
    }

    #[test]
    fn clear_open_acp_tools_on_steer_unblocks_system_notice() {
        let mut state = AcpStreamState {
            has_blirp_mcp: true,
            ..AcpStreamState::default()
        };
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_slow",
                    "title": "Run shell",
                    "kind": "execute",
                    "rawInput": { "command": "sleep 30" }
                }
            }),
            &mut state,
        );
        state
            .active_blirp_mcp_calls
            .insert("tc_mcp_in_flight".into());
        assert_eq!(acp_steer_gate(&state), (false, false));

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        clear_open_acp_tools_on_steer("t1", &mut state, &tx);

        assert!(state.tool_starts.is_empty());
        assert!(state.active_blirp_mcp_calls.is_empty());
        assert_eq!(acp_steer_gate(&state), (true, true));

        let ev = rx
            .try_recv()
            .expect("expected ToolCallFinished event on steer");
        assert!(matches!(
            ev,
            HarnessEvent::ToolCallFinished {
                turn_id,
                call_id,
                ok: false,
                summary,
                ..
            } if turn_id == "t1" && call_id == "tc_slow" && summary == "cancelled"
        ));
    }

    #[test]
    fn extract_acp_subagent_transcript_path_parses_windows_and_unix_uris() {
        let win_raw = r#"Subagent started: {"conversationId":"abc","logAbsoluteUri":"file:///C:/Users/david/My%20Docs/brain/abc/transcript.jsonl"}"#;
        assert_eq!(
            extract_acp_subagent_transcript_path(win_raw),
            Some(PathBuf::from(
                "C:/Users/david/My Docs/brain/abc/transcript.jsonl"
            ))
        );

        let unix_raw =
            r#"{"logAbsoluteUri":"file:///Users/david/my%20workspace/sub/transcript.jsonl"}"#;
        assert_eq!(
            extract_acp_subagent_transcript_path(unix_raw),
            Some(PathBuf::from(
                "/Users/david/my workspace/sub/transcript.jsonl"
            ))
        );

        // Reject traversal, UNC/remote hosts, non-transcript filenames, and non-file schemes.
        assert!(
            extract_acp_subagent_transcript_path(
                r#"{"logAbsoluteUri":"file:///C:/Users/../etc/transcript.jsonl"}"#
            )
            .is_none()
        );
        assert!(
            extract_acp_subagent_transcript_path(
                r#"{"logAbsoluteUri":"file://server/share/transcript.jsonl"}"#
            )
            .is_none()
        );
        assert!(
            extract_acp_subagent_transcript_path(
                r#"{"logAbsoluteUri":"file:////server/share/transcript.jsonl"}"#
            )
            .is_none()
        );
        assert!(
            extract_acp_subagent_transcript_path(
                r#"{"logAbsoluteUri":"file:///C:/Users/david/other.jsonl"}"#
            )
            .is_none()
        );
        assert!(
            extract_acp_subagent_transcript_path(
                r#"{"logAbsoluteUri":"https://example.com/transcript.jsonl"}"#
            )
            .is_none()
        );
    }

    #[test]
    fn acp_invoke_subagent_attaches_transcript_instead_of_finishing_at_launch() {
        let mut state = AcpStreamState::default();
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_agy_sub",
                    "title": "Run invoke_subagent",
                    "kind": "execute",
                    "rawInput": {
                        "Role": "Explorer",
                        "TypeName": "research",
                        "Prompt": "Inspect engine"
                    }
                }
            }),
            &mut state,
        );
        assert!(state.active_subagents.contains("tc_agy_sub"));
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Start {
                call_id,
                description,
                started_at: Some(ts),
                ..
            } if call_id == "tc_agy_sub" && description == "Explorer" && *ts > 0
        )));

        state.pending_subagent_actions.clear();
        let _ = parse_acp_session_update(
            "t1",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_agy_sub",
                    "status": "completed",
                    "content": [{
                        "type": "content",
                        "content": {
                            "type": "text",
                            "text": r#"{"conversationId":"sub-1","logAbsoluteUri":"file:///C:/Users/david/brain/sub-1/transcript.jsonl"}"#
                        }
                    }]
                }
            }),
            &mut state,
        );
        assert!(!state.active_subagents.contains("tc_agy_sub"));
        assert!(
            !state
                .pending_subagent_actions
                .iter()
                .any(|a| matches!(a, ExternalSubagentAction::Finish { .. })),
            "launch completion with logAbsoluteUri must not emit Finish"
        );
        assert!(
            !state.pending_subagent_actions.iter().any(|a| matches!(
                a,
                ExternalSubagentAction::Event {
                    event: HarnessEvent::TextDelta { .. },
                    ..
                }
            )),
            "launch completion with logAbsoluteUri must not emit raw launch JSON TextDelta"
        );
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::AttachTranscript {
                call_id,
                source: ExternalSubagentTranscriptSource::Direct(transcript_path),
            } if call_id == "tc_agy_sub"
                && transcript_path == Path::new("C:/Users/david/brain/sub-1/transcript.jsonl")
        )));
    }

    #[test]
    fn acp_invoke_subagent_without_raw_output_attaches_via_parent_transcript_discovery() {
        // Validate session_id sanitization in antigravity_parent_transcript_path.
        assert!(antigravity_parent_transcript_path("").is_none());
        assert!(antigravity_parent_transcript_path(".").is_none());
        assert!(antigravity_parent_transcript_path("../escape").is_none());
        assert!(antigravity_parent_transcript_path("foo/bar").is_none());
        assert!(antigravity_parent_transcript_path("foo\\bar").is_none());
        assert!(antigravity_parent_transcript_path("foo\0bar").is_none());
        assert!(antigravity_parent_transcript_path("C:evil").is_none());
        assert!(antigravity_parent_transcript_path("D:").is_none());
        assert!(antigravity_parent_transcript_path("C:foo").is_none());
        if let Some(p) = antigravity_parent_transcript_path("5a8926ac-2420-49ee-a193-477cbba4cfd8")
        {
            assert!(
                p.ends_with(
                    Path::new(".gemini")
                        .join("antigravity-cli")
                        .join("brain")
                        .join("5a8926ac-2420-49ee-a193-477cbba4cfd8")
                        .join(".system_generated")
                        .join("logs")
                        .join("transcript.jsonl")
                )
            );
        }

        let parent_path = PathBuf::from(
            "C:/Users/david/.gemini/antigravity-cli/brain/parent-1/.system_generated/logs/transcript.jsonl",
        );
        let mut state = AcpStreamState {
            parent_transcript_path: Some(parent_path.clone()),
            parent_transcript_offset: 1024,
            ..AcpStreamState::default()
        };

        // Exact `agy acp --stdio` wire frames: `tool_call` followed by `tool_call_update`
        // with `status: "completed"` and NO `rawOutput` and NO `content`.
        let _ = parse_acp_session_update(
            "t_agy",
            &json!({
                "sessionId": "parent-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call_agy_wire_1",
                    "title": "Run invoke_subagent",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": {
                        "Role": "Explorer",
                        "TypeName": "research",
                        "Prompt": "Audit Cargo.toml and summarize workspace crates."
                    }
                }
            }),
            &mut state,
        );
        assert!(state.invoke_subagent_calls.contains("call_agy_wire_1"));
        assert!(state.active_subagents.contains("call_agy_wire_1"));
        assert_eq!(
            state
                .subagent_prompts
                .get("call_agy_wire_1")
                .map(String::as_str),
            Some("Audit Cargo.toml and summarize workspace crates.")
        );

        state.pending_subagent_actions.clear();
        let _ = parse_acp_session_update(
            "t_agy",
            &json!({
                "sessionId": "parent-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call_agy_wire_1",
                    "status": "completed"
                }
            }),
            &mut state,
        );
        assert!(!state.active_subagents.contains("call_agy_wire_1"));
        assert!(
            !state
                .pending_subagent_actions
                .iter()
                .any(|a| matches!(a, ExternalSubagentAction::Finish { .. })),
            "invoke_subagent completion without rawOutput must attach via ParentDiscovery, not Finish"
        );
        assert!(state.pending_subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::AttachTranscript {
                call_id,
                source: ExternalSubagentTranscriptSource::ParentDiscovery {
                    parent_transcript_path,
                    start_offset,
                    prompt_hint,
                },
            } if call_id == "call_agy_wire_1"
                && parent_transcript_path == &parent_path
                && *start_offset == 1024
                && prompt_hint == "Audit Cargo.toml and summarize workspace crates."
        )));
    }

    #[test]
    fn extract_acp_tool_output_serializes_structured_json_object() {
        let update = json!({
            "rawOutput": {
                "conversationId": "conv-42",
                "logAbsoluteUri": "file:///C:/Users/david/brain/conv-42/transcript.jsonl",
                "count": 3
            }
        });
        let extracted = extract_acp_tool_output(&update)
            .expect("expected pretty JSON for structured rawOutput");
        let parsed: JsonValue =
            serde_json::from_str(&extracted).expect("expected valid JSON output");
        assert_eq!(parsed["conversationId"], "conv-42");
        assert_eq!(parsed["count"], 3);
        assert!(extracted.contains('\n'), "expected pretty-printed JSON");

        // Empty JSON object should still return None.
        let empty = json!({ "rawOutput": {} });
        assert!(extract_acp_tool_output(&empty).is_none());

        // Known string fields (`stdout`/`output`/`text`) still take precedence.
        let with_stdout = json!({ "rawOutput": { "stdout": "hello world", "exitCode": 0 } });
        assert_eq!(
            extract_acp_tool_output(&with_stdout).as_deref(),
            Some("hello world")
        );

        // Explicit empty stdout/output/text should return non-empty stderr or None, not pretty JSON.
        let empty_stdout = json!({ "rawOutput": { "stdout": "", "exitCode": 0 } });
        assert!(extract_acp_tool_output(&empty_stdout).is_none());

        let empty_stdout_with_stderr =
            json!({ "rawOutput": { "stdout": "", "stderr": "boom", "exitCode": 1 } });
        assert_eq!(
            extract_acp_tool_output(&empty_stdout_with_stderr).as_deref(),
            Some("boom")
        );

        let empty_output = json!({ "rawOutput": { "output": "", "exitCode": 0 } });
        assert!(extract_acp_tool_output(&empty_output).is_none());
    }

    #[test]
    fn acp_update_steps_emits_board_updated() {
        let mut state = AcpStreamState::default();
        let evs = parse_acp_session_update(
            "t_plan",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_steps_1",
                    "title": "Run update_steps",
                    "kind": "execute",
                    "rawInput": {
                        "steps": [
                            { "title": "Inspect ACP adapter", "status": "completed" },
                            { "content": "Wire transcript tailer", "status": "in_progress" },
                            { "step": "Run cargo test", "status": "pending" },
                            { "title": "Blocked step", "status": "skipped" }
                        ]
                    }
                }
            }),
            &mut state,
        );
        let board = evs.iter().find_map(|e| match e {
            HarnessEvent::BoardUpdated { items } => Some(items),
            _ => None,
        });
        let items = board.expect("expected BoardUpdated event from update_steps");
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].title, "Inspect ACP adapter");
        assert_eq!(items[0].status, BoardStatus::Done);
        assert_eq!(items[1].title, "Wire transcript tailer");
        assert_eq!(items[1].status, BoardStatus::InProgress);
        assert_eq!(items[2].title, "Run cargo test");
        assert_eq!(items[2].status, BoardStatus::Pending);
        assert_eq!(items[3].title, "Blocked step");
        assert_eq!(items[3].status, BoardStatus::Blocked);

        // Follow-up tool_call_update repeating the same steps must not emit duplicate BoardUpdated.
        let followup = parse_acp_session_update(
            "t_plan",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_steps_1",
                    "status": "completed",
                    "rawInput": {
                        "steps": [
                            { "title": "Inspect ACP adapter", "status": "completed" }
                        ]
                    }
                }
            }),
            &mut state,
        );
        assert!(
            !followup
                .iter()
                .any(|e| matches!(e, HarnessEvent::BoardUpdated { .. }))
        );

        // If tool_call had empty rawInput and tool_call_update supplies steps, BoardUpdated emits on update.
        let start_empty = parse_acp_session_update(
            "t_plan",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc_steps_2",
                    "title": "update_steps",
                    "kind": "execute",
                    "rawInput": {}
                }
            }),
            &mut state,
        );
        assert!(
            !start_empty
                .iter()
                .any(|e| matches!(e, HarnessEvent::BoardUpdated { .. }))
        );
        let update_with_steps = parse_acp_session_update(
            "t_plan",
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_steps_2",
                    "status": "in_progress",
                    "rawInput": {
                        "steps": [{ "title": "Late step", "status": "working" }]
                    }
                }
            }),
            &mut state,
        );
        assert!(update_with_steps.iter().any(|e| matches!(
            e,
            HarnessEvent::BoardUpdated { items }
                if items.len() == 1
                    && items[0].title == "Late step"
                    && items[0].status == BoardStatus::InProgress
        )));
    }
}
