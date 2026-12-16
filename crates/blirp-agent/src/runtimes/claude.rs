//! Claude Code CLI (`claude -p --input-format stream-json --output-format stream-json`)
//! bidirectional NDJSON runtime adapter.
//!
//! Drives the user's official Claude Code CLI subscription (Claude Pro/Max/Ultra
//! or headless `CLAUDE_CODE_OAUTH_TOKEN`) over structured stdin/stdout streams
//! with interactive `control_request` / `control_response` tool approvals and
//! zero PTY allocation.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use blirp_core::config::{Config, McpServerConfig, McpTransport};
use blirp_core::model::{
    ApprovalDecision, BackgroundShellOrigin, BackgroundShellStatus, BoardItem, BoardStatus,
    CustomCommandItem, EffortLevel, HarnessEvent, OutputStream, PendingApproval, PermissionMode,
    PromptSource, ProviderQuota, SessionStatus, StopReason,
};
use serde_json::{Value as JsonValue, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use super::{
    ApprovalResponder, ExternalShellAction, ExternalShellCallback, ExternalSubagentAction,
    ExternalSubagentCallback, RuntimeChild, RuntimeError, RuntimeSteerMessage, RuntimeSteerQueue,
    RuntimeTurnRequest, RuntimeTurnResult, classify_risk, classify_tool_category,
    format_prompt_with_attachments, load_runtime_image_attachment, spawn_runtime_stdio,
    spawn_stderr_drain, truncate_summary, write_json_line,
};

/// Captured Edit/Write/MultiEdit tool input so we can emit a syntax-highlighted
/// `HarnessEvent::FileDiff` once the tool call succeeds.
#[derive(Debug, Clone)]
pub struct PendingClaudeEdit {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

/// Captured parent `Agent`/`Task` tool call metadata used to seed a real child
/// session once `system:task_started` or `parent_tool_use_id` frames arrive.
#[derive(Debug, Clone)]
pub struct PendingClaudeSubagent {
    pub description: String,
    pub agent_type: Option<String>,
    pub prompt: String,
    pub model_id: Option<String>,
    pub started_at: i64,
}

/// Mutable parser state for one Claude Code child subagent keyed by `parent_tool_use_id`.
#[derive(Debug, Default)]
pub struct ClaudeSubagentState {
    pub turn_id: String,
    pub started: bool,
    pub has_prompt: bool,
    pub finished: bool,
    pub streamed_text_in_msg: bool,
    pub streamed_thinking_in_msg: bool,
    pub started_tools: HashSet<String>,
    pub tool_input_empty: HashSet<String>,
    pub tool_starts: HashMap<String, Instant>,
    pub thinking_started: Option<Instant>,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub context_limit: i64,
    pub tool_uses: u32,
    pub final_text: String,
}

/// Mutable per-turn parser state for Claude Code NDJSON streaming.
#[derive(Debug, Default)]
pub struct ClaudeStreamState {
    pub external_session_id: Option<String>,
    pub final_text: String,
    pub streamed_text_in_msg: bool,
    pub streamed_thinking_in_msg: bool,
    pub saw_stream_event_in_msg: bool,
    pub seen_assistant_msg_ids: HashSet<String>,
    pub started_tool_calls: HashSet<String>,
    pub tool_input_empty: HashSet<String>,
    pub tool_starts: HashMap<String, Instant>,
    pub pending_edits: HashMap<String, PendingClaudeEdit>,
    pub thinking_started: Option<Instant>,
    pub active_model: Option<String>,
    pub context_limit: i64,
    pub last_context_used: i64,
    pub compact_pre_tokens: Option<i64>,
    pub quota_updates: Vec<ProviderQuota>,
    pub discovered_commands: Vec<CustomCommandItem>,
    pub pending_subagents: HashMap<String, PendingClaudeSubagent>,
    pub subagents: HashMap<String, ClaudeSubagentState>,
    pub task_id_to_call_id: HashMap<String, String>,
    pub non_subagent_tools: HashSet<String>,
    pub ignored_task_ids: HashSet<String>,
    /// Captured shell commands/descriptions from `Bash`/`PowerShell` `tool_use` blocks.
    pub shell_commands: HashMap<String, (String, Option<String>)>,
    /// Background shell tasks tracked from Claude `system:task_*` frames (`local_bash`, etc.).
    pub tracked_shell_tasks: HashSet<String>,
}

fn initial_context_limit(model_id: Option<&str>) -> i64 {
    model_id.map_or(200_000, |m| {
        crate::catalog::infer_context_limit("claude_code", m)
    })
}

fn is_empty_json_object(val: &JsonValue) -> bool {
    val.as_object().is_some_and(serde_json::Map::is_empty)
}

/// Parsed bidirectional `control_request` sent by Claude Code over stdout.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeControlRequest {
    pub request_id: String,
    pub subtype: String,
    pub tool_name: String,
    pub input: JsonValue,
    pub pending: Option<PendingApproval>,
}

/// Outcome of parsing a single NDJSON line from Claude Code stdout.
#[derive(Debug)]
pub struct ClaudeParsedLine {
    pub events: Vec<HarnessEvent>,
    pub subagent_actions: Vec<ExternalSubagentAction>,
    pub shell_actions: Vec<ExternalShellAction>,
    pub control_request: Option<ClaudeControlRequest>,
    /// `Some(Ok(()))` on normal `result` frame, `Some(Err(msg))` on `is_error: true`.
    pub turn_completed: Option<Result<(), String>>,
    /// `true` when this line begins a new top-level assistant message (as opposed to
    /// mid-stream chunks of an in-flight message or a final `result` summary line).
    pub starts_new_assistant_message: bool,
}

/// Map `PermissionMode` to Claude Code's `--permission-mode` CLI flag value.
pub fn map_claude_permission_mode(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Bypass => "bypassPermissions",
        PermissionMode::AutoEdit => "acceptEdits",
        PermissionMode::Plan => "plan",
        PermissionMode::Ask => "default",
    }
}

/// Map `EffortLevel` to Claude Code's `--effort` CLI flag value.
/// Claude Code CLI accepts `low`, `medium`, `high`, and `max` (corresponding to `Xhigh`).
pub fn map_claude_effort(effort: EffortLevel) -> &'static str {
    match effort {
        EffortLevel::Low => "low",
        EffortLevel::Medium => "medium",
        EffortLevel::High => "high",
        EffortLevel::Xhigh => "max",
    }
}

/// Build a Claude Code `--mcp-config` JSON document from blirp's effective MCP servers.
pub fn build_claude_mcp_config_json(servers: &[McpServerConfig]) -> JsonValue {
    let mut map = serde_json::Map::new();
    for srv in servers {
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
                map.insert(
                    srv.name.clone(),
                    json!({
                        "command": cmd,
                        "args": srv.args,
                        "env": srv.env,
                    }),
                );
            }
            McpTransport::StreamableHttp => {
                let Some(url) = srv.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) else {
                    continue;
                };
                map.insert(
                    srv.name.clone(),
                    json!({
                        "type": "http",
                        "url": url,
                    }),
                );
            }
        }
    }
    json!({ "mcpServers": JsonValue::Object(map) })
}

/// Build the initial `stream-json` user message sent over Claude Code stdin,
/// embedding valid image attachments as Anthropic base64 image blocks.
pub fn build_claude_user_message(
    prompt: &str,
    cwd: &Path,
    blirp_home: &Path,
    session_id: &str,
    attachments: &[String],
) -> JsonValue {
    let full_prompt = format_prompt_with_attachments(prompt, attachments);
    let mut image_blocks = Vec::new();
    for att in attachments {
        if let Some((_path, mime, b64)) =
            load_runtime_image_attachment(cwd, blirp_home, session_id, att)
        {
            image_blocks.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": mime,
                    "data": b64,
                }
            }));
        }
    }
    let content = if image_blocks.is_empty() {
        json!(full_prompt)
    } else {
        let mut blocks = Vec::with_capacity(1 + image_blocks.len());
        blocks.push(json!({
            "type": "text",
            "text": full_prompt,
        }));
        blocks.extend(image_blocks);
        JsonValue::Array(blocks)
    };
    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": content,
        }
    })
}

const CLAUDE_INLINE_SYSTEM_PROMPT_MAX_CHARS: usize = 4096;

/// Build the CLI argument list for spawning Claude Code in bidirectional stream-json mode.
pub fn build_claude_args(
    req: &RuntimeTurnRequest,
    extra_args: &[String],
    mcp_config_path: Option<&Path>,
) -> Vec<String> {
    build_claude_args_with_settings(req, extra_args, mcp_config_path, None, None)
}

/// Build the CLI argument list for spawning Claude Code with optional
/// `--settings <path>` (blirp hooks) and `--append-system-prompt-file <path>`
/// files.
pub fn build_claude_args_with_settings(
    req: &RuntimeTurnRequest,
    extra_args: &[String],
    mcp_config_path: Option<&Path>,
    settings_path: Option<&Path>,
    system_prompt_file: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
        "--forward-subagent-text".to_string(),
        "--setting-sources".to_string(),
        String::new(),
        "--strict-mcp-config".to_string(),
    ];
    if !req.prompt.trim_start().starts_with('/') {
        args.push("--disable-slash-commands".to_string());
    }
    args.extend([
        "--permission-mode".to_string(),
        map_claude_permission_mode(req.permission_mode).to_string(),
        "--effort".to_string(),
        map_claude_effort(req.effort).to_string(),
    ]);
    if let Some(spath) = settings_path {
        args.push("--settings".to_string());
        args.push(spath.to_string_lossy().into_owned());
        args.push("--include-hook-events".to_string());
    }
    if let Some(path) = mcp_config_path {
        args.push("--mcp-config".to_string());
        args.push(path.to_string_lossy().into_owned());
    }
    if let Some(sid) = req
        .external_session_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        args.push("--resume".to_string());
        args.push(sid.to_string());
    }
    if let Some(model) = req.model_id.as_deref().filter(|m| !m.trim().is_empty()) {
        args.push("--model".to_string());
        args.push(model.to_string());
    }
    if let Some(sys_file) = system_prompt_file {
        args.push("--append-system-prompt-file".to_string());
        args.push(sys_file.to_string_lossy().into_owned());
    } else if let Some(sys) = req
        .system_prompt
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        args.push("--append-system-prompt".to_string());
        args.push(sys.to_string());
    }
    args.extend(extra_args.iter().cloned());
    args
}

/// Build the `control_response` NDJSON frame sent back to Claude Code stdin
/// after resolving a `can_use_tool` permission prompt.
pub fn build_claude_control_response(
    request_id: &str,
    original_input: &JsonValue,
    decision: ApprovalDecision,
    message: Option<&str>,
) -> JsonValue {
    match decision {
        ApprovalDecision::AllowOnce
        | ApprovalDecision::AllowSession
        | ApprovalDecision::AllowProject => {
            let mut updated_input = original_input.clone();
            if let Some(ans_text) = message.map(str::trim).filter(|m| !m.is_empty())
                && let Some(obj) = updated_input.as_object_mut()
                && let Some(questions) = obj.get("questions").and_then(JsonValue::as_array).cloned()
            {
                // Populate `answers` map expected by Claude Code's `AskUserQuestion` tool.
                let mut answers = serde_json::Map::new();
                if questions.len() == 1 {
                    if let Some(q_text) = questions[0].get("question").and_then(JsonValue::as_str) {
                        answers.insert(q_text.to_string(), JsonValue::String(ans_text.to_string()));
                    }
                } else {
                    for q in &questions {
                        let Some(q_text) = q.get("question").and_then(JsonValue::as_str) else {
                            continue;
                        };
                        let header = q.get("header").and_then(JsonValue::as_str);
                        let matched = ans_text.lines().find_map(|line| {
                            let l = line.trim().trim_start_matches('-').trim();
                            if let Some(rest) = l.strip_prefix(q_text) {
                                return rest.trim_start_matches(':').trim().to_string().into();
                            }
                            if let Some(h) = header
                                && let Some(rest) = l.strip_prefix(h)
                            {
                                return rest.trim_start_matches(':').trim().to_string().into();
                            }
                            None
                        });
                        answers.insert(
                            q_text.to_string(),
                            JsonValue::String(matched.unwrap_or_else(|| ans_text.to_string())),
                        );
                    }
                }
                if !answers.is_empty() {
                    obj.insert("answers".to_string(), JsonValue::Object(answers));
                }
            }
            json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": request_id,
                    "response": {
                        "behavior": "allow",
                        "updatedInput": updated_input,
                    }
                }
            })
        }
        ApprovalDecision::Deny => {
            let deny_msg = message
                .filter(|m| !m.trim().is_empty())
                .unwrap_or("User denied tool execution");
            json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": request_id,
                    "response": {
                        "behavior": "deny",
                        "message": deny_msg,
                    }
                }
            })
        }
    }
}

fn is_claude_subagent_tool_name(name: &str) -> bool {
    matches!(name.trim().to_ascii_lowercase().as_str(), "agent" | "task")
}

fn is_non_subagent_task_type(task_type: &str) -> bool {
    let norm = task_type.trim().to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "local_bash"
            | "remote_bash"
            | "bash"
            | "shell"
            | "local_shell"
            | "powershell"
            | "local_powershell"
            | "cmd"
            | "command"
            | "monitor"
            | "workflow"
            | "local_workflow"
            | "dream"
    ) || norm.contains("bash")
        || norm.contains("shell")
        || norm.contains("powershell")
}

fn record_pending_claude_subagent(
    state: &mut ClaudeStreamState,
    call_id: &str,
    name: &str,
    input: &JsonValue,
    subagent_actions: &mut Vec<ExternalSubagentAction>,
) {
    if !is_claude_subagent_tool_name(name) {
        state.non_subagent_tools.insert(call_id.to_string());
        return;
    }
    let prompt = input
        .get("prompt")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let raw_type = input
        .get("subagent_type")
        .or_else(|| input.get("agent_type"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let agent_type = raw_type.map(|t| crate::tools::normalize_agent_type(t).to_string());
    let description = input
        .get("description")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if !prompt.is_empty() {
                Some(truncate_summary(
                    prompt.lines().next().unwrap_or(&prompt),
                    60,
                ))
            } else {
                raw_type.map(str::to_string)
            }
        })
        .unwrap_or_else(|| "Subagent".to_string());
    let model_id = input
        .get("model")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // Don't overwrite a richer pending entry with an empty `{}` stub from content_block_start.
    if is_empty_json_object(input) && state.pending_subagents.contains_key(call_id) {
        return;
    }
    let started_at = state
        .pending_subagents
        .get(call_id)
        .map_or_else(blirp_core::now_ms, |p| p.started_at);
    state.pending_subagents.insert(
        call_id.to_string(),
        PendingClaudeSubagent {
            description,
            agent_type,
            prompt: prompt.clone(),
            model_id,
            started_at,
        },
    );
    if !prompt.is_empty()
        && let Some(sub) = state.subagents.get_mut(call_id)
        && sub.started
        && !sub.has_prompt
    {
        sub.has_prompt = true;
        subagent_actions.push(ExternalSubagentAction::Event {
            call_id: call_id.to_string(),
            event: HarnessEvent::UserMessage {
                turn_id: sub.turn_id.clone(),
                turn_seq: Some(0),
                text: prompt,
                attachments: Vec::new(),
                source: PromptSource::User,
            },
        });
    }
}

fn ensure_claude_subagent_started(
    call_id: &str,
    desc_hint: Option<&str>,
    type_hint: Option<&str>,
    prompt_hint: Option<&str>,
    state: &mut ClaudeStreamState,
    actions: &mut Vec<ExternalSubagentAction>,
) {
    let default_ctx = state.context_limit;
    let default_model = state.active_model.clone();
    let pending = state.pending_subagents.get(call_id).cloned();

    let sub = state.subagents.entry(call_id.to_string()).or_default();
    if sub.started {
        if !sub.has_prompt
            && let Some(p) = prompt_hint.map(str::trim).filter(|s| !s.is_empty())
        {
            sub.has_prompt = true;
            actions.push(ExternalSubagentAction::Event {
                call_id: call_id.to_string(),
                event: HarnessEvent::UserMessage {
                    turn_id: sub.turn_id.clone(),
                    turn_seq: Some(0),
                    text: p.to_string(),
                    attachments: Vec::new(),
                    source: PromptSource::User,
                },
            });
        }
        return;
    }
    sub.started = true;
    sub.turn_id = format!("sub-{call_id}");
    sub.context_limit = default_ctx;

    let description = pending
        .as_ref()
        .map(|p| p.description.as_str())
        .filter(|s| !s.trim().is_empty() && *s != "Subagent")
        .or_else(|| desc_hint.map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| pending.as_ref().map(|p| p.description.as_str()))
        .unwrap_or("Subagent")
        .to_string();
    let agent_type = pending
        .as_ref()
        .and_then(|p| p.agent_type.clone())
        .or_else(|| {
            type_hint
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|t| crate::tools::normalize_agent_type(t).to_string())
        })
        .unwrap_or_else(|| "general".to_string());
    let prompt = pending
        .as_ref()
        .map(|p| p.prompt.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| prompt_hint.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or_default()
        .to_string();
    sub.has_prompt = !prompt.is_empty();
    let started_at = Some(
        pending
            .as_ref()
            .map_or_else(blirp_core::now_ms, |p| p.started_at),
    );
    let model_id = pending.and_then(|p| p.model_id).or(default_model);

    actions.push(ExternalSubagentAction::Start {
        call_id: call_id.to_string(),
        description,
        agent_type,
        prompt,
        model_id,
        started_at,
    });
}

fn flush_subagent_thinking(
    call_id: &str,
    sub: &mut ClaudeSubagentState,
    actions: &mut Vec<ExternalSubagentAction>,
) {
    if let Some(started) = sub.thinking_started.take() {
        let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(0);
        actions.push(ExternalSubagentAction::Event {
            call_id: call_id.to_string(),
            event: HarnessEvent::ThinkingDone {
                turn_id: sub.turn_id.clone(),
                duration_ms,
            },
        });
    }
}

fn parse_claude_subagent_frame(
    call_id: &str,
    msg_type: &str,
    val: &JsonValue,
    state: &mut ClaudeStreamState,
    actions: &mut Vec<ExternalSubagentAction>,
) {
    ensure_claude_subagent_started(call_id, None, None, None, state, actions);
    let Some(sub) = state.subagents.get_mut(call_id) else {
        return;
    };
    let turn_id = sub.turn_id.clone();

    match msg_type {
        "stream_event" => {
            let Some(ev) = val.get("event") else {
                return;
            };
            let ev_type = ev
                .get("type")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            match ev_type {
                "content_block_start" => {
                    if let Some(block) = ev.get("content_block") {
                        let block_type = block
                            .get("type")
                            .and_then(JsonValue::as_str)
                            .unwrap_or_default();
                        match block_type {
                            "tool_use" => {
                                flush_subagent_thinking(call_id, sub, actions);
                                let tool_id = block
                                    .get("id")
                                    .and_then(JsonValue::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(blirp_core::new_id);
                                let name = block
                                    .get("name")
                                    .and_then(JsonValue::as_str)
                                    .unwrap_or("tool")
                                    .to_string();
                                let input =
                                    block.get("input").cloned().unwrap_or_else(|| json!({}));
                                if sub.started_tools.insert(tool_id.clone()) {
                                    if is_empty_json_object(&input) {
                                        sub.tool_input_empty.insert(tool_id.clone());
                                    }
                                    sub.tool_starts.insert(tool_id.clone(), Instant::now());
                                    sub.tool_uses = sub.tool_uses.saturating_add(1);
                                    actions.push(ExternalSubagentAction::Event {
                                        call_id: call_id.to_string(),
                                        event: HarnessEvent::ToolCallStarted {
                                            turn_id,
                                            call_id: tool_id,
                                            category: classify_tool_category(&name),
                                            name,
                                            input_preview: input,
                                        },
                                    });
                                }
                            }
                            "thinking" => {
                                sub.thinking_started = Some(Instant::now());
                            }
                            _ => {}
                        }
                    }
                }
                "content_block_delta" => {
                    if let Some(delta) = ev.get("delta") {
                        let delta_type = delta
                            .get("type")
                            .and_then(JsonValue::as_str)
                            .unwrap_or_default();
                        match delta_type {
                            "text_delta" => {
                                if let Some(text) = delta.get("text").and_then(JsonValue::as_str)
                                    && !text.is_empty()
                                {
                                    flush_subagent_thinking(call_id, sub, actions);
                                    sub.streamed_text_in_msg = true;
                                    sub.final_text.push_str(text);
                                    actions.push(ExternalSubagentAction::Event {
                                        call_id: call_id.to_string(),
                                        event: HarnessEvent::TextDelta {
                                            turn_id,
                                            text: text.to_string(),
                                        },
                                    });
                                }
                            }
                            "thinking_delta" => {
                                if let Some(text) = delta
                                    .get("thinking")
                                    .or_else(|| delta.get("text"))
                                    .and_then(JsonValue::as_str)
                                    && !text.is_empty()
                                {
                                    if sub.thinking_started.is_none() {
                                        sub.thinking_started = Some(Instant::now());
                                    }
                                    sub.streamed_thinking_in_msg = true;
                                    actions.push(ExternalSubagentAction::Event {
                                        call_id: call_id.to_string(),
                                        event: HarnessEvent::ThinkingDelta {
                                            turn_id,
                                            text: text.to_string(),
                                        },
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "content_block_stop" => {
                    flush_subagent_thinking(call_id, sub, actions);
                }
                _ => {}
            }
        }
        "assistant" => {
            if let Some(message) = val.get("message") {
                if let Some(blocks) = message.get("content").and_then(JsonValue::as_array) {
                    for block in blocks {
                        let block_type = block
                            .get("type")
                            .and_then(JsonValue::as_str)
                            .unwrap_or_default();
                        match block_type {
                            "thinking" => {
                                if !sub.streamed_thinking_in_msg
                                    && let Some(t) = block
                                        .get("thinking")
                                        .or_else(|| block.get("text"))
                                        .and_then(JsonValue::as_str)
                                    && !t.is_empty()
                                {
                                    actions.push(ExternalSubagentAction::Event {
                                        call_id: call_id.to_string(),
                                        event: HarnessEvent::ThinkingDelta {
                                            turn_id: turn_id.clone(),
                                            text: t.to_string(),
                                        },
                                    });
                                    actions.push(ExternalSubagentAction::Event {
                                        call_id: call_id.to_string(),
                                        event: HarnessEvent::ThinkingDone {
                                            turn_id: turn_id.clone(),
                                            duration_ms: 0,
                                        },
                                    });
                                }
                            }
                            "text" => {
                                if !sub.streamed_text_in_msg
                                    && let Some(text) =
                                        block.get("text").and_then(JsonValue::as_str)
                                    && !text.is_empty()
                                {
                                    sub.final_text.push_str(text);
                                    actions.push(ExternalSubagentAction::Event {
                                        call_id: call_id.to_string(),
                                        event: HarnessEvent::TextDelta {
                                            turn_id: turn_id.clone(),
                                            text: text.to_string(),
                                        },
                                    });
                                }
                            }
                            "tool_use" => {
                                let tool_id = block
                                    .get("id")
                                    .and_then(JsonValue::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(blirp_core::new_id);
                                let name = block
                                    .get("name")
                                    .and_then(JsonValue::as_str)
                                    .unwrap_or("tool")
                                    .to_string();
                                let input =
                                    block.get("input").cloned().unwrap_or_else(|| json!({}));
                                let first_start = sub.started_tools.insert(tool_id.clone());
                                let enriched = !first_start
                                    && input.as_object().is_some_and(|m| !m.is_empty())
                                    && sub.tool_input_empty.remove(&tool_id);
                                if first_start || enriched {
                                    if first_start {
                                        sub.tool_starts.insert(tool_id.clone(), Instant::now());
                                        sub.tool_uses = sub.tool_uses.saturating_add(1);
                                    }
                                    actions.push(ExternalSubagentAction::Event {
                                        call_id: call_id.to_string(),
                                        event: HarnessEvent::ToolCallStarted {
                                            turn_id: turn_id.clone(),
                                            call_id: tool_id,
                                            category: classify_tool_category(&name),
                                            name,
                                            input_preview: input,
                                        },
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
                sub.streamed_text_in_msg = false;
                sub.streamed_thinking_in_msg = false;

                if let Some(usage) = message.get("usage") {
                    let ti = usage
                        .get("input_tokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                    let to = usage
                        .get("output_tokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                    let cr = usage
                        .get("cache_read_input_tokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                    let cw = usage
                        .get("cache_creation_input_tokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                    if ti > 0 || to > 0 || cr > 0 || cw > 0 {
                        sub.tokens_in = sub.tokens_in.saturating_add(ti);
                        sub.tokens_out = sub.tokens_out.saturating_add(to);
                        sub.cache_read = sub.cache_read.saturating_add(cr);
                        sub.cache_write = sub.cache_write.saturating_add(cw);
                        let ctx = ti.saturating_add(cr).saturating_add(cw);
                        actions.push(ExternalSubagentAction::Event {
                            call_id: call_id.to_string(),
                            event: HarnessEvent::UsageUpdated {
                                turn_id,
                                tokens_in: sub.tokens_in,
                                tokens_out: sub.tokens_out,
                                cache_read: sub.cache_read,
                                cache_write: sub.cache_write,
                                context_used: ctx,
                                context_limit: sub.context_limit,
                                cost_usd: 0.0,
                            },
                        });
                    }
                }
            }
        }
        "user" => {
            if let Some(blocks) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(JsonValue::as_array)
            {
                for block in blocks {
                    if block.get("type").and_then(JsonValue::as_str) != Some("tool_result") {
                        continue;
                    }
                    let tool_id = block
                        .get("tool_use_id")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("claude-child-tool")
                        .to_string();
                    let is_error = block
                        .get("is_error")
                        .and_then(JsonValue::as_bool)
                        .unwrap_or(false);
                    let text = extract_tool_result_text(block.get("content"));
                    let duration_ms = sub
                        .tool_starts
                        .remove(&tool_id)
                        .map(|t| i64::try_from(t.elapsed().as_millis()).unwrap_or(0))
                        .unwrap_or(0);
                    if !text.is_empty() {
                        actions.push(ExternalSubagentAction::Event {
                            call_id: call_id.to_string(),
                            event: HarnessEvent::ToolOutputDelta {
                                turn_id: turn_id.clone(),
                                call_id: tool_id.clone(),
                                stream: if is_error {
                                    OutputStream::Stderr
                                } else {
                                    OutputStream::Stdout
                                },
                                chunk: text.clone(),
                            },
                        });
                    }
                    let summary = if text.is_empty() {
                        if is_error {
                            "tool error".to_string()
                        } else {
                            "completed".to_string()
                        }
                    } else {
                        truncate_summary(&text, 240)
                    };
                    actions.push(ExternalSubagentAction::Event {
                        call_id: call_id.to_string(),
                        event: HarnessEvent::ToolCallFinished {
                            turn_id: turn_id.clone(),
                            call_id: tool_id,
                            ok: !is_error,
                            duration_ms,
                            summary,
                        },
                    });
                }
            }
        }
        _ => {}
    }
}

/// Finalize any external Claude Code subagents that started during a turn and
/// have not yet received a terminal `system:task_notification`.
pub fn finalize_open_subagents(
    state: &mut ClaudeStreamState,
    interrupted: bool,
) -> Vec<ExternalSubagentAction> {
    let mut actions = Vec::new();
    let open_ids: Vec<String> = state
        .subagents
        .iter()
        .filter(|(_, s)| s.started && !s.finished)
        .map(|(k, _)| k.clone())
        .collect();
    for call_id in open_ids {
        if let Some(sub) = state.subagents.get_mut(&call_id) {
            sub.finished = true;
            flush_subagent_thinking(&call_id, sub, &mut actions);
            let total_tokens = sub
                .tokens_in
                .saturating_add(sub.tokens_out)
                .saturating_add(sub.cache_read)
                .saturating_add(sub.cache_write);
            let summary = (!sub.final_text.trim().is_empty())
                .then(|| truncate_summary(&sub.final_text, 16_000));
            actions.push(ExternalSubagentAction::Finish {
                call_id,
                status: if interrupted {
                    SessionStatus::Detached
                } else {
                    SessionStatus::Completed
                },
                summary,
                tokens_used: (total_tokens > 0).then_some(total_tokens),
                tool_uses: Some(sub.tool_uses),
            });
        }
    }
    actions
}

fn dispatch_subagent_actions(
    cb: Option<&ExternalSubagentCallback>,
    actions: Vec<ExternalSubagentAction>,
) {
    if let Some(cb) = cb {
        for action in actions {
            cb(action);
        }
    }
}

fn dispatch_shell_actions(cb: Option<&ExternalShellCallback>, actions: Vec<ExternalShellAction>) {
    if let Some(cb) = cb {
        for action in actions {
            cb(action);
        }
    }
}

/// Parse a single NDJSON line from Claude Code stdout into `HarnessEvent`s,
/// external subagent lifecycle actions, optional `control_request`, and
/// optional turn completion signal.
pub fn parse_claude_line(
    turn_id: &str,
    line: &str,
    state: &mut ClaudeStreamState,
) -> Result<ClaudeParsedLine, RuntimeError> {
    let val: JsonValue = serde_json::from_str(line)
        .map_err(|e| RuntimeError::Protocol(format!("invalid claude NDJSON line: {e}")))?;

    let mut events = Vec::new();
    let mut subagent_actions = Vec::new();
    let mut shell_actions = Vec::new();
    let mut control_request = None;
    let mut turn_completed = None;
    let mut starts_new_assistant_message = false;

    if let Some(sid) = val
        .get("session_id")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
    {
        state.external_session_id = Some(sid.to_string());
    }

    let parent_tool_use_id = val
        .get("parent_tool_use_id")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty());

    let msg_type = val
        .get("type")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();

    if let Some(call_id) = parent_tool_use_id
        && matches!(msg_type, "assistant" | "user" | "stream_event")
    {
        if !state.non_subagent_tools.contains(call_id) {
            parse_claude_subagent_frame(call_id, msg_type, &val, state, &mut subagent_actions);
        }
        return Ok(ClaudeParsedLine {
            events,
            subagent_actions,
            shell_actions,
            control_request,
            turn_completed,
            starts_new_assistant_message: false,
        });
    }

    match msg_type {
        "system" => {
            // `{"type":"system","subtype":"init","session_id":...}` already captured above.
            let subtype = val.get("subtype").and_then(JsonValue::as_str);
            if subtype == Some("init")
                && let Some(cmds) = val.get("slash_commands").and_then(JsonValue::as_array)
            {
                for raw in cmds.iter().filter_map(JsonValue::as_str) {
                    let clean = raw.trim().trim_start_matches('/').trim();
                    if clean.is_empty() {
                        continue;
                    }
                    let name = format!("/{clean}");
                    if state
                        .discovered_commands
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(&name))
                    {
                        continue;
                    }
                    state.discovered_commands.push(CustomCommandItem {
                        name,
                        description: "Claude Code CLI command".to_string(),
                        source: "cli:claude".to_string(),
                        prompt: format!("/{clean} $ARGUMENTS"),
                    });
                }
            }
            if subtype == Some("compact_boundary") {
                let pre_tokens = val
                    .pointer("/compact_metadata/pre_tokens")
                    .or_else(|| val.pointer("/compactMetadata/preTokens"))
                    .and_then(JsonValue::as_i64)
                    .unwrap_or(state.last_context_used);
                state.compact_pre_tokens = Some(pre_tokens);
                let summary_preview = val
                    .get("summary")
                    .or_else(|| val.pointer("/compact_metadata/summary"))
                    .and_then(JsonValue::as_str)
                    .map(|s| truncate_summary(s, 240))
                    .unwrap_or_else(|| "Claude Code compacted conversation context".to_string());
                events.push(HarnessEvent::Compacted {
                    before_tokens: pre_tokens,
                    after_tokens: 0,
                    summary_preview,
                });
            }
            if matches!(
                subtype,
                Some("task_started" | "task_progress" | "task_notification")
            ) {
                let task_id = val
                    .get("task_id")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty());
                let task_type_raw = val.get("task_type").and_then(JsonValue::as_str);
                let explicit_call_id = parent_tool_use_id.or_else(|| {
                    val.get("tool_use_id")
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.is_empty())
                });
                let is_shell_task = task_type_raw.is_some_and(is_non_subagent_task_type)
                    || explicit_call_id.is_some_and(|cid| state.non_subagent_tools.contains(cid))
                    || task_id.is_some_and(|tid| state.tracked_shell_tasks.contains(tid));

                if is_shell_task {
                    if let Some(tid) = task_id {
                        state.ignored_task_ids.insert(tid.to_string());
                        let shell_id = tid.to_string();
                        let desc = val
                            .get("description")
                            .and_then(JsonValue::as_str)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                        let (cmd, tool_desc) = explicit_call_id
                            .and_then(|cid| state.shell_commands.get(cid).cloned())
                            .unwrap_or_else(|| {
                                (
                                    desc.clone()
                                        .or_else(|| task_type_raw.map(str::to_string))
                                        .unwrap_or_else(|| shell_id.clone()),
                                    None,
                                )
                            });
                        let effective_desc = desc.or(tool_desc);
                        match subtype {
                            Some("task_started") => {
                                state.tracked_shell_tasks.insert(shell_id.clone());
                                shell_actions.push(ExternalShellAction::Upsert {
                                    id: shell_id,
                                    command: cmd,
                                    description: effective_desc,
                                    origin: BackgroundShellOrigin::Claude,
                                    status: BackgroundShellStatus::Running,
                                    exit_code: None,
                                    output_chunk: None,
                                    call_id: explicit_call_id.map(str::to_string),
                                    can_kill: false,
                                });
                            }
                            Some("task_progress") => {
                                state.tracked_shell_tasks.insert(shell_id.clone());
                                let chunk = ["output", "summary", "message"].iter().find_map(|k| {
                                    val.get(*k)
                                        .and_then(JsonValue::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_string)
                                });
                                if let Some(c) = chunk {
                                    shell_actions.push(ExternalShellAction::AppendOutput {
                                        id: shell_id,
                                        chunk: c,
                                    });
                                }
                            }
                            Some("task_notification") => {
                                let status = match val
                                    .get("status")
                                    .and_then(JsonValue::as_str)
                                    .unwrap_or("completed")
                                    .to_ascii_lowercase()
                                    .as_str()
                                {
                                    "failed" | "error" => BackgroundShellStatus::Failed,
                                    "stopped" | "cancelled" | "canceled" | "killed" => {
                                        BackgroundShellStatus::Killed
                                    }
                                    _ => BackgroundShellStatus::Completed,
                                };
                                let summary = ["summary", "result", "message", "output"]
                                    .iter()
                                    .find_map(|k| {
                                        val.get(*k)
                                            .and_then(JsonValue::as_str)
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .map(|s| truncate_summary(s, 4000))
                                    });
                                if !state.tracked_shell_tasks.contains(&shell_id) {
                                    shell_actions.push(ExternalShellAction::Upsert {
                                        id: shell_id.clone(),
                                        command: cmd,
                                        description: effective_desc,
                                        origin: BackgroundShellOrigin::Claude,
                                        status,
                                        exit_code: None,
                                        output_chunk: summary.clone(),
                                        call_id: explicit_call_id.map(str::to_string),
                                        can_kill: false,
                                    });
                                }
                                shell_actions.push(ExternalShellAction::Finish {
                                    id: shell_id,
                                    status,
                                    exit_code: None,
                                    summary,
                                });
                            }
                            _ => {}
                        }
                    }
                } else if !task_id.is_some_and(|tid| state.ignored_task_ids.contains(tid)) {
                    let resolved_call_id = explicit_call_id
                        .map(str::to_string)
                        .or_else(|| {
                            task_id.and_then(|tid| state.task_id_to_call_id.get(tid).cloned())
                        })
                        .or_else(|| task_id.map(str::to_string));

                    if let Some(call_id) = resolved_call_id {
                        if state.non_subagent_tools.contains(&call_id)
                            || task_type_raw.is_some_and(is_non_subagent_task_type)
                        {
                            if let Some(tid) = task_id {
                                state.ignored_task_ids.insert(tid.to_string());
                            }
                        } else {
                            if let (Some(tid), Some(cid)) = (task_id, explicit_call_id)
                                && tid != cid
                            {
                                state
                                    .task_id_to_call_id
                                    .insert(tid.to_string(), cid.to_string());
                            }
                            let desc_hint = val
                                .get("description")
                                .and_then(JsonValue::as_str)
                                .filter(|s| !s.trim().is_empty());
                            let type_hint = val
                                .get("subagent_type")
                                .and_then(JsonValue::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| {
                                    val.get("task_type")
                                        .and_then(JsonValue::as_str)
                                        .filter(|s| !s.trim().is_empty())
                                });
                            let prompt_hint = val
                                .get("prompt")
                                .and_then(JsonValue::as_str)
                                .filter(|s| !s.trim().is_empty());

                            let parse_tokens = || -> Option<i64> {
                                val.pointer("/usage/total_tokens")
                                    .or_else(|| val.get("total_tokens"))
                                    .or_else(|| val.get("tokens_used"))
                                    .and_then(JsonValue::as_i64)
                            };
                            let parse_tool_uses = || -> Option<u32> {
                                val.pointer("/usage/tool_uses")
                                    .or_else(|| val.get("tool_uses"))
                                    .and_then(JsonValue::as_u64)
                                    .and_then(|n| u32::try_from(n).ok())
                            };

                            match subtype {
                                Some("task_started") => {
                                    if state.pending_subagents.contains_key(&call_id)
                                        || type_hint.is_some()
                                    {
                                        ensure_claude_subagent_started(
                                            &call_id,
                                            desc_hint,
                                            type_hint,
                                            prompt_hint,
                                            state,
                                            &mut subagent_actions,
                                        );
                                    } else if let Some(tid) = task_id {
                                        state.ignored_task_ids.insert(tid.to_string());
                                    }
                                }
                                Some("task_progress") => {
                                    if state.subagents.contains_key(&call_id)
                                        || state.pending_subagents.contains_key(&call_id)
                                    {
                                        ensure_claude_subagent_started(
                                            &call_id,
                                            desc_hint,
                                            type_hint,
                                            prompt_hint,
                                            state,
                                            &mut subagent_actions,
                                        );
                                        let sub_fallback = state.subagents.get(&call_id).map(|s| {
                                            (
                                                s.tokens_in
                                                    .saturating_add(s.tokens_out)
                                                    .saturating_add(s.cache_read)
                                                    .saturating_add(s.cache_write),
                                                s.tool_uses,
                                            )
                                        });
                                        let tokens_used = parse_tokens().or_else(|| {
                                            sub_fallback.and_then(|(t, _)| (t > 0).then_some(t))
                                        });
                                        let tool_uses = parse_tool_uses()
                                            .or_else(|| sub_fallback.map(|(_, u)| u));
                                        subagent_actions.push(ExternalSubagentAction::Progress {
                                            call_id,
                                            tokens_used,
                                            tool_uses,
                                        });
                                    }
                                }
                                Some("task_notification") => {
                                    if state.subagents.contains_key(&call_id)
                                        || state.pending_subagents.contains_key(&call_id)
                                    {
                                        ensure_claude_subagent_started(
                                            &call_id,
                                            desc_hint,
                                            type_hint,
                                            prompt_hint,
                                            state,
                                            &mut subagent_actions,
                                        );
                                        let status = match val
                                            .get("status")
                                            .and_then(JsonValue::as_str)
                                            .unwrap_or("completed")
                                            .to_ascii_lowercase()
                                            .as_str()
                                        {
                                            "failed" | "error" => SessionStatus::Failed,
                                            "stopped" | "cancelled" | "canceled" => {
                                                SessionStatus::Detached
                                            }
                                            _ => SessionStatus::Completed,
                                        };
                                        let summary =
                                            ["summary", "result", "message"].iter().find_map(|k| {
                                                val.get(*k)
                                                    .and_then(JsonValue::as_str)
                                                    .map(str::trim)
                                                    .filter(|s| !s.is_empty())
                                                    .map(|s| truncate_summary(s, 16_000))
                                            });
                                        let (summary, fallback_tokens, fallback_tools) =
                                            if let Some(sub) = state.subagents.get_mut(&call_id) {
                                                sub.finished = true;
                                                flush_subagent_thinking(
                                                    &call_id,
                                                    sub,
                                                    &mut subagent_actions,
                                                );
                                                let sum = summary.or_else(|| {
                                                    (!sub.final_text.trim().is_empty()).then(|| {
                                                        truncate_summary(&sub.final_text, 16_000)
                                                    })
                                                });
                                                let tok = sub
                                                    .tokens_in
                                                    .saturating_add(sub.tokens_out)
                                                    .saturating_add(sub.cache_read)
                                                    .saturating_add(sub.cache_write);
                                                (sum, (tok > 0).then_some(tok), Some(sub.tool_uses))
                                            } else {
                                                (summary, None, None)
                                            };
                                        let tokens_used = parse_tokens().or(fallback_tokens);
                                        let tool_uses = parse_tool_uses().or(fallback_tools);
                                        subagent_actions.push(ExternalSubagentAction::Finish {
                                            call_id,
                                            status,
                                            summary,
                                            tokens_used,
                                            tool_uses,
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        "stream_event" => {
            if let Some(ev) = val.get("event") {
                state.saw_stream_event_in_msg = true;
                if ev.get("type").and_then(JsonValue::as_str) == Some("message_start") {
                    starts_new_assistant_message = true;
                    if let Some(mid) = ev
                        .get("message")
                        .and_then(|m| m.get("id"))
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        state.seen_assistant_msg_ids.insert(mid.to_string());
                    }
                }
                parse_stream_event(turn_id, ev, state, &mut events, &mut subagent_actions);
            }
        }
        "assistant" => {
            if let Some(message) = val.get("message") {
                if let Some(mid) = message
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if state.seen_assistant_msg_ids.insert(mid.to_string()) {
                        starts_new_assistant_message = true;
                    }
                } else if !state.saw_stream_event_in_msg
                    && !state.streamed_text_in_msg
                    && !state.streamed_thinking_in_msg
                {
                    starts_new_assistant_message = true;
                }
                parse_assistant_message(
                    turn_id,
                    message,
                    state,
                    &mut events,
                    &mut subagent_actions,
                );
            }
        }
        "user" => {
            if let Some(message) = val.get("message") {
                parse_user_tool_results(turn_id, message, state, &mut events);
            }
        }
        "control_request" => {
            control_request = Some(parse_control_request(&val));
        }
        "rate_limit_event" => {
            if let Some(quota) = crate::quota::parse_claude_rate_limit_event(&val) {
                state.quota_updates.push(quota);
            }
        }
        "result" => {
            if let Some(started) = state.thinking_started.take() {
                let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                events.push(HarnessEvent::ThinkingDone {
                    turn_id: turn_id.to_string(),
                    duration_ms,
                });
            }
            let is_error = val
                .get("is_error")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false);
            let result_text = val
                .get("result")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();

            if !is_error && state.final_text.is_empty() && !result_text.is_empty() {
                state.final_text.push_str(result_text);
                events.push(HarnessEvent::TextDelta {
                    turn_id: turn_id.to_string(),
                    text: result_text.to_string(),
                });
            }

            // Capture context window and full per-model usage/cost if reported under `modelUsage`.
            let mut model_usage_cost = 0.0_f64;
            let mut mu_in = 0_i64;
            let mut mu_out = 0_i64;
            let mut mu_cr = 0_i64;
            let mut mu_cw = 0_i64;
            if let Some(model_usage) = val.get("modelUsage").and_then(JsonValue::as_object) {
                let mut active_cw: Option<i64> = None;
                let mut max_cw: i64 = 0;
                for (model_key, entry) in model_usage {
                    if let Some(cw) = entry.get("contextWindow").and_then(JsonValue::as_i64)
                        && cw > 0
                    {
                        if state
                            .active_model
                            .as_deref()
                            .is_some_and(|am| am.eq_ignore_ascii_case(model_key))
                        {
                            active_cw = Some(cw);
                        }
                        max_cw = max_cw.max(cw);
                    }
                    if let Some(c) = entry.get("costUSD").and_then(JsonValue::as_f64)
                        && c.is_finite()
                        && c > 0.0
                    {
                        model_usage_cost += c;
                    }
                    mu_in += entry
                        .get("inputTokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                    mu_out += entry
                        .get("outputTokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                    mu_cr += entry
                        .get("cacheReadInputTokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                    mu_cw += entry
                        .get("cacheCreationInputTokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                }
                if let Some(cw) = active_cw.or((max_cw > 0).then_some(max_cw)) {
                    state.context_limit = cw;
                }
            }

            let raw_cost = val
                .get("total_cost_usd")
                .or_else(|| val.get("cost_usd"))
                .and_then(JsonValue::as_f64)
                .unwrap_or(0.0);
            let cost_usd = if raw_cost > 0.0 {
                raw_cost
            } else {
                model_usage_cost
            };

            let has_mu_tokens = mu_in > 0 || mu_out > 0 || mu_cr > 0 || mu_cw > 0;
            let usage_has_tokens = val.get("usage").is_some_and(|u| {
                u.get("input_tokens")
                    .and_then(JsonValue::as_i64)
                    .unwrap_or(0)
                    > 0
                    || u.get("output_tokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0)
                        > 0
                    || u.get("cache_read_input_tokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0)
                        > 0
                    || u.get("cache_creation_input_tokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0)
                        > 0
            });
            let ctx_override = (state.last_context_used > 0).then_some(state.last_context_used);
            if let Some(usage) = val.get("usage")
                && (usage_has_tokens || !has_mu_tokens)
                && let Some(ev) =
                    parse_claude_usage(turn_id, usage, state.context_limit, cost_usd, ctx_override)
            {
                events.push(ev);
            } else if has_mu_tokens || cost_usd > 0.0 {
                let context_used = ctx_override.unwrap_or(mu_in + mu_cr + mu_cw);
                events.push(HarnessEvent::UsageUpdated {
                    turn_id: turn_id.to_string(),
                    tokens_in: mu_in,
                    tokens_out: mu_out,
                    cache_read: mu_cr,
                    cache_write: mu_cw,
                    context_used,
                    context_limit: state.context_limit,
                    cost_usd,
                });
            }

            if is_error {
                let err_msg = if !result_text.is_empty() {
                    result_text.to_string()
                } else {
                    val.get("errors")
                        .and_then(JsonValue::as_array)
                        .and_then(|a| a.first())
                        .and_then(JsonValue::as_str)
                        .unwrap_or("Claude Code returned an error result")
                        .to_string()
                };
                turn_completed = Some(Err(err_msg));
            } else {
                turn_completed = Some(Ok(()));
            }
        }
        _ => {}
    }

    Ok(ClaudeParsedLine {
        events,
        subagent_actions,
        shell_actions,
        control_request,
        turn_completed,
        starts_new_assistant_message,
    })
}

fn parse_stream_event(
    turn_id: &str,
    ev: &JsonValue,
    state: &mut ClaudeStreamState,
    events: &mut Vec<HarnessEvent>,
    subagent_actions: &mut Vec<ExternalSubagentAction>,
) {
    let ev_type = ev
        .get("type")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();

    match ev_type {
        "content_block_start" => {
            if let Some(block) = ev.get("content_block") {
                let block_type = block
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                match block_type {
                    "tool_use" => {
                        let call_id = block
                            .get("id")
                            .and_then(JsonValue::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(blirp_core::new_id);
                        let name = block
                            .get("name")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                        record_pending_claude_subagent(
                            state,
                            &call_id,
                            &name,
                            &input,
                            subagent_actions,
                        );
                        if state.started_tool_calls.insert(call_id.clone()) {
                            if is_empty_json_object(&input) {
                                state.tool_input_empty.insert(call_id.clone());
                            }
                            state.tool_starts.insert(call_id.clone(), Instant::now());
                            events.push(HarnessEvent::ToolCallStarted {
                                turn_id: turn_id.to_string(),
                                call_id,
                                category: classify_tool_category(&name),
                                name,
                                input_preview: input,
                            });
                        }
                    }
                    "thinking" => {
                        state.thinking_started = Some(Instant::now());
                    }
                    _ => {}
                }
            }
        }
        "content_block_delta" => {
            if let Some(delta) = ev.get("delta") {
                let delta_type = delta
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                match delta_type {
                    "text_delta" => {
                        if let Some(text) = delta.get("text").and_then(JsonValue::as_str)
                            && !text.is_empty()
                        {
                            state.streamed_text_in_msg = true;
                            state.final_text.push_str(text);
                            events.push(HarnessEvent::TextDelta {
                                turn_id: turn_id.to_string(),
                                text: text.to_string(),
                            });
                        }
                    }
                    "thinking_delta" => {
                        if let Some(text) = delta
                            .get("thinking")
                            .or_else(|| delta.get("text"))
                            .and_then(JsonValue::as_str)
                            && !text.is_empty()
                        {
                            if state.thinking_started.is_none() {
                                state.thinking_started = Some(Instant::now());
                            }
                            state.streamed_thinking_in_msg = true;
                            events.push(HarnessEvent::ThinkingDelta {
                                turn_id: turn_id.to_string(),
                                text: text.to_string(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        "content_block_stop" => {
            if let Some(started) = state.thinking_started.take() {
                let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                events.push(HarnessEvent::ThinkingDone {
                    turn_id: turn_id.to_string(),
                    duration_ms,
                });
            }
        }
        _ => {}
    }
}

fn parse_assistant_message(
    turn_id: &str,
    message: &JsonValue,
    state: &mut ClaudeStreamState,
    events: &mut Vec<HarnessEvent>,
    subagent_actions: &mut Vec<ExternalSubagentAction>,
) {
    if let Some(blocks) = message.get("content").and_then(JsonValue::as_array) {
        for block in blocks {
            let block_type = block
                .get("type")
                .and_then(JsonValue::as_str)
                .unwrap_or_default();
            match block_type {
                "text" => {
                    if !state.streamed_text_in_msg
                        && let Some(text) = block.get("text").and_then(JsonValue::as_str)
                        && !text.is_empty()
                    {
                        state.final_text.push_str(text);
                        events.push(HarnessEvent::TextDelta {
                            turn_id: turn_id.to_string(),
                            text: text.to_string(),
                        });
                    }
                }
                "thinking" => {
                    if !state.streamed_thinking_in_msg
                        && let Some(text) = block
                            .get("thinking")
                            .or_else(|| block.get("text"))
                            .and_then(JsonValue::as_str)
                        && !text.is_empty()
                    {
                        events.push(HarnessEvent::ThinkingDelta {
                            turn_id: turn_id.to_string(),
                            text: text.to_string(),
                        });
                        events.push(HarnessEvent::ThinkingDone {
                            turn_id: turn_id.to_string(),
                            duration_ms: 0,
                        });
                    }
                }
                "tool_use" => {
                    let call_id = block
                        .get("id")
                        .and_then(JsonValue::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(blirp_core::new_id);
                    let name = block
                        .get("name")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                    record_pending_claude_subagent(
                        state,
                        &call_id,
                        &name,
                        &input,
                        subagent_actions,
                    );
                    let first_start = state.started_tool_calls.insert(call_id.clone());
                    let enriched = !first_start
                        && input.as_object().is_some_and(|m| !m.is_empty())
                        && state.tool_input_empty.remove(&call_id);
                    if first_start || enriched {
                        if first_start {
                            state.tool_starts.insert(call_id.clone(), Instant::now());
                        }
                        if let Some(edit) = extract_pending_claude_edit(&name, &input) {
                            state.pending_edits.insert(call_id.clone(), edit);
                        }
                        if classify_tool_category(&name) == blirp_core::model::ToolCategory::Shell
                            && let Some(cmd) = input
                                .get("command")
                                .and_then(JsonValue::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        {
                            let desc = input
                                .get("description")
                                .and_then(JsonValue::as_str)
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty());
                            state
                                .shell_commands
                                .insert(call_id.clone(), (cmd.to_string(), desc));
                        }
                        if name.eq_ignore_ascii_case("TodoWrite")
                            && let Some(todos) = input.get("todos").and_then(JsonValue::as_array)
                        {
                            let items: Vec<BoardItem> = todos
                                .iter()
                                .enumerate()
                                .filter_map(|(idx, t)| {
                                    let title = t
                                        .get("content")
                                        .or_else(|| t.get("title"))
                                        .and_then(JsonValue::as_str)?
                                        .trim()
                                        .to_string();
                                    if title.is_empty() {
                                        return None;
                                    }
                                    let id = t
                                        .get("id")
                                        .and_then(JsonValue::as_str)
                                        .map(str::to_string)
                                        .unwrap_or_else(|| format!("todo-{}", idx + 1));
                                    let status = match t
                                        .get("status")
                                        .and_then(JsonValue::as_str)
                                        .unwrap_or("pending")
                                        .to_ascii_lowercase()
                                        .as_str()
                                    {
                                        "completed" | "done" => BoardStatus::Done,
                                        "in_progress" | "in-progress" => BoardStatus::InProgress,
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
                        events.push(HarnessEvent::ToolCallStarted {
                            turn_id: turn_id.to_string(),
                            call_id,
                            category: classify_tool_category(&name),
                            name,
                            input_preview: input,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    // Reset per-message dedupe flags so subsequent assistant messages in a
    // multi-tool turn are processed independently.
    state.streamed_text_in_msg = false;
    state.streamed_thinking_in_msg = false;
    state.saw_stream_event_in_msg = false;

    if let Some(usage) = message.get("usage") {
        let tokens_in = usage
            .get("input_tokens")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0);
        let cache_read = usage
            .get("cache_read_input_tokens")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0);
        let cache_write = usage
            .get("cache_creation_input_tokens")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0);
        let ctx = tokens_in + cache_read + cache_write;
        if ctx > 0 {
            state.last_context_used = ctx;
        }
        if let Some(ev) = parse_claude_usage(turn_id, usage, state.context_limit, 0.0, Some(ctx)) {
            events.push(ev);
        }
    }
}

fn parse_user_tool_results(
    turn_id: &str,
    message: &JsonValue,
    state: &mut ClaudeStreamState,
    events: &mut Vec<HarnessEvent>,
) {
    let Some(blocks) = message.get("content").and_then(JsonValue::as_array) else {
        return;
    };
    for block in blocks {
        if block.get("type").and_then(JsonValue::as_str) != Some("tool_result") {
            continue;
        }
        let call_id = block
            .get("tool_use_id")
            .and_then(JsonValue::as_str)
            .unwrap_or("claude-tool")
            .to_string();
        let is_error = block
            .get("is_error")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let text = extract_tool_result_text(block.get("content"));
        let duration_ms = state
            .tool_starts
            .remove(&call_id)
            .map(|t| i64::try_from(t.elapsed().as_millis()).unwrap_or(0))
            .unwrap_or(0);

        if !text.is_empty() {
            events.push(HarnessEvent::ToolOutputDelta {
                turn_id: turn_id.to_string(),
                call_id: call_id.clone(),
                stream: if is_error {
                    OutputStream::Stderr
                } else {
                    OutputStream::Stdout
                },
                chunk: text.clone(),
            });
        }
        let summary = if text.is_empty() {
            if is_error {
                "tool error".to_string()
            } else {
                "completed".to_string()
            }
        } else {
            truncate_summary(&text, 240)
        };
        let pending_edit = state.pending_edits.remove(&call_id);
        if !is_error && let Some(edit) = pending_edit {
            let diff = crate::diff::compute_diff_default(&edit.old_text, &edit.new_text);
            if !diff.hunks.is_empty() {
                events.push(HarnessEvent::FileDiff {
                    turn_id: turn_id.to_string(),
                    call_id: call_id.clone(),
                    path: edit.path,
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
        events.push(HarnessEvent::ToolCallFinished {
            turn_id: turn_id.to_string(),
            call_id,
            ok: !is_error,
            duration_ms,
            summary,
        });
    }
}

fn parse_control_request(val: &JsonValue) -> ClaudeControlRequest {
    let request_id = val
        .get("request_id")
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .unwrap_or_else(blirp_core::new_id);
    let req_obj = val.get("request").unwrap_or(&JsonValue::Null);
    let subtype = req_obj
        .get("subtype")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_string();
    let tool_name = req_obj
        .get("tool_name")
        .or_else(|| req_obj.get("toolName"))
        .and_then(JsonValue::as_str)
        .unwrap_or("tool")
        .to_string();
    let input = req_obj.get("input").cloned().unwrap_or_else(|| json!({}));

    let pending = if subtype == "can_use_tool" {
        let call_id = req_obj
            .get("tool_use_id")
            .or_else(|| req_obj.get("call_id"))
            .and_then(JsonValue::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| request_id.clone());
        if tool_name == "AskUserQuestion" {
            let questions = crate::tools::parse_user_questions(&input);
            let summary = if !questions.is_empty() {
                crate::tools::summarize_user_questions(&questions)
            } else {
                req_obj
                    .get("decision_reason")
                    .or_else(|| req_obj.get("description"))
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| truncate_summary(s, 200))
                    .unwrap_or_else(|| "Claude has a question".to_string())
            };
            Some(PendingApproval {
                request_id: request_id.clone(),
                call_id,
                tool: "ask_user".to_string(),
                summary,
                command_or_path: None,
                risk: blirp_core::model::RiskLevel::Low,
                created_at: blirp_core::now_ms(),
                questions,
                session_id: None,
            })
        } else {
            let command_or_path = extract_command_or_path(&input);
            let summary = req_obj
                .get("decision_reason")
                .or_else(|| req_obj.get("description"))
                .and_then(JsonValue::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| truncate_summary(s, 200))
                .unwrap_or_else(|| match &command_or_path {
                    Some(target) => format!("{tool_name}: {}", truncate_summary(target, 160)),
                    None => format!("Approve {tool_name}"),
                });
            let risk = classify_risk(&tool_name, command_or_path.as_deref());
            Some(PendingApproval {
                request_id: request_id.clone(),
                call_id,
                tool: tool_name.clone(),
                summary,
                command_or_path,
                risk,
                created_at: blirp_core::now_ms(),
                questions: Vec::new(),
                session_id: None,
            })
        }
    } else {
        None
    };

    ClaudeControlRequest {
        request_id,
        subtype,
        tool_name,
        input,
        pending,
    }
}

fn extract_command_or_path(input: &JsonValue) -> Option<String> {
    for key in [
        "command",
        "file_path",
        "path",
        "notebook_path",
        "pattern",
        "url",
    ] {
        if let Some(s) = input.get(key).and_then(JsonValue::as_str)
            && !s.trim().is_empty()
        {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_tool_result_text(content: Option<&JsonValue>) -> String {
    match content {
        Some(JsonValue::String(s)) => s.clone(),
        Some(JsonValue::Array(arr)) => {
            let mut out = String::new();
            for item in arr {
                if let Some(t) = item.get("text").and_then(JsonValue::as_str) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn parse_claude_usage(
    turn_id: &str,
    usage: &JsonValue,
    context_limit: i64,
    cost_usd: f64,
    context_used_override: Option<i64>,
) -> Option<HarnessEvent> {
    let tokens_in = usage
        .get("input_tokens")
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);
    let tokens_out = usage
        .get("output_tokens")
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);
    let cache_write = usage
        .get("cache_creation_input_tokens")
        .and_then(JsonValue::as_i64)
        .unwrap_or(0);

    if tokens_in == 0 && tokens_out == 0 && cache_read == 0 && cache_write == 0 && cost_usd == 0.0 {
        return None;
    }

    let context_used = context_used_override.unwrap_or(tokens_in + cache_read + cache_write);
    Some(HarnessEvent::UsageUpdated {
        turn_id: turn_id.to_string(),
        tokens_in,
        tokens_out,
        cache_read,
        cache_write,
        context_used,
        context_limit,
        cost_usd,
    })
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

async fn recv_steer(steer: Option<&RuntimeSteerQueue>) -> RuntimeSteerMessage {
    match steer {
        Some(s) => s.recv().await,
        None => std::future::pending().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn cancel_claude_turn(
    turn_id: &str,
    mut stdin: tokio::process::ChildStdin,
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    child: &mut RuntimeChild,
    stderr_task: &mut Option<tokio::task::JoinHandle<String>>,
    tx: &UnboundedSender<HarnessEvent>,
    state: &mut ClaudeStreamState,
    external_subagent: Option<&ExternalSubagentCallback>,
    external_shell: Option<&ExternalShellCallback>,
) -> Result<RuntimeTurnResult, RuntimeError> {
    let interrupt = json!({
        "type": "control_request",
        "request_id": blirp_core::new_id(),
        "request": { "subtype": "interrupt" }
    });
    let _ = write_json_line(&mut stdin, &interrupt).await;
    let _ = tokio::time::timeout(Duration::from_millis(1500), async {
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(parsed) = parse_claude_line(turn_id, trimmed, state) {
                for ev in parsed.events {
                    let _ = tx.send(ev);
                }
                dispatch_subagent_actions(external_subagent, parsed.subagent_actions);
                dispatch_shell_actions(external_shell, parsed.shell_actions);
                if parsed.turn_completed.is_some() {
                    break;
                }
            }
        }
    })
    .await;
    dispatch_subagent_actions(external_subagent, finalize_open_subagents(state, true));

    drop(stdin);
    child.shutdown_gracefully(Duration::from_millis(400)).await;
    if let Some(handle) = stderr_task.take() {
        let _ = tokio::time::timeout(Duration::from_millis(200), handle).await;
    }
    if state.external_session_id.is_some() {
        Ok(RuntimeTurnResult {
            external_session_id: state.external_session_id.take(),
            final_text: std::mem::take(&mut state.final_text),
            stop_reason: StopReason::Cancelled,
            quota_updates: std::mem::take(&mut state.quota_updates),
            discovered_commands: std::mem::take(&mut state.discovered_commands),
        })
    } else {
        Err(RuntimeError::Cancelled)
    }
}

/// Run a single turn against the official `claude` CLI over bidirectional
/// `stream-json` stdio streams.
pub async fn run_turn(
    config: &Config,
    req: RuntimeTurnRequest,
    tx: UnboundedSender<HarnessEvent>,
    approve: Arc<ApprovalResponder>,
    cancel: CancellationToken,
) -> Result<RuntimeTurnResult, RuntimeError> {
    let provider_cfg = config.providers.get("claude_code");
    let binary = provider_cfg
        .and_then(|p| p.command.as_deref())
        .unwrap_or("claude");
    let extra_args: &[String] = provider_cfg.map_or(&[], |p| p.args.as_slice());
    let mcp_servers = super::merge_mcp_servers(
        crate::tools::mcp::collect_effective_mcp_servers(&req.cwd, config),
        &req.extra_mcp_servers,
    );
    let effective_hooks = crate::hooks::collect_effective_hooks(&req.cwd, &req.blirp_home, config);
    let sys_prompt = req
        .system_prompt
        .as_deref()
        .filter(|s| !s.trim().is_empty());
    let (mcp_config_path, settings_path, system_prompt_file) =
        match blirp_core::paths::Paths::at(&req.blirp_home).launch_dir(&req.session_id) {
            Ok(dir) => {
                if std::fs::create_dir_all(&dir).is_ok() {
                    let mcp_path = {
                        let path = dir.join("claude-mcp.json");
                        let payload = build_claude_mcp_config_json(&mcp_servers);
                        serde_json::to_vec_pretty(&payload)
                            .ok()
                            .and_then(|bytes| std::fs::write(&path, bytes).ok())
                            .map(|()| path)
                    };
                    let s_path = crate::hooks::build_claude_settings_hooks_json(&effective_hooks)
                        .and_then(|payload| {
                            let path = dir.join("claude-settings.json");
                            serde_json::to_vec_pretty(&payload)
                                .ok()
                                .and_then(|bytes| std::fs::write(&path, bytes).ok())
                                .map(|()| path)
                        });
                    let sys_path = sys_prompt
                        .filter(|sys| sys.chars().count() > CLAUDE_INLINE_SYSTEM_PROMPT_MAX_CHARS)
                        .and_then(|sys| {
                            let path = dir.join("claude-system-prompt.md");
                            std::fs::write(&path, sys).ok().map(|()| path)
                        });
                    (mcp_path, s_path, sys_path)
                } else {
                    (None, None, None)
                }
            }
            Err(_) => (None, None, None),
        };
    let args = build_claude_args_with_settings(
        &req,
        extra_args,
        mcp_config_path.as_deref(),
        settings_path.as_deref(),
        system_prompt_file.as_deref(),
    );

    let mut child = spawn_runtime_stdio(binary, &args, &req.cwd, &req.extra_env)?;
    let mut stdin = child
        .child
        .stdin
        .take()
        .ok_or_else(|| RuntimeError::Spawn("claude stdin pipe unavailable".into()))?;
    let stdout = child
        .child
        .stdout
        .take()
        .ok_or_else(|| RuntimeError::Spawn("claude stdout pipe unavailable".into()))?;
    let stderr = child
        .child
        .stderr
        .take()
        .ok_or_else(|| RuntimeError::Spawn("claude stderr pipe unavailable".into()))?;

    let mut stderr_task = Some(spawn_stderr_drain(stderr, "claude_code"));
    let mut lines = BufReader::new(stdout).lines();
    let mut state = ClaudeStreamState {
        external_session_id: req.external_session_id.clone(),
        active_model: req.model_id.clone(),
        context_limit: initial_context_limit(req.model_id.as_deref()),
        ..ClaudeStreamState::default()
    };

    // Send the initial user prompt message over stream-json stdin.
    // If starting a fresh CLI session with a resume/rewind handoff, prepend it cleanly.
    let initial_prompt = if req.external_session_id.is_none()
        && let Some(handoff) = req
            .resume_handoff
            .as_deref()
            .filter(|h| !h.trim().is_empty())
    {
        format!("{handoff}\n\n{}", req.prompt)
    } else {
        req.prompt.clone()
    };
    let user_msg = build_claude_user_message(
        &initial_prompt,
        &req.cwd,
        &req.blirp_home,
        &req.session_id,
        &req.attachments,
    );
    write_json_line(&mut stdin, &user_msg).await?;

    let mut turn_outcome: Option<Result<(), String>> = None;
    let mut unacked_steers: Vec<RuntimeSteerMessage> = Vec::new();

    while turn_outcome.is_none() {
        let next_line = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return cancel_claude_turn(
                    &req.turn_id,
                    stdin,
                    &mut lines,
                    &mut child,
                    &mut stderr_task,
                    &tx,
                    &mut state,
                    req.external_subagent.as_ref(),
                    req.external_shell.as_ref(),
                )
                .await;
            }
            steer_msg = recv_steer(req.steer.as_ref()) => {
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
                let steer_text = format_claude_steer_text(&steer_msg, &board);
                let msg = build_claude_user_message(
                    &steer_text,
                    &req.cwd,
                    &req.blirp_home,
                    &req.session_id,
                    &steer_msg.attachments,
                );
                if let Err(err) = write_json_line(&mut stdin, &msg).await {
                    unacked_steers.push(steer_msg);
                    requeue_unacked_steers(req.steer.as_ref(), &mut unacked_steers);
                    return Err(err);
                }
                unacked_steers.push(steer_msg);
                continue;
            }
            res = lines.next_line() => {
                match res {
                    Ok(line) => line,
                    Err(e) => {
                        requeue_unacked_steers(req.steer.as_ref(), &mut unacked_steers);
                        return Err(RuntimeError::Protocol(format!("read claude stdout: {e}")));
                    }
                }
            }
        };

        let Some(line) = next_line else {
            requeue_unacked_steers(req.steer.as_ref(), &mut unacked_steers);
            dispatch_subagent_actions(
                req.external_subagent.as_ref(),
                finalize_open_subagents(&mut state, true),
            );
            let detail = collect_exit_detail(&mut child, &mut stderr_task).await;
            return Err(RuntimeError::Exited(format!(
                "claude exited before emitting result: {detail}"
            )));
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let prev_quota_len = state.quota_updates.len();
        let parsed = match parse_claude_line(&req.turn_id, trimmed, &mut state) {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!(error = %e, line = %trimmed, "ignoring non-JSON claude line");
                continue;
            }
        };
        if let Some(ref qt) = req.quota {
            for q in &state.quota_updates[prev_quota_len..] {
                qt.record(q.clone());
            }
        }

        if !unacked_steers.is_empty() && parsed_line_acks_claude_steer(&parsed) {
            unacked_steers.clear();
        }
        for ev in parsed.events {
            let _ = tx.send(ev);
        }
        dispatch_subagent_actions(req.external_subagent.as_ref(), parsed.subagent_actions);
        dispatch_shell_actions(req.external_shell.as_ref(), parsed.shell_actions);

        if let Some(ctrl) = parsed.control_request {
            if let Some(pending) = ctrl.pending {
                let fut = (approve)(pending);
                let (decision, msg) = tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        return cancel_claude_turn(
                            &req.turn_id,
                            stdin,
                            &mut lines,
                            &mut child,
                            &mut stderr_task,
                            &tx,
                            &mut state,
                            req.external_subagent.as_ref(),
                            req.external_shell.as_ref(),
                        )
                        .await;
                    }
                    decision = fut => decision,
                };
                let reply = build_claude_control_response(
                    &ctrl.request_id,
                    &ctrl.input,
                    decision,
                    msg.as_deref(),
                );
                if let Err(err) = write_json_line(&mut stdin, &reply).await {
                    requeue_unacked_steers(req.steer.as_ref(), &mut unacked_steers);
                    return Err(err);
                }
            } else {
                let err_reply = json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "error",
                        "request_id": ctrl.request_id,
                        "error": format!("unsupported control_request subtype: {}", ctrl.subtype),
                    }
                });
                if let Err(err) = write_json_line(&mut stdin, &err_reply).await {
                    requeue_unacked_steers(req.steer.as_ref(), &mut unacked_steers);
                    return Err(err);
                }
            }
        }

        if parsed.turn_completed.is_some() {
            turn_outcome = parsed.turn_completed;
        }
    }

    if !unacked_steers.is_empty() {
        requeue_unacked_steers(req.steer.as_ref(), &mut unacked_steers);
    }

    dispatch_subagent_actions(
        req.external_subagent.as_ref(),
        finalize_open_subagents(&mut state, matches!(turn_outcome, Some(Err(_)) | None)),
    );

    drop(stdin);
    child.shutdown_gracefully(Duration::from_millis(800)).await;
    if let Some(handle) = stderr_task.take() {
        let _ = tokio::time::timeout(Duration::from_millis(200), handle).await;
    }

    match turn_outcome {
        Some(Ok(())) => Ok(RuntimeTurnResult {
            external_session_id: state.external_session_id,
            final_text: state.final_text,
            stop_reason: StopReason::EndTurn,
            quota_updates: state.quota_updates,
            discovered_commands: state.discovered_commands,
        }),
        Some(Err(err)) => Err(RuntimeError::Protocol(err)),
        None => Err(RuntimeError::Exited(
            "claude stream terminated without result".into(),
        )),
    }
}

fn format_claude_steer_text(
    steer_msg: &RuntimeSteerMessage,
    board: &[blirp_core::model::BoardItem],
) -> String {
    let framed = match steer_msg.kind {
        super::SteerKind::SystemNotice => {
            crate::context::format_subagent_notification_steer(&steer_msg.text, None, board, false)
        }
        super::SteerKind::User => {
            crate::context::format_mid_turn_steer(&steer_msg.text, None, board, false)
        }
    };
    if framed.is_empty() {
        steer_msg.text.clone()
    } else {
        framed
    }
}

fn parsed_line_acks_claude_steer(parsed: &ClaudeParsedLine) -> bool {
    parsed.turn_completed.is_none() && parsed.starts_new_assistant_message
}

fn requeue_unacked_steers(
    steer: Option<&RuntimeSteerQueue>,
    unacked_steers: &mut Vec<RuntimeSteerMessage>,
) {
    if let Some(q) = steer {
        for m in unacked_steers.drain(..).rev() {
            q.push_front(m);
        }
    }
}

fn extract_pending_claude_edit(tool_name: &str, input: &JsonValue) -> Option<PendingClaudeEdit> {
    let obj = input.as_object()?;
    let path = obj
        .get("file_path")
        .or_else(|| obj.get("path"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    match tool_name {
        "Edit" | "edit_file" | "StrReplace" => {
            let old_text = obj
                .get("old_string")
                .or_else(|| obj.get("old_str"))
                .and_then(JsonValue::as_str)?
                .to_string();
            let new_text = obj
                .get("new_string")
                .or_else(|| obj.get("new_str"))
                .and_then(JsonValue::as_str)?
                .to_string();
            Some(PendingClaudeEdit {
                path,
                old_text,
                new_text,
            })
        }
        "Write" | "write_file" => {
            let new_text = obj.get("content").and_then(JsonValue::as_str)?.to_string();
            Some(PendingClaudeEdit {
                path,
                old_text: String::new(),
                new_text,
            })
        }
        "MultiEdit" => {
            let edits = obj.get("edits").and_then(JsonValue::as_array)?;
            let mut old_parts = Vec::new();
            let mut new_parts = Vec::new();
            for e in edits {
                if let (Some(o), Some(n)) = (
                    e.get("old_string").and_then(JsonValue::as_str),
                    e.get("new_string").and_then(JsonValue::as_str),
                ) {
                    old_parts.push(o);
                    new_parts.push(n);
                }
            }
            if old_parts.is_empty() {
                return None;
            }
            Some(PendingClaudeEdit {
                path,
                old_text: old_parts.join("\n...\n"),
                new_text: new_parts.join("\n...\n"),
            })
        }
        _ => None,
    }
}

/// Run Claude Code's native `/compact [focus]` slash command on an existing
/// resumed `external_session_id` over `stream-json` (without
/// `--disable-slash-commands` so `/compact` executes natively).
#[allow(clippy::too_many_arguments)]
pub async fn compact_session(
    config: &Config,
    cwd: &Path,
    external_session_id: &str,
    model_id: Option<&str>,
    focus: Option<&str>,
    prior_context_used: i64,
    extra_env: &[(String, String)],
    quota: Option<crate::quota::QuotaTracker>,
    cancel: CancellationToken,
) -> Result<super::RuntimeCompactResult, RuntimeError> {
    let provider_cfg = config.providers.get("claude_code");
    let binary = provider_cfg
        .and_then(|p| p.command.as_deref())
        .unwrap_or("claude");
    let mut args = vec![
        "-p".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--setting-sources".to_string(),
        String::new(),
        "--strict-mcp-config".to_string(),
        "--resume".to_string(),
        external_session_id.to_string(),
    ];
    if let Some(model) = model_id.filter(|m| !m.trim().is_empty()) {
        args.push("--model".to_string());
        args.push(model.to_string());
    }
    if let Some(cfg) = provider_cfg {
        args.extend(cfg.args.iter().cloned());
    }

    let mut child = spawn_runtime_stdio(binary, &args, cwd, extra_env)?;
    let mut stdin = child
        .child
        .stdin
        .take()
        .ok_or_else(|| RuntimeError::Spawn("claude stdin pipe unavailable".into()))?;
    let stdout = child
        .child
        .stdout
        .take()
        .ok_or_else(|| RuntimeError::Spawn("claude stdout pipe unavailable".into()))?;
    let stderr = child
        .child
        .stderr
        .take()
        .ok_or_else(|| RuntimeError::Spawn("claude stderr pipe unavailable".into()))?;
    let mut stderr_task = Some(spawn_stderr_drain(stderr, "claude_code_compact"));
    let mut lines = BufReader::new(stdout).lines();

    let cmd_text = match focus.map(str::trim).filter(|s| !s.is_empty()) {
        Some(f) => format!("/compact {f}"),
        None => "/compact".to_string(),
    };
    let user_msg = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": cmd_text,
        }
    });
    write_json_line(&mut stdin, &user_msg).await?;

    let mut state = ClaudeStreamState {
        external_session_id: Some(external_session_id.to_string()),
        active_model: model_id.map(str::to_string),
        context_limit: initial_context_limit(model_id),
        last_context_used: prior_context_used,
        ..ClaudeStreamState::default()
    };
    let turn_id = blirp_core::new_id();
    let mut turn_outcome: Option<Result<(), String>> = None;

    while turn_outcome.is_none() {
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
            res = lines.next_line() => {
                res.map_err(|e| RuntimeError::Protocol(format!("read claude compact stdout: {e}")))?
            }
        };
        let Some(line) = next_line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let prev_quota_len = state.quota_updates.len();
        let Ok(parsed) = parse_claude_line(&turn_id, trimmed, &mut state) else {
            continue;
        };
        if let Some(ref qt) = quota {
            for q in &state.quota_updates[prev_quota_len..] {
                qt.record(q.clone());
            }
        }
        if parsed.turn_completed.is_some() {
            turn_outcome = parsed.turn_completed;
        }
    }

    drop(stdin);
    child.shutdown_gracefully(Duration::from_millis(800)).await;
    if let Some(handle) = stderr_task.take() {
        let _ = tokio::time::timeout(Duration::from_millis(200), handle).await;
    }

    if let Some(Err(err)) = turn_outcome {
        return Err(RuntimeError::Protocol(err));
    }

    let before_tokens = state.compact_pre_tokens.unwrap_or(prior_context_used);
    let after_tokens = if state.last_context_used > 0 && state.last_context_used < before_tokens {
        state.last_context_used
    } else {
        (before_tokens / 4).max(0)
    };
    let summary_preview = if !state.final_text.trim().is_empty() {
        truncate_summary(state.final_text.trim(), 240)
    } else {
        "Claude Code compacted conversation context".to_string()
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
    use blirp_core::model::{RiskLevel, ToolCategory};

    #[test]
    fn build_claude_args_maps_modes_effort_and_optional_flags() {
        let req = RuntimeTurnRequest {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            cwd: std::path::PathBuf::from("."),
            prompt: "hi".into(),
            system_prompt: Some("Be concise.".into()),
            code_mode_delta_prompt: None,
            code_mode_active: false,
            model_id: Some("claude-opus-4-6".into()),
            effort: EffortLevel::Xhigh,
            permission_mode: PermissionMode::AutoEdit,
            external_session_id: Some("sess-abc".into()),
            extra_env: Vec::new(),
            attachments: Vec::new(),
            blirp_home: std::path::PathBuf::from(".blirp"),
            quota: None,
            steer: None,
            external_subagent: None,
            external_shell: None,
            resume_handoff: None,
            board_reader: None,
            extra_mcp_servers: Vec::new(),
            active_attached_subagents: None,
        };
        let mcp_path = std::path::PathBuf::from("/tmp/claude-mcp.json");
        let args = build_claude_args(&req, &[], Some(&mcp_path));
        assert!(args.contains(&"-p".to_string()));
        assert!(args.contains(&"--include-partial-messages".to_string()));
        assert!(args.contains(&"--forward-subagent-text".to_string()));
        assert!(args.windows(2).any(|w| w == ["--setting-sources", ""]));
        assert!(args.contains(&"--strict-mcp-config".to_string()));
        assert!(args.contains(&"--disable-slash-commands".to_string()));
        assert!(
            args.windows(2)
                .any(|w| w == ["--mcp-config", "/tmp/claude-mcp.json"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--permission-mode", "acceptEdits"])
        );
        assert!(args.windows(2).any(|w| w == ["--effort", "max"]));
        assert!(args.windows(2).any(|w| w == ["--resume", "sess-abc"]));
        assert!(args.windows(2).any(|w| w == ["--model", "claude-opus-4-6"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--append-system-prompt", "Be concise."])
        );
    }

    #[test]
    fn build_claude_args_uses_system_prompt_file_and_allows_slash_prompts() {
        let mut req = RuntimeTurnRequest {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            cwd: std::path::PathBuf::from("."),
            prompt: "  /review src/main.rs".into(),
            system_prompt: Some("x".repeat(CLAUDE_INLINE_SYSTEM_PROMPT_MAX_CHARS + 10)),
            code_mode_delta_prompt: None,
            code_mode_active: false,
            model_id: Some("claude-sonnet-4-6".into()),
            effort: EffortLevel::Medium,
            permission_mode: PermissionMode::Ask,
            external_session_id: None,
            extra_env: Vec::new(),
            attachments: Vec::new(),
            blirp_home: std::path::PathBuf::from(".blirp"),
            quota: None,
            steer: None,
            external_subagent: None,
            external_shell: None,
            resume_handoff: None,
            board_reader: None,
            extra_mcp_servers: Vec::new(),
            active_attached_subagents: None,
        };
        let sys_file = std::path::PathBuf::from("/tmp/claude-system-prompt.md");
        let args = build_claude_args_with_settings(&req, &[], None, None, Some(&sys_file));

        assert!(
            !args.contains(&"--disable-slash-commands".to_string()),
            "slash prompts must omit --disable-slash-commands"
        );
        assert!(args.windows(2).any(|w| w == ["--setting-sources", ""]));
        assert!(args.contains(&"--strict-mcp-config".to_string()));
        assert!(args.windows(2).any(|w| w
            == [
                "--append-system-prompt-file",
                "/tmp/claude-system-prompt.md"
            ]));
        assert!(!args.contains(&"--append-system-prompt".to_string()));

        // Regular prompt restores --disable-slash-commands, and missing file falls back to inline.
        req.prompt = "Explain this function".into();
        req.system_prompt = Some("Short rules".into());
        let regular_args = build_claude_args_with_settings(&req, &[], None, None, None);
        assert!(regular_args.contains(&"--disable-slash-commands".to_string()));
        assert!(
            regular_args
                .windows(2)
                .any(|w| w == ["--append-system-prompt", "Short rules"])
        );
        assert!(!regular_args.contains(&"--append-system-prompt-file".to_string()));
    }

    #[test]
    fn build_claude_mcp_config_json_handles_empty_stdio_and_http() {
        assert_eq!(
            build_claude_mcp_config_json(&[]),
            json!({ "mcpServers": {} })
        );

        let mut env = std::collections::BTreeMap::new();
        env.insert("TOKEN".to_string(), "abc".to_string());
        let servers = vec![
            McpServerConfig {
                name: "local".into(),
                enabled: true,
                transport: McpTransport::Stdio,
                command: Some("node".into()),
                args: vec!["server.js".into()],
                url: None,
                env,
            },
            McpServerConfig {
                name: "remote".into(),
                enabled: true,
                transport: McpTransport::StreamableHttp,
                command: None,
                args: Vec::new(),
                url: Some("https://mcp.example.com".into()),
                env: std::collections::BTreeMap::new(),
            },
        ];
        assert_eq!(
            build_claude_mcp_config_json(&servers),
            json!({
                "mcpServers": {
                    "local": {
                        "command": "node",
                        "args": ["server.js"],
                        "env": { "TOKEN": "abc" }
                    },
                    "remote": {
                        "type": "http",
                        "url": "https://mcp.example.com"
                    }
                }
            })
        );
    }

    #[test]
    fn build_claude_user_message_supports_plain_and_multimodal_images() {
        let dir = tempfile::tempdir().unwrap();
        let plain = build_claude_user_message("Hello", dir.path(), dir.path(), "sess_1", &[]);
        assert_eq!(plain["message"]["content"], "Hello");

        let img_path = dir.path().join("diagram.png");
        let png_bytes = b"\x89PNG\r\n\x1a\nclaude";
        std::fs::write(&img_path, png_bytes).unwrap();

        let multi = build_claude_user_message(
            "Inspect this",
            dir.path(),
            dir.path(),
            "sess_1",
            &["diagram.png".to_string()],
        );
        let blocks = multi["message"]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert!(
            blocks[0]["text"]
                .as_str()
                .unwrap()
                .contains("- [Image #1]: diagram.png")
        );
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["source"]["type"], "base64");
        assert_eq!(blocks[1]["source"]["media_type"], "image/png");
        assert_eq!(
            blocks[1]["source"]["data"],
            data_encoding::BASE64.encode(png_bytes)
        );
    }

    #[test]
    fn claude_emits_thinking_done_on_fallback_assistant_and_result() {
        let mut state = ClaudeStreamState::default();
        let fallback = parse_claude_line(
            "t_fb",
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"Deep thought"},{"type":"text","text":"Answer"}]}}"#,
            &mut state,
        )
        .unwrap();
        assert_eq!(
            fallback.events,
            vec![
                HarnessEvent::ThinkingDelta {
                    turn_id: "t_fb".into(),
                    text: "Deep thought".into(),
                },
                HarnessEvent::ThinkingDone {
                    turn_id: "t_fb".into(),
                    duration_ms: 0,
                },
                HarnessEvent::TextDelta {
                    turn_id: "t_fb".into(),
                    text: "Answer".into(),
                },
            ]
        );

        let mut state2 = ClaudeStreamState::default();
        let _ = parse_claude_line(
            "t_res",
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"Still thinking"}}}"#,
            &mut state2,
        )
        .unwrap();
        assert!(state2.thinking_started.is_some());
        let res = parse_claude_line(
            "t_res",
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Done"}"#,
            &mut state2,
        )
        .unwrap();
        assert!(state2.thinking_started.is_none());
        assert!(res.events.iter().any(|e| matches!(
            e,
            HarnessEvent::ThinkingDone { turn_id, .. } if turn_id == "t_res"
        )));
    }

    #[test]
    fn parse_claude_stream_deduplicates_deltas_and_tracks_tools() {
        let mut state = ClaudeStreamState {
            context_limit: 200_000,
            ..ClaudeStreamState::default()
        };

        // 1. system init
        let init = parse_claude_line(
            "t1",
            r#"{"type":"system","subtype":"init","session_id":"claude-sess-42"}"#,
            &mut state,
        )
        .unwrap();
        assert!(init.events.is_empty());
        assert_eq!(state.external_session_id.as_deref(), Some("claude-sess-42"));

        // 2. thinking + text deltas
        let think = parse_claude_line(
            "t1",
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"Planning..."}}}"#,
            &mut state,
        )
        .unwrap();
        assert_eq!(
            think.events,
            vec![HarnessEvent::ThinkingDelta {
                turn_id: "t1".into(),
                text: "Planning...".into(),
            }]
        );

        let delta = parse_claude_line(
            "t1",
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Checking repo"}}}"#,
            &mut state,
        )
        .unwrap();
        assert_eq!(
            delta.events,
            vec![HarnessEvent::TextDelta {
                turn_id: "t1".into(),
                text: "Checking repo".into(),
            }]
        );

        // 3. full assistant frame arrives: text must NOT be duplicated, tool_use + usage emitted
        let assistant = parse_claude_line(
            "t1",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Checking repo"},{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"git status"}}],"usage":{"input_tokens":1000,"output_tokens":50,"cache_read_input_tokens":500,"cache_creation_input_tokens":100}}}"#,
            &mut state,
        )
        .unwrap();
        assert_eq!(state.final_text, "Checking repo");
        assert!(assistant.events.iter().any(|e| matches!(
            e,
            HarnessEvent::ToolCallStarted {
                call_id,
                name,
                category: ToolCategory::Shell,
                ..
            } if call_id == "toolu_1" && name == "Bash"
        )));
        assert!(assistant.events.iter().any(|e| matches!(
            e,
            HarnessEvent::UsageUpdated {
                tokens_in: 1000,
                tokens_out: 50,
                cache_read: 500,
                cache_write: 100,
                ..
            }
        )));
        assert!(
            !assistant
                .events
                .iter()
                .any(|e| matches!(e, HarnessEvent::TextDelta { .. }))
        );

        // 4. user tool_result
        let user = parse_claude_line(
            "t1",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","is_error":false,"content":"On branch main"}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(user.events.iter().any(|e| matches!(
            e,
            HarnessEvent::ToolCallFinished {
                call_id,
                ok: true,
                summary,
                ..
            } if call_id == "toolu_1" && summary == "On branch main"
        )));

        // 5. result frame with cost
        let res = parse_claude_line(
            "t1",
            r#"{"type":"result","subtype":"success","is_error":false,"session_id":"claude-sess-42","result":"Checking repo","total_cost_usd":0.042,"usage":{"input_tokens":1200,"output_tokens":80}}"#,
            &mut state,
        )
        .unwrap();
        assert!(matches!(res.turn_completed, Some(Ok(()))));
        assert!(res.events.iter().any(|e| matches!(
            e,
            HarnessEvent::UsageUpdated { cost_usd, .. } if (*cost_usd - 0.042).abs() < 1e-9
        )));
    }

    #[test]
    fn parse_claude_control_request_and_build_response() {
        let mut state = ClaudeStreamState::default();
        let line = r#"{"type":"control_request","request_id":"req_99","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"toolu_7","input":{"command":"rm -rf build/"},"decision_reason":"Needs shell approval"}}"#;

        let parsed = parse_claude_line("t1", line, &mut state).unwrap();
        let ctrl = parsed.control_request.unwrap();
        assert_eq!(ctrl.request_id, "req_99");
        assert_eq!(ctrl.subtype, "can_use_tool");
        let pending = ctrl.pending.unwrap();
        assert_eq!(pending.request_id, "req_99");
        assert_eq!(pending.call_id, "toolu_7");
        assert_eq!(pending.tool, "Bash");
        assert_eq!(pending.command_or_path.as_deref(), Some("rm -rf build/"));
        assert_eq!(pending.risk, RiskLevel::High);

        let allow = build_claude_control_response(
            &ctrl.request_id,
            &ctrl.input,
            ApprovalDecision::AllowOnce,
            None,
        );
        assert_eq!(allow["type"], "control_response");
        assert_eq!(allow["response"]["subtype"], "success");
        assert_eq!(allow["response"]["request_id"], "req_99");
        assert_eq!(allow["response"]["response"]["behavior"], "allow");
        assert_eq!(
            allow["response"]["response"]["updatedInput"]["command"],
            "rm -rf build/"
        );

        let deny = build_claude_control_response(
            &ctrl.request_id,
            &ctrl.input,
            ApprovalDecision::Deny,
            Some("Do not delete build directory"),
        );
        assert_eq!(deny["response"]["response"]["behavior"], "deny");
        assert_eq!(
            deny["response"]["response"]["message"],
            "Do not delete build directory"
        );
    }

    #[test]
    fn claude_parses_rate_limit_event_and_model_usage_cost_and_context() {
        let mut state = ClaudeStreamState {
            context_limit: initial_context_limit(Some("claude-opus-4-6")),
            ..ClaudeStreamState::default()
        };
        assert_eq!(state.context_limit, 1_000_000);
        assert_eq!(initial_context_limit(Some("claude-haiku-4-5")), 200_000);
        assert_eq!(initial_context_limit(Some("claude-custom[1m]")), 1_000_000);

        let rl = parse_claude_line(
            "t_rl",
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","rateLimitType":"five_hour","utilization":0.75,"resetsAt":1750000000}}"#,
            &mut state,
        )
        .unwrap();
        assert!(rl.events.is_empty());
        assert_eq!(state.quota_updates.len(), 1);
        assert_eq!(state.quota_updates[0].provider_id, "claude_code");
        assert_eq!(state.quota_updates[0].status, "allowed_warning");
        assert!((state.quota_updates[0].windows[0].used_percent - 75.0).abs() < 1e-6);

        // Assistant frame sets last_context_used = input + cache_read + cache_write = 1600.
        let asst = parse_claude_line(
            "t_rl",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hi"}],"usage":{"input_tokens":100,"output_tokens":40,"cache_read_input_tokens":1000,"cache_creation_input_tokens":500}}}"#,
            &mut state,
        )
        .unwrap();
        assert_eq!(state.last_context_used, 1600);
        assert!(asst.events.iter().any(|e| matches!(
            e,
            HarnessEvent::UsageUpdated { context_used: 1600, cost_usd, .. } if *cost_usd == 0.0
        )));

        // Multi-step result frame has inflated cumulative usage but context_used must stay 1600,
        // and cost falls back to sum of modelUsage.costUSD when total_cost_usd is missing.
        let res = parse_claude_line(
            "t_rl",
            r#"{"type":"result","subtype":"success","is_error":false,"usage":{"input_tokens":5000,"output_tokens":300,"cache_read_input_tokens":20000,"cache_creation_input_tokens":1000},"modelUsage":{"claude-opus-4-6":{"contextWindow":1000000,"costUSD":0.08},"claude-haiku-4-5":{"contextWindow":200000,"costUSD":0.02}}}"#,
            &mut state,
        )
        .unwrap();
        assert!(res.events.iter().any(|e| matches!(
            e,
            HarnessEvent::UsageUpdated {
                tokens_in: 5000,
                tokens_out: 300,
                context_used: 1600,
                context_limit: 1_000_000,
                cost_usd,
                ..
            } if (*cost_usd - 0.10).abs() < 1e-9
        )));
    }

    #[test]
    fn claude_enriches_tool_call_started_when_assistant_provides_non_empty_input() {
        let mut state = ClaudeStreamState::default();

        // 1. content_block_start arrives with empty `{}` input.
        let start = parse_claude_line(
            "t_enrich",
            r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","id":"toolu_abc","name":"Bash","input":{}}}}"#,
            &mut state,
        )
        .unwrap();
        assert_eq!(start.events.len(), 1);
        assert!(state.tool_input_empty.contains("toolu_abc"));
        assert!(matches!(
            &start.events[0],
            HarnessEvent::ToolCallStarted { call_id, input_preview, .. }
                if call_id == "toolu_abc" && input_preview == &json!({})
        ));

        // 2. assistant message arrives with populated input -> emits enriched ToolCallStarted.
        let asst = parse_claude_line(
            "t_enrich",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_abc","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(!state.tool_input_empty.contains("toolu_abc"));
        assert_eq!(asst.events.len(), 1);
        assert!(matches!(
            &asst.events[0],
            HarnessEvent::ToolCallStarted { call_id, name, input_preview, .. }
                if call_id == "toolu_abc"
                    && name == "Bash"
                    && input_preview == &json!({"command": "cargo test"})
        ));

        // 3. Duplicate assistant frame must NOT emit a third ToolCallStarted.
        let dup = parse_claude_line(
            "t_enrich",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_abc","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(dup.events.is_empty());
    }

    #[test]
    fn claude_model_usage_keeps_1m_context_window_and_falls_back_on_empty_usage() {
        // When `modelUsage` has both haiku (200k, alphabetically first) and opus (1M),
        // `context_limit` must stay 1M, and empty `usage: {}` with non-zero `cost_usd`
        // must still fall back to `modelUsage` token sums instead of emitting zeros.
        let mut state = ClaudeStreamState {
            active_model: Some("claude-opus-4-6".into()),
            context_limit: initial_context_limit(Some("claude-opus-4-6")),
            ..ClaudeStreamState::default()
        };

        let res = parse_claude_line(
            "t_mu",
            r#"{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.12,"usage":{},"modelUsage":{"claude-haiku-4-5":{"contextWindow":200000,"inputTokens":500,"outputTokens":100,"cacheReadInputTokens":200,"cacheCreationInputTokens":50,"costUSD":0.01},"claude-opus-4-6":{"contextWindow":1000000,"inputTokens":4000,"outputTokens":600,"cacheReadInputTokens":1800,"cacheCreationInputTokens":250,"costUSD":0.11}}}"#,
            &mut state,
        )
        .unwrap();

        assert_eq!(state.context_limit, 1_000_000);
        assert!(res.events.iter().any(|e| matches!(
            e,
            HarnessEvent::UsageUpdated {
                tokens_in: 4500,
                tokens_out: 700,
                cache_read: 2000,
                cache_write: 300,
                context_used: 6800,
                context_limit: 1_000_000,
                cost_usd,
                ..
            } if (*cost_usd - 0.12).abs() < 1e-9
        )));

        // Even without `active_model` set, max contextWindow across modelUsage entries wins.
        let mut state_no_active = ClaudeStreamState {
            context_limit: 200_000,
            ..ClaudeStreamState::default()
        };
        let res2 = parse_claude_line(
            "t_mu2",
            r#"{"type":"result","subtype":"success","is_error":false,"usage":{},"modelUsage":{"claude-haiku-4-5":{"contextWindow":200000,"inputTokens":10,"outputTokens":5},"claude-opus-4-6":{"contextWindow":1000000,"inputTokens":90,"outputTokens":25}}}"#,
            &mut state_no_active,
        )
        .unwrap();
        assert_eq!(state_no_active.context_limit, 1_000_000);
        assert!(res2.events.iter().any(|e| matches!(
            e,
            HarnessEvent::UsageUpdated {
                tokens_in: 100,
                tokens_out: 30,
                context_limit: 1_000_000,
                ..
            }
        )));
    }

    #[test]
    fn initial_context_limit_handles_claude_5_models() {
        assert_eq!(initial_context_limit(Some("claude-opus-5-5")), 1_000_000);
        assert_eq!(initial_context_limit(Some("claude-sonnet-5-5")), 1_000_000);
        assert_eq!(initial_context_limit(Some("claude-haiku-4-5")), 200_000);
        assert_eq!(initial_context_limit(None), 200_000);
    }

    #[test]
    fn parent_tool_use_id_routes_to_subagent_actions_without_polluting_parent() {
        let mut state = ClaudeStreamState {
            context_limit: 1_000_000,
            ..ClaudeStreamState::default()
        };

        // 1. Subagent stream_event routes into subagent_actions and never pollutes parent stream state.
        let stream = parse_claude_line(
            "t_sub",
            r#"{"type":"stream_event","parent_tool_use_id":"toolu_sub1","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"sub chunk"}}}"#,
            &mut state,
        )
        .unwrap();
        assert!(stream.events.is_empty());
        assert!(!state.streamed_text_in_msg);
        assert!(!state.streamed_thinking_in_msg);
        assert_eq!(state.final_text, "");
        assert!(stream.subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Start { call_id, .. } if call_id == "toolu_sub1"
        )));
        assert!(stream.subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::TextDelta { text, .. }
            } if call_id == "toolu_sub1" && text == "sub chunk"
        )));

        // 2. Subagent assistant frame with usage + thinking + text + tool_use.
        //    Text was already streamed above so it must not duplicate; thinking, tool_use, and usage emit on child.
        let asst = parse_claude_line(
            "t_sub",
            r#"{"type":"assistant","parent_tool_use_id":"toolu_sub1","message":{"content":[{"type":"thinking","thinking":"Checking tests"},{"type":"text","text":"sub chunk"},{"type":"tool_use","id":"toolu_child_1","name":"Bash","input":{"command":"cargo test"}}],"usage":{"input_tokens":5000,"output_tokens":200,"cache_read_input_tokens":1000}}}"#,
            &mut state,
        )
        .unwrap();
        assert!(asst.events.is_empty());
        assert_eq!(state.last_context_used, 0);
        assert_eq!(state.final_text, "");
        assert!(!state.streamed_text_in_msg);
        assert!(!state.streamed_thinking_in_msg);
        assert!(asst.subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::ThinkingDelta { text, .. }
            } if call_id == "toolu_sub1" && text == "Checking tests"
        )));
        assert!(asst.subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::ToolCallStarted {
                    call_id: tool_id,
                    name,
                    category: ToolCategory::Shell,
                    ..
                }
            } if call_id == "toolu_sub1" && tool_id == "toolu_child_1" && name == "Bash"
        )));
        assert!(asst.subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::UsageUpdated {
                    tokens_in: 5000,
                    tokens_out: 200,
                    cache_read: 1000,
                    ..
                }
            } if call_id == "toolu_sub1"
        )));
        assert!(!asst.subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                event: HarnessEvent::TextDelta { .. },
                ..
            }
        )));

        // 3. Subagent user tool_result frame routes to ToolOutputDelta + ToolCallFinished on child.
        let user = parse_claude_line(
            "t_sub",
            r#"{"type":"user","parent_tool_use_id":"toolu_sub1","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_child_1","is_error":false,"content":"all tests passed"}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(user.events.is_empty());
        assert!(user.subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::ToolOutputDelta {
                    call_id: tool_id,
                    chunk,
                    ..
                }
            } if call_id == "toolu_sub1" && tool_id == "toolu_child_1" && chunk == "all tests passed"
        )));
        assert!(user.subagent_actions.iter().any(|a| matches!(
            a,
            ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::ToolCallFinished {
                    call_id: tool_id,
                    ok: true,
                    summary,
                    ..
                }
            } if call_id == "toolu_sub1" && tool_id == "toolu_child_1" && summary == "all tests passed"
        )));
    }

    #[test]
    fn system_task_progress_emits_external_subagent_actions() {
        let mut state = ClaudeStreamState::default();

        let started = parse_claude_line(
            "t_sys",
            r#"{"type":"system","subtype":"task_started","task_id":"task_9","tool_use_id":"toolu_sub2","description":"Exploring repo","task_type":"Explore"}"#,
            &mut state,
        )
        .unwrap();
        assert!(started.events.is_empty());
        assert!(matches!(
            started.subagent_actions.as_slice(),
            [ExternalSubagentAction::Start {
                call_id,
                description,
                agent_type,
                ..
            }] if call_id == "toolu_sub2" && description == "Exploring repo" && agent_type == "research"
        ));

        let progress = parse_claude_line(
            "t_sys",
            r#"{"type":"system","subtype":"task_progress","task_id":"task_9","usage":{"total_tokens":4200,"tool_uses":3}}"#,
            &mut state,
        )
        .unwrap();
        assert!(progress.events.is_empty());
        assert!(matches!(
            progress.subagent_actions.as_slice(),
            [ExternalSubagentAction::Progress {
                call_id,
                tokens_used: Some(4200),
                tool_uses: Some(3),
            }] if call_id == "toolu_sub2"
        ));

        let failed = parse_claude_line(
            "t_sys",
            r#"{"type":"system","subtype":"task_notification","task_id":"task_9","message":"Subagent failed","status":"failed","usage":{"total_tokens":5100,"tool_uses":4}}"#,
            &mut state,
        )
        .unwrap();
        assert!(failed.events.is_empty());
        assert!(matches!(
            failed.subagent_actions.as_slice(),
            [ExternalSubagentAction::Finish {
                call_id,
                status: SessionStatus::Failed,
                summary: Some(sum),
                tokens_used: Some(5100),
                tool_uses: Some(4),
            }] if call_id == "toolu_sub2" && sum == "Subagent failed"
        ));
    }

    #[test]
    fn non_subagent_shell_task_frames_never_emit_subagent_actions() {
        let mut state = ClaudeStreamState::default();

        let tool_use = parse_claude_line(
            "t_ps",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_ps1","name":"PowerShell","input":{"command":"cargo build"}}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(tool_use.subagent_actions.is_empty());

        let started = parse_claude_line(
            "t_ps",
            r#"{"type":"system","subtype":"task_started","task_id":"t_ps1","tool_use_id":"toolu_ps1","description":"Run build"}"#,
            &mut state,
        )
        .unwrap();
        assert!(started.subagent_actions.is_empty());

        let progress = parse_claude_line(
            "t_ps",
            r#"{"type":"system","subtype":"task_progress","task_id":"t_ps1","usage":{"total_tokens":100,"tool_uses":1}}"#,
            &mut state,
        )
        .unwrap();
        assert!(progress.subagent_actions.is_empty());

        let notif = parse_claude_line(
            "t_ps",
            r#"{"type":"system","subtype":"task_notification","task_id":"t_ps1","status":"completed","summary":"Build done"}"#,
            &mut state,
        )
        .unwrap();
        assert!(notif.subagent_actions.is_empty());

        let nested_asst = parse_claude_line(
            "t_ps",
            r#"{"type":"assistant","parent_tool_use_id":"toolu_ps1","message":{"content":[{"type":"text","text":"should not leak into parent"}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(nested_asst.events.is_empty());
        assert!(nested_asst.subagent_actions.is_empty());
        assert!(state.final_text.is_empty());

        let nested_delta = parse_claude_line(
            "t_ps",
            r#"{"type":"stream_event","parent_tool_use_id":"toolu_ps1","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"stream leak"}}}"#,
            &mut state,
        )
        .unwrap();
        assert!(nested_delta.events.is_empty());
        assert!(nested_delta.subagent_actions.is_empty());
        assert!(state.final_text.is_empty());

        let nested_user = parse_claude_line(
            "t_ps",
            r#"{"type":"user","parent_tool_use_id":"toolu_ps1","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_inner","is_error":false,"content":"nested result"}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(nested_user.events.is_empty());
        assert!(nested_user.subagent_actions.is_empty());
        assert!(state.final_text.is_empty());
    }

    #[test]
    fn cross_turn_orphan_task_notification_with_local_agent_emits_no_subagent_actions() {
        let mut state = ClaudeStreamState::default();

        let orphan = parse_claude_line(
            "t_cross",
            r#"{"type":"system","subtype":"task_notification","task_id":"task_prev_turn","tool_use_id":"toolu_prev_turn","task_type":"local_agent","status":"completed","summary":"Previous turn agent finished"}"#,
            &mut state,
        )
        .unwrap();
        assert!(orphan.events.is_empty());
        assert!(orphan.subagent_actions.is_empty());
        assert!(state.subagents.is_empty());
    }

    #[test]
    fn task_started_prefers_subagent_type_over_local_agent_task_type() {
        let mut state = ClaudeStreamState::default();

        let started = parse_claude_line(
            "t_pref",
            r#"{"type":"system","subtype":"task_started","task_id":"task_pref_1","tool_use_id":"toolu_pref_1","description":"Search codebase","task_type":"local_agent","subagent_type":"Explore"}"#,
            &mut state,
        )
        .unwrap();
        assert!(started.events.is_empty());
        assert!(matches!(
            started.subagent_actions.as_slice(),
            [ExternalSubagentAction::Start {
                call_id,
                description,
                agent_type,
                ..
            }] if call_id == "toolu_pref_1" && description == "Search codebase" && agent_type == "research"
        ));
    }

    #[test]
    fn local_bash_task_type_and_orphan_task_notification_are_ignored() {
        let mut state = ClaudeStreamState::default();

        let started = parse_claude_line(
            "t_bash",
            r#"{"type":"system","subtype":"task_started","task_id":"t_bash1","description":"Run tests","task_type":"local_bash"}"#,
            &mut state,
        )
        .unwrap();
        assert!(started.subagent_actions.is_empty());

        let notif = parse_claude_line(
            "t_bash",
            r#"{"type":"system","subtype":"task_notification","task_id":"t_bash1","status":"completed","summary":"ok"}"#,
            &mut state,
        )
        .unwrap();
        assert!(notif.subagent_actions.is_empty());

        let orphan = parse_claude_line(
            "t_bash",
            r#"{"type":"system","subtype":"task_notification","task_id":"t_orphan_99","status":"completed","summary":"background shell finished"}"#,
            &mut state,
        )
        .unwrap();
        assert!(orphan.subagent_actions.is_empty());
    }

    #[test]
    fn empty_content_block_start_does_not_clobber_task_type_and_late_prompt_emits_user_message() {
        let mut state = ClaudeStreamState::default();

        // 1. content_block_start has empty input `{}` -> pending.agent_type stays None.
        let stub = parse_claude_line(
            "t_late",
            r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","id":"toolu_late_1","name":"Agent","input":{}}}}"#,
            &mut state,
        )
        .unwrap();
        assert!(stub.subagent_actions.is_empty());
        assert_eq!(state.pending_subagents["toolu_late_1"].agent_type, None);

        // 2. task_started arrives before the full assistant frame with task_type "Explore"
        //    and no prompt -> must resolve agent_type to "research" (not "general") and empty prompt.
        let started = parse_claude_line(
            "t_late",
            r#"{"type":"system","subtype":"task_started","task_id":"task_late","tool_use_id":"toolu_late_1","description":"Inspect auth","task_type":"Explore"}"#,
            &mut state,
        )
        .unwrap();
        assert!(matches!(
            started.subagent_actions.as_slice(),
            [ExternalSubagentAction::Start {
                call_id,
                description,
                agent_type,
                prompt,
                ..
            }] if call_id == "toolu_late_1"
                && description == "Inspect auth"
                && agent_type == "research"
                && prompt.is_empty()
        ));

        // 3. Full assistant frame arrives later with the prompt -> emits UserMessage on child.
        let asst = parse_claude_line(
            "t_late",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_late_1","name":"Agent","input":{"description":"Inspect auth","subagent_type":"Explore","prompt":"Check all auth middleware routes"}}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(matches!(
            asst.subagent_actions.as_slice(),
            [ExternalSubagentAction::Event {
                call_id,
                event: HarnessEvent::UserMessage { text, .. }
            }] if call_id == "toolu_late_1" && text == "Check all auth middleware routes"
        ));

        // 4. Long final report (> 240 chars) is preserved up to 16_000 chars.
        let long_report = "finding ".repeat(100);
        let finish_line = json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": "task_late",
            "status": "completed",
            "summary": long_report,
        })
        .to_string();
        let finished = parse_claude_line("t_late", &finish_line, &mut state).unwrap();
        assert!(matches!(
            finished.subagent_actions.as_slice(),
            [ExternalSubagentAction::Finish {
                summary: Some(sum),
                ..
            }] if sum.len() > 500 && sum == long_report.trim()
        ));
    }

    #[test]
    fn parse_control_request_maps_ask_user_question() {
        let val = json!({
            "type": "control_request",
            "request_id": "req_ask_1",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "AskUserQuestion",
                "tool_use_id": "toolu_ask_1",
                "input": {
                    "questions": [
                        {
                            "question": "Which auth provider should we use?",
                            "header": "Auth",
                            "options": [
                                { "label": "Clerk", "description": "Managed auth" },
                                { "label": "Better Auth", "description": "Self-hosted" }
                            ],
                            "multiSelect": false
                        },
                        {
                            "question": "Which targets?",
                            "options": ["Web", "Desktop"],
                            "multiSelect": true
                        }
                    ]
                }
            }
        });

        let ctrl = parse_control_request(&val);
        assert_eq!(ctrl.request_id, "req_ask_1");
        assert_eq!(ctrl.tool_name, "AskUserQuestion");
        let pending = ctrl.pending.expect("pending approval");
        assert_eq!(pending.tool, "ask_user");
        assert_eq!(pending.call_id, "toolu_ask_1");
        assert_eq!(pending.risk, RiskLevel::Low);
        assert_eq!(pending.command_or_path, None);
        assert_eq!(pending.questions.len(), 2);
        assert_eq!(
            pending.questions[0].question,
            "Which auth provider should we use?"
        );
        assert_eq!(pending.questions[0].header.as_deref(), Some("Auth"));
        assert!(!pending.questions[0].multi_select);
        assert_eq!(pending.questions[0].options.len(), 2);
        assert_eq!(pending.questions[0].options[0].label, "Clerk");
        assert_eq!(
            pending.questions[0].options[0].description.as_deref(),
            Some("Managed auth")
        );
        assert!(pending.questions[1].multi_select);
        assert_eq!(pending.questions[1].options[1].label, "Desktop");

        // Verify build_claude_control_response populates `updatedInput.answers` instead of dropping user answers.
        let single_input = json!({
            "questions": [{ "question": "Which auth provider should we use?", "options": ["Clerk", "Supabase"] }]
        });
        let resp = build_claude_control_response(
            "req_ask_1",
            &single_input,
            ApprovalDecision::AllowOnce,
            Some("Clerk"),
        );
        assert_eq!(
            resp.pointer(
                "/response/response/updatedInput/answers/Which auth provider should we use?"
            )
            .and_then(JsonValue::as_str),
            Some("Clerk")
        );
    }

    #[test]
    fn local_bash_task_routes_to_shell_actions_and_todowrite_updates_board() {
        let mut state = ClaudeStreamState::default();
        let started = parse_claude_line(
            "t1",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_sh1","name":"Bash","input":{"command":"npm run dev","description":"Start dev server"}},{"type":"tool_use","id":"toolu_todo","name":"TodoWrite","input":{"todos":[{"id":"1","content":"Ship shells UI","status":"in_progress"}]}}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(started.events.iter().any(|e| matches!(
            e,
            HarnessEvent::BoardUpdated { items } if items.len() == 1 && items[0].title == "Ship shells UI"
        )));

        let task_start = parse_claude_line(
            "t1",
            r#"{"type":"system","subtype":"task_started","task_id":"bash_1","tool_use_id":"toolu_sh1","task_type":"local_bash","description":"Start dev server"}"#,
            &mut state,
        )
        .unwrap();
        assert!(task_start.subagent_actions.is_empty());
        assert!(task_start.shell_actions.iter().any(|a| matches!(
            a,
            ExternalShellAction::Upsert { id, command, origin: BackgroundShellOrigin::Claude, status: BackgroundShellStatus::Running, .. }
                if id == "bash_1" && command == "npm run dev"
        )));

        let task_done = parse_claude_line(
            "t1",
            r#"{"type":"system","subtype":"task_notification","task_id":"bash_1","status":"completed","summary":"listening on 3000"}"#,
            &mut state,
        )
        .unwrap();
        assert!(task_done.subagent_actions.is_empty());
        assert!(task_done.shell_actions.iter().any(|a| matches!(
            a,
            ExternalShellAction::Finish { id, status: BackgroundShellStatus::Completed, .. } if id == "bash_1"
        )));
    }

    #[test]
    fn claude_unacked_steers_requeue_in_fifo_order_and_format_system_notice() {
        let make = |text: &str, kind: super::super::SteerKind| RuntimeSteerMessage {
            text: text.into(),
            attachments: Vec::new(),
            kind,
            already_emitted: true,
            already_persisted: true,
        };

        let notice = make("Subagent finished", super::super::SteerKind::SystemNotice);
        let formatted_notice = format_claude_steer_text(&notice, &[]);
        assert!(formatted_notice.contains("<task-notification>"));
        assert!(formatted_notice.contains("Subagent finished"));
        assert!(!formatted_notice.contains("New message from user:"));

        let user = make("Check tests", super::super::SteerKind::User);
        let formatted_user = format_claude_steer_text(&user, &[]);
        assert!(formatted_user.contains("New message from user:"));
        assert!(formatted_user.contains("Check tests"));

        let queue = RuntimeSteerQueue::new();
        queue.push(make("s3", super::super::SteerKind::User));
        let mut unacked = vec![
            make("s1", super::super::SteerKind::SystemNotice),
            make("s2", super::super::SteerKind::User),
        ];
        requeue_unacked_steers(Some(&queue), &mut unacked);
        assert!(unacked.is_empty());

        let mut popped = Vec::new();
        while let Some(m) = queue.try_pop() {
            popped.push(m.text);
        }
        assert_eq!(popped, vec!["s1", "s2", "s3"]);
    }

    #[test]
    fn claude_steer_not_acked_by_mid_stream_text_delta_or_result_line() {
        let mut state = ClaudeStreamState::default();

        // 1. A top-level stream_event `message_start` begins a new assistant message -> acks.
        let msg_start = parse_claude_line(
            "t1",
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","role":"assistant"}}}"#,
            &mut state,
        )
        .unwrap();
        assert!(parsed_line_acks_claude_steer(&msg_start));

        // 2. Subsequent mid-stream TextDelta chunk of that same message must NOT ack.
        let delta = parse_claude_line(
            "t1",
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Still finishing prior reply"}}}"#,
            &mut state,
        )
        .unwrap();
        assert!(
            delta
                .events
                .iter()
                .any(|e| matches!(e, HarnessEvent::TextDelta { .. }))
        );
        assert!(
            !parsed_line_acks_claude_steer(&delta),
            "mid-stream TextDelta must not ack a late steer"
        );

        // 3. The full `assistant` summary frame for the already-seen `msg_1` must NOT ack.
        let same_assistant = parse_claude_line(
            "t1",
            r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"text","text":"Still finishing prior reply"}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(
            !parsed_line_acks_claude_steer(&same_assistant),
            "assistant summary for an already-started message.id must not ack"
        );

        // 4. A subagent `message_start` (parent_tool_use_id set) must NOT ack parent steer.
        let sub_start = parse_claude_line(
            "t1",
            r#"{"type":"stream_event","parent_tool_use_id":"toolu_sub1","event":{"type":"message_start","message":{"id":"msg_sub","role":"assistant"}}}"#,
            &mut state,
        )
        .unwrap();
        assert!(!parsed_line_acks_claude_steer(&sub_start));

        // 5. A new `assistant` frame with a fresh `message.id` DOES ack.
        let new_assistant = parse_claude_line(
            "t1",
            r#"{"type":"assistant","message":{"id":"msg_2","content":[{"type":"text","text":"Handling steer"}]}}"#,
            &mut state,
        )
        .unwrap();
        assert!(parsed_line_acks_claude_steer(&new_assistant));

        // 6. A `result` line (even when it synthesizes a TextDelta on fresh state) must NOT ack.
        let mut fresh_state = ClaudeStreamState::default();
        let result_line = parse_claude_line(
            "t1",
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Final synthesized text"}"#,
            &mut fresh_state,
        )
        .unwrap();
        assert!(
            result_line
                .events
                .iter()
                .any(|e| matches!(e, HarnessEvent::TextDelta { .. }))
        );
        assert!(result_line.turn_completed.is_some());
        assert!(
            !parsed_line_acks_claude_steer(&result_line),
            "result line must never ack an unconsumed steer"
        );
    }
}
