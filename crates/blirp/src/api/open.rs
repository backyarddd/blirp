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
                let (resolved, _) = super::harness::resolve_session_path(
                    &st,
                    &session,
                    Some(p),
                    super::harness::SessionPathScope::LocalAdminOpen,
                )?;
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
    /// Windows: show the file's folder in Explorer with the file selected
    /// (`SHOpenFolderAndSelectItems`, falling back to `explorer.exe /select,`).
    #[cfg(windows)]
    WindowsRevealFile(PathBuf),
    /// Windows: `ShellExecuteW("open")` on a folder (Explorer) or a file (its
    /// default application). Folders fall back to `explorer.exe "<dir>"`.
    #[cfg(windows)]
    WindowsShellOpen(PathBuf),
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

/// A path as Windows Explorer and the Shell want it: validated, without the
/// `\\?\` verbatim prefix, and with backslash separators only.
#[cfg_attr(not(windows), allow(dead_code))]
fn format_windows_path(path: &Path) -> ApiResult<String> {
    validate_explorer_path(path)?;
    let simplified = dunce::simplified(path);
    let s = simplified
        .to_str()
        .ok_or_else(|| ApiError::bad_request("path is not valid Unicode"))?;
    Ok(s.replace('/', "\\"))
}

#[cfg(windows)]
fn normalize_windows_shell_path(path: &Path) -> ApiResult<PathBuf> {
    Ok(PathBuf::from(format_windows_path(path)?))
}

/// The pre-quoted `explorer.exe` command-line fragment (passed via `raw_arg`
/// so spaces work and commas cannot inject Explorer flags).
#[cfg_attr(not(windows), allow(dead_code))]
fn build_explorer_raw_arg(path: &Path, is_dir: bool) -> ApiResult<String> {
    let norm = format_windows_path(path)?;
    Ok(if is_dir {
        format!("\"{norm}\"")
    } else {
        format!("/select,\"{norm}\"")
    })
}

/// File types the OS "default application" would execute, install or follow
/// rather than show.
const BLOCKED_SYSTEM_OPEN_EXTS: &[&str] = &[
    "exe",
    "com",
    "bat",
    "cmd",
    "msi",
    "msp",
    "mst",
    "msix",
    "appx",
    "appinstaller",
    "ps1",
    "psm1",
    "psd1",
    "psc1",
    "ps1xml",
    "vbs",
    "vbe",
    "js",
    "jse",
    "ws",
    "wsf",
    "wsh",
    "wsc",
    "sct",
    "scr",
    "hta",
    "cpl",
    "lnk",
    "pif",
    "reg",
    "msc",
    "jar",
    "py",
    "pyw",
    "pyz",
    "url",
    "appref-ms",
    "application",
    "xbap",
    "settingcontent-ms",
    "scf",
    "chm",
    "diagcab",
    "library-ms",
    "search-ms",
    "gadget",
    "sh",
    "command",
    "workflow",
    "action",
    "app",
];

/// Whether the system opener must refuse `path`. Windows ignores trailing
/// dots and spaces (`foo.exe.` runs `foo.exe`), so they are trimmed first. A
/// file without an extension is refused too: the Shell may resolve it through
/// `PATHEXT` (`README` next to `README.bat`).
fn is_blocked_system_open_ext(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return true;
    };
    let name = name.to_string_lossy();
    let trimmed = name.trim_end_matches(['.', ' ']);
    let ext = match trimmed.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => return true,
    };
    if BLOCKED_SYSTEM_OPEN_EXTS.contains(&ext.as_str()) {
        return true;
    }
    #[cfg(windows)]
    if let Some(pathext) = std::env::var_os("PATHEXT") {
        let pathext = pathext.to_string_lossy().to_ascii_lowercase();
        if pathext
            .split(';')
            .map(|e| e.trim().trim_start_matches('.'))
            .any(|e| !e.is_empty() && e == ext)
        {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn build_file_manager_command(path: &Path, is_dir: bool) -> ApiResult<OpenCommand> {
    let norm = normalize_windows_shell_path(path)?;
    Ok(if is_dir {
        OpenCommand::WindowsShellOpen(norm)
    } else {
        OpenCommand::WindowsRevealFile(norm)
    })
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

/// Open a (non-directory, non-executable) file with the OS default application.
#[cfg(windows)]
fn build_system_open_command(path: &Path) -> ApiResult<OpenCommand> {
    Ok(OpenCommand::WindowsShellOpen(normalize_windows_shell_path(
        path,
    )?))
}

#[cfg(not(windows))]
fn build_system_open_command(path: &Path) -> ApiResult<OpenCommand> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Ok(OpenCommand::Args {
        program: OsString::from(program),
        args: vec![path.as_os_str().to_os_string()],
    })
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
        OpenTarget::System if is_dir => build_file_manager_command(path, true),
        OpenTarget::System => {
            if is_blocked_system_open_ext(path) {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "unsafe_file_type",
                    "refusing to execute an executable or script file with the system opener; open it in an editor instead",
                ));
            }
            build_system_open_command(path)
        }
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

/// The file name an opened window's title likely shows: the last argument,
/// without a trailing `:<line>` suffix.
#[cfg(windows)]
fn args_hint_name(args: &[OsString]) -> Option<String> {
    let last = args.last()?.to_string_lossy().into_owned();
    let trimmed = match last.rsplit_once(':') {
        Some((head, tail)) if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) => {
            head.to_string()
        }
        _ => last,
    };
    Path::new(&trimmed)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
}

#[cfg(windows)]
fn spawn_explorer_raw(raw: String) -> ApiResult<()> {
    use std::os::windows::process::CommandExt;
    let mut cmd = process::command("explorer.exe");
    cmd.raw_arg(raw);
    spawn_detached("explorer.exe".to_string(), cmd).map(|_| ())
}

fn spawn_open_command(open_cmd: OpenCommand) -> ApiResult<()> {
    match open_cmd {
        OpenCommand::Args { program, args } => {
            #[cfg(windows)]
            let (snapshot, hint) = (win_focus::snapshot_windows(), args_hint_name(&args));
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
            let _pid = spawn_detached(name, cmd.std_command())?;
            #[cfg(windows)]
            win_focus::spawn_focus_watcher(snapshot, hint, false, Some(_pid));
            Ok(())
        }
        #[cfg(windows)]
        OpenCommand::WindowsRevealFile(path) => {
            let snapshot = win_focus::snapshot_windows();
            let hint = path
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned());
            if !win_shell::reveal_file(&path) {
                tracing::debug!(path = %path.display(), "open: SHOpenFolderAndSelectItems failed, using explorer.exe");
                spawn_explorer_raw(build_explorer_raw_arg(&path, false)?)?;
            }
            win_focus::spawn_focus_watcher(snapshot, hint, true, None);
            Ok(())
        }
        #[cfg(windows)]
        OpenCommand::WindowsShellOpen(path) => {
            let is_dir = path.is_dir();
            let snapshot = win_focus::snapshot_windows();
            let hint = path.file_name().map(|n| n.to_string_lossy().into_owned());
            let (opened, pid) = win_shell::shell_open(&path);
            if !opened {
                if !is_dir {
                    tracing::warn!(path = %path.display(), "open: ShellExecuteExW failed");
                    return Err(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "open_failed",
                        format!(
                            "could not open {} with its default application; no program may be \
                             associated with this file type",
                            path.display()
                        ),
                    ));
                }
                tracing::debug!(path = %path.display(), "open: ShellExecuteExW failed, using explorer.exe");
                spawn_explorer_raw(build_explorer_raw_arg(&path, true)?)?;
            }
            win_focus::spawn_focus_watcher(snapshot, hint, is_dir, pid);
            Ok(())
        }
    }
}

/// Open a resolved file or directory with the OS file manager (revealing files),
/// a GUI editor (passing line numbers where supported) or the OS default app.
fn open_path(path: PathBuf, target: OpenTarget, line: Option<u32>) -> ApiResult<()> {
    let is_dir = path.is_dir();
    let gui_editor = match target {
        OpenTarget::Folder | OpenTarget::System => None,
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
    // Normalizes separators (`C:/x` -> `C:\x`) and case before handing it on.
    let dir = dunce::canonicalize(&dir).unwrap_or(dir);
    let gui_editor = match target {
        OpenTarget::Folder | OpenTarget::System => None,
        OpenTarget::Editor => editor(),
    };
    let open_cmd = build_open_path_command(&dir, true, target, None, gui_editor)?;
    spawn_open_command(open_cmd)
}

/// Windows Shell calls used to reveal and open paths.
#[cfg(windows)]
mod win_shell {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Foundation::{CloseHandle, RPC_E_CHANGED_MODE};
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::System::Threading::GetProcessId;
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
        ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    // The windows-sys bindings for these sit behind `Win32_UI_Shell_Common`,
    // which the workspace does not enable; the PIDL is opaque here.
    #[allow(unsafe_code)]
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ILCreateFromPathW(pszpath: *const u16) -> *mut c_void;
        fn ILFree(pidl: *const c_void);
        fn SHOpenFolderAndSelectItems(
            pidlfolder: *const c_void,
            cidl: u32,
            apidl: *const *const c_void,
            dwflags: u32,
        ) -> i32;
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Run `f` with COM initialized as a single-threaded apartment on this
    /// thread, as the Shell APIs require (`None` when COM cannot start).
    /// `S_OK` / `S_FALSE` are balanced with `CoUninitialize`;
    /// `RPC_E_CHANGED_MODE` means COM is already up on this thread in another
    /// mode, which works as is and must not be uninitialized.
    fn with_com_sta<F: FnOnce() -> R, R>(f: F) -> Option<R> {
        struct ComGuard(bool);
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.0 {
                    // SAFETY: balances a successful CoInitializeEx on this
                    // same thread (the guard never leaves the function).
                    #[allow(unsafe_code)]
                    unsafe {
                        CoUninitialize()
                    };
                }
            }
        }
        // SAFETY: a null reserved pointer and valid COINIT flags.
        #[allow(unsafe_code)]
        let hr = unsafe {
            CoInitializeEx(
                std::ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        if hr < 0 && hr != RPC_E_CHANGED_MODE {
            return None;
        }
        let _guard = ComGuard(hr >= 0);
        Some(f())
    }

    /// Open the file's folder in Explorer with the file selected.
    pub(super) fn reveal_file(path: &Path) -> bool {
        let w = wide(path.as_os_str());
        with_com_sta(|| {
            // SAFETY: `w` is a NUL-terminated UTF-16 string alive for the call.
            #[allow(unsafe_code)]
            let pidl = unsafe { ILCreateFromPathW(w.as_ptr()) };
            if pidl.is_null() {
                return false;
            }
            // SAFETY: `pidl` is a valid absolute PIDL from ILCreateFromPathW;
            // zero children means "select the item the PIDL names". It is
            // freed exactly once afterwards.
            #[allow(unsafe_code)]
            let r = unsafe {
                let r = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
                ILFree(pidl);
                r
            };
            r >= 0
        })
        .unwrap_or(false)
    }

    /// `ShellExecuteExW("open", path)`: Explorer for folders, the default
    /// application for files. Returns whether it succeeded and, when the
    /// Shell started a process for it, that process's id.
    pub(super) fn shell_open(path: &Path) -> (bool, Option<u32>) {
        let verb = wide(std::ffi::OsStr::new("open"));
        let w = wide(path.as_os_str());
        with_com_sta(|| {
            let mut sei = SHELLEXECUTEINFOW {
                cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
                lpVerb: verb.as_ptr(),
                lpFile: w.as_ptr(),
                nShow: SW_SHOWNORMAL,
                ..Default::default()
            };
            // SAFETY: `sei` is a properly sized SHELLEXECUTEINFOW whose string
            // pointers are NUL-terminated UTF-16 alive for the call; null
            // owner window, parameters and directory are allowed.
            #[allow(unsafe_code)]
            let ok = unsafe { ShellExecuteExW(&mut sei) } != 0;
            let pid = if sei.hProcess.is_null() {
                None
            } else {
                // SAFETY: `hProcess` is the process handle SEE_MASK_NOCLOSEPROCESS
                // asked for; it is queried, then closed exactly once.
                #[allow(unsafe_code)]
                let pid = unsafe {
                    let pid = GetProcessId(sei.hProcess);
                    CloseHandle(sei.hProcess);
                    pid
                };
                (pid != 0).then_some(pid)
            };
            (ok, pid)
        })
        .unwrap_or((false, None))
    }
}

/// Bring the window an open request produced to the front: the daemon is a
/// background process, so Windows' foreground lock would otherwise leave
/// Explorer or the editor behind the browser.
#[cfg(windows)]
mod win_focus {
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GetClassNameW,
        GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
        HWND_NOTOPMOST, HWND_TOPMOST, IsIconic, IsWindowVisible, SW_RESTORE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowPos, ShowWindow,
    };
    use windows_sys::core::BOOL;

    const EXPLORER_CLASS: &str = "CabinetWClass";
    const POLL: Duration = Duration::from_millis(40);
    const WATCH_FOR: Duration = Duration::from_millis(1500);
    const SETTLE: Duration = Duration::from_millis(80);

    pub(super) struct WindowSnapshot {
        fg: isize,
        all_windows: HashSet<isize>,
        explorer_windows: Vec<(isize, String)>,
        titles: HashMap<isize, String>,
    }

    extern "system" fn collect_visible(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `&mut Vec<isize>` passed by
        // `visible_windows`, alive for the whole synchronous EnumWindows call;
        // `hwnd` is a window handle supplied by the system.
        #[allow(unsafe_code)]
        unsafe {
            if IsWindowVisible(hwnd) != 0 {
                (*(lparam as *mut Vec<isize>)).push(hwnd as isize);
            }
        }
        1
    }

    fn visible_windows() -> Vec<isize> {
        let mut out: Vec<isize> = Vec::new();
        // SAFETY: the callback only touches `out` through `lparam`, which
        // outlives the synchronous call.
        #[allow(unsafe_code)]
        unsafe {
            EnumWindows(Some(collect_visible), &mut out as *mut Vec<isize> as LPARAM)
        };
        out
    }

    fn class_name(hwnd: isize) -> String {
        let mut buf = [0u16; 256];
        // SAFETY: `buf` is writable for its stated length.
        #[allow(unsafe_code)]
        let n = unsafe { GetClassNameW(hwnd as HWND, buf.as_mut_ptr(), buf.len() as i32) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    fn window_title(hwnd: isize) -> String {
        // SAFETY: plain query on a window handle (stale handles return 0).
        #[allow(unsafe_code)]
        let len = unsafe { GetWindowTextLengthW(hwnd as HWND) };
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        // SAFETY: `buf` is writable for its stated length.
        #[allow(unsafe_code)]
        let n = unsafe { GetWindowTextW(hwnd as HWND, buf.as_mut_ptr(), buf.len() as i32) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    fn foreground() -> isize {
        // SAFETY: no arguments; returns null when no window is active.
        #[allow(unsafe_code)]
        let fg = unsafe { GetForegroundWindow() };
        fg as isize
    }

    fn explorer_windows(all: &[isize]) -> Vec<(isize, String)> {
        all.iter()
            .copied()
            .filter(|&h| class_name(h) == EXPLORER_CLASS)
            .map(|h| (h, window_title(h)))
            .collect()
    }

    pub(super) fn snapshot_windows() -> WindowSnapshot {
        let fg = foreground();
        let all = visible_windows();
        let explorer_windows = explorer_windows(&all);
        let titles = all.iter().map(|&h| (h, window_title(h))).collect();
        WindowSnapshot {
            fg,
            all_windows: all.into_iter().collect(),
            explorer_windows,
            titles,
        }
    }

    fn bring_window_to_foreground(hwnd: HWND) {
        // SAFETY: plain user32/kernel32 calls on a window handle (stale
        // handles make them fail harmlessly); every thread-input attach is
        // undone before returning.
        #[allow(unsafe_code)]
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            let fg = GetForegroundWindow();
            let fg_tid = GetWindowThreadProcessId(fg, std::ptr::null_mut());
            let target_tid = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());
            let cur_tid = GetCurrentThreadId();
            let attach_fg = fg_tid != 0 && fg_tid != cur_tid;
            let attach_target = target_tid != 0 && target_tid != cur_tid && target_tid != fg_tid;
            if attach_fg {
                AttachThreadInput(cur_tid, fg_tid, 1);
            }
            if attach_target {
                AttachThreadInput(cur_tid, target_tid, 1);
            }
            AllowSetForegroundWindow(ASFW_ANY);
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
            if GetForegroundWindow() != hwnd {
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
                SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
                SetForegroundWindow(hwnd);
            }
            if attach_target {
                AttachThreadInput(cur_tid, target_tid, 0);
            }
            if attach_fg {
                AttachThreadInput(cur_tid, fg_tid, 0);
            }
        }
    }

    fn contains_hint(title: &str, hint: Option<&str>) -> bool {
        hint.is_some_and(|h| !h.is_empty() && title.to_lowercase().contains(h))
    }

    /// Whether an Explorer window title names exactly the folder `hint`
    /// (already lowercase): `docs` or `docs - File Explorer`, never
    /// `old docs` or `docs-archive`.
    pub(super) fn explorer_title_matches(title: &str, hint: Option<&str>) -> bool {
        let Some(h) = hint.filter(|h| !h.is_empty()) else {
            return false;
        };
        let t = title.to_lowercase();
        t == h || t == format!("{h} - file explorer")
    }

    fn window_pid(hwnd: isize) -> u32 {
        let mut pid = 0u32;
        // SAFETY: plain query on a window handle; `pid` is writable.
        #[allow(unsafe_code)]
        unsafe {
            GetWindowThreadProcessId(hwnd as HWND, &mut pid)
        };
        pid
    }

    /// One poll; `true` once the opened window is (or was made) foreground.
    fn poll_once(
        snapshot: &WindowSnapshot,
        hint: Option<&str>,
        prefer_explorer: bool,
        target_pid: Option<u32>,
        elapsed: Duration,
    ) -> bool {
        let all = visible_windows();
        if prefer_explorer {
            let current = explorer_windows(&all);
            let before = |h: isize| {
                snapshot
                    .explorer_windows
                    .iter()
                    .find(|(sh, _)| *sh == h)
                    .map(|(_, t)| t.as_str())
            };
            // A new Explorer window, then one that navigated (title changed).
            let found = current
                .iter()
                .find(|(h, _)| before(*h).is_none())
                .or_else(|| current.iter().find(|(h, t)| before(*h) != Some(t.as_str())));
            if let Some((h, _)) = found {
                bring_window_to_foreground(*h as HWND);
                return true;
            }
            // Explorer reused a window already showing exactly this folder.
            if elapsed >= SETTLE
                && let Some((h, _)) = current
                    .iter()
                    .find(|(_, t)| explorer_title_matches(t, hint))
            {
                bring_window_to_foreground(*h as HWND);
                return true;
            }
            let fg = foreground();
            fg != 0 && fg != snapshot.fg && class_name(fg) == EXPLORER_CLASS
        } else {
            let fg = foreground();
            if fg != 0 && fg != snapshot.fg {
                return true;
            }
            // A new titled window of the process that was started.
            if let Some(pid) = target_pid
                && let Some(&h) = all.iter().find(|&&h| {
                    !snapshot.all_windows.contains(&h)
                        && window_pid(h) == pid
                        && !window_title(h).is_empty()
                })
            {
                bring_window_to_foreground(h as HWND);
                return true;
            }
            // Single-instance apps (VS Code, Cursor, Zed, Photos) hand the
            // file to a running process: a window that now shows the file
            // name and did not before. Unrelated popups never match.
            if hint.is_some()
                && let Some(&h) = all.iter().find(|&&h| {
                    contains_hint(&window_title(h), hint)
                        && !snapshot
                            .titles
                            .get(&h)
                            .is_some_and(|old| contains_hint(old, hint))
                })
            {
                bring_window_to_foreground(h as HWND);
                return true;
            }
            false
        }
    }

    /// Watch for the window the open request produced (for up to 1.5s) and
    /// bring it to the foreground. `target_pid` is the started process, when
    /// known, whose new windows are taken as the opened one.
    pub(super) fn spawn_focus_watcher(
        snapshot: WindowSnapshot,
        hint_name: Option<String>,
        prefer_explorer: bool,
        target_pid: Option<u32>,
    ) {
        let hint = hint_name.map(|h| h.to_lowercase());
        let spawned = std::thread::Builder::new()
            .name("open-focus".into())
            .spawn(move || {
                let start = Instant::now();
                while start.elapsed() < WATCH_FOR {
                    if poll_once(
                        &snapshot,
                        hint.as_deref(),
                        prefer_explorer,
                        target_pid,
                        start.elapsed(),
                    ) {
                        return;
                    }
                    std::thread::sleep(POLL);
                }
            });
        if let Err(e) = spawned {
            tracing::debug!(error = %e, "open: focus watcher not started");
        }
    }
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
/// desktop session); a thread reaps it when it exits later. Returns the
/// started process's id.
fn spawn_detached(name: String, mut cmd: std::process::Command) -> ApiResult<u32> {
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
    let pid = child.id();
    // explorer.exe exits with 1 even when it opened the folder.
    let checked = !name.to_ascii_lowercase().ends_with("explorer.exe");
    let deadline = Instant::now() + EARLY_EXIT;
    while checked && Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(pid),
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
    Ok(pid)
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
            OpenCommand::WindowsShellOpen(PathBuf::from(r"\tmp\proj\src"))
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
            OpenCommand::WindowsRevealFile(PathBuf::from(r"\tmp\proj\src\main.rs"))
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
                OpenCommand::WindowsRevealFile(PathBuf::from(
                    r"C:\Users\Alice Smith\proj,v2\my file,1.txt"
                ))
            );

            let open_dir_cmd =
                build_open_path_command(spaced_comma_dir, true, OpenTarget::Folder, None, None)
                    .unwrap();
            assert_eq!(
                open_dir_cmd,
                OpenCommand::WindowsShellOpen(PathBuf::from(r"C:\Users\Alice Smith\proj,v2"))
            );

            // Forward slashes are normalized for the Shell too.
            let fwd = build_open_path_command(
                Path::new("C:/Users/Alice Smith/proj,v2/my file,1.txt"),
                false,
                OpenTarget::Folder,
                None,
                None,
            )
            .unwrap();
            assert_eq!(
                fwd,
                OpenCommand::WindowsRevealFile(PathBuf::from(
                    r"C:\Users\Alice Smith\proj,v2\my file,1.txt"
                ))
            );
        }

        // explorer.exe fallback argument: quoted, backslashes, commas kept inside quotes.
        assert_eq!(
            build_explorer_raw_arg(spaced_comma_file, false).unwrap(),
            r#"/select,"C:\Users\Alice Smith\proj,v2\my file,1.txt""#
        );
        assert_eq!(
            build_explorer_raw_arg(spaced_comma_dir, true).unwrap(),
            r#""C:\Users\Alice Smith\proj,v2""#
        );
        assert_eq!(
            build_explorer_raw_arg(
                Path::new("C:/Users/Alice Smith/proj,v2/my file,1.txt"),
                false
            )
            .unwrap(),
            r#"/select,"C:\Users\Alice Smith\proj,v2\my file,1.txt""#
        );
        assert_eq!(
            build_explorer_raw_arg(Path::new("C:/Users/Alice Smith/proj,v2"), true).unwrap(),
            r#""C:\Users\Alice Smith\proj,v2""#
        );

        for bad in [
            r#"C:\Users\bad"quote\file.txt"#,
            "C:\\Users\\bad\rfile.txt",
            "C:\\Users\\bad\nfile.txt",
            "C:\\Users\\bad\0file.txt",
        ] {
            let err = validate_explorer_path(Path::new(bad)).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST);
            assert_eq!(err.code, "invalid_request");
            for is_dir in [false, true] {
                let err = build_explorer_raw_arg(Path::new(bad), is_dir).unwrap_err();
                assert_eq!(err.status, StatusCode::BAD_REQUEST);
                assert_eq!(err.code, "invalid_request");
            }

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

    #[cfg(windows)]
    #[test]
    fn explorer_title_matches_only_the_exact_folder() {
        let m = |t: &str| win_focus::explorer_title_matches(t, Some("docs"));
        assert!(m("docs"));
        assert!(m("Docs"));
        assert!(m("DOCS - File Explorer"));
        assert!(!m("old docs"));
        assert!(!m("my docs-archive"));
        assert!(!m("docs2 - File Explorer"));
        assert!(!m(r"D:\old\docs"));
        assert!(!win_focus::explorer_title_matches("docs", None));
        assert!(!win_focus::explorer_title_matches("", Some("")));
    }

    #[test]
    fn system_target_opens_documents_and_refuses_executables() {
        for name in [
            "photo.png",
            "report.pdf",
            "README.md",
            "scene.blend",
            "letter.docx",
            "place.rbxl",
        ] {
            let path = PathBuf::from(format!("C:/proj/assets/{name}"));
            let cmd = build_open_path_command(&path, false, OpenTarget::System, None, None)
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            #[cfg(windows)]
            assert_eq!(
                cmd,
                OpenCommand::WindowsShellOpen(PathBuf::from(format!(r"C:\proj\assets\{name}")))
            );
            #[cfg(target_os = "macos")]
            assert_eq!(
                cmd,
                OpenCommand::Args {
                    program: OsString::from("open"),
                    args: vec![path.as_os_str().to_os_string()],
                }
            );
            #[cfg(all(not(windows), not(target_os = "macos")))]
            assert_eq!(
                cmd,
                OpenCommand::Args {
                    program: OsString::from("xdg-open"),
                    args: vec![path.as_os_str().to_os_string()],
                }
            );
        }

        // A directory opens as a folder, whatever its name looks like.
        for dir in ["/tmp/proj/src", "/tmp/proj/tools.exe"] {
            let dir = Path::new(dir);
            let cmd = build_open_path_command(dir, true, OpenTarget::System, None, None).unwrap();
            assert_eq!(cmd, build_file_manager_command(dir, true).unwrap());
        }

        for name in [
            "setup.exe",
            "RUN.BAT",
            "build.cmd",
            "script.ps1",
            "Shortcut.lnk",
            "macro.vbs",
            "tool.jar",
            "script.py",
            "Site.URL",
            "package.msix",
            "help.chm",
            // Windows drops trailing dots and spaces when resolving the file.
            "foo.exe.",
            "foo.bat ",
            "foo.cmd. . ",
            // No extension: the Shell could resolve it through PATHEXT.
            "README",
            "noext.",
            ".bashrc",
        ] {
            let path = PathBuf::from(format!("C:/proj/{name}"));
            assert!(is_blocked_system_open_ext(&path), "{name:?}");
            let err =
                build_open_path_command(&path, false, OpenTarget::System, None, None).unwrap_err();
            assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY, "{name:?}");
            assert_eq!(err.code, "unsafe_file_type", "{name:?}");
        }
        for name in [
            "photo.png",
            "report.pdf",
            "README.md",
            "scene.blend",
            "letter.docx",
            "place.rbxl",
            "data.json",
        ] {
            assert!(
                !is_blocked_system_open_ext(&PathBuf::from(format!("C:/proj/{name}"))),
                "{name}"
            );
        }
    }
}
