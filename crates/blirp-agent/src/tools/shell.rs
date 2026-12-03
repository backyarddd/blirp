//! Built-in `run_shell` tool using `blirp_core::process::command` (never raw
//! `Command::new`), live stdout/stderr streaming via `HarnessEvent::ToolOutputDelta`,
//! 120s default timeout, and full process-tree termination on timeout or cancel.

use crate::policy::{is_safe_local_target, resolve_against_cwd};
use crate::tools::{ToolContext, ToolOutput};
use blirp_core::model::{HarnessEvent, OutputStream};
use blirp_core::proc_tree::ProcessTree;
use serde_json::Value as JsonValue;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncReadExt;

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;
const MAX_CAPTURED_BYTES: usize = 32 * 1024;

fn build_shell_command(command_str: &str, workdir: &Path) -> tokio::process::Command {
    #[cfg(windows)]
    let std_cmd = {
        if blirp_core::process::which("pwsh").is_some() {
            let mut c = blirp_core::process::command("pwsh");
            c.args(["-NoProfile", "-NonInteractive", "-Command", command_str]);
            c
        } else if blirp_core::process::which("powershell").is_some() {
            let mut c = blirp_core::process::command("powershell");
            c.args(["-NoProfile", "-NonInteractive", "-Command", command_str]);
            c
        } else {
            let mut c = blirp_core::process::command("cmd.exe");
            c.args(["/d", "/c", command_str]);
            c
        }
    };

    #[cfg(not(windows))]
    let std_cmd = {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/bin/sh".into());
        let mut c = blirp_core::process::command(shell);
        c.args(["-c", command_str]);
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        c
    };

    let mut cmd = tokio::process::Command::from(std_cmd);
    cmd.current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Execute `run_shell` asynchronously with live output streaming and process-tree cleanup.
pub async fn run_shell(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(command_str) = args.get("command").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `command`");
    };
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(JsonValue::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(1, MAX_TIMEOUT_SECS);

    let workdir = match args.get("cwd").and_then(JsonValue::as_str) {
        Some(sub) => {
            if !is_safe_local_target(Path::new(sub)) {
                return ToolOutput::err("refusing non-local or network cwd path");
            }
            resolve_against_cwd(&ctx.cwd, Path::new(sub))
        }
        None => ctx.cwd.clone(),
    };

    let mut cmd = build_shell_command(command_str, &workdir);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return ToolOutput::err(format!("failed to spawn shell command: {e}")),
    };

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

    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let truncated = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let stdout_task = child.stdout.take().map(|mut reader| {
        let tx = ctx.tx.clone();
        let turn_id = ctx.turn_id.clone();
        let call_id = ctx.call_id.clone();
        let cap = captured.clone();
        let trunc = truncated.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let _ = tx.send(HarnessEvent::ToolOutputDelta {
                            turn_id: turn_id.clone(),
                            call_id: call_id.clone(),
                            stream: OutputStream::Stdout,
                            chunk,
                        });
                        append_capped(&cap, &trunc, &buf[..n]);
                    }
                }
            }
        })
    });

    let stderr_task = child.stderr.take().map(|mut reader| {
        let tx = ctx.tx.clone();
        let turn_id = ctx.turn_id.clone();
        let call_id = ctx.call_id.clone();
        let cap = captured.clone();
        let trunc = truncated.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                        let _ = tx.send(HarnessEvent::ToolOutputDelta {
                            turn_id: turn_id.clone(),
                            call_id: call_id.clone(),
                            stream: OutputStream::Stderr,
                            chunk,
                        });
                        append_capped(&cap, &trunc, &buf[..n]);
                    }
                }
            }
        })
    });

    let wait_outcome = tokio::select! {
        _ = ctx.cancel.cancelled() => {
            tree.force_kill();
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err("cancelled".to_string())
        }
        _ = tokio::time::sleep(Duration::from_secs(timeout_secs)) => {
            tree.force_kill();
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(format!("command timed out after {timeout_secs}s"))
        }
        status = child.wait() => {
            match status {
                Ok(s) => Ok(s.code()),
                Err(e) => Err(format!("failed waiting for shell process: {e}")),
            }
        }
    };

    if let Some(t) = stdout_task {
        let _ = tokio::time::timeout(Duration::from_secs(1), t).await;
    }
    if let Some(t) = stderr_task {
        let _ = tokio::time::timeout(Duration::from_secs(1), t).await;
    }

    let raw_bytes = std::mem::take(&mut *captured.lock().unwrap_or_else(PoisonError::into_inner));
    let mut output = String::from_utf8_lossy(&raw_bytes).into_owned();
    if truncated.load(std::sync::atomic::Ordering::Relaxed) {
        output.push_str("\n... [output truncated at 32 KiB]");
    }

    match wait_outcome {
        Ok(Some(0)) => {
            let body = if output.trim().is_empty() {
                "(no output)".into()
            } else {
                output
            };
            ToolOutput::ok(body, "exit 0".into())
        }
        Ok(code) => {
            let code_str = code.map_or_else(|| "signal".into(), |c| c.to_string());
            ToolOutput {
                content: format!("Command exited with code {code_str}:\n{output}"),
                is_error: true,
                summary: format!("exit {code_str}"),
            }
        }
        Err(reason) => ToolOutput {
            content: if output.is_empty() {
                reason.clone()
            } else {
                format!("{reason}\n{output}")
            },
            is_error: true,
            summary: reason,
        },
    }
}

fn append_capped(cap: &Mutex<Vec<u8>>, truncated: &std::sync::atomic::AtomicBool, chunk: &[u8]) {
    let mut guard = cap.lock().unwrap_or_else(PoisonError::into_inner);
    let room = MAX_CAPTURED_BYTES.saturating_sub(guard.len());
    if room == 0 {
        truncated.store(true, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    if chunk.len() > room {
        guard.extend_from_slice(&chunk[..room]);
        truncated.store(true, std::sync::atomic::Ordering::Relaxed);
    } else {
        guard.extend_from_slice(chunk);
    }
}
