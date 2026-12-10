//! Session lifecycle (§7): launch, resume, stop, status heuristics, exit.

use crate::agents::{Agent, AgentError, LaunchContext};
use crate::api::{ApiError, ApiResult};
use crate::memory::launch::{
    BYPASS_MARKER, HANDOFF_FILE, LaunchInput, LaunchIntegration, MEMORY_MARKER, NO_MEMORY_MARKER,
    continue_prompt,
};
use crate::memory::render::render_injection;
use crate::pty::{ExitInfo, Reservation, SpawnRequest, Terminal};
use crate::state::SharedState;
use axum::http::StatusCode;
use blirp_core::model::{
    EngineKind, LaunchSession, PermissionMode, ServerEvent, Session, SessionOrigin, SessionStatus,
};
use blirp_core::store::NonProjectDirs;
use blirp_core::{git, now_ms};
use regex::Regex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 32;
/// Initial prompt is typed once output has been quiet this long (§7 step 5).
const PROMPT_SETTLE: Duration = Duration::from_millis(1500);
/// Give up waiting for quiet output and type the prompt anyway.
const PROMPT_MAX_WAIT: Duration = Duration::from_secs(60);
const MAX_PROMPT: usize = 64 * 1024;
/// How long the initial prompt waits for the user to answer a startup dialog.
const PROMPT_GATE_MAX_WAIT: Duration = Duration::from_secs(600);

/// Interactive dialogs the user must answer themselves: selection menus
/// with a highlighted numbered choice (claude `❯ 1.`, codex `› 1.`, also
/// inside a box), confirm/cancel hints, yes/no questions, and the trust,
/// permission and MCP-server wording of claude, codex, gemini and cursor.
/// Typing the initial prompt into one would answer it (a `1` picks the
/// first choice, Enter confirms the default), e.g. approve an MCP server.
static DIALOG: LazyLock<Regex> = LazyLock::new(|| {
    // Infallible: a literal pattern, exercised by the screen fixture tests.
    #[allow(clippy::expect_used)]
    Regex::new(concat!(
        r"(?mi)^[\s│┃|]*[❯›»▶►>]\s*\d+[.)]\s",
        r"|enter to (confirm|select|continue)|press enter|esc to (cancel|reject|exit|go back)",
        r"|\((y/n|yes/no)\)|\[(y/n|yes/no)\]",
        r"|trust this folder|trust the files in this folder|trust the contents of this directory",
        r"|do you trust|do you want to|new mcp server|allow .{0,40}\?",
    ))
    .expect("valid regex")
});

fn is_dialog(screen: &str) -> bool {
    DIALOG.is_match(screen)
}

/// Env vars of a parent agent session that must not leak into sessions
/// blirp starts (they make nested CLIs think they run inside another agent).
/// A child-session marker makes Claude Code stop saving its transcript, which
/// would starve ingest.
pub const ENV_REMOVE: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "CODEX_SANDBOX",
    "BLIRP_MCP_CONTROL",
];

/// Env vars that tell a program which terminal it runs in, inherited from
/// wherever the daemon was started (Windows Terminal, VS Code, iTerm2, tmux,
/// ...). Left in place they make programs assume that terminal's features in
/// blirp's (kitty graphics, VS Code's shell integration, WT-only keys);
/// `TERM_PROGRAM` is set to blirp instead, as VS Code sets its own.
const TERMINAL_ENV_REMOVE: &[&str] = &[
    "WT_SESSION",
    "WT_PROFILE_ID",
    "VSCODE_INJECTION",
    "VSCODE_GIT_IPC_HANDLE",
    "VSCODE_GIT_ASKPASS_NODE",
    "VSCODE_GIT_ASKPASS_MAIN",
    "VSCODE_GIT_ASKPASS_EXTRA_ARGS",
    "VSCODE_IPC_HOOK_CLI",
    "VSCODE_SHELL_INTEGRATION",
    "VSCODE_NONCE",
    "TERM_SESSION_ID",
    "ITERM_SESSION_ID",
    "ITERM_PROFILE",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_PUBLIC_KEY",
    "KITTY_LISTEN_ON",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "WEZTERM_EXECUTABLE",
    "ALACRITTY_WINDOW_ID",
    "ALACRITTY_SOCKET",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_BIN_DIR",
    "KONSOLE_VERSION",
    "KONSOLE_DBUS_SESSION",
    "KONSOLE_DBUS_WINDOW",
    "VTE_VERSION",
    "TERMINAL_EMULATOR",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "ConEmuANSI",
    "ConEmuPID",
];

/// The env a session's terminal adds and removes; `set` says whether the
/// daemon has a (non-empty) variable. Adds what the attached xterm.js is,
/// like VS Code's `TERM_PROGRAM=vscode`, and off Windows a UTF-8 `LANG` when
/// the daemon has no locale at all (`LANG`, `LC_ALL`, `LC_CTYPE` unset; a
/// launchd or systemd daemon starts with none), so programs read and echo
/// non-ASCII keys; a locale the user chose, UTF-8 or not, is kept.
fn terminal_env(set: impl Fn(&str) -> bool) -> (Vec<(String, String)>, Vec<String>) {
    let mut env = vec![
        ("TERM".to_string(), "xterm-256color".to_string()),
        ("COLORTERM".to_string(), "truecolor".to_string()),
        ("TERM_PROGRAM".to_string(), "blirp".to_string()),
        (
            "TERM_PROGRAM_VERSION".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        ),
    ];
    if cfg!(unix) && !["LANG", "LC_ALL", "LC_CTYPE"].iter().any(|k| set(k)) {
        // glibc and musl always have C.UTF-8; macOS has no C.UTF-8.
        let lang = if cfg!(target_os = "linux") {
            "C.UTF-8"
        } else {
            "en_US.UTF-8"
        };
        env.push(("LANG".to_string(), lang.to_string()));
    }
    let mut remove: Vec<String> = TERMINAL_ENV_REMOVE.iter().map(|s| s.to_string()).collect();
    // VS Code points GIT_ASKPASS at its askpass script, which fails without
    // the VSCODE_GIT_ASKPASS_* variables removed above.
    if set("VSCODE_GIT_ASKPASS_NODE") {
        remove.push("GIT_ASKPASS".to_string());
    }
    (env, remove)
}

fn agent_error(e: AgentError) -> ApiError {
    match e {
        AgentError::Unknown(_) => {
            ApiError::new(StatusCode::BAD_REQUEST, "unknown_agent", e.to_string())
        }
        AgentError::NotInstalled(_) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "agent_not_installed",
            e.to_string(),
        ),
        AgentError::InvalidArgument(_) => ApiError::bad_request(e.to_string()),
    }
}

const ADJECTIVES: &[&str] = &[
    "amber", "brave", "calm", "clever", "cosmic", "crisp", "dusty", "eager", "fuzzy", "gentle",
    "golden", "happy", "icy", "jolly", "keen", "lucky", "mellow", "misty", "nimble", "proud",
    "quiet", "rapid", "rusty", "shiny", "silent", "snowy", "sunny", "swift", "tidy", "vivid",
    "witty", "zesty",
];
const ANIMALS: &[&str] = &[
    "badger", "beaver", "bison", "crane", "falcon", "ferret", "gecko", "heron", "ibis", "koala",
    "lemur", "lynx", "marmot", "moose", "newt", "ocelot", "otter", "panda", "puffin", "quokka",
    "raven", "salmon", "seal", "stoat", "tapir", "toucan", "walrus", "weasel", "wombat", "yak",
    "zebra", "finch",
];

/// `adjective-animal-xxxx` with 16 random bits.
pub fn worktree_name() -> ApiResult<String> {
    let mut b = [0u8; 4];
    getrandom::fill(&mut b).map_err(|e| ApiError::internal("random name", e))?;
    Ok(format!(
        "{}-{}-{:02x}{:02x}",
        ADJECTIVES[usize::from(b[0]) % ADJECTIVES.len()],
        ANIMALS[usize::from(b[1]) % ANIMALS.len()],
        b[2],
        b[3]
    ))
}

const WORKTREE_COPY_MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(serde::Deserialize, Default)]
struct WorktreeToml {
    #[serde(default)]
    copy_files: Vec<String>,
    #[serde(default)]
    worktree: Option<WorktreeTomlSection>,
}

#[derive(serde::Deserialize, Default)]
struct WorktreeTomlSection {
    #[serde(default)]
    copy_files: Vec<String>,
}

fn has_git_component(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(
            c,
            std::path::Component::Normal(part)
                if part.to_string_lossy().eq_ignore_ascii_case(".git")
        )
    })
}

/// Copy untracked bootstrap files listed in `<repo_root>/.worktreeinclude` or
/// `<repo_root>/.blirp/worktree.toml` into a newly created worktree.
/// Enforces repo-root confinement, skips files over 5 MiB, never overwrites
/// existing files, and logs warnings rather than failing worktree creation.
fn bootstrap_worktree_files(repo_root: &Path, worktree: &Path) {
    let canon_repo = match dunce::canonicalize(repo_root) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(repo = %repo_root.display(), error = %e, "cannot canonicalize repo root for worktree bootstrap");
            return;
        }
    };
    let canon_wt = match dunce::canonicalize(worktree) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(worktree = %worktree.display(), error = %e, "cannot canonicalize worktree root for bootstrap");
            return;
        }
    };

    let mut candidates: Vec<String> = Vec::new();

    let include_path = canon_repo.join(".worktreeinclude");
    if include_path.is_file() {
        match std::fs::read_to_string(&include_path) {
            Ok(raw) => {
                for line in raw.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with('#') {
                        candidates.push(trimmed.to_string());
                    }
                }
            }
            Err(e) => {
                tracing::warn!(path = %include_path.display(), error = %e, "reading .worktreeinclude failed");
            }
        }
    }

    let toml_path = canon_repo.join(".blirp").join("worktree.toml");
    if toml_path.is_file() {
        match std::fs::read_to_string(&toml_path) {
            Ok(raw) => match toml::from_str::<WorktreeToml>(&raw) {
                Ok(parsed) => {
                    candidates.extend(parsed.copy_files);
                    if let Some(sec) = parsed.worktree {
                        candidates.extend(sec.copy_files);
                    }
                }
                Err(e) => {
                    tracing::warn!(path = %toml_path.display(), error = %e, "parsing .blirp/worktree.toml failed");
                }
            },
            Err(e) => {
                tracing::warn!(path = %toml_path.display(), error = %e, "reading .blirp/worktree.toml failed");
            }
        }
    }

    for raw in candidates {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.contains('\0')
            || trimmed.starts_with('/')
            || trimmed.starts_with('\\')
            || Path::new(trimmed).is_absolute()
        {
            tracing::warn!(entry = %trimmed, "skipping unsafe worktree bootstrap path");
            continue;
        }
        let mut rel = PathBuf::new();
        let mut invalid = false;
        for comp in Path::new(trimmed).components() {
            match comp {
                std::path::Component::Normal(part) => rel.push(part),
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_) => {
                    invalid = true;
                    break;
                }
            }
        }
        if invalid || rel.as_os_str().is_empty() {
            tracing::warn!(entry = %trimmed, "skipping unsafe worktree bootstrap path");
            continue;
        }
        if has_git_component(&rel) {
            tracing::warn!(entry = %trimmed, "skipping .git worktree bootstrap path");
            continue;
        }

        let src = canon_repo.join(&rel);
        let src_sym = match std::fs::symlink_metadata(&src) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(path = %src.display(), error = %e, "cannot access worktree bootstrap file");
                continue;
            }
        };
        if src_sym.file_type().is_symlink() {
            tracing::warn!(entry = %trimmed, "skipping symlink worktree bootstrap path");
            continue;
        }
        let canon_src = match dunce::canonicalize(&src) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(path = %src.display(), error = %e, "cannot access worktree bootstrap file");
                continue;
            }
        };
        let Ok(canon_rel) = canon_src.strip_prefix(&canon_repo) else {
            tracing::warn!(entry = %trimmed, "skipping worktree bootstrap symlink escaping repo root");
            continue;
        };
        if has_git_component(canon_rel) {
            tracing::warn!(entry = %trimmed, "skipping .git worktree bootstrap path");
            continue;
        }
        let meta = match std::fs::metadata(&canon_src) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(path = %canon_src.display(), error = %e, "reading metadata for worktree bootstrap file failed");
                continue;
            }
        };
        if !meta.is_file() {
            continue;
        }
        if meta.len() > WORKTREE_COPY_MAX_BYTES {
            tracing::warn!(
                entry = %trimmed,
                bytes = meta.len(),
                "skipping worktree bootstrap file larger than 5 MiB"
            );
            continue;
        }

        let dst = canon_wt.join(&rel);
        let mut cur = canon_wt.clone();
        let mut dst_symlink_ancestor = false;
        for comp in rel.components() {
            cur.push(comp);
            match std::fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() => {
                    dst_symlink_ancestor = true;
                    break;
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => {
                    tracing::warn!(path = %cur.display(), error = %e, "cannot inspect worktree bootstrap destination");
                    dst_symlink_ancestor = true;
                    break;
                }
            }
        }
        if dst_symlink_ancestor {
            tracing::warn!(entry = %trimmed, "skipping worktree bootstrap destination with symlink ancestor");
            continue;
        }
        if dst.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::warn!(dir = %parent.display(), error = %e, "creating parent dir for worktree bootstrap file failed");
                continue;
            }
            match dunce::canonicalize(parent) {
                Ok(canon_parent) if canon_parent.starts_with(&canon_wt) => {}
                Ok(_) => {
                    tracing::warn!(entry = %trimmed, "skipping worktree bootstrap destination escaping worktree root");
                    continue;
                }
                Err(e) => {
                    tracing::warn!(dir = %parent.display(), error = %e, "canonicalizing parent dir for worktree bootstrap file failed");
                    continue;
                }
            }
        }
        if let Err(e) = std::fs::copy(&canon_src, &dst) {
            tracing::warn!(src = %canon_src.display(), dst = %dst.display(), error = %e, "copying worktree bootstrap file failed");
        }
    }
}

fn allocate_free_port() -> Option<u16> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
}

struct Prepared {
    project_id: String,
    cwd: PathBuf,
    branch: Option<String>,
    worktree: Option<String>,
    /// Main work tree of the repo a new worktree was added to.
    repo_root: Option<PathBuf>,
}

fn chats_project_for_machine(state: &SharedState, pid: &str, cwd: &Path) -> ApiResult<String> {
    let local_id = format!("chats-{}", state.machine.id);
    if pid == local_id {
        return Ok(local_id);
    }
    if state.store.live_project(&local_id).is_ok() {
        return Ok(local_id);
    }
    let resolved = state
        .store
        .resolve_project(&state.machine.id, &state.machine.name, cwd)?;
    if resolved.created {
        state.emit(ServerEvent::ProjectUpdated {
            project_id: resolved.project.id.clone(),
        });
    }
    Ok(resolved.project.id)
}

fn chats_default_cwd(state: &SharedState) -> ApiResult<PathBuf> {
    if let Some(home) = blirp_core::paths::user_home()
        && let Ok(canon) = dunce::canonicalize(&home)
        && canon.is_dir()
    {
        return Ok(canon);
    }
    dunce::canonicalize(state.paths.home())
        .map_err(|e| ApiError::internal("resolving chat working directory", e))
}

/// §7 step 1: resolve project + cwd, optionally create a worktree.
fn prepare(state: &SharedState, req: &LaunchSession) -> ApiResult<Prepared> {
    let store = &state.store;
    let mut is_chats = false;
    let (project_id, cwd) = match (&req.project_id, &req.cwd) {
        // Explicit project: the folder must be inside one of its folders here
        // or its workspace (no resolution, so a mismatch never registers a
        // stray project), unless the user adds it to the project.
        (Some(pid), Some(cwd)) => {
            let project = store.live_project(pid)?;
            let cwd = dunce::canonicalize(cwd)
                .map_err(|e| ApiError::bad_request(format!("cwd is not accessible: {e}")))?;
            if project.chats {
                is_chats = true;
                let default_cwd = chats_default_cwd(state)?;
                (chats_project_for_machine(state, pid, &default_cwd)?, cwd)
            } else {
                let workspace = state
                    .paths
                    .workspace_dir(pid)
                    .ok()
                    .and_then(|w| dunce::canonicalize(w).ok());
                let inside = store
                    .local_roots(pid, &state.machine.id)?
                    .iter()
                    .chain(workspace.iter())
                    .any(|root| cwd.starts_with(root));
                if !inside {
                    if req.add_folder != Some(true) {
                        return Err(ApiError::bad_request(
                            "cwd is not inside a folder of the given project on this machine",
                        ));
                    }
                    store.add_project_folder(pid, &state.machine.id, &cwd)?;
                    state.emit(ServerEvent::ProjectUpdated {
                        project_id: pid.clone(),
                    });
                }
                (pid.clone(), cwd)
            }
        }
        (None, Some(cwd)) => {
            let dirs = NonProjectDirs::launch().with_workspaces(&state.paths.workspaces_dir());
            let resolved = store.resolve_project_with(
                &state.machine.id,
                &state.machine.name,
                Path::new(cwd),
                &dirs,
            )?;
            if resolved.created {
                state.emit(ServerEvent::ProjectUpdated {
                    project_id: resolved.project.id.clone(),
                });
            }
            let cwd = dunce::canonicalize(cwd)
                .map_err(|e| ApiError::bad_request(format!("cwd is not accessible: {e}")))?;
            is_chats = resolved.project.chats;
            (resolved.project.id, cwd)
        }
        (Some(pid), None) => {
            let project = store.live_project(pid)?;
            if project.chats {
                is_chats = true;
                let root = chats_default_cwd(state)?;
                (chats_project_for_machine(state, pid, &root)?, root)
            } else {
                let root = match store
                    .local_roots(pid, &state.machine.id)?
                    .into_iter()
                    .next()
                {
                    Some(root) => root,
                    // A project without folders starts in this machine's
                    // workspace (§5).
                    None if store.project_paths(pid)?.is_empty() => state
                        .paths
                        .ensure_workspace(pid)
                        .map_err(|e| ApiError::internal("creating the project workspace", e))?,
                    None => {
                        return Err(ApiError::bad_request(
                            "project has no folder on this machine; pass cwd",
                        ));
                    }
                };
                (pid.clone(), root)
            }
        }
        (None, None) => return Err(ApiError::bad_request("project_id or cwd is required")),
    };
    if !cwd.is_dir() {
        return Err(ApiError::bad_request(format!(
            "{} is not a folder",
            cwd.display()
        )));
    }

    let explicit = req.worktree;
    let want_worktree = !is_chats && explicit.unwrap_or(state.config().sessions.worktree_default);
    if !want_worktree {
        return Ok(Prepared {
            branch: git::current_branch(&cwd),
            project_id,
            cwd,
            worktree: None,
            repo_root: None,
        });
    }
    let repo = git::repo_info(&cwd).map_err(|e| ApiError::internal("inspecting git repo", e))?;
    let Some(repo) = repo else {
        if explicit == Some(true) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "not_git",
                "worktrees need a git project",
            ));
        }
        // Config default only applies where it can.
        return Ok(Prepared {
            branch: None,
            project_id,
            cwd,
            worktree: None,
            repo_root: None,
        });
    };
    let name = worktree_name()?;
    let wt = state.paths.worktrees_dir().join(&project_id).join(&name);
    std::fs::create_dir_all(wt.parent().unwrap_or(&wt))
        .map_err(|e| ApiError::internal("creating worktree dir", e))?;
    let branch = format!("blirp/{name}");
    git::worktree_add(&repo.toplevel, &wt, &branch).map_err(|e| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "worktree_failed",
            format!("git worktree add failed: {e}"),
        )
    })?;
    bootstrap_worktree_files(&repo.toplevel, &wt);
    // Keep the same subfolder inside the new worktree.
    let sub = cwd.strip_prefix(&repo.toplevel).unwrap_or(Path::new(""));
    // `join("")` would add a trailing separator.
    let session_cwd = if sub.as_os_str().is_empty() {
        wt.clone()
    } else {
        wt.join(sub)
    };
    Ok(Prepared {
        project_id,
        cwd: if session_cwd.is_dir() {
            session_cwd
        } else {
            wt.clone()
        },
        branch: Some(branch),
        worktree: Some(wt.display().to_string()),
        repo_root: Some(repo.toplevel.clone()),
    })
}

/// 503 `shutting_down` once the daemon is stopping: a launch that waited
/// (for a summary) must not start anything then.
pub fn refuse_when_shutting_down(state: &SharedState) -> ApiResult<()> {
    if *state.shutdown.borrow() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "shutting_down",
            "blirp is shutting down",
        ));
    }
    Ok(())
}

/// POST /api/sessions
pub async fn launch(state: &SharedState, req: LaunchSession) -> ApiResult<Session> {
    if let Some(m) = &req.machine
        && *m != state.machine.id
    {
        // Remote launches are forwarded by the API layer (crate::sync).
        return Err(ApiError::bad_request(
            "machine is not this machine; launch through the API to reach it",
        ));
    }
    let mut req = req;
    // One handoff per source at a time (a second click, another tab).
    let _handoff = match &req.continue_from {
        Some(src) => Some(crate::memory::handoff::begin(state, src)?),
        None => None,
    };
    let source = match req.continue_from.clone() {
        Some(src) => {
            let store = state.store.clone();
            let (source, folder_here) = crate::api::blocking(move || {
                let s = store
                    .get_session(&src)?
                    .ok_or_else(|| ApiError::not_found("continue_from session"))?;
                let here = Path::new(&s.cwd).is_dir();
                Ok((s, here))
            })
            .await?;
            if req.project_id.is_none() && req.cwd.is_none() {
                if source.machine_id == state.machine.id && folder_here {
                    req.cwd = Some(source.cwd.clone());
                } else {
                    req.project_id = Some(source.project_id.clone());
                }
            }
            Some(source)
        }
        None => None,
    };
    // A relative folder would resolve against the daemon's own directory.
    if req
        .cwd
        .as_ref()
        .is_some_and(|c| !blirp_core::paths::is_local_absolute(Path::new(c)))
    {
        return Err(ApiError::bad_request(
            "cwd must be an absolute path on this machine (not a network path)",
        ));
    }
    if req.prompt.as_ref().is_some_and(|p| p.len() > MAX_PROMPT) {
        return Err(ApiError::bad_request("prompt exceeds 64 KiB"));
    }
    let cfg = state.config();
    let engine_kind = if let Some(k) = req.engine_kind {
        k
    } else if req.provider_id.is_some() || req.model_id.is_some() {
        let pid = req
            .provider_id
            .as_deref()
            .unwrap_or(&cfg.harness.default_provider);
        if blirp_agent::catalog::is_native_provider(pid, &cfg) {
            EngineKind::Native
        } else {
            EngineKind::Runtime
        }
    } else {
        EngineKind::Pty
    };
    if engine_kind != EngineKind::Pty {
        return launch_harness(state, req, source, engine_kind, &cfg).await;
    }
    let agent = resolve_agent(state, &req.agent).await?;
    if agent.path.is_none() {
        return Err(agent_error(AgentError::NotInstalled(agent.display_name)));
    }
    if req.bypass_permissions == Some(true) && agent.id != "claude" {
        return Err(ApiError::bad_request(
            "bypass_permissions is only supported for Claude Code",
        ));
    }
    // A continuation keeps the source's bypass unless the request says
    // otherwise (options live in the source's launch dir, so only a source
    // of this machine can tell).
    let bypass = match req.bypass_permissions {
        Some(b) => b,
        None => match &source {
            Some(s) if s.machine_id == state.machine.id && agent.id == "claude" => {
                let (st, id) = (state.clone(), s.id.clone());
                crate::api::blocking(move || Ok(read_launch_options(&st, &id).0)).await?
            }
            _ => false,
        },
    };
    // §9: the pack carries the source's summary as of now, not as of its
    // last idle distill (bounded; never fails the launch). Before anything
    // is created for the new session (a worktree), since it can take a while.
    let stale = match &source {
        Some(s) => {
            crate::memory::handoff::refresh_summary(state, s, crate::memory::handoff::REFRESH_WAIT)
                .await
        }
        None => None,
    };
    refuse_when_shutting_down(state)?;
    let st = state.clone();
    let req2 = req.clone();
    let prepared = crate::api::blocking(move || prepare(&st, &req2)).await?;
    // A copy downloaded from the hub takes the hub's changes first.
    crate::files::fast_forward(state, &prepared.cwd).await;

    let now = now_ms();
    let session = Session {
        id: blirp_core::new_id(),
        project_id: prepared.project_id,
        machine_id: state.machine.id.clone(),
        agent: agent.id.clone(),
        agent_session_id: agent
            .assigns_session_id()
            .then(|| uuid::Uuid::new_v4().to_string()),
        origin: SessionOrigin::Blirp,
        cwd: prepared.cwd.display().to_string(),
        title: None,
        status: SessionStatus::Starting,
        branch: prepared.branch,
        worktree: prepared.worktree,
        transcript_path: None,
        started_at: now,
        ended_at: None,
        last_activity_at: now,
        exit_code: None,
        summary: None,
        distilled_through_seq: blirp_core::model::NOT_DISTILLED,
        tokens_in: 0,
        tokens_out: 0,
        cost_usd: 0.0,
        parent_session_id: source.as_ref().map(|s| s.id.clone()),
        stopped_by_user: false,
        title_updated_at: 0,
        project_updated_at: 0,
        compacted_at: None,
        context_near_full_at: None,
        engine_kind: blirp_core::model::EngineKind::Pty,
        provider_id: None,
        model_id: None,
        effort: None,
        permission_mode: None,
        context_used: 0,
        context_limit: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        spawned_by_tool_call_id: None,
        agent_type: None,
        code_mode: false,
    };
    let store = state.store.clone();
    let row = session.clone();
    let src = source.clone();
    let repo_root = prepared.repo_root;
    let st = state.clone();
    let inject_memory = req.inject_memory;
    let handoff = crate::api::blocking(move || {
        if let Err(e) = store.insert_session(&row) {
            // No session will ever own the worktree just added for it.
            if let (Some(wt), Some(root)) = (&row.worktree, &repo_root)
                && let Err(ge) = git::worktree_remove(root, Path::new(wt), true)
            {
                tracing::warn!(worktree = %wt, error = %ge, "removing the worktree of a failed launch failed");
            }
            return Err(e.into());
        }
        if let Err(e) = write_launch_options(&st, &row.id, bypass, inject_memory) {
            tracing::warn!(session = %row.id, error = %e, "saving launch options failed; a resume starts without them");
        }
        Ok(match src {
            Some(s) => {
                // Re-read: the refresh may have written a new summary.
                let s = store.get_session(&s.id)?.unwrap_or(s);
                Some(crate::memory::render::render_handoff(
                    &store,
                    &s,
                    stale.as_deref(),
                )?)
            }
            None => None,
        })
    })
    .await?;
    state.emit(ServerEvent::SessionCreated {
        session: session.clone(),
    });
    // A fresh id is always free.
    let reservation = state
        .terminals
        .reserve(&session.id)
        .ok_or_else(|| ApiError::conflict("already_running", "session is already starting"))?;
    start(
        state,
        session,
        reservation,
        &agent,
        StartOptions {
            resume: false,
            cols: req.cols,
            rows: req.rows,
            prompt: req.prompt,
            handoff,
            bypass,
            inject: req.inject_memory,
        },
    )
    .await
}

/// Launch a native or headless-runtime harness session (non-PTY).
async fn launch_harness(
    state: &SharedState,
    req: LaunchSession,
    source: Option<Session>,
    engine_kind: EngineKind,
    cfg: &blirp_core::config::Config,
) -> ApiResult<Session> {
    let provider_id = req
        .provider_id
        .clone()
        .unwrap_or_else(|| cfg.harness.default_provider.clone());
    let model_id = req
        .model_id
        .clone()
        .unwrap_or_else(|| cfg.harness.default_model.clone());
    let effort = req.effort.unwrap_or(cfg.harness.default_effort);
    let permission_mode = req
        .permission_mode
        .unwrap_or(if req.bypass_permissions == Some(true) {
            PermissionMode::Bypass
        } else {
            cfg.harness.default_permission_mode
        });
    let agent = if req.agent.is_empty() {
        provider_id.clone()
    } else {
        req.agent.clone()
    };
    let context_limit = blirp_agent::catalog::lookup_model(&provider_id, &model_id).map_or_else(
        || blirp_agent::catalog::infer_context_limit(&provider_id, &model_id),
        |m| m.context_limit,
    );

    let stale = match &source {
        Some(s) => {
            crate::memory::handoff::refresh_summary(state, s, crate::memory::handoff::REFRESH_WAIT)
                .await
        }
        None => None,
    };
    refuse_when_shutting_down(state)?;
    let st = state.clone();
    let req2 = req.clone();
    let prepared = crate::api::blocking(move || prepare(&st, &req2)).await?;
    crate::files::fast_forward(state, &prepared.cwd).await;

    let now = now_ms();
    let session = Session {
        id: blirp_core::new_id(),
        project_id: prepared.project_id,
        machine_id: state.machine.id.clone(),
        agent,
        agent_session_id: None,
        origin: SessionOrigin::Blirp,
        cwd: prepared.cwd.display().to_string(),
        title: None,
        status: SessionStatus::Idle,
        branch: prepared.branch,
        worktree: prepared.worktree,
        transcript_path: None,
        started_at: now,
        ended_at: None,
        last_activity_at: now,
        exit_code: None,
        summary: None,
        distilled_through_seq: blirp_core::model::NOT_DISTILLED,
        tokens_in: 0,
        tokens_out: 0,
        cost_usd: 0.0,
        parent_session_id: source.as_ref().map(|s| s.id.clone()),
        stopped_by_user: false,
        title_updated_at: 0,
        project_updated_at: 0,
        compacted_at: None,
        context_near_full_at: None,
        engine_kind,
        provider_id: Some(provider_id),
        model_id: Some(model_id),
        effort: Some(effort),
        permission_mode: Some(permission_mode),
        context_used: 0,
        context_limit,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        spawned_by_tool_call_id: None,
        agent_type: None,
        code_mode: cfg.harness.code_mode,
    };

    let store = state.store.clone();
    let row = session.clone();
    let src = source.clone();
    let repo_root = prepared.repo_root;
    let handoff_markdown = crate::api::blocking(move || {
        if let Err(e) = store.insert_session(&row) {
            if let (Some(wt), Some(root)) = (&row.worktree, &repo_root)
                && let Err(ge) = git::worktree_remove(root, Path::new(wt), true)
            {
                tracing::warn!(worktree = %wt, error = %ge, "removing the worktree of a failed launch failed");
            }
            return Err(e.into());
        }
        Ok(match src {
            Some(s) => {
                let s = store.get_session(&s.id)?.unwrap_or(s);
                Some(crate::memory::render::render_handoff(
                    &store,
                    &s,
                    stale.as_deref(),
                )?)
            }
            None => None,
        })
    })
    .await?;

    state.emit(ServerEvent::SessionCreated {
        session: session.clone(),
    });

    let inject_memory = req
        .inject_memory
        .unwrap_or_else(|| cfg.memory.inject_enabled(&session.agent));

    // Persist the injected memory snapshot into the session launch dir so
    // `GET /api/sessions/:id/inject` (MemoryPanel "Injected at start") reflects
    // the exact project memory given to this harness session.
    {
        let st = state.clone();
        let sid = session.id.clone();
        let pid = session.project_id.clone();
        let cfg_clone = cfg.clone();
        let _ = crate::api::blocking(move || {
            if let Ok(dir) = st.paths.launch_dir(&sid)
                && std::fs::create_dir_all(&dir).is_ok()
            {
                if inject_memory {
                    if let Ok(text) = render_injection(
                        &st.store,
                        &pid,
                        Some(&sid),
                        cfg_clone.memory.inject_max_chars as usize,
                    ) && !text.trim().is_empty()
                    {
                        let _ = std::fs::write(dir.join(crate::memory::launch::MEMORY_FILE), text);
                    }
                } else {
                    let _ = std::fs::write(dir.join(NO_MEMORY_MARKER), b"");
                }
            }
            Ok(())
        })
        .await;
    }

    let start_req = blirp_agent::StartHarnessSession {
        session: session.clone(),
        cwd: prepared.cwd,
        initial_prompt: req.prompt,
        inject_memory,
        handoff_markdown,
    };
    match state.harness.start_session(start_req) {
        Ok(res) => Ok(res.session),
        Err(e) => {
            mark_failed(state, &session.id).await?;
            Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "harness_start_failed",
                e.to_string(),
            ))
        }
    }
}

/// [`Agent::resolve`] scans PATH, so it runs on the blocking pool.
async fn resolve_agent(state: &SharedState, id: &str) -> ApiResult<Agent> {
    let (id, config) = (id.to_string(), state.config());
    crate::api::blocking(move || Agent::resolve(&id, &config).map_err(agent_error)).await
}

/// POST /api/sessions/:id/resume
pub async fn resume(state: &SharedState, id: &str) -> ApiResult<Session> {
    let store = state.store.clone();
    let sid = id.to_string();
    let session = crate::api::blocking(move || {
        store
            .get_session(&sid)?
            .ok_or_else(|| ApiError::not_found("session"))
    })
    .await?;
    if session.machine_id != state.machine.id {
        // Forwarded by the API layer when the machine is reachable.
        return Err(ApiError::conflict(
            "machine_unreachable",
            "this session runs on another machine that is not reachable",
        ));
    }
    if session.engine_kind != EngineKind::Pty {
        let cwd = session.cwd.clone();
        if !crate::api::blocking(move || Ok(Path::new(&cwd).is_dir())).await? {
            return Err(ApiError::bad_request(format!(
                "session folder {} no longer exists",
                session.cwd
            )));
        }
        let st = state.clone();
        let sid = id.to_string();
        return crate::api::blocking(move || {
            st.harness.ensure_live_session(&sid).map_err(|e| match e {
                blirp_agent::AgentError::SessionNotFound(_) => ApiError::not_found("session"),
                blirp_agent::AgentError::Invalid(m) => ApiError::bad_request(m),
                other => ApiError::internal("resuming harness session", other),
            })?;
            st.store
                .get_session(&sid)?
                .ok_or_else(|| ApiError::not_found("session"))
        })
        .await;
    }
    // Reserved before anything else, so concurrent resumes of the same
    // session cannot both spawn an agent; released again on any error.
    let reservation = state
        .terminals
        .reserve(id)
        .ok_or_else(|| ApiError::conflict("already_running", "session is still running"))?;
    let cwd = session.cwd.clone();
    if !crate::api::blocking(move || Ok(Path::new(&cwd).is_dir())).await? {
        return Err(ApiError::bad_request(format!(
            "session folder {} no longer exists",
            session.cwd
        )));
    }
    let agent = resolve_agent(state, &session.agent).await?;
    let (bypass, inject) = {
        let (st, id) = (state.clone(), session.id.clone());
        crate::api::blocking(move || Ok(read_launch_options(&st, &id))).await?
    };
    start(
        state,
        session,
        reservation,
        &agent,
        StartOptions {
            resume: true,
            cols: None,
            rows: None,
            prompt: None,
            handoff: None,
            bypass,
            inject,
        },
    )
    .await
}

struct StartOptions {
    resume: bool,
    cols: Option<u16>,
    rows: Option<u16>,
    prompt: Option<String>,
    /// Handoff pack of the `continue_from` session.
    handoff: Option<String>,
    /// `--dangerously-skip-permissions` (claude).
    bypass: bool,
    /// Per-launch memory override; None: config.
    inject: Option<bool>,
}

/// Launch options kept as marker files in the session's launch dir (per
/// machine, never synced), read back on resume.
fn read_launch_options(state: &SharedState, id: &str) -> (bool, Option<bool>) {
    let Ok(dir) = state.paths.launch_dir(id) else {
        return (false, None);
    };
    let inject = if dir.join(NO_MEMORY_MARKER).exists() {
        Some(false)
    } else if dir.join(MEMORY_MARKER).exists() {
        Some(true)
    } else {
        None
    };
    (dir.join(BYPASS_MARKER).exists(), inject)
}

fn write_launch_options(
    state: &SharedState,
    id: &str,
    bypass: bool,
    inject: Option<bool>,
) -> std::io::Result<()> {
    let dir = state.paths.launch_dir(id).map_err(std::io::Error::other)?;
    std::fs::create_dir_all(&dir)?;
    let markers = [
        (bypass, BYPASS_MARKER),
        (inject == Some(false), NO_MEMORY_MARKER),
        (inject == Some(true), MEMORY_MARKER),
    ];
    for (on, name) in markers {
        if on {
            std::fs::write(dir.join(name), b"")?;
        }
    }
    Ok(())
}

/// §7 step 3: render memory to the launch dir and build the agent's
/// integration. Failures degrade to "no memory", never to a failed launch.
fn integrate(
    state: &SharedState,
    session: &Session,
    agent: &Agent,
    handoff: Option<&str>,
    inject: Option<bool>,
) -> LaunchIntegration {
    let launch_dir = match state.paths.launch_dir(&session.id) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, "no launch dir; launching without memory");
            return LaunchIntegration::default();
        }
    };
    let config = state.config().memory;
    let max = config.inject_max_chars as usize;
    // Turned off by the user (§12) or for this launch: no memory, but a
    // handoff pack the user asked for with continue/fork is still passed on.
    let memory = if !inject.unwrap_or_else(|| config.inject_enabled(&agent.id)) {
        String::new()
    } else {
        match render_injection(&state.store, &session.project_id, Some(&session.id), max) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(session = %session.id, error = %e, "rendering memory failed; launching without it");
                String::new()
            }
        }
    };
    let memory = match handoff {
        Some(h) => format!("{memory}\n{h}"),
        None => memory,
    };
    let exe = crate::memory::blirp_exe();
    let lookup = |k: &str| std::env::var(k).ok();
    let home = blirp_core::paths::user_home();
    let input = LaunchInput {
        launch_dir: &launch_dir,
        blirp_home: state.paths.home(),
        exe: &exe,
        session,
        memory: &memory,
        handoff,
        env_lookup: &lookup,
        user_home: home.as_deref(),
    };
    match crate::memory::launch::prepare(&agent.id, &input) {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(session = %session.id, error = %format!("{e:#}"), "preparing memory integration failed; launching without it");
            LaunchIntegration {
                memory_file: launch_dir.join(crate::memory::launch::MEMORY_FILE),
                ..Default::default()
            }
        }
    }
}

/// §7 steps 4-5: build argv/env, spawn the PTY, schedule the prompt.
async fn start(
    state: &SharedState,
    session: Session,
    reservation: Reservation,
    agent: &Agent,
    opts: StartOptions,
) -> ApiResult<Session> {
    let StartOptions {
        resume,
        cols,
        rows,
        prompt,
        handoff,
        bypass,
        inject,
    } = opts;
    // Resumed rows go back to `starting` before the process exists, so a
    // fast exit can never be overwritten by this update.
    let session = if resume {
        let store = state.store.clone();
        let id = session.id.clone();
        let s = crate::api::blocking(move || {
            Ok(store.modify_session(&id, |s| {
                s.status = SessionStatus::Starting;
                s.ended_at = None;
                s.exit_code = None;
                s.stopped_by_user = false;
                s.last_activity_at = now_ms();
            })?)
        })
        .await?;
        state.emit(ServerEvent::SessionUpdated { session: s.clone() });
        s
    } else {
        session
    };
    let st = state.clone();
    let (s2, a2, h2) = (session.clone(), agent.clone(), handoff.clone());
    // All touch the filesystem (launch files, shim parsing, the token file).
    let (integ, command, login) = crate::api::blocking(move || {
        let integ = integrate(&st, &s2, &a2, h2.as_deref(), inject);
        let command = a2.command(&LaunchContext {
            agent_session_id: s2.agent_session_id.as_deref(),
            resume,
            args_before: &integ.args_before,
            args_after: &integ.args_after,
            bypass_permissions: bypass,
        });
        Ok((integ, command, login_env(&a2, &st.paths)))
    })
    .await?;
    let command = match command {
        Ok(c) => c,
        Err(e) => {
            mark_failed(state, &session.id).await?;
            return Err(agent_error(e));
        }
    };
    let prompt = match (prompt, &handoff) {
        (Some(p), _) => Some(p),
        (None, Some(_)) if agent.id != "shell" => Some(continue_prompt(
            integ.inject,
            &integ.memory_file.with_file_name(HANDOFF_FILE),
        )),
        _ => None,
    };
    let home = state.paths.home().display().to_string();
    let mut env = vec![
        ("BLIRP_SESSION_ID".to_string(), session.id.clone()),
        ("BLIRP_PROJECT_ID".to_string(), session.project_id.clone()),
        ("BLIRP_HOME".to_string(), home),
        (
            "BLIRP_MEMORY_FILE".to_string(),
            integ.memory_file.display().to_string(),
        ),
    ];
    if session.worktree.is_some()
        && let Some(port) = allocate_free_port()
    {
        env.push(("BLIRP_PORT".to_string(), port.to_string()));
    }
    let (term_env, term_remove) =
        terminal_env(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
    env.extend(term_env);
    env.extend(integ.env);
    env.extend(command.env);
    env.extend(login);
    let spawn = SpawnRequest {
        program: command.program,
        args: command.args,
        cwd: PathBuf::from(&session.cwd),
        env,
        env_remove: ENV_REMOVE
            .iter()
            .map(|s| s.to_string())
            .chain(term_remove)
            .collect(),
        cols: cols.unwrap_or(DEFAULT_COLS).clamp(10, 1000),
        rows: rows.unwrap_or(DEFAULT_ROWS).clamp(4, 1000),
    };

    let st = state.clone();
    let sid = session.id.clone();
    let spawned = tokio::task::spawn_blocking(move || {
        let on_exit_state = st.clone();
        let on_exit_id = sid.clone();
        Terminal::spawn(&sid, spawn, move |term, info| {
            on_exit(&on_exit_state, &on_exit_id, term, info)
        })
    })
    .await
    .map_err(|e| ApiError::internal("spawning session", e))?;

    let term = match spawned {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(session = %session.id, error = %format!("{e:#}"), "session failed to start");
            mark_failed(state, &session.id).await?;
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "spawn_failed",
                format!("could not start {}: {e:#}", agent.display_name),
            ));
        }
    };
    reservation.fill(term.clone());
    // A process that exited before registration already ran on_exit, whose
    // removal found nothing to remove.
    if term.has_exited() {
        state.terminals.remove(&term);
    }

    if let Some(prompt) = prompt.filter(|p| !p.trim().is_empty()) {
        tokio::spawn(type_prompt(term, prompt));
    }
    Ok(session)
}

/// Headless login for the agent's process: claude gets the stored
/// `claude setup-token` token (read now, so a token set while the daemon
/// runs is used), no other agent gets anything.
fn login_env(agent: &Agent, paths: &blirp_core::paths::Paths) -> Option<(String, String)> {
    if agent.id == "claude" {
        blirp_core::claude_token::launch_env(paths)
    } else {
        None
    }
}

/// A launch or resume that could not start its process: the row (already
/// `starting`) ends as `failed`.
async fn mark_failed(state: &SharedState, id: &str) -> ApiResult<()> {
    let store = state.store.clone();
    let id = id.to_string();
    let failed = crate::api::blocking(move || {
        Ok(store.modify_session(&id, |s| {
            s.status = SessionStatus::Failed;
            s.ended_at = Some(now_ms());
        })?)
    })
    .await?;
    state.emit(ServerEvent::SessionUpdated { session: failed });
    Ok(())
}

/// `POST /api/sessions/:id/worktree/remove` (blocking): remove the session's
/// git worktree once the session has ended. Uncommitted changes or untracked
/// files make it refuse (409 `worktree_dirty`) unless `force`; the branch is
/// kept either way. Only folders under `BLIRP_HOME/worktrees` are touched,
/// whatever a (replicated) row says.
pub fn remove_worktree(state: &SharedState, id: &str, force: bool) -> ApiResult<Session> {
    let session = state
        .store
        .get_session(id)?
        .ok_or_else(|| ApiError::not_found("session"))?;
    if session.machine_id != state.machine.id {
        return Err(ApiError::bad_request(
            "the worktree is on another machine; remove it there",
        ));
    }
    let wt = session
        .worktree
        .clone()
        .ok_or_else(|| ApiError::conflict("no_worktree", "the session has no worktree"))?;
    if session.status.is_live()
        || state.terminals.get(id).is_some()
        || state.harness.get_live(id).is_some()
    {
        return Err(ApiError::conflict(
            "session_live",
            "the session is running; stop it first",
        ));
    }
    let wt = PathBuf::from(wt);
    let root = dunce::canonicalize(state.paths.worktrees_dir())
        .map_err(|e| ApiError::internal("locating the worktrees folder", e))?;
    if wt.is_dir() {
        let wt =
            dunce::canonicalize(&wt).map_err(|e| ApiError::internal("locating the worktree", e))?;
        if !wt.starts_with(&root) || wt == root {
            return Err(ApiError::bad_request(format!(
                "{} is not a blirp worktree",
                wt.display()
            )));
        }
        let info = git::repo_info(&wt)
            .map_err(|e| ApiError::internal("inspecting the worktree", e))?
            .ok_or_else(|| ApiError::conflict("not_git", "the worktree is not a git work tree"))?;
        if !force {
            let changes = git::status(&wt)
                .map_err(|e| ApiError::internal("reading worktree status", e))?
                .entries
                .len();
            if changes > 0 {
                return Err(ApiError::conflict(
                    "worktree_dirty",
                    format!(
                        "the worktree has {changes} uncommitted change(s); commit them or remove with force"
                    ),
                ));
            }
        }
        git::worktree_remove(&info.main_root, &wt, force).map_err(|e| {
            ApiError::new(
                StatusCode::CONFLICT,
                "worktree_remove_failed",
                format!("git worktree remove failed: {e}"),
            )
        })?;
    } else {
        // Already gone: let git forget it.
        for repo in state
            .store
            .local_roots(&session.project_id, &state.machine.id)?
        {
            if let Err(e) = git::worktree_prune(&repo) {
                tracing::debug!(repo = %repo.display(), error = %e, "git worktree prune failed");
            }
        }
    }
    let updated = state.store.modify_session(id, |s| s.worktree = None)?;
    state.emit(ServerEvent::SessionUpdated {
        session: updated.clone(),
    });
    Ok(updated)
}

/// Type `prompt` once the agent's output has settled with no dialog on
/// screen, then press Enter. While any dialog is visible nothing is typed
/// (the user answers it); one that stays open 10 min drops the prompt.
async fn type_prompt(term: Arc<Terminal>, prompt: String) {
    let begin = Instant::now();
    loop {
        if term.has_exited() {
            return;
        }
        let settled = term
            .last_output()
            .is_some_and(|t| t.elapsed() >= PROMPT_SETTLE);
        if is_dialog(&term.screen_text()) {
            if begin.elapsed() >= PROMPT_GATE_MAX_WAIT {
                tracing::info!(session = %term.session_id, "initial prompt dropped: a dialog stayed open");
                return;
            }
        } else if settled || begin.elapsed() >= PROMPT_MAX_WAIT {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut bytes = Vec::with_capacity(prompt.len() + 16);
    if term.bracketed_paste() {
        // Pasted as one block so embedded newlines do not submit early.
        bytes.extend(b"\x1b[200~");
        bytes.extend(prompt.as_bytes());
        bytes.extend(b"\x1b[201~");
    } else {
        bytes.extend(prompt.replace("\r\n", "\n").replace('\n', "\r").as_bytes());
    }
    term.write(bytes);
    // Some TUIs drop an Enter that arrives in the same read as a paste.
    tokio::time::sleep(Duration::from_millis(150)).await;
    // A dialog that popped up meanwhile gets no Enter from us.
    if is_dialog(&term.screen_text()) {
        tracing::info!(session = %term.session_id, "initial prompt not submitted: a dialog opened");
        return;
    }
    term.write(b"\r".to_vec());
}

/// Runs on the PTY waiter thread when the session process exits. The exit is
/// recorded before the terminal leaves the registry, so a resume (which can
/// only start once it is gone) never has its fresh status overwritten.
fn on_exit(state: &SharedState, session_id: &str, term: &Arc<Terminal>, info: ExitInfo) {
    record_exit(state, session_id, info);
    state.terminals.remove(term);
}

fn record_exit(state: &SharedState, session_id: &str, info: ExitInfo) {
    let now = now_ms();
    match state.store.modify_session(session_id, |s| {
        s.status = info.status;
        s.exit_code = info.code;
        s.stopped_by_user = info.stopped_by_user;
        s.ended_at = Some(now);
        s.last_activity_at = now;
    }) {
        Ok(s) => {
            state.emit(ServerEvent::SessionUpdated { session: s });
            // Ended sessions are distilled right away (§9 trigger).
            state.distiller.enqueue_ended(session_id);
        }
        Err(e) => {
            tracing::error!(session = %session_id, error = %e, "recording session exit failed")
        }
    }
}

/// POST /api/sessions/:id/stop
pub fn stop(state: &SharedState, id: &str) -> ApiResult<()> {
    if state.harness.get_live(id).is_some() {
        state
            .harness
            .stop_session(id)
            .map_err(|e| ApiError::internal("stopping harness session", e))?;
        state.distiller.enqueue_ended(id);
        return Ok(());
    }
    if let Ok(Some(sess)) = state.store.get_session(id)
        && sess.engine_kind != EngineKind::Pty
        && sess.status.is_live()
    {
        state
            .harness
            .stop_session(id)
            .map_err(|e| ApiError::internal("stopping harness session", e))?;
        state.distiller.enqueue_ended(id);
        return Ok(());
    }
    let term = state
        .terminals
        .get(id)
        .ok_or_else(|| ApiError::conflict("not_running", "session is not running"))?;
    term.kill();
    Ok(())
}

/// Apply OSC 7501 status, OSC 9/99/777 notification attention, and the output
/// heuristic (§7) to every live session and persist changes. `last` remembers
/// what was reported so unchanged sessions cost no database write.
pub fn refresh_statuses(state: &SharedState, last: &mut HashMap<String, SessionStatus>) {
    let now = Instant::now();
    let terms = state.terminals.all();
    last.retain(|id, _| terms.iter().any(|t| &t.session_id == id));
    for term in terms {
        let snap = term.status_snapshot(now);
        if snap.exited {
            continue;
        }
        term.answer_stale_queries(now);

        if let Some(osc) = snap.osc_status {
            let status = osc.to_session_status();
            if !snap.osc_changed && last.get(&term.session_id) == Some(&status) {
                continue;
            }
            let mut changed = false;
            let result = state.store.modify_session(&term.session_id, |s| {
                if s.ended_at.is_some() {
                    return;
                }
                if s.status != status {
                    s.status = status;
                    s.last_activity_at = now_ms();
                    changed = true;
                }
            });
            match result {
                Ok(s) => {
                    last.insert(term.session_id.clone(), status);
                    if changed {
                        state.emit(ServerEvent::SessionUpdated { session: s });
                    }
                }
                Err(e) => {
                    tracing::warn!(session = %term.session_id, error = %e, "updating session status failed");
                }
            }
            continue;
        }

        // Non-OSC session: handle notification-to-Waiting first before the
        // heuristic, and arm notify_waiting when this tick moved a non-Waiting
        // session into Waiting or re-claims a Waiting row we already own
        // (notify_released or RIS clearing OSC ownership), never stealing
        // hook-owned Waiting.
        if snap.notify_pending {
            let mut moved_to_waiting = false;
            let mut arm_notify = false;
            let result = state.store.modify_session(&term.session_id, |s| {
                if s.ended_at.is_some() {
                    return;
                }
                if s.status == SessionStatus::Waiting {
                    if snap.notify_released || snap.osc_changed {
                        arm_notify = true;
                    }
                } else if s.status.is_live() || snap.osc_changed {
                    s.status = SessionStatus::Waiting;
                    s.last_activity_at = now_ms();
                    moved_to_waiting = true;
                    arm_notify = true;
                }
            });
            match result {
                Ok(s) => {
                    if arm_notify {
                        term.arm_notify_wait();
                        last.insert(term.session_id.clone(), SessionStatus::Waiting);
                    }
                    if moved_to_waiting {
                        state.emit(ServerEvent::SessionUpdated { session: s });
                    }
                }
                Err(e) => {
                    tracing::warn!(session = %term.session_id, error = %e, "updating session status failed");
                }
            }
            continue;
        }

        if snap.notify_waiting {
            continue;
        }

        let status = snap.activity;
        if !snap.osc_changed && !snap.notify_released && last.get(&term.session_id) == Some(&status)
        {
            continue;
        }
        let mut changed = false;
        let result = state.store.modify_session(&term.session_id, |s| {
            if s.ended_at.is_some() {
                return;
            }
            // Exits and hook-driven statuses (waiting) are owned elsewhere unless
            // a notification-driven wait was released or RIS cleared OSC ownership.
            let can_update = if s.status == SessionStatus::Waiting {
                snap.notify_released || snap.osc_changed
            } else {
                s.status.is_live() || snap.osc_changed
            };
            if can_update && s.status != status {
                s.status = status;
                s.last_activity_at = now_ms();
                changed = true;
            }
        });
        match result {
            Ok(s) => {
                last.insert(term.session_id.clone(), status);
                if changed {
                    state.emit(ServerEvent::SessionUpdated { session: s });
                }
            }
            Err(e) => {
                tracing::warn!(session = %term.session_id, error = %e, "updating session status failed");
            }
        }
    }
}

/// On startup: sessions that claim a live process from a previous daemon run
/// have lost it. External sessions (ingested, §8) never had one.
pub fn mark_detached(state: &SharedState) -> anyhow::Result<()> {
    let live = state.store.live_sessions_on(&state.machine.id)?;
    for s in live
        .into_iter()
        .filter(|s| s.origin == SessionOrigin::Blirp)
    {
        state.store.modify_session(&s.id, |s| {
            s.status = SessionStatus::Detached;
        })?;
        tracing::info!(session = %s.id, "marked detached after daemon restart");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Captured screens (tests/fixtures/screens): dialogs must hold the
    /// initial prompt back, normal input screens must not.
    #[test]
    fn dialogs_hold_the_prompt_back() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/screens");
        let screen = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        for dialog in [
            "claude-mcp-server.txt",
            "claude-trust.txt",
            "claude-permission.txt",
            "claude-theme.txt",
            "codex-trust.txt",
            "generic-yes-no.txt",
        ] {
            assert!(super::is_dialog(&screen(dialog)), "{dialog}");
        }
        for input in ["claude-input.txt", "codex-input.txt", "shell-input.txt"] {
            assert!(!super::is_dialog(&screen(input)), "{input}");
        }
    }

    #[test]
    fn only_claude_gets_the_login_token() {
        use blirp_core::claude_token;
        let dir = tempfile::tempdir().unwrap();
        let paths = blirp_core::paths::Paths::at(dir.path());
        claude_token::store(&paths, "tok").unwrap();
        let mut cfg = blirp_core::config::Config::default();
        cfg.agents.custom.push(blirp_core::config::CustomAgent {
            name: "claude".into(),
            command: "claude".into(),
            args: Vec::new(),
        });
        for id in ["codex", "opencode", "gemini", "shell", "custom:claude"] {
            let agent = crate::agents::Agent::resolve(id, &cfg).unwrap();
            assert_eq!(super::login_env(&agent, &paths), None, "{id}");
        }
        let claude = crate::agents::Agent::resolve("claude", &cfg).unwrap();
        // A daemon whose own environment sets the token passes that on instead.
        let want = std::env::var_os(claude_token::ENV)
            .filter(|v| !v.is_empty())
            .is_none()
            .then(|| (claude_token::ENV.to_string(), "tok".to_string()));
        assert_eq!(super::login_env(&claude, &paths), want);
    }

    #[test]
    fn worktree_names() {
        let n = super::worktree_name().unwrap();
        let parts: Vec<&str> = n.split('-').collect();
        assert_eq!(parts.len(), 3, "{n}");
        assert_eq!(parts[2].len(), 4);
        assert!(parts[2].chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn terminal_env_names_blirp_and_sets_a_locale_only_without_one() {
        let get = |env: &[(String, String)], k: &str| {
            env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
        };
        let (env, remove) = super::terminal_env(|_| false);
        assert_eq!(get(&env, "TERM").as_deref(), Some("xterm-256color"));
        assert_eq!(get(&env, "TERM_PROGRAM").as_deref(), Some("blirp"));
        let want = if cfg!(target_os = "linux") {
            Some("C.UTF-8")
        } else if cfg!(unix) {
            Some("en_US.UTF-8")
        } else {
            None
        };
        assert_eq!(get(&env, "LANG").as_deref(), want);
        assert!(remove.iter().any(|k| k == "WT_SESSION"));
        assert!(!remove.iter().any(|k| k == "GIT_ASKPASS"));
        // Any locale variable, UTF-8 or not, is the user's choice.
        for var in ["LANG", "LC_ALL", "LC_CTYPE"] {
            let (env, _) = super::terminal_env(|k| k == var);
            assert_eq!(get(&env, "LANG"), None, "{var}");
        }
        // VS Code's askpass needs the variables that are removed.
        let (_, remove) = super::terminal_env(|k| k == "VSCODE_GIT_ASKPASS_NODE");
        assert!(remove.iter().any(|k| k == "GIT_ASKPASS"));
    }

    #[test]
    fn bootstrap_worktree_copies_allowed_and_rejects_escape() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(repo.join(".blirp")).unwrap();
        std::fs::create_dir_all(repo.join("config")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();

        std::fs::write(dir.path().join("escape"), "secret-outside").unwrap();
        std::fs::write(repo.join(".env"), "API_KEY=dev\n").unwrap();
        std::fs::write(repo.join("config/local.json"), "{\"ok\":true}\n").unwrap();
        std::fs::write(repo.join("existing.txt"), "from-repo").unwrap();
        std::fs::write(wt.join("existing.txt"), "already-in-wt").unwrap();
        std::fs::write(
            repo.join(".worktreeinclude"),
            "# comment\n.env\n../escape\nexisting.txt\n/etc/passwd\n.git/config\n",
        )
        .unwrap();
        std::fs::write(
            repo.join(".blirp/worktree.toml"),
            "[worktree]\ncopy_files = [\"config/local.json\"]\n",
        )
        .unwrap();

        super::bootstrap_worktree_files(&repo, &wt);

        assert_eq!(
            std::fs::read_to_string(wt.join(".env")).unwrap(),
            "API_KEY=dev\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("config/local.json")).unwrap(),
            "{\"ok\":true}\n"
        );
        // Never overwrite existing files in worktree.
        assert_eq!(
            std::fs::read_to_string(wt.join("existing.txt")).unwrap(),
            "already-in-wt"
        );
        // Escape path must not be copied.
        assert!(!wt.join("../escape_copied").exists());
        assert!(!wt.join("escape").exists());
    }

    #[test]
    fn bootstrap_worktree_rejects_case_insensitive_git_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let wt = dir.path().join("wt");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(repo.join(".GIT")).unwrap();
        std::fs::create_dir_all(repo.join("sub").join(".Git")).unwrap();
        std::fs::create_dir_all(repo.join("safe")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        std::fs::write(repo.join(".GIT").join("config"), "evil-git-config").unwrap();
        std::fs::write(repo.join("sub").join(".Git").join("hooks"), "evil-hook").unwrap();
        std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();
        std::fs::write(repo.join("safe").join("payload.txt"), "payload").unwrap();

        // Create a source symlink escaping repo and a destination symlink dir escaping worktree.
        #[cfg(unix)]
        let symlinks_created = {
            std::os::unix::fs::symlink(outside.join("secret.txt"), repo.join("leak.txt")).unwrap();
            std::os::unix::fs::symlink(&outside, wt.join("safe")).unwrap();
            true
        };
        #[cfg(windows)]
        let symlinks_created = {
            let f = std::os::windows::fs::symlink_file(
                outside.join("secret.txt"),
                repo.join("leak.txt"),
            );
            let d = std::os::windows::fs::symlink_dir(&outside, wt.join("safe"));
            f.is_ok() && d.is_ok()
        };

        std::fs::write(
            repo.join(".worktreeinclude"),
            ".GIT/config\nsub/.Git/hooks\nleak.txt\nsafe/payload.txt\n",
        )
        .unwrap();

        super::bootstrap_worktree_files(&repo, &wt);

        assert!(!wt.join(".GIT").join("config").exists());
        assert!(!wt.join("sub").join(".Git").join("hooks").exists());
        if symlinks_created {
            assert!(!wt.join("leak.txt").exists());
            assert!(!outside.join("payload.txt").exists());
        }
    }

    fn test_session_state(
        session_id: &str,
        initial_status: blirp_core::model::SessionStatus,
    ) -> (tempfile::TempDir, crate::state::SharedState) {
        use blirp_core::config::Config;
        use blirp_core::model::{EngineKind, Machine, MachineRole, Session, SessionOrigin};
        use blirp_core::paths::Paths;
        use blirp_core::store::Store;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let work_dir = dir.path().join("work");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        let paths = Paths::at(&data_dir);
        let store = Arc::new(Store::open(&paths.db_file()).unwrap());
        let machine = Machine {
            id: "m1".into(),
            name: "test-machine".into(),
            os: "test".into(),
            role: MachineRole::Standalone,
            last_seen: 0,
            revoked: false,
        };
        store.upsert_machine(&machine).unwrap();
        let project = store
            .register_project("m1", &work_dir, Some("proj"))
            .unwrap();
        let session = Session {
            id: session_id.into(),
            project_id: project.id,
            machine_id: "m1".into(),
            agent: "claude".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: work_dir.display().to_string(),
            title: None,
            status: initial_status,
            branch: None,
            worktree: None,
            transcript_path: None,
            started_at: 0,
            ended_at: None,
            last_activity_at: 0,
            exit_code: None,
            summary: None,
            distilled_through_seq: blirp_core::model::NOT_DISTILLED,
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: 0.0,
            parent_session_id: None,
            stopped_by_user: false,
            title_updated_at: 0,
            project_updated_at: 0,
            compacted_at: None,
            context_near_full_at: None,
            engine_kind: EngineKind::Pty,
            provider_id: None,
            model_id: None,
            effort: None,
            permission_mode: None,
            context_used: 0,
            context_limit: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            spawned_by_tool_call_id: None,
            agent_type: None,
            code_mode: false,
        };
        store.insert_session(&session).unwrap();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let state = Arc::new(crate::state::AppState::new(
            paths,
            store,
            Config::default(),
            machine,
            "tok".into(),
            47770,
            rx,
        ));
        (dir, state)
    }

    #[test]
    fn env_remove_strips_blirp_mcp_control() {
        assert!(super::ENV_REMOVE.contains(&"BLIRP_MCP_CONTROL"));
    }

    #[test]
    fn refresh_statuses_osc_7501_transitions_and_hook_override() {
        use blirp_core::model::SessionStatus;
        use std::collections::HashMap;

        let (_dir, state) = test_session_state("s-osc", SessionStatus::Starting);
        let term = crate::pty::Terminal::new_dummy_for_test("s-osc");
        let res = state.terminals.reserve("s-osc").unwrap();
        res.fill(term.clone());
        let mut last = HashMap::new();

        for (seq, want) in [
            (&b"\x1b]7501;working\x07"[..], SessionStatus::Working),
            (b"\x1b]7501;idle\x07", SessionStatus::Idle),
            (b"\x1b]7501;blocked\x07", SessionStatus::Waiting),
            (b"\x1b]7501;done\x07", SessionStatus::Idle),
            (b"\x1b]7501;error\x07", SessionStatus::Failed),
        ] {
            term.feed_output(seq);
            super::refresh_statuses(&state, &mut last);
            let row = state.store.get_session("s-osc").unwrap().unwrap();
            assert_eq!(row.status, want, "{seq:?}");
            assert_eq!(row.ended_at, None);
        }

        // RIS releases OSC ownership and moves OSC-set Failed (ended_at=None)
        // back to the output heuristic.
        term.feed_output(b"\x1bc");
        super::refresh_statuses(&state, &mut last);
        let row = state.store.get_session("s-osc").unwrap().unwrap();
        assert_eq!(row.status, SessionStatus::Working);
        assert_eq!(row.ended_at, None);

        // Repeated OSC 7501 working clears hook-set Waiting even when `last`
        // already cached Working.
        term.feed_output(b"\x1b]7501;working\x07");
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-osc").unwrap().unwrap().status,
            SessionStatus::Working
        );

        state
            .store
            .modify_session("s-osc", |s| {
                s.status = SessionStatus::Waiting;
            })
            .unwrap();
        // Without a new OSC emission, hook-set Waiting is preserved.
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-osc").unwrap().unwrap().status,
            SessionStatus::Waiting
        );

        // Emitting OSC 7501 working again bypasses `last` and clears Waiting.
        term.feed_output(b"\x1b]7501;working\x07");
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-osc").unwrap().unwrap().status,
            SessionStatus::Working
        );
    }

    #[test]
    fn refresh_statuses_never_overwrites_real_ended_session() {
        use blirp_core::model::SessionStatus;
        use std::collections::HashMap;

        let (_dir, state) = test_session_state("s-ended", SessionStatus::Working);
        let term = crate::pty::Terminal::new_dummy_for_test("s-ended");
        let res = state.terminals.reserve("s-ended").unwrap();
        res.fill(term.clone());
        let mut last = HashMap::new();

        // Simulate a real process exit recorded in the store.
        state
            .store
            .modify_session("s-ended", |s| {
                s.status = SessionStatus::Failed;
                s.ended_at = Some(12345);
            })
            .unwrap();

        term.feed_output(b"\x1b]7501;working\x07");
        super::refresh_statuses(&state, &mut last);
        let row = state.store.get_session("s-ended").unwrap().unwrap();
        assert_eq!(row.status, SessionStatus::Failed);
        assert_eq!(row.ended_at, Some(12345));

        term.feed_output(b"\x1bc\x1b]9;still ended\x07");
        super::refresh_statuses(&state, &mut last);
        let row = state.store.get_session("s-ended").unwrap().unwrap();
        assert_eq!(row.status, SessionStatus::Failed);
        assert_eq!(row.ended_at, Some(12345));
    }

    #[test]
    fn refresh_statuses_notification_raises_and_clears_waiting_without_stealing_hook() {
        use blirp_core::model::SessionStatus;
        use std::collections::HashMap;
        use std::time::{Duration, Instant};

        // Case 1: Notification on Idle raises Waiting, client_input clears it.
        let (_dir, state) = test_session_state("s-notify", SessionStatus::Idle);
        let term = crate::pty::Terminal::new_dummy_for_test("s-notify");
        let res = state.terminals.reserve("s-notify").unwrap();
        res.fill(term.clone());
        let mut last = HashMap::new();
        last.insert("s-notify".to_string(), SessionStatus::Idle);

        term.feed_output(b"\x1b]9;Needs your input\x07");
        // Backdate last_output so heuristic activity is Idle.
        term.set_last_output(Some(Instant::now() - Duration::from_secs(10)));
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-notify").unwrap().unwrap().status,
            SessionStatus::Waiting
        );

        // Stays Waiting across ticks until user input or later output.
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-notify").unwrap().unwrap().status,
            SessionStatus::Waiting
        );

        // User input releases Waiting back to heuristic Idle.
        term.client_input(b"\r".to_vec());
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-notify").unwrap().unwrap().status,
            SessionStatus::Idle
        );

        // Case 2: Notification on already-Waiting (hook-owned) session must NOT
        // arm notify_waiting, so subsequent output does NOT clear Waiting.
        state
            .store
            .modify_session("s-notify", |s| {
                s.status = SessionStatus::Waiting;
            })
            .unwrap();
        term.feed_output(b"\x1b]777;notify;Hook;Still waiting\x07");
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-notify").unwrap().unwrap().status,
            SessionStatus::Waiting
        );

        // Subsequent non-notification output must NOT clear hook-owned Waiting.
        term.feed_output(b"spinner redraw\r\n");
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-notify").unwrap().unwrap().status,
            SessionStatus::Waiting
        );
    }

    #[test]
    fn refresh_statuses_second_notification_after_release_does_not_stick_waiting() {
        use blirp_core::model::SessionStatus;
        use std::collections::HashMap;

        let (_dir, state) = test_session_state("s-h1", SessionStatus::Idle);
        let term = crate::pty::Terminal::new_dummy_for_test("s-h1");
        let res = state.terminals.reserve("s-h1").unwrap();
        res.fill(term.clone());
        let mut last = HashMap::new();

        // First notification -> tick moves to Waiting and arms notify_waiting.
        term.feed_output(b"\x1b]9;First prompt\x07");
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-h1").unwrap().unwrap().status,
            SessionStatus::Waiting
        );

        // Output releases notify_waiting (notify_released = true), then a second
        // notification arrives before the next tick.
        term.feed_output(b"working...\r\n");
        term.feed_output(b"\x1b]9;Second prompt\x07");
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-h1").unwrap().unwrap().status,
            SessionStatus::Waiting
        );

        // Subsequent output + tick must cleanly release Waiting.
        term.feed_output(b"continuing...\r\n");
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-h1").unwrap().unwrap().status,
            SessionStatus::Working
        );
    }

    #[test]
    fn refresh_statuses_ris_while_notify_waiting_leaves_waiting() {
        use blirp_core::model::SessionStatus;
        use std::collections::HashMap;

        let (_dir, state) = test_session_state("s-h2", SessionStatus::Idle);
        let term = crate::pty::Terminal::new_dummy_for_test("s-h2");
        let res = state.terminals.reserve("s-h2").unwrap();
        res.fill(term.clone());
        let mut last = HashMap::new();

        term.feed_output(b"\x1b]9;Waiting now\x07");
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-h2").unwrap().unwrap().status,
            SessionStatus::Waiting
        );

        // RIS while notify_waiting is armed must release Waiting on the next tick.
        term.feed_output(b"\x1bc");
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-h2").unwrap().unwrap().status,
            SessionStatus::Working
        );
    }

    #[test]
    fn refresh_statuses_ris_plus_notification_in_same_chunk_transfers_waiting_ownership() {
        use blirp_core::model::SessionStatus;
        use std::collections::HashMap;
        use std::time::{Duration, Instant};

        let (_dir, state) = test_session_state("s-m1", SessionStatus::Working);
        let term = crate::pty::Terminal::new_dummy_for_test("s-m1");
        let res = state.terminals.reserve("s-m1").unwrap();
        res.fill(term.clone());
        let mut last = HashMap::new();

        // OSC 7501 blocked sets Waiting.
        term.feed_output(b"\x1b]7501;blocked\x07");
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-m1").unwrap().unwrap().status,
            SessionStatus::Waiting
        );

        // RIS + OSC 9 in the same chunk transfers Waiting ownership to notify_waiting.
        term.feed_output(b"\x1bc\x1b]9;Need approval\x07");
        term.set_last_output(Some(Instant::now() - Duration::from_secs(10)));
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-m1").unwrap().unwrap().status,
            SessionStatus::Waiting
        );

        // User input then cleanly releases Waiting.
        term.client_input(b"\r".to_vec());
        super::refresh_statuses(&state, &mut last);
        assert_eq!(
            state.store.get_session("s-m1").unwrap().unwrap().status,
            SessionStatus::Idle
        );
    }
}
