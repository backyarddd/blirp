//! `POST /api/sessions/:id/open {target}` and `POST /api/projects/:id/open
//! {target, path}`: show a session's or project's folder in the OS file
//! manager or the user's editor. The program is spawned detached (no
//! console window); the request returns once it started and did not fail
//! right away. Terminal editors are never used: the daemon has no terminal
//! to show them in.

use super::{Admin, ApiError, ApiJson, ApiPath, ApiResult, blocking};
use crate::state::SharedState;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use blirp_core::model::{OpenProject, OpenSession, OpenTarget};
use blirp_core::process;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/sessions/{id}/open", post(open))
        .route("/api/projects/{id}/open", post(open_project))
}

/// Only this machine's folders of the project, or its blirp workspace:
/// the path is never an arbitrary folder chosen by the caller.
async fn open_project(
    State(s): State<SharedState>,
    _: Admin,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<OpenProject>,
) -> ApiResult<StatusCode> {
    let st = s.clone();
    blocking(move || {
        let project = st.store.live_project(&id)?;
        let wanted = blirp_core::paths::path_key(std::path::Path::new(&body.path));
        let mut allowed = st.store.local_roots(&id, &st.machine.id)?;
        if !project.chats
            && let Ok(ws) = st.paths.workspace_dir(&id)
        {
            allowed.push(ws);
        }
        let dir = allowed
            .into_iter()
            .find(|p| blirp_core::paths::path_key(p) == wanted)
            .ok_or_else(|| {
                ApiError::bad_request("path is not a folder of this project on this machine")
            })?;
        open_dir(dir, body.target)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn open(
    State(s): State<SharedState>,
    _: Admin,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<OpenSession>,
) -> ApiResult<StatusCode> {
    // Opens a window on this machine's desktop: its own app or CLI only.
    let st = s.clone();
    blocking(move || {
        let session = st
            .store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        if session.machine_id != st.machine.id {
            return Err(ApiError::bad_request(
                "the session's folder is on another machine",
            ));
        }
        match body.path.as_deref() {
            None => open_dir(PathBuf::from(&session.cwd), body.target),
            Some(p) => {
                let (resolved, _) = super::harness::resolve_session_path(&st, &session, Some(p))?;
                open_path(resolved, body.target, body.line)
            }
        }
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn editor_basename(program: &OsStr) -> String {
    let s = program.to_string_lossy();
    let base = s.rsplit(['/', '\\']).next().unwrap_or(&s);
    let lower = base.to_ascii_lowercase();
    lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .unwrap_or(&lower)
        .to_string()
}

#[derive(Debug, PartialEq, Eq)]
enum OpenCommand {
    /// Standard argv command (may be wrapped via `wrap_for_platform`, e.g. `code.cmd`).
    Args {
        program: OsString,
        args: Vec<OsString>,
    },
    /// Windows `explorer.exe` with a single pre-quoted `raw_arg` command-line
    /// fragment so spaces work and commas cannot inject Explorer flags.
    #[cfg(windows)]
    WindowsExplorerRaw(String),
}

#[cfg_attr(not(windows), allow(dead_code))]
fn validate_explorer_path(path: &Path) -> ApiResult<()> {
    let s = path
        .to_str()
        .ok_or_else(|| ApiError::bad_request("path is not valid Unicode"))?;
    if s.contains(['"', '\r', '\n', '\0']) {
        return Err(ApiError::bad_request(
            "path contains characters not allowed by Windows Explorer",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn build_file_manager_command(path: &Path, is_dir: bool) -> ApiResult<OpenCommand> {
    validate_explorer_path(path)?;
    let raw = if is_dir {
        format!("\"{}\"", path.display())
    } else {
        format!("/select,\"{}\"", path.display())
    };
    Ok(OpenCommand::WindowsExplorerRaw(raw))
}

#[cfg(not(windows))]
fn build_file_manager_command(path: &Path, is_dir: bool) -> ApiResult<OpenCommand> {
    if is_dir {
        let (program, mut args) = file_manager();
        args.push(path.as_os_str().to_os_string());
        Ok(OpenCommand::Args { program, args })
    } else if cfg!(target_os = "macos") {
        Ok(OpenCommand::Args {
            program: OsString::from("open"),
            args: vec![OsString::from("-R"), path.as_os_str().to_os_string()],
        })
    } else {
        let parent = path.parent().unwrap_or(path);
        Ok(OpenCommand::Args {
            program: OsString::from("xdg-open"),
            args: vec![parent.as_os_str().to_os_string()],
        })
    }
}

fn build_open_path_command(
    path: &Path,
    is_dir: bool,
    target: OpenTarget,
    line: Option<u32>,
    gui_editor: Option<(OsString, Vec<OsString>)>,
) -> ApiResult<OpenCommand> {
    match target {
        OpenTarget::Folder => build_file_manager_command(path, is_dir),
        OpenTarget::Editor => match gui_editor {
            Some((program, mut args)) => {
                if !is_dir && let Some(n) = line {
                    let base = editor_basename(&program);
                    match base.as_str() {
                        "code" | "cursor" | "codium" => {
                            args.push(OsString::from("--goto"));
                            let mut target_arg = path.as_os_str().to_os_string();
                            target_arg.push(format!(":{n}"));
                            args.push(target_arg);
                        }
                        "zed" | "subl" => {
                            let mut target_arg = path.as_os_str().to_os_string();
                            target_arg.push(format!(":{n}"));
                            args.push(target_arg);
                        }
                        _ => args.push(path.as_os_str().to_os_string()),
                    }
                } else {
                    args.push(path.as_os_str().to_os_string());
                }
                Ok(OpenCommand::Args { program, args })
            }
            None if is_dir => build_file_manager_command(path, true),
            None => Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "no_gui_editor",
                "no graphical editor found on PATH (set $VISUAL or $EDITOR, or install VS Code/Cursor/Zed)",
            )),
        },
    }
}

fn spawn_open_command(open_cmd: OpenCommand) -> ApiResult<()> {
    match open_cmd {
        OpenCommand::Args { program, args } => {
            // Shims (`code.cmd`) are wrapped like agent launches, with the
            // target path among the escaped arguments.
            let cmd = crate::agents::wrap_for_platform(std::path::Path::new(&program), args)
                .map_err(|e| {
                    ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "open_failed",
                        e.to_string(),
                    )
                })?;
            let name = cmd.program.to_string_lossy().into_owned();
            spawn_detached(name, cmd.std_command())
        }
        #[cfg(windows)]
        OpenCommand::WindowsExplorerRaw(raw) => {
            use std::os::windows::process::CommandExt;
            let mut cmd = process::command("explorer.exe");
            cmd.raw_arg(raw);
            spawn_detached("explorer.exe".to_string(), cmd)
        }
    }
}

/// Open a resolved file or directory with the OS file manager (revealing files)
/// or a GUI editor (passing line numbers where supported).
fn open_path(path: PathBuf, target: OpenTarget, line: Option<u32>) -> ApiResult<()> {
    let is_dir = path.is_dir();
    let gui_editor = match target {
        OpenTarget::Folder => None,
        OpenTarget::Editor => editor(),
    };
    let open_cmd = build_open_path_command(&path, is_dir, target, line, gui_editor)?;
    spawn_open_command(open_cmd)
}

/// Show `dir` with the file manager or the editor (404 `folder_missing`
/// when it no longer exists).
fn open_dir(dir: PathBuf, target: OpenTarget) -> ApiResult<()> {
    if !dir.is_dir() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "folder_missing",
            format!("folder {} does not exist", dir.display()),
        ));
    }
    let gui_editor = match target {
        OpenTarget::Folder => None,
        OpenTarget::Editor => editor(),
    };
    let open_cmd = build_open_path_command(&dir, true, target, None, gui_editor)?;
    spawn_open_command(open_cmd)
}

/// The platform's "show this folder" command.
#[cfg(not(windows))]
fn file_manager() -> (OsString, Vec<OsString>) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    (program.into(), Vec::new())
}

/// Graphical editors looked for on PATH when `$VISUAL` / `$EDITOR` name none.
const GUI_EDITORS: &[&str] = &["code", "cursor", "codium", "zed", "subl"];

/// `$VISUAL`, then `$EDITOR`, then a known graphical editor, whichever
/// resolves to a program and is not a terminal editor.
fn editor() -> Option<(OsString, Vec<OsString>)> {
    let from_env = ["VISUAL", "EDITOR"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find_map(|v| {
            let (program, args) = split_command(&v)?;
            if is_terminal_editor(&program, &args) {
                return None;
            }
            Some((process::which(&program)?, args))
        });
    let (path, args) = from_env.or_else(|| {
        GUI_EDITORS
            .iter()
            .find_map(|e| Some((process::which(e)?, Vec::new())))
    })?;
    let args = args.into_iter().map(OsString::from).collect();
    Some((path.into_os_string(), args))
}

/// Editors that need a terminal (vim, nano, emacs -nw, ...). Started by the
/// daemon they would run invisibly, with no terminal attached.
fn is_terminal_editor(program: &str, args: &[String]) -> bool {
    const TERMINAL: &[&str] = &[
        "vi",
        "vim",
        "nvim",
        "lvim",
        "view",
        "vim.basic",
        "vim.tiny",
        "nano",
        "rnano",
        "pico",
        "micro",
        "hx",
        "helix",
        "kak",
        "joe",
        "jed",
        "ne",
        "ed",
        "ex",
        "mg",
        "mcedit",
        "zile",
        "jove",
        "amp",
    ];
    // Windows paths too, whatever this platform's separator.
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let base = base.to_ascii_lowercase();
    let name = base.strip_suffix(".exe").unwrap_or(&base);
    let no_window = args
        .iter()
        .any(|a| matches!(a.as_str(), "-nw" | "-t" | "--tty" | "--no-window-system"));
    TERMINAL.contains(&name) || (name.starts_with("emacs") && no_window)
}

/// Split an editor variable (`code -w`, `"C:\Program Files\x\x.exe" -n`) into
/// program and arguments. A value that is itself an existing file is taken
/// whole, so unquoted paths with spaces work.
fn split_command(v: &str) -> Option<(String, Vec<String>)> {
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    if std::path::Path::new(v).is_file() {
        return Some((v.to_string(), Vec::new()));
    }
    let (program, rest) = match v.strip_prefix('"') {
        Some(q) => {
            let end = q.find('"')?;
            (q[..end].to_string(), &q[end + 1..])
        }
        None => {
            let mut parts = v.splitn(2, char::is_whitespace);
            let program = parts.next()?.to_string();
            (program, parts.next().unwrap_or(""))
        }
    };
    let args = rest.split_whitespace().map(str::to_string).collect();
    Some((program, args))
}

/// How long an opener may take to fail before the request succeeds anyway
/// (`xdg-open` / `open` hand over and exit; editors keep running).
const EARLY_EXIT: Duration = Duration::from_millis(1500);

/// Start `cmd` and report it failing at once (nothing to open with, no
/// desktop session); a thread reaps it when it exits later.
fn spawn_detached(name: String, mut cmd: std::process::Command) -> ApiResult<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| {
        tracing::warn!(program = %name, error = %e, "open: spawn failed");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "open_failed",
            format!("could not start {name}: {e}"),
        )
    })?;
    // explorer.exe exits with 1 even when it opened the folder.
    let checked = !name.to_ascii_lowercase().ends_with("explorer.exe");
    let deadline = Instant::now() + EARLY_EXIT;
    while checked && Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                tracing::warn!(program = %name, %status, "open: program failed");
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "open_failed",
                    format!(
                        "{name} could not open the folder ({status}); this machine may have no \
                         desktop session or no program to open folders with"
                    ),
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                tracing::debug!(program = %name, error = %e, "open: wait failed");
                break;
            }
        }
    }
    std::thread::spawn(move || {
        if let Err(e) = child.wait() {
            tracing::debug!(program = %name, error = %e, "open: wait failed");
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_editors_are_recognized() {
        let t = |p: &str, a: &[&str]| {
            is_terminal_editor(p, &a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert!(t("vim", &[]));
        assert!(t("/usr/bin/nvim", &[]));
        assert!(t(r"C:\Tools\Nano.EXE", &[]));
        assert!(t("emacs", &["-nw"]));
        assert!(t("emacsclient", &["-t"]));
        assert!(!t("emacs", &[]));
        assert!(!t("gvim", &[]));
        assert!(!t("code", &["-w"]));
        assert!(!t(r"C:\Program Files\Notepad++\notepad++.exe", &[]));
    }

    #[test]
    fn editor_variables_split() {
        let s = |v: &str| split_command(v);
        assert_eq!(s("code -w"), Some(("code".into(), vec!["-w".into()])));
        assert_eq!(s("  vim  "), Some(("vim".into(), vec![])));
        assert_eq!(
            s(r#""C:\Program Files\Ed\ed.exe" -n --x"#),
            Some((
                r"C:\Program Files\Ed\ed.exe".into(),
                vec!["-n".into(), "--x".into()]
            ))
        );
        assert_eq!(s(""), None);
        assert_eq!(s(r#""unterminated"#), None);
        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("my editor");
        std::fs::write(&spaced, "").unwrap();
        let whole = spaced.to_string_lossy().into_owned();
        assert_eq!(s(&whole), Some((whole.clone(), vec![])));
    }

    #[test]
    fn open_path_command_formats_editor_lines_and_folder_reveal() {
        let file = Path::new("/tmp/proj/src/main.rs");

        // code / cursor / codium (case-insensitive, stripping .exe / .cmd) -> --goto path:line
        for ed in [
            r"C:\Users\me\Code.CMD",
            r"C:\Tools\cursor.EXE",
            "/usr/bin/codium",
        ] {
            let cmd = build_open_path_command(
                file,
                false,
                OpenTarget::Editor,
                Some(42),
                Some((OsString::from(ed), vec![])),
            )
            .unwrap();
            assert_eq!(
                cmd,
                OpenCommand::Args {
                    program: OsString::from(ed),
                    args: vec![
                        OsString::from("--goto"),
                        OsString::from("/tmp/proj/src/main.rs:42"),
                    ],
                }
            );
        }

        // zed / subl -> path:line
        for ed in ["/usr/local/bin/zed", r"C:\Sublime\SUBL.EXE"] {
            let cmd = build_open_path_command(
                file,
                false,
                OpenTarget::Editor,
                Some(12),
                Some((OsString::from(ed), vec![])),
            )
            .unwrap();
            assert_eq!(
                cmd,
                OpenCommand::Args {
                    program: OsString::from(ed),
                    args: vec![OsString::from("/tmp/proj/src/main.rs:12")],
                }
            );
        }

        // Other editor -> plain path
        let cmd = build_open_path_command(
            file,
            false,
            OpenTarget::Editor,
            Some(12),
            Some((OsString::from("notepad++.exe"), vec![])),
        )
        .unwrap();
        assert_eq!(
            cmd,
            OpenCommand::Args {
                program: OsString::from("notepad++.exe"),
                args: vec![OsString::from("/tmp/proj/src/main.rs")],
            }
        );

        // Directory with editor -> plain path (ignores line)
        let dir = Path::new("/tmp/proj/src");
        let cmd = build_open_path_command(
            dir,
            true,
            OpenTarget::Editor,
            Some(12),
            Some((OsString::from("code"), vec![])),
        )
        .unwrap();
        assert_eq!(
            cmd,
            OpenCommand::Args {
                program: OsString::from("code"),
                args: vec![OsString::from("/tmp/proj/src")],
            }
        );

        // No GUI editor for a file -> 422 no_gui_editor (must never fall back to OS file opener)
        let err =
            build_open_path_command(file, false, OpenTarget::Editor, Some(12), None).unwrap_err();
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err.code, "no_gui_editor");

        // No GUI editor for a directory -> falls back to file manager
        let dir_fallback =
            build_open_path_command(dir, true, OpenTarget::Editor, None, None).unwrap();
        #[cfg(windows)]
        assert_eq!(
            dir_fallback,
            OpenCommand::WindowsExplorerRaw("\"/tmp/proj/src\"".into())
        );
        #[cfg(not(windows))]
        assert_eq!(
            dir_fallback,
            OpenCommand::Args {
                program: file_manager().0,
                args: vec![OsString::from("/tmp/proj/src")],
            }
        );

        // Folder target on file reveals/selects it
        let cmd = build_open_path_command(file, false, OpenTarget::Folder, None, None).unwrap();
        #[cfg(windows)]
        assert_eq!(
            cmd,
            OpenCommand::WindowsExplorerRaw("/select,\"/tmp/proj/src/main.rs\"".into())
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            cmd,
            OpenCommand::Args {
                program: OsString::from("open"),
                args: vec![
                    OsString::from("-R"),
                    OsString::from("/tmp/proj/src/main.rs")
                ],
            }
        );
        #[cfg(all(not(windows), not(target_os = "macos")))]
        assert_eq!(
            cmd,
            OpenCommand::Args {
                program: OsString::from("xdg-open"),
                args: vec![OsString::from("/tmp/proj/src")],
            }
        );
    }

    #[test]
    fn explorer_path_handles_spaces_commas_and_rejects_quotes() {
        let spaced_comma_file = Path::new(r"C:\Users\Alice Smith\proj,v2\my file,1.txt");
        let spaced_comma_dir = Path::new(r"C:\Users\Alice Smith\proj,v2");
        validate_explorer_path(spaced_comma_file).unwrap();
        validate_explorer_path(spaced_comma_dir).unwrap();

        #[cfg(windows)]
        {
            let reveal =
                build_open_path_command(spaced_comma_file, false, OpenTarget::Folder, None, None)
                    .unwrap();
            assert_eq!(
                reveal,
                OpenCommand::WindowsExplorerRaw(
                    r#"/select,"C:\Users\Alice Smith\proj,v2\my file,1.txt""#.into()
                )
            );

            let open_dir_cmd =
                build_open_path_command(spaced_comma_dir, true, OpenTarget::Folder, None, None)
                    .unwrap();
            assert_eq!(
                open_dir_cmd,
                OpenCommand::WindowsExplorerRaw(r#""C:\Users\Alice Smith\proj,v2""#.into())
            );
        }

        for bad in [
            r#"C:\Users\bad"quote\file.txt"#,
            "C:\\Users\\bad\rfile.txt",
            "C:\\Users\\bad\nfile.txt",
            "C:\\Users\\bad\0file.txt",
        ] {
            let err = validate_explorer_path(Path::new(bad)).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST);
            assert_eq!(err.code, "invalid_request");

            #[cfg(windows)]
            {
                let err =
                    build_open_path_command(Path::new(bad), false, OpenTarget::Folder, None, None)
                        .unwrap_err();
                assert_eq!(err.status, StatusCode::BAD_REQUEST);
                assert_eq!(err.code, "invalid_request");

                let err =
                    build_open_path_command(Path::new(bad), true, OpenTarget::Folder, None, None)
                        .unwrap_err();
                assert_eq!(err.status, StatusCode::BAD_REQUEST);
                assert_eq!(err.code, "invalid_request");
            }
        }
    }
}
