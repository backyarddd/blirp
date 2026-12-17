//! API and storage DTOs. These shapes are the HTTP/WS contract consumed by the
//! web UI; TypeScript mirrors live in `web/src/lib/api/types.gen.ts`
//! (regenerate with `cargo test -p blirp-core export_bindings`).
//!
//! Conventions: ids are UUIDv7 strings, timestamps are unix milliseconds
//! (`number` in TS), enums serialize as lowercase/snake_case strings, optional
//! values are always present as `null`.

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use ts_rs::TS;

use crate::config::{Config, Summarizer};

/// Built-in agent ids (§7). Custom agents are `custom:<name>`.
pub const BUILTIN_AGENTS: &[&str] = &[
    "claude",
    "codex",
    "opencode",
    "pi",
    "gemini",
    "antigravity",
    "cursor",
    "amp",
    "aider",
    "dsh",
    "shell",
];

macro_rules! str_enum {
    ($(#[$m:meta])* $name:ident { $($variant:ident = $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
        pub enum $name {
            $(#[serde(rename = $s)] $variant),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $s),+ }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.pad(self.as_str())
            }
        }

        impl std::str::FromStr for $name {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($s => Ok($name::$variant),)+
                    _ => Err(format!("invalid {} {:?}", stringify!($name), s)),
                }
            }
        }

        impl rusqlite::types::ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                Ok(self.as_str().into())
            }
        }

        impl rusqlite::types::FromSql for $name {
            fn column_result(v: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
                v.as_str()?.parse().map_err(|e: String| rusqlite::types::FromSqlError::Other(e.into()))
            }
        }
    };
}

str_enum!(MachineRole {
    Standalone = "standalone",
    Node = "node",
    Hub = "hub",
});

// `str_enum!` cannot carry `#[default]` on a variant.
#[allow(clippy::derivable_impls)]
impl Default for MachineRole {
    fn default() -> Self {
        Self::Standalone
    }
}

str_enum!(SessionStatus {
    Starting = "starting",
    Working = "working",
    Idle = "idle",
    Waiting = "waiting",
    Completed = "completed",
    Failed = "failed",
    Detached = "detached",
});

impl SessionStatus {
    /// True while a process may still be attached to the session.
    pub fn is_live(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Working | Self::Idle | Self::Waiting
        )
    }
}

str_enum!(SessionOrigin {
    Blirp = "blirp",
    External = "external",
});

str_enum!(EventKind {
    User = "user",
    Assistant = "assistant",
    ToolCall = "tool_call",
    ToolResult = "tool_result",
    System = "system",
    FileEdit = "file_edit",
    Summary = "summary",
});

str_enum!(RecordKind {
    Decision = "decision",
    Plan = "plan",
    Note = "note",
    OpenThread = "open_thread",
    Gotcha = "gotcha",
});

str_enum!(RecordStatus {
    Active = "active",
    Resolved = "resolved",
    Archived = "archived",
});

str_enum!(SuggestionTarget {
    Brief = "brief",
    Record = "record",
    Wiki = "wiki",
});

str_enum!(SuggestionStatus {
    Pending = "pending",
    Accepted = "accepted",
    Rejected = "rejected",
    Dismissed = "dismissed",
});

str_enum!(ResourceKind {
    Link = "link",
    Repo = "repo",
    Pr = "pr",
    Issue = "issue",
    Doc = "doc",
    File = "file",
});

str_enum!(DeviceKind {
    Machine = "machine",
    Browser = "browser",
});

str_enum!(
    /// Which machine to update when the hub and this one run releases that
    /// replicate different fields, so they refuse to sync (§10).
    UpdateNeeded {
        ThisMachine = "this_machine",
        Hub = "hub",
    }
);

str_enum!(FileKind {
    File = "file",
    Dir = "dir",
    Symlink = "symlink",
    Other = "other",
});

str_enum!(SearchHitKind {
    Event = "event",
    Record = "record",
});

str_enum!(IntegrationState {
    Installed = "installed",
    NotInstalled = "not_installed",
    Unsupported = "unsupported",
});

// `hook`: a SessionStart-style hook returns the memory as additional context;
// `instructions`: the memory is added to the agent's instructions via a config
// override; `flag`: a command-line flag passes the memory file (aider `--read`);
// `none`: only the `BLIRP_MEMORY_FILE` env var is set.
str_enum!(InjectMode {
    Hook = "hook",
    Instructions = "instructions",
    Flag = "flag",
    None = "none",
});

str_enum!(
    /// Which execution engine runs a session.
    EngineKind {
        Pty = "pty",
        Native = "native",
        Runtime = "runtime",
    }
);

#[allow(clippy::derivable_impls)]
impl Default for EngineKind {
    fn default() -> Self {
        Self::Pty
    }
}

str_enum!(
    /// Reasoning / thinking effort level for harness turns.
    EffortLevel {
        Low = "low",
        Medium = "medium",
        High = "high",
        Xhigh = "xhigh",
    }
);

#[allow(clippy::derivable_impls)]
impl Default for EffortLevel {
    fn default() -> Self {
        Self::High
    }
}

str_enum!(
    /// Tool approval posture cycled with Shift+Tab in the harness UI.
    PermissionMode {
        Ask = "ask",
        AutoEdit = "auto_edit",
        Plan = "plan",
        Bypass = "bypass",
    }
);

#[allow(clippy::derivable_impls)]
impl Default for PermissionMode {
    fn default() -> Self {
        Self::Ask
    }
}

str_enum!(ProviderKind {
    NativeApi = "native_api",
    RuntimeSubscription = "runtime_subscription",
    AcpRuntime = "acp_runtime",
});

str_enum!(ProviderAuthSource {
    None = "none",
    Secret = "secret",
    Env = "env",
    Oauth = "oauth",
    Cli = "cli",
});

str_enum!(ToolCategory {
    Read = "read",
    Edit = "edit",
    Shell = "shell",
    Search = "search",
    Mcp = "mcp",
    Agent = "agent",
    Plan = "plan",
    Other = "other",
});

str_enum!(OutputStream {
    Stdout = "stdout",
    Stderr = "stderr",
});

str_enum!(RiskLevel {
    Low = "low",
    Medium = "medium",
    High = "high",
});

str_enum!(ApprovalDecision {
    AllowOnce = "allow_once",
    AllowSession = "allow_session",
    AllowProject = "allow_project",
    Deny = "deny",
});

str_enum!(SwitchMode {
    Initial = "initial",
    NativeIr = "native_ir",
    SameRuntime = "same_runtime",
    HandoffBridge = "handoff_bridge",
});

str_enum!(SteerCapability {
    Inject = "inject",
    Interrupt = "interrupt",
    None = "none",
});

str_enum!(BackgroundShellStatus {
    Running = "running",
    Completed = "completed",
    Failed = "failed",
    Killed = "killed",
});

str_enum!(BackgroundShellOrigin {
    Native = "native",
    Claude = "claude",
    Acp = "acp",
    Codex = "codex",
    Terminal = "terminal",
});

str_enum!(StopReason {
    EndTurn = "end_turn",
    MaxTokens = "max_tokens",
    Cancelled = "cancelled",
    Error = "error",
});

str_enum!(DiffLineKind {
    Context = "context",
    Added = "added",
    Removed = "removed",
});

str_enum!(BoardStatus {
    Pending = "pending",
    InProgress = "in_progress",
    Done = "done",
    Blocked = "blocked",
});

str_enum!(PromptQueueMode {
    Queue = "queue",
    Steer = "steer",
});

#[allow(clippy::derivable_impls)]
impl Default for PromptQueueMode {
    fn default() -> Self {
        Self::Queue
    }
}

str_enum!(PromptSource {
    User = "user",
    Subagent = "subagent",
    Loop = "loop",
});

#[allow(clippy::derivable_impls)]
impl Default for PromptSource {
    fn default() -> Self {
        Self::User
    }
}

// ---------------------------------------------------------------- rows

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct Machine {
    pub id: String,
    pub name: String,
    pub os: String,
    pub role: MachineRole,
    pub last_seen: i64,
    pub revoked: bool,
}

/// `GET /api/machines`: the replicated row plus runtime presence. `online`:
/// the machine has a live sync connection to the hub (as the hub reports
/// it), always true for this machine, null when unknown (standalone, not
/// connected to the hub, or a hub that does not report presence). With
/// presence known, `last_seen` is its connect, disconnect or latest minute
/// online (never replicated).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct MachineInfo {
    #[serde(flatten)]
    pub machine: Machine,
    pub online: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub deleted: bool,
    /// A machine's Chats bucket (§5, id `chats-<machine id>`): sessions that
    /// belong to no project. Not listed among projects; its memory is never
    /// injected. Absent in rows from blirp 0.1.0.
    #[serde(default)]
    pub chats: bool,
    /// Set on a deleted project that was merged into another one.
    #[serde(default)]
    pub merged_into: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProjectPath {
    pub project_id: String,
    pub machine_id: String,
    pub path: String,
    /// Normalized `host/owner/repo`, null when the folder is not a git repo or has no remote.
    pub git_remote: Option<String>,
}

/// `Session::distilled_through_seq` of a session nothing of which was
/// distilled yet: event seqs start at 0, so 0 means "through seq 0".
pub const NOT_DISTILLED: i64 = -1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct Session {
    pub id: String,
    pub project_id: String,
    pub machine_id: String,
    /// `claude|codex|opencode|pi|gemini|cursor|amp|aider|dsh|shell|custom:<name>`
    pub agent: String,
    /// The agent's own session id (claude uuid, codex rollout uuid, ...).
    pub agent_session_id: Option<String>,
    pub origin: SessionOrigin,
    pub cwd: String,
    pub title: Option<String>,
    pub status: SessionStatus,
    pub branch: Option<String>,
    pub worktree: Option<String>,
    pub transcript_path: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub last_activity_at: i64,
    pub exit_code: Option<i32>,
    /// Distill output (§9), null until the session is distilled.
    pub summary: Option<JsonValue>,
    /// Highest event seq the summary covers; [`NOT_DISTILLED`] before the
    /// first distill (seqs start at 0).
    pub distilled_through_seq: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_usd: f64,
    pub parent_session_id: Option<String>,
    /// Ended by a user Stop: `status` is `completed` and `exit_code` null.
    // Default: rows replicated from older versions do not carry it.
    #[serde(default)]
    pub stopped_by_user: bool,
    /// When `title` was last set, and `project_id` below. Other machines
    /// may retitle or move a session, so each converges on its newest edit
    /// by this time, independent of the rest of the row (§10). 0: never;
    /// -1: an edit made here that the hub did not log (the owner's next row
    /// wins).
    // Default: changes queued before these existed do not carry them.
    #[serde(default)]
    pub title_updated_at: i64,
    #[serde(default)]
    pub project_updated_at: i64,
    /// When the agent last compacted its context: the time of the newest
    /// compaction summary in its transcript (§8); null when it never did.
    /// Written by the owner's ingest, like tokens.
    #[serde(default)]
    pub compacted_at: Option<i64>,
    /// When the agent's context last became nearly full: its latest model
    /// call used at least 90% of the context window the agent reports
    /// (codex `token_count`); set when usage crosses that line, not again
    /// until it drops below. Written by the owner's ingest, like tokens.
    #[serde(default)]
    pub context_near_full_at: Option<i64>,
    /// Execution engine (`pty` legacy CLI/shell, `native` HTTP/SSE harness, or
    /// `runtime` headless subscription adapter such as Codex/Claude/ACP).
    #[serde(default)]
    pub engine_kind: EngineKind,
    /// Active provider id for native/runtime sessions (e.g. `anthropic`,
    /// `deepseek`, `openrouter`, `codex`, `claude_code`, `opencode`).
    #[serde(default)]
    pub provider_id: Option<String>,
    /// Active model id for native/runtime sessions.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Active reasoning effort level for native/runtime sessions.
    #[serde(default)]
    pub effort: Option<EffortLevel>,
    /// Active permission mode for native/runtime sessions.
    #[serde(default)]
    pub permission_mode: Option<PermissionMode>,
    /// Latest reported context tokens currently occupying the model window.
    #[serde(default)]
    pub context_used: i64,
    /// Context window capacity of the active model (0 when unknown).
    #[serde(default)]
    pub context_limit: i64,
    /// Cumulative prompt-cache read tokens across this session.
    #[serde(default)]
    pub cache_read_tokens: i64,
    /// Cumulative prompt-cache creation/write tokens across this session.
    #[serde(default)]
    pub cache_write_tokens: i64,
    /// Parent tool call ID that spawned this child subagent session, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub spawned_by_tool_call_id: Option<String>,
    /// Subagent type for child sessions (e.g. `research`, `coder`, `reviewer`, `general`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub agent_type: Option<String>,
    /// Whether Code Mode (JS REPL tool batching) is enabled for this session.
    #[serde(default)]
    pub code_mode: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct Event {
    pub session_id: String,
    pub seq: i64,
    pub ts: i64,
    pub kind: EventKind,
    /// Redacted, human-readable text.
    pub text: String,
    pub meta: Option<JsonValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct Record {
    pub id: String,
    pub project_id: String,
    pub kind: RecordKind,
    pub title: String,
    pub body: String,
    pub status: RecordStatus,
    pub pinned: bool,
    pub source_session_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// `user`, `distiller` or a machine id.
    pub updated_by: String,
}

/// A project brief; also used for entries of the brief history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct Brief {
    /// Id of this version's `brief_history` row: a UUIDv7, unique across
    /// machines, so versions written concurrently on two machines never
    /// overwrite each other. Empty in changes from older blirp versions.
    #[serde(default)]
    pub id: String,
    pub project_id: String,
    pub body_md: String,
    /// Position in the project's history (1 = oldest, by time), derived
    /// when read; for display and revert only.
    pub version: i64,
    pub updated_at: i64,
    pub updated_by: String,
    /// Machine that wrote this version (empty when unknown).
    #[serde(default)]
    pub machine_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct WikiPage {
    pub id: String,
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub body_md: String,
    pub updated_at: i64,
    pub updated_by: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct Suggestion {
    pub id: String,
    pub project_id: String,
    pub target: SuggestionTarget,
    /// Record id or wiki slug being changed; null for the brief or for new items.
    pub target_id: Option<String>,
    /// `BriefProposal`, `RecordProposal` or `WikiProposal` depending on `target`.
    pub proposal: JsonValue,
    pub rationale: String,
    pub source_session_id: Option<String>,
    pub status: SuggestionStatus,
    pub created_at: i64,
    pub decided_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct BriefProposal {
    pub body_md: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct RecordProposal {
    pub kind: RecordKind,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub status: Option<RecordStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct WikiProposal {
    pub slug: String,
    pub title: String,
    pub body_md: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct Resource {
    pub id: String,
    pub project_id: String,
    pub kind: ResourceKind,
    pub url: String,
    pub title: String,
    pub meta: Option<JsonValue>,
    pub created_at: i64,
    /// Last change; replicated copies converge on the newest (§10). Changes
    /// queued by versions without it (before migration 8) read as 0.
    #[serde(default)]
    pub updated_at: i64,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    /// SHA-256 of the device cookie token; never serialized.
    #[serde(skip)]
    #[ts(skip)]
    pub token_hash: Option<String>,
    pub node_id: Option<String>,
    pub created_at: i64,
    pub last_seen: i64,
    pub revoked: bool,
    pub can_control_terminals: bool,
    /// Portal browser device: may read project files (file browser, diffs,
    /// project file sync). Off by default.
    pub can_access_files: bool,
}

// ---------------------------------------------------------------- API

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ErrorDetail {
    /// Stable machine-readable code, e.g. `not_found`, `invalid_request`, `not_git`.
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct Health {
    pub version: String,
    pub machine: Machine,
    pub role: MachineRole,
    /// What the calling client may do here.
    // Default: older daemons do not send it.
    #[serde(default)]
    pub capabilities: Capabilities,
    /// This machine is holding a sleep-prevention assertion because sessions
    /// are live (`sessions.keep_awake`).
    #[serde(default)]
    pub keep_awake: bool,
}

/// `GET /api/update`: whether a newer release than the daemon exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct UpdateStatus {
    /// This daemon's version.
    pub current: String,
    /// Newest published release; null when checks are off or failed.
    pub latest: Option<String>,
    pub available: bool,
    /// Release notes of `latest`.
    pub notes_url: Option<String>,
    /// `[update] check` in config.toml.
    pub enabled: bool,
    /// `blirp update` can replace this daemon's binary: the install script
    /// installed it (its receipt matches), or it is the sidecar of the
    /// desktop app the script installed. False for installers, package
    /// managers and source builds, which update the way they were installed.
    pub self_update: bool,
    /// When GitHub was last asked (unix ms); null before the first check.
    pub checked_at: Option<i64>,
    /// Why that check failed (offline, rate limited, ...); null when it worked.
    pub error: Option<String>,
    /// The last `blirp update` that tried to install a release on this
    /// machine (from the Update now button or a terminal).
    pub last_update: Option<UpdateOutcome>,
    /// Optional local dev build status when `[update] local_path` is set or a
    /// local rollback backup exists (loopback-only).
    #[serde(default)]
    pub local_build: Option<LocalBuildStatus>,
}

/// Status of a local build configured for safe pre-release testing and rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct LocalBuildStatus {
    /// Configured path in `[update] local_path`, if any.
    pub configured_path: Option<String>,
    /// Resolved candidate binary path (`target/release/blirp[.exe]` or file path).
    pub binary_path: Option<String>,
    /// Whether the resolved candidate binary exists on disk.
    pub exists: bool,
    /// Version reported by the candidate binary (`--version`), if readable.
    pub version: Option<String>,
    /// File modified timestamp of the candidate binary (unix ms).
    pub modified_at: Option<i64>,
    /// SHA-256 hex digest of the candidate binary.
    pub sha256: Option<String>,
    /// SHA-256 hex digest of the currently installed/running binary.
    pub running_sha256: Option<String>,
    /// True when the candidate exists and its SHA-256 differs from the running binary.
    pub ready: bool,
    /// Whether a verified backup exists to roll back to.
    pub can_rollback: bool,
    /// Version recorded in the rollback backup, if any.
    pub rollback_version: Option<String>,
    /// Timestamp when the rollback backup was captured (unix ms).
    pub rollback_at: Option<i64>,
}

/// `POST /api/update/local-path`: configure or clear `[update] local_path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct SetLocalBuildPathRequest {
    pub path: Option<String>,
}

/// One run of `blirp update` (not `--check`), a line of `logs/update.log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct UpdateOutcome {
    /// The version that ran the update.
    pub from: String,
    /// The release it aimed for; null when it failed before finding one.
    pub to: Option<String>,
    /// The files were replaced: `to` is installed now.
    pub installed: bool,
    /// Everything worked, including "nothing to install".
    pub ok: bool,
    /// Why it failed: before `installed`, `from` is still installed;
    /// after it, the daemon did not start again.
    pub error: Option<String>,
    /// Unix ms.
    pub finished_at: i64,
}

/// Rights of the calling client (§11), so a UI can hide what the daemon
/// would refuse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct Capabilities {
    /// Configuration, sync, devices, agent integration, invites, open,
    /// shutdown: local clients (runtime token) only.
    pub admin: bool,
    /// Launch/resume/stop sessions, type into terminals, change memory:
    /// local clients, browser devices allowed to control terminals, and
    /// requests relayed from a machine allowed to.
    pub control_terminals: bool,
    /// The client authenticated with this machine's runtime token.
    pub local: bool,
    /// Read project files and use project file sync: every client but
    /// portal devices without the Files permission.
    pub files: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ProjectPathInfo {
    pub machine_id: String,
    pub path: String,
    pub git_remote: Option<String>,
    /// Folder is inside a git work tree (only known for this machine's paths).
    pub is_git: bool,
    /// Path belongs to the machine serving this response.
    pub local: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ProjectSummary {
    #[serde(flatten)]
    #[ts(flatten)]
    pub project: Project,
    pub paths: Vec<ProjectPathInfo>,
    pub is_git: bool,
    /// This machine's Chats bucket (sessions that belong to no project).
    pub is_home: bool,
    /// Project without folders: this machine's blirp workspace
    /// (`BLIRP_HOME/workspaces/<id>`), where its sessions start. Set when the
    /// project has no folder on any machine; the folder may not exist yet.
    pub workspace: Option<String>,
    pub session_count: i64,
    pub live_session_count: i64,
    pub last_activity_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct CreateProject {
    /// Folder to register (absolute, on this machine). Without it the
    /// project has no folder and `name` is required.
    #[serde(default)]
    #[ts(optional)]
    pub path: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub name: Option<String>,
    /// Initial project brief (markdown).
    #[serde(default)]
    #[ts(optional)]
    pub brief: Option<String>,
}

/// `POST /api/projects/:id/folders`: register an existing folder on this
/// machine (its git top level inside a repository) with the project.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct AddProjectFolder {
    /// Absolute path on this machine.
    pub path: String,
}

/// `POST /api/projects/:id/folders/remove`: unregister one of this
/// machine's folders. The project stays, also without any folder.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct RemoveProjectFolder {
    pub path: String,
}

str_enum!(
    /// A session worktree on disk: `clean`, `changed` (uncommitted changes,
    /// untracked files included), `missing` (the folder is gone) or
    /// `unknown` (git status failed).
    WorktreeState {
        Clean = "clean",
        Changed = "changed",
        Missing = "missing",
        Unknown = "unknown",
    }
);

/// `GET /api/worktrees`: a git worktree blirp made for a session on this
/// machine, or a folder under `BLIRP_HOME/worktrees` no session refers to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct WorktreeInfo {
    pub path: String,
    /// The session it was made for; null for a folder without one.
    pub session: Option<Session>,
    pub state: WorktreeState,
    /// Uncommitted changes (`changed`).
    pub changes: i64,
    /// Why the state is `unknown`.
    pub error: Option<String>,
    /// Named `[scripts.run]` scripts defined in this worktree's repository recipe.
    #[serde(default)]
    pub run_scripts: Vec<String>,
    /// Whether this worktree's repository is trusted to execute lifecycle/run scripts.
    #[serde(default)]
    pub recipe_trusted: bool,
}

/// One worktree of `POST /api/worktrees/prune`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct PrunedWorktree {
    pub path: String,
    pub session_id: String,
    pub removed: bool,
    /// Why it was kept.
    pub reason: Option<String>,
}

/// Summary of a project's worktree lifecycle recipe (`GET /api/projects/:id/worktree-recipe`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeRecipeSummary {
    pub source: Option<String>,
    pub repo_root: Option<String>,
    pub trusted: bool,
    pub copy_files: Vec<String>,
    pub symlink_dirs: Vec<String>,
    pub ports: u8,
    pub has_setup: bool,
    pub has_archive: bool,
    pub run_scripts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub setup_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub archive_command: Option<String>,
    #[serde(default)]
    pub run_commands: std::collections::BTreeMap<String, String>,
}

/// Output of a bounded worktree lifecycle or run script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WorktreeScriptOutput {
    pub script: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
}

/// Request body for `POST /api/sessions/:id/worktree/archive`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct ArchiveWorktreeRequest {
    #[serde(default)]
    pub force: bool,
}

/// Response body for `POST /api/sessions/:id/worktree/archive`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ArchiveWorktreeResponse {
    pub session: Session,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub script_output: Option<WorktreeScriptOutput>,
    #[serde(default)]
    pub script_skipped_untrusted: bool,
}

/// `POST /api/sessions/:id/move`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct MoveSession {
    /// Target project; null moves the session to Chats.
    pub project_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct PatchProject {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct MergeProject {
    /// Project that receives this project's paths, sessions and memory.
    pub into: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ProjectMemory {
    pub brief: Option<Brief>,
    /// Active records, pinned first then most recently updated.
    pub records: Vec<Record>,
    pub recent_sessions: Vec<Session>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct PutBrief {
    pub body_md: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct RevertBrief {
    /// History entry to restore, by its `version` number...
    #[ts(optional)]
    pub version: Option<i64>,
    /// ...or by its id (preferred: numbers can shift when versions written
    /// earlier on another machine arrive).
    #[ts(optional)]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct CreateRecord {
    pub kind: RecordKind,
    pub title: String,
    pub body: String,
    #[serde(default)]
    #[ts(optional)]
    pub status: Option<RecordStatus>,
    #[serde(default)]
    #[ts(optional)]
    pub pinned: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct PatchRecord {
    #[serde(default)]
    #[ts(optional)]
    pub kind: Option<RecordKind>,
    #[serde(default)]
    #[ts(optional)]
    pub title: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub body: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub status: Option<RecordStatus>,
    #[serde(default)]
    #[ts(optional)]
    pub pinned: Option<bool>,
    /// Move the record to another live project (not Chats).
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct CreateWikiPage {
    /// `[a-z0-9-]`, 1-100 chars, unique per project.
    pub slug: String,
    pub title: String,
    pub body_md: String,
}

/// `POST /api/projects/:id/wiki/:slug/rename`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct RenameWikiPage {
    /// The new slug: `[a-z0-9-]`, 1-100 chars, unused in the project.
    pub slug: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct PutWikiPage {
    pub title: String,
    pub body_md: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct CreateResource {
    pub kind: ResourceKind,
    pub url: String,
    pub title: String,
    #[serde(default)]
    #[ts(optional)]
    pub meta: Option<JsonValue>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct PatchResource {
    #[serde(default)]
    #[ts(optional)]
    pub kind: Option<ResourceKind>,
    #[serde(default)]
    #[ts(optional)]
    pub url: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub title: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub meta: Option<JsonValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct GitStatusEntry {
    /// Path relative to the repo root, `/`-separated.
    pub path: String,
    /// Source path of a rename or copy.
    pub orig_path: Option<String>,
    /// Porcelain v2 index (staged) status letter, `.` when unchanged, `?` untracked.
    pub index: String,
    /// Porcelain v2 work tree status letter, `.` when unchanged, `?` untracked.
    pub worktree: String,
    pub conflicted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct GitStatus {
    pub is_git: bool,
    pub root: String,
    /// Branch name, null when HEAD is detached.
    pub branch: Option<String>,
    /// HEAD commit id, null before the first commit.
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: i64,
    pub behind: i64,
    pub entries: Vec<GitStatusEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct GitDiff {
    pub path: Option<String>,
    /// Unified diff against HEAD (staged + unstaged).
    pub diff: String,
    /// Diff exceeded 1 MiB and was cut.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct FileEntry {
    pub name: String,
    /// Path relative to the listing root, `/`-separated.
    pub path: String,
    pub kind: FileKind,
    pub size: i64,
    pub modified_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct DirListing {
    /// Absolute project root the listing is relative to.
    pub root: String,
    pub path: String,
    /// Directories first, then files, each sorted by name.
    pub entries: Vec<FileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct FileContent {
    pub root: String,
    pub path: String,
    pub size: i64,
    /// UTF-8 text; binary files and files over 1 MiB are rejected.
    pub content: String,
}

/// `GET /api/sessions/:id/file` and `PUT /api/sessions/:id/file` response.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct SessionFileResponse {
    pub kind: FileKind,
    /// Canonical absolute path on the session's machine.
    pub path: String,
    /// Path relative to `session.cwd` (`/`-separated), null when outside `session.cwd`.
    pub rel_path: Option<String>,
    pub size: i64,
    /// UTF-8 file text on `GET` for a regular file; null for directories and `PUT` responses.
    pub content: Option<String>,
    /// Sorted directory entries (directories first) when `kind == dir`.
    pub entries: Vec<FileEntry>,
}

/// `PUT /api/sessions/:id/file`: overwrite an existing UTF-8 text file in session scope.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct SaveSessionFileRequest {
    pub path: String,
    pub content: String,
}

/// `GET /api/machines/:id/dirs`: folders on a machine, for picking where a
/// session runs. Only directories are listed, never file names or contents,
/// and only inside that machine's user home.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct MachineDirs {
    pub machine_id: String,
    /// Absolute home folder the listing is confined to.
    pub home: String,
    /// Absolute path of the listed folder.
    pub path: String,
    /// Absolute parent folder, null at the home folder.
    pub parent: Option<String>,
    pub entries: Vec<MachineDir>,
    /// More folders exist than were returned.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct MachineDir {
    pub name: String,
    /// Absolute path on that machine.
    pub path: String,
    /// Contains a `.git` entry.
    pub is_git: bool,
}

/// `POST /api/machines/:id/clone`: clone a git repository on a machine.
/// Give `url`, or `project_id` to use the remote of that project's git folder
/// on the machine receiving the request (credentials in it are removed).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct CloneRepo {
    #[serde(default)]
    #[ts(optional)]
    pub url: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<String>,
    /// Absolute folder inside the target's home to clone into; default `~/blirp`.
    #[serde(default)]
    #[ts(optional)]
    pub parent: Option<String>,
    /// Folder name; default the repository name.
    #[serde(default)]
    #[ts(optional)]
    pub name: Option<String>,
}

str_enum!(CloneState {
    Running = "running",
    Done = "done",
    Failed = "failed",
});

/// A clone started by `POST /api/machines/:id/clone`; poll
/// `GET /api/machines/:id/clone/:job` until it is no longer `running`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct CloneJob {
    pub id: String,
    pub machine_id: String,
    /// The URL cloned, without credentials.
    pub url: String,
    /// Absolute destination folder on that machine.
    pub dest: String,
    pub state: CloneState,
    /// Last progress line from git.
    pub progress: Option<String>,
    /// git's error output when it failed.
    pub error: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

/// `GET /api/sessions/:id`: the session plus how many subagent sessions
/// ingest recorded under it (origin `external` with `parent_session_id`
/// set to it, §8); list them with `GET /api/sessions?parent=<id>`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct SessionDetail {
    #[serde(flatten)]
    pub session: Session,
    pub children_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct SessionsPage {
    pub items: Vec<Session>,
    /// Pass as `cursor` to fetch the next page; null on the last page.
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct LaunchSession {
    /// Launch in this project's folder on this machine (a project without
    /// folders: its blirp workspace). One of `project_id`/`cwd` is required.
    #[serde(default)]
    #[ts(optional)]
    pub project_id: Option<String>,
    /// Launch in this folder; the project is resolved (and created) from it.
    /// With `project_id` it must be inside one of the project's folders here,
    /// or `add_folder` is set.
    #[serde(default)]
    #[ts(optional)]
    pub cwd: Option<String>,
    /// With `project_id` and a `cwd` outside its folders: register `cwd` (its
    /// git top level inside a repository) as a folder of the project first.
    #[serde(default)]
    #[ts(optional)]
    pub add_folder: Option<bool>,
    /// Agent id, e.g. `claude` or `custom:<name>`. Optional when
    /// `engine_kind` is `native` or `runtime`.
    #[serde(default)]
    pub agent: String,
    /// Execution engine: defaults to `pty` when `agent` is supplied without
    /// `provider_id`, else `native` or `runtime`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub engine_kind: Option<EngineKind>,
    /// Provider id for native/runtime sessions (`anthropic`, `openai`,
    /// `deepseek`, `openrouter`, `gemini`, `ollama`, `codex`, `claude_code`,
    /// `opencode`, `copilot`, `gemini_cli`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub provider_id: Option<String>,
    /// Model id within `provider_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model_id: Option<String>,
    /// Reasoning effort level for native/runtime sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub effort: Option<EffortLevel>,
    /// Initial permission mode for native/runtime sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub permission_mode: Option<PermissionMode>,
    /// Typed into the agent once its output settles, followed by Enter.
    #[serde(default)]
    #[ts(optional)]
    pub prompt: Option<String>,
    /// Create a git worktree for the session (git projects only).
    #[serde(default)]
    #[ts(optional)]
    pub worktree: Option<bool>,
    /// Optional base branch/ref to branch the new worktree from (defaults to HEAD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub base_branch: Option<String>,
    /// Start with a handoff pack of this session (continue in / fork, §9).
    /// Defaults the folder to the source session's folder.
    #[serde(default)]
    #[ts(optional)]
    pub continue_from: Option<String>,
    /// Target machine id; defaults to this machine.
    #[serde(default)]
    #[ts(optional)]
    pub machine: Option<String>,
    /// Claude Code only: start with `--dangerously-skip-permissions` (every
    /// tool runs without asking). Kept for resumes of the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub bypass_permissions: Option<bool>,
    /// Inject project memory at start: false starts without it (a handoff
    /// pack is still passed), true even where config turns it off; omitted,
    /// config `memory.inject` decides. Kept for resumes of the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub inject_memory: Option<bool>,
    #[serde(default)]
    #[ts(optional)]
    pub cols: Option<u16>,
    #[serde(default)]
    #[ts(optional)]
    pub rows: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct PatchSession {
    /// New title; null clears it.
    pub title: Option<String>,
}

/// `POST /api/sessions/:id/worktree/remove`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct RemoveWorktree {
    /// Also discard uncommitted changes and untracked files.
    #[serde(default)]
    #[ts(optional)]
    pub force: Option<bool>,
}

/// Where `POST /api/sessions/:id/open` shows the session folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum OpenTarget {
    /// The OS file manager.
    Folder,
    /// `$VISUAL`, `$EDITOR` or `code` when on PATH, else the OS default handler.
    Editor,
    /// The OS default application for the file (Photos, a PDF viewer, ...);
    /// a folder opens in the file manager. Executables and scripts are refused.
    System,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct OpenSession {
    pub target: OpenTarget,
    #[serde(default)]
    #[ts(optional)]
    pub path: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub line: Option<u32>,
}

/// `POST /api/projects/:id/open`: show one of the project's folders on this
/// machine.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct OpenProject {
    pub target: OpenTarget,
    /// One of the project's folders on this machine, or its blirp workspace.
    pub path: String,
}

/// `POST /api/sessions/:id/uploads`: a file pasted or dropped into the
/// session's terminal, saved on the machine that runs the session.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct UploadedFile {
    /// Absolute path on that machine.
    pub path: String,
    /// `path` as a terminal drop would type it on that machine: in double
    /// quotes on Windows, with backslash escapes elsewhere, unchanged when
    /// it needs neither.
    pub quoted: String,
    /// Bytes stored.
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct EventsPage {
    pub items: Vec<Event>,
    /// Pass as `after` to fetch the next page; null on the last page.
    pub next_after: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct SearchHit {
    pub kind: SearchHitKind,
    pub project_id: String,
    pub session_id: Option<String>,
    pub seq: Option<i64>,
    pub record_id: Option<String>,
    /// Record title or session title.
    pub title: Option<String>,
    pub agent: Option<String>,
    /// Plain text excerpt. Matched terms are wrapped in U+0002 (start) and
    /// U+0003 (end); render them as highlights and escape everything else.
    pub snippet: String,
    pub ts: i64,
    /// bm25 rank; lower is better.
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct SearchResults {
    pub hits: Vec<SearchHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct AgentInfo {
    /// Launch id: built-in id or `custom:<name>`.
    pub id: String,
    pub display_name: String,
    pub builtin: bool,
    pub installed: bool,
    /// Resolved executable.
    pub path: Option<String>,
    /// First line of `--version` output.
    pub version: Option<String>,
    /// Resume by the agent's own session id is supported.
    pub can_resume: bool,
    /// What a user types to resume one of its sessions, followed by the
    /// agent's session id (`["claude", "--resume"]`); null without id-based
    /// resume.
    // Default: older daemons do not send it.
    #[serde(default)]
    pub resume_command: Option<Vec<String>>,
    pub integration: AgentIntegration,
    /// Whether the agent is logged in for this machine's daemon, where that
    /// can be checked without a model call (claude: `claude auth status`);
    /// null when unknown.
    // Default: older daemons do not send it.
    #[serde(default)]
    pub auth: Option<AgentAuth>,
    /// Headless login token (claude only, §7); null for other agents. The
    /// token itself is never sent.
    // Default: older daemons do not send it.
    #[serde(default)]
    pub token: Option<AgentToken>,
}

/// Whether claude sessions and the summarizer on this machine log in with a
/// long-lived OAuth token (`claude setup-token`) instead of the keychain or
/// `~/.claude/.credentials.json`, which a daemon started by launchd on a
/// locked Mac or over SSH cannot use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AgentToken {
    /// A token is stored in `BLIRP_HOME/secrets/claude_oauth_token`
    /// (`blirp agents set-token claude`).
    pub stored: bool,
    /// The daemon's own environment already sets `CLAUDE_CODE_OAUTH_TOKEN`;
    /// sessions inherit it and a stored token is not used.
    pub env: bool,
}

/// `PUT /api/agents/claude/token` (admin).
#[derive(Clone, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct SetAgentToken {
    pub token: String,
}

impl std::fmt::Debug for SetAgentToken {
    // The token must never reach a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetAgentToken")
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Login state of an agent CLI as seen by the daemon's own process (on
/// macOS a daemon started over SSH cannot read the login keychain, so it
/// may differ from a terminal on the same machine).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct AgentAuth {
    pub logged_in: bool,
    /// How it is logged in, as the agent reports it (e.g. `claude.ai`, `api_key`).
    pub method: Option<String>,
}

/// How blirp memory reaches an agent (§9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct AgentIntegration {
    /// Opt-in global hooks in the agent's user config (sessions started outside blirp).
    pub global_hooks: IntegrationState,
    /// blirp MCP server registered in the agent's user config.
    pub mcp: IntegrationState,
    /// Session-start injection used when the session is launched from blirp.
    pub inject: InjectMode,
    /// Extra information, e.g. a manual step the agent requires.
    pub detail: Option<String>,
}

/// `GET /api/inject`: the rendered memory injection.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct Injection {
    pub markdown: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SummaryItem {
    pub title: String,
    pub body: String,
}

/// Last failed distill attempt of a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct DistillFailure {
    pub message: String,
    pub at: i64,
    /// Highest event seq the failed attempt covered; retried only after newer events.
    pub through_seq: i64,
}

/// Shape of `Session.summary` (the `summary_json` column, §9 distill output).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
#[serde(default)]
pub struct SessionSummary {
    pub title: Option<String>,
    /// 3-6 sentences; null until a distill succeeded.
    pub summary: Option<String>,
    pub decisions: Vec<SummaryItem>,
    pub open_threads: Vec<SummaryItem>,
    pub gotchas: Vec<SummaryItem>,
    pub resolved_record_ids: Vec<String>,
    /// Files touched, relative to the session folder.
    pub files: Vec<String>,
    /// Summarizer backend that produced it (`claude`, `codex`, `ollama`).
    pub backend: Option<String>,
    pub distilled_at: Option<i64>,
    pub through_seq: i64,
    /// Set when the last distill attempt failed.
    pub error: Option<DistillFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct SettingsView {
    pub config: Config,
    /// UI preferences and other free-form values stored in the database.
    pub values: BTreeMap<String, JsonValue>,
    /// Automatic distilling (§9): paused summarizer, today's budget.
    pub distill: DistillStatus,
}

/// Why automatic distilling is paused: the summarizer itself fails, not a
/// session (§9). Retried with exponential backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum DistillPause {
    /// Not logged in, invalid or missing credentials.
    Auth,
    /// No summarizer installed or reachable.
    Unavailable,
    /// Rate or usage limit reached.
    RateLimited,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DistillStatus {
    /// Set while automatic distilling is paused.
    pub paused: Option<DistillPause>,
    /// The summarizer's last error while paused.
    pub reason: Option<String>,
    /// When the summarizer is tried again (unix ms).
    pub retry_at: Option<i64>,
    /// Distill jobs run today (UTC) and the daily limit.
    pub budget_used: u32,
    pub budget_limit: u32,
}

/// What `memory.summarizer = "auto"` resolves to on this machine right now
/// (`GET /api/settings/summarizer`, §9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SummarizerPick {
    /// `claude`, `codex` or `ollama`; null when none is available.
    pub backend: Option<Summarizer>,
    /// Model it runs (`sonnet`, the Ollama model); null for codex, which
    /// uses its built-in default.
    pub model: Option<String>,
    /// `agents.default`, the agent preselected for new sessions.
    pub default_agent: String,
    /// Why the default agent's own summarizer is not used; null when it is.
    pub fallback: Option<SummarizerFallback>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum SummarizerFallback {
    /// The default agent has no summarizer backend (only claude and codex do).
    NoBackend,
    /// Its CLI is not on PATH.
    NotInstalled,
    /// Its CLI reports it is not logged in.
    NotLoggedIn,
    /// Its CLI is older than the summarizer supports (codex before 0.153),
    /// or its version is unknown.
    Outdated,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    /// The edited config, validated and written to `config.toml`.
    /// `daemon.port` takes effect after a daemon restart. `sync.role` and
    /// `sync.hub` are never taken from it: hub enable/disable, join and
    /// leave own them.
    #[serde(default)]
    #[ts(optional)]
    pub config: Option<Config>,
    /// The config `config` was edited from (as read from `GET /api/settings`).
    /// With it only the values the client changed are applied, so a stale
    /// copy never reverts what changed since; without it `config` replaces
    /// every other value.
    #[serde(default)]
    #[ts(optional)]
    pub base: Option<Config>,
    /// Keys to set; a null value deletes the key.
    #[serde(default)]
    #[ts(optional)]
    pub values: Option<BTreeMap<String, Option<JsonValue>>>,
}

/// `GET /api/sync/status` (§10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SyncStatus {
    pub role: MachineRole,
    /// This machine's id (its iroh endpoint id).
    pub machine_id: String,
    /// Hub endpoint id: the paired hub on a node, this machine on a hub,
    /// null when standalone.
    pub hub: Option<String>,
    /// Node: the sync session with the hub is up. Hub: the endpoint is running.
    pub connected: bool,
    /// Last completed exchange with the hub (node) or with any node (hub).
    pub last_sync_at: Option<i64>,
    /// Local writes not yet acknowledged by the hub (0 on a hub or standalone).
    pub pending_outbox: i64,
    /// HTTPS LAN portal (hub with `portal.lan`), null when not serving.
    pub portal_url: Option<String>,
    /// SHA-256 of the portal's self-signed certificate, `AA:BB:...`.
    pub portal_cert_fingerprint: Option<String>,
    /// Relay server the sync endpoint is connected to (its home relay), so
    /// machines behind other networks can reach it. Null when relays are
    /// off, no endpoint runs, or no relay has answered yet.
    pub relay_url: Option<String>,
    /// Sync is refused because the hub and this machine run releases that
    /// replicate different fields (§10): the one to update. On a hub only
    /// `this_machine` (a paired machine runs a newer release).
    pub update_needed: Option<UpdateNeeded>,
    /// Hub: ids of paired machines refused for running an older release.
    pub outdated_machines: Vec<String>,
}

/// `POST /api/sync/invite`: show `code` and `invite` (or a QR of `uri`) to
/// the machine that joins.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct SyncInvite {
    /// `blirp1-<base32 ticket>`
    pub invite: String,
    /// `XXXX-XXXX`, single use, 5 attempts.
    pub code: String,
    /// `blirp://join/<invite>#<code>`
    pub uri: String,
    pub expires_at: i64,
}

/// `POST /api/sync/join`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct JoinHub {
    /// Invite from the hub; an empty string finds the hub on the local network.
    pub invite: String,
    pub code: String,
    /// Sets `sync.allow_hub_control` together with the pairing; left out,
    /// the configured value stays (off by default).
    #[serde(default)]
    #[ts(optional)]
    pub allow_hub_control: Option<bool>,
}

/// `POST /api/sync/leave`: this machine is standalone again.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct LeftHub {
    pub status: SyncStatus,
    /// Set when the hub could not be told (it still lists this machine as
    /// paired) or changes made here had not reached it.
    pub warning: Option<String>,
}

/// `POST /api/sync/join/preview`: what an invite says about its hub,
/// without contacting it.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct JoinPreviewRequest {
    /// Invite or `blirp://join/...` link; empty for a LAN join by code.
    pub invite: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct JoinPreview {
    /// The hub's machine id (its endpoint id, verified by the connection
    /// when pairing); null when the hub is found on the LAN by code alone.
    pub hub_id: Option<String>,
}

/// `POST /api/ws-ticket` (loopback listener): browsers cannot send
/// `Authorization` on a WebSocket, so they trade the bearer token for a
/// single-use ticket bound to one path and pass it as `?ticket=`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct WsTicketRequest {
    /// WebSocket path, e.g. `/api/events/ws`.
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct WsTicket {
    /// Valid for 30 s, once, for the requested path only.
    pub ticket: String,
}

/// `POST /api/devices/browser-invite`: one-time login link for a browser (5 min).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct BrowserInvite {
    pub url: String,
    pub expires_at: i64,
}

// ---------------------------------------------------------------- project files

str_enum!(
    /// State of the last scan of a folder: `busy` while a git operation
    /// holds the index, `too_large` over the caps (paused until a
    /// `.blirpignore` shrinks it).
    FilesScanState {
        Ok = "ok",
        Busy = "busy",
        TooLarge = "too_large",
    }
);

/// Excluded paths of one reason: how many, and the first 50 (folders end
/// with `/`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ExcludedGroup {
    pub reason: crate::files::rules::Reason,
    pub count: i64,
    pub paths: Vec<String>,
}

/// `GET /api/projects/:id/files-sync/preview?root=`: what uploading this
/// folder would send, computed locally (a dry run: nothing leaves the
/// machine).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct FilesPreview {
    pub root: String,
    pub state: FilesScanState,
    /// Why this folder is never synced (Home, scratch, removable drive...),
    /// null when it can be.
    pub never_synced: Option<String>,
    pub files: i64,
    pub bytes: i64,
    pub excluded: Vec<ExcludedGroup>,
    /// Secrets that `.blirpignore` re-includes: they are uploaded.
    pub reincluded_secrets: Vec<String>,
}

str_enum!(
    /// What the file engine is doing with one folder here: `waiting` for
    /// the first-run grace period or the hub, `off` when the project's file
    /// sync is off, `paused` by "Pause file sync", `never_synced` for
    /// folders that never sync (see the message), `held_deletes` when many
    /// files disappeared at once (nothing uploads until the user confirms
    /// the delete or restores them), `missing` while the folder is not on
    /// disk (skipped until it is back).
    CopyState {
        Waiting = "waiting",
        Scanning = "scanning",
        Idle = "idle",
        Uploading = "uploading",
        Paused = "paused",
        Off = "off",
        TooLarge = "too_large",
        Busy = "busy",
        Error = "error",
        NeverSynced = "never_synced",
        HeldDeletes = "held_deletes",
        Missing = "missing",
    }
);

/// This machine's working copy of a root: its own folder (the origin,
/// upload-only in v1) or a copy downloaded from the hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct LocalFiles {
    pub path: String,
    pub origin: bool,
    pub state: CopyState,
    /// Why it is in that state (error, never-synced reason).
    pub message: Option<String>,
    pub last_upload_at: Option<i64>,
    pub files: i64,
    pub bytes: i64,
    /// Changes not on the hub yet.
    pub pending: i64,
    pub excluded: Vec<ExcludedGroup>,
    pub reincluded_secrets: Vec<String>,
    /// Files that disappeared at once (state `held_deletes`).
    pub held_deletes: i64,
}

/// One folder of a project that syncs (or could sync) through the hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct FilesRoot {
    pub root_id: String,
    /// Origin machine and folder.
    pub machine_id: String,
    pub machine_name: String,
    pub path: String,
    pub origin_revoked: bool,
    /// The hub's copy; null until the first upload.
    pub hub: Option<crate::files::RootInfo>,
    /// This machine's copy; null when it has none.
    pub local: Option<LocalFiles>,
}

/// `GET /api/projects/:id/files-sync`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProjectFiles {
    /// File sync can run here (hub or node role; the hub speaks it).
    pub available: bool,
    pub mode: crate::files::FilesMode,
    /// This machine's `[sync] project_files`.
    pub global: bool,
    /// Uploads run for this project's folders here.
    pub effective: bool,
    /// "Pause file sync" is on here.
    pub paused: bool,
    pub hub_error: Option<String>,
    pub roots: Vec<FilesRoot>,
}

/// `PUT /api/projects/:id/files-sync`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct SetFilesMode {
    pub mode: crate::files::FilesMode,
}

/// `GET /api/files/status`: the first-run banner and the pause switch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct FilesOverview {
    pub available: bool,
    pub enabled: bool,
    pub paused: bool,
    /// Uploads start then (first run after upgrade or pairing); null when
    /// they already run.
    pub grace_until: Option<i64>,
    pub hub_name: Option<String>,
    /// Folders that will upload, and their size (known once scanned).
    pub folders: i64,
    pub bytes: i64,
    pub hub_error: Option<String>,
}

/// `POST /api/files/pause`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct PauseFiles {
    pub paused: bool,
}

str_enum!(IncomingAction {
    Update = "update",
    New = "new",
    Delete = "delete",
    Conflict = "conflict",
    Skip = "skip",
});

/// A hub version this machine's copy has not taken.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct IncomingFile {
    pub path: String,
    pub action: IncomingAction,
    pub by_machine_name: String,
    pub at: i64,
}

/// `GET /api/projects/:id/files-sync/incoming?root=`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct FilesIncoming {
    pub root: String,
    pub files: Vec<IncomingFile>,
}

str_enum!(
    /// What to do with files held by the mass-delete guard.
    HeldAction {
        Delete = "delete",
        Restore = "restore",
    }
);

str_enum!(
    /// How this machine's downloaded copy syncs: `syncing` (uploads its
    /// edits, takes the hub's on demand), `pending` (the download has not
    /// finished), `detached` (no longer syncs; its files stay).
    LocalCopyMode {
        Syncing = "syncing",
        Pending = "pending",
        Detached = "detached",
    }
);

/// `GET /api/projects/:id/files-sync/copies`: a copy of another machine's
/// folder downloaded to this machine from the hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct LocalCopy {
    pub path: String,
    pub root_id: String,
    pub mode: LocalCopyMode,
    /// The folder is one of the project's folders here (its workspace
    /// counts); false once it was removed from the project.
    pub registered: bool,
    /// The project's blirp workspace on this machine (a folderless project).
    pub workspace: bool,
    pub created_at: i64,
    /// The folder it copies, when the hub still lists it.
    pub origin_machine: Option<String>,
    pub origin_path: Option<String>,
}

/// `POST /api/projects/:id/files-sync/copies/{detach,forget}`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct LocalCopyAction {
    /// The copy's folder, as listed.
    pub path: String,
}

/// `POST /api/projects/:id/files-sync/held`: "Delete on hub too" or
/// "Restore from hub" after many files disappeared from a folder.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct ResolveHeld {
    pub root: String,
    pub action: HeldAction,
}

/// `POST /api/projects/:id/files-sync/apply` ("Update from hub" on a copy,
/// "Bring changes here" on the origin folder).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct ApplyFiles {
    pub root: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct AppliedFiles {
    pub written: i64,
    pub deleted: i64,
    /// Local conflict copies made next to local changes.
    pub conflicts: Vec<String>,
    /// Paths not held here, with why.
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
}

/// `POST /api/machines/:id/files/download`: a copy of a root on that
/// machine (clone + overlay for git roots, plain files otherwise).
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct DownloadFiles {
    pub root_id: String,
    /// Folder to create it in (inside home); default `~/blirp`.
    #[serde(default)]
    #[ts(optional)]
    pub parent: Option<String>,
    /// Folder name; default the origin folder's name.
    #[serde(default)]
    #[ts(optional)]
    pub name: Option<String>,
}

/// A download started with `POST /api/machines/:id/files/download`; poll
/// `GET /api/machines/:id/files/download/:job` until it is not `running`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct DownloadJob {
    pub id: String,
    pub machine_id: String,
    pub root_id: String,
    pub dest: String,
    pub state: CloneState,
    pub progress: Option<String>,
    pub error: Option<String>,
    /// E.g. that unpushed commits appear as local changes.
    pub note: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

/// `PATCH /api/devices/:id`: the fields given change.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct PatchDevice {
    #[serde(default)]
    #[ts(optional)]
    pub can_control_terminals: Option<bool>,
    /// Portal browser devices: the Files permission.
    #[serde(default)]
    #[ts(optional)]
    pub can_access_files: Option<bool>,
}

str_enum!(MemoryPart {
    Brief = "brief",
    Records = "records",
    Wiki = "wiki",
    Resources = "resources",
    Suggestions = "suggestions",
});

/// Frames pushed on `/api/events/ws`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    SessionCreated {
        session: Session,
    },
    SessionUpdated {
        session: Session,
    },
    /// The session (and its subagent sessions) was deleted.
    SessionDeleted {
        session_id: String,
    },
    ProjectUpdated {
        project_id: String,
    },
    MemoryUpdated {
        project_id: String,
        part: MemoryPart,
    },
    /// Sync role, connection or portal state changed.
    SyncUpdated {
        status: SyncStatus,
    },
    /// Project file sync state changed (a root on the hub, a folder here).
    FilesUpdated,
    /// Events were dropped because the client fell behind; refetch state.
    Resync,
}

/// The ConPTY a Windows machine runs its terminals in (xterm.js `windowsPty`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WindowsPty {
    /// Windows build number, e.g. 26100.
    pub build_number: u32,
    /// ConPTY is the `conpty.dll` shipped next to `blirp`, not the system's.
    pub bundled_conpty: bool,
}

/// Text frames sent by the server on `/api/terminals/:id/ws` (§6). Raw
/// terminal output is sent as binary frames.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalServerMessage {
    /// Reset the terminal and write `data`; reproduces scrollback, screen,
    /// modes, cursor and title. Sent first, and again after the client lagged.
    Snapshot {
        cols: u16,
        rows: u16,
        data: String,
        /// Set when the terminal runs on Windows: the client's emulator
        /// wraps, reflows and resizes the way ConPTY does.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        windows_pty: Option<WindowsPty>,
    },
    /// Sent right after the first snapshot when this client may not control
    /// the terminal: its input and resize frames are ignored.
    Readonly,
    /// Another client resized the terminal (last resize wins); never sent
    /// to the client that asked for the resize.
    Resize { cols: u16, rows: u16 },
    /// The process exited; the socket closes (code 1000) after this frame.
    Exit {
        status: SessionStatus,
        exit_code: Option<i32>,
    },
}

/// Text frames accepted from clients on `/api/terminals/:id/ws`. Binary frames
/// are written to the terminal as raw input bytes.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TerminalClientMessage {
    Input { data: String },
    Resize { cols: u16, rows: u16 },
}

// ---------------------------------------------------------------- native harness & providers

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, TS)]
pub struct ModelPricing {
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cache_read_per_million: f64,
    pub cache_write_per_million: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ModelSpec {
    pub provider_id: String,
    pub model_id: String,
    pub display_name: String,
    pub engine_kind: EngineKind,
    pub context_limit: i64,
    pub max_output_tokens: i64,
    pub pricing: ModelPricing,
    pub supports_tools: bool,
    pub supports_vision: bool,
    pub supports_cache: bool,
    pub effort_levels: Vec<EffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct EngineCapabilities {
    pub steer_mode: SteerCapability,
    pub supports_effort: bool,
    pub supports_cost_usd: bool,
    pub supports_code_rewind: bool,
    pub supports_ask_user: bool,
    pub supports_background_shells: bool,
    pub supports_subagent_control: bool,
    pub supports_native_compact: bool,
    #[serde(default = "default_true_cap")]
    pub supports_code_mode: bool,
    pub supported_permission_modes: Vec<PermissionMode>,
}

fn default_true_cap() -> bool {
    true
}

impl Default for EngineCapabilities {
    fn default() -> Self {
        Self {
            steer_mode: SteerCapability::Inject,
            supports_effort: true,
            supports_cost_usd: true,
            supports_code_rewind: true,
            supports_ask_user: true,
            supports_background_shells: true,
            supports_subagent_control: true,
            supports_native_compact: true,
            supports_code_mode: true,
            supported_permission_modes: PermissionMode::ALL.to_vec(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct BackgroundShell {
    pub id: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    pub origin: BackgroundShellOrigin,
    pub status: BackgroundShellStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub exit_code: Option<i32>,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub ended_at: Option<i64>,
    #[serde(default)]
    pub output_tail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub call_id: Option<String>,
    #[serde(default)]
    pub can_kill: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProviderInfo {
    pub id: String,
    pub display_name: String,
    pub kind: ProviderKind,
    pub engine_kind: EngineKind,
    pub enabled: bool,
    pub configured: bool,
    pub auth_source: ProviderAuthSource,
    /// Masked secret hint (e.g. `sk-a…4f9a`) or CLI login account note.
    pub auth_hint: Option<String>,
    pub base_url: Option<String>,
    pub supports_oauth: bool,
    pub version: Option<String>,
    pub detail: Option<String>,
    pub models: Vec<ModelSpec>,
    #[serde(default)]
    pub capabilities: EngineCapabilities,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct McpServerStatus {
    pub name: String,
    pub enabled: bool,
    pub transport: crate::config::McpTransport,
    pub connected: bool,
    pub tool_count: u32,
    pub error: Option<String>,
}

/// `GET /api/providers`: configured providers, detected subscription runtimes,
/// unified model catalog, and MCP servers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProvidersOverview {
    pub default_provider: String,
    pub default_model: String,
    pub providers: Vec<ProviderInfo>,
    pub mcp_servers: Vec<McpServerStatus>,
}

/// `PUT /api/providers/:id/secret`: store a local-only API key / base URL.
#[derive(Clone, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct SetProviderSecret {
    #[serde(default)]
    #[ts(optional)]
    pub api_key: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub base_url: Option<String>,
}

impl std::fmt::Debug for SetProviderSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetProviderSecret")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// `POST /api/providers/openrouter/oauth/start`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct OAuthStartResponse {
    pub authorize_url: String,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DiffHunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct BoardItem {
    pub id: String,
    pub title: String,
    pub status: BoardStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct UserQuestionOption {
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct UserQuestion {
    pub question: String,
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub options: Vec<UserQuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct PendingApproval {
    pub request_id: String,
    pub call_id: String,
    pub tool: String,
    pub summary: String,
    pub command_or_path: Option<String>,
    pub risk: RiskLevel,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<UserQuestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HarnessCheckpoint {
    pub id: String,
    pub session_id: String,
    pub turn_seq: i64,
    pub path: String,
    pub created_at: i64,
    pub existed_before: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionDiffFile {
    pub path: String,
    pub checkpoint_id: Option<String>,
    pub lines_added: u32,
    pub lines_removed: u32,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionDiff {
    pub session_id: String,
    pub files: Vec<SessionDiffFile>,
    pub total_added: u32,
    pub total_removed: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct RevertCheckpointRequest {
    pub checkpoint_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct RevertCheckpointResponse {
    pub checkpoint_id: String,
    pub path: String,
    pub restored: bool,
}

/// Structured live event emitted by both `NativeEngine` and `RuntimeEngine`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessEvent {
    UserMessage {
        turn_id: String,
        #[serde(default)]
        turn_seq: Option<i64>,
        text: String,
        attachments: Vec<String>,
        #[serde(default)]
        source: PromptSource,
    },
    TurnStarted {
        turn_id: String,
        provider_id: String,
        model_id: String,
        effort: EffortLevel,
    },
    ThinkingDelta {
        turn_id: String,
        text: String,
    },
    ThinkingDone {
        turn_id: String,
        duration_ms: i64,
    },
    TextDelta {
        turn_id: String,
        text: String,
    },
    ToolCallStarted {
        turn_id: String,
        call_id: String,
        name: String,
        category: ToolCategory,
        input_preview: JsonValue,
    },
    ToolOutputDelta {
        turn_id: String,
        call_id: String,
        stream: OutputStream,
        chunk: String,
    },
    FileDiff {
        turn_id: String,
        call_id: String,
        path: String,
        hunks: Vec<DiffHunk>,
        checkpoint_id: String,
        lines_added: u32,
        lines_removed: u32,
    },
    ToolCallFinished {
        turn_id: String,
        call_id: String,
        ok: bool,
        duration_ms: i64,
        summary: String,
    },
    ApprovalRequested {
        approval: PendingApproval,
    },
    ApprovalResolved {
        request_id: String,
        decision: ApprovalDecision,
    },
    UsageUpdated {
        turn_id: String,
        tokens_in: i64,
        tokens_out: i64,
        cache_read: i64,
        cache_write: i64,
        context_used: i64,
        context_limit: i64,
        cost_usd: f64,
    },
    BoardUpdated {
        items: Vec<BoardItem>,
    },
    QueueUpdated {
        queued_prompts: Vec<String>,
    },
    LoopsUpdated {
        loops: Vec<SessionLoop>,
    },
    BackgroundShellsUpdated {
        shells: Vec<BackgroundShell>,
    },
    HookExecuted {
        event: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        command: String,
        blocked: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        duration_ms: i64,
    },
    SubagentSpawned {
        child_session_id: String,
        role: String,
        status: SessionStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        agent_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        model_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        tokens_used: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        tool_uses: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        started_at: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        ended_at: Option<i64>,
    },
    SubagentEvent {
        call_id: String,
        kind: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ok: Option<bool>,
    },
    QuotaUpdated {
        quota: ProviderQuota,
    },
    ModelSwitched {
        from_provider: String,
        from_model: String,
        to_provider: String,
        to_model: String,
        mode: SwitchMode,
        #[serde(default)]
        to_context_limit: i64,
    },
    PermissionModeChanged {
        mode: PermissionMode,
    },
    EffortChanged {
        effort: EffortLevel,
    },
    CodeModeChanged {
        enabled: bool,
    },
    Compacted {
        before_tokens: i64,
        after_tokens: i64,
        summary_preview: String,
    },
    TurnRewound {
        target_turn_seq: i64,
        restored_files: Vec<String>,
        removed_turns: i64,
    },
    TurnFinished {
        turn_id: String,
        stop_reason: StopReason,
        duration_ms: i64,
    },
    Error {
        code: String,
        message: String,
        retryable: bool,
    },
}

/// Sequenced harness event envelope transmitted on `/api/sessions/:id/ws`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SequencedHarnessEvent {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    pub seq: i64,
    pub ts: i64,
    pub event: HarnessEvent,
}

/// Frames sent by the server on `/api/sessions/:id/ws`.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessServerMessage {
    Snapshot {
        session: Session,
        board: Vec<BoardItem>,
        pending_approvals: Vec<PendingApproval>,
        events: Vec<SequencedHarnessEvent>,
        last_seq: i64,
        queued_prompts: Vec<String>,
        subagent_ids: Vec<String>,
        #[serde(default)]
        loops: Vec<SessionLoop>,
        #[serde(default)]
        background_shells: Vec<BackgroundShell>,
        #[serde(default)]
        capabilities: EngineCapabilities,
    },
    Replay {
        events: Vec<SequencedHarnessEvent>,
        last_seq: i64,
    },
    Event {
        entry: SequencedHarnessEvent,
    },
    Readonly,
    LagReset,
    Exit {
        status: SessionStatus,
    },
}

/// Frames accepted from clients on `/api/sessions/:id/ws`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarnessClientMessage {
    SendPrompt {
        text: String,
        #[serde(default)]
        attachments: Vec<String>,
        #[serde(default)]
        mode: PromptQueueMode,
    },
    CancelTurn,
    Approve {
        request_id: String,
        decision: ApprovalDecision,
        #[serde(default)]
        message: Option<String>,
    },
    SwitchModel {
        provider_id: String,
        model_id: String,
    },
    SetEffort {
        effort: EffortLevel,
    },
    SetPermissionMode {
        mode: PermissionMode,
    },
    SetCodeMode {
        enabled: bool,
    },
    Compact {
        #[serde(default)]
        focus: Option<String>,
    },
    RemoveQueuedPrompt {
        index: usize,
    },
    SteerQueuedPrompt {
        index: usize,
    },
    CancelSubagent {
        subagent_id: String,
    },
    SendSubagentMessage {
        subagent_id: String,
        text: String,
    },
    CreateLoop {
        #[serde(default)]
        interval_secs: Option<u64>,
        prompt: String,
    },
    CancelLoop {
        #[serde(default)]
        loop_id: Option<String>,
    },
    KillBackgroundShell {
        shell_id: String,
    },
    DismissBackgroundShell {
        shell_id: String,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct RewindRequest {
    pub target_turn_seq: i64,
    #[serde(default = "default_true")]
    pub restore_code: bool,
    #[serde(default = "default_true")]
    pub restore_chat: bool,
    #[serde(default)]
    pub fork: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct RewindResponse {
    pub session_id: String,
    pub restored_files: Vec<String>,
    pub removed_turns: i64,
    pub forked_session: Option<Session>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct GitStageRequest {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub unstage: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct GitCommitRequest {
    pub message: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub push: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct GitCommitResponse {
    pub commit_sha: String,
    pub branch: Option<String>,
    pub pushed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitPrCheck {
    pub name: String,
    /// Normalized check state: `"passing" | "failing" | "pending" | "neutral"`.
    pub state: String,
    pub conclusion: Option<String>,
    pub status: Option<String>,
    pub url: Option<String>,
    /// GitHub Actions run ID parsed from `url` when available.
    pub run_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitPrStatus {
    pub installed: bool,
    pub number: Option<u64>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub state: Option<String>,
    pub checks_state: Option<String>,
    pub branch: Option<String>,
    #[serde(default)]
    pub checks: Vec<GitPrCheck>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct GitCreatePrRequest {
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub base: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum GitMergeStrategy {
    Merge,
    Squash,
    Ff,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitMergeRequest {
    pub target: String,
    #[serde(default)]
    pub strategy: Option<GitMergeStrategy>,
    #[serde(default)]
    pub delete_branch: bool,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitMergeResponse {
    pub ok: bool,
    pub commit_sha: Option<String>,
    pub backup_ref: Option<String>,
    pub conflicted_files: Vec<String>,
    pub deleted_branch: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitRebaseRequest {
    pub onto: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitRebaseResponse {
    pub ok: bool,
    pub head_sha: Option<String>,
    pub backup_ref: Option<String>,
    pub conflicted_files: Vec<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitBranchesResponse {
    pub default_branch: Option<String>,
    pub current: Option<String>,
    pub branches: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum GitPrMergeStrategy {
    Merge,
    Squash,
    Rebase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitPrMergeRequest {
    #[serde(default)]
    pub strategy: Option<GitPrMergeStrategy>,
    #[serde(default)]
    pub delete_branch: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitPrMergeResponse {
    pub ok: bool,
    pub pr: GitPrStatus,
    pub deleted_branch: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitPrLogsResponse {
    pub run_id: Option<u64>,
    pub logs: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitPrReviewComment {
    pub id: u64,
    pub author: String,
    pub author_association: String,
    pub is_bot: bool,
    pub trusted: bool,
    pub body: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub url: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitPrCommentsResponse {
    pub pr_number: Option<u64>,
    pub comments: Vec<GitPrReviewComment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitPrWatchRequest {
    pub enabled: bool,
    #[serde(default)]
    pub max_wakes: Option<u32>,
    #[serde(default)]
    pub poll_interval_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitPrWatchStatus {
    pub enabled: bool,
    pub wakes_used: u32,
    pub max_wakes: u32,
    pub poll_interval_secs: u64,
    pub last_checked_at: Option<i64>,
    pub last_event: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitHubIssue {
    pub number: u64,
    pub title: String,
    pub state: String,
    pub url: Option<String>,
    pub author: Option<String>,
    pub labels: Vec<String>,
    pub body: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct GitHubIssuesResponse {
    pub installed: bool,
    pub issues: Vec<GitHubIssue>,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct CrossModelReviewRequest {
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct CrossModelReviewResponse {
    pub child_session_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub summary: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct SuggestPromptRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_seq: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
pub struct SuggestPromptResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub suggestion: Option<String>,
    /// `"llm"`, `"heuristic"`, `"cached"`, or `"disabled"`.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct MentionItem {
    pub kind: String,
    pub label: String,
    pub value: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct CustomCommandItem {
    pub name: String,
    pub description: String,
    pub source: String,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SessionMcpServer {
    pub name: String,
    pub source: String,
    pub transport: crate::config::McpTransport,
    pub target: String,
    pub enabled: bool,
    pub trusted: bool,
    pub connected: bool,
    pub tool_count: u32,
    pub tools: Vec<McpToolInfo>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionLoop {
    pub id: String,
    pub interval_secs: u64,
    pub prompt: String,
    pub created_at: i64,
    pub next_run_at: i64,
    pub expires_at: i64,
    pub run_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct HookOverviewItem {
    pub source: String,
    pub event: crate::config::HookEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub matcher: Option<String>,
    pub command: String,
    pub timeout_secs: u64,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SessionHooksOverview {
    pub project_config_path: String,
    pub global_config_path: String,
    pub hooks: Vec<HookOverviewItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SaveHooksRequest {
    pub scope: String,
    pub hooks: Vec<crate::config::HarnessHookConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct SessionMcpOverview {
    pub project_trusted: bool,
    pub project_config_path: Option<String>,
    pub servers: Vec<SessionMcpServer>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProviderUsageSummary {
    pub provider_id: String,
    pub engine_kind: EngineKind,
    pub today_usd: f64,
    pub week_usd: f64,
    pub total_usd: f64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub sessions_today: i64,
    pub sessions_total: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct QuotaWindow {
    pub label: String,
    pub used_percent: f64,
    pub resets_at: Option<i64>,
    pub window_mins: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct ProviderQuota {
    pub provider_id: String,
    pub display_name: String,
    pub status: String,
    pub plan_type: Option<String>,
    pub windows: Vec<QuotaWindow>,
    pub balance_usd: Option<f64>,
    pub limit_usd: Option<f64>,
    pub usage_daily_usd: Option<f64>,
    pub usage_weekly_usd: Option<f64>,
    pub detail: Option<String>,
    pub observed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct UsageSummary {
    pub today_usd: f64,
    pub week_usd: f64,
    pub total_usd: f64,
    pub sessions_today: i64,
    pub openrouter_remaining_usd: Option<f64>,
    #[serde(default)]
    pub providers: Vec<ProviderUsageSummary>,
    #[serde(default)]
    pub quotas: Vec<ProviderQuota>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct AttentionItem {
    pub session_id: String,
    pub project_id: String,
    pub machine_id: String,
    pub title: String,
    pub status: SessionStatus,
    pub pending_approvals: Vec<PendingApproval>,
    pub updated_at: i64,
}

str_enum!(AutomationRunStatus {
    Running = "running",
    Completed = "completed",
    Failed = "failed",
    SkippedOverlap = "skipped_overlap",
});

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct Automation {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub prompt: String,
    pub schedule: String,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub permission_mode: PermissionMode,
    pub worktree: bool,
    pub enabled: bool,
    pub webhook_enabled: bool,
    pub last_run_at: Option<i64>,
    pub next_run_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct AutomationRun {
    pub id: String,
    pub automation_id: String,
    pub session_id: Option<String>,
    pub trigger: String,
    pub status: AutomationRunStatus,
    pub summary: Option<String>,
    pub error: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct CreateAutomation {
    pub project_id: String,
    pub name: String,
    pub prompt: String,
    pub schedule: String,
    #[serde(default)]
    #[ts(optional)]
    pub provider_id: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub model_id: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub permission_mode: Option<PermissionMode>,
    #[serde(default)]
    #[ts(optional)]
    pub worktree: Option<bool>,
    #[serde(default)]
    #[ts(optional)]
    pub enabled: Option<bool>,
    #[serde(default)]
    #[ts(optional)]
    pub webhook_enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct PatchAutomation {
    #[serde(default)]
    #[ts(optional)]
    pub name: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub prompt: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub schedule: Option<String>,
    #[serde(default)]
    #[ts(optional)]
    pub provider_id: Option<Option<String>>,
    #[serde(default)]
    #[ts(optional)]
    pub model_id: Option<Option<String>>,
    #[serde(default)]
    #[ts(optional)]
    pub permission_mode: Option<PermissionMode>,
    #[serde(default)]
    #[ts(optional)]
    pub worktree: Option<bool>,
    #[serde(default)]
    #[ts(optional)]
    pub enabled: Option<bool>,
    #[serde(default)]
    #[ts(optional)]
    pub webhook_enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct TriggerAutomationResponse {
    pub run: AutomationRun,
    pub session: Option<Session>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct RotateWebhookSecretResponse {
    pub automation_id: String,
    pub secret: String,
    pub webhook_path: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ts_rs::Config as TsConfig;

    macro_rules! decls {
        ($cfg:expr; $($t:ty),+ $(,)?) => {{
            let mut out = Vec::new();
            $(
                let docs = <$t as TS>::docs().map(|d| format!("{}\n", d.trim_end())).unwrap_or_default();
                out.push(format!("{docs}export {}", <$t as TS>::decl($cfg)));
            )+
            out
        }};
    }

    /// Writes `web/src/lib/api/types.gen.ts`. Fails (after rewriting) if the
    /// committed file was stale, so CI catches forgotten regenerations.
    #[test]
    fn export_bindings() {
        use crate::config::*;
        let cfg = TsConfig::new().with_large_int("number");
        let decls = decls!(&cfg;
            JsonValue,
            MachineRole, SessionStatus, SessionOrigin, EventKind, RecordKind, RecordStatus,
            SuggestionTarget, SuggestionStatus, ResourceKind, DeviceKind, UpdateNeeded, FileKind, SearchHitKind,
            MemoryPart, IntegrationState, InjectMode, CloneState,
            Machine, MachineInfo, Project, ProjectPath, Session, Event, Record, Brief, WikiPage, Suggestion,
            BriefProposal, RecordProposal, WikiProposal, Resource, Device,
            ErrorBody, ErrorDetail, Health, UpdateStatus, UpdateOutcome, LocalBuildStatus, SetLocalBuildPathRequest, ProjectPathInfo, ProjectSummary, CreateProject,
            PatchProject, MergeProject, AddProjectFolder, RemoveProjectFolder, MoveSession, ProjectMemory, PutBrief, RevertBrief, CreateRecord,
            PatchRecord, CreateWikiPage, PutWikiPage, RenameWikiPage, CreateResource, PatchResource,
            GitStatusEntry, GitStatus, GitDiff, FileEntry, DirListing, FileContent, SessionFileResponse, SaveSessionFileRequest, SessionsPage, SessionDetail,
            LaunchSession, PatchSession, RemoveWorktree, OpenTarget, OpenSession, OpenProject, UploadedFile, EventsPage, SearchHit, SearchResults, AgentInfo,
            AgentIntegration, AgentAuth, AgentToken, SetAgentToken, MachineDirs, MachineDir, CloneRepo, CloneJob, Injection, SummaryItem, DistillFailure, SessionSummary,
            SettingsView, SettingsPatch, Capabilities, DistillStatus, DistillPause, SummarizerPick, SummarizerFallback, SyncStatus, SyncInvite, JoinHub, JoinPreviewRequest, JoinPreview, LeftHub, WsTicketRequest, WsTicket, BrowserInvite, PatchDevice,
            ServerEvent, WindowsPty, TerminalServerMessage, TerminalClientMessage,
            EngineKind, EffortLevel, PermissionMode, ProviderKind, ProviderAuthSource,
            ToolCategory, OutputStream, RiskLevel, ApprovalDecision, SwitchMode, StopReason,
            SteerCapability, BackgroundShellStatus, BackgroundShellOrigin, EngineCapabilities, BackgroundShell,
            DiffLineKind, BoardStatus, PromptQueueMode, PromptSource, ModelPricing, ModelSpec, ProviderInfo,
            McpServerStatus, McpToolInfo, SessionMcpServer, SessionMcpOverview,
            ProvidersOverview, SetProviderSecret, OAuthStartResponse,
            DiffLine, DiffHunk, BoardItem, UserQuestionOption, UserQuestion, PendingApproval, HarnessCheckpoint,
            SessionDiffFile, SessionDiff, RevertCheckpointRequest, RevertCheckpointResponse,
            HarnessEvent, SequencedHarnessEvent, HarnessServerMessage, HarnessClientMessage,
            SessionLoop, HookOverviewItem, SessionHooksOverview, SaveHooksRequest,
            HookEvent, HarnessHookConfig, SessionPreset, RewindRequest, RewindResponse,
            GitStageRequest, GitCommitRequest, GitCommitResponse, GitPrCheck, GitPrStatus, GitCreatePrRequest,
            GitMergeStrategy, GitMergeRequest, GitMergeResponse, GitRebaseRequest, GitRebaseResponse,
            GitBranchesResponse, GitPrMergeStrategy, GitPrMergeRequest, GitPrMergeResponse,
            GitPrLogsResponse, GitPrReviewComment, GitPrCommentsResponse, GitPrWatchRequest, GitPrWatchStatus,
            GitHubIssue, GitHubIssuesResponse,
            CrossModelReviewRequest, CrossModelReviewResponse, SuggestPromptRequest, SuggestPromptResponse, MentionItem, CustomCommandItem,
            ProviderUsageSummary, QuotaWindow, ProviderQuota, UsageSummary, AttentionItem,
            AutomationRunStatus, Automation, AutomationRun, CreateAutomation, PatchAutomation,
            TriggerAutomationResponse, RotateWebhookSecretResponse,
            Config, DaemonConfig, MachineConfig, AgentsConfig, CustomAgent, SessionsConfig,
            HarnessConfig, ProviderConfig, McpTransport, McpServerConfig, McpConfig,
            FilesScanState, ExcludedGroup, FilesPreview, crate::files::rules::Reason,
            crate::files::FilesMode, crate::files::RootInfo, crate::files::GitManifest, CopyState,
            LocalFiles, FilesRoot, ProjectFiles, SetFilesMode, FilesOverview, PauseFiles, IncomingAction,
            IncomingFile, FilesIncoming, ApplyFiles, AppliedFiles, DownloadFiles, DownloadJob,
            HeldAction, ResolveHeld, LocalCopyMode, LocalCopy, LocalCopyAction, WorktreeState, WorktreeInfo,
            PrunedWorktree, WorktreeRecipeSummary, WorktreeScriptOutput, ArchiveWorktreeRequest, ArchiveWorktreeResponse,
            Summarizer, BriefMode, MemoryConfig, SyncConfig, PortalConfig, UpdateConfig, FilesConfig,
        );
        let body = format!(
            "// Generated by `cargo test -p blirp-core export_bindings` from crates/blirp-core/src/model.rs.\n// Do not edit by hand.\n\n{}\n",
            decls.join("\n\n")
        );
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/src/lib/api/types.gen.ts");
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if current.replace("\r\n", "\n") != body {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &body).unwrap();
            assert!(
                std::env::var_os("CI").is_none(),
                "types.gen.ts was stale and has been regenerated; commit it"
            );
        }
    }

    #[test]
    fn enums_roundtrip_strings() {
        for s in SessionStatus::ALL {
            assert_eq!(s.as_str().parse::<SessionStatus>().unwrap(), *s);
            assert_eq!(
                serde_json::to_value(s).unwrap(),
                JsonValue::String(s.as_str().into())
            );
        }
        assert_eq!(RecordKind::OpenThread.as_str(), "open_thread");
        assert!("bogus".parse::<RecordKind>().is_err());
    }

    #[test]
    fn server_event_is_tagged() {
        let v = serde_json::to_value(ServerEvent::MemoryUpdated {
            project_id: "p".into(),
            part: MemoryPart::Brief,
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({"type":"memory_updated","project_id":"p","part":"brief"})
        );
    }
}
