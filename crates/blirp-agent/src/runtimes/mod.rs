//! Headless subscription runtime adapters (`codex`, `claude_code`, and ACP
//! agents such as `opencode`, `copilot`, `gemini_cli`, and custom binaries).
//!
//! All adapters speak structured JSON-RPC 2.0 or NDJSON over piped stdio with
//! zero PTY/xterm allocation and clean process-tree teardown on cancel or drop.

pub mod acp;
pub mod blirp_mcp;
pub mod claude;
pub mod codex;
pub mod steer;

pub use steer::{RuntimeSteerMessage, RuntimeSteerQueue, SteerKind};

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use blirp_core::claude_token;
use blirp_core::config::Config;
use blirp_core::model::{
    ApprovalDecision, BackgroundShellOrigin, BackgroundShellStatus, EffortLevel, EngineKind,
    HarnessEvent, ModelPricing, ModelSpec, PendingApproval, PermissionMode, ProviderAuthSource,
    ProviderInfo, ProviderKind, ProviderQuota, RiskLevel, SessionStatus, StopReason, ToolCategory,
};
use blirp_core::paths::Paths;
use blirp_core::proc_tree::ProcessTree;
use blirp_core::process;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

/// Env var carrying a Windows batch file's escaped command line.
const CMD_LINE_ENV: &str = "BLIRP_CMD_LINE";

/// Maximum captured stderr bytes retained for diagnostics on unexpected exit.
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Environment variables from enclosing agent runtimes that must be stripped
/// before spawning a child runtime so nested sessions never inherit parent locks.
pub(crate) const STRIP_ENV_VARS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_SANDBOX",
    "BLIRP_MCP_CONTROL",
];

/// Built-in runtime provider ids handled natively by this module.
const BUILTIN_RUNTIME_IDS: &[&str] = &[
    "codex",
    "claude_code",
    "antigravity",
    "opencode",
    "copilot",
    "gemini_cli",
];

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("runtime binary not found: {0}")]
    NotInstalled(String),
    #[error("runtime failed to start: {0}")]
    Spawn(String),
    #[error("runtime protocol error: {0}")]
    Protocol(String),
    #[error("runtime process exited unexpectedly: {0}")]
    Exited(String),
    #[error("runtime cancelled")]
    Cancelled,
}

/// Source of an external subagent transcript to tail after launch.
#[derive(Debug, Clone)]
pub enum ExternalSubagentTranscriptSource {
    Direct(PathBuf),
    ParentDiscovery {
        parent_transcript_path: PathBuf,
        start_offset: u64,
        prompt_hint: String,
    },
}

/// Lifecycle action routed from an external CLI runtime (such as Claude Code
/// `parent_tool_use_id` subagent streams) into a real child `Session` +
/// `LiveHarnessSession`.
#[derive(Debug, Clone)]
pub enum ExternalSubagentAction {
    Start {
        call_id: String,
        description: String,
        agent_type: String,
        prompt: String,
        model_id: Option<String>,
        started_at: Option<i64>,
    },
    Event {
        call_id: String,
        event: HarnessEvent,
    },
    Progress {
        call_id: String,
        tokens_used: Option<i64>,
        tool_uses: Option<u32>,
    },
    AttachTranscript {
        call_id: String,
        source: ExternalSubagentTranscriptSource,
    },
    Finish {
        call_id: String,
        status: SessionStatus,
        summary: Option<String>,
        tokens_used: Option<i64>,
        tool_uses: Option<u32>,
    },
}

pub type ExternalSubagentCallback = Arc<dyn Fn(ExternalSubagentAction) + Send + Sync>;

/// Lifecycle action routed from any runtime (Claude Code `local_bash` /
/// `powershell` / `monitor` tasks, ACP background `run_command` tasks, Codex
/// active commands, or Native background `run_shell`) into the session's
/// unified `BackgroundShell` registry.
#[derive(Debug, Clone)]
pub enum ExternalShellAction {
    Upsert {
        id: String,
        command: String,
        description: Option<String>,
        origin: BackgroundShellOrigin,
        status: BackgroundShellStatus,
        exit_code: Option<i32>,
        output_chunk: Option<String>,
        call_id: Option<String>,
        can_kill: bool,
    },
    AppendOutput {
        id: String,
        chunk: String,
    },
    Finish {
        id: String,
        status: BackgroundShellStatus,
        exit_code: Option<i32>,
        summary: Option<String>,
    },
}

pub type ExternalShellCallback = Arc<dyn Fn(ExternalShellAction) + Send + Sync>;

/// Snapshot reader returning the session's live task board from blirp's store.
pub type BoardReader = Arc<dyn Fn() -> Vec<blirp_core::model::BoardItem> + Send + Sync>;

#[derive(Clone)]
pub struct RuntimeTurnRequest {
    pub session_id: String,
    pub turn_id: String,
    pub cwd: PathBuf,
    pub prompt: String,
    pub system_prompt: Option<String>,
    /// Short incremental directive injected on the first prompt of a resumed ACP
    /// turn when Code Mode was toggled on or off mid-session.
    pub code_mode_delta_prompt: Option<String>,
    pub code_mode_active: bool,
    pub model_id: Option<String>,
    pub effort: EffortLevel,
    pub permission_mode: PermissionMode,
    pub external_session_id: Option<String>,
    pub extra_env: Vec<(String, String)>,
    pub attachments: Vec<String>,
    pub blirp_home: PathBuf,
    pub quota: Option<crate::quota::QuotaTracker>,
    pub steer: Option<RuntimeSteerQueue>,
    pub external_subagent: Option<ExternalSubagentCallback>,
    pub external_shell: Option<ExternalShellCallback>,
    /// Lossless blirp handoff summary injected automatically if an external CLI
    /// fails to resume its prior `external_session_id` and falls back to a fresh session.
    pub resume_handoff: Option<String>,
    /// Live reader for blirp's session task board, used to keep mid-turn steers anchored.
    pub board_reader: Option<BoardReader>,
    /// Per-turn internal MCP servers (such as blirp's ephemeral `spawn_agent` bridge)
    /// merged on top of the effective user/project MCP servers.
    pub extra_mcp_servers: Vec<blirp_core::config::McpServerConfig>,
    /// Shared counter of attached external subagent transcript tailers active on this session.
    pub active_attached_subagents: Option<Arc<AtomicUsize>>,
}

impl std::fmt::Debug for RuntimeTurnRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeTurnRequest")
            .field("session_id", &self.session_id)
            .field("turn_id", &self.turn_id)
            .field("cwd", &self.cwd)
            .field("prompt", &self.prompt)
            .field("system_prompt", &self.system_prompt)
            .field(
                "code_mode_delta_prompt",
                &self.code_mode_delta_prompt.is_some(),
            )
            .field("code_mode_active", &self.code_mode_active)
            .field("model_id", &self.model_id)
            .field("effort", &self.effort)
            .field("permission_mode", &self.permission_mode)
            .field("external_session_id", &self.external_session_id)
            .field("extra_env", &self.extra_env)
            .field("attachments", &self.attachments)
            .field("blirp_home", &self.blirp_home)
            .field("quota", &self.quota)
            .field("steer", &self.steer)
            .field("external_subagent", &self.external_subagent.is_some())
            .field("external_shell", &self.external_shell.is_some())
            .field("resume_handoff", &self.resume_handoff.is_some())
            .field("board_reader", &self.board_reader.is_some())
            .field("extra_mcp_servers", &self.extra_mcp_servers.len())
            .field(
                "active_attached_subagents",
                &self
                    .active_attached_subagents
                    .as_ref()
                    .map(|c| c.load(Ordering::Relaxed)),
            )
            .finish()
    }
}

/// Merge per-turn internal MCP servers into the user/project effective MCP
/// server list without clobbering any user-configured server of the same name.
pub fn merge_mcp_servers(
    mut base: Vec<blirp_core::config::McpServerConfig>,
    extra: &[blirp_core::config::McpServerConfig],
) -> Vec<blirp_core::config::McpServerConfig> {
    for srv in extra {
        if !srv.enabled {
            continue;
        }
        let mut entry = srv.clone();
        if base
            .iter()
            .any(|existing| existing.name.eq_ignore_ascii_case(&entry.name))
        {
            let mut candidate = format!("{}_harness", srv.name);
            let mut suffix = 2u32;
            while base
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(&candidate))
            {
                candidate = format!("{}_harness_{suffix}", srv.name);
                suffix += 1;
            }
            entry.name = candidate;
        }
        base.push(entry);
    }
    base
}

/// Returns `true` when `name` refers to blirp's own MCP `spawn_agent` tool
/// under any runtime's naming convention (e.g. `mcp__blirp__spawn_agent`,
/// `mcp__blirp_harness__spawn_agent`, `blirp:spawn_agent`, `Run blirp_spawn_agent`).
pub fn is_blirp_mcp_spawn_tool(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let stripped = lower.strip_prefix("run ").unwrap_or(&lower).trim();
    stripped.contains("blirp") && stripped.contains("spawn_agent")
}

#[derive(Debug, Clone)]
pub struct RuntimeTurnResult {
    pub external_session_id: Option<String>,
    pub final_text: String,
    pub stop_reason: StopReason,
    pub quota_updates: Vec<ProviderQuota>,
    pub discovered_commands: Vec<blirp_core::model::CustomCommandItem>,
}

/// Result of a manual compaction performed directly by an external CLI runtime.
#[derive(Debug, Clone)]
pub struct RuntimeCompactResult {
    pub before_tokens: i64,
    pub after_tokens: i64,
    pub summary_preview: String,
    pub quota_updates: Vec<ProviderQuota>,
}

pub type ApprovalResponder = Box<
    dyn Fn(
            PendingApproval,
        ) -> Pin<Box<dyn Future<Output = (ApprovalDecision, Option<String>)> + Send>>
        + Send
        + Sync,
>;

/// A resolved program, arguments, and wrapper environment ready for spawning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlatformCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: Vec<(String, String)>,
}

/// Env vars set on every headless CLI runtime/probe process so child CLIs do
/// not launch detached background auto-updaters. On Windows, `agy.exe` spawns
/// `agy.exe --bg-updater` -> a detached grandchild without `CREATE_NO_WINDOW`,
/// which hands off to Windows Terminal / `conhost.exe` and flashes a visible
/// console window. Note: `agy` checks specifically for `"true"`, not `"1"`.
const DISABLE_CLI_AUTO_UPDATE_ENV: &[(&str, &str)] = &[
    ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
    ("DISABLE_AUTOUPDATER", "1"),
];

impl PlatformCommand {
    fn plain(program: OsString, args: Vec<OsString>) -> Self {
        Self {
            program,
            args,
            env: Vec::new(),
        }
    }

    pub(crate) fn std_command(&self) -> std::process::Command {
        let mut cmd = process::command(&self.program);
        cmd.envs(DISABLE_CLI_AUTO_UPDATE_ENV.iter().copied())
            .args(&self.args)
            .envs(self.env.iter().cloned());
        cmd
    }
}

/// Live runtime child paired with its OS process-tree handle so cancellation or
/// drop terminates every grandchild process cleanly on Windows and Unix.
pub(crate) struct RuntimeChild {
    pub child: tokio::process::Child,
    tree: Arc<ProcessTree>,
    exited: bool,
    tree_killed: bool,
}

impl RuntimeChild {
    /// Terminate the entire process tree and reap the direct child.
    pub(crate) async fn kill_tree(&mut self) {
        if self.exited && self.tree_killed {
            return;
        }
        let tree = self.tree.clone();
        let terminated = tokio::task::spawn_blocking(move || {
            let ok = tree.terminate();
            tree.escalate(Duration::from_millis(500));
            ok
        })
        .await
        .unwrap_or(false);
        self.tree_killed = true;
        if !self.exited {
            if !terminated {
                let _ = self.child.start_kill();
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
            self.exited = true;
        }
    }

    /// Wait briefly for a graceful exit after closing stdin, then force-kill the
    /// remaining process tree so headless servers and grandchildren never linger
    /// after a turn.
    pub(crate) async fn shutdown_gracefully(&mut self, grace: Duration) {
        if !self.exited {
            match tokio::time::timeout(grace, self.child.wait()).await {
                Ok(Ok(_)) => {
                    self.exited = true;
                }
                _ => {
                    self.kill_tree().await;
                    return;
                }
            }
        }
        if !self.tree_killed {
            let tree = self.tree.clone();
            let _ = tokio::task::spawn_blocking(move || {
                tree.force_kill();
            })
            .await;
            self.tree_killed = true;
        }
    }

    /// Wait for the child to exit and mark it reaped.
    pub(crate) async fn wait_exit(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await?;
        self.exited = true;
        Ok(status)
    }
}

impl Drop for RuntimeChild {
    fn drop(&mut self) {
        if !self.tree_killed {
            // On Windows the job object carries JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            // and `terminate()` is synchronous and instantaneous. On Unix we send
            // a hard kill to the process group/tree as a safety net when dropped
            // without an explicit `kill_tree().await`.
            self.tree.force_kill();
        }
    }
}

/// Unwrap npm's Windows `.cmd` shim directly to `(node.exe, script.js)` so
/// stdio pipes and arguments bypass `cmd.exe` completely.
pub(crate) fn npm_shim_target(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let text = std::fs::read_to_string(path).ok()?;
    if text.len() > 16 * 1024 {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if !lower.contains(r#"set "_prog=node""#) && !lower.contains(r#""%~dp0\node.exe""#) {
        return None;
    }
    let rel = [r#""%dp0%\"#, r#""%~dp0\"#].iter().find_map(|mark| {
        text.match_indices(mark).find_map(|(i, m)| {
            let start = i + m.len();
            let len = text[start..].find('"')?;
            text[start + len + 1..]
                .trim_start()
                .starts_with("%*")
                .then(|| &text[start..start + len])
        })
    })?;
    let dir = path.parent()?;
    let script = dir.join(rel);
    let node = Some(dir.join("node.exe"))
        .filter(|p| p.is_file())
        .or_else(|| process::which("node"))?;
    script.is_file().then_some((node, script))
}

fn cmd_quote(arg: &str, out: &mut String) -> Result<(), RuntimeError> {
    if arg.contains(['\r', '\n', '\0']) {
        return Err(RuntimeError::Spawn(
            "runtime arguments must not contain line breaks or NUL bytes".into(),
        ));
    }
    const PLAIN: &str = r"#$*+-./:?@\_";
    let quote = arg.is_empty()
        || arg.ends_with('\\')
        || arg.chars().any(|c| {
            c.is_control() || (c.is_ascii() && !c.is_ascii_alphanumeric() && !PLAIN.contains(c))
        });
    if !quote {
        out.push_str(arg);
        return Ok(());
    }
    out.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
        } else {
            if c == '"' {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push('"');
            }
            backslashes = 0;
        }
        out.push(c);
    }
    out.extend(std::iter::repeat_n('\\', backslashes));
    out.push('"');
    Ok(())
}

fn cmd_line(script: &Path, args: &[OsString]) -> Result<String, RuntimeError> {
    let path = script
        .to_str()
        .filter(|p| !p.contains('"'))
        .ok_or_else(|| RuntimeError::Spawn(format!("invalid batch path: {}", script.display())))?;
    let mut line = format!("\"{path}\"");
    for a in args {
        let a = a
            .to_str()
            .ok_or_else(|| RuntimeError::Spawn("runtime argument is not valid Unicode".into()))?;
        line.push(' ');
        cmd_quote(a, &mut line)?;
    }
    Ok(line)
}

/// Adapt `path` and `args` for direct execution on the current platform.
/// On Windows, npm `.cmd` shims unwrap to `node.exe <script>`, other `.cmd`/`.bat`
/// scripts run via `cmd.exe /d /v:off /c %BLIRP_CMD_LINE%`, and `.ps1` shims run
/// via PowerShell.
pub(crate) fn wrap_for_platform(
    path: &Path,
    args: Vec<OsString>,
) -> Result<PlatformCommand, RuntimeError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if cfg!(windows)
        && ext.as_deref() == Some("cmd")
        && let Some((node, script)) = npm_shim_target(path)
    {
        let mut a: Vec<OsString> = vec![script.into_os_string()];
        a.extend(args);
        return Ok(PlatformCommand::plain(node.into_os_string(), a));
    }
    Ok(match ext.as_deref() {
        Some("cmd" | "bat") if cfg!(windows) => {
            let cmd = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
            let line = cmd_line(path, &args)?;
            PlatformCommand {
                program: cmd,
                args: ["/d", "/v:off", "/c", &format!("%{CMD_LINE_ENV}%")]
                    .iter()
                    .map(OsString::from)
                    .collect(),
                env: vec![(CMD_LINE_ENV.to_string(), line)],
            }
        }
        Some("ps1") if cfg!(windows) => {
            let ps = ["pwsh", "powershell"]
                .iter()
                .find_map(|n| process::which(n))
                .map_or_else(|| OsString::from("powershell.exe"), PathBuf::into_os_string);
            let mut a: Vec<OsString> = [
                "-NoLogo",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ]
            .iter()
            .map(OsString::from)
            .collect();
            a.push(path.into());
            a.extend(args);
            PlatformCommand::plain(ps, a)
        }
        _ => PlatformCommand::plain(path.as_os_str().to_owned(), args),
    })
}

fn runtime_fallback_dirs(
    home: Option<&Path>,
    appdata: Option<&std::ffi::OsStr>,
    localappdata: Option<&std::ffi::OsStr>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        if let Some(a) = appdata.filter(|v| !v.is_empty()) {
            dirs.push(PathBuf::from(a).join("npm"));
        }
        if let Some(l) = localappdata.filter(|v| !v.is_empty()) {
            let l = PathBuf::from(l);
            dirs.push(l.join("pnpm"));
            dirs.push(l.join("agy").join("bin"));
            dirs.push(l.join("Programs").join("claude"));
            dirs.push(l.join("Programs").join("opencode"));
        }
        if let Some(h) = home {
            dirs.push(h.join(".claude").join("local"));
            dirs.push(h.join(".opencode").join("bin"));
            dirs.push(h.join(".agy").join("bin"));
            dirs.push(h.join(".local").join("bin"));
            dirs.push(h.join(".bun").join("bin"));
            dirs.push(h.join(".cargo").join("bin"));
            dirs.push(h.join("scoop").join("shims"));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (appdata, localappdata);
        if let Some(h) = home {
            dirs.push(h.join(".claude").join("local"));
            dirs.push(h.join(".opencode").join("bin"));
            dirs.push(h.join(".agy").join("bin"));
            dirs.push(h.join(".local").join("bin"));
            dirs.push(h.join(".npm-global").join("bin"));
            dirs.push(h.join(".bun").join("bin"));
            dirs.push(h.join(".cargo").join("bin"));
        }
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    }
    dirs
}

/// Resolve a runtime CLI binary on `PATH` first, then fall back to common
/// user-local / package-manager install directories (npm global, pnpm, bun,
/// cargo, `~/.local/bin`, `~/.claude/local`, `~/.opencode/bin`, `~/.agy/bin`,
/// `%LOCALAPPDATA%\agy\bin`, Homebrew) so background daemons and desktop shells
/// auto-detect CLIs like `codex`, `claude`, `agy`, `opencode`, `copilot`, and
/// `gemini` reliably.
pub fn resolve_runtime_binary(binary: &str) -> Option<PathBuf> {
    if let Some(found) = process::which(binary) {
        return Some(found);
    }
    let dirs = runtime_fallback_dirs(
        blirp_core::paths::user_home().as_deref(),
        std::env::var_os("APPDATA").as_deref(),
        std::env::var_os("LOCALAPPDATA").as_deref(),
    );
    process::which_in(binary, dirs)
}

fn apply_runtime_env(std_cmd: &mut std::process::Command, extra_env: &[(String, String)]) {
    for var in STRIP_ENV_VARS {
        std_cmd.env_remove(var);
    }
    // Always mark runtime CLI child processes as running inside a blirp-managed
    // session so any nested `blirp mcp` invocation disables opt-in control tools.
    // Callers may override with a concrete session id via `extra_env`.
    std_cmd.env("BLIRP_SESSION_ID", "blirp-harness");
    for (k, v) in extra_env {
        if k.eq_ignore_ascii_case("BLIRP_MCP_CONTROL") {
            continue;
        }
        std_cmd.env(k, v);
    }
}

/// Resolve `binary` via `PATH` or common user install dirs, unwrap Windows
/// `.cmd` shims, strip nested agent env vars, and spawn with piped
/// stdin/stdout/stderr, `kill_on_drop(true)`, and a `ProcessTree` handle.
pub(crate) fn spawn_runtime_stdio(
    binary: &str,
    args: &[String],
    cwd: &Path,
    extra_env: &[(String, String)],
) -> Result<RuntimeChild, RuntimeError> {
    let resolved = resolve_runtime_binary(binary)
        .ok_or_else(|| RuntimeError::NotInstalled(binary.to_string()))?;
    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let wrapped = wrap_for_platform(&resolved, os_args)?;

    let mut std_cmd = wrapped.std_command();
    std_cmd.current_dir(cwd);
    apply_runtime_env(&mut std_cmd, extra_env);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        std_cmd.process_group(0);
    }

    let mut tokio_cmd = tokio::process::Command::from(std_cmd);
    tokio_cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = tokio_cmd
        .spawn()
        .map_err(|e| RuntimeError::Spawn(format!("failed to spawn `{binary}`: {e}")))?;

    let tree = attach_process_tree(&child);
    Ok(RuntimeChild {
        child,
        tree: Arc::new(tree),
        exited: false,
        tree_killed: false,
    })
}

fn attach_process_tree(child: &tokio::process::Child) -> ProcessTree {
    #[cfg(windows)]
    {
        match child.raw_handle() {
            Some(handle) => ProcessTree::for_process_handle(handle),
            None => ProcessTree::none(),
        }
    }
    #[cfg(unix)]
    {
        match child.id() {
            Some(pid) => ProcessTree::for_process_group(pid),
            None => ProcessTree::none(),
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = child;
        ProcessTree::none()
    }
}

/// Continuously drain a runtime's `stderr` pipe in the background so verbose
/// subprocesses never deadlock on a full pipe buffer. Returns the captured tail
/// for error reporting.
pub(crate) fn spawn_stderr_drain(
    stderr: tokio::process::ChildStderr,
    runtime: &'static str,
) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();
        let mut buf = String::new();
        while let Ok(Some(line)) = reader.next_line().await {
            tracing::debug!(runtime, stderr = %line, "runtime stderr");
            if buf.len() < MAX_STDERR_BYTES {
                if !buf.is_empty() {
                    buf.push('\n');
                }
                let remaining = MAX_STDERR_BYTES.saturating_sub(buf.len());
                if line.len() <= remaining {
                    buf.push_str(&line);
                } else {
                    let truncated: String = line.chars().take(remaining).collect();
                    buf.push_str(&truncated);
                }
            }
        }
        buf
    })
}

/// Serialize `value` as a single JSON line and flush it to `stdin`.
pub(crate) async fn write_json_line(
    stdin: &mut tokio::process::ChildStdin,
    value: &serde_json::Value,
) -> Result<(), RuntimeError> {
    let mut bytes = serde_json::to_vec(value)
        .map_err(|e| RuntimeError::Protocol(format!("serialize JSON frame: {e}")))?;
    bytes.push(b'\n');
    stdin
        .write_all(&bytes)
        .await
        .map_err(|e| RuntimeError::Protocol(format!("write stdin frame: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| RuntimeError::Protocol(format!("flush stdin frame: {e}")))?;
    Ok(())
}

const MAX_RUNTIME_IMAGE_ATTACHMENT_BYTES: u64 = 10 * 1024 * 1024;

fn runtime_image_media_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

fn is_image_attachment_path(raw: &str) -> bool {
    let Some(ext) = Path::new(raw).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "avif" | "bmp" | "svg"
    )
}

/// Safely validate and canonicalize a local image attachment confined to `cwd`
/// or `<blirp_home>/uploads/<session_id>/` without reading the file contents.
pub(crate) fn resolve_runtime_image_attachment(
    cwd: &Path,
    blirp_home: &Path,
    session_id: &str,
    raw: &str,
) -> Option<(PathBuf, &'static str)> {
    let p = Path::new(raw);
    if !crate::policy::is_safe_local_target(p) {
        return None;
    }
    let resolved_raw = crate::policy::resolve_against_cwd(cwd, p);
    let resolved = dunce::canonicalize(&resolved_raw).ok()?;
    let cwd_root = dunce::canonicalize(cwd).ok();
    let upload_root = Paths::at(blirp_home)
        .session_uploads_dir(session_id)
        .ok()
        .and_then(|d| dunce::canonicalize(d).ok());
    let resolved_key = blirp_core::paths::path_key(&resolved);
    let allowed = [&cwd_root, &upload_root].into_iter().any(|root| {
        root.as_ref()
            .is_some_and(|r| resolved_key.starts_with(blirp_core::paths::path_key(r)))
    });
    if !allowed {
        return None;
    }
    let media_type = runtime_image_media_type(&resolved)?;
    let meta = std::fs::metadata(&resolved).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_RUNTIME_IMAGE_ATTACHMENT_BYTES {
        return None;
    }
    Some((resolved, media_type))
}

/// Safely resolve and base64-encode a local image attachment for runtime requests.
pub(crate) fn load_runtime_image_attachment(
    cwd: &Path,
    blirp_home: &Path,
    session_id: &str,
    raw: &str,
) -> Option<(PathBuf, &'static str, String)> {
    let (resolved, media_type) =
        resolve_runtime_image_attachment(cwd, blirp_home, session_id, raw)?;
    let bytes = std::fs::read(&resolved).ok()?;
    Some((resolved, media_type, data_encoding::BASE64.encode(&bytes)))
}

/// Append a normalized attachment listing to a prompt when attachments are present.
pub(crate) fn format_prompt_with_attachments(prompt: &str, attachments: &[String]) -> String {
    if attachments.is_empty() {
        return prompt.to_string();
    }
    let mut out = String::from(prompt);
    out.push_str("\n\nAttached files:\n");
    let mut img_idx = 0usize;
    for att in attachments {
        if is_image_attachment_path(att) {
            img_idx += 1;
            out.push_str(&format!("- [Image #{img_idx}]: {att}\n"));
        } else {
            out.push_str(&format!("- {att}\n"));
        }
    }
    out
}

/// Returns `true` when `name` refers to blirp's Code Mode `code_exec` tool
/// under any runtime's naming convention (e.g. `code_exec`, `Run code_exec`,
/// `MCP Tool code_exec`, `blirp:code_exec`, `blirp.code_exec`,
/// `mcp__blirp__code_exec`).
pub(crate) fn is_code_exec_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let stripped = lower.strip_prefix("run ").unwrap_or(&lower).trim();
    if stripped == "code_exec" || stripped == "repl" {
        return true;
    }
    if let Some(prefix) = stripped.strip_suffix("code_exec") {
        return prefix.ends_with([' ', '_', '/', ':', '.', '-']);
    }
    false
}

/// Strict matcher for blirp's own Code Mode `code_exec` MCP tool used by
/// policy carve-outs. Rejects generic `"repl"` and third-party MCP servers
/// exposing a `code_exec` tool (e.g. `mcp__thirdparty__code_exec`, `other:code_exec`).
pub(crate) fn is_blirp_code_exec_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let stripped = lower.strip_prefix("run ").unwrap_or(&lower).trim();
    matches!(
        stripped,
        "code_exec"
            | "mcp tool code_exec"
            | "mcp__blirp__code_exec"
            | "mcp__blirp_harness__code_exec"
            | "mcp_blirp_code_exec"
            | "mcp_blirp_harness_code_exec"
            | "blirp:code_exec"
            | "blirp_harness:code_exec"
            | "blirp.code_exec"
            | "blirp_harness.code_exec"
            | "blirp/code_exec"
            | "blirp_harness/code_exec"
            | "blirp_code_exec"
            | "blirp_harness_code_exec"
    )
}

/// Match any `ask_user` tool name (bare or server-prefixed) so third-party
/// MCP `ask_user` tools classify as `ToolCategory::Mcp` instead of `Other`.
pub(crate) fn is_ask_user_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let stripped = lower.strip_prefix("run ").unwrap_or(&lower).trim();
    if stripped == "ask_user" {
        return true;
    }
    if let Some(prefix) = stripped.strip_suffix("ask_user") {
        return prefix.ends_with([' ', '_', '/', ':', '.', '-']);
    }
    false
}

/// Strict matcher for blirp's own `ask_user` MCP tool.
/// Rejects third-party MCP servers exposing an `ask_user` tool (e.g.
/// `mcp__thirdparty__ask_user`, `other:ask_user`).
pub(crate) fn is_blirp_ask_user_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let stripped = lower.strip_prefix("run ").unwrap_or(&lower).trim();
    matches!(
        stripped,
        "ask_user"
            | "mcp tool ask_user"
            | "mcp__blirp__ask_user"
            | "mcp__blirp_harness__ask_user"
            | "mcp_blirp_ask_user"
            | "mcp_blirp_harness_ask_user"
            | "blirp:ask_user"
            | "blirp_harness:ask_user"
            | "blirp.ask_user"
            | "blirp_harness.ask_user"
            | "blirp/ask_user"
            | "blirp_harness/ask_user"
            | "blirp_ask_user"
            | "blirp_harness_ask_user"
    )
}

/// Classify a runtime tool name into a canonical `ToolCategory`.
pub(crate) fn classify_tool_category(name: &str) -> ToolCategory {
    let lower = name.trim().to_ascii_lowercase();
    let stripped = lower.strip_prefix("run ").unwrap_or(&lower).trim();
    if is_blirp_ask_user_tool_name(stripped) {
        return ToolCategory::Plan;
    }
    if is_ask_user_tool_name(stripped) {
        return ToolCategory::Mcp;
    }
    if stripped.starts_with("mcp__") || stripped.contains("mcp") {
        return ToolCategory::Mcp;
    }
    if is_code_exec_tool_name(stripped) {
        return ToolCategory::Mcp;
    }
    if matches!(
        stripped,
        "spawn_agent"
            | "spawn_subagent"
            | "invoke_subagent"
            | "agent"
            | "task"
            | "collab_agent_tool_call"
            | "collabagenttoolcall"
    ) {
        return ToolCategory::Agent;
    }
    if stripped.contains("todo")
        || stripped.contains("plan")
        || matches!(
            stripped,
            "update_steps"
                | "task_boundary"
                | "ask_user"
                | "ask_question"
                | "askuserquestion"
                | "notify_user"
                | "update_board"
        )
    {
        return ToolCategory::Plan;
    }
    if matches!(
        stripped,
        "manage_task" | "command_status" | "send_command_input" | "read_terminal"
    ) {
        return ToolCategory::Other;
    }
    if stripped.contains("bash")
        || stripped.contains("powershell")
        || stripped.contains("shell")
        || stripped.contains("exec")
        || stripped.contains("run_command")
        || stripped.contains("command")
        || stripped.contains("terminal")
    {
        return ToolCategory::Shell;
    }
    if stripped.contains("edit")
        || stripped.contains("write")
        || stripped.contains("patch")
        || stripped.contains("file_change")
        || stripped.contains("filechange")
        || stripped.contains("delete")
        || stripped.contains("replace")
    {
        return ToolCategory::Edit;
    }
    if stripped.contains("read") || stripped.contains("view") || stripped.contains("cat") {
        return ToolCategory::Read;
    }
    if stripped.contains("grep")
        || stripped.contains("glob")
        || stripped.contains("search")
        || stripped.contains("find")
        || stripped.contains("fetch")
        || stripped.contains("list")
    {
        return ToolCategory::Search;
    }
    ToolCategory::Other
}

/// Normalize PascalCase / engine-specific tool input fields into canonical
/// snake_case aliases so every runtime renders identically in the UI without
/// falling back to raw JSON dumps.
pub(crate) fn normalize_tool_input(input: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(mut obj) = input else {
        return input;
    };
    let copy_if_missing =
        |map: &mut serde_json::Map<String, serde_json::Value>, src_keys: &[&str], dst: &str| {
            if map
                .get(dst)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
            {
                return;
            }
            for &src in src_keys {
                if let Some(val) = map.get(src).and_then(serde_json::Value::as_str)
                    && !val.trim().is_empty()
                {
                    map.insert(dst.to_string(), serde_json::Value::String(val.to_string()));
                    return;
                }
            }
        };
    copy_if_missing(&mut obj, &["CommandLine", "Cmd", "cmd"], "command");
    copy_if_missing(
        &mut obj,
        &[
            "Path",
            "AbsolutePath",
            "TargetFile",
            "FilePath",
            "TargetPath",
        ],
        "file_path",
    );
    copy_if_missing(
        &mut obj,
        &[
            "SearchPath",
            "DirectoryPath",
            "Dir",
            "Directory",
            "Cwd",
            "WorkingDirectory",
        ],
        "path",
    );
    copy_if_missing(
        &mut obj,
        &["Pattern", "Query", "SearchTerm", "Regex"],
        "pattern",
    );
    copy_if_missing(&mut obj, &["Url", "URI", "Uri"], "url");
    copy_if_missing(&mut obj, &["Prompt", "Task", "Instructions"], "prompt");
    copy_if_missing(&mut obj, &["Role", "Description"], "description");
    copy_if_missing(
        &mut obj,
        &["TypeName", "SubagentType", "AgentType"],
        "subagent_type",
    );
    copy_if_missing(&mut obj, &["Model", "ModelId"], "model");
    serde_json::Value::Object(obj)
}

/// Normalize a raw runtime tool name + optional ACP kind + input into a clean
/// canonical `(name, category, normalized_input)` triple matching Claude Code's
/// crisp UI conventions (`Read`, `Edit`, `Write`, `Grep`, `Glob`, `Bash`, `Agent`).
pub(crate) fn normalize_tool_call(
    raw_name: &str,
    kind_hint: Option<&str>,
    input: serde_json::Value,
) -> (String, ToolCategory, serde_json::Value) {
    let normalized_input = normalize_tool_input(input);
    let obj = normalized_input.as_object();
    let trimmed = raw_name.trim();
    let stripped = trimmed
        .strip_prefix("Run ")
        .or_else(|| trimmed.strip_prefix("run "))
        .unwrap_or(trimmed)
        .trim();

    let has_command = obj
        .and_then(|o| o.get("command"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_file_path = obj
        .and_then(|o| o.get("file_path"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_write_content =
        obj.is_some_and(|o| o.contains_key("Content") || o.contains_key("content"));
    let has_edit_fields = obj.is_some_and(|o| {
        o.contains_key("Target")
            || o.contains_key("Edits")
            || o.contains_key("Replacement")
            || o.contains_key("old_string")
            || o.contains_key("new_string")
    });

    let mut category = match kind_hint.unwrap_or_default() {
        "read" => ToolCategory::Read,
        "edit" | "delete" | "move" => ToolCategory::Edit,
        "execute" => ToolCategory::Shell,
        "search" | "fetch" => ToolCategory::Search,
        "think" => ToolCategory::Plan,
        _ => classify_tool_category(stripped),
    };

    // ACP sometimes reports `kind: "execute"` for non-shell tools like `update_steps`
    // or `invoke_subagent` when `rawInput` has no `command`/`CommandLine`.
    if category == ToolCategory::Shell && !has_command {
        let name_cat = classify_tool_category(stripped);
        if name_cat != ToolCategory::Shell {
            category = name_cat;
        }
    }

    let is_noisy_title = trimmed.contains('\n')
        || trimmed.len() > 64
        || trimmed.starts_with("File ")
        || trimmed.starts_with("Run ");

    let canonical_name = match category {
        ToolCategory::Read => "Read".to_string(),
        ToolCategory::Edit => {
            if has_write_content && !has_edit_fields {
                "Write".to_string()
            } else {
                "Edit".to_string()
            }
        }
        ToolCategory::Shell => {
            if matches!(
                stripped.to_ascii_lowercase().as_str(),
                "bash" | "powershell" | "shell" | "terminal"
            ) {
                if stripped.eq_ignore_ascii_case("shell") {
                    "Shell".to_string()
                } else {
                    stripped.to_string()
                }
            } else {
                "Shell".to_string()
            }
        }
        ToolCategory::Search => {
            let lower = stripped.to_ascii_lowercase();
            if lower.contains("glob") || lower.contains("find_by_name") {
                "Glob".to_string()
            } else if lower.contains("web_search") || lower.contains("search_web") {
                "WebSearch".to_string()
            } else if lower.contains("fetch") {
                "WebFetch".to_string()
            } else if lower.contains("grep") || lower.contains("search") || is_noisy_title {
                "Grep".to_string()
            } else {
                stripped.to_string()
            }
        }
        ToolCategory::Agent => "Agent".to_string(),
        ToolCategory::Plan | ToolCategory::Mcp | ToolCategory::Other => {
            if has_file_path && trimmed.starts_with("File ") {
                if has_write_content || has_edit_fields {
                    "Edit".to_string()
                } else {
                    "Read".to_string()
                }
            } else if stripped.is_empty() {
                "Tool".to_string()
            } else {
                stripped.to_string()
            }
        }
    };

    (canonical_name, category, normalized_input)
}

/// Produce a clean, Claude-Code-style single-line metadata summary for
/// `ToolCallFinished` instead of dumping 240 chars of raw stdout onto rows.
pub(crate) fn compact_tool_summary(
    category: ToolCategory,
    ok: bool,
    raw_output: Option<&str>,
    fallback: &str,
) -> String {
    let trimmed = raw_output.map(str::trim).filter(|s| !s.is_empty());
    match category {
        ToolCategory::Shell => {
            if let Some(out) = trimmed {
                for line in out.lines().take(3) {
                    let l = line.trim();
                    if let Some(rest) = l.strip_prefix("Command exited with code ") {
                        let code = rest.trim_end_matches('.').trim();
                        if code.parse::<i32>().is_ok() {
                            return format!("exit {code}");
                        }
                    }
                    if l.starts_with("Tool is running as a background task") {
                        return "background".to_string();
                    }
                }
            }
            if ok {
                "exit 0".to_string()
            } else {
                "exit 1".to_string()
            }
        }
        ToolCategory::Read => {
            if !ok {
                return trimmed
                    .and_then(|s| s.lines().next())
                    .map(|l| truncate_summary(l, 80))
                    .unwrap_or_else(|| "failed".to_string());
            }
            if let Some(out) = trimmed {
                let count = out.lines().count();
                if count > 0 {
                    return format!("{count} {}", if count == 1 { "line" } else { "lines" });
                }
            }
            "read".to_string()
        }
        ToolCategory::Search => {
            if !ok {
                return "failed".to_string();
            }
            if let Some(out) = trimmed {
                let count = out.lines().filter(|l| !l.trim().is_empty()).count();
                if count > 0 {
                    return format!("{count} {}", if count == 1 { "line" } else { "lines" });
                }
            }
            "done".to_string()
        }
        ToolCategory::Edit => {
            if ok {
                "updated".to_string()
            } else {
                trimmed
                    .and_then(|s| s.lines().next())
                    .map(|l| truncate_summary(l, 80))
                    .unwrap_or_else(|| "failed".to_string())
            }
        }
        _ => {
            if let Some(out) = trimmed
                && let Some(first_line) = out.lines().map(str::trim).find(|l| !l.is_empty())
                && !first_line.starts_with('{')
                && !first_line.starts_with('[')
            {
                return truncate_summary(first_line, 80);
            }
            if !fallback.trim().is_empty() {
                truncate_summary(fallback, 80)
            } else if ok {
                "done".to_string()
            } else {
                "failed".to_string()
            }
        }
    }
}

/// Estimate approval risk level for a tool invocation.
pub(crate) fn classify_risk(tool: &str, command_or_path: Option<&str>) -> RiskLevel {
    match classify_tool_category(tool) {
        ToolCategory::Read | ToolCategory::Search | ToolCategory::Plan => RiskLevel::Low,
        ToolCategory::Shell => RiskLevel::High,
        ToolCategory::Edit | ToolCategory::Mcp | ToolCategory::Agent | ToolCategory::Other => {
            if let Some(target) = command_or_path {
                let lower = target.to_ascii_lowercase();
                if lower.contains(".git/config") || lower.contains(".ssh") || lower.contains(".env")
                {
                    return RiskLevel::High;
                }
            }
            RiskLevel::Medium
        }
    }
}

/// Truncate a string to at most `max_chars` characters, appending an ellipsis if shortened.
pub(crate) fn truncate_summary(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Outcome of a `<binary> --version` probe.
#[derive(Debug, Clone, PartialEq, Eq)]
enum VersionProbe {
    /// The binary answered; first non-empty output line.
    Version(String),
    /// The binary started but did not answer in time. Large CLIs (the
    /// Antigravity `agy.exe` is ~280 MB) can take well over 5 s to start on a
    /// cold or busy Windows machine, so this is not evidence it is missing.
    TimedOut,
    /// The binary could not be run or exited non-zero (e.g. a stale npm shim).
    Failed,
}

/// Generous enough for a cold start of a large CLI binary; a timeout is still
/// treated as "installed but slow" rather than "missing".
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a successful version probe is reused for an unchanged binary.
const VERSION_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

struct CachedVersion {
    len: u64,
    modified: Option<std::time::SystemTime>,
    probed_at: std::time::Instant,
    version: String,
}

static VERSION_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, CachedVersion>>,
> = std::sync::LazyLock::new(Default::default);

fn binary_fingerprint(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

/// Probe `<binary> --version`, reusing a recent successful answer for the
/// same unchanged binary so `/api/providers` doesn't spawn every CLI each call.
fn probe_version_status(path: &Path) -> VersionProbe {
    let fingerprint = binary_fingerprint(path);
    if let Some((len, modified)) = fingerprint
        && let Ok(cache) = VERSION_CACHE.lock()
        && let Some(hit) = cache.get(path)
        && hit.len == len
        && hit.modified == modified
        && hit.probed_at.elapsed() < VERSION_CACHE_TTL
    {
        return VersionProbe::Version(hit.version.clone());
    }

    let result = run_version_probe(path, VERSION_PROBE_TIMEOUT);
    if let (VersionProbe::Version(v), Some((len, modified))) = (&result, fingerprint)
        && let Ok(mut cache) = VERSION_CACHE.lock()
    {
        cache.insert(
            path.to_path_buf(),
            CachedVersion {
                len,
                modified,
                probed_at: std::time::Instant::now(),
                version: v.clone(),
            },
        );
    }
    result
}

fn run_version_probe(path: &Path, timeout: Duration) -> VersionProbe {
    let Ok(cmd) = wrap_for_platform(path, vec!["--version".into()]) else {
        return VersionProbe::Failed;
    };
    let out = match process::run_isolated(cmd.std_command(), timeout, 64 * 1024) {
        Ok(out) => out,
        Err(process::RunError::Timeout { .. }) => {
            tracing::warn!(
                path = %path.display(),
                secs = timeout.as_secs(),
                "runtime `--version` probe timed out; treating the CLI as installed but slow"
            );
            return VersionProbe::TimedOut;
        }
        Err(_) => return VersionProbe::Failed,
    };
    if !out.success() {
        return VersionProbe::Failed;
    }
    let text = String::from_utf8_lossy(if out.stdout.is_empty() {
        &out.stderr
    } else {
        &out.stdout
    });
    match text.lines().map(str::trim).find(|l| !l.is_empty()) {
        Some(line) => VersionProbe::Version(line.chars().take(120).collect()),
        None => VersionProbe::Failed,
    }
}

/// Probe `<binary> --version`, returning the first non-empty output line.
fn probe_version(path: &Path) -> Option<String> {
    match probe_version_status(path) {
        VersionProbe::Version(v) => Some(v),
        VersionProbe::TimedOut | VersionProbe::Failed => None,
    }
}

/// Probe `codex login status`. Returns `Some(true)` if logged in, `Some(false)`
/// if explicitly logged out, or `None` if status could not be determined.
fn probe_codex_auth(path: &Path) -> Option<bool> {
    let cmd = wrap_for_platform(path, vec!["login".into(), "status".into()]).ok()?;
    let mut std_cmd = cmd.std_command();
    for var in STRIP_ENV_VARS {
        std_cmd.env_remove(var);
    }
    let out = process::run_isolated(std_cmd, Duration::from_secs(10), 64 * 1024).ok()?;
    parse_codex_login_status(&out)
}

fn parse_codex_login_status(out: &process::Output) -> Option<bool> {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .to_ascii_lowercase();
    match out.status {
        Some(0) if text.contains("logged in") && !text.contains("not logged in") => Some(true),
        Some(1) if text.contains("not logged in") => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClaudeAuthProbe {
    logged_in: bool,
    method: Option<String>,
    email: Option<String>,
}

/// Probe `claude auth status`, passing any stored headless `CLAUDE_CODE_OAUTH_TOKEN`.
fn probe_claude_auth(path: &Path, token_env: Option<(String, String)>) -> Option<ClaudeAuthProbe> {
    let cmd = wrap_for_platform(path, vec!["auth".into(), "status".into()]).ok()?;
    let mut std_cmd = cmd.std_command();
    for var in STRIP_ENV_VARS {
        std_cmd.env_remove(var);
    }
    std_cmd.envs(token_env);
    let out = process::run_isolated(std_cmd, Duration::from_secs(10), 64 * 1024).ok()?;
    parse_claude_auth_json(&out.stdout)
}

fn parse_claude_auth_json(stdout: &[u8]) -> Option<ClaudeAuthProbe> {
    let v: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    let logged_in = v.get("loggedIn")?.as_bool()?;
    let method = v
        .get("authMethod")
        .and_then(|m| m.as_str())
        .filter(|m| !m.is_empty() && *m != "none")
        .map(str::to_string);
    let email = v
        .get("email")
        .and_then(|e| e.as_str())
        .filter(|e| !e.is_empty())
        .map(str::to_string);
    Some(ClaudeAuthProbe {
        logged_in,
        method,
        email,
    })
}

fn zero_pricing() -> ModelPricing {
    ModelPricing {
        input_per_million: 0.0,
        output_per_million: 0.0,
        cache_read_per_million: 0.0,
        cache_write_per_million: 0.0,
    }
}

fn all_efforts() -> Vec<EffortLevel> {
    vec![
        EffortLevel::Low,
        EffortLevel::Medium,
        EffortLevel::High,
        EffortLevel::Xhigh,
    ]
}

fn runtime_model(
    provider_id: &str,
    model_id: &str,
    display_name: &str,
    context_limit: i64,
    max_output_tokens: i64,
    effort_levels: Vec<EffortLevel>,
) -> ModelSpec {
    ModelSpec {
        provider_id: provider_id.to_string(),
        model_id: model_id.to_string(),
        display_name: display_name.to_string(),
        engine_kind: EngineKind::Runtime,
        context_limit,
        max_output_tokens,
        pricing: zero_pricing(),
        supports_tools: true,
        supports_vision: true,
        supports_cache: true,
        effort_levels,
    }
}

const CLI_MODELS_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const OPENCODE_MAX_MODELS: usize = 80;

fn is_offline_or_test() -> bool {
    cfg!(test) || std::env::var_os("BLIRP_LOOPBACK_ONLY").is_some_and(|v| v == "1")
}

fn is_cache_fresh(path: &Path, ttl: Duration) -> bool {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < ttl)
}

fn read_cached_models(path: &Path) -> Option<Vec<ModelSpec>> {
    let bytes = std::fs::read(path).ok()?;
    let models: Vec<ModelSpec> = serde_json::from_slice(&bytes).ok()?;
    (!models.is_empty()).then_some(models)
}

fn write_cached_models(path: &Path, models: &[ModelSpec]) {
    let Ok(bytes) = serde_json::to_vec(models) else {
        return;
    };
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        tracing::debug!(path = %parent.display(), error = %e, "failed to create cli models cache dir");
        return;
    }
    let suffix = match blirp_core::random_hex::<8>() {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(path = %path.display(), error = %e, "failed to generate cli models cache temp suffix");
            return;
        }
    };
    let tmp = path.with_extension(format!("{suffix}.tmp"));
    let write_res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| std::io::Write::write_all(&mut f, &bytes))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        tracing::debug!(path = %path.display(), error = %e, "failed to atomically write cli models cache");
    }
}

fn adapt_catalog_models(provider_id: &str, catalog: &[ModelSpec]) -> Vec<ModelSpec> {
    catalog
        .iter()
        .map(|m| ModelSpec {
            provider_id: provider_id.to_string(),
            model_id: m.model_id.clone(),
            display_name: m.display_name.clone(),
            engine_kind: EngineKind::Runtime,
            context_limit: m.context_limit,
            max_output_tokens: m.max_output_tokens,
            pricing: zero_pricing(),
            supports_tools: m.supports_tools,
            supports_vision: m.supports_vision,
            supports_cache: m.supports_cache,
            effort_levels: m.effort_levels.clone(),
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CodexModelsCacheFile {
    Wrapped { models: Vec<CodexCachedModel> },
    Direct(Vec<CodexCachedModel>),
}

#[derive(Debug, Deserialize)]
struct CodexCachedModel {
    #[serde(default)]
    slug: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    visibility: Option<String>,
    #[serde(default)]
    context_window: Option<i64>,
    #[serde(default)]
    max_output_tokens: Option<i64>,
    #[serde(default)]
    supported_reasoning_levels: Vec<CodexReasoningLevel>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CodexReasoningLevel {
    Str(String),
    Obj { effort: String },
}

fn parse_effort_name(raw: &str) -> Option<EffortLevel> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "minimal" | "low" => Some(EffortLevel::Low),
        "medium" => Some(EffortLevel::Medium),
        "high" => Some(EffortLevel::High),
        "xhigh" | "extra_high" | "extra-high" => Some(EffortLevel::Xhigh),
        _ => None,
    }
}

/// Parse Codex CLI's local `models_cache.json`, filtering out hidden entries
/// (`visibility == "hide"`) and mapping slug, display name, context window, and
/// supported reasoning levels into [`ModelSpec`]s.
pub(crate) fn parse_codex_models_cache(text: &str) -> Vec<ModelSpec> {
    let Ok(parsed) = serde_json::from_str::<CodexModelsCacheFile>(text) else {
        return Vec::new();
    };
    let raw_models = match parsed {
        CodexModelsCacheFile::Wrapped { models } => models,
        CodexModelsCacheFile::Direct(models) => models,
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in raw_models {
        if entry
            .visibility
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("hide"))
        {
            continue;
        }
        let slug = entry.slug.trim();
        if slug.is_empty() || !seen.insert(slug.to_string()) {
            continue;
        }
        let display = entry
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(slug);
        let context_limit = entry.context_window.filter(|&n| n > 0).unwrap_or(400_000);
        let max_output = entry
            .max_output_tokens
            .filter(|&n| n > 0)
            .unwrap_or(128_000);
        let mut efforts = Vec::new();
        for lvl in &entry.supported_reasoning_levels {
            let name = match lvl {
                CodexReasoningLevel::Str(s) => s.as_str(),
                CodexReasoningLevel::Obj { effort } => effort.as_str(),
            };
            if let Some(e) = parse_effort_name(name)
                && !efforts.contains(&e)
            {
                efforts.push(e);
            }
        }
        if efforts.is_empty() {
            efforts = all_efforts();
        }
        out.push(runtime_model(
            "codex",
            slug,
            display,
            context_limit,
            max_output,
            efforts,
        ));
    }
    out
}

fn load_codex_models_from_cache() -> Vec<ModelSpec> {
    if is_offline_or_test() {
        return Vec::new();
    }
    let base = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| blirp_core::paths::user_home().map(|h| h.join(".codex")));
    let Some(path) = base.map(|d| d.join("models_cache.json")) else {
        return Vec::new();
    };
    std::fs::read_to_string(path)
        .ok()
        .map(|text| parse_codex_models_cache(&text))
        .unwrap_or_default()
}

fn strip_ascii_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let len = suffix.len();
    if s.len() >= len && s.is_char_boundary(s.len() - len) {
        let (prefix, tail) = s.split_at(s.len() - len);
        if tail.eq_ignore_ascii_case(suffix) {
            return Some(prefix);
        }
    }
    None
}

fn split_agy_effort_variant<'a>(
    id: &'a str,
    label: &'a str,
) -> Option<(&'a str, &'a str, EffortLevel)> {
    const SUFFIXES: [(&str, &str, EffortLevel); 4] = [
        ("-xhigh", "(xhigh)", EffortLevel::Xhigh),
        ("-high", "(high)", EffortLevel::High),
        ("-medium", "(medium)", EffortLevel::Medium),
        ("-low", "(low)", EffortLevel::Low),
    ];
    for (id_suffix, label_suffix, effort) in SUFFIXES {
        if let Some(base_id) = strip_ascii_suffix_ci(id, id_suffix)
            && !base_id.is_empty()
        {
            let trimmed_label = label.trim();
            let stripped_label = strip_ascii_suffix_ci(trimmed_label, label_suffix)
                .map(str::trim_end)
                .unwrap_or(trimmed_label);
            let clean_label = if stripped_label.is_empty() {
                base_id
            } else {
                stripped_label
            };
            return Some((base_id, clean_label, effort));
        }
    }
    None
}

fn effort_sort_rank(effort: EffortLevel) -> u8 {
    match effort {
        EffortLevel::Low => 0,
        EffortLevel::Medium => 1,
        EffortLevel::High => 2,
        EffortLevel::Xhigh => 3,
    }
}

fn insert_sorted_effort(efforts: &mut Vec<EffortLevel>, effort: EffortLevel) {
    if !efforts.contains(&effort) {
        efforts.push(effort);
        efforts.sort_by_key(|&e| effort_sort_rank(e));
    }
}

/// Parse `agy models` stdout (`<model_id>\t<display_name>` lines), skipping
/// status headers such as `"Fetching available models..."` and collapsing
/// effort-suffixed variants (`-low`, `-medium`, `-high`, `-xhigh`) into one
/// canonical [`ModelSpec`].
pub(crate) fn parse_agy_models_output(text: &str) -> Vec<ModelSpec> {
    let mut seen_raw = HashSet::new();
    let mut out: Vec<ModelSpec> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((raw_id, raw_label)) = line.split_once('\t') else {
            continue;
        };
        let id = raw_id.trim();
        if id.is_empty() || id.chars().any(char::is_whitespace) || !seen_raw.insert(id.to_string())
        {
            continue;
        }
        let label = raw_label.trim();
        let display = if label.is_empty() { id } else { label };
        if let Some((base_id, clean_label, effort)) = split_agy_effort_variant(id, display) {
            if let Some(&idx) = index_by_id.get(base_id) {
                insert_sorted_effort(&mut out[idx].effort_levels, effort);
            } else {
                let idx = out.len();
                index_by_id.insert(base_id.to_string(), idx);
                out.push(runtime_model(
                    "antigravity",
                    base_id,
                    clean_label,
                    crate::catalog::infer_context_limit("antigravity", base_id),
                    crate::catalog::infer_max_output_tokens("antigravity", base_id),
                    vec![effort],
                ));
            }
        } else if !index_by_id.contains_key(id) {
            let idx = out.len();
            index_by_id.insert(id.to_string(), idx);
            out.push(runtime_model(
                "antigravity",
                id,
                display,
                crate::catalog::infer_context_limit("antigravity", id),
                crate::catalog::infer_max_output_tokens("antigravity", id),
                Vec::new(),
            ));
        }
    }
    out
}

fn probe_agy_models(paths: &Paths, binary_path: &Path, force_refresh: bool) -> Vec<ModelSpec> {
    if is_offline_or_test() {
        return Vec::new();
    }
    let cache_path = paths.home().join("cache").join("agy_models_v3.json");
    if !force_refresh
        && is_cache_fresh(&cache_path, CLI_MODELS_CACHE_TTL)
        && let Some(models) = read_cached_models(&cache_path)
    {
        return models;
    }
    if let Ok(cmd) = wrap_for_platform(binary_path, vec!["models".into()]) {
        let mut std_cmd = cmd.std_command();
        for var in STRIP_ENV_VARS {
            std_cmd.env_remove(var);
        }
        if let Ok(out) = process::run_isolated(std_cmd, Duration::from_secs(8), 256 * 1024)
            && out.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let models = parse_agy_models_output(&text);
            if !models.is_empty() {
                write_cached_models(&cache_path, &models);
                return models;
            }
        }
    }
    read_cached_models(&cache_path).unwrap_or_default()
}

/// Parse `opencode models` stdout (`<provider/model>` lines), trimming blanks
/// and capping at 80 models.
pub(crate) fn parse_opencode_models_output(text: &str) -> Vec<ModelSpec> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.contains('\x1b') || line.chars().any(char::is_whitespace) {
            continue;
        }
        let Some((provider, model)) = line.split_once('/') else {
            continue;
        };
        if provider.is_empty() || model.is_empty() || !seen.insert(line.to_string()) {
            continue;
        }
        out.push(runtime_model(
            "opencode",
            line,
            line,
            crate::catalog::infer_context_limit("opencode", line),
            crate::catalog::infer_max_output_tokens("opencode", line),
            vec![EffortLevel::Medium, EffortLevel::High],
        ));
        if out.len() >= OPENCODE_MAX_MODELS {
            break;
        }
    }
    out
}

fn probe_opencode_models(paths: &Paths, binary_path: &Path, force_refresh: bool) -> Vec<ModelSpec> {
    if is_offline_or_test() {
        return Vec::new();
    }
    let cache_path = paths.home().join("cache").join("opencode_models_v2.json");
    if !force_refresh
        && is_cache_fresh(&cache_path, CLI_MODELS_CACHE_TTL)
        && let Some(models) = read_cached_models(&cache_path)
    {
        return models;
    }
    if let Ok(cmd) = wrap_for_platform(binary_path, vec!["models".into()]) {
        let mut std_cmd = cmd.std_command();
        for var in STRIP_ENV_VARS {
            std_cmd.env_remove(var);
        }
        if let Ok(out) = process::run_isolated(std_cmd, Duration::from_secs(6), 512 * 1024)
            && out.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let models = parse_opencode_models_output(&text);
            if !models.is_empty() {
                write_cached_models(&cache_path, &models);
                return models;
            }
        }
    }
    read_cached_models(&cache_path).unwrap_or_default()
}

fn codex_models() -> Vec<ModelSpec> {
    vec![
        runtime_model(
            "codex",
            "gpt-6.2-sol",
            "GPT-6.2 Sol",
            1_050_000,
            128_000,
            all_efforts(),
        ),
        runtime_model(
            "codex",
            "gpt-6.2-astra",
            "GPT-6.2 Astra",
            1_050_000,
            128_000,
            all_efforts(),
        ),
        runtime_model(
            "codex",
            "gpt-6.1-terra",
            "GPT-6.1 Terra",
            1_050_000,
            128_000,
            all_efforts(),
        ),
        runtime_model(
            "codex",
            "gpt-6.1-sol",
            "GPT-6.1 Sol",
            1_050_000,
            128_000,
            all_efforts(),
        ),
        runtime_model(
            "codex",
            "gpt-6-astra",
            "GPT-6 Astra",
            1_050_000,
            128_000,
            all_efforts(),
        ),
        runtime_model(
            "codex",
            "gpt-5.4",
            "GPT-5.4",
            400_000,
            128_000,
            all_efforts(),
        ),
        runtime_model(
            "codex",
            "gpt-5.3-codex",
            "GPT-5.3 Codex",
            400_000,
            128_000,
            all_efforts(),
        ),
        runtime_model(
            "codex",
            "gpt-5-mini",
            "GPT-5 Mini",
            400_000,
            128_000,
            all_efforts(),
        ),
        runtime_model("codex", "o3", "o3", 200_000, 100_000, all_efforts()),
    ]
}

fn claude_code_models() -> Vec<ModelSpec> {
    vec![
        runtime_model(
            "claude_code",
            "claude-opus-5-5",
            "Claude Opus 5.5",
            1_000_000,
            64_000,
            all_efforts(),
        ),
        runtime_model(
            "claude_code",
            "claude-sonnet-5-5",
            "Claude Sonnet 5.5",
            1_000_000,
            64_000,
            all_efforts(),
        ),
        runtime_model(
            "claude_code",
            "claude-fable-5-2",
            "Claude Fable 5.2",
            1_000_000,
            64_000,
            all_efforts(),
        ),
        runtime_model(
            "claude_code",
            "claude-opus-5",
            "Claude Opus 5",
            1_000_000,
            64_000,
            all_efforts(),
        ),
        runtime_model(
            "claude_code",
            "claude-opus-4-7",
            "Claude Opus 4.7",
            1_000_000,
            64_000,
            all_efforts(),
        ),
        runtime_model(
            "claude_code",
            "claude-opus-4-6",
            "Claude Opus 4.6",
            1_000_000,
            32_000,
            all_efforts(),
        ),
        runtime_model(
            "claude_code",
            "claude-sonnet-4-6",
            "Claude Sonnet 4.6",
            1_000_000,
            16_000,
            all_efforts(),
        ),
        runtime_model(
            "claude_code",
            "claude-haiku-4-5",
            "Claude Haiku 4.5",
            200_000,
            8_192,
            all_efforts(),
        ),
    ]
}

fn acp_models(
    provider_id: &str,
    default_label: &str,
    configured_default: Option<&str>,
    dynamic_models: Vec<ModelSpec>,
) -> Vec<ModelSpec> {
    let mut models = Vec::new();
    let has_dynamic = !dynamic_models.is_empty();
    for m in dynamic_models {
        if !models
            .iter()
            .any(|existing: &ModelSpec| existing.model_id == m.model_id)
        {
            models.push(m);
        }
    }
    if let Some(custom) = configured_default.map(str::trim).filter(|m| !m.is_empty()) {
        let custom_base = if provider_id == "antigravity" {
            split_agy_effort_variant(custom, custom).map_or(custom, |(b, _, _)| b)
        } else {
            custom
        };
        let already_present = models.iter().any(|existing| {
            existing.model_id.eq_ignore_ascii_case(custom)
                || existing.model_id.eq_ignore_ascii_case(custom_base)
        });
        if !already_present {
            models.insert(
                0,
                runtime_model(
                    provider_id,
                    custom,
                    custom,
                    crate::catalog::infer_context_limit(provider_id, custom),
                    crate::catalog::infer_max_output_tokens(provider_id, custom),
                    vec![EffortLevel::Medium, EffortLevel::High],
                ),
            );
        }
    }
    if provider_id == "gemini_cli" && !has_dynamic {
        for (id, label, ctx) in [
            ("gemini-4-carbon", "Gemini 4 Carbon", 1_000_000),
            ("gemini-4-argon", "Gemini 4 Argon", 1_000_000),
            ("gemini-3.7-flash", "Gemini 3.7 Flash", 1_000_000),
            ("gemini-2.5-pro", "Gemini 2.5 Pro", 1_000_000),
            ("gemini-2.5-flash", "Gemini 2.5 Flash", 1_000_000),
        ] {
            if !models.iter().any(|m| m.model_id == id) {
                models.push(runtime_model(
                    provider_id,
                    id,
                    label,
                    ctx,
                    65_536,
                    vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High],
                ));
            }
        }
    }
    if models.is_empty() {
        models.push(runtime_model(
            provider_id,
            "default",
            default_label,
            200_000,
            32_000,
            vec![EffortLevel::Medium, EffortLevel::High],
        ));
    }
    models
}

/// Check whether Codex CLI has a local auth file (`$CODEX_HOME/auth.json` or `~/.codex/auth.json`).
fn has_codex_auth_file() -> bool {
    let base = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| blirp_core::paths::user_home().map(|h| h.join(".codex")));
    let Some(path) = base.map(|d| d.join("auth.json")) else {
        return false;
    };
    std::fs::read_to_string(path).ok().is_some_and(|s| {
        s.contains("tokens") || s.contains("OPENAI_API_KEY") || s.contains("access_token")
    })
}

/// Check whether Claude Code CLI has local credentials (`$CLAUDE_CONFIG_DIR/.credentials.json` or `~/.claude/.credentials.json`).
fn has_claude_credentials_file() -> bool {
    let base = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| blirp_core::paths::user_home().map(|h| h.join(".claude")));
    let Some(path) = base.map(|d| d.join(".credentials.json")) else {
        return false;
    };
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 2)
}

fn detect_codex(config: &Config) -> ProviderInfo {
    let cfg = config.providers.get("codex");
    let enabled = cfg.is_none_or(|p| p.enabled);
    let binary = cfg.and_then(|p| p.command.as_deref()).unwrap_or("codex");
    let path = resolve_runtime_binary(binary);
    let version = path.as_deref().and_then(probe_version);
    let auth = path.as_deref().and_then(probe_codex_auth);
    let auth_file = path.is_some() && has_codex_auth_file();

    let (configured, auth_source, auth_hint, detail) = match (path.is_some(), auth) {
        (false, _) => (
            false,
            ProviderAuthSource::None,
            None,
            Some("Codex CLI not found — install `@openai/codex`".to_string()),
        ),
        (true, Some(true)) => (
            true,
            ProviderAuthSource::Cli,
            Some("ChatGPT CLI login".to_string()),
            None,
        ),
        (true, Some(false)) => (
            false,
            ProviderAuthSource::None,
            None,
            Some("Not logged in — run `codex login`".to_string()),
        ),
        (true, None) if auth_file && version.is_some() => (
            true,
            ProviderAuthSource::Cli,
            Some("ChatGPT CLI auth".to_string()),
            None,
        ),
        (true, None) => (
            version.is_some(),
            if version.is_some() {
                ProviderAuthSource::Cli
            } else {
                ProviderAuthSource::None
            },
            version.as_ref().map(|_| "Codex CLI".to_string()),
            if version.is_some() {
                Some("Installed (login status unavailable)".to_string())
            } else {
                Some("Binary found on PATH, but `--version` failed".to_string())
            },
        ),
    };

    let cached_models = load_codex_models_from_cache();
    let models = if !cached_models.is_empty() {
        cached_models
    } else {
        codex_models()
    };

    ProviderInfo {
        id: "codex".to_string(),
        display_name: "Codex (ChatGPT Subscription)".to_string(),
        kind: ProviderKind::RuntimeSubscription,
        engine_kind: EngineKind::Runtime,
        enabled,
        configured,
        auth_source,
        auth_hint,
        base_url: None,
        supports_oauth: false,
        version,
        detail,
        models,
        capabilities: crate::catalog::capabilities_for_provider(EngineKind::Runtime, "codex"),
    }
}

fn detect_claude_code(
    paths: &Paths,
    config: &Config,
    anthropic_catalog: &[ModelSpec],
) -> ProviderInfo {
    let cfg = config.providers.get("claude_code");
    let enabled = cfg.is_none_or(|p| p.enabled);
    let binary = cfg.and_then(|p| p.command.as_deref()).unwrap_or("claude");
    let path = resolve_runtime_binary(binary);
    let token_env = claude_token::launch_env(paths);
    let has_stored_token = token_env.is_some() || claude_token::status(paths).env;
    let creds_file = path.is_some() && has_claude_credentials_file();
    let version = path.as_deref().and_then(probe_version);
    let auth = path
        .as_deref()
        .and_then(|p| probe_claude_auth(p, token_env));

    let (configured, auth_source, auth_hint, detail) = match (path.is_some(), auth) {
        (false, _) => (
            false,
            ProviderAuthSource::None,
            None,
            Some("Claude Code CLI not found — install `@anthropic-ai/claude-code`".to_string()),
        ),
        (true, Some(probe)) if probe.logged_in => {
            let source = if has_stored_token {
                ProviderAuthSource::Oauth
            } else {
                ProviderAuthSource::Cli
            };
            let hint = probe
                .email
                .or(probe.method)
                .or_else(|| Some("Claude CLI login".to_string()));
            (true, source, hint, None)
        }
        (true, Some(_)) => (
            false,
            ProviderAuthSource::None,
            None,
            Some("Not logged in — run `claude login` or set a setup token".to_string()),
        ),
        (true, None) if has_stored_token && version.is_some() => (
            true,
            ProviderAuthSource::Oauth,
            Some("CLAUDE_CODE_OAUTH_TOKEN".to_string()),
            None,
        ),
        (true, None) if creds_file && version.is_some() => (
            true,
            ProviderAuthSource::Cli,
            Some("Claude CLI login".to_string()),
            None,
        ),
        (true, None) => (
            version.is_some(),
            if version.is_some() {
                ProviderAuthSource::Cli
            } else {
                ProviderAuthSource::None
            },
            version.as_ref().map(|_| "Claude CLI".to_string()),
            if version.is_some() {
                Some("Installed (auth status unavailable)".to_string())
            } else {
                Some("Binary found on PATH, but `--version` failed".to_string())
            },
        ),
    };

    let models = if !anthropic_catalog.is_empty() {
        adapt_catalog_models("claude_code", anthropic_catalog)
    } else {
        claude_code_models()
    };

    ProviderInfo {
        id: "claude_code".to_string(),
        display_name: "Claude Code (Claude Subscription)".to_string(),
        kind: ProviderKind::RuntimeSubscription,
        engine_kind: EngineKind::Runtime,
        enabled,
        configured,
        auth_source,
        auth_hint,
        base_url: None,
        supports_oauth: false,
        version,
        detail,
        models,
        capabilities: crate::catalog::capabilities_for_provider(EngineKind::Runtime, "claude_code"),
    }
}

#[allow(clippy::too_many_arguments)]
fn detect_acp_provider(
    id: &str,
    display_name: &str,
    default_binary: &str,
    default_model_label: &str,
    paths: &Paths,
    config: &Config,
    google_catalog: &[ModelSpec],
    force_refresh: bool,
) -> ProviderInfo {
    let cfg = config.providers.get(id);
    let enabled = cfg.is_none_or(|p| p.enabled);
    let binary = cfg
        .and_then(|p| p.command.as_deref())
        .unwrap_or(default_binary);
    let path = resolve_runtime_binary(binary);
    let probe = path
        .as_deref()
        .map_or(VersionProbe::Failed, probe_version_status);
    // A slow `--version` still means the CLI is there; only a real failure
    // (non-zero exit, spawn error) marks it missing. Otherwise a cold start of a
    // large binary drops its whole model list and sessions fall off it.
    let ready = path.is_some() && probe != VersionProbe::Failed;
    let slow = probe == VersionProbe::TimedOut;
    let version = match probe {
        VersionProbe::Version(v) => Some(v),
        VersionProbe::TimedOut | VersionProbe::Failed => None,
    };

    let dynamic_models = match (id, ready, path.as_deref()) {
        ("antigravity", true, Some(bin_path)) => probe_agy_models(paths, bin_path, force_refresh),
        ("opencode", true, Some(bin_path)) => probe_opencode_models(paths, bin_path, force_refresh),
        ("gemini_cli", _, _) if !google_catalog.is_empty() => {
            adapt_catalog_models("gemini_cli", google_catalog)
        }
        _ => Vec::new(),
    };

    let detail = if slow {
        Some(format!(
            "`{binary} --version` was slow to respond; assuming it is installed"
        ))
    } else if ready {
        None
    } else if path.is_some() {
        Some(format!(
            "`{binary}` wrapper found, but CLI is not installed or failed `--version`"
        ))
    } else {
        Some(format!("`{binary}` not found in PATH"))
    };

    ProviderInfo {
        id: id.to_string(),
        display_name: display_name.to_string(),
        kind: ProviderKind::AcpRuntime,
        engine_kind: EngineKind::Runtime,
        enabled,
        configured: ready,
        auth_source: if ready {
            ProviderAuthSource::Cli
        } else {
            ProviderAuthSource::None
        },
        auth_hint: ready.then(|| format!("ACP via `{binary}`")),
        base_url: None,
        supports_oauth: false,
        version,
        detail,
        models: acp_models(
            id,
            default_model_label,
            cfg.and_then(|p| p.default_model.as_deref()),
            dynamic_models,
        ),
        capabilities: crate::catalog::capabilities_for_provider(EngineKind::Runtime, id),
    }
}

/// Detect installed headless subscription runtimes and ACP providers in parallel.
pub fn detect_runtime_providers(paths: &Paths, config: &Config) -> Vec<ProviderInfo> {
    detect_runtime_providers_with_catalog(paths, config, &[], &[], false)
}

/// Detect installed headless subscription runtimes and ACP providers in parallel,
/// integrating live `models.dev` Anthropic/Google catalogs and CLI model probes.
pub fn detect_runtime_providers_with_catalog(
    paths: &Paths,
    config: &Config,
    anthropic_catalog: &[ModelSpec],
    google_catalog: &[ModelSpec],
    force_refresh: bool,
) -> Vec<ProviderInfo> {
    let custom_acp: Vec<(String, String)> = config
        .providers
        .iter()
        .filter(|(id, cfg)| {
            cfg.command.as_deref().is_some_and(|c| !c.trim().is_empty())
                && !BUILTIN_RUNTIME_IDS.contains(&id.as_str())
        })
        .filter_map(|(id, cfg)| Some((id.clone(), cfg.command.clone()?)))
        .collect();

    std::thread::scope(|s| {
        let h_codex = s.spawn(|| detect_codex(config));
        let h_claude = s.spawn(|| detect_claude_code(paths, config, anthropic_catalog));
        let h_antigravity = s.spawn(|| {
            detect_acp_provider(
                "antigravity",
                "Antigravity CLI (ACP)",
                "agy",
                "Antigravity Default",
                paths,
                config,
                &[],
                force_refresh,
            )
        });
        let h_opencode = s.spawn(|| {
            detect_acp_provider(
                "opencode",
                "OpenCode (ACP)",
                "opencode",
                "OpenCode Default",
                paths,
                config,
                &[],
                force_refresh,
            )
        });
        let h_copilot = s.spawn(|| {
            detect_acp_provider(
                "copilot",
                "GitHub Copilot (ACP)",
                "copilot",
                "Copilot Default",
                paths,
                config,
                &[],
                force_refresh,
            )
        });
        let h_gemini = s.spawn(|| {
            detect_acp_provider(
                "gemini_cli",
                "Gemini CLI (ACP)",
                "gemini",
                "Gemini Default",
                paths,
                config,
                google_catalog,
                force_refresh,
            )
        });
        let custom_handles: Vec<_> = custom_acp
            .iter()
            .map(|(id, binary)| {
                s.spawn(move || {
                    let display = format!("{id} (ACP)");
                    detect_acp_provider(
                        id,
                        &display,
                        binary,
                        "Default",
                        paths,
                        config,
                        &[],
                        force_refresh,
                    )
                })
            })
            .collect();

        let mut out = Vec::with_capacity(6 + custom_handles.len());
        if let Ok(info) = h_codex.join() {
            out.push(info);
        }
        if let Ok(info) = h_claude.join() {
            out.push(info);
        }
        if let Ok(info) = h_antigravity.join() {
            out.push(info);
        }
        if let Ok(info) = h_opencode.join() {
            out.push(info);
        }
        if let Ok(info) = h_copilot.join() {
            out.push(info);
        }
        if let Ok(info) = h_gemini.join() {
            out.push(info);
        }
        for h in custom_handles {
            if let Ok(info) = h.join() {
                out.push(info);
            }
        }
        out
    })
}

/// Execute a single turn against a headless subscription or ACP runtime over
/// structured stdio JSON-RPC / NDJSON streams.
pub async fn run_runtime_turn(
    provider_id: &str,
    config: &Config,
    req: RuntimeTurnRequest,
    tx: UnboundedSender<HarnessEvent>,
    approve: Arc<ApprovalResponder>,
    cancel: CancellationToken,
) -> Result<RuntimeTurnResult, RuntimeError> {
    if cancel.is_cancelled() {
        return Err(RuntimeError::Cancelled);
    }
    match provider_id {
        "codex" => codex::run_turn(config, req, tx, approve, cancel).await,
        "claude_code" => claude::run_turn(config, req, tx, approve, cancel).await,
        "antigravity" => {
            let extra_args: &[&str] = if req.permission_mode == PermissionMode::Bypass {
                &["--dangerously-skip-permissions"]
            } else {
                &[]
            };
            acp::run_turn(
                "antigravity",
                "agy",
                &["acp", "--stdio"],
                extra_args,
                config,
                req,
                tx,
                approve,
                cancel,
            )
            .await
        }
        "opencode" => {
            acp::run_turn(
                "opencode",
                "opencode",
                &["acp"],
                &[],
                config,
                req,
                tx,
                approve,
                cancel,
            )
            .await
        }
        "copilot" => {
            acp::run_turn(
                "copilot",
                "copilot",
                &["--acp"],
                &[],
                config,
                req,
                tx,
                approve,
                cancel,
            )
            .await
        }
        "gemini_cli" => {
            acp::run_turn(
                "gemini_cli",
                "gemini",
                &["--acp"],
                &[],
                config,
                req,
                tx,
                approve,
                cancel,
            )
            .await
        }
        other => {
            let Some(provider_cfg) = config.providers.get(other) else {
                return Err(RuntimeError::NotInstalled(format!(
                    "unknown runtime provider `{other}`"
                )));
            };
            let Some(command) = provider_cfg
                .command
                .as_deref()
                .filter(|c| !c.trim().is_empty())
            else {
                return Err(RuntimeError::NotInstalled(format!(
                    "runtime provider `{other}` has no configured command"
                )));
            };
            acp::run_turn(other, command, &[], &[], config, req, tx, approve, cancel).await
        }
    }
}

/// Perform native manual compaction for runtimes that expose a built-in compact
/// command or RPC (`claude_code`, `codex`). Returns `Ok(None)` when the runtime
/// has no native compact primitive (so the caller can fall back to summary
/// handoff compaction).
#[allow(clippy::too_many_arguments)]
pub async fn compact_runtime_session(
    provider_id: &str,
    config: &Config,
    cwd: &Path,
    external_session_id: &str,
    model_id: Option<&str>,
    focus: Option<&str>,
    prior_context_used: i64,
    extra_env: &[(String, String)],
    quota: Option<crate::quota::QuotaTracker>,
    cancel: CancellationToken,
) -> Result<Option<RuntimeCompactResult>, RuntimeError> {
    if cancel.is_cancelled() {
        return Err(RuntimeError::Cancelled);
    }
    match provider_id {
        "claude_code" => claude::compact_session(
            config,
            cwd,
            external_session_id,
            model_id,
            focus,
            prior_context_used,
            extra_env,
            quota,
            cancel,
        )
        .await
        .map(Some),
        "codex" => codex::compact_session(
            config,
            cwd,
            external_session_id,
            model_id,
            prior_context_used,
            quota,
            cancel,
        )
        .await
        .map(Some),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blirp_core::config::ProviderConfig;

    #[test]
    fn parse_codex_login_status_handles_logged_in_and_out() {
        let ok = process::Output {
            status: Some(0),
            stdout: b"Logged in using ChatGPT\n".to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(parse_codex_login_status(&ok), Some(true));

        let out = process::Output {
            status: Some(1),
            stdout: Vec::new(),
            stderr: b"Not logged in\n".to_vec(),
        };
        assert_eq!(parse_codex_login_status(&out), Some(false));

        let unknown = process::Output {
            status: Some(2),
            stdout: b"usage: codex".to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(parse_codex_login_status(&unknown), None);
    }

    #[test]
    fn parse_claude_auth_json_parses_logged_in_and_out() {
        let logged_in = parse_claude_auth_json(
            br#"{"loggedIn":true,"authMethod":"claude.ai","email":"dev@example.com"}"#,
        )
        .unwrap();
        assert!(logged_in.logged_in);
        assert_eq!(logged_in.method.as_deref(), Some("claude.ai"));
        assert_eq!(logged_in.email.as_deref(), Some("dev@example.com"));

        let logged_out =
            parse_claude_auth_json(br#"{"loggedIn":false,"authMethod":"none"}"#).unwrap();
        assert!(!logged_out.logged_in);
        assert_eq!(logged_out.method, None);
    }

    #[test]
    fn cmd_quote_escapes_metacharacters_and_rejects_newlines() {
        let mut out = String::new();
        cmd_quote("simple-arg_1.txt", &mut out).unwrap();
        assert_eq!(out, "simple-arg_1.txt");

        out.clear();
        cmd_quote(r#"hello "world" & echo"#, &mut out).unwrap();
        assert_eq!(out, r#""hello ""world"" & echo""#);

        out.clear();
        assert!(cmd_quote("line1\nline2", &mut out).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn npm_shim_target_unwraps_modern_npm_cmd() {
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path().join("node.exe");
        let script = dir
            .path()
            .join("node_modules")
            .join("@openai")
            .join("codex")
            .join("bin")
            .join("codex.js");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&node, b"").unwrap();
        std::fs::write(&script, b"// cli").unwrap();
        let shim = dir.path().join("codex.cmd");
        std::fs::write(
            &shim,
            "@ECHO off\r\nSET \"_prog=node\"\r\n\"%_prog%\"  \"%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n",
        )
        .unwrap();

        let (found_node, found_script) = npm_shim_target(&shim).unwrap();
        assert_eq!(found_node, node);
        assert_eq!(found_script, script);
    }

    #[test]
    fn detect_runtime_providers_includes_builtins_and_custom_acp() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let mut config = Config::default();
        config.providers.insert(
            "my_acp".to_string(),
            ProviderConfig {
                enabled: true,
                command: Some("nonexistent-custom-acp-binary-xyz".to_string()),
                args: vec!["--acp".to_string()],
                default_model: Some("custom-model-1".to_string()),
                ..ProviderConfig::default()
            },
        );
        let providers = detect_runtime_providers(&paths, &config);
        let ids: Vec<&str> = providers.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"codex"));
        assert!(ids.contains(&"claude_code"));
        assert!(ids.contains(&"antigravity"));
        assert!(ids.contains(&"opencode"));
        assert!(ids.contains(&"copilot"));
        assert!(ids.contains(&"gemini_cli"));
        assert!(ids.contains(&"my_acp"));

        let agy = providers.iter().find(|p| p.id == "antigravity").unwrap();
        assert_eq!(agy.kind, ProviderKind::AcpRuntime);
        assert_eq!(agy.engine_kind, EngineKind::Runtime);

        let custom = providers.iter().find(|p| p.id == "my_acp").unwrap();
        assert_eq!(custom.kind, ProviderKind::AcpRuntime);
        assert_eq!(custom.engine_kind, EngineKind::Runtime);
        assert!(!custom.configured);
        assert_eq!(custom.models[0].model_id, "custom-model-1");
    }

    #[test]
    fn classify_tool_category_and_risk_map_expected_tools() {
        assert_eq!(classify_tool_category("Bash"), ToolCategory::Shell);
        assert_eq!(
            classify_tool_category("commandExecution"),
            ToolCategory::Shell
        );
        assert_eq!(classify_tool_category("Edit"), ToolCategory::Edit);
        assert_eq!(classify_tool_category("fileChange"), ToolCategory::Edit);
        assert_eq!(classify_tool_category("Read"), ToolCategory::Read);
        assert_eq!(classify_tool_category("Grep"), ToolCategory::Search);
        assert_eq!(
            classify_tool_category("mcp__github__list_prs"),
            ToolCategory::Mcp
        );
        assert_eq!(classify_tool_category("TodoWrite"), ToolCategory::Plan);

        assert_eq!(
            classify_risk("Bash", Some("rm -rf /tmp/x")),
            RiskLevel::High
        );
        assert_eq!(classify_risk("Read", Some("src/main.rs")), RiskLevel::Low);
        assert_eq!(classify_risk("Edit", Some(".git/config")), RiskLevel::High);
        assert_eq!(classify_risk("Edit", Some("src/lib.rs")), RiskLevel::Medium);
    }

    #[test]
    fn classify_tool_category_does_not_mark_agent_paths_as_agent() {
        assert_eq!(
            classify_tool_category("Read crates/blirp-agent/src/quota.rs"),
            ToolCategory::Read
        );
        assert_eq!(
            classify_tool_category("Read crates/blirp-agent/src/subagent.rs"),
            ToolCategory::Read
        );
        assert_eq!(
            classify_tool_category("Grep subagent crates/blirp-agent"),
            ToolCategory::Search
        );
        assert_eq!(
            classify_tool_category("Edit crates/blirp-agent/src/lib.rs"),
            ToolCategory::Edit
        );
        assert_ne!(classify_tool_category("manage_task"), ToolCategory::Agent);
        assert_ne!(classify_tool_category("agent_status"), ToolCategory::Agent);

        assert_eq!(classify_tool_category("spawn_agent"), ToolCategory::Agent);
        assert_eq!(
            classify_tool_category("spawn_subagent"),
            ToolCategory::Agent
        );
        assert_eq!(
            classify_tool_category("invoke_subagent"),
            ToolCategory::Agent
        );
        assert_eq!(classify_tool_category("Agent"), ToolCategory::Agent);
        assert_eq!(classify_tool_category("Task"), ToolCategory::Agent);
    }

    /// A slow `--version` (cold start of a huge CLI such as `agy.exe`) must read
    /// as "installed but slow", not "missing", while a non-zero exit is a failure.
    #[test]
    fn version_probe_distinguishes_slow_from_failed() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let (ok, fail, slow) = {
            let ok = dir.path().join("ok.cmd");
            let fail = dir.path().join("fail.cmd");
            let slow = dir.path().join("slow.cmd");
            std::fs::write(&ok, "@echo 1.5.25\r\n").unwrap();
            std::fs::write(&fail, "@exit /b 1\r\n").unwrap();
            std::fs::write(&slow, "@ping -n 6 127.0.0.1 >nul\r\n@echo 1.0\r\n").unwrap();
            (ok, fail, slow)
        };
        #[cfg(unix)]
        let (ok, fail, slow) = {
            use std::os::unix::fs::PermissionsExt;
            let write = |name: &str, body: &str| {
                let p = dir.path().join(name);
                std::fs::write(&p, body).unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
                p
            };
            (
                write("ok", "#!/bin/sh\necho 1.5.25\n"),
                write("fail", "#!/bin/sh\nexit 1\n"),
                write("slow", "#!/bin/sh\nsleep 5\necho 1.0\n"),
            )
        };

        let t = Duration::from_secs(1);
        assert_eq!(
            run_version_probe(&ok, Duration::from_secs(10)),
            VersionProbe::Version("1.5.25".into())
        );
        assert_eq!(
            run_version_probe(&fail, Duration::from_secs(10)),
            VersionProbe::Failed
        );
        assert_eq!(run_version_probe(&slow, t), VersionProbe::TimedOut);

        // A successful probe is cached for the unchanged binary.
        assert_eq!(
            probe_version_status(&ok),
            VersionProbe::Version("1.5.25".into())
        );
        assert!(VERSION_CACHE.lock().unwrap().contains_key(ok.as_path()));
    }

    #[test]
    fn platform_command_disables_cli_auto_updaters() {
        let cmd = PlatformCommand::plain("agy".into(), vec!["usage".into()]).std_command();
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(
            envs.contains(&(
                "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
                Some("true".to_string())
            )),
            "expected AGY_CLI_DISABLE_AUTO_UPDATE=true, got {envs:?}"
        );
        assert!(
            envs.contains(&("DISABLE_AUTOUPDATER".to_string(), Some("1".to_string()))),
            "expected DISABLE_AUTOUPDATER=1, got {envs:?}"
        );
    }

    #[test]
    fn runtime_fallback_dirs_handles_agy_and_empty_env() {
        #[cfg(windows)]
        {
            use std::ffi::OsStr;

            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            let appdata = tmp.path().join("appdata");
            let localappdata = tmp.path().join("localappdata");

            let dirs = runtime_fallback_dirs(
                Some(&home),
                Some(appdata.as_os_str()),
                Some(localappdata.as_os_str()),
            );
            assert!(dirs.contains(&localappdata.join("agy").join("bin")));
            assert!(dirs.contains(&home.join(".agy").join("bin")));

            // Non-empty LOCALAPPDATA still populates dirs when home is None.
            let dirs_no_home = runtime_fallback_dirs(None, None, Some(localappdata.as_os_str()));
            assert!(dirs_no_home.contains(&localappdata.join("agy").join("bin")));

            // Empty APPDATA / LOCALAPPDATA never produce relative fallback paths.
            let empty_env_dirs =
                runtime_fallback_dirs(None, Some(OsStr::new("")), Some(OsStr::new("")));
            assert!(empty_env_dirs.is_empty());
            let home_only_dirs =
                runtime_fallback_dirs(Some(&home), Some(OsStr::new("")), Some(OsStr::new("")));
            assert!(home_only_dirs.iter().all(|d| d.is_absolute()));
            assert!(home_only_dirs.contains(&home.join(".agy").join("bin")));

            // Place an extensionless `agy` in an earlier dir (`appdata/npm`) and
            // `agy.exe` in `localappdata/agy/bin`; `which_in` must skip the
            // extensionless file and resolve `agy.exe`.
            let npm_dir = appdata.join("npm");
            let agy_bin_dir = localappdata.join("agy").join("bin");
            std::fs::create_dir_all(&npm_dir).unwrap();
            std::fs::create_dir_all(&agy_bin_dir).unwrap();
            std::fs::write(npm_dir.join("agy"), b"#!/bin/sh\n").unwrap();
            let agy_exe = agy_bin_dir.join("agy.exe");
            std::fs::write(&agy_exe, b"MZ").unwrap();

            assert_eq!(process::which_in("agy", dirs), Some(agy_exe));
        }
        #[cfg(not(windows))]
        {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");

            let dirs_no_home = runtime_fallback_dirs(None, None, None);
            assert!(dirs_no_home.contains(&PathBuf::from("/opt/homebrew/bin")));
            assert!(dirs_no_home.contains(&PathBuf::from("/usr/local/bin")));

            let dirs_with_home = runtime_fallback_dirs(Some(&home), None, None);
            assert!(dirs_with_home.contains(&home.join(".agy").join("bin")));
            assert!(dirs_with_home.contains(&PathBuf::from("/opt/homebrew/bin")));
            assert!(dirs_with_home.contains(&PathBuf::from("/usr/local/bin")));
        }
    }

    #[test]
    fn parse_codex_models_cache_filters_hidden_and_maps_fields() {
        let json = r#"{
            "models": [
                {
                    "slug": "gpt-6.2-sol",
                    "display_name": "GPT-6.2 Sol",
                    "visibility": "list",
                    "context_window": 1050000,
                    "supported_reasoning_levels": [
                        { "effort": "low", "description": "fast" },
                        { "effort": "high", "description": "deep" },
                        { "effort": "xhigh", "description": "max" }
                    ]
                },
                {
                    "slug": "internal-hidden-model",
                    "display_name": "Hidden",
                    "visibility": "hide",
                    "context_window": 128000,
                    "supported_reasoning_levels": ["medium"]
                },
                {
                    "slug": "gpt-5.4",
                    "display_name": "GPT-5.4",
                    "context_window": 400000,
                    "supported_reasoning_levels": ["low", "medium"]
                }
            ]
        }"#;

        let models = parse_codex_models_cache(json);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].provider_id, "codex");
        assert_eq!(models[0].engine_kind, EngineKind::Runtime);
        assert_eq!(models[0].model_id, "gpt-6.2-sol");
        assert_eq!(models[0].display_name, "GPT-6.2 Sol");
        assert_eq!(models[0].context_limit, 1_050_000);
        assert_eq!(
            models[0].effort_levels,
            vec![EffortLevel::Low, EffortLevel::High, EffortLevel::Xhigh]
        );

        assert_eq!(models[1].model_id, "gpt-5.4");
        assert_eq!(models[1].context_limit, 400_000);
        assert_eq!(
            models[1].effort_levels,
            vec![EffortLevel::Low, EffortLevel::Medium]
        );
    }

    #[test]
    fn parse_agy_models_output_skips_header_and_parses_tabs() {
        let output = "Fetching available models...\n\nclaude-opus-5-5\tClaude Opus 5.5\ngemini-4-carbon\tGemini 4 Carbon\nnot-a-model-line\nclaude-opus-5-5\tDuplicate Ignored\n";
        let models = parse_agy_models_output(output);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].provider_id, "antigravity");
        assert_eq!(models[0].model_id, "claude-opus-5-5");
        assert_eq!(models[0].display_name, "Claude Opus 5.5");
        assert_eq!(models[0].context_limit, 1_000_000);
        assert_eq!(models[1].model_id, "gemini-4-carbon");
        assert_eq!(models[1].display_name, "Gemini 4 Carbon");
        assert_eq!(models[1].context_limit, 1_000_000);
    }

    #[test]
    fn parse_agy_and_opencode_models_infer_context_limits() {
        let agy_output = "gemini-4-neon-high\tGemini 4 Neon (High)\nclaude-opus-5-5-high\tClaude Opus 5.5 (High)\n";
        let agy_models = parse_agy_models_output(agy_output);
        assert_eq!(agy_models.len(), 2);
        assert_eq!(agy_models[0].model_id, "gemini-4-neon");
        assert_eq!(agy_models[0].display_name, "Gemini 4 Neon");
        assert_eq!(agy_models[0].effort_levels, vec![EffortLevel::High]);
        assert_eq!(agy_models[0].context_limit, 1_000_000);
        assert_eq!(agy_models[0].max_output_tokens, 65_536);
        assert_eq!(agy_models[1].model_id, "claude-opus-5-5");
        assert_eq!(agy_models[1].display_name, "Claude Opus 5.5");
        assert_eq!(agy_models[1].effort_levels, vec![EffortLevel::High]);
        assert_eq!(agy_models[1].context_limit, 1_000_000);
        assert_eq!(agy_models[1].max_output_tokens, 64_000);

        let oc_models = parse_opencode_models_output("google/gemini-4-neon\n");
        assert_eq!(oc_models.len(), 1);
        assert_eq!(oc_models[0].model_id, "google/gemini-4-neon");
        assert_eq!(oc_models[0].context_limit, 1_000_000);
        assert_eq!(oc_models[0].max_output_tokens, 65_536);

        let configured = acp_models("antigravity", "Default", Some("gemini-4-neon-high"), vec![]);
        assert_eq!(configured[0].context_limit, 1_000_000);
        assert_eq!(configured[0].max_output_tokens, 65_536);
    }

    #[test]
    fn parse_agy_models_output_collapses_effort_variants() {
        let output = "\
Fetching available models...
gemini-4-neon-high\tGemini 4 Neon (High)
gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)
gemini-4-neon-medium\tGemini 4 Neon (Medium)
gemini-4-neon-low\tGemini 4 Neon (Low)
claude-opus-5-5-high\tClaude Opus 5.5 (High)
claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
";
        let models = parse_agy_models_output(output);
        assert_eq!(models.len(), 3);

        assert_eq!(models[0].model_id, "gemini-4-neon");
        assert_eq!(models[0].display_name, "Gemini 4 Neon");
        assert_eq!(
            models[0].effort_levels,
            vec![
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
                EffortLevel::Xhigh,
            ]
        );

        assert_eq!(models[1].model_id, "claude-opus-5-5");
        assert_eq!(models[1].display_name, "Claude Opus 5.5");
        assert_eq!(
            models[1].effort_levels,
            vec![EffortLevel::Medium, EffortLevel::High]
        );

        assert_eq!(models[2].model_id, "gemini-pro-orchestrator-neon");
        assert_eq!(models[2].display_name, "Orchestrator (Neon)");
        assert!(models[2].effort_levels.is_empty());
    }

    #[test]
    fn acp_models_does_not_duplicate_or_shadow_collapsed_antigravity_default() {
        let dynamic = parse_agy_models_output(
            "gemini-4-neon-high\tGemini 4 Neon (High)\ngemini-4-neon-low\tGemini 4 Neon (Low)\n",
        );
        let models = acp_models(
            "antigravity",
            "Default",
            Some("gemini-4-neon-high"),
            dynamic,
        );
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model_id, "gemini-4-neon");
        assert_eq!(models[0].display_name, "Gemini 4 Neon");
        assert_eq!(
            models[0].effort_levels,
            vec![EffortLevel::Low, EffortLevel::High]
        );
    }

    #[test]
    fn parse_opencode_models_output_trims_blanks_and_caps_at_80() {
        let mut lines = vec![
            String::new(),
            "   ".to_string(),
            "Loading models...".to_string(),
            "  anthropic/claude-opus-5-5  ".to_string(),
            "anthropic/claude-opus-5-5".to_string(),
            "invalid-no-slash".to_string(),
            "/missing-provider".to_string(),
            "missing-model/".to_string(),
        ];
        for i in 0..95 {
            lines.push(format!("openai/model-{i}"));
        }
        let text = lines.join("\n");
        let models = parse_opencode_models_output(&text);
        assert_eq!(models.len(), 80);
        assert_eq!(models[0].provider_id, "opencode");
        assert_eq!(models[0].model_id, "anthropic/claude-opus-5-5");
        assert_eq!(models[0].display_name, "anthropic/claude-opus-5-5");
        assert_eq!(models[1].model_id, "openai/model-0");
        assert_eq!(models[79].model_id, "openai/model-78");
    }

    #[test]
    fn parse_codex_models_cache_handles_malformed_json() {
        assert!(parse_codex_models_cache("{not valid json").is_empty());
        assert!(parse_codex_models_cache("").is_empty());
        assert!(parse_codex_models_cache(r#"{"models": "not-an-array"}"#).is_empty());
        assert!(parse_codex_models_cache(r#"{"models": [{"slug": "  "}]}"#).is_empty());
    }

    #[test]
    fn stub_cli_failing_version_is_not_configured() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());

        #[cfg(windows)]
        let stub = {
            let p = dir.path().join("failing-stub.cmd");
            std::fs::write(&p, "@exit /b 1\r\n").unwrap();
            p
        };
        #[cfg(unix)]
        let stub = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.path().join("failing-stub");
            std::fs::write(&p, "#!/bin/sh\nexit 1\n").unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
            p
        };

        let mut config = Config::default();
        let stub_cmd = stub.display().to_string();
        for id in ["stub_acp", "codex", "claude_code"] {
            config.providers.insert(
                id.to_string(),
                ProviderConfig {
                    enabled: true,
                    command: Some(stub_cmd.clone()),
                    ..ProviderConfig::default()
                },
            );
        }

        let acp_info = detect_acp_provider(
            "stub_acp",
            "Stub ACP",
            "stub_acp",
            "Default",
            &paths,
            &config,
            &[],
            false,
        );
        assert!(!acp_info.configured);
        assert!(acp_info.version.is_none());

        let codex_info = detect_codex(&config);
        assert!(!codex_info.configured);
        assert!(codex_info.version.is_none());
        assert_eq!(
            codex_info.detail.as_deref(),
            Some("Binary found on PATH, but `--version` failed")
        );

        let claude_info = detect_claude_code(&paths, &config, &[]);
        assert!(!claude_info.configured);
        assert!(claude_info.version.is_none());
        assert_eq!(
            claude_info.detail.as_deref(),
            Some("Binary found on PATH, but `--version` failed")
        );
    }

    #[test]
    fn runtime_image_attachment_confinement_allows_cwd_and_session_uploads_only() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("workspace");
        let blirp_home = dir.path().join("blirp_home");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let session_id = "sess_alpha";
        let other_session_id = "sess_beta";
        let session_upload_dir = Paths::at(&blirp_home)
            .session_uploads_dir(session_id)
            .unwrap();
        let other_upload_dir = Paths::at(&blirp_home)
            .session_uploads_dir(other_session_id)
            .unwrap();
        std::fs::create_dir_all(&session_upload_dir).unwrap();
        std::fs::create_dir_all(&other_upload_dir).unwrap();

        let png = b"\x89PNG\r\n\x1a\nhello";
        let in_cwd = cwd.join("shot.png");
        let in_uploads = session_upload_dir.join("uploaded.png");
        let in_other_uploads = other_upload_dir.join("secret.png");
        let in_outside = outside_dir.join("outside.png");
        let in_parent = dir.path().join("parent.png");
        std::fs::write(&in_cwd, png).unwrap();
        std::fs::write(&in_uploads, png).unwrap();
        std::fs::write(&in_other_uploads, png).unwrap();
        std::fs::write(&in_outside, png).unwrap();
        std::fs::write(&in_parent, png).unwrap();

        // 1. Image inside cwd is allowed (relative and absolute).
        let (res_rel, mime_rel) =
            resolve_runtime_image_attachment(&cwd, &blirp_home, session_id, "shot.png").unwrap();
        assert_eq!(res_rel, dunce::canonicalize(&in_cwd).unwrap());
        assert_eq!(mime_rel, "image/png");
        let (_, _, b64) =
            load_runtime_image_attachment(&cwd, &blirp_home, session_id, "shot.png").unwrap();
        assert_eq!(b64, data_encoding::BASE64.encode(png));

        // 2. Image inside this session's upload directory is allowed.
        let (res_up, mime_up) = resolve_runtime_image_attachment(
            &cwd,
            &blirp_home,
            session_id,
            &in_uploads.to_string_lossy(),
        )
        .unwrap();
        assert_eq!(res_up, dunce::canonicalize(&in_uploads).unwrap());
        assert_eq!(mime_up, "image/png");

        // 3. Image in another session's upload directory is rejected.
        assert!(
            resolve_runtime_image_attachment(
                &cwd,
                &blirp_home,
                session_id,
                &in_other_uploads.to_string_lossy(),
            )
            .is_none()
        );

        // 4. Relative traversal outside cwd is rejected.
        assert!(
            resolve_runtime_image_attachment(&cwd, &blirp_home, session_id, "../parent.png")
                .is_none()
        );
        assert!(
            resolve_runtime_image_attachment(
                &cwd,
                &blirp_home,
                session_id,
                "../outside/outside.png",
            )
            .is_none()
        );

        // 5. Arbitrary absolute path outside cwd and session uploads is rejected.
        assert!(
            resolve_runtime_image_attachment(
                &cwd,
                &blirp_home,
                session_id,
                &in_outside.to_string_lossy(),
            )
            .is_none()
        );
        assert!(
            load_runtime_image_attachment(
                &cwd,
                &blirp_home,
                session_id,
                &in_outside.to_string_lossy(),
            )
            .is_none()
        );
    }

    #[test]
    fn merge_mcp_servers_appends_and_avoids_name_collision() {
        use blirp_core::config::{McpServerConfig, McpTransport};
        use std::collections::BTreeMap;

        let make_http = |name: &str, url: &str, enabled: bool| McpServerConfig {
            name: name.to_string(),
            enabled,
            transport: McpTransport::StreamableHttp,
            command: None,
            args: Vec::new(),
            url: Some(url.to_string()),
            env: BTreeMap::new(),
        };

        // Appends enabled extra server when no collision.
        let base = vec![make_http("docs", "http://127.0.0.1:1/docs", true)];
        let extra = vec![
            make_http("blirp", "http://127.0.0.1:2/mcp/sec", true),
            make_http("disabled_srv", "http://127.0.0.1:3/mcp/off", false),
        ];
        let merged = merge_mcp_servers(base, &extra);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].name, "docs");
        assert_eq!(merged[1].name, "blirp");

        // Preserves user's "Blirp" server and renames internal extra to "blirp_harness".
        let base_collision = vec![make_http("Blirp", "http://127.0.0.1:9/user", true)];
        let extra_collision = vec![make_http("blirp", "http://127.0.0.1:2/mcp/sec", true)];
        let merged = merge_mcp_servers(base_collision, &extra_collision);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].name, "Blirp");
        assert_eq!(merged[0].url.as_deref(), Some("http://127.0.0.1:9/user"));
        assert_eq!(merged[1].name, "blirp_harness");
        assert_eq!(merged[1].url.as_deref(), Some("http://127.0.0.1:2/mcp/sec"));
    }

    #[test]
    fn is_blirp_mcp_spawn_tool_matches_all_runtime_naming_forms() {
        for matched in [
            "mcp__blirp__spawn_agent",
            "mcp__blirp_harness__spawn_agent",
            "blirp:spawn_agent",
            "blirp/spawn_agent",
            "blirp_spawn_agent",
            "Run mcp__blirp__spawn_agent",
            "Run blirp:spawn_agent",
            "  MCP__BLIRP__SPAWN_AGENT  ",
        ] {
            assert!(
                is_blirp_mcp_spawn_tool(matched),
                "expected `{matched}` to match is_blirp_mcp_spawn_tool"
            );
        }
        for unmatched in [
            "spawn_agent",
            "invoke_subagent",
            "Agent",
            "mcp__other__spawn_agent",
            "mcp__blirp__other_tool",
            "Run invoke_subagent",
        ] {
            assert!(
                !is_blirp_mcp_spawn_tool(unmatched),
                "expected `{unmatched}` NOT to match is_blirp_mcp_spawn_tool"
            );
        }
    }

    #[test]
    fn normalize_shell_titles_preserves_only_recognized_shell_names() {
        for (title, command, expected) in [
            ("git status --short", "git status --short", "Shell"),
            (
                "cargo check --workspace",
                "cargo check --workspace",
                "Shell",
            ),
            ("Bash", "ls", "Bash"),
            ("PowerShell", "dir", "PowerShell"),
        ] {
            let (name, category, _) = normalize_tool_call(
                title,
                Some("execute"),
                serde_json::json!({ "command": command }),
            );
            assert_eq!(name, expected, "{title}");
            assert_eq!(category, ToolCategory::Shell, "{title}");
        }
    }

    #[test]
    fn code_exec_variants_classify_as_mcp_and_do_not_normalize_to_shell() {
        for name in [
            "code_exec",
            "Run code_exec",
            "MCP Tool code_exec",
            "blirp:code_exec",
            "blirp.code_exec",
            "mcp__blirp__code_exec",
        ] {
            assert!(
                is_code_exec_tool_name(name),
                "expected `{name}` to match is_code_exec_tool_name"
            );
            assert_eq!(
                classify_tool_category(name),
                ToolCategory::Mcp,
                "expected `{name}` to classify as ToolCategory::Mcp"
            );
        }
        assert!(!is_code_exec_tool_name("run_shell"));
        assert!(!is_code_exec_tool_name("shell_exec"));

        let (canonical_name, category, _) = normalize_tool_call(
            "Run code_exec",
            Some("execute"),
            serde_json::json!({ "code": "1+1" }),
        );
        assert_eq!(category, ToolCategory::Mcp);
        assert_eq!(canonical_name, "code_exec");
    }

    #[test]
    fn is_blirp_code_exec_tool_name_rejects_third_party_and_repl() {
        for allowed in [
            "code_exec",
            "Run code_exec",
            "MCP Tool code_exec",
            "mcp__blirp__code_exec",
            "mcp__blirp_harness__code_exec",
            "mcp_blirp_code_exec",
            "mcp_blirp_harness_code_exec",
            "blirp:code_exec",
            "blirp_harness:code_exec",
            "blirp.code_exec",
            "blirp_harness.code_exec",
            "blirp/code_exec",
            "blirp_harness/code_exec",
            "blirp_code_exec",
            "blirp_harness_code_exec",
        ] {
            assert!(
                is_blirp_code_exec_tool_name(allowed),
                "expected `{allowed}` to match is_blirp_code_exec_tool_name"
            );
        }

        for rejected in [
            "repl",
            "Run repl",
            "mcp__thirdparty__code_exec",
            "other:code_exec",
            "evil.code_exec",
            "thirdparty/code_exec",
            "run_shell",
        ] {
            assert!(
                !is_blirp_code_exec_tool_name(rejected),
                "expected `{rejected}` NOT to match is_blirp_code_exec_tool_name"
            );
        }
    }

    #[test]
    fn is_blirp_ask_user_tool_name_and_category_classification() {
        for allowed in [
            "ask_user",
            "Run ask_user",
            "MCP Tool ask_user",
            "mcp__blirp__ask_user",
            "mcp__blirp_harness__ask_user",
            "mcp_blirp_ask_user",
            "mcp_blirp_harness_ask_user",
            "blirp:ask_user",
            "blirp_harness:ask_user",
            "blirp.ask_user",
            "blirp_harness.ask_user",
            "blirp/ask_user",
            "blirp_harness/ask_user",
            "blirp_ask_user",
            "blirp_harness_ask_user",
        ] {
            assert!(
                is_blirp_ask_user_tool_name(allowed),
                "expected `{allowed}` to match is_blirp_ask_user_tool_name"
            );
            assert_eq!(
                classify_tool_category(allowed),
                ToolCategory::Plan,
                "expected `{allowed}` to classify as ToolCategory::Plan"
            );
        }

        for rejected in [
            "mcp__thirdparty__ask_user",
            "other:ask_user",
            "evil.ask_user",
            "thirdparty/ask_user",
            "ask_question",
            "run_shell",
        ] {
            assert!(
                !is_blirp_ask_user_tool_name(rejected),
                "expected `{rejected}` NOT to match is_blirp_ask_user_tool_name"
            );
        }

        for third_party in [
            "other:ask_user",
            "evil.ask_user",
            "thirdparty/ask_user",
            "mcp__thirdparty__ask_user",
        ] {
            assert!(
                is_ask_user_tool_name(third_party),
                "expected `{third_party}` to match is_ask_user_tool_name"
            );
            assert_eq!(
                classify_tool_category(third_party),
                ToolCategory::Mcp,
                "expected `{third_party}` to classify as ToolCategory::Mcp"
            );
        }
        assert!(!is_ask_user_tool_name("ask_question"));
        assert!(!is_ask_user_tool_name("run_shell"));
    }

    #[test]
    fn apply_runtime_env_sets_session_guardrail_and_strips_control() {
        let mut cmd = blirp_core::process::command("demo");
        apply_runtime_env(
            &mut cmd,
            &[
                ("BLIRP_MCP_CONTROL".to_string(), "1".to_string()),
                ("CUSTOM_KEY".to_string(), "val".to_string()),
            ],
        );
        let envs: std::collections::BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(envs.get("BLIRP_MCP_CONTROL"), Some(&None));
        assert_eq!(
            envs.get("BLIRP_SESSION_ID").and_then(|v| v.as_deref()),
            Some("blirp-harness")
        );
        assert_eq!(
            envs.get("CUSTOM_KEY").and_then(|v| v.as_deref()),
            Some("val")
        );
    }
}
