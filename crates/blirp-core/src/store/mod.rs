//! SQLite store (§5). One writer connection behind a mutex, a small pool of
//! read-only connections for readers (WAL lets them run concurrently).
//!
//! Every write to a replicated table goes through [`Store::apply`] /
//! [`Store::apply_all`], which write the row and append to `outbox` in the
//! same transaction. Typed helpers for non-replicated tables write directly.

mod automations;
mod engine;
mod file_hub;
mod files;
mod harness;
mod ingest;
mod memory;
mod migrations;
mod misc;
mod projects;
mod sessions;
mod sync;

pub use engine::{
    BY_DISTILLER, BriefApply, DistillEvents, DistillOutcome, DistillPlan, MACHINE_ID_KEY,
    norm_title,
};
pub use file_hub::{CommitInput, CommitOutcome, CommitRefused, IndexSlice, MAX_CONFLICT_COPIES};
pub use files::{Base, CopyMode, FileCopy, REJECTED_DELETE};
pub use harness::{StoredCheckpoint, StoredTurn};
pub use ingest::{HeadlessCleanup, IngestTx};
pub use memory::RecordFilter;
pub use migrations::MigrationError;
pub use projects::{NonProjectDirs, ResolvedProject};
pub use sessions::SessionFilter;
pub use sync::{Compacted, HubPage, IngestOutcome, PulledEntry, SyncCursors, WireEntry};

use crate::model::{
    Brief, Event, Machine, Project, ProjectPath, Record, Resource, Session, WikiPage,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Migration(#[from] MigrationError),
    #[error("invalid JSON in database: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Invalid(String),
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// A replicated write. Serialized form is the `outbox` payload.
// Values are built and consumed immediately, never stored in bulk, so boxing
// the large `Session` variant would only add noise.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "entity", content = "row", rename_all = "snake_case")]
pub enum Change {
    Machine(Machine),
    /// Drops a machine row; only emitted when a pre-identity machine id is
    /// replaced by the iroh endpoint id (see [`Store::rebind_machine`]).
    DeleteMachine {
        id: String,
    },
    Project(Project),
    ProjectPath(ProjectPath),
    DeleteProjectPath {
        machine_id: String,
        path: String,
    },
    Session(Session),
    /// Deletes a session with its events (and their full-text rows) and its
    /// ingested subagent sessions; records and suggestions it produced stay
    /// with `source_session_id` cleared, and continue/fork sessions lose
    /// their parent link.
    DeleteSession {
        id: String,
    },
    /// Append-only; a duplicate `(session_id, seq)` is ignored, and so is
    /// an event below its session's [`Change::TruncateEvents`] floor.
    Event(Event),
    /// Drops a session's events below `below_seq` everywhere and keeps them
    /// out for good (a floor that only rises; events arriving later below
    /// it are ignored). Written by the session's machine only, e.g. to drop
    /// the parent's history a codex fork copied (§8).
    TruncateEvents {
        session_id: String,
        below_seq: i64,
    },
    Record(Record),
    DeleteRecord {
        id: String,
    },
    /// Writes the current brief and appends its `brief_history` row (history
    /// rows are insert-only, keyed by `Brief::id`).
    Brief(Brief),
    WikiPage(WikiPage),
    Resource(Resource),
}

impl Change {
    /// (table, op, primary key)
    pub fn describe(&self) -> (&'static str, &'static str, String) {
        match self {
            Change::Machine(m) => ("machines", "upsert", m.id.clone()),
            Change::DeleteMachine { id } => ("machines", "delete", id.clone()),
            Change::Project(p) => ("projects", "upsert", p.id.clone()),
            Change::ProjectPath(p) => (
                "project_paths",
                "upsert",
                format!("{}\n{}", p.machine_id, p.path),
            ),
            Change::DeleteProjectPath { machine_id, path } => {
                ("project_paths", "delete", format!("{machine_id}\n{path}"))
            }
            Change::Session(s) => ("sessions", "upsert", s.id.clone()),
            Change::DeleteSession { id } => ("sessions", "delete", id.clone()),
            Change::Event(e) => ("events", "insert", format!("{}\n{}", e.session_id, e.seq)),
            Change::TruncateEvents { session_id, .. } => {
                ("event_floors", "upsert", session_id.clone())
            }
            Change::Record(r) => ("records", "upsert", r.id.clone()),
            Change::DeleteRecord { id } => ("records", "delete", id.clone()),
            Change::Brief(b) => ("briefs", "upsert", b.project_id.clone()),
            Change::WikiPage(w) => ("wiki_pages", "upsert", w.id.clone()),
            Change::Resource(r) => ("resources", "upsert", r.id.clone()),
        }
    }
}

/// One row of `outbox`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub origin_seq: i64,
    pub entity: String,
    pub op: String,
    pub key: String,
    pub payload: JsonValue,
    pub ts: i64,
}

const READER_POOL: usize = 4;

pub struct Store {
    path: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
    /// A node pull reached the hub's head since this store was opened.
    pulled_to_head: std::sync::atomic::AtomicBool,
    /// Told which projects a replicated change touched (their row or a
    /// folder), after it is committed.
    remote_projects: std::sync::RwLock<Option<ProjectsHook>>,
    /// Told which sessions a replicated change wrote or deleted, after it
    /// is committed.
    remote_sessions: std::sync::RwLock<Option<ProjectsHook>>,
}

/// See [`Store::on_remote_projects`].
pub type ProjectsHook = std::sync::Arc<dyn Fn(&[String]) + Send + Sync>;

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").field("path", &self.path).finish()
    }
}

/// A poisoned lock only means another thread panicked mid-call; SQLite rolls
/// back its open transaction when the `Transaction` is dropped, so the
/// connection is still consistent and safe to reuse.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Store {
    /// Open (creating if needed) the database and run migrations.
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            tracing::warn!(%mode, "SQLite did not enable WAL mode");
        }
        conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")?;
        migrations::migrate(&mut conn)?;
        Ok(Self {
            path: path.to_path_buf(),
            writer: Mutex::new(conn),
            readers: Mutex::new(Vec::new()),
            pulled_to_head: std::sync::atomic::AtomicBool::new(false),
            remote_projects: std::sync::RwLock::default(),
            remote_sessions: std::sync::RwLock::default(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn schema_version(&self) -> Result<i64> {
        self.read(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
    }

    /// `PRAGMA quick_check`: "ok" when the database is healthy.
    pub fn quick_check(&self) -> Result<String> {
        self.read(|c| Ok(c.query_row("PRAGMA quick_check", [], |r| r.get(0))?))
    }

    /// Write a consistent, compacted copy of the database to `dest` with
    /// `VACUUM INTO`, which reads one snapshot and does not block the
    /// daemon's writers (WAL). `dest` must not exist or be an empty file;
    /// the caller creates it empty to choose its permissions.
    pub fn backup_to(&self, dest: &Path) -> Result<()> {
        let dest = dest.to_str().ok_or_else(|| {
            StoreError::Invalid(format!("backup path is not UTF-8: {}", dest.display()))
        })?;
        self.read(|c| {
            c.execute("VACUUM INTO ?1", [dest])?;
            Ok(())
        })
    }

    /// Run `f` on a pooled read-only connection.
    pub(crate) fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let pooled = lock(&self.readers).pop();
        let conn = match pooled {
            Some(c) => c,
            None => {
                let c = Connection::open_with_flags(
                    &self.path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                c.busy_timeout(Duration::from_secs(5))?;
                c
            }
        };
        let out = f(&conn);
        let mut pool = lock(&self.readers);
        if pool.len() < READER_POOL {
            pool.push(conn);
        }
        out
    }

    /// Run `f` in an immediate transaction on the writer connection.
    pub(crate) fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = lock(&self.writer);
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Call `hook` with the ids of the projects each committed batch of
    /// replicated changes from other machines touched (a project row, or
    /// one of its folders added or removed), so the daemon can react as it
    /// does to local changes.
    pub fn on_remote_projects(&self, hook: ProjectsHook) {
        *self
            .remote_projects
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(hook);
    }

    fn remote_projects_changed(&self, mut ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        ids.sort();
        ids.dedup();
        let hook = self
            .remote_projects
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(h) = hook {
            h(&ids);
        }
    }

    /// Call `hook` with the ids of the sessions each committed batch of
    /// replicated changes from other machines wrote or deleted, so the
    /// daemon can tell its clients (their status changes on the owning
    /// machine).
    pub fn on_remote_sessions(&self, hook: ProjectsHook) {
        *self
            .remote_sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(hook);
    }

    fn remote_sessions_changed(&self, mut ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        ids.sort();
        ids.dedup();
        let hook = self
            .remote_sessions
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(h) = hook {
            h(&ids);
        }
    }

    /// Apply one replicated change (row + outbox) atomically. Returns false
    /// when the change was a no-op (duplicate event).
    pub fn apply(&self, change: Change) -> Result<bool> {
        self.write(|tx| apply_in(tx, &change))
    }

    /// Apply several replicated changes in one transaction.
    pub fn apply_all(&self, changes: &[Change]) -> Result<()> {
        self.write(|tx| {
            for c in changes {
                apply_in(tx, c)?;
            }
            Ok(())
        })
    }

    /// Outbox entries after `after_seq`, oldest first.
    pub fn outbox_after(&self, after_seq: i64, limit: i64) -> Result<Vec<OutboxEntry>> {
        self.read(|c| {
            let mut st = c.prepare(
                "SELECT origin_seq, entity, op, key, payload_json, ts FROM outbox
                 WHERE origin_seq > ?1 ORDER BY origin_seq LIMIT ?2",
            )?;
            let rows = st.query_map(params![after_seq, limit], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, String>(4)?,
                    r.get(5)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (origin_seq, entity, op, key, payload, ts) = row?;
                out.push(OutboxEntry {
                    origin_seq,
                    entity,
                    op,
                    key,
                    payload: serde_json::from_str(&payload)?,
                    ts,
                });
            }
            Ok(out)
        })
    }
}

fn json_text(v: &Option<JsonValue>) -> Option<String> {
    v.as_ref().map(JsonValue::to_string)
}

/// Parse an optional JSON column inside a row mapper.
fn json_col(row: &rusqlite::Row<'_>, col: &str) -> rusqlite::Result<Option<JsonValue>> {
    let raw: Option<String> = row.get(col)?;
    raw.map(|s| {
        serde_json::from_str(&s).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
    })
    .transpose()
}

/// Memory written on this machine (records, briefs, wiki pages, resources
/// from users, MCP clients or the distiller) is redacted before it is stored
/// and replicated (§9). `None` when nothing needed redacting.
fn redact_memory(change: &Change) -> Option<Change> {
    use crate::redact::{redact, redact_json};
    use std::borrow::Cow;
    let red = |s: &str| match redact(s) {
        Cow::Borrowed(_) => None,
        Cow::Owned(o) => Some(o),
    };
    let mut c = change.clone();
    let mut changed = false;
    let mut fix = |field: &mut String| {
        if let Some(r) = red(field) {
            *field = r;
            changed = true;
        }
    };
    match &mut c {
        Change::Record(r) => {
            fix(&mut r.title);
            fix(&mut r.body);
        }
        Change::Brief(b) => fix(&mut b.body_md),
        Change::WikiPage(w) => {
            fix(&mut w.title);
            fix(&mut w.body_md);
        }
        Change::Resource(r) => {
            fix(&mut r.title);
            fix(&mut r.url);
            if let Some(m) = &mut r.meta {
                let before = m.clone();
                redact_json(m);
                changed |= *m != before;
            }
        }
        _ => return None,
    }
    changed.then_some(c)
}

/// This machine's id as the daemon recorded it ("" before the first start).
pub(crate) fn local_machine_in(c: &Connection) -> Result<String> {
    let v: Option<String> = one(
        c,
        "SELECT value_json FROM settings WHERE key = ?1",
        params![MACHINE_ID_KEY],
        |r| r.get(0),
    )?;
    Ok(v.and_then(|s| serde_json::from_str::<String>(&s).ok())
        .unwrap_or_default())
}

/// Append `change` to the outbox (unless replication is off, see
/// [`Store::set_replication`]).
pub(crate) fn queue_in(tx: &Transaction<'_>, change: &Change) -> Result<()> {
    if sync::outbox_off(tx)? {
        return Ok(());
    }
    let (entity, op, key) = change.describe();
    tx.execute(
        "INSERT INTO outbox(entity, op, key, payload_json, ts) VALUES (?1,?2,?3,?4,?5)",
        params![
            entity,
            op,
            key,
            serde_json::to_string(change)?,
            crate::now_ms()
        ],
    )?;
    Ok(())
}

/// A local edit replaces the version this machine has, so it must also be
/// newer than that version where shared rows converge on the newest
/// `updated_at` (§10); a clock behind the replicated copy is moved past it.
fn stamp_after_stored(tx: &Transaction<'_>, change: &mut Cow<'_, Change>) -> Result<()> {
    let (table, id, at) = match change.as_ref() {
        Change::Project(p) => ("projects", p.id.clone(), p.updated_at),
        Change::Record(r) => ("records", r.id.clone(), r.updated_at),
        Change::WikiPage(w) => ("wiki_pages", w.id.clone(), w.updated_at),
        Change::Resource(r) => ("resources", r.id.clone(), r.updated_at),
        _ => return Ok(()),
    };
    let stored: Option<i64> = one(
        tx,
        &format!("SELECT updated_at FROM {table} WHERE id = ?1"),
        params![id],
        |r| r.get(0),
    )?;
    if let Some(stored) = stored.filter(|s| *s >= at) {
        match change.to_mut() {
            Change::Project(p) => p.updated_at = stored + 1,
            Change::Record(r) => r.updated_at = stored + 1,
            Change::WikiPage(w) => w.updated_at = stored + 1,
            Change::Resource(r) => r.updated_at = stored + 1,
            _ => {}
        }
    }
    Ok(())
}

/// Write the row(s) for `change` and append it to the outbox.
pub(crate) fn apply_in(tx: &Transaction<'_>, change: &Change) -> Result<bool> {
    apply_inner(tx, change, false)
}

/// [`apply_in`] for a change that files a session under another project
/// (a move, a merge, an ingest re-file). Every other local session write
/// keeps the project stored at the time of the write, so a write built from
/// a session read before a move (a status tick, an ingest batch) never
/// moves it back.
pub(crate) fn apply_move_in(tx: &Transaction<'_>, change: &Change) -> Result<bool> {
    apply_inner(tx, change, true)
}

/// A local write `new` of the stored session `old`: its title and project
/// each converge on their newest edit (§10), so a write that changes one
/// is stamped after the stored edit (also when the stored one came from a
/// machine whose clock runs ahead), and a write built from an older version
/// of the row (a status tick or ingest batch read before a rename or move
/// arrived) keeps the stored one. Only a move (`moving`) changes the
/// project.
fn stamp_session_edits(old: &Session, new: &Session, moving: bool) -> Session {
    let now = crate::now_ms();
    let mut s = new.clone();
    if moving && s.project_id != old.project_id {
        s.project_updated_at = now.max(old.project_updated_at + 1);
    } else {
        s.project_id.clone_from(&old.project_id);
        s.project_updated_at = old.project_updated_at;
    }
    if s.title_updated_at < old.title_updated_at || s.title == old.title {
        s.title.clone_from(&old.title);
        s.title_updated_at = old.title_updated_at;
    } else {
        s.title_updated_at = now.max(old.title_updated_at + 1);
    }
    s
}

fn apply_inner(tx: &Transaction<'_>, change: &Change, moving: bool) -> Result<bool> {
    let mut change = match redact_memory(change) {
        Some(redacted) => Cow::Owned(redacted),
        None => Cow::Borrowed(change),
    };
    stamp_after_stored(tx, &mut change)?;
    if let Change::Session(s) = change.as_ref() {
        let stored = one(
            tx,
            "SELECT * FROM sessions WHERE id = ?1",
            params![s.id],
            sessions::session_row,
        )?;
        if let Some(old) = stored {
            let edited = stamp_session_edits(&old, s, moving);
            if edited != *s {
                *change.to_mut() = Change::Session(edited);
            }
        }
    }
    let change = change.as_ref();
    if let Change::Session(s) = change {
        // A session filed under a project that was removed (or merged into
        // Home by `retire_non_projects`) after the caller resolved it: fail
        // so the caller resolves again. Sessions already in a removed
        // project stay writable.
        let into_deleted: Option<i64> = one(
            tx,
            "SELECT 1 FROM projects p WHERE p.id = ?1 AND p.deleted = 1
               AND NOT EXISTS (SELECT 1 FROM sessions WHERE id = ?2 AND project_id = ?1)",
            params![s.project_id, s.id],
            |r| r.get(0),
        )?;
        if into_deleted.is_some() {
            return Err(StoreError::Conflict(format!(
                "project {} was removed",
                s.project_id
            )));
        }
    }
    let written = write_row(tx, change)?;
    if written == 0
        && matches!(
            change,
            Change::Event(_)
                | Change::Session(_)
                | Change::Record(_)
                | Change::TruncateEvents { .. }
        )
    {
        // A duplicate event, or a write of a deleted session or record:
        // nothing to queue.
        return Ok(false);
    }
    if let Change::Session(s) = change {
        // The full row is queued now; a deferred status write is covered.
        tx.execute(
            "DELETE FROM outbox_deferred WHERE entity = 'sessions' AND key = ?1",
            params![s.id],
        )?;
    }
    queue_in(tx, change)?;
    Ok(true)
}

/// Every id a change carries must have the shape of a blirp id
/// ([`crate::is_safe_id`]): ids name files and arrive from other machines.
pub(crate) fn check_ids(change: &Change) -> Result<()> {
    let ids: Vec<Option<&str>> = match change {
        Change::Machine(m) => vec![Some(&m.id)],
        Change::DeleteMachine { id }
        | Change::DeleteSession { id }
        | Change::DeleteRecord { id } => vec![Some(id)],
        Change::Project(p) => vec![Some(&p.id), p.merged_into.as_deref()],
        Change::ProjectPath(p) => vec![Some(&p.project_id), Some(&p.machine_id)],
        Change::DeleteProjectPath { machine_id, .. } => vec![Some(machine_id)],
        Change::Session(s) => vec![
            Some(&s.id),
            Some(&s.project_id),
            Some(&s.machine_id),
            s.parent_session_id.as_deref(),
        ],
        Change::Event(e) => vec![Some(&e.session_id)],
        Change::TruncateEvents { session_id, .. } => vec![Some(session_id)],
        Change::Record(r) => vec![
            Some(&r.id),
            Some(&r.project_id),
            r.source_session_id.as_deref(),
        ],
        Change::Brief(b) => vec![
            Some(&b.project_id),
            Some(b.id.as_str()).filter(|i| !i.is_empty()),
        ],
        Change::WikiPage(w) => vec![Some(&w.id), Some(&w.project_id)],
        Change::Resource(r) => vec![Some(&r.id), Some(&r.project_id)],
    };
    match ids.into_iter().flatten().find(|id| !crate::is_safe_id(id)) {
        Some(bad) => Err(StoreError::Invalid(format!("invalid id {bad:?}"))),
        None => Ok(()),
    }
}

/// Write the row(s) for `change` only; returns the affected row count.
/// Replication applies received changes with this so they are never
/// queued again (no echo).
///
/// Shared rows (projects, records, wiki pages, resources, the current
/// brief) converge on the newest version wherever and in whatever order the
/// versions arrive: an upsert only replaces a row it is newer than by
/// `updated_at`, ties broken by comparing the remaining columns (a total
/// order, so every machine keeps the same one). A stale copy (a machine
/// re-pairing with what it had, a late replay) never wins (§10).
fn write_row(tx: &Transaction<'_>, change: &Change) -> Result<usize> {
    check_ids(change)?;
    Ok(match change {
        Change::Machine(m) => tx.execute(
            "INSERT INTO machines(id, name, os, role, last_seen, revoked) VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, os=excluded.os, role=excluded.role,
               last_seen=excluded.last_seen, revoked=excluded.revoked",
            params![m.id, m.name, m.os, m.role, m.last_seen, m.revoked],
        )?,
        Change::DeleteMachine { id } => {
            tx.execute("DELETE FROM machines WHERE id=?1", params![id])?
        }
        Change::Project(p) => {
            let n = tx.execute(
                // `chats` and `merged_into` are sticky: a stale copy from
                // before them (another machine's rename) never clears them.
                "INSERT INTO projects(id, name, created_at, updated_at, deleted, chats, merged_into)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(id) DO UPDATE SET name=excluded.name, created_at=excluded.created_at,
                   updated_at=excluded.updated_at, deleted=excluded.deleted,
                   chats=MAX(projects.chats, excluded.chats),
                   merged_into=COALESCE(excluded.merged_into, projects.merged_into)
                 WHERE (excluded.updated_at, excluded.deleted, excluded.name, excluded.created_at,
                        excluded.chats, COALESCE(excluded.merged_into, ''))
                     > (projects.updated_at, projects.deleted, projects.name, projects.created_at,
                        projects.chats, COALESCE(projects.merged_into, ''))",
                params![p.id, p.name, p.created_at, p.updated_at, p.deleted, p.chats, p.merged_into],
            )?;
            if n > 0 && p.deleted {
                // A deleted project has no folders. Every machine drops them
                // itself when it applies the delete; nobody removes another
                // machine's folder by replication (§10 ownership).
                tx.execute(
                    "DELETE FROM project_paths WHERE project_id = ?1",
                    params![p.id],
                )?;
                // Records that reached this machine under a project before
                // its merge did follow it, as every machine does itself.
                if let Some(target) = projects::merge_target_in(tx, &p.id)? {
                    tx.execute(
                        "UPDATE records SET project_id = ?2 WHERE project_id = ?1",
                        params![p.id, target],
                    )?;
                }
            } else if n > 0 {
                // Restored (here or elsewhere): folders saved by its delete
                // here must never come back with a later delete's restore.
                tx.execute(
                    "DELETE FROM settings WHERE key = ?1",
                    params![projects::trashed_folders_key(&p.id)],
                )?;
            }
            n
        }
        Change::ProjectPath(p) => tx.execute(
            "INSERT INTO project_paths(project_id, machine_id, path, git_remote) VALUES (?1,?2,?3,?4)
             ON CONFLICT(machine_id, path) DO UPDATE SET project_id=excluded.project_id,
               git_remote=excluded.git_remote",
            params![p.project_id, p.machine_id, p.path, p.git_remote],
        )?,
        Change::DeleteProjectPath { machine_id, path } => tx.execute(
            "DELETE FROM project_paths WHERE machine_id=?1 AND path=?2",
            params![machine_id, path],
        )?,
        Change::Session(s) if tombstoned(tx, "deleted_sessions", &s.id)? => 0,
        Change::Session(s) => tx.execute(
            "INSERT INTO sessions(id, project_id, machine_id, agent, agent_session_id, origin, cwd, title,
               status, branch, worktree, transcript_path, started_at, ended_at, last_activity_at, exit_code,
               summary_json, distilled_through_seq, tokens_in, tokens_out, cost_usd, parent_session_id,
               stopped_by_user, title_updated_at, project_updated_at, compacted_at,
               context_near_full_at, engine_kind, provider_id, model_id, effort, permission_mode,
               context_used, context_limit, cache_read_tokens, cache_write_tokens,
               spawned_by_tool_call_id, agent_type, code_mode)
             -- A Windows shutdown exit (0x40010004) is an interruption, not
             -- a failure (V20): rows written as failed before that rule, still
             -- in the hub log or sent by an older peer, are stored detached.
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,
               CASE WHEN ?9 = 'failed' AND ?16 = 1073807364 THEN 'detached' ELSE ?9 END,
               ?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,
               ?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,?39)
             ON CONFLICT(id) DO UPDATE SET
               -- Title and project: each keeps its newest edit by its own
               -- time (ties by value), whatever the rest of the row is (§10).
               project_id=CASE WHEN (excluded.project_updated_at, excluded.project_id)
                   > (sessions.project_updated_at, sessions.project_id)
                 THEN excluded.project_id ELSE sessions.project_id END,
               project_updated_at=MAX(sessions.project_updated_at, excluded.project_updated_at),
               title=CASE WHEN (excluded.title_updated_at, COALESCE(excluded.title, ''))
                   > (sessions.title_updated_at, COALESCE(sessions.title, ''))
                 THEN excluded.title ELSE sessions.title END,
               title_updated_at=MAX(sessions.title_updated_at, excluded.title_updated_at),
               machine_id=excluded.machine_id,
               agent=excluded.agent, agent_session_id=excluded.agent_session_id, origin=excluded.origin,
               cwd=excluded.cwd, status=excluded.status, branch=excluded.branch,
               worktree=excluded.worktree, transcript_path=excluded.transcript_path,
               started_at=excluded.started_at, ended_at=excluded.ended_at,
               last_activity_at=excluded.last_activity_at, exit_code=excluded.exit_code,
               summary_json=excluded.summary_json, distilled_through_seq=excluded.distilled_through_seq,
               tokens_in=excluded.tokens_in, tokens_out=excluded.tokens_out, cost_usd=excluded.cost_usd,
               parent_session_id=excluded.parent_session_id, stopped_by_user=excluded.stopped_by_user,
               compacted_at=excluded.compacted_at, context_near_full_at=excluded.context_near_full_at,
               engine_kind=excluded.engine_kind, provider_id=excluded.provider_id,
               model_id=excluded.model_id, effort=excluded.effort,
               permission_mode=excluded.permission_mode, context_used=excluded.context_used,
               context_limit=excluded.context_limit, cache_read_tokens=excluded.cache_read_tokens,
               cache_write_tokens=excluded.cache_write_tokens,
               spawned_by_tool_call_id=excluded.spawned_by_tool_call_id,
               agent_type=excluded.agent_type,
               code_mode=excluded.code_mode",
            params![
                s.id, s.project_id, s.machine_id, s.agent, s.agent_session_id, s.origin, s.cwd, s.title,
                s.status, s.branch, s.worktree, s.transcript_path, s.started_at, s.ended_at,
                s.last_activity_at, s.exit_code, json_text(&s.summary), s.distilled_through_seq,
                s.tokens_in, s.tokens_out, s.cost_usd, s.parent_session_id, s.stopped_by_user,
                s.title_updated_at, s.project_updated_at, s.compacted_at, s.context_near_full_at,
                s.engine_kind, s.provider_id, s.model_id, s.effort, s.permission_mode,
                s.context_used, s.context_limit, s.cache_read_tokens, s.cache_write_tokens,
                s.spawned_by_tool_call_id, s.agent_type, s.code_mode
            ],
        )?,
        Change::DeleteSession { id } => {
            // Collect the session and all recursive subagent/review/external descendants (§8).
            // `UNION` deduplicates and guards against cycles in `parent_session_id`.
            let doomed: Vec<String> = all(
                tx,
                "WITH RECURSIVE descendants(id) AS (
                     SELECT ?1
                     UNION
                     SELECT s.id FROM sessions s
                       JOIN descendants d ON s.parent_session_id = d.id
                      WHERE (s.origin = 'external'
                         OR s.agent LIKE 'subagent:%'
                         OR s.agent LIKE 'review:%')
                 )
                 SELECT id FROM descendants",
                params![id],
                |r| r.get(0),
            )?;
            let now = crate::now_ms();
            for sid in &doomed {
                // Tombstones first: nothing may bring these rows back.
                tx.execute(
                    "INSERT OR IGNORE INTO deleted_sessions(id, deleted_at) VALUES (?1, ?2)",
                    params![sid, now],
                )?;
                // Local-only harness state for doomed sessions.
                for table in [
                    "harness_turns",
                    "harness_checkpoints",
                    "harness_board",
                    "harness_events",
                ] {
                    tx.execute(
                        &format!("DELETE FROM {table} WHERE session_id = ?1"),
                        params![sid],
                    )?;
                }
                // The FTS triggers drop the events' full-text rows.
                tx.execute("DELETE FROM events WHERE session_id = ?1", params![sid])?;
                tx.execute(
                    "DELETE FROM event_floors WHERE session_id = ?1",
                    params![sid],
                )?;
                for table in ["records", "suggestions"] {
                    tx.execute(
                        &format!(
                            "UPDATE {table} SET source_session_id = NULL WHERE source_session_id = ?1"
                        ),
                        params![sid],
                    )?;
                }
                tx.execute(
                    "DELETE FROM outbox_deferred WHERE entity = 'sessions' AND key = ?1",
                    params![sid],
                )?;
            }
            // Keep user continue/fork sessions alive with their parent link cleared.
            for sid in &doomed {
                tx.execute(
                    "UPDATE sessions SET parent_session_id = NULL
                      WHERE parent_session_id = ?1
                        AND NOT (origin = 'external' OR agent LIKE 'subagent:%' OR agent LIKE 'review:%')",
                    params![sid],
                )?;
            }
            let mut deleted = 0usize;
            for sid in doomed.iter().rev() {
                deleted += tx.execute("DELETE FROM sessions WHERE id = ?1", params![sid])?;
            }
            deleted
        }
        Change::Event(e) if tombstoned(tx, "deleted_sessions", &e.session_id)? => 0,
        Change::Event(e) if e.seq < event_floor_in(tx, &e.session_id)? => 0,
        Change::TruncateEvents { session_id, .. }
            if tombstoned(tx, "deleted_sessions", session_id)? =>
        {
            0
        }
        Change::TruncateEvents {
            session_id,
            below_seq,
        } => {
            // Idempotent: the floor only rises, and deleting again is a no-op.
            tx.execute(
                "INSERT INTO event_floors(session_id, below_seq) VALUES (?1, ?2)
                 ON CONFLICT(session_id) DO UPDATE SET below_seq = max(below_seq, excluded.below_seq)",
                params![session_id, below_seq],
            )?;
            tx.execute(
                "DELETE FROM events WHERE session_id = ?1 AND seq < ?2",
                params![session_id, below_seq],
            )?;
            1
        }
        Change::Event(e) => tx.execute(
            "INSERT INTO events(session_id, seq, ts, kind, text, meta_json) VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(session_id, seq) DO NOTHING",
            params![e.session_id, e.seq, e.ts, e.kind, e.text, json_text(&e.meta)],
        )?,
        Change::Record(r) if tombstoned(tx, "deleted_records", &r.id)? => 0,
        Change::Record(r) => {
            // A record written for a project merged away (elsewhere, before
            // its machine applied the merge) belongs to the merge target.
            let target = projects::merge_target_in(tx, &r.project_id)?;
            let r = &crate::model::Record {
                project_id: target.unwrap_or_else(|| r.project_id.clone()),
                ..r.clone()
            };
            tx.execute(
            "INSERT INTO records(id, project_id, kind, title, body, status, pinned, source_session_id,
               created_at, updated_at, updated_by) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
             ON CONFLICT(id) DO UPDATE SET project_id=excluded.project_id, kind=excluded.kind,
               title=excluded.title, body=excluded.body, status=excluded.status, pinned=excluded.pinned,
               source_session_id=excluded.source_session_id, created_at=excluded.created_at,
               updated_at=excluded.updated_at, updated_by=excluded.updated_by
             WHERE (excluded.updated_at, excluded.updated_by, excluded.status, excluded.pinned,
                    excluded.kind, excluded.title, excluded.body, excluded.project_id,
                    coalesce(excluded.source_session_id, ''), excluded.created_at)
                 > (records.updated_at, records.updated_by, records.status, records.pinned,
                    records.kind, records.title, records.body, records.project_id,
                    coalesce(records.source_session_id, ''), records.created_at)",
            params![
                r.id, r.project_id, r.kind, r.title, r.body, r.status, r.pinned, r.source_session_id,
                r.created_at, r.updated_at, r.updated_by
            ],
        )?
        }
        Change::DeleteRecord { id } => {
            // Tombstone first: no copy of the record may bring it back.
            tx.execute(
                "INSERT OR IGNORE INTO deleted_records(id, deleted_at) VALUES (?1, ?2)",
                params![id, crate::now_ms()],
            )?;
            tx.execute("DELETE FROM records WHERE id=?1", params![id])?
        }
        Change::Brief(b) => {
            let id = memory::insert_brief_history(tx, b)?;
            // Every version joins the history; the current brief is the
            // newest one (the order version numbers are derived in).
            tx.execute(
                "INSERT INTO briefs(project_id, body_md, version, updated_at, updated_by, history_id, machine_id)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(project_id) DO UPDATE SET body_md=excluded.body_md, version=excluded.version,
                   updated_at=excluded.updated_at, updated_by=excluded.updated_by,
                   history_id=excluded.history_id, machine_id=excluded.machine_id
                 WHERE (excluded.updated_at, excluded.history_id) > (briefs.updated_at, briefs.history_id)",
                params![b.project_id, b.body_md, b.version, b.updated_at, b.updated_by, id, b.machine_id],
            )?
        }
        Change::WikiPage(w) if !memory::wiki_version_wins(tx, w)? => 0,
        Change::WikiPage(w) => {
            let w = memory::settle_wiki_slug(tx, w)?;
            tx.execute(
            "INSERT INTO wiki_pages(id, project_id, slug, title, body_md, updated_at, updated_by, deleted)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(id) DO UPDATE SET project_id=excluded.project_id, slug=excluded.slug,
               title=excluded.title, body_md=excluded.body_md, updated_at=excluded.updated_at,
               updated_by=excluded.updated_by, deleted=excluded.deleted
             WHERE (excluded.updated_at, excluded.deleted, excluded.updated_by, excluded.title,
                    excluded.body_md, excluded.slug, excluded.project_id)
                 > (wiki_pages.updated_at, wiki_pages.deleted, wiki_pages.updated_by, wiki_pages.title,
                    wiki_pages.body_md, wiki_pages.slug, wiki_pages.project_id)",
            params![w.id, w.project_id, w.slug, w.title, w.body_md, w.updated_at, w.updated_by, w.deleted],
        )?
        }
        Change::Resource(r) => tx.execute(
            "INSERT INTO resources(id, project_id, kind, url, title, meta_json, created_at, updated_at, deleted)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(id) DO UPDATE SET project_id=excluded.project_id, kind=excluded.kind,
               url=excluded.url, title=excluded.title, meta_json=excluded.meta_json,
               created_at=excluded.created_at, updated_at=excluded.updated_at, deleted=excluded.deleted
             WHERE (excluded.updated_at, excluded.deleted, excluded.url, excluded.title, excluded.kind,
                    excluded.project_id, coalesce(excluded.meta_json, ''), excluded.created_at)
                 > (resources.updated_at, resources.deleted, resources.url, resources.title,
                    resources.kind, resources.project_id, coalesce(resources.meta_json, ''),
                    resources.created_at)",
            params![
                r.id, r.project_id, r.kind, r.url, r.title, json_text(&r.meta), r.created_at,
                r.updated_at, r.deleted
            ],
        )?,
    })
}

/// Whether `id` has a tombstone in `table` (`deleted_sessions`, migration 7;
/// `deleted_records`, migration 8).
/// The session's [`Change::TruncateEvents`] floor (0: none).
fn event_floor_in(c: &Connection, session_id: &str) -> Result<i64> {
    Ok(one(
        c,
        "SELECT below_seq FROM event_floors WHERE session_id = ?1",
        params![session_id],
        |r| r.get(0),
    )?
    .unwrap_or(0))
}

fn tombstoned(c: &Connection, table: &str, id: &str) -> Result<bool> {
    Ok(one(
        c,
        &format!("SELECT 1 FROM {table} WHERE id = ?1"),
        params![id],
        |_| Ok(()),
    )?
    .is_some())
}

/// `SELECT` helper returning at most one mapped row.
fn one<T>(
    c: &Connection,
    sql: &str,
    p: impl rusqlite::Params,
    f: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Option<T>> {
    Ok(c.query_row(sql, p, f).optional()?)
}

/// `SELECT` helper collecting all mapped rows.
fn all<T>(
    c: &Connection,
    sql: &str,
    p: impl rusqlite::Params,
    f: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut st = c.prepare_cached(sql)?;
    let rows = st.query_map(p, f)?;
    Ok(rows.collect::<rusqlite::Result<Vec<T>>>()?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::*;

    pub(crate) fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("blirp.db")).unwrap();
        (dir, store)
    }

    #[test]
    fn backup_is_a_complete_snapshot_from_a_read_only_store() {
        let (dir, store) = temp_store();
        let mut values = std::collections::BTreeMap::new();
        values.insert("backup.probe".to_string(), Some(serde_json::json!(42)));
        store.set_settings(&values).unwrap();
        // The CLI backs up through a read-only handle next to the daemon.
        let ro = Store::open_read_only(store.path()).unwrap();
        let dest = dir.path().join("copy.db");
        std::fs::File::create(&dest).unwrap();
        ro.backup_to(&dest).unwrap();
        let copy = Store::open_read_only(&dest).unwrap();
        assert_eq!(
            copy.schema_version().unwrap(),
            store.schema_version().unwrap()
        );
        assert_eq!(copy.quick_check().unwrap(), "ok");
        assert_eq!(
            copy.get_setting("backup.probe").unwrap(),
            Some(serde_json::json!(42))
        );
        // Never overwrites an existing backup.
        assert!(ro.backup_to(&dest).is_err());
    }

    #[test]
    fn migrations_create_every_table_and_are_idempotent() {
        let (dir, store) = temp_store();
        assert_eq!(
            store.schema_version().unwrap(),
            migrations::MIGRATIONS.len() as i64
        );
        let names: Vec<String> = store
            .read(|c| {
                all(
                    c,
                    "SELECT name FROM sqlite_master WHERE type='table'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        for t in [
            "machines",
            "projects",
            "project_paths",
            "sessions",
            "events",
            "events_fts",
            "records",
            "records_fts",
            "briefs",
            "brief_history",
            "wiki_pages",
            "suggestions",
            "resources",
            "ingest_cursors",
            "settings",
            "devices",
            "outbox",
            "sync_state",
            "hub_log",
            "harness_events",
        ] {
            assert!(names.iter().any(|n| n == t), "missing table {t}");
        }
        drop(store);
        let again = Store::open(&dir.path().join("blirp.db")).unwrap();
        assert_eq!(
            again.schema_version().unwrap(),
            migrations::MIGRATIONS.len() as i64
        );
        let mode: String = again
            .read(|c| Ok(c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    // Migration 6 keeps every brief version under a deterministic id and
    // points the current brief at its row.
    #[test]
    fn brief_history_migrates_to_unique_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blirp.db");
        let c = Connection::open(&path).unwrap();
        for sql in &migrations::MIGRATIONS[..5] {
            c.execute_batch(sql).unwrap();
        }
        c.pragma_update(None, "user_version", 5).unwrap();
        c.execute_batch(
            "INSERT INTO brief_history VALUES ('p', 1, 'one', 10, 'user'), ('p', 2, 'two', 20, 'distiller');
             INSERT INTO briefs VALUES ('p', 'two', 2, 20, 'distiller');",
        )
        .unwrap();
        drop(c);
        let store = Store::open(&path).unwrap();
        let hist = store.brief_history("p").unwrap();
        assert_eq!(
            hist.iter()
                .map(|h| (h.id.as_str(), h.version, h.body_md.as_str()))
                .collect::<Vec<_>>(),
            [("legacy-p-2", 2, "two"), ("legacy-p-1", 1, "one")]
        );
        let cur = store.get_brief("p").unwrap().unwrap();
        assert_eq!((cur.id.as_str(), cur.version), ("legacy-p-2", 2));
        let next = store.put_brief("p", "three", "user").unwrap();
        assert_eq!(next.version, 3);
        assert!(crate::is_safe_id(&next.id));
        assert_eq!(
            store
                .revert_brief_to("p", "legacy-p-1", "user")
                .unwrap()
                .body_md,
            "one"
        );
    }

    // V20: sessions Windows ended at shutdown (exit code 0x40010004) were
    // recorded as failed; they were interrupted, so they become detached.
    #[test]
    fn shutdown_failures_migrate_to_detached() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blirp.db");
        let c = Connection::open(&path).unwrap();
        for sql in &migrations::MIGRATIONS[..19] {
            c.execute_batch(sql).unwrap();
        }
        c.pragma_update(None, "user_version", 19).unwrap();
        c.execute_batch(
            "INSERT INTO sessions(id, project_id, machine_id, agent, origin, cwd, status, started_at, last_activity_at, exit_code) VALUES
               ('shut', 'p', 'm', 'claude', 'blirp', '/w', 'failed', 1, 1, 1073807364),
               ('crash', 'p', 'm', 'claude', 'blirp', '/w', 'failed', 1, 1, 1),
               ('done', 'p', 'm', 'claude', 'blirp', '/w', 'completed', 1, 1, 1073807364);",
        )
        .unwrap();
        drop(c);
        let store = Store::open(&path).unwrap();
        let status = |id: &str| -> String {
            store
                .read(|c| {
                    Ok(
                        c.query_row("SELECT status FROM sessions WHERE id = ?1", [id], |r| {
                            r.get::<_, String>(0)
                        })?,
                    )
                })
                .unwrap()
        };
        assert_eq!(status("shut"), "detached");
        assert_eq!(status("crash"), "failed");
        assert_eq!(status("done"), "completed");
        // A row still written as failed later (the hub log, an older peer)
        // is stored detached too.
        let mut late = super::sessions::tests::session("late", "p", 1);
        late.status = crate::model::SessionStatus::Failed;
        late.exit_code = Some(1_073_807_364);
        store.insert_session(&late).unwrap();
        assert_eq!(status("late"), "detached");
    }

    // V19: this machine's sessions without a successful summary had
    // nothing distilled (-1); one distilled through seq 0 keeps 0.
    #[test]
    fn undistilled_sessions_migrate_to_not_distilled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blirp.db");
        let c = Connection::open(&path).unwrap();
        for sql in &migrations::MIGRATIONS[..18] {
            c.execute_batch(sql).unwrap();
        }
        c.pragma_update(None, "user_version", 18).unwrap();
        c.execute(
            "INSERT INTO settings(key, value_json) VALUES (?1, ?2)",
            params![engine::MACHINE_ID_KEY, "\"m\""],
        )
        .unwrap();
        c.execute_batch(
            "INSERT INTO sessions(id, project_id, machine_id, agent, origin, cwd, status, started_at, last_activity_at, distilled_through_seq, summary_json) VALUES
               ('foreign', 'p', 'other', 'shell', 'blirp', '/w', 'working', 1, 1, 0, NULL),
               ('none', 'p', 'm', 'shell', 'blirp', '/w', 'working', 1, 1, 0, NULL),
               ('failed', 'p', 'm', 'shell', 'blirp', '/w', 'working', 1, 1, 0, '{\"error\":{\"message\":\"x\",\"at\":1,\"through_seq\":0}}'),
               ('done', 'p', 'm', 'shell', 'blirp', '/w', 'working', 1, 1, 0, '{\"summary\":\"s\",\"distilled_at\":5,\"through_seq\":0}');",
        )
        .unwrap();
        drop(c);
        let store = Store::open(&path).unwrap();
        let through = |id: &str| {
            store
                .get_session(id)
                .unwrap()
                .unwrap()
                .distilled_through_seq
        };
        assert_eq!(
            (through("none"), through("failed"), through("done")),
            (-1, -1, 0)
        );
        // Another machine's session is its owner's to distill: left as is.
        assert_eq!(through("foreign"), 0);
    }

    #[test]
    fn newer_schema_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blirp.db");
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 999)
            .unwrap();
        let err = Store::open(&path).unwrap_err();
        assert!(err.to_string().contains("newer"), "{err}");
    }

    #[test]
    fn apply_writes_row_and_outbox_atomically() {
        let (_d, store) = temp_store();
        let p = Project {
            id: crate::new_id(),
            name: "p".into(),
            created_at: 1,
            updated_at: 1,
            deleted: false,
            chats: false,
            merged_into: None,
        };
        assert!(store.apply(Change::Project(p.clone())).unwrap());
        let ob = store.outbox_after(0, 10).unwrap();
        assert_eq!(ob.len(), 1);
        assert_eq!(
            (ob[0].entity.as_str(), ob[0].op.as_str()),
            ("projects", "upsert")
        );
        let back: Change = serde_json::from_value(ob[0].payload.clone()).unwrap();
        assert_eq!(back, Change::Project(p.clone()));

        // A failing change rolls back the whole batch, outbox included.
        let bad_path = ProjectPath {
            project_id: "no-such-project".into(),
            machine_id: "m".into(),
            path: "/x".into(),
            git_remote: None,
        };
        let renamed = Project {
            name: "q".into(),
            ..p.clone()
        };
        assert!(
            store
                .apply_all(&[Change::Project(renamed), Change::ProjectPath(bad_path)])
                .is_err()
        );
        assert_eq!(store.outbox_after(0, 10).unwrap().len(), 1);
        assert_eq!(store.get_project(&p.id).unwrap().unwrap().name, "p");

        // Duplicate events are ignored and not re-queued.
        let ev = Event {
            session_id: "s".into(),
            seq: 1,
            ts: 1,
            kind: EventKind::User,
            text: "hello".into(),
            meta: None,
        };
        assert!(store.apply(Change::Event(ev.clone())).unwrap());
        assert!(!store.apply(Change::Event(ev)).unwrap());
        assert_eq!(store.outbox_after(0, 10).unwrap().len(), 2);
    }

    #[test]
    fn memory_is_redacted_before_it_is_stored_and_queued() {
        let (_d, store) = temp_store();
        let key = "AKIAIOSFODNN7EXAMPLE";
        let r = store
            .create_record(Record {
                id: crate::new_id(),
                project_id: "p".into(),
                kind: RecordKind::Note,
                title: format!("key {key}"),
                body: format!("use {key}"),
                status: RecordStatus::Active,
                pinned: false,
                source_session_id: None,
                created_at: 1,
                updated_at: 1,
                updated_by: "user".into(),
            })
            .unwrap();
        store
            .put_brief("p", &format!("brief {key}"), "user")
            .unwrap();
        store
            .create_wiki_page("p", "w", "wiki", &format!("page {key}"), "user")
            .unwrap();
        let stored = store.get_record(&r.id).unwrap().unwrap();
        assert!(stored.body.contains("[REDACTED:") && !stored.title.contains(key));
        assert!(!store.get_brief("p").unwrap().unwrap().body_md.contains(key));
        assert!(
            !store
                .get_wiki_page("p", "w")
                .unwrap()
                .unwrap()
                .body_md
                .contains(key)
        );
        let outbox = serde_json::to_string(&store.outbox_after(0, 100).unwrap()).unwrap();
        assert!(!outbox.contains(key), "{outbox}");
    }

    #[test]
    fn brief_change_writes_history() {
        let (_d, store) = temp_store();
        store.put_brief("p", "one", "user").unwrap();
        let b = store.put_brief("p", "two", "user").unwrap();
        assert_eq!(b.version, 2);
        let hist = store.brief_history("p").unwrap();
        assert_eq!(hist.iter().map(|h| h.version).collect::<Vec<_>>(), [2, 1]);
        let r = store.revert_brief("p", 1, "user").unwrap();
        assert_eq!((r.version, r.body_md.as_str()), (3, "one"));
        assert!(matches!(
            store.revert_brief("p", 9, "user"),
            Err(StoreError::NotFound(_))
        ));
        assert_eq!(store.outbox_after(0, 10).unwrap().len(), 3);
    }

    #[test]
    fn delete_session_recursively_cleans_up_children_and_grandchildren() {
        let (_d, store) = temp_store();
        let mut root = super::sessions::tests::session("root", "p1", 10);
        root.status = SessionStatus::Completed;
        let mut child = super::sessions::tests::session("child-d1", "p1", 20);
        child.agent = "subagent:coder".into();
        child.parent_session_id = Some("root".into());
        child.status = SessionStatus::Completed;
        let mut grandchild = super::sessions::tests::session("grandchild-d2", "p1", 30);
        grandchild.agent = "subagent:research".into();
        grandchild.parent_session_id = Some("child-d1".into());
        grandchild.status = SessionStatus::Completed;
        let mut fork = super::sessions::tests::session("user-fork", "p1", 25);
        fork.agent = "native".into();
        fork.origin = SessionOrigin::Blirp;
        fork.parent_session_id = Some("root".into());
        fork.status = SessionStatus::Completed;

        store.insert_session(&root).unwrap();
        store.insert_session(&child).unwrap();
        store.insert_session(&grandchild).unwrap();
        store.insert_session(&fork).unwrap();

        for (sid, text) in [
            ("root", "root ev"),
            ("child-d1", "child ev"),
            ("grandchild-d2", "grandchild ev"),
            ("user-fork", "fork ev"),
        ] {
            store
                .append_harness_event(&SequencedHarnessEvent {
                    session_id: sid.into(),
                    seq: 1,
                    ts: 100,
                    event: HarnessEvent::TextDelta {
                        turn_id: "t1".into(),
                        text: text.into(),
                    },
                })
                .unwrap();
        }

        store.delete_session("root").unwrap();

        assert!(store.get_session("root").unwrap().is_none());
        assert!(store.get_session("child-d1").unwrap().is_none());
        assert!(store.get_session("grandchild-d2").unwrap().is_none());
        assert!(store.list_harness_events("root").unwrap().is_empty());
        assert!(store.list_harness_events("child-d1").unwrap().is_empty());
        assert!(
            store
                .list_harness_events("grandchild-d2")
                .unwrap()
                .is_empty()
        );

        let surviving_fork = store.get_session("user-fork").unwrap().unwrap();
        assert_eq!(surviving_fork.parent_session_id, None);
        assert_eq!(store.list_harness_events("user-fork").unwrap().len(), 1);
    }

    #[test]
    fn recent_events_and_user_prompt_events_preserve_first_and_latest() {
        let (_d, store) = temp_store();
        let sess = super::sessions::tests::session("s1", "p1", 10);
        store.insert_session(&sess).unwrap();

        for seq in 0..60_i64 {
            let kind = if seq % 10 == 0 {
                EventKind::User
            } else {
                EventKind::ToolResult
            };
            store
                .insert_event(Event {
                    session_id: "s1".into(),
                    seq,
                    ts: 1000 + seq,
                    kind,
                    text: format!("ev-{seq}"),
                    meta: None,
                })
                .unwrap();
        }

        let recent = store.recent_events("s1", 5).unwrap();
        let recent_seqs: Vec<i64> = recent.iter().map(|e| e.seq).collect();
        assert_eq!(recent_seqs, vec![55, 56, 57, 58, 59]);

        let prompts = store.user_prompt_events("s1", 3).unwrap();
        let prompt_seqs: Vec<i64> = prompts.iter().map(|e| e.seq).collect();
        assert_eq!(prompt_seqs, vec![0, 40, 50]);
    }
}
