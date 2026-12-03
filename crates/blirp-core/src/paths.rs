//! `BLIRP_HOME` layout (§3) and `runtime.json`.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const HOME_ENV: &str = "BLIRP_HOME";

#[derive(Debug, thiserror::Error)]
pub enum PathsError {
    #[error("cannot determine the user's home directory; set {HOME_ENV}")]
    NoHome,
    #[error("{action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid session id {0:?}")]
    InvalidId(String),
    #[error("invalid runtime file {path}: {source}")]
    Runtime {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

fn io(action: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> PathsError {
    let path = path.to_path_buf();
    move |source| PathsError::Io {
        action,
        path,
        source,
    }
}

/// An absolute path on a local disk. On Windows a network (UNC) or device
/// path is refused: opening one connects to that server, and Windows sends
/// it the user's NTLM credentials.
pub fn is_local_absolute(p: &Path) -> bool {
    if !p.is_absolute() || p.as_os_str().to_string_lossy().contains('\0') {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        matches!(
            p.components().next(),
            Some(Component::Prefix(x)) if matches!(x.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
    }
    #[cfg(not(windows))]
    true
}

/// The user's home directory (`%USERPROFILE%` on Windows, `$HOME` on unix).
pub fn user_home() -> Option<PathBuf> {
    std::env::home_dir().filter(|p| !p.as_os_str().is_empty())
}

/// The user's Documents folder as the OS reports it, when it can: on
/// Windows the known folder (it may be redirected, e.g. to OneDrive),
/// elsewhere `$XDG_DOCUMENTS_DIR`. `~/Documents` is the fallback callers
/// check as well.
#[cfg(windows)]
pub fn documents_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Documents, SHGetKnownFolderPath};
    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: valid GUID and out pointer; a null token means the current
    // user. On success `raw` is a NUL-terminated wide string we own.
    #[allow(unsafe_code)]
    let hr =
        unsafe { SHGetKnownFolderPath(&FOLDERID_Documents, 0, std::ptr::null_mut(), &mut raw) };
    let path = if hr >= 0 && !raw.is_null() {
        // SAFETY: `raw` is NUL-terminated (checked above that it is set).
        #[allow(unsafe_code)]
        let wide = unsafe {
            let len = (0..).take_while(|&i| *raw.add(i) != 0).count();
            std::slice::from_raw_parts(raw, len)
        };
        Some(PathBuf::from(std::ffi::OsString::from_wide(wide)))
    } else {
        None
    };
    // SAFETY: the API requires freeing the buffer also on failure; null is allowed.
    #[allow(unsafe_code)]
    unsafe {
        CoTaskMemFree(raw as *const std::ffi::c_void)
    };
    path.filter(|p| !p.as_os_str().is_empty())
}

/// See the Windows variant.
#[cfg(not(windows))]
pub fn documents_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DOCUMENTS_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Comparison key for paths. Windows paths are case insensitive and may
/// carry a verbatim `\\?\` prefix or `/` separators (agents and hooks report
/// them as they spelled them); elsewhere paths compare as they are.
pub fn path_key(p: &Path) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(dunce::simplified(p).to_string_lossy().to_lowercase())
    } else {
        p.to_path_buf()
    }
}

#[derive(Debug, Clone)]
pub struct Paths {
    home: PathBuf,
}

impl Paths {
    /// `$BLIRP_HOME` if set and non-empty, else `~/.blirp`.
    pub fn resolve() -> Result<Self, PathsError> {
        match std::env::var_os(HOME_ENV).filter(|v| !v.is_empty()) {
            Some(v) => Ok(Self::at(PathBuf::from(v))),
            None => Ok(Self::at(
                user_home().ok_or(PathsError::NoHome)?.join(".blirp"),
            )),
        }
    }

    pub fn at(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }
    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.toml")
    }
    pub fn db_file(&self) -> PathBuf {
        self.home.join("blirp.db")
    }
    pub fn runtime_file(&self) -> PathBuf {
        self.home.join("runtime.json")
    }
    pub fn identity_key(&self) -> PathBuf {
        self.home.join("identity.key")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.home.join("daemon.lock")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.home.join("logs")
    }
    pub fn worktrees_dir(&self) -> PathBuf {
        self.home.join("worktrees")
    }
    /// Global blirp `SKILL.md` skills (`BLIRP_HOME/skills/<name>/SKILL.md`).
    pub fn skills_dir(&self) -> PathBuf {
        self.home.join("skills")
    }
    /// Global blirp custom slash commands (`BLIRP_HOME/commands/<name>.md`).
    pub fn commands_dir(&self) -> PathBuf {
        self.home.join("commands")
    }
    /// Global blirp agent instructions (`BLIRP_HOME/AGENTS.md`).
    pub fn global_agents_md(&self) -> PathBuf {
        self.home.join("AGENTS.md")
    }
    /// Summarizer scratch dirs (§9). Inside the data dir and outside
    /// `worktrees/`, so ingest skips transcripts recorded there (§8).
    pub fn distill_dir(&self) -> PathBuf {
        self.home.join("distill")
    }
    /// Credentials blirp keeps for agents (§3): owner-only, never in the
    /// database, so never replicated.
    pub fn secrets_dir(&self) -> PathBuf {
        self.home.join("secrets")
    }
    /// Claude Code login token from `claude setup-token` (see `claude_token`).
    pub fn claude_token_file(&self) -> PathBuf {
        self.secrets_dir().join("claude_oauth_token")
    }
    /// Local-only provider API keys and OAuth tokens (`BLIRP_HOME/secrets/providers/`).
    /// Mode 0700/0600 on Unix; never stored in SQLite or replicated.
    pub fn provider_secrets_dir(&self) -> PathBuf {
        self.secrets_dir().join("providers")
    }
    pub fn provider_secret_file(&self, provider_id: &str) -> Result<PathBuf, PathsError> {
        if !crate::is_safe_id(provider_id) {
            return Err(PathsError::InvalidId(provider_id.into()));
        }
        Ok(self
            .provider_secrets_dir()
            .join(format!("{provider_id}.json")))
    }
    /// Local non-replicated caches (e.g. refreshed model catalog).
    pub fn cache_dir(&self) -> PathBuf {
        self.home.join("cache")
    }
    /// `launch/<session_id>/`. Ids that are not a single safe path
    /// component are refused, so no id can reach outside `launch/`.
    pub fn launch_dir(&self, session_id: &str) -> Result<PathBuf, PathsError> {
        if !crate::is_safe_id(session_id) {
            return Err(PathsError::InvalidId(session_id.to_string()));
        }
        Ok(self.home.join("launch").join(session_id))
    }
    /// Per-project working folders of projects without folders (§5), per
    /// machine and never synced. Inside the data dir, but mapped to their
    /// projects and ingested like `worktrees/` (§8).
    pub fn workspaces_dir(&self) -> PathBuf {
        self.home.join("workspaces")
    }
    /// `workspaces/<project_id>/`, with the same id check as `launch_dir`.
    pub fn workspace_dir(&self, project_id: &str) -> Result<PathBuf, PathsError> {
        if !crate::is_safe_id(project_id) {
            return Err(PathsError::InvalidId(project_id.to_string()));
        }
        Ok(self.workspaces_dir().join(project_id))
    }
    /// [`Self::workspace_dir`], created owner-only (0700 on unix) if needed.
    pub fn ensure_workspace(&self, project_id: &str) -> Result<PathBuf, PathsError> {
        let dir = self.workspace_dir(project_id)?;
        create_private_dir(&dir)?;
        Ok(dir)
    }
    /// Files pasted or dropped into terminals (§3). Never in the database,
    /// so never replicated; pruned after a week.
    pub fn uploads_dir(&self) -> PathBuf {
        self.home.join("uploads")
    }
    /// `uploads/<session_id>/`, with the same id check as `launch_dir`.
    pub fn session_uploads_dir(&self, session_id: &str) -> Result<PathBuf, PathsError> {
        if !crate::is_safe_id(session_id) {
            return Err(PathsError::InvalidId(session_id.to_string()));
        }
        Ok(self.uploads_dir().join(session_id))
    }

    /// Create the data dir and its fixed subdirectories. On unix the data dir
    /// (tokens, transcripts, identity key) is owner-only, 0700, tightened if an
    /// existing one is looser; everything inside is shielded by it. On Windows
    /// it inherits the user profile ACL.
    pub fn ensure_dirs(&self) -> Result<(), PathsError> {
        create_private_dir(&self.home)?;
        for dir in [
            self.home.clone(),
            self.logs_dir(),
            self.worktrees_dir(),
            self.workspaces_dir(),
            self.skills_dir(),
            self.commands_dir(),
            self.home.join("launch"),
        ] {
            std::fs::create_dir_all(&dir).map_err(io("create", &dir))?;
        }
        Ok(())
    }
}

/// Contents of `runtime.json`: how local clients find and authenticate to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub version: String,
    pub started_at: i64,
}

impl RuntimeInfo {
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn read(paths: &Paths) -> Result<Option<Self>, PathsError> {
        let path = paths.runtime_file();
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|source| PathsError::Runtime { path, source }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io("read", &path)(e)),
        }
    }

    /// Atomically write `runtime.json` with owner-only permissions. On Windows
    /// the file inherits the ACL of the user profile directory, which already
    /// restricts access to the user.
    pub fn write(&self, paths: &Paths) -> Result<(), PathsError> {
        let path = paths.runtime_file();
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(self).map_err(|source| PathsError::Runtime {
            path: path.clone(),
            source,
        })?;
        write_private(&tmp, &json)?;
        std::fs::rename(&tmp, &path).map_err(io("rename", &path))
    }

    /// Remove `runtime.json` if it still describes this process.
    pub fn remove_if_owned(paths: &Paths, pid: u32) -> Result<(), PathsError> {
        if matches!(Self::read(paths), Ok(Some(info)) if info.pid == pid) {
            let path = paths.runtime_file();
            std::fs::remove_file(&path).map_err(io("remove", &path))?;
        }
        Ok(())
    }
}

/// Create `dir` (and its parents) owner-only: 0700 on unix, tightened if an
/// existing one is looser. On Windows it inherits the user profile ACL.
pub fn create_private_dir(dir: &Path) -> Result<(), PathsError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(io("create", dir))?;
        let mode = std::fs::metadata(dir)
            .map_err(io("stat", dir))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode & 0o700))
                .map_err(io("chmod", dir))?;
        }
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir).map_err(io("create", dir))?;
    Ok(())
}

/// Write a file readable only by the current user (0600 on unix).
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), PathsError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(io("open", path))?;
    f.write_all(bytes).map_err(io("write", path))?;
    f.sync_all().map_err(io("sync", path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_absolute_paths_exclude_network_paths() {
        assert!(!is_local_absolute(Path::new("relative/dir")));
        #[cfg(windows)]
        {
            assert!(is_local_absolute(Path::new(r"C:\Users\me\proj")));
            assert!(is_local_absolute(Path::new(r"\\?\C:\Users\me")));
            for p in [
                r"\\server\share\proj",
                "//server/share/proj",
                r"\\?\UNC\server\share",
                r"\\.\pipe\x",
            ] {
                assert!(!is_local_absolute(Path::new(p)), "{p}");
            }
        }
        #[cfg(not(windows))]
        assert!(is_local_absolute(Path::new("/home/me/proj")));
    }

    #[test]
    fn runtime_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        paths.ensure_dirs().unwrap();
        assert!(paths.skills_dir().is_dir());
        assert!(paths.commands_dir().is_dir());
        assert_eq!(paths.global_agents_md(), dir.path().join("AGENTS.md"));
        assert_eq!(RuntimeInfo::read(&paths).unwrap(), None);
        let info = RuntimeInfo {
            pid: 42,
            port: 47770,
            token: "ab".repeat(32),
            version: "0.1.0".into(),
            started_at: 1,
        };
        info.write(&paths).unwrap();
        assert_eq!(RuntimeInfo::read(&paths).unwrap(), Some(info));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(paths.runtime_file())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        RuntimeInfo::remove_if_owned(&paths, 7).unwrap();
        assert!(paths.runtime_file().exists());
        RuntimeInfo::remove_if_owned(&paths, 42).unwrap();
        assert!(!paths.runtime_file().exists());
    }

    #[test]
    fn launch_dir_refuses_ids_that_escape() {
        let paths = Paths::at("/b");
        let ok = crate::new_id();
        assert_eq!(
            paths.launch_dir(&ok).unwrap(),
            Path::new("/b").join("launch").join(&ok)
        );
        for bad in [
            "",
            "..",
            "../x",
            "a/b",
            r"a\b",
            "/etc",
            r"C:\x",
            "C:x",
            "a.b",
            &"x".repeat(129),
        ] {
            assert!(paths.launch_dir(bad).is_err(), "{bad:?}");
            assert!(paths.workspace_dir(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn workspaces_are_created_on_demand_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        let id = crate::new_id();
        let ws = paths.ensure_workspace(&id).unwrap();
        assert_eq!(ws, paths.workspaces_dir().join(&id));
        assert!(ws.is_dir());
        // Idempotent, and never touches what is inside.
        std::fs::write(ws.join(".mcp.json"), "{}").unwrap();
        assert_eq!(paths.ensure_workspace(&id).unwrap(), ws);
        assert!(ws.join(".mcp.json").exists());
        assert!(paths.ensure_workspace("../x").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&ws).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[cfg(unix)]
    #[test]
    fn home_dir_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();

        let fresh = Paths::at(dir.path().join("fresh"));
        fresh.ensure_dirs().unwrap();
        assert_eq!(mode(fresh.home()), 0o700);

        let loose = dir.path().join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        Paths::at(&loose).ensure_dirs().unwrap();
        assert_eq!(mode(&loose), 0o700);
    }
}
