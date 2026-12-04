//! Codex CLI (`codex app-server`) JSON-RPC 2.0 stdio runtime adapter.
//!
//! Speaks JSONL-framed JSON-RPC 2.0 over piped stdin/stdout using the user's
//! local ChatGPT Plus/Pro CLI login with zero PTY allocation.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use blirp_core::config::{Config, McpServerConfig, McpTransport};
use blirp_core::model::{
    ApprovalDecision, HarnessEvent, OutputStream, PendingApproval, PermissionMode, ProviderQuota,
    StopReason, ToolCategory,
};
use serde_json::{Value as JsonValue, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use super::{
    ApprovalResponder, RuntimeChild, RuntimeError, RuntimeTurnRequest, RuntimeTurnResult,
    classify_risk, classify_tool_category, format_prompt_with_attachments,
    resolve_runtime_image_attachment, spawn_runtime_stdio, spawn_stderr_drain, truncate_summary,
    write_json_line,
};

/// Mutable per-turn parser state for streaming Codex notifications.
#[derive(Debug, Default)]
pub struct CodexStreamState {
    pub final_text: String,
    pub streamed_text: bool,
    pub tool_starts: HashMap<String, Instant>,
    pub thinking_started: Option<Instant>,
    pub quota_updates: Vec<ProviderQuota>,
}

/// Result of parsing a single Codex JSON-RPC notification.
#[derive(Debug)]
pub struct CodexParsedNotification {
    pub events: Vec<HarnessEvent>,
    /// `Some(Ok(()))` when the turn finished normally, `Some(Err(msg))` when it failed.
    pub turn_completed: Option<Result<(), String>>,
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
                entries.push(format!("{key} = {{ url = {} }}", toml_basic_string(url)));
            }
        }
    }
    if entries.is_empty() {
        "{}".to_string()
    } else {
        format!("{{ {} }}", entries.join(", "))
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

/// Parse a Codex JSON-RPC server notification into normalized `HarnessEvent`s.
pub fn parse_codex_notification(
    turn_id: &str,
    method: &str,
    params: &JsonValue,
    state: &mut CodexStreamState,
) -> CodexParsedNotification {
    let mut events = Vec::new();
    let mut turn_completed = None;

    match method {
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
                    let name = item
                        .get("tool")
                        .or_else(|| item.get("name"))
                        .and_then(JsonValue::as_str)
                        .unwrap_or(item_type)
                        .to_string();
                    let category = if item_type.contains("mcp") {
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
                    events.push(HarnessEvent::ToolCallStarted {
                        turn_id: turn_id.to_string(),
                        call_id,
                        name,
                        category: ToolCategory::Agent,
                        input_preview,
                    });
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
                    let ok = !has_error
                        && !matches!(status_str, "failed" | "declined" | "cancelled" | "error")
                        && exit_code.is_none_or(|code| code == 0);

                    let collab_output =
                        if matches!(item_type, "collabAgentToolCall" | "collab_agent_tool_call") {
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
                    }

                    let summary = item
                        .get("aggregatedOutput")
                        .or_else(|| item.get("output"))
                        .or_else(|| item.get("result"))
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.trim().is_empty())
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
    }
}

fn parse_codex_usage(turn_id: &str, params: &JsonValue) -> Option<HarnessEvent> {
    let root = params.get("tokenUsage").unwrap_or(params);
    let total_bucket = root
        .get("total")
        .or_else(|| root.get("last"))
        .or_else(|| root.get("usage"))
        .unwrap_or(root);
    let last_bucket = root
        .get("last")
        .or_else(|| root.get("total"))
        .or_else(|| root.get("usage"))
        .unwrap_or(root);

    let tokens_in = read_i64(total_bucket, &["inputTokens", "input_tokens"]).unwrap_or(0);
    let base_out = read_i64(total_bucket, &["outputTokens", "output_tokens"]).unwrap_or(0);
    let reasoning_out = read_i64(
        total_bucket,
        &["reasoningOutputTokens", "reasoning_output_tokens"],
    )
    .unwrap_or(0);
    let tokens_out = base_out + reasoning_out;
    let cache_read = read_i64(
        total_bucket,
        &[
            "cachedInputTokens",
            "cached_input_tokens",
            "cacheReadTokens",
        ],
    )
    .unwrap_or(0);
    let cache_write = read_i64(
        total_bucket,
        &["cacheCreationInputTokens", "cache_write_tokens"],
    )
    .unwrap_or(0);

    let last_in = read_i64(last_bucket, &["inputTokens", "input_tokens"]).unwrap_or(0);
    let last_out = read_i64(last_bucket, &["outputTokens", "output_tokens"]).unwrap_or(0)
        + read_i64(
            last_bucket,
            &["reasoningOutputTokens", "reasoning_output_tokens"],
        )
        .unwrap_or(0);
    let last_cr = read_i64(
        last_bucket,
        &[
            "cachedInputTokens",
            "cached_input_tokens",
            "cacheReadTokens",
        ],
    )
    .unwrap_or(0);
    let context_used = read_i64(last_bucket, &["totalTokens", "total_tokens"])
        .unwrap_or(last_in + last_cr + last_out);
    let context_limit = read_i64(
        root,
        &["modelContextWindow", "model_context_window", "contextLimit"],
    )
    .or_else(|| read_i64(last_bucket, &["modelContextWindow", "contextLimit"]))
    .or_else(|| read_i64(total_bucket, &["modelContextWindow", "contextLimit"]))
    .unwrap_or(0);

    if tokens_in == 0 && tokens_out == 0 && context_used == 0 && context_limit == 0 {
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

async fn read_next_line_or_cancel(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    child: &mut RuntimeChild,
    cancel: &CancellationToken,
) -> Result<Option<String>, RuntimeError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            child.kill_tree().await;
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
    tx: &UnboundedSender<HarnessEvent>,
    approve: &Arc<ApprovalResponder>,
    child: &mut RuntimeChild,
    cancel: &CancellationToken,
) -> Result<(), RuntimeError> {
    let id = msg.get("id").cloned().unwrap_or(JsonValue::Null);
    let params = msg.get("params").unwrap_or(&JsonValue::Null);

    if is_approval_method(method) {
        let pending = parse_codex_approval_request(&id, method, params);
        let request_id = pending.request_id.clone();
        let _ = tx.send(HarnessEvent::ApprovalRequested {
            approval: pending.clone(),
        });

        let fut = (approve)(pending);
        let (decision, _message) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                child.kill_tree().await;
                return Err(RuntimeError::Cancelled);
            }
            decision = fut => decision,
        };

        let _ = tx.send(HarnessEvent::ApprovalResolved {
            request_id,
            decision,
        });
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
        let Some(line) = read_next_line_or_cancel(lines, child, cancel).await? else {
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
            handle_server_request(&msg, m, stdin, tx, approve, child, cancel).await?;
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
    let mcp_servers = crate::tools::mcp::collect_effective_mcp_servers(&req.cwd, config);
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
    let _ = wait_for_rpc_response(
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
    .await?;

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
        thread_params.insert("developerInstructions".to_string(), json!(sys));
    }
    let thread_method = if let Some(ext_id) = req
        .external_session_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        thread_params.insert("threadId".to_string(), json!(ext_id));
        "thread/resume"
    } else {
        "thread/start"
    };
    let thread_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": thread_method,
        "params": JsonValue::Object(thread_params),
    });
    write_json_line(&mut stdin, &thread_req).await?;
    let (thread_res, _) = wait_for_rpc_response(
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
    .await?;

    let thread_id = extract_thread_id(&thread_res)
        .or_else(|| req.external_session_id.clone())
        .ok_or_else(|| {
            RuntimeError::Protocol(format!(
                "codex `{thread_method}` response missing threadId: {thread_res}"
            ))
        })?;

    // 4. turn/start
    let mut turn_params = serde_json::Map::new();
    turn_params.insert("threadId".to_string(), json!(thread_id));
    turn_params.insert(
        "input".to_string(),
        build_codex_turn_input(
            &req.prompt,
            &req.cwd,
            &req.blirp_home,
            &req.session_id,
            &req.attachments,
        ),
    );
    turn_params.insert("effort".to_string(), json!(req.effort.as_str()));
    if let Some(model) = req.model_id.as_deref().filter(|m| !m.trim().is_empty()) {
        turn_params.insert("model".to_string(), json!(model));
    }
    let turn_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "turn/start",
        "params": JsonValue::Object(turn_params),
    });
    write_json_line(&mut stdin, &turn_req).await?;
    let (_, mut turn_outcome) = wait_for_rpc_response(
        3,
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
    .await?;

    // 5. Stream notifications and server-to-client approval requests until turn finishes.
    while turn_outcome.is_none() {
        let Some(line) = read_next_line_or_cancel(&mut lines, &mut child, &cancel).await? else {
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
            handle_server_request(&msg, m, &mut stdin, &tx, &approve, &mut child, &cancel).await?;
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
            if parsed.turn_completed.is_some() {
                turn_outcome = parsed.turn_completed;
            }
        }
    }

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
        }),
        Some(Err(err)) => Err(RuntimeError::Protocol(err)),
        None => Err(RuntimeError::Exited(
            "codex stream terminated without completion".into(),
        )),
    }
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
                tokens_in: 12000,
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
                tokens_in: 45000,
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
    }
}
