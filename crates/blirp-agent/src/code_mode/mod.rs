//! Persistent sandboxed JavaScript REPL runtime for blirp Code Mode.
//!
//! Spawns a lightweight persistent Node/Bun worker process per session executing
//! guest scripts inside a restricted `node:vm` sandbox (zero direct `fs`,
//! `child_process`, `process`, or `require` access). Every workspace, shell, or
//! MCP operation routes back over NDJSON RPC to Rust, where blirp runs its real
//! `PolicyEngine`, `ApprovalGate`, hooks, rewind checkpoints, and `ToolRegistry`.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::ir::ToolSpec;
use blirp_core::proc_tree::ProcessTree;
use blirp_core::process;
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

const WORKER_SCRIPT: &str = include_str!("worker.mjs");

/// Result of a single host-side inner tool call executed on behalf of a guest JS script.
#[derive(Debug, Clone)]
pub struct HostToolReply {
    pub ok: bool,
    pub value: JsonValue,
    pub error: Option<String>,
    pub raw_bytes: usize,
    pub duration_ms: u64,
}

impl HostToolReply {
    pub fn ok(value: JsonValue, raw_bytes: usize, duration_ms: u64) -> Self {
        Self {
            ok: true,
            value,
            error: None,
            raw_bytes,
            duration_ms,
        }
    }

    pub fn err(message: impl Into<String>, duration_ms: u64) -> Self {
        Self {
            ok: false,
            value: JsonValue::Null,
            error: Some(message.into()),
            raw_bytes: 0,
            duration_ms,
        }
    }
}

/// Async callback invoked by [`CodeModeRuntime`] whenever guest JS calls a workspace,
/// shell, or `tools.*` helper.
pub type CodeModeHost = Arc<
    dyn Fn(String, JsonValue) -> Pin<Box<dyn Future<Output = HostToolReply> + Send>> + Send + Sync,
>;

/// Recorded inner operation summary returned by the JS worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InnerOpSummary {
    pub tool: String,
    #[serde(default)]
    pub target: String,
    pub ok: bool,
    #[serde(default)]
    pub raw_bytes: usize,
    #[serde(default)]
    pub duration_ms: u64,
}

/// Outcome of one `code_exec` evaluation.
#[derive(Debug, Clone)]
pub struct CodeModeEvalOutcome {
    pub ok: bool,
    pub text: String,
    pub summary: String,
    pub duration_ms: u64,
    pub inner_ops: Vec<InnerOpSummary>,
    pub raw_inner_bytes: usize,
    pub returned_bytes: usize,
}

/// System prompt rules injected when Code Mode is enabled on a session.
pub const CODE_MODE_SYSTEM_RULES: &str = r#"Code Mode is ENABLED. Instead of calling individual file/search/shell tools one turn at a time, use `code_exec` to write concise JavaScript programs that batch, parallelize, and filter workspace operations in a single turn.

Available JS globals inside `code_exec` (ALL workspace/shell helpers are ASYNC - always `await` them!):
- `await glob(pattern)` -> sorted `string[]` of matching relative paths
- `await grep(pattern, subpath?)` -> `{ file, line, text }[]` matches
- `await file(path).text()` / `.lines()` / `.slice(startLine, endLine)` / `.json()` / `.exists()`
- `await read(path, { startLine?, endLine? }?)` -> reads file text
- `await edit(path, oldStr, newStr, { replaceAll? }?)` -> exact search-and-replace edit (creates diff + rewind checkpoint)
- `await write(path, content)` -> creates/overwrites a file (creates diff + rewind checkpoint)
- `await $`cmd ${arg}`` or `await $(cmd)` -> shell command; chain `.cwd(dir)`, `.env(obj)`, `.timeout(ms)`, `.nothrow()`, `.text()`, `.json()`; resolves to `{ stdout, stderr, exitCode }`
- `preview(str, maxChars=4000)` / `print(...args)` / `console.log(...args)` / `await sleep(ms)`
- Built-in safe globals: `Buffer`, `btoa`, `atob`, `TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, `structuredClone`, `crypto`, `performance`, `path`, `process.cwd()`, `process.platform`, and `require('path' | 'url' | 'crypto')` (do NOT call `require('fs')` or `import('node:fs')` — use `read`/`write`/`edit`/`glob`/`grep`/`file`/`$`)
- `await searchTools(query, max)` / `await describeTool(name)` / `await tools.<name>(args)` (calls any built-in or MCP tool, e.g. `tools.spawn_agent`, `tools.update_board`, `tools.mem_search`, `tools.mcp__*`)
- `Promise.all([...])` -> run independent reads/searches/edits/commands concurrently

Example:
```js
const files = await glob('**/*.ts');
const [a, b] = await Promise.all([file('src/a.ts').text(), file('src/b.ts').text()]);
const t = await $`npm test`.nothrow();
({ files, a, b, exitCode: t.exitCode, out: preview(t.stdout, 2000) })
```

Code Mode rules:
1. Batch related operations into ONE `code_exec` call (e.g. explore + read relevant files + parse logs in 1 call; apply edits + run tests in 1-2 calls).
2. NEVER return large raw logs or fixture files verbatim; filter/aggregate in JS and return only the concise computed object.
3. Top-level `await` works, top-level variables persist across `code_exec` calls in this session, and the final expression value is returned automatically."#;

/// Description for the `code_exec` tool shared by `NativeEngine` and `BlirpMcpServer`.
pub fn code_exec_description() -> String {
    "\
Execute a JavaScript snippet in a persistent session REPL to batch, parallelize, and filter workspace operations in one turn instead of calling tools sequentially.
ALL workspace/shell helpers are ASYNC (always use `await`!):
- await glob(pattern): sorted string[] of matching relative file paths
- await grep(pattern, subpath?): { file, line, text }[] matches
- await file(path).text() / .lines() / .slice(startLine, endLine) / .json() / .exists()
- await read(path, { startLine?, endLine? }?): reads file text
- await edit(path, oldStr, newStr, { replaceAll? }?): exact search-and-replace edit in a file
- await write(path, content): creates or overwrites a file
- await $`cmd ${arg}` or await $(cmdStr): shell command; chain .cwd(dir), .env(obj), .timeout(ms), .nothrow(), .text(), .json(); resolves to { stdout, stderr, exitCode }
- preview(str, maxChars=4000) / print(...args) / console.log(...args) / await sleep(ms)
- Built-in safe globals: Buffer, btoa, atob, path, URL, process.cwd(), and require('path'|'url'|'crypto') (no require('fs') or import('node:fs'); use the async helpers above)
- await searchTools(query, max) / await describeTool(name) / await tools.<name>(args)

Example:
const files = await glob('**/*.mjs');
const [a, b] = await Promise.all([file('src/a.mjs').text(), file('src/b.mjs').text()]);
const t = await $`node --test`.nothrow();
({ files, a, b, exitCode: t.exitCode, out: preview(t.stdout, 2000) })

Tips:
- Parse/filter large files locally in JS and return only the concise result.
- Top-level await works, top-level variables persist across calls in this session, and the final expression value is returned automatically."
        .to_string()
}

/// JSON Schema for the `code_exec` tool input.
pub fn code_exec_input_schema() -> JsonValue {
    json!({
        "type": "object",
        "properties": {
            "code": {
                "type": "string",
                "description": "JavaScript code to execute in the persistent workspace REPL. Top-level await and implicit last-expression return are supported."
            },
            "description": {
                "type": "string",
                "description": "Short human-readable summary of what this script does (shown in the UI card header)."
            },
            "timeout_ms": {
                "type": "integer",
                "description": "Optional timeout in milliseconds (default 90000, max 150000)."
            }
        },
        "required": ["code"]
    })
}

/// [`ToolSpec`] for `code_exec` exposed to `NativeEngine`.
pub fn code_exec_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "code_exec".to_string(),
        description: code_exec_description(),
        input_schema: code_exec_input_schema(),
    }
}

/// Locate a usable JS runtime (`node` preferred, `bun` fallback).
pub fn find_js_runtime() -> Option<&'static str> {
    for bin in ["node", "bun"] {
        let ok = process::command(bin)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Some(bin);
        }
    }
    None
}

fn ensure_worker_script_file() -> Result<PathBuf, String> {
    let hash = blake3::hash(WORKER_SCRIPT.as_bytes()).to_hex();
    let short = &hash[..12];
    let path = std::env::temp_dir().join(format!("blirp-code-mode-worker-{short}.mjs"));
    if !path.is_file() {
        std::fs::write(&path, WORKER_SCRIPT)
            .map_err(|e| format!("failed to write code mode worker script: {e}"))?;
    }
    Ok(path)
}

struct WorkerProcess {
    child: Child,
    tree: ProcessTree,
    tree_killed: bool,
    stdin: Arc<Mutex<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
}

impl WorkerProcess {
    async fn spawn(extra_env: &[(String, String)]) -> Result<Self, String> {
        let bin = find_js_runtime().ok_or_else(|| {
            "Code Mode requires Node.js (`node`) or Bun (`bun`) on PATH".to_string()
        })?;
        let script_path = ensure_worker_script_file()?;

        #[allow(unused_mut)]
        let mut std_cmd = process::command(bin);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            std_cmd.process_group(0);
        }
        let mut cmd = tokio::process::Command::from(std_cmd);
        // Isolate the JS worker from host process secrets and disable host-realm
        // `Function(...)` / `eval(...)` code generation on Node.js so guest code
        // inside `node:vm` cannot escape via `constructor.constructor('return process')()`.
        // (`new vm.Script(...)` still works under `--disallow-code-generation-from-strings`.)
        let _ = extra_env;
        cmd.env_clear();
        for keep in [
            "PATH",
            "Path",
            "PATHEXT",
            "SYSTEMROOT",
            "SystemRoot",
            "WINDIR",
            "COMSPEC",
            "TEMP",
            "TMP",
            "TMPDIR",
            "HOME",
            "USERPROFILE",
            "LANG",
            "LC_ALL",
            "TZ",
        ] {
            if let Some(val) = std::env::var_os(keep) {
                cmd.env(keep, val);
            }
        }
        if bin == "node" {
            cmd.arg("--disallow-code-generation-from-strings");
        }
        cmd.arg(&script_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn Code Mode JS worker (`{bin}`): {e}"))?;
        #[cfg(windows)]
        let tree = match child.raw_handle() {
            Some(handle) => ProcessTree::for_process_handle(handle),
            None => ProcessTree::none(),
        };
        #[cfg(unix)]
        let tree = match child.id() {
            Some(pid) => ProcessTree::for_process_group(pid),
            None => ProcessTree::none(),
        };
        #[cfg(not(any(windows, unix)))]
        let tree = ProcessTree::none();

        let Some(stdin) = child.stdin.take() else {
            tree.force_kill();
            let _ = child.kill().await;
            return Err("Code Mode worker missing stdin".to_string());
        };
        let Some(stdout) = child.stdout.take() else {
            tree.force_kill();
            let _ = child.kill().await;
            return Err("Code Mode worker missing stdout".to_string());
        };
        let mut reader = BufReader::new(stdout);

        // Wait for `{ "type": "ready" }` handshake.
        let mut line = String::new();
        let read_res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            reader.read_line(&mut line),
        )
        .await;
        match read_res {
            Ok(Ok(n)) if n > 0 => {
                let v: JsonValue = serde_json::from_str(line.trim()).unwrap_or(JsonValue::Null);
                if v.get("type").and_then(JsonValue::as_str) != Some("ready") {
                    tree.force_kill();
                    let _ = child.kill().await;
                    return Err(format!(
                        "unexpected Code Mode worker handshake: {}",
                        line.trim()
                    ));
                }
            }
            Ok(Ok(_)) => {
                tree.force_kill();
                let _ = child.kill().await;
                return Err("Code Mode worker exited before ready handshake".to_string());
            }
            Ok(Err(e)) => {
                tree.force_kill();
                let _ = child.kill().await;
                return Err(format!("Code Mode worker handshake read failed: {e}"));
            }
            Err(_) => {
                tree.force_kill();
                let _ = child.kill().await;
                return Err("Code Mode worker timed out starting".to_string());
            }
        }

        Ok(Self {
            child,
            tree,
            tree_killed: false,
            stdin: Arc::new(Mutex::new(stdin)),
            stdout: reader,
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn kill(&mut self) {
        if !self.tree_killed {
            self.tree_killed = true;
            self.tree.force_kill();
        }
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        if !self.tree_killed {
            self.tree_killed = true;
            self.tree.force_kill();
        }
    }
}

/// Persistent per-session Code Mode JS runtime.
///
/// Serializes evals on one persistent `node:vm` context while executing inner
/// `Promise.all` host tool calls concurrently.
pub struct CodeModeRuntime {
    worker: Mutex<Option<WorkerProcess>>,
    eval_seq: AtomicU64,
    cwd: Option<PathBuf>,
    extra_env: Vec<(String, String)>,
}

impl std::fmt::Debug for CodeModeRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeModeRuntime")
            .field("eval_seq", &self.eval_seq.load(Ordering::Relaxed))
            .finish()
    }
}

impl Default for CodeModeRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl CodeModeRuntime {
    pub fn new() -> Self {
        Self::with_extra_env(Vec::new())
    }

    pub fn with_extra_env(extra_env: Vec<(String, String)>) -> Self {
        Self {
            worker: Mutex::new(None),
            eval_seq: AtomicU64::new(0),
            cwd: None,
            extra_env,
        }
    }

    pub fn with_cwd_and_extra_env(cwd: PathBuf, extra_env: Vec<(String, String)>) -> Self {
        Self {
            worker: Mutex::new(None),
            eval_seq: AtomicU64::new(0),
            cwd: Some(cwd),
            extra_env,
        }
    }

    pub fn extra_env(&self) -> &[(String, String)] {
        &self.extra_env
    }

    /// Tear down the persistent worker (e.g. on `/clear`, compaction, or session stop).
    pub async fn reset(&self) {
        let mut guard = self.worker.lock().await;
        if let Some(mut proc) = guard.take() {
            proc.kill().await;
        }
    }

    /// Execute one JavaScript snippet inside the session's persistent sandboxed VM.
    pub async fn eval(
        &self,
        code: &str,
        description: Option<&str>,
        timeout_ms: Option<u64>,
        host: CodeModeHost,
        cancel: CancellationToken,
    ) -> CodeModeEvalOutcome {
        let started = Instant::now();
        let eval_id = self.eval_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut guard = self.worker.lock().await;

        let needs_spawn = match guard.as_mut() {
            Some(proc) => !proc.is_alive(),
            None => true,
        };
        if needs_spawn {
            if let Some(mut old) = guard.take() {
                old.kill().await;
            }
            match WorkerProcess::spawn(&self.extra_env).await {
                Ok(proc) => *guard = Some(proc),
                Err(msg) => {
                    let outcome = CodeModeEvalOutcome {
                        ok: false,
                        summary: msg.clone(),
                        text: msg,
                        duration_ms: started.elapsed().as_millis() as u64,
                        inner_ops: Vec::new(),
                        raw_inner_bytes: 0,
                        returned_bytes: 0,
                    };
                    self.log_eval_failure(eval_id, false, &outcome);
                    return outcome;
                }
            }
        }

        // Drop guard: if this future is dropped mid-eval (e.g. an MCP client
        // times out and closes the HTTP stream), kill the worker synchronously
        // so its pending eval_result can never poison the next code_exec call.
        struct ActiveEvalGuard<'a> {
            guard: tokio::sync::MutexGuard<'a, Option<WorkerProcess>>,
            writer_abort: Option<tokio::task::AbortHandle>,
            completed: bool,
        }
        impl Drop for ActiveEvalGuard<'_> {
            fn drop(&mut self) {
                if let Some(handle) = self.writer_abort.take() {
                    handle.abort();
                }
                if !self.completed
                    && let Some(mut dead) = self.guard.take()
                {
                    let _ = dead.child.start_kill();
                    drop(dead);
                }
            }
        }

        let mut active = ActiveEvalGuard {
            guard,
            writer_abort: None,
            completed: false,
        };

        let Some(proc) = active.guard.as_mut() else {
            active.completed = true;
            let msg = "Code Mode worker handle missing after spawn".to_string();
            return CodeModeEvalOutcome {
                ok: false,
                summary: msg.clone(),
                text: msg,
                duration_ms: started.elapsed().as_millis() as u64,
                inner_ops: Vec::new(),
                raw_inner_bytes: 0,
                returned_bytes: 0,
            };
        };
        let eval_cwd = self.cwd.as_deref().or_else(|| {
            self.extra_env
                .iter()
                .find(|(k, _)| k == "BLIRP_WORKSPACE_PATH")
                .map(|(_, v)| Path::new(v))
        });
        let mut req = json!({
            "type": "eval",
            "id": eval_id,
            "code": code,
            "description": description.unwrap_or(""),
            "timeout_ms": timeout_ms.unwrap_or(90_000),
        });
        if let Some(p) = eval_cwd {
            req["cwd"] = JsonValue::String(p.to_string_lossy().into_owned());
        }
        let write_err = {
            let mut stdin = proc.stdin.lock().await;
            let mut line = serde_json::to_string(&req).unwrap_or_default();
            line.push('\n');
            stdin
                .write_all(line.as_bytes())
                .await
                .and(stdin.flush().await)
        };
        if let Err(e) = write_err {
            if let Some(mut dead) = active.guard.take() {
                dead.kill().await;
            }
            let msg = format!("failed to send eval to Code Mode worker: {e}");
            let outcome = CodeModeEvalOutcome {
                ok: false,
                summary: msg.clone(),
                text: msg,
                duration_ms: started.elapsed().as_millis() as u64,
                inner_ops: Vec::new(),
                raw_inner_bytes: 0,
                returned_bytes: 0,
            };
            self.log_eval_failure(eval_id, false, &outcome);
            return outcome;
        }

        // Channel for concurrent host tool replies to be written back to worker stdin.
        let (reply_tx, mut reply_rx) = mpsc::unbounded_channel::<String>();
        let stdin_writer = proc.stdin.clone();
        let writer_task = tokio::spawn(async move {
            while let Some(mut line) = reply_rx.recv().await {
                line.push('\n');
                let mut stdin = stdin_writer.lock().await;
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });
        active.writer_abort = Some(writer_task.abort_handle());

        let mut line = String::new();
        let mut eval_timed_out = false;
        let outcome = loop {
            line.clear();
            let read_step = {
                let Some(proc) = active.guard.as_mut() else {
                    break CodeModeEvalOutcome {
                        ok: false,
                        text: "Code Mode worker handle missing during evaluation".to_string(),
                        summary: "worker missing".to_string(),
                        duration_ms: started.elapsed().as_millis() as u64,
                        inner_ops: Vec::new(),
                        raw_inner_bytes: 0,
                        returned_bytes: 0,
                    };
                };
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        // Kill the worker so any runaway JS or pending inner awaits stop immediately.
                        if let Some(mut dead) = active.guard.take() {
                            dead.kill().await;
                        }
                        break CodeModeEvalOutcome {
                            ok: false,
                            text: "Code Mode script cancelled.".to_string(),
                            summary: "cancelled".to_string(),
                            duration_ms: started.elapsed().as_millis() as u64,
                            inner_ops: Vec::new(),
                            raw_inner_bytes: 0,
                            returned_bytes: 0,
                        };
                    }
                    res = proc.stdout.read_line(&mut line) => res,
                }
            };

            match read_step {
                Ok(0) => {
                    if let Some(mut dead) = active.guard.take() {
                        dead.kill().await;
                    }
                    let msg = "Code Mode worker exited unexpectedly during evaluation".to_string();
                    break CodeModeEvalOutcome {
                        ok: false,
                        summary: msg.clone(),
                        text: msg,
                        duration_ms: started.elapsed().as_millis() as u64,
                        inner_ops: Vec::new(),
                        raw_inner_bytes: 0,
                        returned_bytes: 0,
                    };
                }
                Ok(_) => {
                    let Ok(msg) = serde_json::from_str::<JsonValue>(line.trim()) else {
                        continue;
                    };
                    match msg.get("type").and_then(JsonValue::as_str) {
                        Some("tool_call") => {
                            let call_id = msg.get("id").and_then(JsonValue::as_u64).unwrap_or(0);
                            let tool = msg
                                .get("tool")
                                .and_then(JsonValue::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let args = msg.get("args").cloned().unwrap_or_else(|| json!({}));
                            let host_cb = host.clone();
                            let tx = reply_tx.clone();
                            tokio::spawn(async move {
                                let reply = (host_cb)(tool, args).await;
                                let payload = json!({
                                    "type": "tool_result",
                                    "id": call_id,
                                    "ok": reply.ok,
                                    "value": reply.value,
                                    "error": reply.error,
                                    "raw_bytes": reply.raw_bytes,
                                    "duration_ms": reply.duration_ms,
                                });
                                let _ = tx.send(payload.to_string());
                            });
                        }
                        Some("eval_result") => {
                            // Never accept a stale eval_result from an earlier eval.
                            if msg.get("id").and_then(JsonValue::as_u64) != Some(eval_id) {
                                continue;
                            }
                            let ok = msg.get("ok").and_then(JsonValue::as_bool).unwrap_or(false);
                            let timed_out = msg
                                .get("timed_out")
                                .and_then(JsonValue::as_bool)
                                .unwrap_or(false);
                            let text = msg
                                .get("text")
                                .and_then(JsonValue::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let duration_ms = msg
                                .get("duration_ms")
                                .and_then(JsonValue::as_u64)
                                .unwrap_or_else(|| started.elapsed().as_millis() as u64);
                            let raw_inner_bytes =
                                msg.get("raw_inner_bytes")
                                    .and_then(JsonValue::as_u64)
                                    .unwrap_or(0) as usize;
                            let returned_bytes = msg
                                .get("returned_bytes")
                                .and_then(JsonValue::as_u64)
                                .unwrap_or(text.len() as u64)
                                as usize;
                            let inner_ops: Vec<InnerOpSummary> = msg
                                .get("inner_ops")
                                .and_then(|v| serde_json::from_value(v.clone()).ok())
                                .unwrap_or_default();
                            let summary = format_eval_summary(
                                ok,
                                inner_ops.len(),
                                raw_inner_bytes,
                                returned_bytes,
                                &inner_ops,
                            );
                            eval_timed_out = timed_out;
                            if timed_out {
                                // A timed-out JS promise can keep running in the worker
                                // with orphaned host awaits; restart a clean worker next call.
                                if let Some(mut dead) = active.guard.take() {
                                    dead.kill().await;
                                }
                            } else {
                                active.completed = true;
                            }
                            break CodeModeEvalOutcome {
                                ok,
                                text,
                                summary,
                                duration_ms,
                                inner_ops,
                                raw_inner_bytes,
                                returned_bytes,
                            };
                        }
                        _ => {}
                    }
                }
                Err(e) => {
                    if let Some(mut dead) = active.guard.take() {
                        dead.kill().await;
                    }
                    let msg = format!("Code Mode worker read error: {e}");
                    break CodeModeEvalOutcome {
                        ok: false,
                        summary: msg.clone(),
                        text: msg,
                        duration_ms: started.elapsed().as_millis() as u64,
                        inner_ops: Vec::new(),
                        raw_inner_bytes: 0,
                        returned_bytes: 0,
                    };
                }
            }
        };

        drop(reply_tx);
        drop(active);
        if !outcome.ok || eval_timed_out {
            self.log_eval_failure(eval_id, eval_timed_out, &outcome);
        }
        outcome
    }

    /// Surface failed / timed-out `code_exec` evals in `blirpd.*.log` at WARN.
    fn log_eval_failure(&self, eval_id: u64, timed_out: bool, outcome: &CodeModeEvalOutcome) {
        let session_id = self
            .extra_env
            .iter()
            .find(|(k, _)| k == "BLIRP_SESSION_ID")
            .map_or("unknown", |(_, v)| v.as_str());
        let error: String = outcome.text.chars().take(500).collect();
        tracing::warn!(
            session_id = %session_id,
            eval_id,
            timed_out,
            duration_ms = outcome.duration_ms,
            inner_ops = outcome.inner_ops.len(),
            error = %error,
            "code_exec failed"
        );
    }
}

fn format_eval_summary(
    ok: bool,
    op_count: usize,
    raw_bytes: usize,
    ret_bytes: usize,
    ops: &[InnerOpSummary],
) -> String {
    let mut parts = Vec::new();
    if op_count > 0 {
        // Summarize compact tool breakdown (e.g. "14 ops · 42.3KB->12.6KB")
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for op in ops {
            let short = match op.tool.as_str() {
                "read_file_raw" | "read_file" => "read",
                "edit_file" => "edit",
                "write_file" => "write",
                "run_shell" => "shell",
                "glob_list" | "glob" => "glob",
                "grep_matches" | "grep" => "grep",
                other => other,
            };
            *counts.entry(short).or_insert(0) += 1;
        }
        parts.push(format!(
            "{op_count} {}",
            if op_count == 1 { "op" } else { "ops" }
        ));
        if raw_bytes >= 1024 && ret_bytes > 0 && raw_bytes > ret_bytes {
            let ratio = raw_bytes as f64 / ret_bytes as f64;
            if ratio >= 1.3 {
                parts.push(format!("{ratio:.1}x compressed"));
            }
        }
    } else if ok {
        parts.push("0 ops (in-memory)".to_string());
    }
    if !ok {
        parts.push("failed".to_string());
    }
    parts.join(" · ")
}

/// Check whether `target` is allowed for read-only Code Mode file access (`cwd`,
/// `blirp_home`, or user-level agent/skill config directories).
pub fn is_readable_path(target: &Path, cwd: &Path, blirp_home: &Path) -> bool {
    let canon_target = dunce::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let canon_cwd = dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if canon_target.starts_with(&canon_cwd) {
        return true;
    }
    let canon_home = dunce::canonicalize(blirp_home).unwrap_or_else(|_| blirp_home.to_path_buf());
    if canon_target.starts_with(&canon_home) {
        return true;
    }
    // Allow reading user-global skills/instructions (`.claude`, `.agents`, `.gemini`, `.blirp`)
    if let Ok(user_home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        let uh = PathBuf::from(user_home);
        for sub in [".blirp", ".claude", ".agents", ".gemini", ".codex"] {
            let allowed = uh.join(sub);
            let canon_allowed = dunce::canonicalize(&allowed).unwrap_or(allowed);
            if canon_target.starts_with(&canon_allowed) {
                return true;
            }
        }
    }
    false
}

/// Resolve a relative or absolute path against `cwd`.
pub fn resolve_workspace_path(cwd: &Path, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must be a non-empty string".to_string());
    }
    let p = PathBuf::from(trimmed);
    if p.is_absolute() {
        Ok(p)
    } else {
        Ok(cwd.join(p))
    }
}

/// Compute a helpful closest-line diagnostic when `edit()` cannot find `old_str`.
pub fn closest_line_hint(content: &str, old_str: &str) -> String {
    let target_first = old_str.lines().next().unwrap_or("").trim();
    if target_first.is_empty() {
        return String::new();
    }
    let mut best_line: Option<(usize, &str, f64)> = None;
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let common = trimmed
            .chars()
            .zip(target_first.chars())
            .filter(|(a, b)| a == b)
            .count();
        let denom = trimmed.chars().count().max(target_first.chars().count());
        let score = if denom > 0 {
            common as f64 / denom as f64
        } else {
            0.0
        };
        if score > 0.35 && best_line.is_none_or(|(_, _, s)| score > s) {
            best_line = Some((idx + 1, line, score));
        }
    }
    if let Some((ln, text, _)) = best_line {
        let snippet: String = text.chars().take(120).collect();
        format!(" (closest line {ln}: {snippet:?})")
    } else {
        String::new()
    }
}

/// Built-in helper to execute the read-only primitives (`read_file_raw`, `file_exists`,
/// `glob_list`, `grep_matches`) directly in Rust with workspace + skill-dir read safety.
pub fn run_readonly_helper(
    cwd: &Path,
    blirp_home: &Path,
    tool: &str,
    args: &JsonValue,
) -> Option<HostToolReply> {
    let started = Instant::now();
    match tool {
        "read_file_raw" => {
            let raw_path = args.get("path").and_then(JsonValue::as_str).unwrap_or("");
            let path = match resolve_workspace_path(cwd, raw_path) {
                Ok(p) => p,
                Err(e) => return Some(HostToolReply::err(e, started.elapsed().as_millis() as u64)),
            };
            if !is_readable_path(&path, cwd, blirp_home) {
                return Some(HostToolReply::err(
                    format!("path escapes allowed read scope: {raw_path}"),
                    started.elapsed().as_millis() as u64,
                ));
            }
            if path.is_dir() {
                return Some(HostToolReply::err(
                    format!(
                        "read({raw_path}) failed: '{raw_path}' is a directory; use glob('{raw_path}/**') to list files"
                    ),
                    started.elapsed().as_millis() as u64,
                ));
            }
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let bytes = text.len();
                    Some(HostToolReply::ok(
                        JsonValue::String(text),
                        bytes,
                        started.elapsed().as_millis() as u64,
                    ))
                }
                Err(e) => Some(HostToolReply::err(
                    format!("read({raw_path}) failed: {e}"),
                    started.elapsed().as_millis() as u64,
                )),
            }
        }
        "file_exists" => {
            let raw_path = args.get("path").and_then(JsonValue::as_str).unwrap_or("");
            let exists = resolve_workspace_path(cwd, raw_path)
                .ok()
                .filter(|p| is_readable_path(p, cwd, blirp_home))
                .is_some_and(|p| p.exists());
            Some(HostToolReply::ok(
                JsonValue::Bool(exists),
                5,
                started.elapsed().as_millis() as u64,
            ))
        }
        "glob_list" => {
            let pattern = args
                .get("pattern")
                .and_then(JsonValue::as_str)
                .unwrap_or("**/*");
            let glob_rx = glob_pattern_to_regex(pattern);
            let mut matched = Vec::new();
            let walker = ignore::WalkBuilder::new(cwd)
                .hidden(false)
                .git_ignore(true)
                .filter_entry(|e| {
                    let name = e.file_name().to_string_lossy();
                    name != ".git" && name != "node_modules" && name != "target"
                })
                .build();
            for entry in walker.flatten() {
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                if let Ok(rel) = entry.path().strip_prefix(cwd) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    if glob_rx.as_ref().is_none_or(|rx| rx.is_match(&rel_str)) {
                        matched.push(rel_str);
                    }
                }
            }
            matched.sort();
            let val = json!(matched);
            let bytes = val.to_string().len();
            Some(HostToolReply::ok(
                val,
                bytes,
                started.elapsed().as_millis() as u64,
            ))
        }
        "grep_matches" => {
            let pat = args
                .get("pattern")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let sub = args.get("path").and_then(JsonValue::as_str).unwrap_or(".");
            let rx = match regex::RegexBuilder::new(pat).case_insensitive(true).build() {
                Ok(r) => r,
                Err(e) => {
                    return Some(HostToolReply::err(
                        format!("invalid grep regex `{pat}`: {e}"),
                        started.elapsed().as_millis() as u64,
                    ));
                }
            };
            let root = match resolve_workspace_path(cwd, sub) {
                Ok(p) => p,
                Err(e) => return Some(HostToolReply::err(e, started.elapsed().as_millis() as u64)),
            };
            if !is_readable_path(&root, cwd, blirp_home) {
                return Some(HostToolReply::err(
                    format!("grep path escapes allowed read scope: {sub}"),
                    started.elapsed().as_millis() as u64,
                ));
            }
            let mut hits = Vec::new();
            let mut raw_bytes = 0usize;
            let files: Vec<PathBuf> = if root.is_file() {
                vec![root]
            } else {
                ignore::WalkBuilder::new(&root)
                    .hidden(false)
                    .git_ignore(true)
                    .filter_entry(|e| {
                        let name = e.file_name().to_string_lossy();
                        name != ".git" && name != "node_modules" && name != "target"
                    })
                    .build()
                    .flatten()
                    .filter(|e| e.file_type().is_some_and(|ft| ft.is_file()))
                    .map(|e| e.into_path())
                    .collect()
            };
            for f in files {
                let Ok(text) = std::fs::read_to_string(&f) else {
                    continue;
                };
                raw_bytes = raw_bytes.saturating_add(text.len());
                let rel = f
                    .strip_prefix(cwd)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| f.to_string_lossy().replace('\\', "/"));
                for (i, line) in text.lines().enumerate() {
                    if rx.is_match(line) {
                        hits.push(json!({
                            "file": rel,
                            "line": i + 1,
                            "text": line,
                        }));
                        if hits.len() >= 500 {
                            break;
                        }
                    }
                }
                if hits.len() >= 500 {
                    break;
                }
            }
            Some(HostToolReply::ok(
                json!(hits),
                raw_bytes,
                started.elapsed().as_millis() as u64,
            ))
        }
        _ => None,
    }
}

fn glob_pattern_to_regex(pattern: &str) -> Option<regex::Regex> {
    let norm = pattern.replace('\\', "/");
    let chars: Vec<char> = norm.chars().collect();
    let mut rx = String::from("^");
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            if i + 2 < chars.len() && chars[i + 2] == '/' {
                rx.push_str("(?:.*/)?");
                i += 3;
            } else {
                rx.push_str(".*");
                i += 2;
            }
        } else if ch == '*' {
            rx.push_str("[^/]*");
            i += 1;
        } else if ch == '?' {
            rx.push_str("[^/]");
            i += 1;
        } else if ".+^$()|[]{}".contains(ch) {
            rx.push('\\');
            rx.push(ch);
            i += 1;
        } else {
            rx.push(ch);
            i += 1;
        }
    }
    rx.push('$');
    regex::RegexBuilder::new(&rx)
        .case_insensitive(true)
        .build()
        .ok()
}

/// Shared configuration for building a [`CodeModeHost`] backed by blirp's real
/// `PolicyEngine`, `ApprovalGate`, hooks, and `ToolRegistry`.
pub struct CodeModeHostConfig {
    pub cwd: PathBuf,
    pub blirp_home: PathBuf,
    pub session_id: String,
    pub project_id: String,
    pub turn_id: String,
    pub turn_seq: i64,
    pub permission_mode: blirp_core::model::PermissionMode,
    pub allow_rules: Vec<String>,
    pub deny_rules: Vec<String>,
    pub hooks: Vec<blirp_core::config::HarnessHookConfig>,
    pub allowed_tools: Option<Vec<String>>,
    pub specs: Arc<Vec<ToolSpec>>,
    pub registry: crate::tools::ToolRegistry,
    pub policy: crate::policy::PolicyEngine,
    pub store: Arc<blirp_core::store::Store>,
    pub http: reqwest::Client,
    pub gate: Arc<crate::policy::ApprovalGate>,
    pub tx: mpsc::UnboundedSender<blirp_core::model::HarnessEvent>,
    pub cancel: CancellationToken,
    pub subagent_spawner: Option<crate::tools::SubagentSpawner>,
    pub external_shell: Option<crate::runtimes::ExternalShellCallback>,
    pub register_bg_shell_cancel: Option<crate::tools::BackgroundShellRegistrar>,
    pub extra_env: Vec<(String, String)>,
}

fn merge_shell_env(
    base: &[(String, String)],
    override_env: Option<&JsonValue>,
) -> Vec<(String, String)> {
    let mut merged = base.to_vec();
    if let Some(JsonValue::Object(map)) = override_env {
        for (k, v) in map {
            let Some(val) = v.as_str() else {
                continue;
            };
            if k.is_empty()
                || k.contains('=')
                || k.contains('\0')
                || val.contains('\0')
                || k.as_bytes()
                    .get(..6)
                    .is_some_and(|p| p.eq_ignore_ascii_case(b"BLIRP_"))
            {
                continue;
            }
            #[cfg(windows)]
            merged.retain(|(existing_k, _)| !existing_k.eq_ignore_ascii_case(k));
            #[cfg(not(windows))]
            merged.retain(|(existing_k, _)| existing_k != k);
            merged.push((k.clone(), val.to_string()));
        }
    }
    merged
}

async fn run_code_mode_shell(
    cmd_str: &str,
    run_cwd: &Path,
    extra_env: &[(String, String)],
    timeout_ms: Option<u64>,
    cancel: &CancellationToken,
    started: Instant,
) -> HostToolReply {
    let mut cmd = crate::tools::shell::build_shell_command(cmd_str, run_cwd, extra_env);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return HostToolReply::err(
                format!("failed to run shell command: {e}"),
                started.elapsed().as_millis() as u64,
            );
        }
    };

    #[cfg(windows)]
    let tree = match child.raw_handle() {
        Some(handle) => blirp_core::proc_tree::ProcessTree::for_process_handle(handle),
        None => blirp_core::proc_tree::ProcessTree::none(),
    };
    #[cfg(unix)]
    let tree = match child.id() {
        Some(pid) => blirp_core::proc_tree::ProcessTree::for_process_group(pid),
        None => blirp_core::proc_tree::ProcessTree::none(),
    };
    #[cfg(not(any(windows, unix)))]
    let tree = blirp_core::proc_tree::ProcessTree::none();

    let stdout_task = child.stdout.take().map(|mut reader| {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf).await;
            buf
        })
    });
    let stderr_task = child.stderr.take().map(|mut reader| {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf).await;
            buf
        })
    });

    let clamped_timeout_ms = timeout_ms.map(|ms| ms.clamp(1_000, 150_000));
    let wait_res = tokio::select! {
        _ = cancel.cancelled() => {
            tree.force_kill();
            let _ = child.start_kill();
            let _ = child.wait().await;
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            return HostToolReply::err("cancelled", started.elapsed().as_millis() as u64);
        }
        _ = async {
            match clamped_timeout_ms {
                Some(ms) => tokio::time::sleep(std::time::Duration::from_millis(ms)).await,
                None => std::future::pending::<()>().await,
            }
        } => {
            tree.force_kill();
            let _ = child.start_kill();
            let _ = child.wait().await;
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            let ms = clamped_timeout_ms.unwrap_or(0);
            return HostToolReply::err(
                format!("shell command timed out after {ms}ms"),
                started.elapsed().as_millis() as u64,
            );
        }
        status = child.wait() => status,
    };

    let stdout_bytes = match stdout_task {
        Some(t) => tokio::time::timeout(std::time::Duration::from_secs(2), t)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let stderr_bytes = match stderr_task {
        Some(t) => tokio::time::timeout(std::time::Duration::from_secs(2), t)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => Vec::new(),
    };

    let ms = started.elapsed().as_millis() as u64;
    match wait_res {
        Ok(status) => {
            let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
            let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
            let exit_code = status.code().unwrap_or(-1);
            let raw_bytes = stdout.len() + stderr.len();
            let val = json!({
                "stdout": stdout,
                "stderr": stderr,
                "exitCode": exit_code,
            });
            if exit_code == 0 {
                HostToolReply::ok(val, raw_bytes, ms)
            } else {
                HostToolReply {
                    ok: false,
                    value: val,
                    error: Some(format!("command exited with code {exit_code}")),
                    raw_bytes,
                    duration_ms: ms,
                }
            }
        }
        Err(e) => HostToolReply::err(format!("failed to run shell command: {e}"), ms),
    }
}

/// Build the unified [`CodeModeHost`] callback shared by `NativeEngine` and
/// `BlirpMcpServer` runtime turns.
pub fn build_code_mode_host(cfg: CodeModeHostConfig) -> CodeModeHost {
    let cfg = Arc::new(cfg);
    Arc::new(move |tool_name, tool_args| {
        let cfg = cfg.clone();
        Box::pin(async move {
            let started = Instant::now();

            // 1. Read-only workspace + skill helpers
            if matches!(
                tool_name.as_str(),
                "read_file_raw" | "file_exists" | "glob_list" | "grep_matches"
            ) {
                let cwd_b = cfg.cwd.clone();
                let home_b = cfg.blirp_home.clone();
                let tn = tool_name.clone();
                let ta = tool_args.clone();
                return tokio::task::spawn_blocking(move || {
                    run_readonly_helper(&cwd_b, &home_b, &tn, &ta).unwrap_or_else(|| {
                        HostToolReply::err(format!("unsupported readonly helper: {tn}"), 0)
                    })
                })
                .await
                .unwrap_or_else(|e| {
                    HostToolReply::err(
                        format!("readonly helper failed: {e}"),
                        started.elapsed().as_millis() as u64,
                    )
                });
            }

            // 2. Dynamic tool catalog discovery
            if tool_name == "search_tools" {
                let q = tool_args
                    .get("query")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let max = tool_args
                    .get("max")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(8) as usize;
                let terms: Vec<&str> = q.split_whitespace().collect();
                let mut scored: Vec<(usize, JsonValue)> = cfg
                    .specs
                    .iter()
                    .filter_map(|sp| {
                        let hay = format!("{} {}", sp.name, sp.description).to_ascii_lowercase();
                        let score = if terms.is_empty() {
                            1
                        } else {
                            terms.iter().filter(|t| hay.contains(**t)).count()
                        };
                        (score > 0).then(|| {
                            (
                                score,
                                json!({
                                    "name": sp.name,
                                    "description": sp.description.chars().take(180).collect::<String>(),
                                }),
                            )
                        })
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.cmp(&a.0));
                let list: Vec<JsonValue> = scored.into_iter().take(max).map(|(_, v)| v).collect();
                let val = json!(list);
                let bytes = val.to_string().len();
                return HostToolReply::ok(val, bytes, started.elapsed().as_millis() as u64);
            }

            if tool_name == "describe_tool" {
                let target = tool_args
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                let val = cfg
                    .specs
                    .iter()
                    .find(|s| s.name == target)
                    .map(|s| {
                        json!({
                            "name": s.name,
                            "description": s.description,
                            "input_schema": s.input_schema,
                        })
                    })
                    .unwrap_or(JsonValue::Null);
                let bytes = val.to_string().len();
                return HostToolReply::ok(val, bytes, started.elapsed().as_millis() as u64);
            }

            // 3. Resolve actual tool name + arguments
            let (actual_name, actual_args) = if tool_name == "invoke_tool" {
                let n = tool_args
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                let a = tool_args
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                (n, a)
            } else {
                (tool_name.clone(), tool_args.clone())
            };

            if let Some(ref allowed) = cfg.allowed_tools
                && !allowed.iter().any(|a| a == &actual_name)
            {
                return HostToolReply::err(
                    format!("tool `{actual_name}` is not allowed"),
                    started.elapsed().as_millis() as u64,
                );
            }

            // 4. Policy + interactive approval check
            let category = crate::tools::ToolRegistry::category(&actual_name);
            let target_path = crate::tools::ToolRegistry::target_path(&actual_name, &actual_args);
            let command = if actual_name == "run_shell" {
                actual_args.get("command").and_then(JsonValue::as_str)
            } else {
                None
            };
            let decision = cfg.policy.evaluate_with_rules(
                &cfg.store,
                &crate::policy::PolicyCheck {
                    mode: cfg.permission_mode,
                    tool: &actual_name,
                    category,
                    target_path: target_path.as_deref(),
                    command,
                    cwd: &cfg.cwd,
                    project_id: &cfg.project_id,
                    session_id: &cfg.session_id,
                },
                &cfg.allow_rules,
                &cfg.deny_rules,
            );
            let sub_call_id = format!("repl_{}", blirp_core::new_id());
            match decision {
                crate::policy::PolicyDecision::Allow => {}
                crate::policy::PolicyDecision::Deny { reason } => {
                    return HostToolReply::err(reason, started.elapsed().as_millis() as u64);
                }
                crate::policy::PolicyDecision::Prompt { risk, reason } => {
                    let hard_guard = crate::policy::is_hard_guard_reason(&reason);
                    let cmd_or_path =
                        crate::tools::ToolRegistry::command_preview(&actual_name, &actual_args);
                    let request_id = blirp_core::new_id();
                    let approval = blirp_core::model::PendingApproval {
                        request_id: request_id.clone(),
                        call_id: sub_call_id.clone(),
                        tool: actual_name.clone(),
                        summary: reason,
                        command_or_path: cmd_or_path.clone(),
                        risk,
                        created_at: blirp_core::now_ms(),
                        questions: Vec::new(),
                        session_id: Some(cfg.session_id.clone()),
                    };
                    let rx = cfg.gate.register(approval.clone());
                    let _ = cfg
                        .tx
                        .send(blirp_core::model::HarnessEvent::ApprovalRequested { approval });
                    let resolved = tokio::select! {
                        _ = cfg.cancel.cancelled() => {
                            cfg.gate.resolve(
                                &request_id,
                                blirp_core::model::ApprovalDecision::Deny,
                                Some("Turn cancelled".into()),
                            );
                            (blirp_core::model::ApprovalDecision::Deny, Some("Turn cancelled".into()))
                        }
                        res = rx => res.unwrap_or((
                            blirp_core::model::ApprovalDecision::Deny,
                            Some("Approval channel closed".into()),
                        )),
                    };
                    let _ = cfg
                        .tx
                        .send(blirp_core::model::HarnessEvent::ApprovalResolved {
                            request_id,
                            decision: resolved.0,
                        });
                    match resolved.0 {
                        blirp_core::model::ApprovalDecision::AllowOnce
                        | blirp_core::model::ApprovalDecision::AllowSession
                        | blirp_core::model::ApprovalDecision::AllowProject => {
                            if !hard_guard {
                                crate::policy::PolicyEngine::record_allow(
                                    &cfg.store,
                                    resolved.0,
                                    &cfg.project_id,
                                    &cfg.session_id,
                                    &actual_name,
                                    cmd_or_path.as_deref(),
                                );
                            }
                        }
                        blirp_core::model::ApprovalDecision::Deny => {
                            let msg = resolved
                                .1
                                .filter(|m| !m.trim().is_empty())
                                .unwrap_or_else(|| "User denied tool execution.".into());
                            return HostToolReply::err(msg, started.elapsed().as_millis() as u64);
                        }
                    }
                }
            }

            // 5. PreToolUse hooks
            let final_args = if !cfg.hooks.is_empty() {
                let pre = crate::hooks::run_hooks_detailed(
                    &cfg.hooks,
                    blirp_core::config::HookEvent::PreToolUse,
                    Some(&actual_name),
                    &cfg.cwd,
                    json!({
                        "session_id": cfg.session_id,
                        "turn_id": cfg.turn_id,
                        "call_id": sub_call_id,
                        "tool": actual_name,
                        "arguments": actual_args,
                    }),
                )
                .await;
                for rec in pre.records {
                    let _ = cfg.tx.send(rec.into_harness_event());
                }
                if let crate::hooks::HookOutcome::Block(reason) = pre.outcome {
                    return HostToolReply::err(reason, started.elapsed().as_millis() as u64);
                }
                pre.updated_input.unwrap_or(actual_args)
            } else {
                actual_args
            };

            // 6. Shell execution returning structured `{ stdout, stderr, exitCode }`
            if actual_name == "run_shell" {
                let cmd_str = final_args
                    .get("command")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                let run_cwd = final_args
                    .get("cwd")
                    .and_then(JsonValue::as_str)
                    .and_then(|d| resolve_workspace_path(&cfg.cwd, d).ok())
                    .unwrap_or_else(|| cfg.cwd.clone());
                let merged_env = merge_shell_env(&cfg.extra_env, final_args.get("env"));
                let cmd_timeout_ms = final_args.get("timeout_ms").and_then(JsonValue::as_u64);
                return run_code_mode_shell(
                    &cmd_str,
                    &run_cwd,
                    &merged_env,
                    cmd_timeout_ms,
                    &cfg.cancel,
                    started,
                )
                .await;
            }

            // 7. Execute via ToolRegistry (emits real FileDiff + rewind checkpoints!)
            let ctx = crate::tools::ToolContext {
                session_id: cfg.session_id.clone(),
                project_id: cfg.project_id.clone(),
                turn_id: cfg.turn_id.clone(),
                call_id: sub_call_id,
                cwd: cfg.cwd.clone(),
                blirp_home: cfg.blirp_home.clone(),
                turn_seq: cfg.turn_seq,
                store: cfg.store.clone(),
                tx: cfg.tx.clone(),
                cancel: cfg.cancel.clone(),
                subagent_spawner: cfg.subagent_spawner.clone(),
                external_shell: cfg.external_shell.clone(),
                register_bg_shell_cancel: cfg.register_bg_shell_cancel.clone(),
                http: cfg.http.clone(),
                gate: Some(cfg.gate.clone()),
                extra_env: cfg.extra_env.clone(),
            };
            let out = cfg.registry.execute(&ctx, &actual_name, &final_args).await;
            let ms = started.elapsed().as_millis() as u64;
            let raw_bytes = out.content.len();
            if out.is_error {
                HostToolReply::err(out.content, ms)
            } else {
                HostToolReply::ok(JsonValue::String(out.content), raw_bytes, ms)
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn code_mode_runtime_executes_async_persists_state_and_sandboxes_globals() {
        if find_js_runtime().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        let home = dir.path().join(".blirp");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(cwd.join("a.txt"), "hello world\nline two\n").unwrap();
        std::fs::write(cwd.join("b.txt"), "second file\n").unwrap();

        let runtime = CodeModeRuntime::new();
        let cwd_c = cwd.clone();
        let home_c = home.clone();
        let host: CodeModeHost = Arc::new(move |tool, args| {
            let cwd = cwd_c.clone();
            let home = home_c.clone();
            Box::pin(async move {
                if let Some(reply) = run_readonly_helper(&cwd, &home, &tool, &args) {
                    return reply;
                }
                HostToolReply::err(format!("unexpected tool: {tool}"), 0)
            })
        });

        // Eval 1: parallel Promise.all + glob + file + set persistent variable
        let out1 = runtime
            .eval(
                r#"
const files = await glob('*.txt');
const [a, b] = await Promise.all([file('a.txt').text(), file('b.txt').text()]);
const savedTag = 'persisted-42';
({ files, aLines: a.trim().split('\n').length, bTrim: b.trim() })
"#,
                Some("Read txt files"),
                Some(15_000),
                host.clone(),
                CancellationToken::new(),
            )
            .await;
        assert!(out1.ok, "eval 1 failed: {}", out1.text);
        let v1: JsonValue = serde_json::from_str(&out1.text).expect("json result");
        assert_eq!(v1["files"], json!(["a.txt", "b.txt"]));
        assert_eq!(v1["aLines"], json!(2));
        assert_eq!(v1["bTrim"], json!("second file"));
        assert_eq!(out1.inner_ops.len(), 3);

        // Eval 2: verify persistent variable across evals AND hardened sandbox guarantees
        let out2 = runtime
            .eval(
                r#"
const hasUnsafeProcess =
  typeof process.exit !== 'undefined' ||
  typeof process.kill !== 'undefined' ||
  Object.keys(process.env).length > 0;
let fsBlocked = false;
try { require('fs'); } catch { fsBlocked = true; }
let cpBlocked = false;
try { require('child_process'); } catch { cpBlocked = true; }
({ savedTag, hasUnsafeProcess, fsBlocked, cpBlocked })
"#,
                Some("Check persistence and sandbox"),
                Some(15_000),
                host,
                CancellationToken::new(),
            )
            .await;
        assert!(out2.ok, "eval 2 failed: {}", out2.text);
        let v2: JsonValue = serde_json::from_str(&out2.text).expect("json result");
        assert_eq!(v2["savedTag"], json!("persisted-42"));
        assert_eq!(v2["hasUnsafeProcess"], json!(false));
        assert_eq!(v2["fsBlocked"], json!(true));
        assert_eq!(v2["cpBlocked"], json!(true));

        runtime.reset().await;
    }

    #[tokio::test]
    async fn code_mode_shell_handles_quoted_arguments_with_spaces_cross_platform() {
        if find_js_runtime().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        let sub = cwd.join("dir with spaces");
        std::fs::create_dir_all(&sub).unwrap();
        let file_with_spaces = sub.join("my file.txt");
        std::fs::write(&file_with_spaces, "quoted ok").unwrap();

        let runtime = CodeModeRuntime::new();
        let cwd_c = cwd.clone();
        let cancel = CancellationToken::new();
        let cancel_c = cancel.clone();
        let host: CodeModeHost = Arc::new(move |tool, args| {
            let cwd = cwd_c.clone();
            let cancel = cancel_c.clone();
            Box::pin(async move {
                let started = Instant::now();
                if tool == "run_shell" {
                    let cmd_str = args
                        .get("command")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                        .to_string();
                    let run_cwd = args
                        .get("cwd")
                        .and_then(JsonValue::as_str)
                        .and_then(|d| resolve_workspace_path(&cwd, d).ok())
                        .unwrap_or_else(|| cwd.clone());
                    return run_code_mode_shell(&cmd_str, &run_cwd, &[], None, &cancel, started)
                        .await;
                }
                HostToolReply::err(format!("unexpected tool: {tool}"), 0)
            })
        });

        let out = runtime
            .eval(
                r#"
const arg = "hello world $literal";
const echoed = (await $`echo ${arg}`.text()).trim();
const pathArg = "dir with spaces/my file.txt";
const pathEcho = (await $`echo ${pathArg}`.text()).trim();
const metaArg = "a,b%c@d";
const metaEcho = (await $`echo ${metaArg}`.text()).trim();
({ echoed, pathEcho, metaEcho })
"#,
                Some("Test quoted shell args"),
                Some(15_000),
                host,
                cancel,
            )
            .await;
        assert!(out.ok, "shell eval failed: {}", out.text);
        let v: JsonValue = serde_json::from_str(&out.text).expect("json result");
        assert_eq!(v["echoed"], json!("hello world $literal"));
        assert_eq!(v["pathEcho"], json!("dir with spaces/my file.txt"));
        assert_eq!(v["metaEcho"], json!("a,b%c@d"));

        runtime.reset().await;
    }

    #[tokio::test]
    async fn dropped_eval_kills_worker_and_next_eval_succeeds_cleanly() {
        if find_js_runtime().is_none() {
            return;
        }
        let runtime = Arc::new(CodeModeRuntime::new());
        let host: CodeModeHost =
            Arc::new(|tool, _| Box::pin(async move { HostToolReply::err(tool, 0) }));
        let cancel = CancellationToken::new();

        // Simulate an MCP client timing out and dropping the eval future mid-flight.
        let rt1 = runtime.clone();
        let host1 = host.clone();
        let cancel1 = cancel.clone();
        let res = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            rt1.eval(
                "await sleep(4000); 'late'",
                Some("slow"),
                Some(5_000),
                host1,
                cancel1,
            ),
        )
        .await;
        assert!(res.is_err(), "first eval should be dropped by timeout");

        // The next eval must spawn a clean worker and not read the dropped eval's stale result.
        let out = runtime
            .eval("1 + 1", Some("fast"), Some(10_000), host, cancel)
            .await;
        assert!(out.ok, "follow-up eval failed: {}", out.text);
        assert_eq!(out.text.trim(), "2");

        runtime.reset().await;
    }

    #[tokio::test]
    async fn timed_out_eval_resets_worker_so_next_eval_is_clean() {
        if find_js_runtime().is_none() {
            return;
        }
        let runtime = CodeModeRuntime::new();
        let host: CodeModeHost =
            Arc::new(|tool, _| Box::pin(async move { HostToolReply::err(tool, 0) }));
        let cancel = CancellationToken::new();

        let timed = runtime
            .eval(
                "await sleep(15000); 'never'",
                Some("hang"),
                Some(5_000),
                host.clone(),
                cancel.clone(),
            )
            .await;
        assert!(!timed.ok);
        assert!(
            timed.text.contains("timed out"),
            "expected timeout error, got: {}",
            timed.text
        );

        let next = runtime
            .eval("2 + 3", Some("after-timeout"), Some(10_000), host, cancel)
            .await;
        assert!(next.ok, "eval after timeout failed: {}", next.text);
        assert_eq!(next.text.trim(), "5");

        runtime.reset().await;
    }

    #[tokio::test]
    async fn code_mode_exposes_safe_globals_and_blocks_fs_require() {
        if find_js_runtime().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        let runtime = CodeModeRuntime::with_cwd_and_extra_env(cwd.clone(), Vec::new());
        let host: CodeModeHost =
            Arc::new(|tool, _| Box::pin(async move { HostToolReply::err(tool, 0) }));

        let out = runtime
            .eval(
                r#"
const b64 = Buffer.from('hi').toString('base64');
const encoded = btoa('hello');
const decoded = atob(encoded);
const td = new TextDecoder().decode(new TextEncoder().encode('utf8-ok'));
const u = new URL('https://example.com/a?x=1');
const sp = new URLSearchParams(u.search).get('x');
const cloned = structuredClone({ nested: [1, 2] });
const hasWebCrypto = typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function';
const hasPerf = typeof performance !== 'undefined' && typeof performance.now === 'function';
const ac = new AbortController();
const hasAbort = ac.signal instanceof AbortSignal;
const joined = path.join('foo', 'bar');
const reqPath = require('path').join('a', 'b');
const reqUrl = new (require('node:url').URL)('https://blirp.dev/docs').pathname;
const sha = require('crypto').createHash('sha256').update('abc').digest('hex');
const hostCwd = process.cwd();
let fsErr = '';
try {
  require('fs');
} catch (e) {
  fsErr = String(e && e.message ? e.message : e);
}
let escapeBlocked = false;
try {
  process.cwd.constructor('return process.env')();
} catch (_) {
  escapeBlocked = true;
}
({
  b64,
  encoded,
  decoded,
  td,
  sp,
  cloned,
  hasWebCrypto,
  hasPerf,
  hasAbort,
  joined,
  reqPath,
  reqUrl,
  sha,
  hostCwd,
  fsErr,
  escapeBlocked,
})
"#,
                Some("Test safe globals and require shim"),
                Some(15_000),
                host,
                CancellationToken::new(),
            )
            .await;
        assert!(out.ok, "safe globals eval failed: {}", out.text);
        let v: JsonValue = serde_json::from_str(&out.text).expect("json result");
        assert_eq!(v["b64"], json!("aGk="));
        assert_eq!(v["encoded"], json!("aGVsbG8="));
        assert_eq!(v["decoded"], json!("hello"));
        assert_eq!(v["td"], json!("utf8-ok"));
        assert_eq!(v["sp"], json!("1"));
        assert_eq!(v["cloned"], json!({ "nested": [1, 2] }));
        assert_eq!(v["hasWebCrypto"], json!(true));
        assert_eq!(v["hasPerf"], json!(true));
        assert_eq!(v["hasAbort"], json!(true));
        assert_eq!(
            v["joined"],
            json!(PathBuf::from("foo").join("bar").to_string_lossy())
        );
        assert_eq!(
            v["reqPath"],
            json!(PathBuf::from("a").join("b").to_string_lossy())
        );
        assert_eq!(v["reqUrl"], json!("/docs"));
        assert_eq!(
            v["sha"],
            json!("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(v["hostCwd"], json!(cwd.to_string_lossy()));
        let fs_err = v["fsErr"].as_str().unwrap_or("");
        assert!(
            fs_err.contains("blocked in Code Mode sandbox") && fs_err.contains("await read(path)"),
            "expected actionable fs require hint, got: {fs_err}"
        );
        if find_js_runtime() == Some("node") {
            assert_eq!(
                v["escapeBlocked"],
                json!(true),
                "host Function constructor escape must be blocked under node"
            );
        }

        // Also verify merge_shell_env never panics on multi-byte UTF-8 keys crossing byte 6.
        let utf8_merged = merge_shell_env(
            &[],
            Some(&json!({ "aééé": "ok", "foo🦀bar": "ok2", "BLIRP_SECRET": "nope" })),
        );
        assert!(utf8_merged.iter().any(|(k, v)| k == "aééé" && v == "ok"));
        assert!(
            utf8_merged
                .iter()
                .any(|(k, v)| k == "foo🦀bar" && v == "ok2")
        );
        assert!(!utf8_merged.iter().any(|(k, _)| k == "BLIRP_SECRET"));

        runtime.reset().await;
    }

    #[tokio::test]
    async fn code_mode_regex_with_quotes_and_braces_splits_cleanly() {
        if find_js_runtime().is_none() {
            return;
        }
        let runtime = CodeModeRuntime::new();
        let host: CodeModeHost =
            Arc::new(|tool, _| Box::pin(async move { HostToolReply::err(tool, 0) }));

        let out = runtime
            .eval(
                r#"
const s = "it's {a} and 'b'";
const clean = s.replace(/'/g, "''").replace(/[{}]/g, "");
let a = 10;
const x = Math.floor(a++ / 2);
const y = 12 / 3;
({ clean, x, y })
"#,
                Some("Test regex literal statement splitting"),
                Some(15_000),
                host,
                CancellationToken::new(),
            )
            .await;
        assert!(out.ok, "regex split eval failed: {}", out.text);
        let v: JsonValue = serde_json::from_str(&out.text).expect("json result");
        assert_eq!(v["clean"], json!("it''s a and ''b''"));
        assert_eq!(v["x"], json!(5));
        assert_eq!(v["y"], json!(4));

        runtime.reset().await;
    }

    #[tokio::test]
    async fn code_mode_read_directory_returns_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        let home = dir.path().join(".blirp");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(cwd.join("subdir")).unwrap();

        let reply = run_readonly_helper(&cwd, &home, "read_file_raw", &json!({ "path": "subdir" }))
            .expect("read_file_raw reply");
        assert!(!reply.ok);
        let err = reply.error.unwrap_or_default();
        assert!(
            err.contains("is a directory") && err.contains("glob('subdir/**')"),
            "expected clear directory error, got: {err}"
        );
    }

    #[tokio::test]
    async fn code_mode_file_json_error_includes_path() {
        if find_js_runtime().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        let home = dir.path().join(".blirp");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(cwd.join("broken.json"), "{ invalid json").unwrap();

        let runtime = CodeModeRuntime::with_cwd_and_extra_env(cwd.clone(), Vec::new());
        let cwd_c = cwd.clone();
        let home_c = home.clone();
        let host: CodeModeHost = Arc::new(move |tool, args| {
            let cwd = cwd_c.clone();
            let home = home_c.clone();
            Box::pin(async move {
                if let Some(reply) = run_readonly_helper(&cwd, &home, &tool, &args) {
                    return reply;
                }
                HostToolReply::err(format!("unexpected tool: {tool}"), 0)
            })
        });

        let out = runtime
            .eval(
                "await file('broken.json').json()",
                Some("Parse invalid json"),
                Some(15_000),
                host,
                CancellationToken::new(),
            )
            .await;
        assert!(!out.ok);
        assert!(
            out.text.contains("file('broken.json').json() failed:"),
            "expected file path in JSON.parse error, got: {}",
            out.text
        );

        runtime.reset().await;
    }

    #[tokio::test]
    async fn code_mode_shell_supports_env_and_timeout() {
        let Some(js_bin) = find_js_runtime() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        let runtime = CodeModeRuntime::with_cwd_and_extra_env(cwd.clone(), Vec::new());
        let cwd_c = cwd.clone();
        let cancel = CancellationToken::new();
        let cancel_c = cancel.clone();
        let base_env = vec![("BLIRP_SECRET".to_string(), "original".to_string())];
        let host: CodeModeHost = Arc::new(move |tool, args| {
            let cwd = cwd_c.clone();
            let cancel = cancel_c.clone();
            let base_env = base_env.clone();
            Box::pin(async move {
                let started = Instant::now();
                if tool == "run_shell" {
                    let cmd_str = args
                        .get("command")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                        .to_string();
                    let run_cwd = args
                        .get("cwd")
                        .and_then(JsonValue::as_str)
                        .and_then(|d| resolve_workspace_path(&cwd, d).ok())
                        .unwrap_or_else(|| cwd.clone());
                    let merged_env = merge_shell_env(&base_env, args.get("env"));
                    let cmd_timeout_ms = args.get("timeout_ms").and_then(JsonValue::as_u64);
                    return run_code_mode_shell(
                        &cmd_str,
                        &run_cwd,
                        &merged_env,
                        cmd_timeout_ms,
                        &cancel,
                        started,
                    )
                    .await;
                }
                HostToolReply::err(format!("unexpected tool: {tool}"), 0)
            })
        });

        let script = format!(
            r#"
const envRes = await $`{js_bin} -e "console.log(JSON.stringify({{ foo: process.env.TEST_FOO || null, secret: process.env.BLIRP_SECRET || null }}))"`
  .env({{ TEST_FOO: 'bar', BLIRP_SECRET: 'spoofed' }})
  .timeout(10000)
  .json();
let timedOutErr = '';
try {{
  await $`{js_bin} -e "setTimeout(() => {{}}, 10000)"`.timeout(1000);
}} catch (e) {{
  timedOutErr = String(e && e.message ? e.message : e);
}}
({{ envRes, timedOutErr }})
"#
        );

        let out = runtime
            .eval(
                &script,
                Some("Test shell env and timeout"),
                Some(20_000),
                host,
                cancel,
            )
            .await;
        assert!(out.ok, "shell env/timeout eval failed: {}", out.text);
        let v: JsonValue = serde_json::from_str(&out.text).expect("json result");
        assert_eq!(v["envRes"]["foo"], json!("bar"));
        assert_eq!(v["envRes"]["secret"], json!("original"));
        let timed_err = v["timedOutErr"].as_str().unwrap_or("");
        assert!(
            timed_err.contains("timed out after 1000ms"),
            "expected per-command timeout error, got: {timed_err}"
        );

        runtime.reset().await;
    }
}
