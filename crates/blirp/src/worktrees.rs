//! The git worktrees blirp made for sessions (§7) under
//! `BLIRP_HOME/worktrees`: listed by `blirp worktrees list` (reading the
//! database, no daemon needed) and `GET /api/worktrees`, pruned by
//! `POST /api/worktrees/prune`, plus lifecycle recipes, bootstrap file copy &
//! directory symlinks, multi-port env injection, and bounded script execution.

use crate::api::{ApiError, ApiResult};
use crate::state::SharedState;
use axum::http::StatusCode;
use blirp_core::git;
use blirp_core::model::{
    ArchiveWorktreeResponse, PrunedWorktree, Session, WorktreeInfo, WorktreeRecipeSummary,
    WorktreeScriptOutput, WorktreeState,
};
use blirp_core::paths::Paths;
use blirp_core::proc_tree::ProcessTree;
use blirp_core::redact::redact;
use blirp_core::store::Store;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::TcpListener;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// Maximum size of a single untracked file copied into a new worktree (5 MiB).
const WORKTREE_COPY_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum captured stdout or stderr bytes per worktree script invocation (32 KiB).
const MAX_SCRIPT_OUTPUT_BYTES: usize = 32 * 1024;
/// Read ceiling per stream (36 KiB) so secrets straddling the 32 KiB boundary
/// are captured in full and redacted before final truncation.
const SCRIPT_READ_CAP_BYTES: usize = MAX_SCRIPT_OUTPUT_BYTES + 4096;
/// Filename under `paths.launch_dir(session_id)` storing persisted worktree ports.
const WORKTREE_PORTS_FILE: &str = "worktree-ports.json";
/// Default timeout for worktree lifecycle and run scripts.
pub const DEFAULT_SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);

static ARCHIVING_SESSIONS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct ArchiveInFlightGuard {
    session_id: String,
}

impl ArchiveInFlightGuard {
    fn acquire(session_id: &str) -> Result<Self, ApiError> {
        let mut set = ARCHIVING_SESSIONS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !set.insert(session_id.to_string()) {
            return Err(ApiError::conflict(
                "archive_in_progress",
                "an archive operation is already in progress for this worktree",
            ));
        }
        Ok(Self {
            session_id: session_id.to_string(),
        })
    }
}

impl Drop for ArchiveInFlightGuard {
    fn drop(&mut self) {
        let mut set = ARCHIVING_SESSIONS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        set.remove(&self.session_id);
    }
}

struct KillTreeOnDrop(ProcessTree);

impl Drop for KillTreeOnDrop {
    fn drop(&mut self) {
        self.0.force_kill();
    }
}

/// Parsed scripts from a worktree recipe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeScripts {
    pub setup: Option<String>,
    pub archive: Option<String>,
    pub run: BTreeMap<String, String>,
}

/// Resolved worktree recipe for a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRecipe {
    pub source: Option<String>,
    pub copy_files: Vec<String>,
    pub symlink_dirs: Vec<String>,
    pub ports: u8,
    pub scripts: WorktreeScripts,
}

impl Default for WorktreeRecipe {
    fn default() -> Self {
        Self {
            source: None,
            copy_files: Vec::new(),
            symlink_dirs: Vec::new(),
            ports: 1,
            scripts: WorktreeScripts::default(),
        }
    }
}

#[derive(serde::Deserialize, Default)]
struct WorktreeToml {
    #[serde(default)]
    copy_files: Vec<String>,
    #[serde(default)]
    symlink_dirs: Vec<String>,
    #[serde(default)]
    ports: Option<u8>,
    #[serde(default)]
    worktree: Option<WorktreeTomlSection>,
    #[serde(default)]
    scripts: Option<WorktreeTomlScripts>,
}

#[derive(serde::Deserialize, Default)]
struct WorktreeTomlSection {
    #[serde(default)]
    copy_files: Vec<String>,
    #[serde(default)]
    symlink_dirs: Vec<String>,
    #[serde(default)]
    ports: Option<u8>,
}

#[derive(serde::Deserialize, Default)]
struct WorktreeTomlScripts {
    #[serde(default)]
    setup: Option<String>,
    #[serde(default)]
    archive: Option<String>,
    #[serde(default)]
    run: BTreeMap<String, String>,
}

fn clamp_ports(raw: Option<u8>) -> u8 {
    raw.unwrap_or(1).clamp(1, 8)
}

fn non_empty_trimmed(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn parse_conductor_toml(raw: &str) -> Result<WorktreeRecipe, toml::de::Error> {
    let val: toml::Value = toml::from_str(raw)?;
    let mut recipe = WorktreeRecipe {
        source: Some(".conductor/settings.toml".to_string()),
        ..WorktreeRecipe::default()
    };
    let collect_strings =
        |tbl: &toml::map::Map<String, toml::Value>, key: &str, out: &mut Vec<String>| {
            if let Some(arr) = tbl.get(key).and_then(toml::Value::as_array) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        out.push(s.to_string());
                    }
                }
            }
        };
    if let Some(root) = val.as_table() {
        collect_strings(root, "copy_files", &mut recipe.copy_files);
        collect_strings(root, "symlink_dirs", &mut recipe.symlink_dirs);
        if let Some(p) = root.get("ports").and_then(toml::Value::as_integer) {
            recipe.ports = u8::try_from(p.clamp(1, 8)).unwrap_or(1);
        }
        if let Some(wt) = root.get("worktree").and_then(toml::Value::as_table) {
            collect_strings(wt, "copy_files", &mut recipe.copy_files);
            collect_strings(wt, "symlink_dirs", &mut recipe.symlink_dirs);
            if let Some(p) = wt.get("ports").and_then(toml::Value::as_integer) {
                recipe.ports = u8::try_from(p.clamp(1, 8)).unwrap_or(1);
            }
        }
        if let Some(scripts) = root.get("scripts").and_then(toml::Value::as_table) {
            recipe.scripts.setup = non_empty_trimmed(
                scripts
                    .get("setup")
                    .and_then(toml::Value::as_str)
                    .map(String::from),
            );
            recipe.scripts.archive = non_empty_trimmed(
                scripts
                    .get("archive")
                    .and_then(toml::Value::as_str)
                    .map(String::from),
            );
            if let Some(run_val) = scripts.get("run") {
                if let Some(cmd) = run_val.as_str() {
                    if let Some(clean) = non_empty_trimmed(Some(cmd.to_string())) {
                        recipe.scripts.run.insert("default".to_string(), clean);
                    }
                } else if let Some(tbl) = run_val.as_table() {
                    for (k, v) in tbl {
                        if let Some(cmd) = v.as_str()
                            && let Some(clean) = non_empty_trimmed(Some(cmd.to_string()))
                        {
                            recipe.scripts.run.insert(k.clone(), clean);
                        }
                    }
                }
            }
        }
    }
    Ok(recipe)
}

fn parse_conductor_json(raw: &str) -> Result<WorktreeRecipe, serde_json::Error> {
    let val: serde_json::Value = serde_json::from_str(raw)?;
    let mut recipe = WorktreeRecipe {
        source: Some("conductor.json".to_string()),
        ..WorktreeRecipe::default()
    };
    let collect_strings =
        |obj: &serde_json::Map<String, serde_json::Value>, key: &str, out: &mut Vec<String>| {
            if let Some(arr) = obj.get(key).and_then(serde_json::Value::as_array) {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        out.push(s.to_string());
                    }
                }
            }
        };
    if let Some(root) = val.as_object() {
        collect_strings(root, "copy_files", &mut recipe.copy_files);
        collect_strings(root, "symlink_dirs", &mut recipe.symlink_dirs);
        if let Some(p) = root.get("ports").and_then(serde_json::Value::as_i64) {
            recipe.ports = u8::try_from(p.clamp(1, 8)).unwrap_or(1);
        }
        if let Some(wt) = root.get("worktree").and_then(serde_json::Value::as_object) {
            collect_strings(wt, "copy_files", &mut recipe.copy_files);
            collect_strings(wt, "symlink_dirs", &mut recipe.symlink_dirs);
            if let Some(p) = wt.get("ports").and_then(serde_json::Value::as_i64) {
                recipe.ports = u8::try_from(p.clamp(1, 8)).unwrap_or(1);
            }
        }
        if let Some(scripts) = root.get("scripts").and_then(serde_json::Value::as_object) {
            recipe.scripts.setup = non_empty_trimmed(
                scripts
                    .get("setup")
                    .and_then(serde_json::Value::as_str)
                    .map(String::from),
            );
            recipe.scripts.archive = non_empty_trimmed(
                scripts
                    .get("archive")
                    .and_then(serde_json::Value::as_str)
                    .map(String::from),
            );
            if let Some(run_val) = scripts.get("run") {
                if let Some(cmd) = run_val.as_str() {
                    if let Some(clean) = non_empty_trimmed(Some(cmd.to_string())) {
                        recipe.scripts.run.insert("default".to_string(), clean);
                    }
                } else if let Some(obj) = run_val.as_object() {
                    for (k, v) in obj {
                        if let Some(cmd) = v.as_str()
                            && let Some(clean) = non_empty_trimmed(Some(cmd.to_string()))
                        {
                            recipe.scripts.run.insert(k.clone(), clean);
                        }
                    }
                }
            }
        }
    }
    Ok(recipe)
}

/// Load a repository's worktree recipe (`.blirp/worktree.toml` primary,
/// falling back to `.conductor/settings.toml` or `conductor.json`), and
/// merge any `.worktreeinclude` entries into `copy_files`.
pub fn load_recipe(repo_root: &Path) -> WorktreeRecipe {
    let mut recipe = WorktreeRecipe::default();

    let blirp_toml = repo_root.join(".blirp").join("worktree.toml");
    let conductor_toml = repo_root.join(".conductor").join("settings.toml");
    let conductor_json = repo_root.join("conductor.json");

    if blirp_toml.is_file() {
        recipe.source = Some(".blirp/worktree.toml".to_string());
        match std::fs::read_to_string(&blirp_toml) {
            Ok(raw) => match toml::from_str::<WorktreeToml>(&raw) {
                Ok(parsed) => {
                    recipe.copy_files.extend(parsed.copy_files);
                    recipe.symlink_dirs.extend(parsed.symlink_dirs);
                    let mut ports = parsed.ports;
                    if let Some(sec) = parsed.worktree {
                        recipe.copy_files.extend(sec.copy_files);
                        recipe.symlink_dirs.extend(sec.symlink_dirs);
                        if sec.ports.is_some() {
                            ports = sec.ports;
                        }
                    }
                    recipe.ports = clamp_ports(ports);
                    if let Some(scripts) = parsed.scripts {
                        recipe.scripts.setup = non_empty_trimmed(scripts.setup);
                        recipe.scripts.archive = non_empty_trimmed(scripts.archive);
                        for (k, v) in scripts.run {
                            if let Some(clean) = non_empty_trimmed(Some(v)) {
                                recipe.scripts.run.insert(k, clean);
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        path = %blirp_toml.display(),
                        error = %e,
                        "parsing .blirp/worktree.toml failed"
                    );
                }
            },
            Err(e) => {
                tracing::warn!(
                    path = %blirp_toml.display(),
                    error = %e,
                    "reading .blirp/worktree.toml failed"
                );
            }
        }
    } else if conductor_toml.is_file() {
        match std::fs::read_to_string(&conductor_toml) {
            Ok(raw) => match parse_conductor_toml(&raw) {
                Ok(parsed) => recipe = parsed,
                Err(e) => {
                    recipe.source = Some(".conductor/settings.toml".to_string());
                    tracing::warn!(
                        path = %conductor_toml.display(),
                        error = %e,
                        "parsing .conductor/settings.toml failed"
                    );
                }
            },
            Err(e) => {
                tracing::warn!(
                    path = %conductor_toml.display(),
                    error = %e,
                    "reading .conductor/settings.toml failed"
                );
            }
        }
    } else if conductor_json.is_file() {
        match std::fs::read_to_string(&conductor_json) {
            Ok(raw) => match parse_conductor_json(&raw) {
                Ok(parsed) => recipe = parsed,
                Err(e) => {
                    recipe.source = Some("conductor.json".to_string());
                    tracing::warn!(
                        path = %conductor_json.display(),
                        error = %e,
                        "parsing conductor.json failed"
                    );
                }
            },
            Err(e) => {
                tracing::warn!(
                    path = %conductor_json.display(),
                    error = %e,
                    "reading conductor.json failed"
                );
            }
        }
    }

    let include_path = repo_root.join(".worktreeinclude");
    if include_path.is_file() {
        match std::fs::read_to_string(&include_path) {
            Ok(raw) => {
                for line in raw.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with('#') {
                        recipe.copy_files.push(trimmed.to_string());
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    path = %include_path.display(),
                    error = %e,
                    "reading .worktreeinclude failed"
                );
            }
        }
    }

    recipe
}

fn canonical_path_for_match(path: &Path) -> PathBuf {
    let canon = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        PathBuf::from(canon.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        canon
    }
}

/// Check whether `repo_root` is trusted to execute worktree lifecycle scripts.
/// Requires an absolute path entry matching `repo_root`'s canonical path
/// exactly (case-insensitive on Windows, exact on Unix).
pub fn is_trusted_worktree_project(repo_root: &Path, trusted: &[String]) -> bool {
    if trusted.is_empty() {
        return false;
    }
    let canon_repo = canonical_path_for_match(repo_root);
    trusted.iter().any(|entry| {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return false;
        }
        let entry_path = Path::new(trimmed);
        if !entry_path.is_absolute() {
            return false;
        }
        let canon_entry = canonical_path_for_match(entry_path);
        canon_repo == canon_entry
    })
}

/// Build an API summary of a repository's worktree recipe and trust status.
pub fn recipe_summary(repo_root: &Path, trusted_projects: &[String]) -> WorktreeRecipeSummary {
    let canon_root = dunce::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let recipe = load_recipe(&canon_root);
    let trusted = is_trusted_worktree_project(&canon_root, trusted_projects);
    let has_setup = recipe.scripts.setup.is_some();
    let has_archive = recipe.scripts.archive.is_some();
    let run_scripts = recipe.scripts.run.keys().cloned().collect();
    WorktreeRecipeSummary {
        source: recipe.source,
        repo_root: Some(canon_root.display().to_string()),
        trusted,
        copy_files: recipe.copy_files,
        symlink_dirs: recipe.symlink_dirs,
        ports: recipe.ports,
        has_setup,
        has_archive,
        run_scripts,
        setup_command: recipe.scripts.setup,
        archive_command: recipe.scripts.archive,
        run_commands: recipe.scripts.run,
    }
}

/// Empty summary returned for projects with no local git repo.
pub fn empty_recipe_summary() -> WorktreeRecipeSummary {
    WorktreeRecipeSummary {
        source: None,
        repo_root: None,
        trusted: false,
        copy_files: Vec::new(),
        symlink_dirs: Vec::new(),
        ports: 1,
        has_setup: false,
        has_archive: false,
        run_scripts: Vec::new(),
        setup_command: None,
        archive_command: None,
        run_commands: BTreeMap::new(),
    }
}

fn has_git_component(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(
            c,
            Component::Normal(part) if part.to_string_lossy().eq_ignore_ascii_case(".git")
        )
    })
}

fn parse_safe_rel_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || Path::new(trimmed).is_absolute()
    {
        return None;
    }
    let mut rel = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => rel.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if rel.as_os_str().is_empty() || has_git_component(&rel) {
        return None;
    }
    Some(rel)
}

fn has_symlink_ancestor(root: &Path, rel: &Path) -> bool {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                tracing::warn!(
                    path = %cur.display(),
                    error = %e,
                    "cannot inspect worktree bootstrap destination"
                );
                return true;
            }
        }
    }
    false
}

/// Copy `copy_files` and symlink `symlink_dirs` from `repo_root` into a newly
/// created `worktree`. Enforces repo-root and worktree-root confinement,
/// rejects `.git`, path traversal, absolute paths, and symlink escapes, skips
/// files over 5 MiB, never overwrites existing entries, and logs warnings
/// instead of failing worktree creation.
pub fn bootstrap_worktree(repo_root: &Path, worktree: &Path, recipe: &WorktreeRecipe) {
    let canon_repo = match dunce::canonicalize(repo_root) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                repo = %repo_root.display(),
                error = %e,
                "cannot canonicalize repo root for worktree bootstrap"
            );
            return;
        }
    };
    let canon_wt = match dunce::canonicalize(worktree) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                worktree = %worktree.display(),
                error = %e,
                "cannot canonicalize worktree root for bootstrap"
            );
            return;
        }
    };

    for raw in &recipe.copy_files {
        let trimmed = raw.trim();
        let Some(rel) = parse_safe_rel_path(trimmed) else {
            tracing::warn!(entry = %trimmed, "skipping unsafe worktree bootstrap path");
            continue;
        };

        let src = canon_repo.join(&rel);
        let src_sym = match std::fs::symlink_metadata(&src) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(
                    path = %src.display(),
                    error = %e,
                    "cannot access worktree bootstrap file"
                );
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
                tracing::warn!(
                    path = %src.display(),
                    error = %e,
                    "cannot access worktree bootstrap file"
                );
                continue;
            }
        };
        let Ok(canon_rel) = canon_src.strip_prefix(&canon_repo) else {
            tracing::warn!(
                entry = %trimmed,
                "skipping worktree bootstrap symlink escaping repo root"
            );
            continue;
        };
        if has_git_component(canon_rel) {
            tracing::warn!(entry = %trimmed, "skipping .git worktree bootstrap path");
            continue;
        }
        let meta = match std::fs::metadata(&canon_src) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(
                    path = %canon_src.display(),
                    error = %e,
                    "reading metadata for worktree bootstrap file failed"
                );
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
        if has_symlink_ancestor(&canon_wt, &rel) {
            tracing::warn!(
                entry = %trimmed,
                "skipping worktree bootstrap destination with symlink ancestor"
            );
            continue;
        }
        if dst.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::warn!(
                    dir = %parent.display(),
                    error = %e,
                    "creating parent dir for worktree bootstrap file failed"
                );
                continue;
            }
            match dunce::canonicalize(parent) {
                Ok(canon_parent) if canon_parent.starts_with(&canon_wt) => {}
                Ok(_) => {
                    tracing::warn!(
                        entry = %trimmed,
                        "skipping worktree bootstrap destination escaping worktree root"
                    );
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        dir = %parent.display(),
                        error = %e,
                        "canonicalizing parent dir for worktree bootstrap file failed"
                    );
                    continue;
                }
            }
        }
        if let Err(e) = std::fs::copy(&canon_src, &dst) {
            tracing::warn!(
                src = %canon_src.display(),
                dst = %dst.display(),
                error = %e,
                "copying worktree bootstrap file failed"
            );
        }
    }

    for raw in &recipe.symlink_dirs {
        let trimmed = raw.trim();
        let Some(rel) = parse_safe_rel_path(trimmed) else {
            tracing::warn!(entry = %trimmed, "skipping unsafe worktree symlink_dir path");
            continue;
        };

        let src = canon_repo.join(&rel);
        let src_sym = match std::fs::symlink_metadata(&src) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(
                    path = %src.display(),
                    error = %e,
                    "cannot access worktree symlink_dir source"
                );
                continue;
            }
        };
        if src_sym.file_type().is_symlink() {
            tracing::warn!(entry = %trimmed, "skipping symlink source in symlink_dirs");
            continue;
        }
        let canon_src = match dunce::canonicalize(&src) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!(
                    path = %src.display(),
                    error = %e,
                    "cannot canonicalize worktree symlink_dir source"
                );
                continue;
            }
        };
        let Ok(canon_rel) = canon_src.strip_prefix(&canon_repo) else {
            tracing::warn!(
                entry = %trimmed,
                "skipping worktree symlink_dir escaping repo root"
            );
            continue;
        };
        if has_git_component(canon_rel) {
            tracing::warn!(entry = %trimmed, "skipping .git worktree symlink_dir");
            continue;
        }
        let meta = match std::fs::metadata(&canon_src) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(
                    path = %canon_src.display(),
                    error = %e,
                    "reading metadata for worktree symlink_dir failed"
                );
                continue;
            }
        };
        if !meta.is_dir() {
            tracing::warn!(entry = %trimmed, "skipping non-directory in symlink_dirs");
            continue;
        }

        let dst = canon_wt.join(&rel);
        if has_symlink_ancestor(&canon_wt, &rel) {
            tracing::warn!(
                entry = %trimmed,
                "skipping worktree symlink_dir destination with symlink ancestor"
            );
            continue;
        }
        if dst.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::warn!(
                    dir = %parent.display(),
                    error = %e,
                    "creating parent dir for worktree symlink_dir failed"
                );
                continue;
            }
            match dunce::canonicalize(parent) {
                Ok(canon_parent) if canon_parent.starts_with(&canon_wt) => {}
                Ok(_) => {
                    tracing::warn!(
                        entry = %trimmed,
                        "skipping worktree symlink_dir destination escaping worktree root"
                    );
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        dir = %parent.display(),
                        error = %e,
                        "canonicalizing parent dir for worktree symlink_dir failed"
                    );
                    continue;
                }
            }
        }
        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(&canon_src, &dst);
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_dir(&canon_src, &dst);
        match link_res {
            Ok(()) => add_worktree_git_exclude(&canon_wt, &rel),
            Err(e) => {
                tracing::warn!(
                    src = %canon_src.display(),
                    dst = %dst.display(),
                    error = %e,
                    "creating worktree directory symlink failed"
                );
            }
        }
    }
}

/// Append `/<rel>` (deduplicated, POSIX separators) to the worktree's git
/// `info/exclude` file so symlinked directories do not dirty `git status`.
fn add_worktree_git_exclude(worktree: &Path, rel: &Path) {
    let output = match blirp_core::process::command("git")
        .arg("-C")
        .arg(worktree)
        .args(["rev-parse", "--git-path", "info/exclude"])
        .output()
    {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            tracing::warn!(
                worktree = %worktree.display(),
                stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                "resolving git info/exclude path failed"
            );
            return;
        }
        Err(e) => {
            tracing::warn!(
                worktree = %worktree.display(),
                error = %e,
                "running git rev-parse --git-path info/exclude failed"
            );
            return;
        }
    };
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw.is_empty() {
        return;
    }
    let raw_path = PathBuf::from(&raw);
    let exclude_path = if raw_path.is_absolute() {
        raw_path
    } else {
        worktree.join(raw_path)
    };
    if let Some(parent) = exclude_path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        tracing::warn!(
            path = %parent.display(),
            error = %e,
            "creating git info dir for exclude failed"
        );
        return;
    }
    let rel_posix = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    let entry = format!("/{rel_posix}");
    let existing = match std::fs::read_to_string(&exclude_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            tracing::warn!(
                path = %exclude_path.display(),
                error = %e,
                "reading git exclude file failed"
            );
            return;
        }
    };
    if existing.lines().any(|line| line.trim() == entry) {
        return;
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&entry);
    updated.push('\n');
    if let Err(e) = std::fs::write(&exclude_path, updated) {
        tracing::warn!(
            path = %exclude_path.display(),
            error = %e,
            "writing git exclude file failed"
        );
    }
}

/// Allocate `count.clamp(1, 8)` distinct free TCP ports on `127.0.0.1`.
pub fn allocate_ports(count: u8) -> Vec<u16> {
    let n = usize::from(count.clamp(1, 8));
    let mut listeners: Vec<TcpListener> = Vec::with_capacity(n);
    let mut ports: Vec<u16> = Vec::with_capacity(n);
    for _ in 0..n {
        if let Ok(listener) = TcpListener::bind("127.0.0.1:0")
            && let Ok(addr) = listener.local_addr()
        {
            ports.push(addr.port());
            listeners.push(listener);
        }
    }
    drop(listeners);
    if ports.len() < n {
        tracing::warn!(
            requested = n,
            allocated = ports.len(),
            "could not bind all requested worktree ports"
        );
    }
    ports
}

/// Persist allocated worktree ports for a session under its launch dir
/// (best-effort; failures are logged and ignored).
pub fn save_ports(paths: &Paths, session_id: &str, ports: &[u16]) {
    if ports.is_empty() {
        return;
    }
    let Ok(dir) = paths.launch_dir(session_id) else {
        return;
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(
            session = %session_id,
            error = %e,
            "creating launch dir for worktree ports failed"
        );
        return;
    }
    let path = dir.join(WORKTREE_PORTS_FILE);
    match serde_json::to_vec(ports) {
        Ok(bytes) => {
            if let Err(e) = std::fs::write(&path, bytes) {
                tracing::warn!(
                    session = %session_id,
                    path = %path.display(),
                    error = %e,
                    "writing worktree ports failed"
                );
            }
        }
        Err(e) => {
            tracing::warn!(
                session = %session_id,
                error = %e,
                "serializing worktree ports failed"
            );
        }
    }
}

/// Load persisted worktree ports for `session_id`, or allocate and persist
/// fresh ones when none are recorded yet.
pub fn load_or_allocate_ports(paths: &Paths, session_id: &str, count: u8) -> Vec<u16> {
    if let Ok(dir) = paths.launch_dir(session_id) {
        let path = dir.join(WORKTREE_PORTS_FILE);
        if let Ok(raw) = std::fs::read(&path)
            && let Ok(loaded) = serde_json::from_slice::<Vec<u16>>(&raw)
            && !loaded.is_empty()
            && loaded.iter().all(|&p| p > 0)
        {
            return loaded;
        }
    }
    let ports = allocate_ports(count);
    save_ports(paths, session_id, &ports);
    ports
}

/// Build worktree environment variables for a session whose worktree exists on
/// disk, reusing persisted ports when present.
pub fn worktree_env_for_session(paths: &Paths, session: &Session) -> Vec<(String, String)> {
    let Some(wt_str) = session.worktree.as_deref() else {
        return Vec::new();
    };
    let wt = Path::new(wt_str);
    if !wt.is_dir() {
        return Vec::new();
    }
    let Ok(Some(info)) = git::repo_info(wt) else {
        return Vec::new();
    };
    let recipe = load_recipe(&info.main_root);
    let ports = load_or_allocate_ports(paths, &session.id, recipe.ports);
    build_worktree_env(&info.main_root, wt, &session.id, &ports)
}

/// Build the standard worktree environment variables for a session or script.
pub fn build_worktree_env(
    repo_root: &Path,
    worktree: &Path,
    session_id: &str,
    ports: &[u16],
) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "BLIRP_WORKSPACE_PATH".to_string(),
            worktree.display().to_string(),
        ),
        (
            "BLIRP_ROOT_PATH".to_string(),
            repo_root.display().to_string(),
        ),
        ("BLIRP_SESSION_ID".to_string(), session_id.to_string()),
    ];
    if let Some(first) = ports.first() {
        env.push(("BLIRP_PORT".to_string(), first.to_string()));
        for (i, port) in ports.iter().enumerate() {
            env.push((format!("BLIRP_PORT_{i}"), port.to_string()));
        }
    }
    env
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
    out: Arc<Mutex<Vec<u8>>>,
    hit_cap: Arc<AtomicBool>,
) {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let mut guard = out.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.len() < cap {
                    let take = (cap - guard.len()).min(n);
                    guard.extend_from_slice(&buf[..take]);
                    if take < n {
                        hit_cap.store(true, Ordering::Relaxed);
                    }
                } else {
                    hit_cap.store(true, Ordering::Relaxed);
                }
            }
            Err(_) => break,
        }
    }
}

/// Decode, drop any partial final line when the 36 KiB read cap was hit,
/// redact secrets BEFORE truncating, then truncate on a UTF-8 char boundary
/// to `<= MAX_SCRIPT_OUTPUT_BYTES` (32 KiB).
fn finalize_script_stream(bytes: &[u8], hit_cap: bool, drain_timed_out: bool) -> (String, bool) {
    let decoded = String::from_utf8_lossy(bytes);
    let slice: &str = if hit_cap {
        match decoded.rfind('\n') {
            Some(idx) => &decoded[..=idx],
            None => &decoded,
        }
    } else {
        &decoded
    };
    let redacted = redact(slice);
    let mut truncated = hit_cap || drain_timed_out;
    let final_str = if redacted.len() > MAX_SCRIPT_OUTPUT_BYTES {
        truncated = true;
        let mut end = MAX_SCRIPT_OUTPUT_BYTES;
        while end > 0 && !redacted.is_char_boundary(end) {
            end -= 1;
        }
        redacted[..end].to_string()
    } else {
        redacted.into_owned()
    };
    (final_str, truncated)
}

fn build_script_command(
    command_str: &str,
    worktree: &Path,
    env: &[(String, String)],
) -> tokio::process::Command {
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
    cmd.current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_remove("BLIRP_MCP_CONTROL");
    for (k, v) in env {
        if !k.eq_ignore_ascii_case("BLIRP_MCP_CONTROL") {
            cmd.env(k, v);
        }
    }
    cmd
}

/// Run a bounded worktree lifecycle or user-defined script with process-tree
/// timeout cleanup, 32 KiB per-stream caps, and secret redaction.
pub async fn run_script(
    script_name: &str,
    command_str: &str,
    worktree: &Path,
    env: &[(String, String)],
    timeout: Duration,
) -> Result<WorktreeScriptOutput, ApiError> {
    let mut cmd = build_script_command(command_str, worktree, env);
    let mut child = cmd
        .spawn()
        .map_err(|e| ApiError::internal("spawning worktree script", e))?;

    #[cfg(windows)]
    let tree = KillTreeOnDrop(match child.raw_handle() {
        Some(handle) => ProcessTree::for_process_handle(handle),
        None => ProcessTree::none(),
    });
    #[cfg(unix)]
    let tree = KillTreeOnDrop(match child.id() {
        Some(pid) => ProcessTree::for_process_group(pid),
        None => ProcessTree::none(),
    });
    #[cfg(not(any(windows, unix)))]
    let tree = KillTreeOnDrop(ProcessTree::none());

    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stdout_hit_cap = Arc::new(AtomicBool::new(false));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_hit_cap = Arc::new(AtomicBool::new(false));

    let stdout_task = child.stdout.take().map(|out| {
        tokio::spawn(read_capped(
            out,
            SCRIPT_READ_CAP_BYTES,
            stdout_buf.clone(),
            stdout_hit_cap.clone(),
        ))
    });
    let stderr_task = child.stderr.take().map(|err| {
        tokio::spawn(read_capped(
            err,
            SCRIPT_READ_CAP_BYTES,
            stderr_buf.clone(),
            stderr_hit_cap.clone(),
        ))
    });

    let (exit_code, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => (status.code().unwrap_or(-1), false),
        Ok(Err(e)) => {
            tree.0.force_kill();
            return Err(ApiError::internal("waiting for worktree script", e));
        }
        Err(_) => {
            tree.0.force_kill();
            let _ = child.kill().await;
            let _ = child.wait().await;
            (-1, true)
        }
    };

    let drain_limit = Duration::from_secs(2);
    let stdout_drain_timeout = match stdout_task {
        Some(mut t) => {
            if tokio::time::timeout(drain_limit, &mut t).await.is_err() {
                t.abort();
                true
            } else {
                false
            }
        }
        None => false,
    };
    let stderr_drain_timeout = match stderr_task {
        Some(mut t) => {
            if tokio::time::timeout(drain_limit, &mut t).await.is_err() {
                t.abort();
                true
            } else {
                false
            }
        }
        None => false,
    };

    let stdout_bytes = stdout_buf
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let stderr_bytes = stderr_buf
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let (stdout, stdout_trunc) = finalize_script_stream(
        &stdout_bytes,
        stdout_hit_cap.load(Ordering::Relaxed),
        stdout_drain_timeout,
    );
    let (stderr, stderr_trunc) = finalize_script_stream(
        &stderr_bytes,
        stderr_hit_cap.load(Ordering::Relaxed),
        stderr_drain_timeout,
    );

    Ok(WorktreeScriptOutput {
        script: script_name.to_string(),
        exit_code,
        stdout,
        stderr,
        timed_out,
        truncated: stdout_trunc || stderr_trunc,
    })
}

/// Run a named `[scripts.run]` script for a session's worktree.
pub async fn run_worktree_script(
    state: &SharedState,
    session_id: &str,
    script_name: &str,
) -> ApiResult<WorktreeScriptOutput> {
    let st = state.clone();
    let sid = session_id.to_string();
    let name = script_name.to_string();
    let (wt, repo_root, cmd, ports) = crate::api::blocking(move || {
        let session = st
            .store
            .get_session(&sid)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        if session.machine_id != st.machine.id {
            return Err(ApiError::bad_request(
                "the worktree is on another machine; run scripts there",
            ));
        }
        let wt_str = session
            .worktree
            .ok_or_else(|| ApiError::conflict("no_worktree", "the session has no worktree"))?;
        let wt = PathBuf::from(&wt_str);
        if !wt.is_dir() {
            return Err(ApiError::conflict(
                "worktree_missing",
                "the worktree folder no longer exists on disk",
            ));
        }
        let info = git::repo_info(&wt)
            .map_err(|e| ApiError::internal("inspecting worktree repo", e))?
            .ok_or_else(|| ApiError::conflict("not_git", "the worktree is not a git work tree"))?;
        let recipe = load_recipe(&info.main_root);
        let cfg = st.config();
        if !is_trusted_worktree_project(&info.main_root, &cfg.harness.trusted_worktree_projects) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "worktree_scripts_untrusted",
                "worktree scripts are not trusted for this repository; trust the project first",
            ));
        }
        let cmd = recipe.scripts.run.get(&name).cloned().ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "script_not_found",
                format!("worktree script '{name}' is not defined in the recipe"),
            )
        })?;
        let ports = load_or_allocate_ports(&st.paths, &sid, recipe.ports);
        Ok((wt, info.main_root, cmd, ports))
    })
    .await?;

    let env = build_worktree_env(&repo_root, &wt, session_id, &ports);
    run_script(script_name, &cmd, &wt, &env, DEFAULT_SCRIPT_TIMEOUT).await
}

/// Run the optional `archive` lifecycle script (if trusted) and remove the
/// session's worktree.
pub async fn archive_worktree(
    state: &SharedState,
    session_id: &str,
    force: bool,
) -> ApiResult<ArchiveWorktreeResponse> {
    let _in_flight = ArchiveInFlightGuard::acquire(session_id)?;
    let st = state.clone();
    let sid = session_id.to_string();
    let prep = crate::api::blocking(move || {
        let session = st
            .store
            .get_session(&sid)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        if session.machine_id != st.machine.id {
            return Err(ApiError::bad_request(
                "the worktree is on another machine; archive it there",
            ));
        }
        let wt_str = session
            .worktree
            .clone()
            .ok_or_else(|| ApiError::conflict("no_worktree", "the session has no worktree"))?;
        if session.status.is_live()
            || st.terminals.get(&sid).is_some()
            || st.harness.get_live(&sid).is_some()
        {
            return Err(ApiError::conflict(
                "session_running",
                "the session is running; stop it first",
            ));
        }
        let wt = PathBuf::from(&wt_str);
        if !wt.is_dir() {
            return Ok(None);
        }
        if !force {
            let changes = git::status(&wt)
                .map_err(|e| ApiError::internal("reading worktree status", e))?
                .entries
                .len();
            if changes > 0 {
                return Err(ApiError::conflict(
                    "dirty_worktree",
                    format!(
                        "the worktree has {changes} uncommitted change(s); commit them or archive with force"
                    ),
                ));
            }
        }
        let info = git::repo_info(&wt)
            .map_err(|e| ApiError::internal("inspecting worktree repo", e))?;
        let Some(info) = info else {
            return Ok(None);
        };
        let recipe = load_recipe(&info.main_root);
        let Some(archive_cmd) = recipe.scripts.archive else {
            return Ok(None);
        };
        let cfg = st.config();
        let trusted =
            is_trusted_worktree_project(&info.main_root, &cfg.harness.trusted_worktree_projects);
        let ports = if trusted {
            load_or_allocate_ports(&st.paths, &sid, recipe.ports)
        } else {
            Vec::new()
        };
        Ok(Some((wt, info.main_root, archive_cmd, trusted, ports)))
    })
    .await?;

    let mut script_output = None;
    let mut script_skipped_untrusted = false;
    let mut remove_force = force;

    if let Some((wt, repo_root, archive_cmd, trusted, ports)) = prep {
        if trusted {
            let env = build_worktree_env(&repo_root, &wt, session_id, &ports);
            match run_script("archive", &archive_cmd, &wt, &env, DEFAULT_SCRIPT_TIMEOUT).await {
                Ok(out) => {
                    if (out.exit_code != 0 || out.timed_out) && !force {
                        let tail = if !out.stderr.trim().is_empty() {
                            out.stderr.trim()
                        } else {
                            out.stdout.trim()
                        };
                        let snippet: String = tail.chars().take(240).collect();
                        let msg = if out.timed_out {
                            format!("archive script timed out: {snippet}")
                        } else if snippet.is_empty() {
                            format!("archive script exited with code {}", out.exit_code)
                        } else {
                            format!(
                                "archive script exited with code {}: {snippet}",
                                out.exit_code
                            )
                        };
                        return Err(ApiError::new(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "archive_script_failed",
                            msg,
                        ));
                    }
                    if out.exit_code == 0 && !out.timed_out {
                        // Clean-tree validation already passed before the archive script ran;
                        // force removal so logs/temp files written by the script do not leave
                        // the worktree stuck after side effects already occurred.
                        remove_force = true;
                    }
                    script_output = Some(out);
                }
                Err(e) => {
                    if force {
                        tracing::warn!(
                            session = %session_id,
                            error = %e.message,
                            "archive script failed to execute; continuing with forced removal"
                        );
                    } else {
                        return Err(e);
                    }
                }
            }
        } else {
            script_skipped_untrusted = true;
        }
    }

    let st2 = state.clone();
    let sid2 = session_id.to_string();
    let session =
        crate::api::blocking(move || crate::sessions::remove_worktree(&st2, &sid2, remove_force))
            .await?;

    Ok(ArchiveWorktreeResponse {
        session,
        script_output,
        script_skipped_untrusted,
    })
}

/// The state of one worktree folder on disk.
fn inspect(path: &Path) -> (WorktreeState, i64, Option<String>) {
    if !path.is_dir() {
        return (WorktreeState::Missing, 0, None);
    }
    match git::status(path) {
        Ok(st) if st.entries.is_empty() => (WorktreeState::Clean, 0, None),
        Ok(st) => (
            WorktreeState::Changed,
            i64::try_from(st.entries.len()).unwrap_or(i64::MAX),
            None,
        ),
        Err(e) => (WorktreeState::Unknown, 0, Some(e.to_string())),
    }
}

/// Sessions of this machine with a worktree (none before the daemon's
/// first start recorded the machine id).
fn sessions(store: &Store) -> blirp_core::store::Result<Vec<Session>> {
    match store.machine_id()? {
        Some(machine) => store.sessions_with_worktree(&machine),
        None => Ok(Vec::new()),
    }
}

/// Worktree folders (`worktrees/<project>/<name>`) no session refers to.
fn orphans(paths: &Paths, known: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(projects) = std::fs::read_dir(paths.worktrees_dir()) else {
        return out;
    };
    for project in projects.filter_map(Result::ok) {
        let Ok(names) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for wt in names.filter_map(Result::ok).map(|e| e.path()) {
            let canonical = dunce::canonicalize(&wt).unwrap_or_else(|_| wt.clone());
            if wt.is_dir() && !known.contains(&canonical) {
                out.push(wt);
            }
        }
    }
    out.sort();
    out
}

/// Every session worktree of this machine (most recent session first),
/// then the folders no session refers to.
pub fn list(store: &Store, paths: &Paths) -> blirp_core::store::Result<Vec<WorktreeInfo>> {
    list_with_trust(store, paths, &[])
}

/// Like [`list`], also populating each worktree's `run_scripts` and
/// `recipe_trusted` by inspecting its own git repository root against
/// `trusted_projects`.
pub fn list_with_trust(
    store: &Store,
    paths: &Paths,
    trusted_projects: &[String],
) -> blirp_core::store::Result<Vec<WorktreeInfo>> {
    let sessions = sessions(store)?;
    let known: Vec<PathBuf> = sessions
        .iter()
        .filter_map(|s| s.worktree.as_deref())
        .map(|w| dunce::canonicalize(w).unwrap_or_else(|_| PathBuf::from(w)))
        .collect();
    let orphans = orphans(paths, &known);
    let mut recipe_cache: HashMap<PathBuf, (Vec<String>, bool)> = HashMap::new();
    let mut inspect_recipe = |wt: &Path, state: WorktreeState| -> (Vec<String>, bool) {
        if state == WorktreeState::Missing {
            return (Vec::new(), false);
        }
        let Ok(Some(info)) = git::repo_info(wt) else {
            return (Vec::new(), false);
        };
        if let Some(cached) = recipe_cache.get(&info.main_root) {
            return cached.clone();
        }
        let recipe = load_recipe(&info.main_root);
        let run_scripts: Vec<String> = recipe.scripts.run.keys().cloned().collect();
        let trusted = is_trusted_worktree_project(&info.main_root, trusted_projects);
        let val = (run_scripts, trusted);
        recipe_cache.insert(info.main_root, val.clone());
        val
    };
    let mut out: Vec<WorktreeInfo> = sessions
        .into_iter()
        .map(|s| {
            let path = s.worktree.clone().unwrap_or_default();
            let wt_path = Path::new(&path);
            let (state, changes, error) = inspect(wt_path);
            let (run_scripts, recipe_trusted) = inspect_recipe(wt_path, state);
            WorktreeInfo {
                path,
                session: Some(s),
                state,
                changes,
                error,
                run_scripts,
                recipe_trusted,
            }
        })
        .collect();
    out.extend(orphans.into_iter().map(|p| {
        let (state, changes, error) = inspect(&p);
        let (run_scripts, recipe_trusted) = inspect_recipe(&p, state);
        WorktreeInfo {
            path: p.display().to_string(),
            session: None,
            state,
            changes,
            error,
            run_scripts,
            recipe_trusted,
        }
    }));
    Ok(out)
}

/// Remove the worktree of every ended session that has no uncommitted
/// changes (untracked files count) or whose folder is already gone;
/// branches are kept. Running sessions, changes and an unknown state keep
/// it, with the reason. Folders without a session are never removed.
/// Blocking.
pub fn prune(state: &SharedState) -> ApiResult<Vec<PrunedWorktree>> {
    let mut out = Vec::new();
    for s in sessions(&state.store)? {
        let path = s.worktree.clone().unwrap_or_default();
        let keep = |reason: String| PrunedWorktree {
            path: path.clone(),
            session_id: s.id.clone(),
            removed: false,
            reason: Some(reason),
        };
        if s.status.is_live() || state.terminals.get(&s.id).is_some() {
            out.push(keep(format!("session {} is running", s.id)));
            continue;
        }
        match inspect(Path::new(&path)) {
            (WorktreeState::Changed, n, _) => {
                out.push(keep(format!("{n} uncommitted change(s)")));
                continue;
            }
            (WorktreeState::Unknown, _, e) => {
                out.push(keep(format!("status unknown: {}", e.unwrap_or_default())));
                continue;
            }
            (WorktreeState::Clean | WorktreeState::Missing, ..) => {}
        }
        match crate::sessions::remove_worktree(state, &s.id, false) {
            Ok(_) => out.push(PrunedWorktree {
                path: path.clone(),
                session_id: s.id.clone(),
                removed: true,
                reason: None,
            }),
            Err(ApiError { message, .. }) => out.push(keep(message)),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn parse_blirp_worktree_toml_and_clamp_ports() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".blirp")).unwrap();
        std::fs::write(
            repo.join(".blirp/worktree.toml"),
            r#"
copy_files = [".env"]
symlink_dirs = ["node_modules"]
ports = 99

[worktree]
copy_files = ["config/local.json"]
symlink_dirs = [".cache"]

[scripts]
setup = "npm ci"
archive = "rm -rf tmp"

[scripts.run]
dev = "npm run dev"
test = "npm test"
"#,
        )
        .unwrap();
        std::fs::write(
            repo.join(".worktreeinclude"),
            "# comment
.env.local
",
        )
        .unwrap();

        let recipe = load_recipe(&repo);
        assert_eq!(recipe.source.as_deref(), Some(".blirp/worktree.toml"));
        assert_eq!(recipe.ports, 8);
        assert_eq!(
            recipe.copy_files,
            vec![".env", "config/local.json", ".env.local"]
        );
        assert_eq!(recipe.symlink_dirs, vec!["node_modules", ".cache"]);
        assert_eq!(recipe.scripts.setup.as_deref(), Some("npm ci"));
        assert_eq!(recipe.scripts.archive.as_deref(), Some("rm -rf tmp"));
        assert_eq!(
            recipe.scripts.run.get("dev").map(String::as_str),
            Some("npm run dev")
        );
        assert_eq!(
            recipe.scripts.run.get("test").map(String::as_str),
            Some("npm test")
        );

        // Zero ports clamps to 1
        std::fs::write(
            repo.join(".blirp/worktree.toml"),
            "ports = 0
",
        )
        .unwrap();
        let clamped = load_recipe(&repo);
        assert_eq!(clamped.ports, 1);
    }

    #[test]
    fn parse_conductor_toml_and_json_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        let repo_toml = dir.path().join("repo_toml");
        std::fs::create_dir_all(repo_toml.join(".conductor")).unwrap();
        std::fs::write(
            repo_toml.join(".conductor/settings.toml"),
            r#"
unknown_field = true
copy_files = [".env"]
symlink_dirs = ["vendor"]

[scripts]
setup = "echo setup"
archive = "echo archive"
run = "npm run dev"
"#,
        )
        .unwrap();
        let r1 = load_recipe(&repo_toml);
        assert_eq!(r1.source.as_deref(), Some(".conductor/settings.toml"));
        assert_eq!(r1.copy_files, vec![".env"]);
        assert_eq!(r1.symlink_dirs, vec!["vendor"]);
        assert_eq!(r1.scripts.setup.as_deref(), Some("echo setup"));
        assert_eq!(r1.scripts.archive.as_deref(), Some("echo archive"));
        assert_eq!(
            r1.scripts.run.get("default").map(String::as_str),
            Some("npm run dev")
        );

        let repo_json = dir.path().join("repo_json");
        std::fs::create_dir_all(&repo_json).unwrap();
        std::fs::write(
            repo_json.join("conductor.json"),
            r#"{
  "extra": 123,
  "copy_files": [".env"],
  "symlink_dirs": ["node_modules"],
  "ports": 3,
  "scripts": {
    "setup": "pnpm i",
    "run": { "web": "pnpm dev", "api": "cargo run" }
  }
}"#,
        )
        .unwrap();
        let r2 = load_recipe(&repo_json);
        assert_eq!(r2.source.as_deref(), Some("conductor.json"));
        assert_eq!(r2.ports, 3);
        assert_eq!(r2.scripts.setup.as_deref(), Some("pnpm i"));
        assert_eq!(
            r2.scripts.run.get("web").map(String::as_str),
            Some("pnpm dev")
        );
        assert_eq!(
            r2.scripts.run.get("api").map(String::as_str),
            Some("cargo run")
        );
    }

    #[test]
    fn bootstrap_worktree_copies_symlinks_and_rejects_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let wt = dir.path().join("wt");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(repo.join("shared_deps")).unwrap();
        std::fs::create_dir_all(repo.join(".GIT")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        std::fs::write(dir.path().join("escape.txt"), "nope").unwrap();
        std::fs::write(
            repo.join(".env"),
            "KEY=1
",
        )
        .unwrap();
        std::fs::write(repo.join("shared_deps/pkg.txt"), "ok").unwrap();
        std::fs::write(repo.join(".GIT/config"), "evil").unwrap();

        let recipe = WorktreeRecipe {
            source: Some(".blirp/worktree.toml".into()),
            copy_files: vec![
                ".env".into(),
                "../escape.txt".into(),
                ".GIT/config".into(),
                "/etc/passwd".into(),
            ],
            symlink_dirs: vec![
                "shared_deps".into(),
                "../outside".into(),
                ".GIT".into(),
                "/tmp".into(),
            ],
            ports: 1,
            scripts: WorktreeScripts::default(),
        };

        bootstrap_worktree(&repo, &wt, &recipe);

        assert_eq!(
            std::fs::read_to_string(wt.join(".env")).unwrap(),
            "KEY=1
"
        );
        assert!(!wt.join("escape.txt").exists());
        assert!(!wt.join(".GIT").exists());
        assert!(!wt.join("outside").exists());
        // On Windows without Developer Mode / symlink privilege, symlink_dir logs warn and skips.
        if wt.join("shared_deps").symlink_metadata().is_ok() {
            assert_eq!(
                std::fs::read_to_string(wt.join("shared_deps/pkg.txt")).unwrap(),
                "ok"
            );
        }
    }

    #[test]
    fn allocate_ports_returns_distinct_nonzero_ports() {
        let ports = allocate_ports(4);
        assert_eq!(ports.len(), 4);
        let uniq: HashSet<u16> = ports.iter().copied().collect();
        assert_eq!(uniq.len(), 4);
        assert!(ports.iter().all(|&p| p > 0));
    }

    #[test]
    fn is_trusted_worktree_project_matches_canonical_paths() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("my-repo");
        let sub = repo.join("packages/web");
        let other = dir.path().join("my-repo-other");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        // Exact canonical match returns true; subdirectory and sibling return false.
        let trusted = vec![repo.display().to_string()];
        assert!(is_trusted_worktree_project(&repo, &trusted));
        assert!(!is_trusted_worktree_project(&sub, &trusted));
        assert!(!is_trusted_worktree_project(&other, &trusted));
        assert!(!is_trusted_worktree_project(&repo, &[]));

        // Parent directory in trusted list MUST NOT grant trust to child repos.
        let parent_trusted = vec![dir.path().display().to_string()];
        assert!(!is_trusted_worktree_project(&repo, &parent_trusted));

        // Relative paths MUST NEVER be accepted.
        let rel_trusted = vec![
            ".".to_string(),
            "my-repo".to_string(),
            "proj-wt".to_string(),
        ];
        assert!(!is_trusted_worktree_project(&repo, &rel_trusted));
    }

    #[test]
    fn finalize_script_stream_redacts_secret_straddling_32kib_boundary() {
        let secret = "sk-ant-api03-1234567890abcdef1234567890abcdef";
        // Place the secret so it straddles the 32 KiB boundary (starts 10 bytes before 32 KiB).
        let mut raw = vec![b'a'; MAX_SCRIPT_OUTPUT_BYTES - 10];
        raw.extend_from_slice(secret.as_bytes());
        raw.push(b'\n');

        let (out, truncated) = finalize_script_stream(&raw, false, false);
        assert!(truncated);
        assert!(out.len() <= MAX_SCRIPT_OUTPUT_BYTES);
        assert!(
            !out.contains("sk-ant-api03"),
            "secret prefix leaked across 32 KiB boundary"
        );
        assert!(
            !out.contains("1234567890abcdef"),
            "secret body leaked across 32 KiB boundary"
        );

        // When hit_cap is true at 36 KiB, a partial final line containing a bisected secret is dropped.
        let mut capped = vec![b'b'; SCRIPT_READ_CAP_BYTES - 20];
        capped.push(b'\n');
        capped.extend_from_slice(b"sk-ant-api03-partial");
        let (out2, trunc2) = finalize_script_stream(&capped, true, false);
        assert!(trunc2);
        assert!(out2.len() <= MAX_SCRIPT_OUTPUT_BYTES);
        assert!(!out2.contains("sk-ant-api03"));

        // Drain timeout preserves already-captured partial output and sets truncated = true.
        let (out3, trunc3) = finalize_script_stream(b"partial output before hang\n", false, true);
        assert!(trunc3);
        assert_eq!(out3, "partial output before hang\n");
    }

    #[test]
    fn save_and_load_or_allocate_ports_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        save_ports(&paths, "sess-ports-1", &[42001, 42002]);
        let loaded = load_or_allocate_ports(&paths, "sess-ports-1", 2);
        assert_eq!(loaded, vec![42001, 42002]);

        let first = load_or_allocate_ports(&paths, "sess-ports-2", 2);
        assert_eq!(first.len(), 2);
        let second = load_or_allocate_ports(&paths, "sess-ports-2", 2);
        assert_eq!(first, second);
    }

    #[test]
    fn bootstrap_worktree_symlink_dir_stays_clean_and_safe_to_remove() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&repo).unwrap();

        let run_git = |args: &[&str]| {
            let out = blirp_core::process::command("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        run_git(&["add", "README.md"]);
        run_git(&["commit", "-m", "init"]);

        std::fs::create_dir_all(repo.join("shared_deps")).unwrap();
        std::fs::write(repo.join("shared_deps/pkg.txt"), "keep-me").unwrap();

        git::worktree_add_from(&repo, &wt, "blirp/test-symlink-wt", None).unwrap();

        let recipe = WorktreeRecipe {
            source: Some(".blirp/worktree.toml".into()),
            copy_files: Vec::new(),
            symlink_dirs: vec!["shared_deps".into()],
            ports: 1,
            scripts: WorktreeScripts::default(),
        };
        bootstrap_worktree(&repo, &wt, &recipe);

        if wt.join("shared_deps").symlink_metadata().is_err() {
            eprintln!("skipping symlink cleanliness check: symlink_dir not permitted on this host");
            let _ = git::worktree_remove(&repo, &wt, true);
            return;
        }

        let status = git::status(&wt).unwrap();
        assert!(
            status.entries.is_empty(),
            "worktree should stay clean after symlink_dirs bootstrap, got: {:?}",
            status.entries
        );

        git::worktree_remove(&repo, &wt, true).unwrap();
        if wt.exists() {
            std::fs::remove_dir_all(&wt).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(repo.join("shared_deps/pkg.txt")).unwrap(),
            "keep-me"
        );
    }

    #[tokio::test]
    async fn run_script_injects_env_strips_control_redacts_and_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let ports = [41001, 41002];
        let mut env = build_worktree_env(dir.path(), &wt, "sess-123", &ports);
        env.push((
            "BLIRP_MCP_CONTROL".to_string(),
            "should-not-leak".to_string(),
        ));

        #[cfg(windows)]
        let cmd = r#"Write-Output "PORT=$env:BLIRP_PORT PORT1=$env:BLIRP_PORT_1 WS=$env:BLIRP_WORKSPACE_PATH CTRL=$env:BLIRP_MCP_CONTROL SECRET=sk-ant-api03-1234567890abcdef1234567890abcdef""#;
        #[cfg(not(windows))]
        let cmd = r#"echo "PORT=$BLIRP_PORT PORT1=$BLIRP_PORT_1 WS=$BLIRP_WORKSPACE_PATH CTRL=$BLIRP_MCP_CONTROL SECRET=sk-ant-api03-1234567890abcdef1234567890abcdef""#;

        let out = run_script("test", cmd, &wt, &env, Duration::from_secs(15))
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
        assert!(!out.timed_out);
        assert!(out.stdout.contains("PORT=41001"), "stdout: {}", out.stdout);
        assert!(out.stdout.contains("PORT1=41002"), "stdout: {}", out.stdout);
        assert!(
            !out.stdout.contains("should-not-leak"),
            "stdout: {}",
            out.stdout
        );
        assert!(
            !out.stdout
                .contains("sk-ant-api03-1234567890abcdef1234567890abcdef"),
            "secret was not redacted: {}",
            out.stdout
        );

        // Timeout test
        #[cfg(windows)]
        let sleep_cmd = "Start-Sleep -Seconds 10";
        #[cfg(not(windows))]
        let sleep_cmd = "sleep 10";
        let timed = run_script("slow", sleep_cmd, &wt, &[], Duration::from_millis(250))
            .await
            .unwrap();
        assert!(timed.timed_out);
    }
}
