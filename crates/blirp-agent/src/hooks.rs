//! Deterministic lifecycle hook runner across all blirp harness engines
//! (`SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostEdit`, `PostToolUse`,
//! `PostToolUseFailure`, `Notification`, `SubagentStart`, `SubagentStop`,
//! `PreCompact`, `Stop`, `SessionEnd`).
//!
//! Loads hooks from three layers (in execution order):
//! 1. Global `config.toml` (`[[harness.hooks]]`)
//! 2. Global `~/.blirp/hooks.json`
//! 3. Project `<cwd>/.blirp/hooks.json`
//!
//! Both flat JSON arrays (`[{ "event": "pre_tool_use", "matcher": "Bash", "command": "..." }]`)
//! and Claude Code / Codex nested maps (`{ "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "..." }] }] } }`)
//! are accepted.
//!
//! Hook stdout protocol:
//! - Exit code `2`: blocks execution using stderr (or stdout) as reason.
//! - Exit code `0` with JSON stdout: supports Claude Code / Codex response fields:
//!   - `decision`: `"block"` | `"deny"` | `"allow"`
//!   - `continue`: `false` (blocks with `stopReason` / `reason`)
//!   - `hookSpecificOutput.permissionDecision`: `"allow"` | `"deny"`
//!   - `hookSpecificOutput.permissionDecisionReason` / `reason`
//!   - `hookSpecificOutput.additionalContext` / `additionalContext` / `systemMessage`
//!   - `hookSpecificOutput.updatedInput` / `updatedInput`

use crate::policy::glob_match;
use blirp_core::config::{Config, HarnessHookConfig, HookEvent};
use blirp_core::model::{HarnessEvent, HookOverviewItem, SessionHooksOverview};
use blirp_core::proc_tree::ProcessTree;
use serde_json::{Value as JsonValue, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

const MAX_HOOK_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_ENV_PAYLOAD_BYTES: usize = 16 * 1024;

/// Result of running configured hooks for a lifecycle event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    Allow,
    Block(String),
}

/// Detailed execution trace for a single hook command, emitted into the
/// session Audit log via `HarnessEvent::HookExecuted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookExecutionRecord {
    pub event: String,
    pub tool: Option<String>,
    pub command: String,
    pub blocked: bool,
    pub output: Option<String>,
    pub duration_ms: i64,
}

impl HookExecutionRecord {
    pub fn into_harness_event(self) -> HarnessEvent {
        HarnessEvent::HookExecuted {
            event: self.event,
            tool: self.tool,
            command: self.command,
            blocked: self.blocked,
            output: self.output,
            duration_ms: self.duration_ms,
        }
    }
}

/// Rich structured result from [`run_hooks_detailed`].
#[derive(Debug, Clone, PartialEq)]
pub struct HookRunReport {
    pub outcome: HookOutcome,
    /// Explicitly approved by a hook (`hookSpecificOutput.permissionDecision == "allow"`).
    pub explicit_allow: bool,
    /// Optional context injected by hooks (`additionalContext` / `systemMessage`).
    pub additional_context: Option<String>,
    /// Optional modified tool input returned by a `PreToolUse` hook.
    pub updated_input: Option<JsonValue>,
    /// Execution trace records for audit visibility.
    pub records: Vec<HookExecutionRecord>,
}

impl HookRunReport {
    pub fn allow() -> Self {
        Self {
            outcome: HookOutcome::Allow,
            explicit_allow: false,
            additional_context: None,
            updated_input: None,
            records: Vec::new(),
        }
    }
}

pub fn event_name(event: HookEvent) -> &'static str {
    match event {
        HookEvent::SessionStart => "session_start",
        HookEvent::UserPromptSubmit => "user_prompt_submit",
        HookEvent::PreToolUse => "pre_tool_use",
        HookEvent::PostEdit => "post_edit",
        HookEvent::PostToolUse => "post_tool_use",
        HookEvent::PostToolUseFailure => "post_tool_use_failure",
        HookEvent::Notification => "notification",
        HookEvent::SubagentStart => "subagent_start",
        HookEvent::SubagentStop => "subagent_stop",
        HookEvent::PreCompact => "pre_compact",
        HookEvent::Stop => "stop",
        HookEvent::SessionEnd => "session_end",
    }
}

pub fn claude_event_name(event: HookEvent) -> Option<&'static str> {
    match event {
        HookEvent::SessionStart => Some("SessionStart"),
        HookEvent::UserPromptSubmit => Some("UserPromptSubmit"),
        HookEvent::PreToolUse => Some("PreToolUse"),
        HookEvent::PostToolUse => Some("PostToolUse"),
        HookEvent::PostToolUseFailure => Some("PostToolUseFailure"),
        HookEvent::Notification => Some("Notification"),
        HookEvent::SubagentStart => Some("SubagentStart"),
        HookEvent::SubagentStop => Some("SubagentStop"),
        HookEvent::PreCompact => Some("PreCompact"),
        HookEvent::Stop => Some("Stop"),
        HookEvent::SessionEnd => Some("SessionEnd"),
        HookEvent::PostEdit => None,
    }
}

pub fn parse_hook_event_name(raw: &str) -> Option<HookEvent> {
    let normalized: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match normalized.as_str() {
        "sessionstart" => Some(HookEvent::SessionStart),
        "userpromptsubmit" | "beforeagent" => Some(HookEvent::UserPromptSubmit),
        "pretooluse" | "beforetool" => Some(HookEvent::PreToolUse),
        "postedit" | "afteredit" => Some(HookEvent::PostEdit),
        "posttooluse" | "aftertool" => Some(HookEvent::PostToolUse),
        "posttoolusefailure" => Some(HookEvent::PostToolUseFailure),
        "notification" => Some(HookEvent::Notification),
        "subagentstart" => Some(HookEvent::SubagentStart),
        "subagentstop" => Some(HookEvent::SubagentStop),
        "precompact" | "precompress" => Some(HookEvent::PreCompact),
        "stop" | "afteragent" => Some(HookEvent::Stop),
        "sessionend" => Some(HookEvent::SessionEnd),
        _ => None,
    }
}

pub fn project_hooks_path(cwd: &Path) -> PathBuf {
    cwd.join(".blirp").join("hooks.json")
}

pub fn global_hooks_path(blirp_home: &Path) -> PathBuf {
    blirp_home.join("hooks.json")
}

/// Parse a `hooks.json` file supporting either:
/// - flat JSON array of [`HarnessHookConfig`]
/// - `{ "hooks": [ ... ] }`
/// - Claude Code / Codex `{ "hooks": { "PreToolUse": [{ "matcher": "...", "hooks": [{ "type": "command", "command": "..." }] }] } }`
pub fn parse_hooks_json(raw: &str) -> Vec<HarnessHookConfig> {
    let Ok(val) = serde_json::from_str::<JsonValue>(raw) else {
        return Vec::new();
    };
    if let Some(arr) = val.as_array() {
        return parse_flat_hook_array(arr);
    }
    if let Some(hooks_field) = val.get("hooks") {
        if let Some(arr) = hooks_field.as_array() {
            return parse_flat_hook_array(arr);
        }
        if let Some(map) = hooks_field.as_object() {
            return parse_claude_hooks_map(map);
        }
    }
    if let Some(map) = val.as_object() {
        return parse_claude_hooks_map(map);
    }
    Vec::new()
}

fn parse_flat_hook_array(arr: &[JsonValue]) -> Vec<HarnessHookConfig> {
    let mut out = Vec::new();
    for item in arr {
        if let Ok(cfg) = serde_json::from_value::<HarnessHookConfig>(item.clone()) {
            if !cfg.command.trim().is_empty() {
                out.push(cfg);
            }
            continue;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(event) = obj
            .get("event")
            .and_then(JsonValue::as_str)
            .and_then(parse_hook_event_name)
        else {
            continue;
        };
        let Some(command) = obj
            .get("command")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let matcher = obj
            .get("matcher")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let timeout_secs = obj
            .get("timeout_secs")
            .or_else(|| obj.get("timeout"))
            .and_then(JsonValue::as_u64)
            .unwrap_or(30)
            .clamp(1, 300);
        let enabled = obj
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true);
        out.push(HarnessHookConfig {
            event,
            matcher,
            command: command.to_string(),
            timeout_secs,
            enabled,
        });
    }
    out
}

fn parse_claude_hooks_map(map: &serde_json::Map<String, JsonValue>) -> Vec<HarnessHookConfig> {
    let mut out = Vec::new();
    for (event_key, groups_val) in map {
        let Some(event) = parse_hook_event_name(event_key) else {
            continue;
        };
        let Some(groups) = groups_val.as_array() else {
            continue;
        };
        for group in groups {
            let matcher = group
                .get("matcher")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let group_enabled = group
                .get("enabled")
                .and_then(JsonValue::as_bool)
                .unwrap_or(true);
            if let Some(inner_hooks) = group.get("hooks").and_then(JsonValue::as_array) {
                for h in inner_hooks {
                    let hook_type = h
                        .get("type")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("command");
                    if hook_type != "command" {
                        continue;
                    }
                    let Some(cmd) = h
                        .get("command")
                        .and_then(JsonValue::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let timeout_secs = h
                        .get("timeout")
                        .or_else(|| h.get("timeout_secs"))
                        .and_then(JsonValue::as_u64)
                        .unwrap_or(30)
                        .clamp(1, 300);
                    let enabled = group_enabled
                        && h.get("enabled")
                            .and_then(JsonValue::as_bool)
                            .unwrap_or(true);
                    out.push(HarnessHookConfig {
                        event,
                        matcher: matcher.clone(),
                        command: cmd.to_string(),
                        timeout_secs,
                        enabled,
                    });
                }
            } else if let Some(cmd) = group
                .get("command")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let timeout_secs = group
                    .get("timeout")
                    .or_else(|| group.get("timeout_secs"))
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(30)
                    .clamp(1, 300);
                out.push(HarnessHookConfig {
                    event,
                    matcher,
                    command: cmd.to_string(),
                    timeout_secs,
                    enabled: group_enabled,
                });
            }
        }
    }
    out
}

/// Load hooks from a single `hooks.json` path (returns empty if absent/invalid).
pub fn load_hooks_file(path: &Path) -> Vec<HarnessHookConfig> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_hooks_json(&raw)
}

/// Save hooks to a `hooks.json` path atomically.
pub fn save_hooks_file(path: &Path, hooks: &[HarnessHookConfig]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let body =
        serde_json::to_string_pretty(&json!({ "hooks": hooks })).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, format!("{body}\n"))?;
    std::fs::rename(&tmp, path)
}

/// Collect all effective hooks across `config.toml`, `~/.blirp/hooks.json`,
/// and `<cwd>/.blirp/hooks.json`.
pub fn collect_effective_hooks(
    cwd: &Path,
    blirp_home: &Path,
    config: &Config,
) -> Vec<HarnessHookConfig> {
    let mut out = Vec::new();
    out.extend(config.harness.hooks.iter().cloned());
    out.extend(load_hooks_file(&global_hooks_path(blirp_home)));
    out.extend(load_hooks_file(&project_hooks_path(cwd)));
    out
}

/// Build the full overview payload for `GET /api/sessions/{id}/hooks`.
pub fn collect_hooks_overview(
    cwd: &Path,
    blirp_home: &Path,
    config: &Config,
) -> SessionHooksOverview {
    let proj_path = project_hooks_path(cwd);
    let glob_path = global_hooks_path(blirp_home);
    let mut hooks = Vec::new();
    for h in &config.harness.hooks {
        hooks.push(HookOverviewItem {
            source: "config".into(),
            event: h.event,
            matcher: h.matcher.clone(),
            command: h.command.clone(),
            timeout_secs: h.timeout_secs,
            enabled: h.enabled,
        });
    }
    for h in load_hooks_file(&glob_path) {
        hooks.push(HookOverviewItem {
            source: "global".into(),
            event: h.event,
            matcher: h.matcher,
            command: h.command,
            timeout_secs: h.timeout_secs,
            enabled: h.enabled,
        });
    }
    for h in load_hooks_file(&proj_path) {
        hooks.push(HookOverviewItem {
            source: "project".into(),
            event: h.event,
            matcher: h.matcher,
            command: h.command,
            timeout_secs: h.timeout_secs,
            enabled: h.enabled,
        });
    }
    SessionHooksOverview {
        project_config_path: proj_path.to_string_lossy().into_owned(),
        global_config_path: glob_path.to_string_lossy().into_owned(),
        hooks,
    }
}

/// Project blirp hooks into Claude Code's `--settings` JSON format so Claude
/// Code CLI executes `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, etc.
/// natively when running inside blirp.
pub fn build_claude_settings_hooks_json(hooks: &[HarnessHookConfig]) -> Option<JsonValue> {
    let mut by_event: serde_json::Map<String, JsonValue> = serde_json::Map::new();
    for h in hooks {
        if !h.enabled || h.command.trim().is_empty() {
            continue;
        }
        // Only project tool-level hooks into Claude CLI; session/prompt/stop/compact
        // hooks are already run deterministically by blirp's HarnessManager/RuntimeEngine.
        if !matches!(
            h.event,
            HookEvent::PreToolUse | HookEvent::PostToolUse | HookEvent::PostToolUseFailure
        ) {
            continue;
        }
        let Some(cc_name) = claude_event_name(h.event) else {
            continue;
        };
        let mut entry = serde_json::Map::new();
        if let Some(m) = h
            .matcher
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.insert("matcher".into(), json!(m));
        }
        entry.insert(
            "hooks".into(),
            json!([{
                "type": "command",
                "command": h.command,
                "timeout": h.timeout_secs.clamp(1, 300),
            }]),
        );
        let arr = by_event
            .entry(cc_name.to_string())
            .or_insert_with(|| JsonValue::Array(Vec::new()));
        if let Some(list) = arr.as_array_mut() {
            list.push(JsonValue::Object(entry));
        }
    }
    if by_event.is_empty() {
        None
    } else {
        Some(json!({ "hooks": JsonValue::Object(by_event) }))
    }
}

fn matcher_matches(matcher: Option<&str>, tool: Option<&str>) -> bool {
    let Some(raw) = matcher.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if raw == "*" {
        return true;
    }
    let Some(tool_name) = tool else {
        return false;
    };
    let lower_tool = tool_name.to_ascii_lowercase();
    raw.split('|').any(|part| {
        let pat = part.trim();
        !pat.is_empty()
            && (glob_match(pat, tool_name) || glob_match(&pat.to_ascii_lowercase(), &lower_tool))
    })
}

/// Run all matching hooks and return [`HookOutcome`] (simple wrapper over
/// [`run_hooks_detailed`]).
pub async fn run_hooks(
    hooks: &[HarnessHookConfig],
    event: HookEvent,
    tool: Option<&str>,
    cwd: &Path,
    payload: JsonValue,
) -> HookOutcome {
    run_hooks_detailed(hooks, event, tool, cwd, payload)
        .await
        .outcome
}

/// Run all hooks matching `event` (and optional `tool` matcher) in order,
/// returning structured JSON protocol outputs (`decision`, `additionalContext`,
/// `updatedInput`, `explicit_allow`) and per-hook execution records.
pub async fn run_hooks_detailed(
    hooks: &[HarnessHookConfig],
    event: HookEvent,
    tool: Option<&str>,
    cwd: &Path,
    payload: JsonValue,
) -> HookRunReport {
    let matching: Vec<HarnessHookConfig> = hooks
        .iter()
        .filter(|h| {
            h.enabled
                && h.event == event
                && !h.command.trim().is_empty()
                && matcher_matches(h.matcher.as_deref(), tool)
        })
        .cloned()
        .collect();

    if matching.is_empty() {
        return HookRunReport::allow();
    }

    let payload_json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    let ev_name = event_name(event);
    let tool_owned = tool.map(str::to_string);
    let cwd_owned = cwd.to_path_buf();

    let mut report = HookRunReport::allow();
    let mut contexts: Vec<String> = Vec::new();

    for hook in matching {
        let cmd_str = hook.command.clone();
        let timeout = Duration::from_secs(hook.timeout_secs.clamp(1, 300));
        let payload_clone = payload_json.clone();
        let tool_clone = tool_owned.clone();
        let cwd_clone = cwd_owned.clone();

        let single = tokio::task::spawn_blocking(move || {
            run_single_hook_blocking(
                &cmd_str,
                ev_name,
                tool_clone.as_deref(),
                &cwd_clone,
                &payload_clone,
                timeout,
            )
        })
        .await;

        match single {
            Ok(res) => {
                if let Some(ctx) = res.additional_context {
                    contexts.push(ctx);
                }
                if res.explicit_allow {
                    report.explicit_allow = true;
                }
                if let Some(upd) = res.updated_input {
                    report.updated_input = Some(upd);
                }
                report.records.push(res.record);
                if let HookOutcome::Block(reason) = res.outcome {
                    report.outcome = HookOutcome::Block(reason);
                    break;
                }
            }
            Err(e) => {
                tracing::warn!(event = ev_name, error = %e, "hook task join failed");
            }
        }
    }

    if !contexts.is_empty() {
        report.additional_context = Some(contexts.join("\n\n"));
    }
    report
}

struct SingleHookResult {
    outcome: HookOutcome,
    explicit_allow: bool,
    additional_context: Option<String>,
    updated_input: Option<JsonValue>,
    record: HookExecutionRecord,
}

fn spawn_pipe_drain(mut reader: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let room = MAX_HOOK_OUTPUT_BYTES.saturating_sub(buf.len());
                    if room > 0 {
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
        }
        buf
    })
}

fn parse_structured_hook_stdout(
    ev_name: &str,
    stdout_str: &str,
) -> (HookOutcome, bool, Option<String>, Option<JsonValue>) {
    let trimmed = stdout_str.trim();
    if trimmed.is_empty() {
        return (HookOutcome::Allow, false, None, None);
    }
    let Ok(val) = serde_json::from_str::<JsonValue>(trimmed) else {
        return (HookOutcome::Allow, false, None, None);
    };
    let Some(obj) = val.as_object() else {
        return (HookOutcome::Allow, false, None, None);
    };

    let hso = obj.get("hookSpecificOutput").and_then(JsonValue::as_object);
    let mut contexts = Vec::new();
    for src in [
        hso.and_then(|m| m.get("additionalContext")),
        obj.get("additionalContext"),
        obj.get("additional_context"),
        obj.get("systemMessage"),
    ] {
        if let Some(s) = src.and_then(JsonValue::as_str).map(str::trim)
            && !s.is_empty()
        {
            contexts.push(s.to_string());
        }
    }
    let additional_context = (!contexts.is_empty()).then(|| contexts.join("\n"));

    let updated_input = hso
        .and_then(|m| m.get("updatedInput"))
        .or_else(|| obj.get("updatedInput"))
        .or_else(|| obj.get("updated_input"))
        .cloned();

    let perm_decision = hso
        .and_then(|m| m.get("permissionDecision"))
        .or_else(|| obj.get("permissionDecision"))
        .and_then(JsonValue::as_str)
        .map(str::to_ascii_lowercase);
    let top_decision = obj
        .get("decision")
        .and_then(JsonValue::as_str)
        .map(str::to_ascii_lowercase);
    let stop_continue = obj.get("continue").and_then(JsonValue::as_bool) == Some(false);

    let reason = hso
        .and_then(|m| m.get("permissionDecisionReason"))
        .or_else(|| obj.get("reason"))
        .or_else(|| obj.get("stopReason"))
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Blocked by `{ev_name}` hook"));

    if stop_continue
        || matches!(perm_decision.as_deref(), Some("deny" | "block"))
        || matches!(top_decision.as_deref(), Some("deny" | "block"))
    {
        return (
            HookOutcome::Block(reason),
            false,
            additional_context,
            updated_input,
        );
    }

    let explicit_allow = matches!(perm_decision.as_deref(), Some("allow"))
        || matches!(top_decision.as_deref(), Some("allow" | "approve"));

    (
        HookOutcome::Allow,
        explicit_allow,
        additional_context,
        updated_input,
    )
}

fn run_single_hook_blocking(
    command_str: &str,
    ev_name: &str,
    tool: Option<&str>,
    cwd: &PathBuf,
    payload_json: &str,
    timeout: Duration,
) -> SingleHookResult {
    let started = Instant::now();
    let make_record = |blocked: bool, output: Option<String>| HookExecutionRecord {
        event: ev_name.to_string(),
        tool: tool.map(str::to_string),
        command: command_str.to_string(),
        blocked,
        output,
        duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(0),
    };

    #[cfg(windows)]
    let mut cmd = {
        let mut c = blirp_core::process::command("cmd.exe");
        c.args(["/d", "/v:off", "/c", command_str]);
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        use std::os::unix::process::CommandExt;
        let mut c = blirp_core::process::command("sh");
        c.args(["-c", command_str]);
        c.process_group(0);
        c
    };

    cmd.current_dir(cwd)
        .env("BLIRP_HOOK_EVENT", ev_name)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(t) = tool {
        cmd.env("BLIRP_HOOK_TOOL", t);
    }
    if payload_json.len() <= MAX_ENV_PAYLOAD_BYTES {
        cmd.env("BLIRP_HOOK_PAYLOAD", payload_json);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(event = ev_name, command = command_str, error = %e, "failed to spawn hook");
            return SingleHookResult {
                outcome: HookOutcome::Allow,
                explicit_allow: false,
                additional_context: None,
                updated_input: None,
                record: make_record(false, Some(format!("spawn failed: {e}"))),
            };
        }
    };

    #[cfg(windows)]
    let tree = {
        use std::os::windows::io::AsRawHandle;
        ProcessTree::for_process_handle_detached(child.as_raw_handle())
    };
    #[cfg(unix)]
    let tree = ProcessTree::for_process_group(child.id());

    let stdin_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    if let Some(mut stdin) = child.stdin.take() {
        let bytes = payload_json.as_bytes().to_vec();
        let err_slot = stdin_err.clone();
        std::thread::spawn(move || {
            if let Err(e) = stdin.write_all(&bytes) {
                let mut g = err_slot.lock().unwrap_or_else(PoisonError::into_inner);
                *g = Some(e.to_string());
            }
            drop(stdin);
        });
    }

    let stdout_handle = child.stdout.take().map(spawn_pipe_drain);
    let stderr_handle = child.stderr.take().map(spawn_pipe_drain);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() >= deadline => {
                tree.force_kill();
                let _ = child.kill();
                let _ = child.wait();
                tracing::warn!(
                    event = ev_name,
                    command = command_str,
                    timeout_secs = timeout.as_secs(),
                    "hook timed out; killed process tree"
                );
                return SingleHookResult {
                    outcome: HookOutcome::Allow,
                    explicit_allow: false,
                    additional_context: None,
                    updated_input: None,
                    record: make_record(
                        false,
                        Some(format!("timed out after {}s", timeout.as_secs())),
                    ),
                };
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                tracing::warn!(event = ev_name, command = command_str, error = %e, "failed waiting on hook");
                return SingleHookResult {
                    outcome: HookOutcome::Allow,
                    explicit_allow: false,
                    additional_context: None,
                    updated_input: None,
                    record: make_record(false, Some(format!("wait error: {e}"))),
                };
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let out_text = String::from_utf8_lossy(&stdout).trim().to_string();
    let err_text = String::from_utf8_lossy(&stderr).trim().to_string();

    match status.code() {
        Some(0) => {
            let (outcome, explicit_allow, additional_context, updated_input) =
                parse_structured_hook_stdout(ev_name, &out_text);
            let blocked = matches!(outcome, HookOutcome::Block(_));
            let preview = match &outcome {
                HookOutcome::Block(r) => Some(r.chars().take(300).collect()),
                HookOutcome::Allow => {
                    if !out_text.is_empty() {
                        Some(out_text.chars().take(300).collect())
                    } else {
                        None
                    }
                }
            };
            SingleHookResult {
                outcome,
                explicit_allow,
                additional_context,
                updated_input,
                record: make_record(blocked, preview),
            }
        }
        Some(2) => {
            let reason = if !err_text.is_empty() {
                err_text
            } else if !out_text.is_empty() {
                out_text
            } else {
                format!("Blocked by `{ev_name}` hook")
            };
            let preview = Some(reason.chars().take(300).collect());
            SingleHookResult {
                outcome: HookOutcome::Block(reason),
                explicit_allow: false,
                additional_context: None,
                updated_input: None,
                record: make_record(true, preview),
            }
        }
        other => {
            let err_preview: String = err_text.chars().take(300).collect();
            tracing::warn!(
                event = ev_name,
                command = command_str,
                exit_code = ?other,
                stderr = %err_preview,
                "hook exited with non-zero non-blocking status"
            );
            SingleHookResult {
                outcome: HookOutcome::Allow,
                explicit_allow: false,
                additional_context: None,
                updated_input: None,
                record: make_record(
                    false,
                    (!err_preview.is_empty())
                        .then_some(err_preview)
                        .or_else(|| other.map(|c| format!("exit {c}"))),
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn hook_allows_on_exit_zero_and_blocks_on_exit_two() {
        let dir = tempfile::tempdir().unwrap();

        let allow_hooks = vec![HarnessHookConfig {
            event: HookEvent::PreToolUse,
            matcher: Some("run_*".into()),
            command: "exit 0".into(),
            timeout_secs: 10,
            enabled: true,
        }];
        let res = run_hooks(
            &allow_hooks,
            HookEvent::PreToolUse,
            Some("run_shell"),
            dir.path(),
            json!({"tool": "run_shell"}),
        )
        .await;
        assert_eq!(res, HookOutcome::Allow);

        let block_cmd = if cfg!(windows) {
            "echo denied by hook 1>&2 & exit 2"
        } else {
            "echo 'denied by hook' >&2; exit 2"
        };
        let block_hooks = vec![HarnessHookConfig {
            event: HookEvent::PreToolUse,
            matcher: Some("edit_*".into()),
            command: block_cmd.into(),
            timeout_secs: 10,
            enabled: true,
        }];

        let skipped = run_hooks(
            &block_hooks,
            HookEvent::PreToolUse,
            Some("run_shell"),
            dir.path(),
            json!({"tool": "run_shell"}),
        )
        .await;
        assert_eq!(skipped, HookOutcome::Allow);

        let blocked = run_hooks(
            &block_hooks,
            HookEvent::PreToolUse,
            Some("edit_file"),
            dir.path(),
            json!({"tool": "edit_file"}),
        )
        .await;
        match blocked {
            HookOutcome::Block(msg) => assert!(
                msg.contains("denied by hook"),
                "expected stderr in block message, got: {msg:?}"
            ),
            HookOutcome::Allow => panic!("expected HookOutcome::Block"),
        }
    }

    #[tokio::test]
    async fn hook_treats_exit_one_as_non_fatal_allow() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = vec![HarnessHookConfig {
            event: HookEvent::PostToolUse,
            matcher: None,
            command: "exit 1".into(),
            timeout_secs: 10,
            enabled: true,
        }];
        let res = run_hooks(
            &hooks,
            HookEvent::PostToolUse,
            Some("read_file"),
            dir.path(),
            json!({}),
        )
        .await;
        assert_eq!(res, HookOutcome::Allow);
    }

    #[test]
    fn parses_flat_and_claude_nested_hooks_json_and_structured_stdout() {
        let claude_json = r#"{
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash|Edit",
                        "hooks": [
                            { "type": "command", "command": "node guard.js", "timeout": 15 }
                        ]
                    }
                ],
                "Stop": [
                    { "hooks": [{ "type": "command", "command": "cargo check" }] }
                ]
            }
        }"#;
        let parsed = parse_hooks_json(claude_json);
        assert_eq!(parsed.len(), 2);
        assert!(parsed.iter().any(|h| h.event == HookEvent::PreToolUse
            && h.matcher.as_deref() == Some("Bash|Edit")
            && h.command == "node guard.js"
            && h.timeout_secs == 15));
        assert!(
            parsed
                .iter()
                .any(|h| h.event == HookEvent::Stop && h.command == "cargo check")
        );

        let (outcome, allow, ctx, upd) = parse_structured_hook_stdout(
            "pre_tool_use",
            r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"unsafe rm","additionalContext":"use trash"}}"#,
        );
        assert_eq!(outcome, HookOutcome::Block("unsafe rm".into()));
        assert!(!allow);
        assert_eq!(ctx.as_deref(), Some("use trash"));
        assert!(upd.is_none());

        let (outcome2, allow2, _, upd2) = parse_structured_hook_stdout(
            "pre_tool_use",
            r#"{"hookSpecificOutput":{"permissionDecision":"allow","updatedInput":{"command":"echo safe"}}}"#,
        );
        assert_eq!(outcome2, HookOutcome::Allow);
        assert!(allow2);
        assert_eq!(upd2, Some(json!({"command": "echo safe"})));
    }
}
