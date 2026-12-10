//! PTY supervisor (§6): one [`Terminal`] per live session.
//!
//! Threads per terminal: a reader (PTY output -> vt100 screen + broadcast), a
//! writer (input channel -> PTY) and a waiter (child exit -> close PTY ->
//! final broadcast -> `on_exit`). The vt100 parser holds the screen state
//! (10 000 lines of scrollback) used for attach snapshots, and answers
//! terminal queries itself while no client is attached so ConPTY and TUIs
//! never block waiting for a terminal.

use anyhow::Context as _;
use blirp_core::model::{SessionStatus, WindowsPty};
use blirp_core::proc_tree::ProcessTree;
use bytes::Bytes;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

mod modes;
pub use modes::{OscNotification, OscStatus};

pub const SCROLLBACK: usize = 10_000;
/// Scrollback bytes replayed in one attach snapshot at most (oldest lines
/// are left out beyond it); relayed terminals accept frames of
/// [`SNAPSHOT_FRAME_MAX`], which leaves room for JSON escaping.
const SNAPSHOT_SCROLLBACK_BYTES: usize = 16 << 20;
pub const SNAPSHOT_FRAME_MAX: usize = 64 << 20;
/// Output within this window means the agent is working (§7).
pub const ACTIVE_WINDOW: Duration = Duration::from_secs(2);
const KILL_GRACE: Duration = Duration::from_secs(3);
/// Terminal queries attached clients have not answered after this long are
/// answered by the daemon (a client that is gone but not yet disconnected,
/// e.g. a laptop that went to sleep, must not leave a TUI waiting).
pub const QUERY_GRACE: Duration = Duration::from_secs(2);
/// Output still arriving this long after the group was killed is dropped
/// and the reader thread ends (unix).
#[cfg_attr(not(unix), allow(dead_code))]
const READER_LINGER: Duration = Duration::from_secs(1);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Poisoning only means a panic elsewhere mid-update of plain data
    // (parser state, handles); continuing with it is safe.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub struct SpawnRequest {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    /// May carry credentials (claude's login token): never logged.
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub cols: u16,
    pub rows: u16,
}

impl std::fmt::Debug for SpawnRequest {
    // Env values stay out of any log; the names are enough to debug.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnRequest")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &self.env.iter().map(|(k, _)| k).collect::<Vec<_>>())
            .field("env_remove", &self.env_remove)
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInfo {
    /// The process's exit code; `None` when the user stopped the session
    /// (the code then only says how it was killed).
    pub code: Option<i32>,
    pub status: SessionStatus,
    /// Ended by a user Stop (§7), reported as `completed`.
    pub stopped_by_user: bool,
}

/// Exit code Windows gives console processes it ends at shutdown, restart or
/// logoff (DBG_TERMINATE_PROCESS).
const WINDOWS_SHUTDOWN_EXIT: i32 = 0x4001_0004;

/// Status of a session whose process exited on its own. A Windows
/// shutdown, restart or logoff interrupted the session rather than failed
/// it: like a daemon restart it is Detached, and Resume continues it.
fn exit_status(code: i32) -> SessionStatus {
    if code == 0 {
        SessionStatus::Completed
    } else if cfg!(windows) && code == WINDOWS_SHUTDOWN_EXIT {
        SessionStatus::Detached
    } else {
        SessionStatus::Failed
    }
}

#[derive(Debug, Clone)]
pub enum TermEvent {
    Data(Bytes),
    /// `by`: the client that asked for it (see [`Terminal::resize`]).
    Resize {
        cols: u16,
        rows: u16,
        by: u64,
    },
    Exit(ExitInfo),
}

pub struct Snapshot {
    pub cols: u16,
    pub rows: u16,
    pub data: String,
}

#[derive(Default)]
struct Callbacks {
    title: Option<String>,
    replies: Vec<u8>,
}

impl vt100::Callbacks for Callbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let p0 = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, p0) {
            // DSR cursor position report.
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.replies
                    .extend(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            // DSR status: terminal OK.
            (None, 'n', 5) => self.replies.extend(b"\x1b[0n"),
            // Primary device attributes: VT100 with advanced video.
            (None, 'c', 0) => self.replies.extend(b"\x1b[?1;2c"),
            _ => {}
        }
    }
}

/// Atomic status view read under a single screen lock by [`crate::sessions::refresh_statuses`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermStatusSnapshot {
    pub exited: bool,
    pub activity: SessionStatus,
    pub osc_status: Option<OscStatus>,
    pub osc_changed: bool,
    pub notify_pending: bool,
    pub notify_waiting: bool,
    pub notify_released: bool,
    pub last_notification: Option<OscNotification>,
}

/// What an attach snapshot reproduces: vt100's screen, the modes it does
/// not replay ([`modes::Modes`]), and the normal screen hidden behind the
/// alternate one.
struct Emulator {
    parser: vt100::Parser<Callbacks>,
    modes: modes::Modes,
    /// A copy of the screen as it was when the alternate screen was entered
    /// (formatted only for a snapshot): vt100 shows only the active screen,
    /// and the normal one does not change until the program leaves the
    /// other, except for resizes, which the copy follows.
    normal: Option<vt100::Screen>,
    osc_status: Option<OscStatus>,
    osc_seq: u64,
    last_notification: Option<OscNotification>,
    notify_seq: u64,
    notify_waiting: bool,
    notify_released: bool,
}

impl Emulator {
    fn new(rows: u16, cols: u16, scrollback: usize) -> Self {
        Self {
            parser: vt100::Parser::new_with_callbacks(rows, cols, scrollback, Callbacks::default()),
            modes: modes::Modes::new(rows),
            normal: None,
            osc_status: None,
            osc_seq: 0,
            last_notification: None,
            notify_seq: 0,
            notify_waiting: false,
            notify_released: false,
        }
    }

    /// Feed PTY output. [`modes::Modes`] sees each byte first, so vt100 can
    /// be stopped right before or after the sequences that need more than
    /// vt100 does (see [`modes::Event`]); both parsers keep their state
    /// across calls, so sequences split across reads work too.
    fn feed(&mut self, bytes: &[u8]) {
        let mut start = 0;
        let mut i = 0;
        let mut saw_notify = false;
        let mut saw_osc_status = false;
        while i < bytes.len() {
            let quiet = self.modes.advance_quiet(&bytes[i..]);
            if quiet > 0 {
                i += quiet;
                continue;
            }
            let b = bytes[i];
            match self.modes.advance(b) {
                modes::Event::None => {}
                modes::Event::EnterAlternate => {
                    // Everything up to the switch's final byte: vt100 still
                    // shows the normal screen.
                    self.parser.process(&bytes[start..i]);
                    start = i;
                    if !self.parser.screen().alternate_screen() {
                        self.normal = Some(self.parser.screen().clone());
                    }
                }
                modes::Event::ClearScrollback => {
                    self.parser.process(&bytes[start..=i]);
                    start = i + 1;
                    clear_scrollback(&mut self.parser);
                }
                modes::Event::KittyQuery => {
                    // In order with the replies vt100 gives to earlier queries:
                    // programs send a DA1 query after it to tell whether the
                    // terminal answers kitty queries at all.
                    self.parser.process(&bytes[start..=i]);
                    start = i + 1;
                    let reply = self.modes.kitty_reply();
                    self.parser.callbacks_mut().replies.extend(reply);
                }
                modes::Event::OscStatus(status) => {
                    self.osc_status = Some(status);
                    self.osc_seq = self.osc_seq.wrapping_add(1);
                    self.notify_waiting = false;
                    self.notify_released = false;
                    saw_osc_status = true;
                }
                modes::Event::OscNotify(notif) => {
                    self.last_notification = Some(notif);
                    self.notify_seq = self.notify_seq.wrapping_add(1);
                    saw_notify = true;
                }
                modes::Event::Reset => {
                    if self.osc_status.is_some() {
                        self.osc_status = None;
                        self.osc_seq = self.osc_seq.wrapping_add(1);
                    }
                    if self.notify_waiting {
                        self.notify_released = true;
                    }
                    self.notify_waiting = false;
                }
            }
            i += 1;
        }
        self.parser.process(&bytes[start..]);
        if !self.parser.screen().alternate_screen() {
            self.normal = None;
        }
        if !bytes.is_empty() && !saw_notify && !saw_osc_status && self.notify_waiting {
            self.notify_waiting = false;
            self.notify_released = true;
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        self.parser.screen_mut().set_size(rows, cols);
        if let Some(normal) = &mut self.normal {
            normal.set_size(rows, cols);
        }
        self.modes.resize(rows);
    }
}

struct ScreenState {
    emu: Emulator,
    last_output: Option<Instant>,
    exited: Option<ExitInfo>,
    /// Replies to queries sent while clients were attached, and since when:
    /// answered here after [`QUERY_GRACE`] unless a client answers first.
    unanswered: Option<(Instant, Vec<u8>)>,
    osc_reported_seq: u64,
    notify_reported_seq: u64,
}

pub struct Terminal {
    pub session_id: String,
    screen: Mutex<ScreenState>,
    tx: broadcast::Sender<TermEvent>,
    input: std::sync::mpsc::Sender<Vec<u8>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    tree: ProcessTree,
    stop_requested: AtomicBool,
    detach_on_exit: AtomicBool,
    /// Set once the process tree is gone for good: a reader still blocked on
    /// output (a process outside the tree holds the PTY open) gives up.
    #[cfg_attr(not(unix), allow(dead_code))]
    abandon_reader: AtomicBool,
}

impl Terminal {
    /// Spawn `req` in a new PTY. `on_exit` runs on the waiter thread once the
    /// child has exited and its final output has been broadcast; it gets the
    /// terminal so a registry can tell it apart from a later one.
    pub fn spawn(
        session_id: &str,
        req: SpawnRequest,
        on_exit: impl FnOnce(&Arc<Terminal>, ExitInfo) + Send + 'static,
    ) -> anyhow::Result<Arc<Terminal>> {
        let size = PtySize {
            rows: req.rows,
            cols: req.cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = native_pty_system().openpty(size).context("open pty")?;
        let mut cmd = CommandBuilder::new(&req.program);
        cmd.args(&req.args);
        cmd.cwd(&req.cwd);
        for k in &req.env_remove {
            cmd.env_remove(k);
        }
        for (k, v) in &req.env {
            cmd.env(k, v);
        }
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("spawn {}", req.program.to_string_lossy()))?;
        // Only the child may hold the slave side, or EOF never arrives on unix.
        drop(pair.slave);
        let tree = process_tree(child.as_ref());
        let killer = child.clone_killer();
        let mut reader = PtyReader::new(pair.master.as_ref())?;
        let mut writer = pair.master.take_writer().context("pty writer")?;

        let (tx, _) = broadcast::channel(1024);
        let (input, input_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let term = Arc::new(Terminal {
            session_id: session_id.to_string(),
            screen: Mutex::new(ScreenState {
                emu: Emulator::new(req.rows, req.cols, SCROLLBACK),
                last_output: None,
                exited: None,
                unanswered: None,
                osc_reported_seq: 0,
                notify_reported_seq: 0,
            }),
            tx,
            input,
            master: Mutex::new(Some(pair.master)),
            killer: Mutex::new(killer),
            tree,
            stop_requested: AtomicBool::new(false),
            detach_on_exit: AtomicBool::new(false),
            abandon_reader: AtomicBool::new(false),
        });

        let sid = session_id.to_string();
        std::thread::Builder::new()
            .name(format!("pty-write-{sid}"))
            .spawn(move || {
                // Ends when every sender (held by the Terminal) is dropped.
                while let Ok(bytes) = input_rx.recv() {
                    if let Err(e) = writer.write_all(&bytes).and_then(|()| writer.flush()) {
                        tracing::debug!(session = %sid, error = %e, "pty write failed; input closed");
                        break;
                    }
                }
            })
            .context("spawn pty writer thread")?;

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let t = term.clone();
        std::thread::Builder::new()
            .name(format!("pty-read-{session_id}"))
            .spawn(move || {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match reader.read(&mut buf, &t.abandon_reader) {
                        Ok(0) => break,
                        Ok(n) => t.on_output(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            // EIO on unix / broken pipe on Windows once the PTY closes.
                            tracing::debug!(session = %t.session_id, error = %e, "pty read ended");
                            break;
                        }
                    }
                }
                // The waiter may already have given up; nothing to report then.
                let _ = done_tx.send(());
            })
            .context("spawn pty reader thread")?;

        let t = term.clone();
        std::thread::Builder::new()
            .name(format!("pty-wait-{session_id}"))
            .spawn(move || {
                let code = match child.wait() {
                    // NTSTATUS-style Windows codes wrap to negative i32 on purpose.
                    Ok(st) => st.exit_code() as i32,
                    Err(e) => {
                        tracing::warn!(session = %t.session_id, error = %e, "waiting for session process failed");
                        -1
                    }
                };
                // Closing the master ends the reader (ClosePseudoConsole on
                // Windows). Take it under the lock but close it outside: the
                // close waits for the reader to drain output, and the reader
                // needs the screen lock.
                let master = lock(&t.master).take();
                drop(master);
                if done_rx.recv_timeout(Duration::from_secs(2)).is_err() {
                    tracing::debug!(session = %t.session_id, "pty output still open after exit (orphaned children)");
                }
                // Reap anything the agent left running in its tree, like a
                // terminal hangup; unix escalates to SIGKILL after the grace.
                t.tree.terminate();
                t.reap_in_background();
                let info = if t.detach_on_exit.load(Ordering::SeqCst) {
                    ExitInfo {
                        code: Some(code),
                        status: SessionStatus::Detached,
                        stopped_by_user: false,
                    }
                } else if t.stop_requested.load(Ordering::SeqCst) {
                    // The code only says how the tree was killed (on Windows
                    // TerminateJobObject's 1); the user's intent is the result.
                    ExitInfo {
                        code: None,
                        status: SessionStatus::Completed,
                        stopped_by_user: true,
                    }
                } else {
                    ExitInfo {
                        code: Some(code),
                        status: exit_status(code),
                        stopped_by_user: false,
                    }
                };
                {
                    let mut s = lock(&t.screen);
                    s.exited = Some(info);
                    // No subscribers is fine.
                    let _ = t.tx.send(TermEvent::Exit(info));
                }
                on_exit(&t, info);
            })
            .context("spawn pty waiter thread")?;

        Ok(term)
    }

    fn on_output(&self, bytes: &[u8]) {
        let mut s = lock(&self.screen);
        s.emu.feed(bytes);
        s.last_output = Some(Instant::now());
        let replies = std::mem::take(&mut s.emu.parser.callbacks_mut().replies);
        // Attached clients (xterm.js) answer queries themselves; if none
        // does, `answer_stale_queries` does.
        if !replies.is_empty() {
            if self.tx.receiver_count() == 0 {
                self.write(replies);
            } else {
                let now = Instant::now();
                s.unanswered
                    .get_or_insert_with(|| (now, Vec::new()))
                    .1
                    .extend(replies);
            }
        }
        let _ = self.tx.send(TermEvent::Data(Bytes::copy_from_slice(bytes)));
    }

    /// Snapshot of the current state plus a receiver for everything after it.
    /// Taken under the screen lock, so no output is lost or duplicated.
    pub fn attach(&self) -> (Snapshot, broadcast::Receiver<TermEvent>, Option<ExitInfo>) {
        let mut s = lock(&self.screen);
        let snap = snapshot(&mut s.emu);
        (snap, self.tx.subscribe(), s.exited)
    }

    /// Input from an attached client. A terminal reply in it means clients
    /// answer queries: pending ones are left to them. Passive terminal reports
    /// (focus and mouse events) and query replies never clear notification
    /// state; real user input clears any notification-driven wait state.
    pub fn client_input(&self, bytes: Vec<u8>) {
        let query_reply = is_query_reply(&bytes);
        let passive_report = !query_reply && is_passive_report(&bytes);
        if query_reply || (!passive_report && !bytes.is_empty()) {
            let mut s = lock(&self.screen);
            if query_reply {
                s.unanswered = None;
            } else {
                if s.emu.notify_waiting {
                    s.emu.notify_waiting = false;
                    s.emu.notify_released = true;
                }
                s.notify_reported_seq = s.emu.notify_seq;
            }
        }
        self.write(bytes);
    }

    /// Answer queries no attached client answered within [`QUERY_GRACE`]
    /// (called from the status tick).
    pub fn answer_stale_queries(&self, now: Instant) {
        let stale = {
            let mut s = lock(&self.screen);
            match &s.unanswered {
                Some((since, _)) if now.duration_since(*since) >= QUERY_GRACE => {
                    s.unanswered.take()
                }
                _ => None,
            }
        };
        if let Some((_, replies)) = stale {
            tracing::debug!(session = %self.session_id, "answering terminal queries no client answered");
            self.write(replies);
        }
    }

    pub fn write(&self, bytes: Vec<u8>) {
        if self.input.send(bytes).is_err() {
            tracing::debug!(session = %self.session_id, "input dropped: pty writer closed");
        }
    }

    /// Resize the PTY and screen; `by` identifies the requesting client so
    /// the broadcast is not echoed back to it.
    pub fn resize(&self, cols: u16, rows: u16, by: u64) -> anyhow::Result<()> {
        if !(1..=1000).contains(&cols) || !(1..=1000).contains(&rows) {
            anyhow::bail!("terminal size must be 1-1000 columns and rows");
        }
        // Lock order is `master` then `screen`, and `screen` is never held
        // while the PTY resizes: ResizePseudoConsole can wait for the reader,
        // which needs `screen`. Holding `master` throughout keeps concurrent
        // resizes from interleaving PTY and parser sizes.
        let master = lock(&self.master);
        if lock(&self.screen).emu.parser.screen().size() == (rows, cols) {
            return Ok(());
        }
        if let Some(m) = master.as_ref() {
            m.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("resize pty")?;
        }
        lock(&self.screen).emu.resize(rows, cols);
        let _ = self.tx.send(TermEvent::Resize { cols, rows, by });
        Ok(())
    }

    /// Stop the session: terminate the whole process tree.
    pub fn kill(self: &Arc<Self>) {
        self.stop_requested.store(true, Ordering::SeqCst);
        self.kill_tree();
    }

    /// Kill for daemon shutdown: the session will be reported as `detached`.
    pub fn kill_for_shutdown(self: &Arc<Self>) {
        self.detach_on_exit.store(true, Ordering::SeqCst);
        self.kill_tree();
    }

    fn kill_tree(self: &Arc<Self>) {
        if !self.tree.terminate()
            && let Err(e) = lock(&self.killer).kill()
        {
            tracing::warn!(session = %self.session_id, error = %e, "kill failed");
        }
        if cfg!(unix) {
            // SIGHUP first; SIGKILL the whole group if anything in it ignores
            // it, whether or not the leader has exited by then.
            let t = self.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("pty-kill-{}", self.session_id))
                .spawn(move || {
                    t.tree.escalate(KILL_GRACE);
                    if !t.has_exited()
                        && let Err(e) = lock(&t.killer).kill()
                    {
                        tracing::debug!(session = %t.session_id, error = %e, "kill after grace failed");
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(session = %self.session_id, error = %e, "cannot start kill escalation; killing now");
                self.tree.force_kill();
            }
        }
    }

    /// After the process exited: SIGKILL group members that outlived the
    /// hangup once the grace is over, then release a reader that processes
    /// outside the group still hold open (unix; the Windows job is gone).
    fn reap_in_background(self: &Arc<Self>) {
        if !cfg!(unix) {
            return;
        }
        let t = self.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("pty-reap-{}", self.session_id))
            .spawn(move || {
                t.tree.escalate(KILL_GRACE);
                std::thread::sleep(READER_LINGER);
                t.abandon_reader.store(true, Ordering::SeqCst);
            });
        if let Err(e) = spawned {
            tracing::warn!(session = %self.session_id, error = %e, "cannot start reaper; killing the group now");
            self.tree.force_kill();
            self.abandon_reader.store(true, Ordering::SeqCst);
        }
    }

    pub fn has_exited(&self) -> bool {
        lock(&self.screen).exited.is_some()
    }

    pub fn last_output(&self) -> Option<Instant> {
        lock(&self.screen).last_output
    }

    pub fn bracketed_paste(&self) -> bool {
        lock(&self.screen).emu.parser.screen().bracketed_paste()
    }

    /// Output heuristic of §7: `starting` before any output, `working` with
    /// output in the last 2 s, else `idle`.
    pub fn activity_status(&self, now: Instant) -> SessionStatus {
        match self.last_output() {
            None => SessionStatus::Starting,
            Some(t) if now.duration_since(t) < ACTIVE_WINDOW => SessionStatus::Working,
            Some(_) => SessionStatus::Idle,
        }
    }

    /// Atomic single-lock snapshot of exit, activity heuristic, OSC 7501
    /// status, and notification attention state.
    pub fn status_snapshot(&self, now: Instant) -> TermStatusSnapshot {
        let mut s = lock(&self.screen);
        let activity = match s.last_output {
            None => SessionStatus::Starting,
            Some(t) if now.duration_since(t) < ACTIVE_WINDOW => SessionStatus::Working,
            Some(_) => SessionStatus::Idle,
        };
        let osc_changed = s.emu.osc_seq != s.osc_reported_seq;
        s.osc_reported_seq = s.emu.osc_seq;
        let notify_pending = s.emu.notify_seq != s.notify_reported_seq;
        s.notify_reported_seq = s.emu.notify_seq;
        let notify_released = std::mem::take(&mut s.emu.notify_released);
        TermStatusSnapshot {
            exited: s.exited.is_some(),
            activity,
            osc_status: s.emu.osc_status,
            osc_changed,
            notify_pending,
            notify_waiting: s.emu.notify_waiting,
            notify_released,
            last_notification: s.emu.last_notification.clone(),
        }
    }

    /// Mark that the session entered `Waiting` due to a terminal notification
    /// (as opposed to an external hook), so later user input or output may
    /// release it back to heuristic status.
    pub fn arm_notify_wait(&self) {
        let mut s = lock(&self.screen);
        if s.emu.osc_status.is_none() {
            s.emu.notify_waiting = true;
            s.emu.notify_released = false;
        }
    }

    /// True while `Waiting` was armed by a terminal notification rather than
    /// an external hook or OSC 7501 `blocked`.
    pub fn is_notify_waiting(&self) -> bool {
        let s = lock(&self.screen);
        s.emu.notify_waiting && s.emu.osc_status.is_none()
    }

    /// Clear any notification-armed wait (e.g., when an authoritative hook
    /// takes ownership of `Waiting` or an API prompt answers the notification).
    pub fn disarm_notify_wait(&self) {
        let mut s = lock(&self.screen);
        s.emu.notify_waiting = false;
        s.emu.notify_released = false;
    }

    pub fn osc_status(&self) -> Option<OscStatus> {
        lock(&self.screen).emu.osc_status
    }

    pub fn last_notification(&self) -> Option<OscNotification> {
        lock(&self.screen).emu.last_notification.clone()
    }

    #[cfg(test)]
    pub(crate) fn new_dummy_for_test(session_id: &str) -> Arc<Self> {
        let (tx, _) = broadcast::channel(64);
        let (input, _rx) = std::sync::mpsc::channel::<Vec<u8>>();
        Arc::new(Terminal {
            session_id: session_id.to_string(),
            screen: Mutex::new(ScreenState {
                emu: Emulator::new(24, 80, SCROLLBACK),
                last_output: None,
                exited: None,
                unanswered: None,
                osc_reported_seq: 0,
                notify_reported_seq: 0,
            }),
            tx,
            input,
            master: Mutex::new(None),
            killer: Mutex::new(Box::new(DummyKiller)),
            tree: ProcessTree::none(),
            stop_requested: AtomicBool::new(false),
            detach_on_exit: AtomicBool::new(false),
            abandon_reader: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub(crate) fn feed_output(&self, bytes: &[u8]) {
        self.on_output(bytes);
    }

    #[cfg(test)]
    pub(crate) fn set_last_output(&self, t: Option<Instant>) {
        lock(&self.screen).last_output = t;
    }

    /// Plain-text screen contents (tests and diagnostics).
    pub fn screen_text(&self) -> String {
        lock(&self.screen).emu.parser.screen().contents()
    }
}

/// vt100 ignores `CSI 3 J` (erase saved lines), which TUIs such as Claude
/// Code send before redrawing their whole history; xterm.js does clear its
/// scrollback then, so without this a reattach would show the history twice.
/// The screen is rebuilt without scrollback.
fn clear_scrollback(parser: &mut vt100::Parser<Callbacks>) {
    // The scrollback belongs to the normal screen, hidden behind the
    // alternate one: an alternate-screen app has none to clear.
    if parser.screen().alternate_screen() {
        return;
    }
    let (rows, cols) = parser.screen().size();
    let mut state = parser.screen().state_formatted();
    state.extend(parser.screen().attributes_formatted());
    let callbacks = std::mem::take(parser.callbacks_mut());
    let mut fresh = vt100::Parser::new_with_callbacks(rows, cols, SCROLLBACK, callbacks);
    fresh.process(&state);
    *parser = fresh;
}

/// A cursor position report, device status, device attributes or kitty
/// keyboard reply (`ESC [ ... R`, `ESC [ ... n`, `ESC [ ? ... c`,
/// `ESC [ ? flags u`) as xterm.js sends them.
fn is_query_reply(bytes: &[u8]) -> bool {
    bytes.windows(2).enumerate().any(|(i, w)| {
        w == b"[" && {
            let rest = &bytes[i + 2..];
            let params = rest
                .iter()
                .take_while(|b| b.is_ascii_digit() || matches!(b, b';' | b'?' | b'>'))
                .count();
            params > 0
                && match rest.get(params) {
                    Some(b'R' | b'n' | b'c') => true,
                    // Kitty key events end in `u` too, but never start with `?`.
                    Some(b'u') => rest.first() == Some(&b'?'),
                    _ => false,
                }
        }
    })
}

/// Focus reports (`ESC [ I`, `ESC [ O`), SGR mouse reports
/// (`ESC [ < ... M` / `m`), and X10/legacy mouse reports (`ESC [ M <3 bytes>`)
/// emitted by xterm.js without real user keyboard input.
fn is_passive_report(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        if rest.starts_with(b"\x1b[I") || rest.starts_with(b"\x1b[O") {
            i += 3;
        } else if rest.starts_with(b"\x1b[<") {
            let body = &rest[3..];
            let mut saw_digit = false;
            let params = body
                .iter()
                .take_while(|&&b| {
                    if b.is_ascii_digit() {
                        saw_digit = true;
                        true
                    } else {
                        b == b';'
                    }
                })
                .count();
            if saw_digit && matches!(body.get(params), Some(b'M' | b'm')) {
                i += 3 + params + 1;
            } else {
                return false;
            }
        } else if rest.starts_with(b"\x1b[M") && rest.len() >= 6 {
            i += 6;
        } else {
            return false;
        }
    }
    true
}

#[cfg(test)]
#[derive(Debug)]
struct DummyKiller;

#[cfg(test)]
impl ChildKiller for DummyKiller {
    fn kill(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(DummyKiller)
    }
}

/// Bytes that make a fresh terminal look like `emu`'s: reset, the normal
/// screen (scrollback lines, the visible screen with attributes and cursor),
/// the alternate screen on top when a program shows it, every input and
/// terminal mode, and the title.
fn snapshot(emu: &mut Emulator) -> Snapshot {
    snapshot_within(emu, SNAPSHOT_SCROLLBACK_BYTES)
}

/// [`snapshot`] replaying at most `budget` bytes of scrollback (newest lines).
fn snapshot_within(emu: &mut Emulator, budget: usize) -> Snapshot {
    let (rows, cols) = emu.parser.screen().size();
    let mut out: Vec<u8> = b"\x1bc".to_vec();
    if emu.parser.screen().alternate_screen() {
        if let Some(normal) = &mut emu.normal {
            write_body(normal, budget, &mut out);
        }
        out.extend(emu.modes.kitty(modes::Screen::Normal));
        // Saves the normal screen's cursor, restored when the program leaves.
        out.extend(b"\x1b[?1049h");
        out.extend(emu.parser.screen().contents_formatted());
        out.extend(emu.modes.kitty(modes::Screen::Alternate));
    } else {
        write_body(emu.parser.screen_mut(), budget, &mut out);
        out.extend(emu.modes.kitty(modes::Screen::Normal));
    }
    out.extend(emu.parser.screen().input_mode_formatted());
    out.extend(emu.modes.replay(emu.parser.screen().cursor_position()));
    if let Some(title) = &emu.parser.callbacks().title {
        out.extend(format!("\x1b]0;{title}\x07").as_bytes());
    }
    Snapshot {
        cols,
        rows,
        data: String::from_utf8_lossy(&out).into_owned(),
    }
}

/// The active screen as plain lines, oldest scrollback first (at most
/// `budget` bytes of it, newest lines), then the visible screen redrawn
/// exactly (cleared first) with attributes and cursor: the client's own
/// scrollback then holds the history.
fn write_body(screen: &mut vt100::Screen, budget: usize, out: &mut Vec<u8>) {
    let (rows, cols) = screen.size();
    screen.set_scrollback(usize::MAX);
    let mut offset = screen.scrollback();
    let mut lines: Vec<Vec<u8>> = Vec::with_capacity(offset + usize::from(rows));
    while offset > 0 {
        screen.set_scrollback(offset);
        let take = offset.min(usize::from(rows));
        lines.extend(screen.rows_formatted(0, cols).take(take));
        offset -= take;
    }
    screen.set_scrollback(0);
    // Beyond the budget the oldest lines go (a snapshot is one frame).
    let mut size: usize = lines.iter().map(|l| l.len() + 5).sum();
    let mut skip = 0;
    while size > budget && skip < lines.len() {
        size -= lines[skip].len() + 5;
        skip += 1;
    }
    lines.drain(..skip);
    if !lines.is_empty() {
        lines.extend(screen.rows_formatted(0, cols));
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                out.extend(b"\r\n");
            }
            out.extend(line);
            out.extend(b"\x1b[m");
        }
    }
    out.extend(screen.contents_formatted());
}

/// The ConPTY this machine's terminals run in, sent with every snapshot so
/// the client's emulator wraps, reflows and resizes the way ConPTY repaints
/// (as VS Code sets xterm.js `windowsPty`). `None` off Windows.
pub fn windows_pty() -> Option<WindowsPty> {
    #[cfg(windows)]
    {
        static PTY: std::sync::OnceLock<Option<WindowsPty>> = std::sync::OnceLock::new();
        *PTY.get_or_init(|| {
            // portable-pty loads `conpty.dll` by name, which Windows finds
            // next to the executable first (the release bundles one there).
            let bundled_conpty = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("conpty.dll").is_file()))
                .unwrap_or(false);
            match windows_build_number() {
                Some(build_number) => Some(WindowsPty {
                    build_number,
                    bundled_conpty,
                }),
                None => {
                    tracing::warn!(
                        "cannot read the Windows build number; terminals wrap like xterm"
                    );
                    None
                }
            }
        })
    }
    #[cfg(not(windows))]
    None
}

/// `CurrentBuildNumber` from the registry (`GetVersionEx` lies to programs
/// without a compatibility manifest).
#[cfg(windows)]
#[allow(unsafe_code)]
fn windows_build_number() -> Option<u32> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let key: Vec<u16> = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\0"
        .encode_utf16()
        .collect();
    let value: Vec<u16> = "CurrentBuildNumber\0".encode_utf16().collect();
    let mut buf = [0u16; 32];
    let mut len = u32::try_from(std::mem::size_of_val(&buf)).ok()?;
    // SAFETY: `key` and `value` are NUL-terminated UTF-16 strings that
    // outlive the call; `buf` is writable for `len` bytes, and `len` is
    // updated to the bytes written (including the terminating NUL).
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    let chars = (len as usize / 2).saturating_sub(1).min(buf.len());
    String::from_utf16(&buf[..chars]).ok()?.trim().parse().ok()
}

/// The session's whole process tree (§6); without one, Stop kills only the
/// main process.
fn process_tree(child: &(dyn portable_pty::Child + Send + Sync)) -> ProcessTree {
    #[cfg(windows)]
    let tree = child
        .as_raw_handle()
        .map_or_else(ProcessTree::none, ProcessTree::for_process_handle);
    #[cfg(unix)]
    let tree = child
        .process_id()
        .map_or_else(ProcessTree::none, ProcessTree::for_process_group);
    tree
}

enum Slot {
    /// A launch or resume reserved the id and is spawning its process.
    Pending,
    Live(Arc<Terminal>),
}

type Slots = Arc<Mutex<HashMap<String, Slot>>>;

/// Live terminals by session id. An id is reserved before its process is
/// spawned, so concurrent resumes can never start two agents for one
/// session, and an exiting terminal only ever removes its own entry.
#[derive(Default)]
pub struct Registry {
    terms: Slots,
}

/// A reserved id, held until [`Reservation::fill`]; dropping it unfilled
/// (the spawn failed) frees the id again.
pub struct Reservation {
    terms: Slots,
    id: String,
    filled: bool,
}

impl Reservation {
    pub fn fill(mut self, t: Arc<Terminal>) {
        lock(&self.terms).insert(self.id.clone(), Slot::Live(t));
        self.filled = true;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.filled {
            let mut terms = lock(&self.terms);
            if matches!(terms.get(&self.id), Some(Slot::Pending)) {
                terms.remove(&self.id);
            }
        }
    }
}

impl Registry {
    /// Reserve `session_id`; `None` while it is live or being started.
    pub fn reserve(&self, session_id: &str) -> Option<Reservation> {
        let mut terms = lock(&self.terms);
        if terms.contains_key(session_id) {
            return None;
        }
        terms.insert(session_id.to_string(), Slot::Pending);
        Some(Reservation {
            terms: self.terms.clone(),
            id: session_id.to_string(),
            filled: false,
        })
    }

    pub fn get(&self, session_id: &str) -> Option<Arc<Terminal>> {
        match lock(&self.terms).get(session_id) {
            Some(Slot::Live(t)) => Some(t.clone()),
            _ => None,
        }
    }

    /// Remove `t`, but only while the entry is still `t` and not a newer
    /// terminal of the same session.
    pub fn remove(&self, t: &Arc<Terminal>) -> bool {
        let mut terms = lock(&self.terms);
        let ours = matches!(terms.get(&t.session_id), Some(Slot::Live(x)) if Arc::ptr_eq(x, t));
        if ours {
            terms.remove(&t.session_id);
        }
        ours
    }

    pub fn all(&self) -> Vec<Arc<Terminal>> {
        lock(&self.terms)
            .values()
            .filter_map(|s| match s {
                Slot::Live(t) => Some(t.clone()),
                Slot::Pending => None,
            })
            .collect()
    }

    /// No live terminal and no launch in progress.
    pub fn is_empty(&self) -> bool {
        lock(&self.terms).is_empty()
    }
}

/// PTY output reader. On unix it owns a duplicate of the master fd and
/// polls it, so it can give up (`abandon`) when a process outside the
/// session's group keeps the PTY open forever; a plain blocking read would
/// leak the thread. Windows reads end when ClosePseudoConsole runs.
struct PtyReader {
    #[cfg(unix)]
    file: std::fs::File,
    #[cfg(not(unix))]
    inner: Box<dyn Read + Send>,
}

impl PtyReader {
    #[cfg(not(unix))]
    fn new(master: &(dyn MasterPty + Send)) -> anyhow::Result<Self> {
        Ok(Self {
            inner: master.try_clone_reader().context("pty reader")?,
        })
    }

    #[cfg(not(unix))]
    fn read(&mut self, buf: &mut [u8], _abandon: &AtomicBool) -> std::io::Result<usize> {
        self.inner.read(buf)
    }

    #[cfg(unix)]
    fn new(master: &(dyn MasterPty + Send)) -> anyhow::Result<Self> {
        let fd = master.as_raw_fd().context("pty master has no fd")?;
        Ok(Self {
            file: unix_fd::dup(fd).context("pty reader")?,
        })
    }

    #[cfg(unix)]
    fn read(&mut self, buf: &mut [u8], abandon: &AtomicBool) -> std::io::Result<usize> {
        loop {
            if unix_fd::readable(&self.file, 200)? {
                return self.file.read(buf);
            }
            if abandon.load(Ordering::SeqCst) {
                return Ok(0);
            }
        }
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
mod unix_fd {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

    /// A new close-on-exec descriptor for the same open file.
    pub fn dup(fd: RawFd) -> std::io::Result<std::fs::File> {
        // SAFETY: fcntl(F_DUPFD_CLOEXEC) only reads `fd`, which the caller's
        // live MasterPty owns; an invalid fd yields EBADF.
        let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if new < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `new` is a fresh descriptor nothing else owns.
        Ok(std::fs::File::from(unsafe { OwnedFd::from_raw_fd(new) }))
    }

    /// Whether `f` has input (or a hangup or error to report) within `timeout_ms`.
    pub fn readable(f: &std::fs::File, timeout_ms: i32) -> std::io::Result<bool> {
        let mut p = libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `p` is one valid pollfd for a descriptor `f` keeps open.
        let n = unsafe { libc::poll(&raw mut p, 1, timeout_ms) };
        if n > 0 {
            return Ok(true);
        }
        if n == 0 {
            return Ok(false);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_shutdown_exit_is_interrupted_not_failed() {
        assert_eq!(exit_status(0), SessionStatus::Completed);
        assert_eq!(exit_status(1), SessionStatus::Failed);
        assert_eq!(exit_status(-1), SessionStatus::Failed);
        let shutdown = exit_status(1_073_807_364);
        if cfg!(windows) {
            assert_eq!(shutdown, SessionStatus::Detached);
        } else {
            assert_eq!(shutdown, SessionStatus::Failed);
        }
    }

    #[test]
    fn snapshot_reproduces_scrollback_screen_and_title() {
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        for i in 0..10 {
            p.feed(format!("line {i}\r\n").as_bytes());
        }
        p.feed(b"\x1b]0;my title\x07\x1b[31mred\x1b[m");
        let snap = snapshot(&mut p);
        assert_eq!((snap.cols, snap.rows), (20, 4));

        let mut client = vt100::Parser::new_with_callbacks(4, 20, SCROLLBACK, Callbacks::default());
        client.process(snap.data.as_bytes());
        assert_eq!(client.screen().contents(), p.parser.screen().contents());
        assert_eq!(
            client.screen().cursor_position(),
            p.parser.screen().cursor_position()
        );
        assert_eq!(client.callbacks().title.as_deref(), Some("my title"));
        client.screen_mut().set_scrollback(usize::MAX);
        assert_eq!(
            client.screen().scrollback(),
            p.parser.screen_mut().tap_scrollback()
        );
        assert!(client.screen().contents().contains("line 0"));
    }

    trait TapScrollback {
        fn tap_scrollback(&mut self) -> usize;
    }
    impl TapScrollback for vt100::Screen {
        fn tap_scrollback(&mut self) -> usize {
            self.set_scrollback(usize::MAX);
            let n = self.scrollback();
            self.set_scrollback(0);
            n
        }
    }

    /// Every line a terminal holds, oldest first: scrollback then screen.
    fn history<C: vt100::Callbacks>(p: &mut vt100::Parser<C>) -> Vec<String> {
        let (rows, cols) = p.screen().size();
        p.screen_mut().set_scrollback(usize::MAX);
        let mut offset = p.screen().scrollback();
        let mut out = Vec::new();
        while offset > 0 {
            p.screen_mut().set_scrollback(offset);
            let take = offset.min(usize::from(rows));
            out.extend(p.screen().rows(0, cols).take(take));
            offset -= take;
        }
        p.screen_mut().set_scrollback(0);
        out.extend(p.screen().rows(0, cols));
        out
    }

    fn client_of(snap: &Snapshot) -> vt100::Parser {
        let mut client = vt100::Parser::new(snap.rows, snap.cols, SCROLLBACK);
        client.process(snap.data.as_bytes());
        client
    }

    // A client attaching (e.g. the next morning) gets the full 10 000 lines
    // of scrollback, not just the screen, so scrolling up shows everything
    // the terminal still holds.
    #[test]
    fn reattach_restores_the_whole_scrollback() {
        let mut p = Emulator::new(24, 80, SCROLLBACK);
        for i in 0..12_000 {
            p.feed(format!("\x1b[3{}mline {i}\x1b[m\r\n", i % 7).as_bytes());
        }
        p.feed(b"$ ");
        let want = history(&mut p.parser);
        assert_eq!(want.len(), SCROLLBACK + 24);
        assert_eq!(want[0], "line 1977");
        let snap = snapshot(&mut p);
        let mut client = client_of(&snap);
        assert_eq!(history(&mut client), want);
        assert_eq!(
            client.screen().cursor_position(),
            p.parser.screen().cursor_position()
        );
        // Colors survive too.
        client.screen_mut().set_scrollback(SCROLLBACK);
        assert_eq!(
            client.screen().cell(0, 0).unwrap().fgcolor(),
            vt100::Color::Idx((1977 % 7) as u8)
        );
    }

    // Beyond the byte budget the oldest lines are left out; the screen is
    // still exact.
    #[test]
    fn snapshot_budget_keeps_the_newest_lines() {
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        for i in 0..100 {
            p.feed(format!("line {i}\r\n").as_bytes());
        }
        let snap = snapshot_within(&mut p, 200);
        let mut client = client_of(&snap);
        let got = history(&mut client);
        assert!(got.len() < 40, "{}", got.len());
        assert_eq!(client.screen().contents(), p.parser.screen().contents());
        assert!(got.contains(&"line 95".to_string()));
        assert!(!got.contains(&"line 10".to_string()));
    }

    // `CSI 3 J` clears the scrollback like xterm.js does, so a TUI that
    // redraws its history (Claude Code) does not show it twice on reattach.
    #[test]
    fn erase_saved_lines_clears_the_scrollback() {
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        for i in 0..10 {
            p.feed(format!("old {i}\r\n").as_bytes());
        }
        p.feed(b"\x1b]0;t\x07\x1b[2J\x1b[3J\x1b[H\x1b[1mnew 0\r\nnew 1\r\nnew 2\r\nnew 3\r\nnew 4");
        let lines = history(&mut p.parser);
        assert!(!lines.iter().any(|l| l.starts_with("old")), "{lines:?}");
        assert_eq!(lines[0], "new 0");
        assert!(p.parser.screen().bold(), "attributes survive the rebuild");
        assert_eq!(p.parser.callbacks().title.as_deref(), Some("t"));
        let mut client = client_of(&snapshot(&mut p));
        assert_eq!(history(&mut client), lines);

        // Inside the alternate screen it touches nothing.
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        for i in 0..10 {
            p.feed(format!("old {i}\r\n").as_bytes());
        }
        p.feed(b"\x1b[?1049h\x1b[3Jtui\x1b[?1049l");
        assert!(history(&mut p.parser).iter().any(|l| l == "old 0"));
    }

    #[test]
    fn alternate_screen_snapshot() {
        let mut p = Emulator::new(4, 20, SCROLLBACK);
        p.feed(b"shell$ \x1b[?1049h\x1b[2;3Htui");
        let snap = snapshot(&mut p);
        let mut client = vt100::Parser::new(4, 20, 0);
        client.process(snap.data.as_bytes());
        assert!(client.screen().alternate_screen());
        assert_eq!(client.screen().contents(), p.parser.screen().contents());
    }

    #[test]
    fn query_replies_are_recognized() {
        for reply in [&b"[12;40R"[..], b"[?1;2c", b"[0n", b"ab[>0;276;0c"] {
            assert!(is_query_reply(reply), "{reply:?}");
        }
        for other in [&b"[A"[..], b"[c", b"hello", b"[2~", b"["] {
            assert!(!is_query_reply(other), "{other:?}");
        }
        // Kitty keyboard: the query reply, not a key event (Ctrl+A).
        assert!(is_query_reply(b"\x1b[?1u"));
        assert!(!is_query_reply(b"\x1b[97;5u"));
    }

    // A client that is attached but never answers (a laptop that went to
    // sleep before its connection timed out) must not leave the agent
    // waiting: the daemon answers after the grace period.
    #[test]
    fn queries_no_client_answers_are_answered_after_a_grace() {
        let (program, args): (&str, &[&str]) = if cfg!(windows) {
            ("cmd.exe", &["/d", "/q", "/k"])
        } else {
            ("/bin/sh", &["-i"])
        };
        let term = Terminal::spawn(
            "t-query",
            SpawnRequest {
                program: program.into(),
                args: args.iter().map(Into::into).collect(),
                cwd: std::env::temp_dir(),
                env: Vec::new(),
                env_remove: Vec::new(),
                cols: 80,
                rows: 24,
            },
            |_, _| {},
        )
        .unwrap();
        let (_snap, _rx, _) = term.attach();
        term.on_output(b"[6n");
        let since = lock(&term.screen).unanswered.as_ref().map(|u| u.0);
        let since = since.expect("held for the attached client");
        term.answer_stale_queries(since + Duration::from_millis(100));
        assert!(
            lock(&term.screen).unanswered.is_some(),
            "answered too early"
        );
        term.answer_stale_queries(since + QUERY_GRACE);
        assert!(lock(&term.screen).unanswered.is_none());
        // A client that answers takes over.
        term.on_output(b"[c");
        term.client_input(b"[?1;2c".to_vec());
        assert!(lock(&term.screen).unanswered.is_none());
        term.kill();
    }

    #[test]
    fn terminal_queries_are_answered() {
        let mut p = Emulator::new(10, 20, 0);
        p.feed(b"ab\x1b[6n\x1b[c\x1b[5n");
        assert_eq!(p.parser.callbacks().replies, b"\x1b[1;3R\x1b[?1;2c\x1b[0n");
    }

    #[test]
    fn passive_reports_are_recognized_and_preserve_notify_state() {
        for report in [
            &b"\x1b[O"[..],
            b"\x1b[I",
            b"\x1b[<35;10;20M",
            b"\x1b[<0;1;1m",
            b"\x1b[M !!",
            b"\x1b[I\x1b[<35;10;20M",
        ] {
            assert!(is_passive_report(report), "{report:?}");
        }
        for real_input in [
            &b""[..],
            b"\r",
            b"hello",
            b"\x1b[A",
            b"\x1b[Ihello",
            b"\x1b[<M",
            b"\x1b[Mab",
        ] {
            assert!(!is_passive_report(real_input), "{real_input:?}");
        }

        // Switching tabs (focus out), focusing in, or moving the mouse must
        // neither consume a pending notification nor clear armed notify_waiting.
        let term = Terminal::new_dummy_for_test("t-passive");
        term.feed_output(b"\x1b]9;Needs approval\x07");
        term.client_input(b"\x1b[O".to_vec());
        term.client_input(b"\x1b[I".to_vec());
        term.client_input(b"\x1b[<35;10;20M".to_vec());
        let snap = term.status_snapshot(Instant::now());
        assert!(
            snap.notify_pending,
            "passive report must not consume notification"
        );

        term.arm_notify_wait();
        term.client_input(b"\x1b[O".to_vec());
        term.client_input(b"\x1b[I".to_vec());
        term.client_input(b"\x1b[<35;10;20M".to_vec());
        let snap = term.status_snapshot(Instant::now());
        assert!(
            snap.notify_waiting,
            "passive report must not clear notify_waiting"
        );
        assert!(!snap.notify_released);

        // Real user input still releases notify_waiting.
        term.client_input(b"\r".to_vec());
        let snap = term.status_snapshot(Instant::now());
        assert!(!snap.notify_waiting);
        assert!(snap.notify_released);
    }
}
