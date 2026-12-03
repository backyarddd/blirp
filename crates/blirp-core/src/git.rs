//! git via the `git` CLI (optional dependency: every caller handles git being
//! absent). All calls have timeouts and never prompt.

use crate::model::{GitCreatePrRequest, GitPrStatus, GitStatus, GitStatusEntry};
use crate::process::{self, RunError};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const PUSH_TIMEOUT: Duration = Duration::from_secs(30);
/// Output cap for regular commands; diffs pass their own cap.
const MAX_OUTPUT: usize = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git is not installed or not on PATH")]
    NotInstalled,
    #[error(transparent)]
    Run(RunError),
    #[error("git {args} failed: {stderr}")]
    Failed { args: String, stderr: String },
}

/// Config forced onto every call. A cloned repo's own config is untrusted and
/// must never get to run a command during our read-only queries. Passed as
/// `GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n` (command scope, overrides repo
/// config; keys need no `=` escaping unlike `-c`).
const SAFE_CONFIG: &[(&str, &str)] = &[
    ("core.fsmonitor", "false"),
    ("diff.external", ""),
    // Inline submodule diffs and status summaries spawn git inside submodules,
    // whose config we have not neutralized.
    ("diff.submodule", "short"),
    ("status.submoduleSummary", "false"),
];

fn git(dir: &Path, args: &[&str], cap: usize) -> Result<Vec<u8>, GitError> {
    git_with(dir, args, cap, &[])
}

/// `git` with `extra` config layered on top of [`SAFE_CONFIG`].
fn git_with(
    dir: &Path,
    args: &[&str],
    cap: usize,
    extra: &[(String, String)],
) -> Result<Vec<u8>, GitError> {
    let mut cmd = process::command("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        // Read-only queries must never take index.lock away from the user's own git.
        .env("GIT_OPTIONAL_LOCKS", "0")
        // Paths we pass come from API clients; pathspec magic such as `:(top)x`
        // or `:/` would reach outside the project folder.
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("LC_ALL", "C");
    let config = SAFE_CONFIG
        .iter()
        .copied()
        .chain(extra.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let mut count = 0usize;
    for (i, (k, v)) in config.enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k)
            .env(format!("GIT_CONFIG_VALUE_{i}"), v);
        count = i + 1;
    }
    cmd.env("GIT_CONFIG_COUNT", count.to_string());
    let out = process::run(cmd, TIMEOUT, cap).map_err(|e| match e {
        RunError::NotFound(_) => GitError::NotInstalled,
        other => GitError::Run(other),
    })?;
    if out.success() {
        Ok(out.stdout)
    } else {
        Err(GitError::Failed {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        })
    }
}

/// Overrides disabling every clean/smudge filter driver the repo's own config
/// (local, worktree or included from them) defines or redefines: `status` and
/// `diff` pipe work tree files through them. Drivers only defined in the
/// user's global/system config (git-lfs) are the user's own and keep working.
fn repo_filter_overrides(dir: &Path) -> Result<Vec<(String, String)>, GitError> {
    let out = match git(
        dir,
        &["config", "-z", "--show-scope", "--get-regexp", r"^filter\."],
        MAX_OUTPUT,
    ) {
        Ok(o) => o,
        // Exit status 1: no filter configured anywhere.
        Err(GitError::Failed { .. }) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let text = String::from_utf8_lossy(&out);
    // `-z --show-scope` emits `<scope>\0<key>\n<value>\0` per entry.
    let mut fields = text.split('\0');
    let mut names: Vec<&str> = Vec::new();
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        if matches!(scope, "system" | "global") {
            continue;
        }
        let key = entry.split('\n').next().unwrap_or("");
        if let Some((name, _)) = key.strip_prefix("filter.").and_then(|k| k.rsplit_once('.'))
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    Ok(names
        .into_iter()
        .flat_map(|n| {
            [
                (format!("filter.{n}.clean"), String::new()),
                (format!("filter.{n}.smudge"), String::new()),
                (format!("filter.{n}.process"), String::new()),
                // An empty driver is a no-op, which `required` would turn into a hard error.
                (format!("filter.{n}.required"), "false".to_string()),
            ]
        })
        .collect())
}

fn git_line(dir: &Path, args: &[&str]) -> Result<String, GitError> {
    Ok(String::from_utf8_lossy(&git(dir, args, MAX_OUTPUT)?)
        .trim()
        .to_string())
}

pub fn is_installed() -> bool {
    let mut cmd = process::command("git");
    cmd.arg("--version");
    matches!(process::run(cmd, TIMEOUT, 4096), Ok(o) if o.success())
}

/// Nearest ancestor of `path` (inclusive) containing a `.git` entry. Pure
/// filesystem check, used where spawning git per item would be too slow.
pub fn find_git_root_fs(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|p| p.join(".git").exists())
        .map(Path::to_path_buf)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    /// Work tree top level containing the queried path (a linked worktree's own root).
    pub toplevel: PathBuf,
    /// Root of the main work tree (differs from `toplevel` for linked worktrees).
    pub main_root: PathBuf,
    /// Normalized remote (`host/owner/repo`) of `origin`, else of the first remote.
    pub remote: Option<String>,
}

/// Inspect the repo containing `dir`. `Ok(None)` when `dir` is not in a git
/// work tree or git is not installed.
pub fn repo_info(dir: &Path) -> Result<Option<RepoInfo>, GitError> {
    let out = match git(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ],
        MAX_OUTPUT,
    ) {
        Ok(o) => String::from_utf8_lossy(&o).into_owned(),
        Err(GitError::NotInstalled | GitError::Failed { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut lines = out.lines();
    let (Some(top), Some(common)) = (lines.next(), lines.next()) else {
        return Ok(None);
    };
    let toplevel = canonical(Path::new(top.trim()));
    let common = canonical(Path::new(common.trim()));
    // `<main>/.git` is the common dir of every linked worktree; anything else
    // (bare repo, separate git dir) has no main work tree we can point at.
    let main_root = match (common.file_name(), common.parent()) {
        (Some(n), Some(parent)) if n == ".git" => parent.to_path_buf(),
        _ => toplevel.clone(),
    };
    let remote = remote_url(&toplevel).and_then(|u| normalize_remote(&u));
    Ok(Some(RepoInfo {
        toplevel,
        main_root,
        remote,
    }))
}

fn canonical(p: &Path) -> PathBuf {
    dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// URL of `origin`, else of the first remote; `None` without remotes.
pub fn remote_url(dir: &Path) -> Option<String> {
    if let Ok(url) = git_line(dir, &["remote", "get-url", "origin"]) {
        return Some(url).filter(|u| !u.is_empty());
    }
    let first = git_line(dir, &["remote"]).ok()?;
    let name = first.lines().next()?.trim().to_string();
    git_line(dir, &["remote", "get-url", &name])
        .ok()
        .filter(|u| !u.is_empty())
}

/// Normalize a git remote URL to lowercase `host/owner/repo`, so https, ssh
/// and scp-style URLs of the same repo compare equal. Local paths and
/// `file://` remotes have no network identity and return `None`.
pub fn normalize_remote(url: &str) -> Option<String> {
    let url = url.trim();
    let (host, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        // Ports differ between ssh and https for the same repo; drop them.
        let host = match host.rsplit_once(':') {
            Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
            _ => host,
        };
        (host, path)
    } else {
        // scp-like `[user@]host:path`; a Windows drive (`C:\x`) or a plain path is local.
        let (left, path) = url.split_once(':')?;
        if left.len() <= 1 || left.contains(['/', '\\']) || path.starts_with('\\') {
            return None;
        }
        (left.rsplit('@').next()?, path)
    };
    let path = path.trim_matches('/');
    let path = path
        .strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/');
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some(format!("{host}/{path}").to_lowercase())
}

/// Current branch name, `None` when detached or not a repo.
pub fn current_branch(dir: &Path) -> Option<String> {
    git_line(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .filter(|b| !b.is_empty())
}

pub fn status(root: &Path) -> Result<GitStatus, GitError> {
    let filters = repo_filter_overrides(root)?;
    let out = git_with(
        root,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
            // Checking a submodule's work tree runs git with the submodule's own config.
            "--ignore-submodules=dirty",
        ],
        MAX_OUTPUT,
        &filters,
    )?;
    Ok(parse_status(&out, root))
}

/// Parse `git status --porcelain=v2 --branch -z`.
pub fn parse_status(out: &[u8], root: &Path) -> GitStatus {
    let text = String::from_utf8_lossy(out);
    let mut st = GitStatus {
        is_git: true,
        root: root.to_string_lossy().into_owned(),
        branch: None,
        head: None,
        upstream: None,
        ahead: 0,
        behind: 0,
        entries: Vec::new(),
    };
    let mut fields = text.split('\0').filter(|s| !s.is_empty());
    while let Some(rec) = fields.next() {
        if let Some(h) = rec.strip_prefix("# ") {
            let (key, val) = h.split_once(' ').unwrap_or((h, ""));
            match key {
                "branch.oid" if val != "(initial)" => st.head = Some(val.into()),
                "branch.head" if val != "(detached)" => st.branch = Some(val.into()),
                "branch.upstream" => st.upstream = Some(val.into()),
                "branch.ab" => {
                    for part in val.split_whitespace() {
                        if let Some(n) = part.strip_prefix('+') {
                            st.ahead = n.parse().unwrap_or(0);
                        } else if let Some(n) = part.strip_prefix('-') {
                            st.behind = n.parse().unwrap_or(0);
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        let entry = |xy: &str, path: &str, orig: Option<&str>, conflicted| {
            let mut c = xy.chars();
            GitStatusEntry {
                path: path.to_string(),
                orig_path: orig.map(str::to_string),
                index: c.next().unwrap_or('.').to_string(),
                worktree: c.next().unwrap_or('.').to_string(),
                conflicted,
            }
        };
        match rec.as_bytes().first() {
            // 1 XY sub mH mI mW hH hI path
            Some(b'1') => {
                let p: Vec<&str> = rec.splitn(9, ' ').collect();
                if let (Some(xy), Some(path)) = (p.get(1), p.get(8)) {
                    st.entries.push(entry(xy, path, None, false));
                }
            }
            // 2 XY sub mH mI mW hH hI Xscore path \0 origPath
            Some(b'2') => {
                let p: Vec<&str> = rec.splitn(10, ' ').collect();
                let orig = fields.next();
                if let (Some(xy), Some(path)) = (p.get(1), p.get(9)) {
                    st.entries.push(entry(xy, path, orig, false));
                }
            }
            // u XY sub m1 m2 m3 mW h1 h2 h3 path
            Some(b'u') => {
                let p: Vec<&str> = rec.splitn(11, ' ').collect();
                if let (Some(xy), Some(path)) = (p.get(1), p.get(10)) {
                    st.entries.push(entry(xy, path, None, true));
                }
            }
            Some(b'?') => {
                if let Some(path) = rec.get(2..) {
                    st.entries.push(entry("??", path, None, false));
                }
            }
            _ => {}
        }
    }
    st
}

/// Unified diff of the work tree against HEAD (or the index before the first
/// commit), optionally limited to one relative path. Returns (diff, truncated).
pub fn diff(root: &Path, rel_path: Option<&str>, cap: usize) -> Result<(String, bool), GitError> {
    let filters = repo_filter_overrides(root)?;
    let run = |base: &[&str]| {
        let mut args: Vec<&str> = base.to_vec();
        // External diff drivers and textconv are commands named by repo config.
        args.extend([
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=dirty",
        ]);
        if let Some(p) = rel_path {
            args.extend(["--", p]);
        }
        git_with(root, &args, cap + 1, &filters)
    };
    let out = match run(&["diff", "HEAD"]) {
        Ok(o) => o,
        // No commits yet: HEAD does not resolve.
        Err(GitError::Failed { .. }) => run(&["diff", "--cached"])?,
        Err(e) => return Err(e),
    };
    let truncated = out.len() > cap;
    let slice = &out[..out.len().min(cap)];
    Ok((String::from_utf8_lossy(slice).into_owned(), truncated))
}

/// `git worktree add <path> -b <branch>` in the repo at `repo`.
pub fn worktree_add(repo: &Path, path: &Path, branch: &str) -> Result<(), GitError> {
    let path_s = path.to_string_lossy();
    git(
        repo,
        &["worktree", "add", &path_s, "-b", branch],
        MAX_OUTPUT,
    )
    .map(|_| ())
}

/// Remove linked worktree `path` of the repo whose main work tree is
/// `main_root` (`git worktree remove`). Without `force` git itself refuses a
/// worktree with changes or untracked files. The branch is kept.
pub fn worktree_remove(main_root: &Path, path: &Path, force: bool) -> Result<(), GitError> {
    let path_s = path.to_string_lossy();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path_s);
    git(main_root, &args, MAX_OUTPUT).map(|_| ())
}

/// Forget worktrees whose folders are gone (`git worktree prune`).
pub fn worktree_prune(repo: &Path) -> Result<(), GitError> {
    git(repo, &["worktree", "prune"], MAX_OUTPUT).map(|_| ())
}

/// Run a git write command (omits `GIT_OPTIONAL_LOCKS=0` so index writes succeed).
fn git_write(dir: &Path, args: &[&str], timeout: Duration) -> Result<Vec<u8>, GitError> {
    let mut cmd = process::command("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("LC_ALL", "C");
    let mut count = 0usize;
    for (i, (k, v)) in SAFE_CONFIG.iter().copied().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{i}"), k)
            .env(format!("GIT_CONFIG_VALUE_{i}"), v);
        count = i + 1;
    }
    cmd.env("GIT_CONFIG_COUNT", count.to_string());
    let out = process::run(cmd, timeout, MAX_OUTPUT).map_err(|e| match e {
        RunError::NotFound(_) => GitError::NotInstalled,
        other => GitError::Run(other),
    })?;
    if out.success() {
        Ok(out.stdout)
    } else {
        Err(GitError::Failed {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        })
    }
}

fn validate_rel_path(p: &str) -> Result<(), GitError> {
    let bad = |msg: &str| {
        Err(GitError::Failed {
            args: "path".into(),
            stderr: msg.into(),
        })
    };
    if p.is_empty() {
        return bad("path must not be empty");
    }
    if p.contains('\0') {
        return bad("path must not contain NUL bytes");
    }
    if p.starts_with('-') {
        return bad("path must not start with '-'");
    }
    if p.starts_with('/') || p.starts_with('\\') || Path::new(p).is_absolute() {
        return bad("path must be relative");
    }
    if p.split(['/', '\\']).any(|seg| seg == "..") {
        return bad("path must not contain '..'");
    }
    for comp in Path::new(p).components() {
        if matches!(
            comp,
            Component::RootDir | Component::Prefix(_) | Component::ParentDir
        ) {
            return bad("path must be relative without '..'");
        }
    }
    Ok(())
}

fn validate_ref_name(r: &str) -> Result<(), GitError> {
    let bad = |msg: &str| {
        Err(GitError::Failed {
            args: "ref".into(),
            stderr: msg.into(),
        })
    };
    if r.is_empty() {
        return bad("ref name must not be empty");
    }
    if r.contains('\0') {
        return bad("ref name must not contain NUL bytes");
    }
    if r.chars().any(char::is_control) {
        return bad("ref name must not contain control characters");
    }
    if r.chars().any(char::is_whitespace) {
        return bad("ref name must not contain whitespace");
    }
    if r.starts_with('-') {
        return bad("ref name must not start with '-'");
    }
    if r.starts_with('+') {
        return bad("ref name must not start with '+'");
    }
    if r.contains(':') {
        return bad("ref name must not contain ':'");
    }
    if r.contains("@{") {
        return bad("ref name must not contain '@{'");
    }
    if r.contains("..") {
        return bad("ref name must not contain '..'");
    }
    Ok(())
}

fn validate_remote_name(remote: &str) -> Result<(), GitError> {
    let bad = |msg: &str| {
        Err(GitError::Failed {
            args: "remote".into(),
            stderr: msg.into(),
        })
    };
    if remote.is_empty() {
        return bad("remote name must not be empty");
    }
    if remote.starts_with('-') {
        return bad("remote name must not start with '-'");
    }
    if remote.contains("..") {
        return bad("remote name must not contain '..'");
    }
    if !remote
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return bad("remote name may only contain [A-Za-z0-9._-]");
    }
    Ok(())
}

pub fn stage_files(dir: &Path, paths: &[String]) -> Result<(), GitError> {
    for p in paths {
        validate_rel_path(p)?;
    }
    if paths.is_empty() {
        git_write(dir, &["add", "-A"], WRITE_TIMEOUT)?;
    } else {
        let mut args = Vec::with_capacity(paths.len() + 2);
        args.push("add");
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
        git_write(dir, &args, WRITE_TIMEOUT)?;
    }
    Ok(())
}

pub fn unstage_files(dir: &Path, paths: &[String]) -> Result<(), GitError> {
    for p in paths {
        validate_rel_path(p)?;
    }
    let has_head = match git(
        dir,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        MAX_OUTPUT,
    ) {
        Ok(_) => true,
        Err(GitError::Failed { .. }) => false,
        Err(e) => return Err(e),
    };
    if !has_head {
        if paths.is_empty() {
            git_write(dir, &["rm", "--cached", "-r", "."], WRITE_TIMEOUT)?;
        } else {
            let mut args = Vec::with_capacity(paths.len() + 4);
            args.push("rm");
            args.push("--cached");
            args.push("-r");
            args.push("--");
            args.extend(paths.iter().map(String::as_str));
            git_write(dir, &args, WRITE_TIMEOUT)?;
        }
        return Ok(());
    }
    if paths.is_empty() {
        git_write(dir, &["reset", "HEAD"], WRITE_TIMEOUT)?;
    } else {
        let mut args = Vec::with_capacity(paths.len() + 3);
        args.push("reset");
        args.push("HEAD");
        args.push("--");
        args.extend(paths.iter().map(String::as_str));
        git_write(dir, &args, WRITE_TIMEOUT)?;
    }
    Ok(())
}

pub fn commit(dir: &Path, message: &str) -> Result<String, GitError> {
    if message.trim().is_empty() {
        return Err(GitError::Failed {
            args: "commit".into(),
            stderr: "commit message must not be empty".into(),
        });
    }
    git_write(dir, &["commit", "-m", message], WRITE_TIMEOUT)?;
    git_line(dir, &["rev-parse", "--short", "HEAD"])
}

pub fn push(dir: &Path, remote: Option<&str>, branch: Option<&str>) -> Result<(), GitError> {
    let remote = remote.unwrap_or("origin");
    validate_remote_name(remote)?;
    let branch = match branch {
        Some(b) => b.to_string(),
        None => current_branch(dir).ok_or_else(|| GitError::Failed {
            args: "push".into(),
            stderr: "HEAD is detached or not a git repository".into(),
        })?,
    };
    validate_ref_name(&branch)?;
    let configured_remotes = git_line(dir, &["remote"])?;
    if !configured_remotes.lines().any(|line| line.trim() == remote) {
        return Err(GitError::Failed {
            args: "push".into(),
            stderr: format!("remote `{remote}` is not configured"),
        });
    }
    git_write(dir, &["push", "-u", remote, &branch], PUSH_TIMEOUT)?;
    Ok(())
}

fn summarize_checks(rollup: Option<&serde_json::Value>) -> Option<String> {
    let items = rollup.and_then(serde_json::Value::as_array)?;
    if items.is_empty() {
        return None;
    }
    let mut any_pending = false;
    let mut any_passing = false;
    for item in items {
        let conclusion = item
            .get("conclusion")
            .and_then(serde_json::Value::as_str)
            .map(str::to_ascii_uppercase);
        let state = item
            .get("state")
            .and_then(serde_json::Value::as_str)
            .map(str::to_ascii_uppercase);
        let status = item
            .get("status")
            .and_then(serde_json::Value::as_str)
            .map(str::to_ascii_uppercase);

        let failed = matches!(
            conclusion.as_deref(),
            Some(
                "FAILURE"
                    | "TIMED_OUT"
                    | "CANCELLED"
                    | "ACTION_REQUIRED"
                    | "STARTUP_FAILURE"
                    | "ERROR"
            )
        ) || matches!(state.as_deref(), Some("FAILURE" | "ERROR"));
        if failed {
            return Some("failing".to_string());
        }

        let pending = matches!(
            status.as_deref(),
            Some("QUEUED" | "IN_PROGRESS" | "PENDING" | "WAITING" | "REQUESTED")
        ) || matches!(state.as_deref(), Some("PENDING" | "EXPECTED"))
            || (conclusion.as_deref().is_none_or(str::is_empty)
                && state.as_deref().is_none_or(str::is_empty));
        if pending {
            any_pending = true;
            continue;
        }

        let passed = matches!(
            conclusion.as_deref(),
            Some("SUCCESS" | "NEUTRAL" | "SKIPPED")
        ) || matches!(state.as_deref(), Some("SUCCESS"));
        if passed {
            any_passing = true;
        }
    }
    if any_pending {
        Some("pending".to_string())
    } else if any_passing {
        Some("passing".to_string())
    } else {
        None
    }
}

pub fn pr_status(dir: &Path) -> GitPrStatus {
    let branch = current_branch(dir);
    if process::which("gh").is_none() {
        return GitPrStatus {
            installed: false,
            number: None,
            title: None,
            url: None,
            state: None,
            checks_state: None,
            branch,
        };
    }
    let mut cmd = process::command("gh");
    cmd.current_dir(dir).args([
        "pr",
        "view",
        "--json",
        "number,title,url,state,statusCheckRollup",
    ]);
    let out = match process::run(cmd, TIMEOUT, MAX_OUTPUT) {
        Ok(o) if o.success() => o,
        _ => {
            return GitPrStatus {
                installed: true,
                number: None,
                title: None,
                url: None,
                state: None,
                checks_state: None,
                branch,
            };
        }
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return GitPrStatus {
            installed: true,
            number: None,
            title: None,
            url: None,
            state: None,
            checks_state: None,
            branch,
        };
    };
    GitPrStatus {
        installed: true,
        number: val.get("number").and_then(serde_json::Value::as_u64),
        title: val
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        url: val
            .get("url")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        state: val
            .get("state")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        checks_state: summarize_checks(val.get("statusCheckRollup")),
        branch,
    }
}

pub fn create_pr(dir: &Path, req: &GitCreatePrRequest) -> Result<GitPrStatus, GitError> {
    let title = req.title.trim();
    if title.is_empty() {
        return Err(GitError::Failed {
            args: "gh pr create".into(),
            stderr: "PR title must not be empty".into(),
        });
    }
    if let Some(base) = req.base.as_deref() {
        validate_ref_name(base)?;
    }
    if process::which("gh").is_none() {
        return Err(GitError::Failed {
            args: "gh pr create".into(),
            stderr: "gh CLI is not installed or not on PATH".into(),
        });
    }
    let mut cmd = process::command("gh");
    cmd.current_dir(dir)
        .args(["pr", "create", "--title", title, "--body", &req.body]);
    if req.draft {
        cmd.arg("--draft");
    }
    if let Some(base) = req.base.as_deref() {
        cmd.args(["--base", base]);
    }
    let out = process::run(cmd, PUSH_TIMEOUT, MAX_OUTPUT).map_err(|e| match e {
        RunError::NotFound(_) => GitError::Failed {
            args: "gh pr create".into(),
            stderr: "gh CLI is not installed or not on PATH".into(),
        },
        other => GitError::Run(other),
    })?;
    if !out.success() {
        return Err(GitError::Failed {
            args: "gh pr create".into(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(pr_status(dir))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `git` with deterministic identity for test repos.
    pub(crate) fn run_git(dir: &Path, args: &[&str]) {
        let st = crate::process::command("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(st.status.success(), "git {args:?}: {st:?}");
    }

    #[test]
    fn normalize_remote_variants() {
        let want = Some("github.com/owner/repo".to_string());
        for url in [
            "https://github.com/Owner/Repo.git",
            "https://user:pw@github.com/owner/repo",
            "https://github.com:443/owner/repo/",
            "ssh://git@github.com/owner/repo.git",
            "ssh://git@github.com:22/owner/repo.git",
            "git@github.com:owner/repo.git",
            "github.com:owner/repo",
            "git://github.com/owner/repo.git",
        ] {
            assert_eq!(normalize_remote(url), want, "{url}");
        }
        assert_eq!(
            normalize_remote("https://gitlab.com/group/sub/proj.git").as_deref(),
            Some("gitlab.com/group/sub/proj")
        );
        for local in [
            "/srv/git/repo.git",
            "../repo",
            "C:\\repos\\x.git",
            "C:/repos/x.git",
            "file:///srv/repo.git",
            "",
        ] {
            assert_eq!(normalize_remote(local), None, "{local}");
        }
    }

    #[test]
    fn parse_status_v2() {
        let out = b"# branch.oid 0123abc\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -1\0\
1 .M N... 100644 100644 100644 aaa bbb src/a b.rs\0\
2 R. N... 100644 100644 100644 aaa bbb R100 new.rs\0old.rs\0\
u UU N... 100644 100644 100644 100644 a b c conflict.rs\0\
? untracked.txt\0";
        let st = parse_status(out, Path::new("/r"));
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!(st.head.as_deref(), Some("0123abc"));
        assert_eq!(st.upstream.as_deref(), Some("origin/main"));
        assert_eq!((st.ahead, st.behind), (2, 1));
        assert_eq!(st.entries.len(), 4);
        assert_eq!(st.entries[0].path, "src/a b.rs");
        assert_eq!(st.entries[0].worktree, "M");
        assert_eq!(st.entries[1].orig_path.as_deref(), Some("old.rs"));
        assert!(st.entries[2].conflicted);
        assert_eq!(st.entries[3].index, "?");
        let detached = parse_status(
            b"# branch.oid (initial)\0# branch.head (detached)\0",
            Path::new("/r"),
        );
        assert_eq!((detached.head, detached.branch), (None, None));
    }

    #[test]
    fn repo_info_and_worktree() {
        if !is_installed() {
            eprintln!("git missing; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init"]);
        run_git(
            &repo,
            &["remote", "add", "origin", "git@github.com:o/r.git"],
        );
        std::fs::write(repo.join("f.txt"), "one\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);
        std::fs::create_dir(repo.join("sub")).unwrap();

        let info = repo_info(&repo.join("sub")).unwrap().unwrap();
        let canon = dunce::canonicalize(&repo).unwrap();
        assert_eq!(info.toplevel, canon);
        assert_eq!(info.main_root, canon);
        assert_eq!(info.remote.as_deref(), Some("github.com/o/r"));
        assert_eq!(current_branch(&repo).as_deref(), Some("main"));

        let wt = dir.path().join("wt");
        worktree_add(&repo, &wt, "blirp/test").unwrap();
        let wi = repo_info(&wt).unwrap().unwrap();
        assert_eq!(wi.toplevel, dunce::canonicalize(&wt).unwrap());
        assert_eq!(wi.main_root, canon);

        std::fs::write(repo.join("f.txt"), "two\n").unwrap();
        let st = status(&repo).unwrap();
        assert_eq!(st.entries.len(), 1);
        let (d, truncated) = diff(&repo, Some("f.txt"), 1 << 20).unwrap();
        assert!(d.contains("+two") && !truncated, "{d}");

        let plain = dir.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert_eq!(repo_info(&plain).unwrap(), None);
    }

    #[test]
    fn pathspec_magic_stays_inside_root() {
        if !is_installed() {
            eprintln!("git missing; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        run_git(&repo, &["init"]);
        std::fs::write(repo.join("outside.txt"), "one\n").unwrap();
        std::fs::write(repo.join("sub/inside.txt"), "one\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);
        std::fs::write(repo.join("outside.txt"), "leak\n").unwrap();
        std::fs::write(repo.join("sub/inside.txt"), "two\n").unwrap();

        let sub = repo.join("sub");
        let (d, _) = diff(&sub, Some("inside.txt"), 1 << 20).unwrap();
        assert!(d.contains("+two"), "{d}");
        for magic in [":(top)outside.txt", ":/outside.txt", ":/", ":(glob)**", "*"] {
            let (d, _) = diff(&sub, Some(magic), 1 << 20).unwrap();
            assert!(!d.contains("leak"), "{magic}: {d}");
        }
    }

    /// A cloned repo's config names commands; none of them may run when we
    /// only read the repo.
    #[test]
    fn untrusted_repo_config_never_runs_commands() {
        if !is_installed() {
            eprintln!("git missing; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init"]);
        std::fs::write(repo.join(".gitattributes"), "f.txt filter=evil diff=evil\n").unwrap();
        std::fs::write(repo.join("f.txt"), "one\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);
        // Each command drops a marker next to the repo (hooks run in the work tree).
        for (key, cmd) in [
            ("core.fsmonitor", "touch ../fsmonitor.ran; true"),
            ("filter.evil.clean", "touch ../clean.ran; cat"),
            ("filter.evil.smudge", "touch ../smudge.ran; cat"),
            ("filter.evil.required", "true"),
            ("diff.evil.textconv", "touch ../textconv.ran; cat"),
            ("diff.evil.command", "touch ../extdiff.ran; true"),
            ("diff.external", "touch ../external.ran; true"),
        ] {
            run_git(&repo, &["config", key, cmd]);
        }
        std::fs::write(repo.join("f.txt"), "two\n").unwrap();
        let markers = ["fsmonitor.ran", "clean.ran", "textconv.ran"].map(|m| dir.path().join(m));

        // Control: stock git runs them, so the assertions below mean something.
        for args in [
            &["status"][..],
            &["diff", "HEAD"],
            &["diff", "HEAD", "--no-ext-diff"],
        ] {
            crate::process::command("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
        }
        for m in &markers {
            assert!(m.exists(), "control: {} not created", m.display());
        }
        let all = [
            "fsmonitor.ran",
            "clean.ran",
            "smudge.ran",
            "textconv.ran",
            "extdiff.ran",
            "external.ran",
        ];
        for m in all {
            let _ = std::fs::remove_file(dir.path().join(m));
        }

        let st = status(&repo).unwrap();
        assert_eq!(st.entries.len(), 1, "{st:?}");
        let (d, _) = diff(&repo, None, 1 << 20).unwrap();
        assert!(d.contains("+two"), "{d}");
        diff(&repo, Some("f.txt"), 1 << 20).unwrap();
        repo_info(&repo).unwrap().unwrap();
        current_branch(&repo);
        for m in all {
            assert!(!dir.path().join(m).exists(), "{m} ran");
        }
    }

    #[test]
    fn stage_unstage_and_commit_on_temp_repo() {
        if !is_installed() {
            eprintln!("git missing; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "tester"]);
        run_git(&repo, &["config", "user.email", "tester@example.com"]);
        run_git(&repo, &["config", "commit.gpgsign", "false"]);

        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        stage_files(&repo, &["a.txt".into()]).unwrap();
        let sha1 = commit(&repo, "initial commit").unwrap();
        assert!(!sha1.is_empty());

        // Modify a.txt and create b.txt; stage both, unstage a.txt, commit b.txt.
        std::fs::write(repo.join("a.txt"), "two\n").unwrap();
        std::fs::write(repo.join("b.txt"), "bee\n").unwrap();
        stage_files(&repo, &[]).unwrap();
        let st = status(&repo).unwrap();
        assert!(
            st.entries
                .iter()
                .any(|e| e.path == "a.txt" && e.index == "M")
        );
        assert!(
            st.entries
                .iter()
                .any(|e| e.path == "b.txt" && e.index == "A")
        );

        unstage_files(&repo, &["a.txt".into()]).unwrap();
        let st = status(&repo).unwrap();
        assert!(
            st.entries
                .iter()
                .any(|e| e.path == "a.txt" && e.index == "." && e.worktree == "M")
        );
        assert!(
            st.entries
                .iter()
                .any(|e| e.path == "b.txt" && e.index == "A")
        );

        let sha2 = commit(&repo, "add b").unwrap();
        assert!(!sha2.is_empty());
        assert_ne!(sha1, sha2);

        // Unstage all resets staged changes back to unstaged.
        stage_files(&repo, &["a.txt".into()]).unwrap();
        unstage_files(&repo, &[]).unwrap();
        let st = status(&repo).unwrap();
        assert_eq!(st.entries.len(), 1);
        assert_eq!(st.entries[0].path, "a.txt");
        assert_eq!(st.entries[0].index, ".");
        assert_eq!(st.entries[0].worktree, "M");
    }

    #[test]
    fn rejects_invalid_paths_refs_and_empty_messages() {
        let dir = tempfile::tempdir().unwrap();
        for bad_path in [
            "",
            "../escape",
            "a/../b",
            "-flag",
            "--all",
            "/abs/path",
            "\\abs\\path",
            "nul\0byte",
        ] {
            assert!(
                stage_files(dir.path(), &[bad_path.into()]).is_err(),
                "stage accepted {bad_path:?}"
            );
            assert!(
                unstage_files(dir.path(), &[bad_path.into()]).is_err(),
                "unstage accepted {bad_path:?}"
            );
        }
        for bad_ref in [
            "",
            "-flag",
            "--delete",
            "a..b",
            "has space",
            "nul\0byte",
            ":main",
            "HEAD:main",
            "+main",
            "main@{0}",
            "bad\x07ctrl",
        ] {
            assert!(
                push(dir.path(), Some(bad_ref), Some("main")).is_err(),
                "push accepted remote {bad_ref:?}"
            );
            assert!(
                push(dir.path(), Some("origin"), Some(bad_ref)).is_err(),
                "push accepted branch {bad_ref:?}"
            );
            assert!(
                create_pr(
                    dir.path(),
                    &GitCreatePrRequest {
                        title: "valid".into(),
                        body: String::new(),
                        draft: false,
                        base: Some(bad_ref.into()),
                    }
                )
                .is_err(),
                "create_pr accepted base {bad_ref:?}"
            );
        }
        assert!(commit(dir.path(), "   ").is_err());
        assert!(
            create_pr(
                dir.path(),
                &GitCreatePrRequest {
                    title: "   ".into(),
                    body: String::new(),
                    draft: false,
                    base: None,
                }
            )
            .is_err()
        );
    }

    #[test]
    fn unstage_files_works_on_unborn_head() {
        if !is_installed() {
            eprintln!("git missing; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init"]);

        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        std::fs::write(repo.join("b.txt"), "two\n").unwrap();
        stage_files(&repo, &[]).unwrap();

        // Unstage a single file on unborn HEAD.
        unstage_files(&repo, &["a.txt".into()]).unwrap();
        let st = status(&repo).unwrap();
        assert!(
            st.entries
                .iter()
                .any(|e| e.path == "a.txt" && e.index == "?" && e.worktree == "?"),
            "expected a.txt untracked: {st:?}"
        );
        assert!(
            st.entries
                .iter()
                .any(|e| e.path == "b.txt" && e.index == "A"),
            "expected b.txt still staged: {st:?}"
        );

        // Unstage all remaining files on unborn HEAD.
        unstage_files(&repo, &[]).unwrap();
        let st = status(&repo).unwrap();
        assert!(
            st.entries
                .iter()
                .all(|e| e.index == "?" && e.worktree == "?"),
            "expected all files untracked after unstage all: {st:?}"
        );
        // Working tree files remain intact.
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt")).unwrap(),
            "one\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("b.txt")).unwrap(),
            "two\n"
        );
    }

    #[test]
    fn push_rejects_url_remotes_unknown_remotes_and_refspec_injection() {
        if !is_installed() {
            eprintln!("git missing; skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run_git(&repo, &["init"]);
        std::fs::write(repo.join("f.txt"), "hi\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);
        run_git(
            &repo,
            &["remote", "add", "origin", "https://example.invalid/o/r.git"],
        );

        for bad_remote in [
            "https://evil.example/repo.git",
            "file:///tmp/repo",
            "git@github.com:o/r.git",
            "../other",
            "nonexistent",
        ] {
            assert!(
                push(&repo, Some(bad_remote), Some("main")).is_err(),
                "push unexpectedly accepted remote {bad_remote:?}"
            );
        }
        for bad_branch in [":main", "+main", "HEAD:refs/heads/main", "main@{1}"] {
            assert!(
                push(&repo, Some("origin"), Some(bad_branch)).is_err(),
                "push unexpectedly accepted branch {bad_branch:?}"
            );
        }
    }
}
