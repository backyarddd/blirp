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
    UserQuestion, UserQuestionOption,
};
use blirp_core::store::Store;
use serde_json::{Value as JsonValue, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Request passed to [`SubagentSpawner`] by the `spawn_agent` tool (and legacy
/// `spawn_subagent` alias).
#[derive(Debug, Clone)]
pub struct SubagentRequest {
    pub description: String,
    pub agent_type: String,
    pub prompt: String,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub isolated_worktree: bool,
    pub run_in_background: bool,
    pub permission_mode: Option<PermissionMode>,
    pub call_id: String,
}

/// Normalize an arbitrary agent type / role string into one of blirp's four
/// canonical subagent types: `research`, `reviewer`, `coder`, or `general`.
pub fn normalize_agent_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "research" | "explore" | "researcher" => "research",
        "reviewer" | "review" => "reviewer",
        "coder" | "implementer" | "code" => "coder",
        _ => "general",
    }
}

/// Return the allowed built-in tool list for a subagent `agent_type`, or `None`
/// when all tools (minus `spawn_agent` if `can_spawn_children == false`, which
/// `NativeEngine` filters automatically when `subagent_spawner` is `None`) are
/// permitted.
pub fn allowed_tools_for_agent_type(
    agent_type: &str,
    can_spawn_children: bool,
) -> Option<Vec<String>> {
    match agent_type.trim().to_ascii_lowercase().as_str() {
        "research" | "explore" | "researcher" => {
            let mut tools: Vec<String> = [
                "read_file",
                "glob",
                "grep",
                "mem_search",
                "mem_brief",
                "load_skill",
                "web_fetch",
            ]
            .into_iter()
            .map(str::to_string)
            .collect();
            if can_spawn_children {
                tools.push("spawn_agent".to_string());
            }
            Some(tools)
        }
        "reviewer" | "review" => {
            let mut tools: Vec<String> = [
                "read_file",
                "glob",
                "grep",
                "run_shell",
                "mem_search",
                "mem_brief",
                "load_skill",
                "web_fetch",
            ]
            .into_iter()
            .map(str::to_string)
            .collect();
            if can_spawn_children {
                tools.push("spawn_agent".to_string());
            }
            Some(tools)
        }
        _ => None,
    }
}

/// Callback invoked by the `spawn_agent` tool to launch a child session on
/// the same model or any other configured provider/model.
pub type SubagentSpawner = Arc<
    dyn Fn(SubagentRequest) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

/// Registers a cancellation token for a killable native background shell.
pub type BackgroundShellRegistrar = Arc<dyn Fn(String, CancellationToken) + Send + Sync>;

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
    pub external_shell: Option<crate::runtimes::ExternalShellCallback>,
    pub register_bg_shell_cancel: Option<BackgroundShellRegistrar>,
    pub http: reqwest::Client,
    pub gate: Option<Arc<ApprovalGate>>,
    pub extra_env: Vec<(String, String)>,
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
            "spawn_agent" | "spawn_subagent" => ToolCategory::Agent,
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
            "spawn_agent" | "spawn_subagent" => {
                let req = match parse_spawn_agent_args(args, ctx.call_id.clone()) {
                    Ok(req) => req,
                    Err(err_msg) => return ToolOutput::err(err_msg),
                };
                let Some(spawner) = ctx.subagent_spawner.as_ref() else {
                    return ToolOutput::err("subagent spawning is disabled in this context");
                };
                let desc_for_summary = req.description.clone();
                match (spawner)(req).await {
                    Ok(final_message) => {
                        ToolOutput::ok(final_message, format!("{desc_for_summary} finished"))
                    }
                    Err(err_msg) => ToolOutput::err(err_msg),
                }
            }
            unknown => ToolOutput::err(format!("unknown tool `{unknown}`")),
        }
    }
}

fn parse_question_options(val: Option<&JsonValue>) -> Vec<UserQuestionOption> {
    let Some(arr) = val.and_then(JsonValue::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| match item {
            JsonValue::String(s) => {
                let label = s.trim();
                (!label.is_empty()).then(|| UserQuestionOption {
                    label: label.to_string(),
                    description: None,
                })
            }
            JsonValue::Object(obj) => {
                let label = obj
                    .get("label")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                let description = obj
                    .get("description")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                Some(UserQuestionOption {
                    label: label.to_string(),
                    description,
                })
            }
            _ => None,
        })
        .collect()
}

/// Parse structured `questions: [...]` or legacy `{ question, options?, multi_select? }`
/// tool arguments into [`UserQuestion`] entries.
pub(crate) fn parse_user_questions(args: &JsonValue) -> Vec<UserQuestion> {
    if let Some(arr) = args.get("questions").and_then(JsonValue::as_array) {
        let parsed: Vec<UserQuestion> = arr
            .iter()
            .filter_map(|item| {
                let question = item
                    .get("question")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                let header = item
                    .get("header")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let options = parse_question_options(item.get("options"));
                let multi_select = item
                    .get("multi_select")
                    .or_else(|| item.get("multiSelect"))
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                Some(UserQuestion {
                    question: question.to_string(),
                    header,
                    options,
                    multi_select,
                })
            })
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }

    let Some(question) = args
        .get("question")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Vec::new();
    };
    let header = args
        .get("header")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let options = parse_question_options(args.get("options"));
    let multi_select = args
        .get("multi_select")
        .or_else(|| args.get("multiSelect"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    vec![UserQuestion {
        question: question.to_string(),
        header,
        options,
        multi_select,
    }]
}

/// Build a readable fallback summary string from parsed [`UserQuestion`] items.
pub(crate) fn summarize_user_questions(questions: &[UserQuestion]) -> String {
    match questions {
        [] => String::new(),
        [single] => {
            if single.options.is_empty() {
                single.question.clone()
            } else {
                let labels: Vec<&str> = single.options.iter().map(|o| o.label.as_str()).collect();
                format!("{}\nOptions: {}", single.question, labels.join(" | "))
            }
        }
        many => many
            .iter()
            .map(|q| q.question.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub async fn prompt_user_questions(
    session_id: &str,
    call_id: &str,
    args: &JsonValue,
    gate: &ApprovalGate,
    tx: &mpsc::UnboundedSender<HarnessEvent>,
    cancel: &CancellationToken,
) -> Result<String, String> {
    if cancel.is_cancelled() {
        return Err("ask_user cancelled".to_string());
    }
    let questions = parse_user_questions(args);
    if questions.is_empty() {
        return Err("missing required `question` or `questions` argument".to_string());
    }

    let summary = summarize_user_questions(&questions);
    let request_id = blirp_core::new_id();
    let approval = PendingApproval {
        request_id: request_id.clone(),
        call_id: call_id.to_string(),
        tool: "ask_user".into(),
        summary,
        command_or_path: None,
        risk: RiskLevel::Low,
        created_at: blirp_core::now_ms(),
        questions,
        session_id: Some(session_id.to_string()),
    };
    let rx = gate.register(approval.clone());

    struct PendingAskGuard<'a> {
        gate: &'a ApprovalGate,
        tx: &'a mpsc::UnboundedSender<HarnessEvent>,
        request_id: String,
        resolved: bool,
    }
    impl Drop for PendingAskGuard<'_> {
        fn drop(&mut self) {
            if !self.resolved {
                self.gate.resolve(
                    &self.request_id,
                    ApprovalDecision::Deny,
                    Some("ask_user cancelled".into()),
                );
                let _ = self.tx.send(HarnessEvent::ApprovalResolved {
                    request_id: self.request_id.clone(),
                    decision: ApprovalDecision::Deny,
                });
            }
        }
    }

    let mut guard = PendingAskGuard {
        gate,
        tx,
        request_id: request_id.clone(),
        resolved: false,
    };

    let _ = tx.send(HarnessEvent::ApprovalRequested { approval });

    let (decision, reply) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            gate.resolve(&request_id, ApprovalDecision::Deny, Some("Turn cancelled".into()));
            (ApprovalDecision::Deny, Some("Turn cancelled".into()))
        }
        res = rx => res.unwrap_or((ApprovalDecision::Deny, Some("Prompt channel closed".into()))),
    };

    guard.resolved = true;
    let _ = tx.send(HarnessEvent::ApprovalResolved {
        request_id,
        decision,
    });

    if cancel.is_cancelled() {
        return Err("ask_user cancelled".to_string());
    }

    Ok(reply
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| format!("User responded with decision: {}", decision.as_str())))
}

async fn execute_ask_user(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(gate) = ctx.gate.as_ref() else {
        return ToolOutput::err("interactive user prompts are unavailable in this context");
    };
    match prompt_user_questions(
        &ctx.session_id,
        &ctx.call_id,
        args,
        gate,
        &ctx.tx,
        &ctx.cancel,
    )
    .await
    {
        Ok(answer) => ToolOutput::ok(answer, "user answered question".into()),
        Err(msg) => ToolOutput::err(msg),
    }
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
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": 600, "description": "Timeout in seconds (default 120)." },
                    "run_in_background": { "type": "boolean", "description": "Start the command in the background and return immediately; visible in the session Shells panel." },
                    "description": { "type": "string", "description": "Optional short description for the command." }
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
            description: ask_user_description().into(),
            input_schema: ask_user_input_schema(),
        },
        ToolSpec {
            name: "spawn_agent".into(),
            description: spawn_agent_description(None),
            input_schema: spawn_agent_input_schema(),
        },
    ]
}

/// Tool description for `ask_user` shared by `NativeEngine` and `BlirpMcpServer`.
pub fn ask_user_description() -> &'static str {
    "Ask the user one or more clarifying questions interactively with optional structured choices and wait for their reply."
}

/// JSON Schema for the `ask_user` tool shared by `NativeEngine` and
/// `BlirpMcpServer`.
pub fn ask_user_input_schema() -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "questions": {
                "type": "array",
                "description": "Structured list of questions for the user.",
                "items": {
                    "type": "object",
                    "properties": {
                        "question": { "type": "string", "description": "Concise question for the user." },
                        "header": { "type": "string", "description": "Optional short label for the question." },
                        "options": {
                            "type": "array",
                            "description": "Optional suggested choices (strings or `{ label, description? }` objects).",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "label": { "type": "string" },
                                    "description": { "type": "string" }
                                },
                                "required": ["label"]
                            }
                        },
                        "multi_select": { "type": "boolean", "description": "Allow selecting multiple choices." }
                    },
                    "required": ["question"]
                }
            },
            "question": { "type": "string", "description": "Legacy single question string." },
            "options": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional list of suggested choices for legacy single-question form."
            },
            "multi_select": { "type": "boolean", "description": "Allow selecting multiple choices for legacy single-question form." }
        }
    })
}

const SPAWN_AGENT_BASE_DESCRIPTION: &str = "Spawn a focused child agent session with a fresh isolated history to handle a research, review, or implementation subtask and return only its final answer. Multiple `spawn_agent` calls in the same turn run concurrently.";

/// Build the `spawn_agent` tool description shared by `NativeEngine` and
/// `BlirpMcpServer`, optionally appending a concise summary of all currently
/// connected providers and sample models.
pub fn spawn_agent_description(providers_hint: Option<&str>) -> String {
    match providers_hint.map(str::trim).filter(|s| !s.is_empty()) {
        Some(hint) => format!(
            "{SPAWN_AGENT_BASE_DESCRIPTION} Specify any connected `provider_id` and/or `model` (or `'provider/model'`). Connected providers: {hint}"
        ),
        None => SPAWN_AGENT_BASE_DESCRIPTION.to_string(),
    }
}

/// JSON Schema for the `spawn_agent` tool shared by `NativeEngine` and
/// `BlirpMcpServer`.
pub fn spawn_agent_input_schema() -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "description": { "type": "string", "description": "Short 3-6 word summary of the subagent's task (shown in the UI header, e.g. 'Explore quota and runtime')" },
            "prompt": { "type": "string", "description": "Complete, self-contained instructions for the child agent. It starts with a fresh history and does NOT see parent messages." },
            "agent_type": {
                "type": "string",
                "enum": ["research", "coder", "reviewer", "general"],
                "default": "general",
                "description": "Agent type controlling tool access and system prompt: research (read-only), reviewer (read + shell), coder/general (full tools)."
            },
            "model": { "type": "string", "description": "Optional model override (model id or 'provider/model', e.g. 'claude-haiku-4-5' or 'codex/gpt-5.4')" },
            "provider_id": { "type": "string", "description": "Optional provider override" },
            "isolated_worktree": { "type": "boolean", "description": "Run in an isolated git worktree" },
            "run_in_background": { "type": "boolean", "description": "Return child session id immediately and notify parent when done" },
            "permission_mode": {
                "type": "string",
                "enum": ["plan", "ask", "auto_edit", "bypass"],
                "description": "Optional permission ceiling (plan, ask, auto_edit, bypass)"
            }
        },
        "required": ["description", "prompt"]
    })
}

/// Parse raw JSON arguments for `spawn_agent` (or legacy `spawn_subagent`)
/// into a validated [`SubagentRequest`]. Shared by `NativeEngine` and
/// `BlirpMcpServer`.
pub fn parse_spawn_agent_args(
    args: &JsonValue,
    call_id: String,
) -> Result<SubagentRequest, String> {
    let prompt = match args.get("prompt").and_then(JsonValue::as_str) {
        Some(p) if !p.trim().is_empty() => p.to_string(),
        _ => return Err("missing required string argument `prompt`".to_string()),
    };
    let description = args
        .get("description")
        .or_else(|| args.get("role"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            prompt
                .lines()
                .next()
                .unwrap_or("Subagent task")
                .trim()
                .chars()
                .take(60)
                .collect()
        });
    let agent_type = args
        .get("agent_type")
        .or_else(|| args.get("role"))
        .and_then(JsonValue::as_str)
        .map(normalize_agent_type)
        .unwrap_or("general")
        .to_string();
    let provider_id = args
        .get("provider_id")
        .or_else(|| args.get("provider"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let model_id = args
        .get("model")
        .or_else(|| args.get("model_id"))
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
                return Err(format!(
                    "invalid `permission_mode` `{raw}`; expected one of: plan, ask, auto_edit, bypass"
                ));
            }
        },
        None => None,
    };
    Ok(SubagentRequest {
        description,
        agent_type,
        prompt,
        provider_id,
        model_id,
        isolated_worktree,
        run_in_background,
        permission_mode,
        call_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use blirp_core::paths::Paths;

    #[test]
    fn parse_spawn_agent_args_accepts_provider_alias() {
        let req = parse_spawn_agent_args(
            &json!({
                "description": "Review",
                "prompt": "hi",
                "provider": "claude_code",
                "model": "claude-opus-5-5"
            }),
            "call-1".to_string(),
        )
        .unwrap();
        assert_eq!(req.provider_id.as_deref(), Some("claude_code"));
        assert_eq!(req.model_id.as_deref(), Some("claude-opus-5-5"));

        let both = parse_spawn_agent_args(
            &json!({
                "prompt": "hi",
                "provider_id": "codex",
                "provider": "claude_code"
            }),
            "call-2".to_string(),
        )
        .unwrap();
        assert_eq!(both.provider_id.as_deref(), Some("codex"));
    }

    #[test]
    fn parse_user_questions_handles_structured_and_legacy() {
        let multi = parse_user_questions(&json!({
            "questions": [
                {
                    "question": "Which database?",
                    "header": "Storage",
                    "options": [
                        { "label": "SQLite", "description": "Embedded single file" },
                        "Postgres"
                    ],
                    "multi_select": false
                },
                {
                    "question": "Which features?",
                    "options": [
                        { "label": "Auth" },
                        { "label": "Billing", "description": "Stripe webhooks" }
                    ],
                    "multiSelect": true
                }
            ]
        }));
        assert_eq!(multi.len(), 2);
        assert_eq!(multi[0].question, "Which database?");
        assert_eq!(multi[0].header.as_deref(), Some("Storage"));
        assert!(!multi[0].multi_select);
        assert_eq!(
            multi[0].options,
            vec![
                UserQuestionOption {
                    label: "SQLite".into(),
                    description: Some("Embedded single file".into()),
                },
                UserQuestionOption {
                    label: "Postgres".into(),
                    description: None,
                },
            ]
        );
        assert_eq!(multi[1].question, "Which features?");
        assert_eq!(multi[1].header, None);
        assert!(multi[1].multi_select);
        assert_eq!(multi[1].options.len(), 2);

        let legacy = parse_user_questions(&json!({
            "question": "Proceed with deploy?",
            "options": ["Yes", "No"],
            "multi_select": true
        }));
        assert_eq!(
            legacy,
            vec![UserQuestion {
                question: "Proceed with deploy?".into(),
                header: None,
                options: vec![
                    UserQuestionOption {
                        label: "Yes".into(),
                        description: None,
                    },
                    UserQuestionOption {
                        label: "No".into(),
                        description: None,
                    },
                ],
                multi_select: true,
            }]
        );

        assert!(parse_user_questions(&json!({})).is_empty());
    }

    #[tokio::test]
    async fn execute_ask_user_populates_pending_approval_questions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        std::fs::create_dir_all(paths.home()).unwrap();
        let store = Arc::new(Store::open(&paths.db_file()).unwrap());
        let gate = Arc::new(ApprovalGate::new());
        let (tx, mut rx) = mpsc::unbounded_channel();

        let ctx = ToolContext {
            session_id: "s1".into(),
            project_id: "p1".into(),
            turn_id: "t1".into(),
            call_id: "c1".into(),
            cwd: dir.path().to_path_buf(),
            blirp_home: paths.home().to_path_buf(),
            turn_seq: 1,
            store,
            tx,
            cancel: CancellationToken::new(),
            subagent_spawner: None,
            external_shell: None,
            register_bg_shell_cancel: None,
            http: reqwest::Client::new(),
            gate: Some(gate.clone()),
            extra_env: Vec::new(),
        };

        // 1. Multi-question structured payload
        let gate_multi = gate.clone();
        let ctx_multi = ctx.clone();
        let task = tokio::spawn(async move {
            execute_ask_user(
                &ctx_multi,
                &json!({
                    "questions": [
                        {
                            "question": "Pick runtime",
                            "header": "Runtime",
                            "options": [
                                { "label": "Node", "description": "LTS" },
                                { "label": "Bun" }
                            ]
                        },
                        {
                            "question": "Enable strict mode?",
                            "options": ["Yes", "No"],
                            "multi_select": true
                        }
                    ]
                }),
            )
            .await
        });

        let ev = rx.recv().await.unwrap();
        let req_id = match ev {
            HarnessEvent::ApprovalRequested { approval } => {
                assert_eq!(approval.tool, "ask_user");
                assert_eq!(approval.questions.len(), 2);
                assert_eq!(approval.questions[0].header.as_deref(), Some("Runtime"));
                assert_eq!(approval.questions[0].options[0].label, "Node");
                assert_eq!(
                    approval.questions[0].options[0].description.as_deref(),
                    Some("LTS")
                );
                assert!(approval.questions[1].multi_select);
                approval.request_id
            }
            other => panic!("unexpected event: {other:?}"),
        };
        assert!(gate_multi.resolve(
            &req_id,
            ApprovalDecision::AllowOnce,
            Some("Node; Yes".into())
        ));
        let out = task.await.unwrap();
        assert!(!out.is_error);
        assert_eq!(out.content, "Node; Yes");
        // Drain ApprovalResolved
        let _ = rx.recv().await;

        // 2. Legacy single-question payload
        let gate_legacy = gate.clone();
        let task2 = tokio::spawn(async move {
            execute_ask_user(
                &ctx,
                &json!({
                    "question": "Continue?",
                    "options": ["Yes", "Skip"]
                }),
            )
            .await
        });
        let ev2 = rx.recv().await.unwrap();
        let req_id2 = match ev2 {
            HarnessEvent::ApprovalRequested { approval } => {
                assert_eq!(approval.tool, "ask_user");
                assert_eq!(approval.questions.len(), 1);
                assert_eq!(approval.questions[0].question, "Continue?");
                assert_eq!(approval.questions[0].options.len(), 2);
                assert_eq!(approval.questions[0].options[1].label, "Skip");
                assert_eq!(approval.summary, "Continue?\nOptions: Yes | Skip");
                approval.request_id
            }
            other => panic!("unexpected event: {other:?}"),
        };
        assert!(gate_legacy.resolve(&req_id2, ApprovalDecision::AllowOnce, Some("Yes".into())));
        let out2 = task2.await.unwrap();
        assert!(!out2.is_error);
        assert_eq!(out2.content, "Yes");
    }

    #[tokio::test]
    async fn prompt_user_questions_drop_cleans_up_pending_approval() {
        let gate = ApprovalGate::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        // Empty/missing questions returns Err before registering anything on gate.
        let err = prompt_user_questions("s1", "c0", &json!({}), &gate, &tx, &cancel)
            .await
            .unwrap_err();
        assert!(err.contains("question"));
        assert!(gate.pending_approvals().is_empty());
        assert!(rx.try_recv().is_err());

        let args = json!({
            "question": "Continue?",
            "options": ["Yes", "No"]
        });

        let req_id = {
            let mut fut = std::pin::pin!(prompt_user_questions(
                "s1", "c1", &args, &gate, &tx, &cancel
            ));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(fut.as_mut().poll(&mut cx).is_pending());

            let pending = gate.pending_approvals();
            assert_eq!(pending.len(), 1);

            match rx.try_recv().expect("expected ApprovalRequested event") {
                HarnessEvent::ApprovalRequested { approval } => {
                    assert_eq!(approval.request_id, pending[0].request_id);
                    approval.request_id
                }
                other => panic!("unexpected event: {other:?}"),
            }
            // Drop `fut` early without resolving.
        };

        assert!(
            gate.pending_approvals().is_empty(),
            "dropping prompt_user_questions must remove pending approval from gate"
        );
        match rx.try_recv().expect("expected ApprovalResolved event") {
            HarnessEvent::ApprovalResolved {
                request_id,
                decision,
            } => {
                assert_eq!(request_id, req_id);
                assert_eq!(decision, ApprovalDecision::Deny);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "expected ApprovalResolved to be emitted exactly once"
        );
    }

    #[tokio::test]
    async fn prompt_user_questions_precancelled_skips_gate_and_events() {
        let gate = ApprovalGate::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        cancel.cancel();

        let args = json!({
            "question": "Continue?",
            "options": ["Yes", "No"]
        });

        let err = prompt_user_questions("s1", "c1", &args, &gate, &tx, &cancel)
            .await
            .unwrap_err();
        assert_eq!(err, "ask_user cancelled");
        assert!(
            gate.pending_approvals().is_empty(),
            "precancelled prompt_user_questions must not register on ApprovalGate"
        );
        assert!(
            rx.try_recv().is_err(),
            "precancelled prompt_user_questions must not emit any events"
        );
    }
}
