//! Deterministic lifecycle hook runner (`PreToolUse`, `PostEdit`, `PostToolUse`,
//! `PreCompact`, `Stop`).
//!
//! Runs user-configured shell commands via [`blirp_core::process::command`] with
//! a JSON payload on stdin (plus `BLIRP_HOOK_EVENT`, `BLIRP_HOOK_TOOL`, and
//! `BLIRP_HOOK_PAYLOAD` env vars). Exit code `2` returns [`HookOutcome::Block`]
//! to veto a tool call or feed deterministic diagnostics back to the model;
//! other non-zero exit codes are logged and treated as non-fatal.

use crate::policy::glob_match;
use blirp_core::config::{HarnessHookConfig, HookEvent};
use blirp_core::proc_tree::ProcessTree;
use serde_json::Value as JsonValue;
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

fn event_name(event: HookEvent) -> &'static str {
    match event {
        HookEvent::PreToolUse => "pre_tool_use",
        HookEvent::PostEdit => "post_edit",
        HookEvent::PostToolUse => "post_tool_use",
        HookEvent::PreCompact => "pre_compact",
        HookEvent::Stop => "stop",
    }
}

fn matcher_matches(matcher: Option<&str>, tool: Option<&str>) -> bool {
    let Some(raw) = matcher.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Some(tool_name) = tool else {
        return false;
    };
    raw.split('|').any(|part| {
        let pat = part.trim();
        !pat.is_empty() && glob_match(pat, tool_name)
    })
}

/// Run all hooks in `hooks` matching `event` (and optional `tool` matcher) in
/// order. Returns [`HookOutcome::Block`] immediately if any hook exits with
/// status code `2`; otherwise returns [`HookOutcome::Allow`].
pub async fn run_hooks(
    hooks: &[HarnessHookConfig],
    event: HookEvent,
    tool: Option<&str>,
    cwd: &Path,
    payload: JsonValue,
) -> HookOutcome {
    let matching: Vec<HarnessHookConfig> = hooks
        .iter()
        .filter(|h| {
            h.event == event
                && !h.command.trim().is_empty()
                && matcher_matches(h.matcher.as_deref(), tool)
        })
        .cloned()
        .collect();

    if matching.is_empty() {
        return HookOutcome::Allow;
    }

    let payload_json = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    let ev_name = event_name(event);
    let tool_owned = tool.map(str::to_string);
    let cwd_owned = cwd.to_path_buf();

    for hook in matching {
        let cmd_str = hook.command.clone();
        let timeout = Duration::from_secs(hook.timeout_secs.clamp(1, 300));
        let payload_clone = payload_json.clone();
        let tool_clone = tool_owned.clone();
        let cwd_clone = cwd_owned.clone();

        let outcome = tokio::task::spawn_blocking(move || {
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

        match outcome {
            Ok(HookOutcome::Block(reason)) => return HookOutcome::Block(reason),
            Ok(HookOutcome::Allow) => {}
            Err(e) => {
                tracing::warn!(event = ev_name, error = %e, "hook task join failed");
            }
        }
    }

    HookOutcome::Allow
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

fn run_single_hook_blocking(
    command_str: &str,
    ev_name: &str,
    tool: Option<&str>,
    cwd: &PathBuf,
    payload_json: &str,
    timeout: Duration,
) -> HookOutcome {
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
            return HookOutcome::Allow;
        }
    };

    #[cfg(windows)]
    let tree = {
        use std::os::windows::io::AsRawHandle;
        ProcessTree::for_process_handle_detached(child.as_raw_handle())
    };
    #[cfg(unix)]
    let tree = ProcessTree::for_process_group(child.id());

    // Write JSON payload to stdin on a short-lived thread so a hook that ignores
    // stdin or exits early never blocks us.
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
                return HookOutcome::Allow;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                tracing::warn!(event = ev_name, command = command_str, error = %e, "failed waiting on hook");
                return HookOutcome::Allow;
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    match status.code() {
        Some(0) => HookOutcome::Allow,
        Some(2) => {
            let err_text = String::from_utf8_lossy(&stderr).trim().to_string();
            let out_text = String::from_utf8_lossy(&stdout).trim().to_string();
            let reason = if !err_text.is_empty() {
                err_text
            } else if !out_text.is_empty() {
                out_text
            } else {
                format!("Blocked by `{ev_name}` hook")
            };
            HookOutcome::Block(reason)
        }
        other => {
            let err_preview: String = String::from_utf8_lossy(&stderr)
                .trim()
                .chars()
                .take(300)
                .collect();
            tracing::warn!(
                event = ev_name,
                command = command_str,
                exit_code = ?other,
                stderr = %err_preview,
                "hook exited with non-zero non-blocking status"
            );
            HookOutcome::Allow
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

        // Non-matching matcher skips the blocking hook.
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

        // Matching tool triggers exit 2 -> HookOutcome::Block(stderr).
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
}
