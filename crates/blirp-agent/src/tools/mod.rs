//! Built-in tool registry, execution context, category/risk classification, and
//! MCP tool dispatch.

pub mod board;
pub mod fs;
pub mod mcp;
pub mod memory;
pub mod search;
pub mod shell;
pub mod web;

use crate::ir::ToolSpec;
use crate::policy::ApprovalGate;
use blirp_core::model::{
    ApprovalDecision, HarnessEvent, PendingApproval, PermissionMode, RiskLevel, ToolCategory,
};
use blirp_core::store::Store;
use serde_json::{Value as JsonValue, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Request passed to [`SubagentSpawner`] by the `spawn_subagent` tool.
#[derive(Debug, Clone)]
pub struct SubagentRequest {
    pub role: String,
    pub prompt: String,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub isolated_worktree: bool,
    pub run_in_background: bool,
    pub permission_mode: Option<PermissionMode>,
    pub call_id: String,
}

/// Callback invoked by the `spawn_subagent` tool to launch a child session on
/// the same model or any other configured provider/model.
pub type SubagentSpawner = Arc<
    dyn Fn(SubagentRequest) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

/// Execution context passed to every tool invocation.
#[derive(Clone)]
pub struct ToolContext {
    pub session_id: String,
    pub project_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub cwd: PathBuf,
    pub blirp_home: PathBuf,
    pub turn_seq: i64,
    pub store: Arc<Store>,
    pub tx: mpsc::UnboundedSender<HarnessEvent>,
    pub cancel: CancellationToken,
    pub subagent_spawner: Option<SubagentSpawner>,
    pub http: reqwest::Client,
    pub gate: Option<Arc<ApprovalGate>>,
}

/// Result of executing one tool call.
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    pub summary: String,
}

impl ToolOutput {
    pub fn ok(content: String, summary: String) -> Self {
        Self {
            content,
            is_error: false,
            summary,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        let msg = message.into();
        let summary: String = msg.chars().take(120).collect();
        Self {
            content: msg,
            is_error: true,
            summary,
        }
    }
}

/// Registry exposing built-in + connected MCP tools to `NativeEngine`.
#[derive(Clone)]
pub struct ToolRegistry {
    mcp: mcp::McpManager,
}

impl ToolRegistry {
    pub fn new(mcp: mcp::McpManager) -> Self {
        Self { mcp }
    }

    pub fn mcp(&self) -> &mcp::McpManager {
        &self.mcp
    }

    /// Return all built-in + global active MCP tool definitions.
    pub async fn specs(&self) -> Vec<ToolSpec> {
        self.specs_for_cwd(None).await
    }

    /// Return all built-in + MCP tool definitions visible to `cwd` (global
    /// servers plus any repo `.mcp.json` servers scoped to `cwd`).
    pub async fn specs_for_cwd(&self, cwd: Option<&Path>) -> Vec<ToolSpec> {
        let mut tools = builtin_tool_specs();
        tools.extend(self.mcp.tool_specs_for_cwd(cwd).await);
        tools
    }

    /// Classify a tool name into a UI/policy [`ToolCategory`].
    pub fn category(name: &str) -> ToolCategory {
        if name.starts_with("mcp__") {
            return ToolCategory::Mcp;
        }
        match name {
            "read_file" | "mem_search" | "mem_brief" | "load_skill" => ToolCategory::Read,
            "glob" | "grep" | "web_fetch" => ToolCategory::Search,
            "edit_file" | "write_file" => ToolCategory::Edit,
            "run_shell" => ToolCategory::Shell,
            "update_board" | "mem_record" | "ask_user" => ToolCategory::Plan,
            "spawn_subagent" => ToolCategory::Agent,
            _ => ToolCategory::Mcp,
        }
    }

    /// True if the tool is strictly read-only and safe to execute concurrently
    /// in a `JoinSet` batch.
    pub fn is_read_only(name: &str) -> bool {
        matches!(
            name,
            "read_file" | "glob" | "grep" | "mem_search" | "mem_brief" | "load_skill" | "web_fetch"
        )
    }

    /// Extract the target file path (if any) from tool arguments for policy checks.
    pub fn target_path(name: &str, args: &JsonValue) -> Option<PathBuf> {
        match name {
            "edit_file" | "write_file" | "read_file" => args
                .get("path")
                .and_then(JsonValue::as_str)
                .map(PathBuf::from),
            _ => None,
        }
    }

    /// Extract the shell command string (if any) for policy checks & approvals.
    pub fn command_preview(name: &str, args: &JsonValue) -> Option<String> {
        match name {
            "run_shell" => args
                .get("command")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            "edit_file" | "write_file" | "read_file" => args
                .get("path")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            _ => None,
        }
    }

    /// Execute a built-in or MCP tool by name.
    pub async fn execute(&self, ctx: &ToolContext, name: &str, args: &JsonValue) -> ToolOutput {
        if name.starts_with("mcp__") {
            return self.mcp.call_tool_for_cwd(Some(&ctx.cwd), name, args).await;
        }
        match name {
            "read_file" => {
                let ctx = ctx.clone();
                let args = args.clone();
                tokio::task::spawn_blocking(move || fs::read_file(&ctx, &args))
                    .await
                    .unwrap_or_else(|e| ToolOutput::err(format!("read_file task failed: {e}")))
            }
            "edit_file" => {
                let ctx = ctx.clone();
                let args = args.clone();
                tokio::task::spawn_blocking(move || fs::edit_file(&ctx, &args))
                    .await
                    .unwrap_or_else(|e| ToolOutput::err(format!("edit_file task failed: {e}")))
            }
            "write_file" => {
                let ctx = ctx.clone();
                let args = args.clone();
                tokio::task::spawn_blocking(move || fs::write_file(&ctx, &args))
                    .await
                    .unwrap_or_else(|e| ToolOutput::err(format!("write_file task failed: {e}")))
            }
            "glob" => {
                let ctx = ctx.clone();
                let args = args.clone();
                tokio::task::spawn_blocking(move || search::glob_files(&ctx, &args))
                    .await
                    .unwrap_or_else(|e| ToolOutput::err(format!("glob task failed: {e}")))
            }
            "grep" => {
                let ctx = ctx.clone();
                let args = args.clone();
                tokio::task::spawn_blocking(move || search::grep_files(&ctx, &args))
                    .await
                    .unwrap_or_else(|e| ToolOutput::err(format!("grep task failed: {e}")))
            }
            "run_shell" => shell::run_shell(ctx, args).await,
            "update_board" => board::update_board(ctx, args),
            "mem_search" => memory::mem_search(ctx, args),
            "mem_brief" => memory::mem_brief(ctx, args),
            "mem_record" => memory::mem_record(ctx, args),
            "load_skill" => {
                let Some(skill_name) = args
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    return ToolOutput::err("missing required string argument `name`");
                };
                let cwd = ctx.cwd.clone();
                let blirp_home = ctx.blirp_home.clone();
                let name_for_summary = skill_name.clone();
                match tokio::task::spawn_blocking(move || {
                    crate::skills::read_skill_body_in(&cwd, Some(&blirp_home), &skill_name)
                })
                .await
                {
                    Ok(Ok(body)) => {
                        ToolOutput::ok(body, format!("loaded skill `{name_for_summary}`"))
                    }
                    Ok(Err(e)) => ToolOutput::err(e),
                    Err(e) => ToolOutput::err(format!("load_skill task failed: {e}")),
                }
            }
            "web_fetch" => web::web_fetch(&ctx.http, args, ctx.cancel.clone()).await,
            "ask_user" => execute_ask_user(ctx, args).await,
            "spawn_subagent" => {
                let role = args
                    .get("role")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("worker")
                    .to_string();
                let prompt = match args.get("prompt").and_then(JsonValue::as_str) {
                    Some(p) if !p.trim().is_empty() => p.to_string(),
                    _ => return ToolOutput::err("missing required string argument `prompt`"),
                };
                let provider_id = args
                    .get("provider_id")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let model_id = args
                    .get("model_id")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let isolated_worktree = args
                    .get("isolated_worktree")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                let run_in_background = args
                    .get("run_in_background")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                let permission_mode = match args
                    .get("permission_mode")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => match raw.parse::<PermissionMode>() {
                        Ok(m) => Some(m),
                        Err(_) => {
                            return ToolOutput::err(format!(
                                "invalid `permission_mode` `{raw}`; expected one of: plan, ask, auto_edit, bypass"
                            ));
                        }
                    },
                    None => None,
                };
                let Some(spawner) = ctx.subagent_spawner.as_ref() else {
                    return ToolOutput::err("subagent spawning is disabled in this context");
                };
                let label = match (&provider_id, &model_id) {
                    (Some(p), Some(m)) => format!("{role} ({p}/{m})"),
                    (Some(p), None) => format!("{role} ({p})"),
                    (None, Some(m)) => format!("{role} ({m})"),
                    (None, None) => role.clone(),
                };
                match (spawner)(SubagentRequest {
                    role,
                    prompt,
                    provider_id,
                    model_id,
                    isolated_worktree,
                    run_in_background,
                    permission_mode,
                    call_id: ctx.call_id.clone(),
                })
                .await
                {
                    Ok(summary) => ToolOutput::ok(summary, format!("subagent `{label}` finished")),
                    Err(e) => ToolOutput::err(format!("subagent `{label}` failed: {e}")),
                }
            }
            unknown => ToolOutput::err(format!("unknown tool `{unknown}`")),
        }
    }
}

async fn execute_ask_user(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(question) = args
        .get("question")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ToolOutput::err("missing required string argument `question`");
    };
    let Some(gate) = ctx.gate.as_ref() else {
        return ToolOutput::err("interactive user prompts are unavailable in this context");
    };

    let options: Vec<String> = args
        .get("options")
        .and_then(JsonValue::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let summary = if options.is_empty() {
        question.to_string()
    } else {
        format!("{question}\nOptions: {}", options.join(" | "))
    };

    let request_id = blirp_core::new_id();
    let approval = PendingApproval {
        request_id: request_id.clone(),
        call_id: ctx.call_id.clone(),
        tool: "ask_user".into(),
        summary,
        command_or_path: None,
        risk: RiskLevel::Low,
        created_at: blirp_core::now_ms(),
    };
    let rx = gate.register(approval.clone());
    let _ = ctx.tx.send(HarnessEvent::ApprovalRequested { approval });

    let (decision, reply) = tokio::select! {
        _ = ctx.cancel.cancelled() => {
            gate.resolve(&request_id, ApprovalDecision::Deny, Some("Turn cancelled".into()));
            (ApprovalDecision::Deny, Some("Turn cancelled".into()))
        }
        res = rx => res.unwrap_or((ApprovalDecision::Deny, Some("Prompt channel closed".into()))),
    };

    let _ = ctx.tx.send(HarnessEvent::ApprovalResolved {
        request_id,
        decision,
    });

    if ctx.cancel.is_cancelled() {
        return ToolOutput::err("ask_user cancelled");
    }

    let answer = reply
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| format!("User responded with decision: {}", decision.as_str()));
    ToolOutput::ok(answer, "user answered question".into())
}

/// Static schema definitions for all built-in native harness tools.
pub fn builtin_tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "read_file".into(),
            description: "Read a UTF-8 text file with 1-based line numbers. Supports optional `offset` (start line) and `limit` (line count, default 400).".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path relative to workspace cwd or absolute." },
                    "offset": { "type": "integer", "minimum": 1, "description": "1-based start line." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Max lines to read." }
                },
                "required": ["path"]
            }),
        },
        ToolSpec {
            name: "edit_file".into(),
            description: "Replace an exact string in a file atomically, recording a pre-edit checkpoint and emitting a unified diff. Fails if `old_string` is missing or ambiguous unless `replace_all` is true.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path to edit." },
                    "old_string": { "type": "string", "description": "Exact existing text to replace." },
                    "new_string": { "type": "string", "description": "Replacement text." },
                    "replace_all": { "type": "boolean", "description": "Replace every occurrence instead of requiring a unique match." }
                },
                "required": ["path", "old_string", "new_string"]
            }),
        },
        ToolSpec {
            name: "write_file".into(),
            description: "Create or overwrite a file atomically, recording a pre-write checkpoint and emitting a diff.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path to write." },
                    "content": { "type": "string", "description": "Full file content." }
                },
                "required": ["path", "content"]
            }),
        },
        ToolSpec {
            name: "glob".into(),
            description: "Find files matching a glob pattern (e.g. `**/*.rs`, `*.toml`), respecting `.gitignore`.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern." },
                    "path": { "type": "string", "description": "Optional subdirectory to search in." }
                },
                "required": ["pattern"]
            }),
        },
        ToolSpec {
            name: "grep".into(),
            description: "Search file contents with a regular expression, respecting `.gitignore`.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Rust regex pattern." },
                    "path": { "type": "string", "description": "Optional subdirectory or file." },
                    "glob": { "type": "string", "description": "Optional filename glob filter (e.g. `*.rs`)." },
                    "case_insensitive": { "type": "boolean" }
                },
                "required": ["pattern"]
            }),
        },
        ToolSpec {
            name: "run_shell".into(),
            description: "Run a shell command in the session working directory with live streaming output and automatic process-tree cleanup on timeout or cancel.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to execute." },
                    "cwd": { "type": "string", "description": "Optional working directory override." },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600, "description": "Timeout in seconds (default 120)." }
                },
                "required": ["command"]
            }),
        },
        ToolSpec {
            name: "update_board".into(),
            description: "Update the session's visible task checklist board.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "title": { "type": "string" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "done", "blocked"] }
                            },
                            "required": ["id", "title", "status"]
                        }
                    }
                },
                "required": ["items"]
            }),
        },
        ToolSpec {
            name: "mem_search".into(),
            description: "Full-text search across blirp project memory records and past session transcripts.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "project": { "type": "string", "description": "`current` (default), `all`, or a project id." },
                    "kind": { "type": "string", "enum": ["record", "event"] },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                },
                "required": ["query"]
            }),
        },
        ToolSpec {
            name: "mem_brief".into(),
            description: "Read the project's brief and all active memory records.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "`current` (default) or a project id." }
                }
            }),
        },
        ToolSpec {
            name: "mem_record".into(),
            description: "Save a durable memory record (`decision`, `plan`, `note`, `open_thread`, or `gotcha`) for future sessions in this project.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["decision", "plan", "note", "open_thread", "gotcha"] },
                    "title": { "type": "string" },
                    "body": { "type": "string" }
                },
                "required": ["kind", "title", "body"]
            }),
        },
        ToolSpec {
            name: "load_skill".into(),
            description: "Load the full markdown instructions of a discovered SKILL.md skill by its exact name.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Exact skill name from the Available Skills index." }
                },
                "required": ["name"]
            }),
        },
        ToolSpec {
            name: "web_fetch".into(),
            description: "Fetch a public HTTP/HTTPS URL safely (with SSRF protection), stripping HTML to readable text capped at 32 KiB.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Public http:// or https:// URL to fetch." },
                    "max_chars": { "type": "integer", "minimum": 256, "maximum": 32768, "description": "Optional character cap (default 32768)." }
                },
                "required": ["url"]
            }),
        },
        ToolSpec {
            name: "ask_user".into(),
            description: "Ask the user a clarifying question interactively and wait for their reply.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "Concise question for the user." },
                    "options": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of suggested choices."
                    }
                },
                "required": ["question"]
            }),
        },
        ToolSpec {
            name: "spawn_subagent".into(),
            description: "Spawn a focused child subagent session to handle an isolated research, review, or implementation subtask and return its final summary. Optionally pass `provider_id` and `model_id` to delegate to another configured model or CLI runtime (e.g. `deepseek`, `openai`, `anthropic`, `openrouter`, `gemini`, `ollama`, `codex`, `claude_code`, `opencode`), `isolated_worktree: true` for a dedicated git worktree, or `permission_mode` (`plan`, `ask`, `auto_edit`, `bypass`, clamped to parent's ceiling).".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "role": { "type": "string", "description": "Short role label (e.g. `researcher`, `reviewer`, `tester`)." },
                    "prompt": { "type": "string", "description": "Self-contained task instructions for the subagent." },
                    "provider_id": { "type": "string", "description": "Optional target provider id (defaults to current session provider)." },
                    "model_id": { "type": "string", "description": "Optional target model id (defaults to current session model or provider default)." },
                    "isolated_worktree": { "type": "boolean", "description": "Run the subagent inside a dedicated git worktree branched from HEAD." },
                    "run_in_background": { "type": "boolean", "description": "If true, launch the subagent asynchronously in the background and return its session_id immediately; it reports back to the parent when finished." },
                    "permission_mode": {
                        "type": "string",
                        "enum": ["plan", "ask", "auto_edit", "bypass"],
                        "description": "Optional permission ceiling for the subagent (never exceeds parent permission mode)."
                    }
                },
                "required": ["role", "prompt"]
            }),
        },
    ]
}
