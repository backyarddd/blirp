//! `HarnessManager` and `LiveHarnessSession`: lifecycle supervisor for native
//! and headless-runtime agent sessions, bounded 4096-event ring buffer +
//! broadcast bus for `/api/sessions/:id/ws`, model switching (`SwitchCoordinator`),
//! prompt queueing/steering, session diffs, checkpoint revert, and one-shot
//! completion for `Summarizer::Native`.

pub mod native;
pub mod runtime;

use crate::catalog::{
    DEFAULT_OPENROUTER_BASE_URL, build_providers_overview_with_refresh,
    builtin_models_for_provider, capabilities_for_provider, is_native_provider, lookup_model,
};
use crate::compact::{self, CompactError};
use crate::diff::compute_diff_default;
use crate::engine::native::{
    NativeEngine, NativeTurnParams, SteeringMessage, build_handoff_markdown,
    render_project_memory_block,
};
use crate::engine::runtime::{RuntimeEngine, RuntimeTurnParams};
use crate::ir::{CanonicalMessage, CanonicalRole, ContentPart};
use crate::policy::{ApprovalGate, min_permission_mode, resolve_against_cwd};
use crate::providers::oauth::OAuthFlowStore;
use crate::providers::{self, ProviderError};
use crate::quota::QuotaTracker;
use crate::runtimes::classify_tool_category;
use crate::tools::fs::{ensure_safe_restore_target, revert_checkpoint};
use crate::tools::mcp::McpManager;
use crate::tools::{SubagentRequest, SubagentSpawner, ToolRegistry};
use blirp_core::config::Config;
use blirp_core::model::{
    ApprovalDecision, AttentionItem, BackgroundShell, BackgroundShellStatus,
    CrossModelReviewRequest, CrossModelReviewResponse, CustomCommandItem, DiffLineKind,
    EffortLevel, EngineKind, Event, EventKind, HarnessClientMessage, HarnessEvent,
    HarnessServerMessage, ModelPricing, ModelSpec, OutputStream, PermissionMode, PromptQueueMode,
    PromptSource, ProviderInfo, ProviderKind, ProviderQuota, ProvidersOverview,
    RevertCheckpointResponse, RewindRequest, RewindResponse, SequencedHarnessEvent, ServerEvent,
    Session, SessionDiff, SessionDiffFile, SessionMcpOverview, SessionOrigin, SessionStatus,
    StopReason, SwitchMode, ToolCategory,
};
use blirp_core::paths::Paths;
use blirp_core::redact::redact;
use blirp_core::secrets::{read_provider_secret, resolve_provider_secret};
use blirp_core::store::{SessionFilter, Store, StoreError, StoredTurn};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const RING_BUFFER_CAPACITY: usize = 4096;
const REPLAY_RING_CAPACITY: usize = 8192;
const BROADCAST_CAPACITY: usize = 2048;

/// Maximum nested subagent depth (`parent (0) -> child (1) -> grandchild (2)`).
pub const MAX_SUBAGENT_DEPTH: u32 = 2;

enum PersistCmd {
    Event(Box<SequencedHarnessEvent>),
    Flush(oneshot::Sender<()>),
}

fn persist_batch_sync(store: &Store, batch: Vec<PersistCmd>) {
    // Coalesce duplicate `seq` entries between flush barriers so rapid streaming
    // deltas only execute one SQLite upsert per batch.
    let mut pending: Vec<SequencedHarnessEvent> = Vec::new();
    let flush_pending = |pending: &mut Vec<SequencedHarnessEvent>| {
        for ev in pending.drain(..) {
            if let Err(e) = store.append_harness_event(&ev) {
                tracing::debug!(
                    session_id = %ev.session_id,
                    seq = ev.seq,
                    error = %e,
                    "failed to persist live harness event"
                );
            }
        }
    };

    for cmd in batch {
        match cmd {
            PersistCmd::Event(ev) => {
                let ev = *ev;
                if let Some(existing) = pending.iter_mut().find(|e| e.seq == ev.seq) {
                    *existing = ev;
                } else {
                    pending.push(ev);
                }
            }
            PersistCmd::Flush(tx) => {
                flush_pending(&mut pending);
                let _ = tx.send(());
            }
        }
    }
    flush_pending(&mut pending);
}

fn spawn_event_persister(store: Arc<Store>) -> mpsc::UnboundedSender<PersistCmd> {
    let (tx, mut rx) = mpsc::unbounded_channel::<PersistCmd>();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            while let Some(first) = rx.recv().await {
                let mut batch = vec![first];
                while let Ok(next) = rx.try_recv() {
                    batch.push(next);
                    if batch.len() >= 256 {
                        break;
                    }
                }
                let store_bg = store.clone();
                let _ =
                    tokio::task::spawn_blocking(move || persist_batch_sync(&store_bg, batch)).await;
            }
        });
    } else {
        let _ = std::thread::Builder::new()
            .name("blirp-ev-persist".to_string())
            .spawn(move || {
                while let Some(first) = rx.blocking_recv() {
                    let mut batch = vec![first];
                    while let Ok(next) = rx.try_recv() {
                        batch.push(next);
                        if batch.len() >= 256 {
                            break;
                        }
                    }
                    persist_batch_sync(&store, batch);
                }
            });
    }
    tx
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("compaction error: {0}")]
    Compact(#[from] CompactError),
    #[error("session `{0}` not found")]
    SessionNotFound(String),
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("checkpoint revert failed: {0}")]
    Revert(String),
}

/// Request to attach and start a live harness session backed by a stored `Session`.
#[derive(Debug, Clone)]
pub struct StartHarnessSession {
    pub session: Session,
    pub cwd: PathBuf,
    pub initial_prompt: Option<String>,
    pub inject_memory: bool,
    pub handoff_markdown: Option<String>,
    pub extra_env: Vec<(String, String)>,
}

/// Result returned when starting a harness session.
#[derive(Debug, Clone)]
pub struct StartHarnessResult {
    pub session: Session,
}

pub type DispatchedRuntimeSteer = (String, String, String, Vec<String>);

#[derive(Debug, Clone)]
struct QueuedPrompt {
    text: String,
    attachments: Vec<String>,
    source: PromptSource,
    already_emitted: bool,
    already_persisted: bool,
}

fn queued_prompt_labels(queued: &VecDeque<QueuedPrompt>) -> Vec<String> {
    queued
        .iter()
        .filter(|q| q.source == PromptSource::User)
        .map(|q| {
            let t = q.text.trim();
            if !t.is_empty() {
                q.text.clone()
            } else if !q.attachments.is_empty() {
                format!("[{} attachment(s)]", q.attachments.len())
            } else {
                String::new()
            }
        })
        .collect()
}

fn user_queue_slot_index(queued: &VecDeque<QueuedPrompt>, user_index: usize) -> Option<usize> {
    queued
        .iter()
        .enumerate()
        .filter(|(_, q)| q.source == PromptSource::User)
        .nth(user_index)
        .map(|(idx, _)| idx)
}

struct ActiveSessionLoop {
    info: blirp_core::model::SessionLoop,
    cancel: CancellationToken,
}

/// Detect an external runtime's internal auto-compaction from a sharp drop in
/// reported `context_used` (e.g. Antigravity compacting 526k -> 45k tokens),
/// which strips earlier injected Code Mode / harness reminders from the model's
/// context.
fn detect_external_compaction_drop(prev_context_used: i64, new_context_used: i64) -> bool {
    prev_context_used >= 80_000 && new_context_used > 0 && new_context_used < prev_context_used / 2
}

struct SessionRuntimeState {
    engine_kind: EngineKind,
    provider_id: String,
    model_id: String,
    effort: EffortLevel,
    permission_mode: PermissionMode,
    code_mode: bool,
    acp_code_mode_announced: Option<bool>,
    last_context_used: i64,
    inject_memory: bool,
    pending_handoff: Option<String>,
    external_session_id: Option<String>,
    running_turn: bool,
    active_turn_cancel: Option<CancellationToken>,
    queued: VecDeque<QueuedPrompt>,
    loops: Vec<ActiveSessionLoop>,
    background_shells: Vec<BackgroundShell>,
    bg_shell_cancels: HashMap<String, CancellationToken>,
    subagent_ids: Vec<String>,
    active_subagents: usize,
    next_seq: i64,
    last_persisted_seq: Option<i64>,
    snapshot_events: VecDeque<SequencedHarnessEvent>,
    ring: VecDeque<SequencedHarnessEvent>,
    /// Usage deltas already rolled into this child's DB row AND propagated to
    /// higher ancestors by its own nested subagents (depth-2 -> depth-1 -> depth-0),
    /// so this child's own `fwd_task` does not double-count them on subsequent steps.
    rolled_from_children: (i64, i64, i64, i64, f64),
}

struct ActiveSubagentGuard {
    parent: Arc<LiveHarnessSession>,
}

impl Drop for ActiveSubagentGuard {
    fn drop(&mut self) {
        let mut st = self
            .parent
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        st.active_subagents = st.active_subagents.saturating_sub(1);
    }
}

struct ManagedChildGuard {
    sessions: Arc<RwLock<HashMap<String, Arc<LiveHarnessSession>>>>,
    child_id: String,
    completed: bool,
    store: Arc<Store>,
    parent: Arc<LiveHarnessSession>,
    role_label: String,
    description: String,
    agent_type: String,
    model_id: String,
    started_at: i64,
    call_id: String,
    server_events: Option<broadcast::Sender<ServerEvent>>,
}

impl Drop for ManagedChildGuard {
    fn drop(&mut self) {
        let removed = {
            let mut map = self
                .sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            map.remove(&self.child_id)
        };
        if !self.completed {
            let end_now = blirp_core::now_ms();
            if let Ok(updated) = self.store.modify_session(&self.child_id, |s| {
                s.status = SessionStatus::Detached;
                s.stopped_by_user = true;
                s.ended_at = Some(end_now);
                s.last_activity_at = end_now;
            }) && let Some(ref tx) = self.server_events
            {
                let _ = tx.send(ServerEvent::SessionUpdated { session: updated });
            }
            self.parent.emit(HarnessEvent::SubagentSpawned {
                child_session_id: self.child_id.clone(),
                role: self.role_label.clone(),
                status: SessionStatus::Detached,
                call_id: Some(self.call_id.clone()),
                description: Some(self.description.clone()),
                agent_type: Some(self.agent_type.clone()),
                model_id: Some(self.model_id.clone()),
                tokens_used: None,
                tool_uses: None,
                summary: Some("Subagent was stopped by user.".to_string()),
                started_at: Some(self.started_at),
                ended_at: Some(end_now),
            });
        }
        if let Some(child_live) = removed {
            child_live.mark_closed();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let rt = child_live.code_mode_runtime.clone();
                handle.spawn(async move {
                    rt.reset().await;
                });
            }
        }
    }
}

/// Active in-memory harness session coordinating WebSocket snapshot/replay,
/// turn queue, approvals, cancellation, and live model/effort/mode switches.
pub struct LiveHarnessSession {
    pub session_id: String,
    pub project_id: String,
    pub cwd: PathBuf,
    extra_env: Vec<(String, String)>,
    managed_by_parent: bool,
    externally_managed: bool,
    state: Mutex<SessionRuntimeState>,
    steering_queue: Arc<Mutex<Vec<SteeringMessage>>>,
    runtime_steer: crate::runtimes::RuntimeSteerQueue,
    active_attached_subagents: Arc<AtomicUsize>,
    claimed_agy_transcripts: Arc<Mutex<HashSet<PathBuf>>>,
    code_mode_runtime: Arc<crate::code_mode::CodeModeRuntime>,
    gate: Arc<ApprovalGate>,
    events_tx: broadcast::Sender<SequencedHarnessEvent>,
    closed_tx: tokio::sync::watch::Sender<bool>,
    persist_tx: mpsc::UnboundedSender<PersistCmd>,
    wake: Notify,
    session_cancel: CancellationToken,
}

/// Reconstruct a best-effort [`SequencedHarnessEvent`] stream from persisted
/// `harness_turns` rows (used when viewing a completed session or hydrating
/// a resumed session after a daemon restart).
fn reconstruct_events_from_turns(store: &Store, session_id: &str) -> Vec<SequencedHarnessEvent> {
    let Ok(turns) = store.list_harness_turns(session_id) else {
        return Vec::new();
    };
    const MAX_EVENT_PAGES: usize = 50;
    let mut attachments_by_turn_seq: HashMap<i64, Vec<String>> = HashMap::new();
    let mut legacy_user_attachments: Vec<Vec<String>> = Vec::new();
    let mut after_seq: i64 = -1;
    for _ in 0..MAX_EVENT_PAGES {
        let Ok((events, next_after)) = store.events_page(session_id, after_seq, 500) else {
            break;
        };
        if events.is_empty() {
            break;
        }
        for ev in events {
            if ev.kind != EventKind::User {
                continue;
            }
            let attachments: Vec<String> = ev
                .meta
                .as_ref()
                .and_then(|m| m.get("attachments"))
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if let Some(turn_seq) = ev
                .meta
                .as_ref()
                .and_then(|m| m.get("turn_seq"))
                .and_then(serde_json::Value::as_i64)
            {
                attachments_by_turn_seq.insert(turn_seq, attachments);
            } else {
                legacy_user_attachments.push(attachments);
            }
        }
        match next_after {
            Some(next) if next > after_seq => after_seq = next,
            _ => break,
        }
    }
    let mut legacy_idx = 0usize;
    let mut out = Vec::new();
    let mut seq: i64 = 1;
    let mut push = |ts: i64, event: HarnessEvent| {
        out.push(SequencedHarnessEvent {
            session_id: session_id.to_string(),
            seq,
            ts,
            event,
        });
        seq = seq.saturating_add(1);
    };

    for turn in turns {
        let Ok(msg) = serde_json::from_str::<CanonicalMessage>(&turn.canonical_json) else {
            continue;
        };
        let turn_id = format!("hist-{}", turn.turn_seq);
        let ts = turn.created_at;
        match msg.role {
            CanonicalRole::User => {
                let attachments = if let Some(atts) = attachments_by_turn_seq.get(&turn.turn_seq) {
                    atts.clone()
                } else {
                    let fallback = legacy_user_attachments
                        .get(legacy_idx)
                        .cloned()
                        .unwrap_or_default();
                    legacy_idx += 1;
                    fallback
                };
                let text = msg.plain_text();
                if !text.trim().is_empty() || !attachments.is_empty() {
                    push(
                        ts,
                        HarnessEvent::UserMessage {
                            turn_id,
                            turn_seq: Some(turn.turn_seq),
                            text,
                            attachments,
                            source: PromptSource::User,
                        },
                    );
                }
            }
            CanonicalRole::Assistant => {
                for part in msg.parts {
                    match part {
                        ContentPart::Thinking { text, .. } if !text.is_empty() => {
                            push(
                                ts,
                                HarnessEvent::ThinkingDelta {
                                    turn_id: turn_id.clone(),
                                    text,
                                },
                            );
                            push(
                                ts,
                                HarnessEvent::ThinkingDone {
                                    turn_id: turn_id.clone(),
                                    duration_ms: 0,
                                },
                            );
                        }
                        ContentPart::Text { text } if !text.is_empty() => {
                            push(
                                ts,
                                HarnessEvent::TextDelta {
                                    turn_id: turn_id.clone(),
                                    text,
                                },
                            );
                        }
                        ContentPart::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let category = classify_tool_category(&name);
                            push(
                                ts,
                                HarnessEvent::ToolCallStarted {
                                    turn_id: turn_id.clone(),
                                    call_id: id,
                                    name,
                                    category,
                                    input_preview: arguments,
                                },
                            );
                        }
                        _ => {}
                    }
                }
            }
            CanonicalRole::Tool => {
                for part in msg.parts {
                    if let ContentPart::ToolResult {
                        call_id,
                        content,
                        is_error,
                        ..
                    } = part
                    {
                        if !content.is_empty() {
                            let clipped: String = content.chars().take(8192).collect();
                            push(
                                ts,
                                HarnessEvent::ToolOutputDelta {
                                    turn_id: turn_id.clone(),
                                    call_id: call_id.clone(),
                                    stream: if is_error {
                                        OutputStream::Stderr
                                    } else {
                                        OutputStream::Stdout
                                    },
                                    chunk: clipped,
                                },
                            );
                        }
                        let summary: String = content
                            .lines()
                            .next()
                            .unwrap_or(if is_error { "error" } else { "ok" })
                            .chars()
                            .take(120)
                            .collect();
                        push(
                            ts,
                            HarnessEvent::ToolCallFinished {
                                turn_id: turn_id.clone(),
                                call_id,
                                ok: !is_error,
                                duration_ms: 0,
                                summary,
                            },
                        );
                    }
                }
            }
        }
    }

    if out.len() > RING_BUFFER_CAPACITY {
        let drop_n = out.len() - RING_BUFFER_CAPACITY;
        out.drain(0..drop_n);
    }
    out
}

fn load_session_events(store: &Store, session_id: &str) -> Vec<SequencedHarnessEvent> {
    let persisted = store.list_harness_events(session_id).unwrap_or_default();
    if !persisted.is_empty() {
        return persisted;
    }
    reconstruct_events_from_turns(store, session_id)
}

fn is_managed_child_session(session: &Session) -> bool {
    session.parent_session_id.is_some()
        && (session.agent.starts_with("subagent:")
            || session.agent.starts_with("review:")
            || session.spawned_by_tool_call_id.is_some()
            || session.agent_type.is_some())
}

fn sanitize_harness_event(event: &mut HarnessEvent) {
    match event {
        HarnessEvent::ToolOutputDelta { chunk: text, .. }
        | HarnessEvent::ToolCallFinished { summary: text, .. } => {
            if let std::borrow::Cow::Owned(redacted) = blirp_core::redact::redact(text) {
                *text = redacted;
            }
        }
        HarnessEvent::ToolCallStarted { input_preview, .. } => {
            blirp_core::redact::redact_json(input_preview)
        }
        _ => {}
    }
}

impl LiveHarnessSession {
    #[cfg(test)]
    fn new(
        store: &Arc<Store>,
        session: &Session,
        cwd: PathBuf,
        inject_memory: bool,
        pending_handoff: Option<String>,
    ) -> Self {
        Self::new_with_env(
            store,
            session,
            cwd,
            inject_memory,
            pending_handoff,
            Vec::new(),
        )
    }

    fn new_with_env(
        store: &Arc<Store>,
        session: &Session,
        cwd: PathBuf,
        inject_memory: bool,
        pending_handoff: Option<String>,
        extra_env: Vec<(String, String)>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (closed_tx, _) = tokio::sync::watch::channel(false);
        let persist_tx = spawn_event_persister(store.clone());
        let provider_id = session
            .provider_id
            .clone()
            .unwrap_or_else(|| "anthropic".into());
        let model_id = session
            .model_id
            .clone()
            .unwrap_or_else(|| "claude-sonnet-4-6".into());
        let engine_kind = match session.engine_kind {
            EngineKind::Pty => EngineKind::Native,
            other => other,
        };
        let history = load_session_events(store, &session.id);
        let next_seq = history.last().map_or(1, |e| e.seq.saturating_add(1));
        let mut snapshot_events = VecDeque::with_capacity(RING_BUFFER_CAPACITY);
        snapshot_events.extend(history.iter().cloned());
        let mut ring = VecDeque::with_capacity(REPLAY_RING_CAPACITY);
        ring.extend(history);
        let sanitized_env: Vec<(String, String)> = extra_env
            .into_iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("BLIRP_MCP_CONTROL"))
            .collect();
        let code_mode_runtime =
            Arc::new(crate::code_mode::CodeModeRuntime::with_cwd_and_extra_env(
                cwd.clone(),
                sanitized_env.clone(),
            ));
        Self {
            session_id: session.id.clone(),
            project_id: session.project_id.clone(),
            cwd,
            extra_env: sanitized_env,
            managed_by_parent: false,
            externally_managed: false,
            state: Mutex::new(SessionRuntimeState {
                engine_kind,
                provider_id,
                model_id,
                effort: session.effort.unwrap_or_default(),
                permission_mode: session.permission_mode.unwrap_or_default(),
                code_mode: session.code_mode,
                acp_code_mode_announced: None,
                last_context_used: session.context_used,
                inject_memory,
                pending_handoff,
                external_session_id: session.agent_session_id.clone(),
                running_turn: false,
                active_turn_cancel: None,
                queued: VecDeque::new(),
                loops: Vec::new(),
                background_shells: Vec::new(),
                bg_shell_cancels: HashMap::new(),
                subagent_ids: store
                    .list_child_session_ids(&session.id)
                    .unwrap_or_default(),
                active_subagents: 0,
                next_seq,
                last_persisted_seq: None,
                snapshot_events,
                ring,
                rolled_from_children: (0, 0, 0, 0, 0.0),
            }),
            steering_queue: Arc::new(Mutex::new(Vec::new())),
            runtime_steer: crate::runtimes::RuntimeSteerQueue::new(),
            active_attached_subagents: Arc::new(AtomicUsize::new(0)),
            claimed_agy_transcripts: Arc::new(Mutex::new(HashSet::new())),
            code_mode_runtime,
            gate: Arc::new(ApprovalGate::new()),
            events_tx,
            closed_tx,
            persist_tx,
            wake: Notify::new(),
            session_cancel: CancellationToken::new(),
        }
    }

    fn new_managed_child(
        store: &Arc<Store>,
        session: &Session,
        cwd: PathBuf,
        cancel: CancellationToken,
        gate: Arc<ApprovalGate>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let (closed_tx, _) = tokio::sync::watch::channel(false);
        let persist_tx = spawn_event_persister(store.clone());
        let provider_id = session
            .provider_id
            .clone()
            .unwrap_or_else(|| "anthropic".into());
        let model_id = session
            .model_id
            .clone()
            .unwrap_or_else(|| "claude-sonnet-4-6".into());
        let engine_kind = match session.engine_kind {
            EngineKind::Pty => EngineKind::Native,
            other => other,
        };
        let history = load_session_events(store, &session.id);
        let next_seq = history.last().map_or(1, |e| e.seq.saturating_add(1));
        let mut snapshot_events = VecDeque::with_capacity(RING_BUFFER_CAPACITY);
        snapshot_events.extend(history.iter().cloned());
        let mut ring = VecDeque::with_capacity(REPLAY_RING_CAPACITY);
        ring.extend(history);
        Self {
            session_id: session.id.clone(),
            project_id: session.project_id.clone(),
            cwd,
            extra_env: Vec::new(),
            managed_by_parent: true,
            externally_managed: session.origin == SessionOrigin::External,
            state: Mutex::new(SessionRuntimeState {
                engine_kind,
                provider_id,
                model_id,
                effort: session.effort.unwrap_or_default(),
                permission_mode: session.permission_mode.unwrap_or_default(),
                code_mode: session.code_mode,
                acp_code_mode_announced: None,
                last_context_used: session.context_used,
                inject_memory: false,
                pending_handoff: None,
                external_session_id: session.agent_session_id.clone(),
                running_turn: true,
                active_turn_cancel: Some(cancel.clone()),
                queued: VecDeque::new(),
                loops: Vec::new(),
                background_shells: Vec::new(),
                bg_shell_cancels: HashMap::new(),
                subagent_ids: store
                    .list_child_session_ids(&session.id)
                    .unwrap_or_default(),
                active_subagents: 0,
                next_seq,
                last_persisted_seq: None,
                snapshot_events,
                ring,
                rolled_from_children: (0, 0, 0, 0, 0.0),
            }),
            steering_queue: Arc::new(Mutex::new(Vec::new())),
            runtime_steer: crate::runtimes::RuntimeSteerQueue::new(),
            active_attached_subagents: Arc::new(AtomicUsize::new(0)),
            claimed_agy_transcripts: Arc::new(Mutex::new(HashSet::new())),
            code_mode_runtime: Arc::new(crate::code_mode::CodeModeRuntime::new()),
            gate,
            events_tx,
            closed_tx,
            persist_tx,
            wake: Notify::new(),
            session_cancel: cancel,
        }
    }

    /// True while a turn is actively executing on this session.
    pub fn is_running_turn(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.running_turn
    }

    /// Wait until all previously emitted live events have been committed to SQLite.
    pub async fn flush_persisted_events(&self) {
        let (tx, rx) = oneshot::channel();
        if self.persist_tx.send(PersistCmd::Flush(tx)).is_ok() {
            let _ = rx.await;
        }
    }

    /// Subscribe to live sequenced harness events for `/api/sessions/:id/ws`.
    pub fn subscribe(&self) -> broadcast::Receiver<SequencedHarnessEvent> {
        self.events_tx.subscribe()
    }

    /// Subscribe to the session-closed watch channel (becomes `true` when the
    /// live session finishes or is stopped, even while WS clients still hold `Arc`).
    pub fn subscribe_closed(&self) -> tokio::sync::watch::Receiver<bool> {
        self.closed_tx.subscribe()
    }

    /// Signal subscribed WebSocket connections that this live session has closed.
    pub fn mark_closed(&self) {
        let _ = self.closed_tx.send(true);
    }

    fn add_rolled_from_children(&self, d_in: i64, d_out: i64, d_cr: i64, d_cw: i64, d_cost: f64) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.rolled_from_children.0 = st.rolled_from_children.0.saturating_add(d_in);
        st.rolled_from_children.1 = st.rolled_from_children.1.saturating_add(d_out);
        st.rolled_from_children.2 = st.rolled_from_children.2.saturating_add(d_cr);
        st.rolled_from_children.3 = st.rolled_from_children.3.saturating_add(d_cw);
        st.rolled_from_children.4 += d_cost;
    }

    fn take_rolled_from_children(&self) -> (i64, i64, i64, i64, f64) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut st.rolled_from_children, (0, 0, 0, 0, 0.0))
    }

    fn emit_locked(
        &self,
        st: &mut SessionRuntimeState,
        mut event: HarnessEvent,
    ) -> SequencedHarnessEvent {
        sanitize_harness_event(&mut event);
        let seq = st.next_seq;
        st.next_seq = seq.saturating_add(1);
        let entry = SequencedHarnessEvent {
            session_id: self.session_id.clone(),
            seq,
            ts: blirp_core::now_ms(),
            event,
        };
        if st.ring.len() >= REPLAY_RING_CAPACITY {
            let _ = st.ring.pop_front();
        }
        st.ring.push_back(entry.clone());

        let is_transient = matches!(
            entry.event,
            HarnessEvent::QueueUpdated { .. }
                | HarnessEvent::LoopsUpdated { .. }
                | HarnessEvent::BackgroundShellsUpdated { .. }
                | HarnessEvent::QuotaUpdated { .. }
        );

        let mut coalesced = false;
        let mut updated_subagent_in_place = false;
        let mut updated_tool_start_seq: Option<i64> = None;
        if !matches!(entry.event, HarnessEvent::QueueUpdated { .. }) {
            coalesced = match (st.snapshot_events.back_mut(), &entry.event) {
                (
                    Some(SequencedHarnessEvent {
                        seq: back_seq,
                        ts: back_ts,
                        event:
                            HarnessEvent::TextDelta {
                                turn_id: t1,
                                text: existing,
                            },
                        ..
                    }),
                    HarnessEvent::TextDelta {
                        turn_id: t2,
                        text: delta,
                    },
                ) if t1 == t2 => {
                    existing.push_str(delta);
                    *back_seq = entry.seq;
                    *back_ts = entry.ts;
                    true
                }
                (
                    Some(SequencedHarnessEvent {
                        seq: back_seq,
                        ts: _,
                        event:
                            HarnessEvent::ThinkingDelta {
                                turn_id: t1,
                                text: existing,
                            },
                        ..
                    }),
                    HarnessEvent::ThinkingDelta {
                        turn_id: t2,
                        text: delta,
                    },
                ) if t1 == t2 => {
                    existing.push_str(delta);
                    *back_seq = entry.seq;
                    true
                }
                (
                    Some(SequencedHarnessEvent {
                        seq: back_seq,
                        ts: back_ts,
                        event:
                            HarnessEvent::ToolOutputDelta {
                                turn_id: t1,
                                call_id: c1,
                                stream: s1,
                                chunk: existing,
                            },
                        ..
                    }),
                    HarnessEvent::ToolOutputDelta {
                        turn_id: t2,
                        call_id: c2,
                        stream: s2,
                        chunk: delta,
                    },
                ) if t1 == t2 && c1 == c2 && s1 == s2 => {
                    existing.push_str(delta);
                    *back_seq = entry.seq;
                    *back_ts = entry.ts;
                    true
                }
                (
                    Some(SequencedHarnessEvent {
                        seq: back_seq,
                        ts: back_ts,
                        event: existing @ HarnessEvent::UsageUpdated { .. },
                        ..
                    }),
                    incoming @ HarnessEvent::UsageUpdated { .. },
                ) if matches!(
                    (&*existing, incoming),
                    (
                        HarnessEvent::UsageUpdated { turn_id: t1, .. },
                        HarnessEvent::UsageUpdated { turn_id: t2, .. }
                    ) if t1 == t2
                ) =>
                {
                    *existing = incoming.clone();
                    *back_seq = entry.seq;
                    *back_ts = entry.ts;
                    true
                }
                _ => false,
            };
            if !coalesced {
                // Keep snapshot_events bounded per subagent by updating any
                // existing SubagentSpawned snapshot entry in place while still
                // persisting initial + terminal transitions below.
                updated_subagent_in_place = if let HarnessEvent::SubagentSpawned {
                    child_session_id: ref incoming_cid,
                    ..
                } = entry.event
                {
                    st.snapshot_events
                        .iter_mut()
                        .rev()
                        .find(|existing| {
                            matches!(
                                &existing.event,
                                HarnessEvent::SubagentSpawned {
                                    child_session_id,
                                    ..
                                } if child_session_id == incoming_cid
                            )
                        })
                        .map(|slot| {
                            slot.seq = entry.seq;
                            slot.ts = entry.ts;
                            slot.event = entry.event.clone();
                        })
                        .is_some()
                } else {
                    false
                };
                if !updated_subagent_in_place
                    && let HarnessEvent::ToolCallStarted {
                        turn_id: incoming_tid,
                        call_id: incoming_cid,
                        ..
                    } = &entry.event
                    && let Some(slot) = st.snapshot_events.iter_mut().rev().find(|existing| {
                        matches!(
                            &existing.event,
                            HarnessEvent::ToolCallStarted { turn_id, call_id, .. }
                                if turn_id == incoming_tid && call_id == incoming_cid
                        )
                    })
                {
                    updated_tool_start_seq = Some(slot.seq);
                    slot.ts = entry.ts;
                    slot.event = entry.event.clone();
                }
                if !updated_subagent_in_place && updated_tool_start_seq.is_none() {
                    if st.snapshot_events.len() >= RING_BUFFER_CAPACITY {
                        let _ = st.snapshot_events.pop_front();
                    }
                    st.snapshot_events.push_back(entry.clone());
                }
            }
        }

        if !is_transient {
            let to_persist = if coalesced {
                let mut ev = st
                    .snapshot_events
                    .back()
                    .cloned()
                    .unwrap_or_else(|| entry.clone());
                if let Some(key_seq) = st.last_persisted_seq {
                    ev.seq = key_seq;
                } else {
                    st.last_persisted_seq = Some(ev.seq);
                }
                ev
            } else if let Some(orig_seq) = updated_tool_start_seq {
                let mut ev = entry.clone();
                ev.seq = orig_seq;
                ev
            } else {
                // `last_persisted_seq` tracks the DB row of `snapshot_events.back()`.
                // When a SubagentSpawned updates an older slot in place, `back()` did
                // not change, so leaving `last_persisted_seq` pointing at `back()`'s
                // row prevents the next coalesced event from overwriting this row.
                if !updated_subagent_in_place {
                    st.last_persisted_seq = Some(entry.seq);
                }
                entry.clone()
            };
            let _ = self
                .persist_tx
                .send(PersistCmd::Event(Box::new(to_persist)));
        } else if !matches!(entry.event, HarnessEvent::QueueUpdated { .. }) {
            st.last_persisted_seq = None;
        }

        let _ = self.events_tx.send(entry.clone());
        entry
    }

    /// Push a [`HarnessEvent`] into the replay ring buffer, coalesce streaming
    /// deltas into `snapshot_events`, and broadcast it.
    pub fn emit(&self, event: HarnessEvent) -> SequencedHarnessEvent {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.emit_locked(&mut st, event)
    }

    /// Broadcast an ephemeral live subagent progress update without persisting
    /// intermediate ticks to SQLite `harness_events`. Updates the existing
    /// `SubagentSpawned` entry in `snapshot_events` in place so reconnecting
    /// clients still see up-to-date `tokens_used` and `tool_uses`.
    pub fn emit_subagent_progress(&self, event: HarnessEvent) -> SequencedHarnessEvent {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Never let a late Working progress tick overwrite an already-terminal
        // subagent entry in `snapshot_events` or broadcast stale Working status.
        if let HarnessEvent::SubagentSpawned {
            child_session_id: ref incoming_cid,
            status: incoming_status,
            ..
        } = event
            && incoming_status.is_live()
            && let Some(existing) = st.snapshot_events.iter().rev().find(|existing| {
                matches!(
                    &existing.event,
                    HarnessEvent::SubagentSpawned {
                        child_session_id,
                        status,
                        ..
                    } if child_session_id == incoming_cid && !status.is_live()
                )
            })
        {
            return existing.clone();
        }
        let seq = st.next_seq;
        st.next_seq = seq.saturating_add(1);
        let entry = SequencedHarnessEvent {
            session_id: self.session_id.clone(),
            seq,
            ts: blirp_core::now_ms(),
            event,
        };
        if st.ring.len() >= REPLAY_RING_CAPACITY {
            let _ = st.ring.pop_front();
        }
        st.ring.push_back(entry.clone());

        if let HarnessEvent::SubagentSpawned {
            child_session_id: ref incoming_cid,
            ..
        } = entry.event
        {
            if let Some(slot) = st.snapshot_events.iter_mut().rev().find(|existing| {
                matches!(
                    &existing.event,
                    HarnessEvent::SubagentSpawned {
                        child_session_id,
                        ..
                    } if child_session_id == incoming_cid
                )
            }) {
                slot.seq = entry.seq;
                slot.ts = entry.ts;
                slot.event = entry.event.clone();
            } else {
                if st.snapshot_events.len() >= RING_BUFFER_CAPACITY {
                    let _ = st.snapshot_events.pop_front();
                }
                st.snapshot_events.push_back(entry.clone());
            }
        }

        let _ = self.events_tx.send(entry.clone());
        entry
    }

    /// Build a full initial [`HarnessServerMessage::Snapshot`] for a connecting WS client.
    pub fn snapshot(&self, store: &Store) -> Result<HarnessServerMessage, AgentError> {
        let session = store
            .get_session(&self.session_id)?
            .ok_or_else(|| AgentError::SessionNotFound(self.session_id.clone()))?;
        let board = store
            .get_harness_board(&self.session_id)
            .unwrap_or_default();
        let pending_approvals = self.gate.pending_approvals();
        let (
            events,
            last_seq,
            queued_prompts,
            subagent_ids,
            loops,
            background_shells,
            capabilities,
        ) = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let events: Vec<SequencedHarnessEvent> = st.snapshot_events.iter().cloned().collect();
            let last_seq = st.next_seq.saturating_sub(1);
            let queued_prompts = queued_prompt_labels(&st.queued);
            let subagent_ids = st.subagent_ids.clone();
            let loops: Vec<blirp_core::model::SessionLoop> =
                st.loops.iter().map(|l| l.info.clone()).collect();
            let background_shells = st.background_shells.clone();
            let capabilities = capabilities_for_provider(st.engine_kind, &st.provider_id);
            (
                events,
                last_seq,
                queued_prompts,
                subagent_ids,
                loops,
                background_shells,
                capabilities,
            )
        };

        Ok(HarnessServerMessage::Snapshot {
            session,
            board,
            pending_approvals,
            events,
            last_seq,
            queued_prompts,
            subagent_ids,
            loops,
            background_shells,
            capabilities,
        })
    }

    /// Replay events strictly after `after_seq`, or return `LagReset` if the
    /// requested sequence was evicted from the 4096-event ring buffer.
    pub fn replay_since(&self, after_seq: i64) -> HarnessServerMessage {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let last_seq = st.next_seq.saturating_sub(1);
        if after_seq > last_seq {
            return HarnessServerMessage::LagReset;
        }
        if let Some(first) = st.ring.front()
            && after_seq > 0
            && after_seq + 1 < first.seq
        {
            return HarnessServerMessage::LagReset;
        }
        let events: Vec<SequencedHarnessEvent> = st
            .ring
            .iter()
            .filter(|e| e.seq > after_seq)
            .cloned()
            .collect();
        HarnessServerMessage::Replay { events, last_seq }
    }

    /// Queue a user prompt (or steer an active turn if `mode == Steer`).
    pub fn enqueue_prompt(&self, text: String, attachments: Vec<String>, mode: PromptQueueMode) {
        let _ = self.enqueue_prompt_checked(text, attachments, mode);
    }

    fn enqueue_prompt_checked(
        &self,
        text: String,
        attachments: Vec<String>,
        mode: PromptQueueMode,
    ) -> Option<DispatchedRuntimeSteer> {
        self.enqueue_prompt_with_source(text, attachments, mode, PromptSource::User)
    }

    fn enqueue_prompt_with_source(
        &self,
        text: String,
        attachments: Vec<String>,
        mode: PromptQueueMode,
        source: PromptSource,
    ) -> Option<DispatchedRuntimeSteer> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if mode == PromptQueueMode::Steer && st.running_turn {
            if st.engine_kind == EngineKind::Native {
                let mut steer = self
                    .steering_queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                steer.push(SteeringMessage {
                    text: text.clone(),
                    attachments: attachments.clone(),
                    kind: crate::runtimes::SteerKind::User,
                    already_emitted: true,
                });
                drop(steer);
                self.emit_locked(
                    &mut st,
                    HarnessEvent::UserMessage {
                        turn_id: blirp_core::new_id(),
                        turn_seq: None,
                        text,
                        attachments,
                        source,
                    },
                );
                drop(st);
                return None;
            }
            let provider_id = st.provider_id.clone();
            let model_id = st.model_id.clone();
            self.runtime_steer
                .push(crate::runtimes::RuntimeSteerMessage {
                    text: text.clone(),
                    attachments: attachments.clone(),
                    kind: crate::runtimes::SteerKind::User,
                    already_emitted: true,
                    already_persisted: true,
                });
            self.emit_locked(
                &mut st,
                HarnessEvent::UserMessage {
                    turn_id: blirp_core::new_id(),
                    turn_seq: None,
                    text: text.clone(),
                    attachments: attachments.clone(),
                    source,
                },
            );
            drop(st);
            return Some((provider_id, model_id, text, attachments));
        }
        st.queued.push_back(QueuedPrompt {
            text,
            attachments,
            source,
            already_emitted: false,
            already_persisted: false,
        });
        if source == PromptSource::User {
            let labels = queued_prompt_labels(&st.queued);
            self.emit_locked(
                &mut st,
                HarnessEvent::QueueUpdated {
                    queued_prompts: labels,
                },
            );
        }
        drop(st);
        self.wake.notify_one();
        None
    }

    /// Deliver a system inbox notification (such as a completed background subagent
    /// result) without polluting the user-editable queue bar.
    pub fn deliver_system_notification(
        &self,
        text: String,
        source: PromptSource,
    ) -> Option<DispatchedRuntimeSteer> {
        self.try_deliver_system_notification(text, source)
            .ok()
            .flatten()
    }

    /// Atomically deliver a system notification under `self.state.lock()`.
    /// For a parent-managed child whose turn has already finished (`!st.running_turn`),
    /// returns `Err(text)` without pushing into `st.queued` so callers can escalate
    /// the notice to a live ancestor without TOCTOU stranding.
    pub fn try_deliver_system_notification(
        &self,
        text: String,
        source: PromptSource,
    ) -> Result<Option<DispatchedRuntimeSteer>, String> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if self.managed_by_parent && !st.running_turn {
            return Err(text);
        }
        if st.running_turn {
            if st.engine_kind == EngineKind::Native {
                let mut steer = self
                    .steering_queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                steer.push(SteeringMessage {
                    text: text.clone(),
                    attachments: Vec::new(),
                    kind: crate::runtimes::SteerKind::SystemNotice,
                    already_emitted: true,
                });
                drop(steer);
                self.emit_locked(
                    &mut st,
                    HarnessEvent::UserMessage {
                        turn_id: blirp_core::new_id(),
                        turn_seq: None,
                        text,
                        attachments: Vec::new(),
                        source,
                    },
                );
                drop(st);
                return Ok(None);
            }
            let provider_id = st.provider_id.clone();
            let model_id = st.model_id.clone();
            self.runtime_steer
                .push(crate::runtimes::RuntimeSteerMessage {
                    text: text.clone(),
                    attachments: Vec::new(),
                    kind: crate::runtimes::SteerKind::SystemNotice,
                    already_emitted: true,
                    already_persisted: true,
                });
            self.emit_locked(
                &mut st,
                HarnessEvent::UserMessage {
                    turn_id: blirp_core::new_id(),
                    turn_seq: None,
                    text: text.clone(),
                    attachments: Vec::new(),
                    source,
                },
            );
            drop(st);
            return Ok(Some((provider_id, model_id, text, Vec::new())));
        }

        if source == PromptSource::Subagent
            && let Some(existing) = st
                .queued
                .iter_mut()
                .rev()
                .find(|q| q.source == PromptSource::Subagent && !q.already_emitted)
        {
            if !text.trim().is_empty() {
                if !existing.text.trim().is_empty() {
                    existing.text.push_str("\n\n---\n\n");
                }
                existing.text.push_str(&text);
            }
        } else {
            let insert_at = st
                .queued
                .iter()
                .position(|q| q.source == PromptSource::User)
                .unwrap_or(st.queued.len());
            st.queued.insert(
                insert_at,
                QueuedPrompt {
                    text,
                    attachments: Vec::new(),
                    source,
                    already_emitted: false,
                    already_persisted: false,
                },
            );
        }
        drop(st);
        self.wake.notify_one();
        Ok(None)
    }

    fn take_leftover_subagent_notices(&self) -> Vec<String> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut taken = Vec::new();
        let mut remaining = VecDeque::with_capacity(st.queued.len());
        while let Some(item) = st.queued.pop_front() {
            if item.source == PromptSource::Subagent {
                taken.push(item.text);
            } else {
                remaining.push_back(item);
            }
        }
        st.queued = remaining;
        taken
    }

    fn steer_running_only(
        &self,
        text: String,
        attachments: Vec<String>,
    ) -> Result<Option<DispatchedRuntimeSteer>, AgentError> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !st.running_turn {
            return Err(AgentError::Invalid(
                "completed subagent transcript is read-only".into(),
            ));
        }
        if st.engine_kind == EngineKind::Native {
            let mut steer = self
                .steering_queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            steer.push(SteeringMessage {
                text: text.clone(),
                attachments: attachments.clone(),
                kind: crate::runtimes::SteerKind::User,
                already_emitted: true,
            });
            drop(steer);
            self.emit_locked(
                &mut st,
                HarnessEvent::UserMessage {
                    turn_id: blirp_core::new_id(),
                    turn_seq: None,
                    text,
                    attachments,
                    source: PromptSource::User,
                },
            );
            return Ok(None);
        }
        let provider_id = st.provider_id.clone();
        let model_id = st.model_id.clone();
        self.runtime_steer
            .push(crate::runtimes::RuntimeSteerMessage {
                text: text.clone(),
                attachments: attachments.clone(),
                kind: crate::runtimes::SteerKind::User,
                already_emitted: true,
                already_persisted: true,
            });
        self.emit_locked(
            &mut st,
            HarnessEvent::UserMessage {
                turn_id: blirp_core::new_id(),
                turn_seq: None,
                text: text.clone(),
                attachments: attachments.clone(),
                source: PromptSource::User,
            },
        );
        Ok(Some((provider_id, model_id, text, attachments)))
    }

    /// Remove a queued prompt at `index` and broadcast the updated queue.
    pub fn remove_queued_prompt(&self, index: usize) -> bool {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(slot) = user_queue_slot_index(&st.queued, index) else {
            return false;
        };
        if st.queued.remove(slot).is_none() {
            return false;
        }
        let labels = queued_prompt_labels(&st.queued);
        self.emit_locked(
            &mut st,
            HarnessEvent::QueueUpdated {
                queued_prompts: labels,
            },
        );
        drop(st);
        true
    }

    /// Atomically pop the queued prompt at `index` and steer it immediately.
    pub fn steer_queued_prompt(&self, index: usize) -> bool {
        self.steer_queued_prompt_inner(index).0
    }

    fn steer_queued_prompt_checked(&self, index: usize) -> Option<DispatchedRuntimeSteer> {
        self.steer_queued_prompt_inner(index).1
    }

    fn steer_queued_prompt_inner(&self, index: usize) -> (bool, Option<DispatchedRuntimeSteer>) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(slot) = user_queue_slot_index(&st.queued, index) else {
            return (false, None);
        };
        let Some(item) = st.queued.remove(slot) else {
            return (false, None);
        };
        if st.running_turn && st.engine_kind == EngineKind::Native {
            let mut steer = self
                .steering_queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            steer.push(SteeringMessage {
                text: item.text.clone(),
                attachments: item.attachments.clone(),
                kind: crate::runtimes::SteerKind::User,
                already_emitted: true,
            });
            drop(steer);
            let labels = queued_prompt_labels(&st.queued);
            self.emit_locked(
                &mut st,
                HarnessEvent::QueueUpdated {
                    queued_prompts: labels,
                },
            );
            if !item.already_emitted {
                self.emit_locked(
                    &mut st,
                    HarnessEvent::UserMessage {
                        turn_id: blirp_core::new_id(),
                        turn_seq: None,
                        text: item.text,
                        attachments: item.attachments,
                        source: PromptSource::User,
                    },
                );
            }
            drop(st);
            return (true, None);
        }
        if st.running_turn {
            let provider_id = st.provider_id.clone();
            let model_id = st.model_id.clone();
            self.runtime_steer
                .push(crate::runtimes::RuntimeSteerMessage {
                    text: item.text.clone(),
                    attachments: item.attachments.clone(),
                    kind: crate::runtimes::SteerKind::User,
                    already_emitted: true,
                    already_persisted: true,
                });
            let labels = queued_prompt_labels(&st.queued);
            self.emit_locked(
                &mut st,
                HarnessEvent::QueueUpdated {
                    queued_prompts: labels,
                },
            );
            if !item.already_emitted {
                self.emit_locked(
                    &mut st,
                    HarnessEvent::UserMessage {
                        turn_id: blirp_core::new_id(),
                        turn_seq: None,
                        text: item.text.clone(),
                        attachments: item.attachments.clone(),
                        source: PromptSource::User,
                    },
                );
            }
            drop(st);
            let dispatched = if item.already_persisted {
                None
            } else {
                Some((provider_id, model_id, item.text, item.attachments))
            };
            return (true, dispatched);
        }
        st.queued.push_front(item);
        let labels = queued_prompt_labels(&st.queued);
        self.emit_locked(
            &mut st,
            HarnessEvent::QueueUpdated {
                queued_prompts: labels,
            },
        );
        drop(st);
        self.wake.notify_one();
        (true, None)
    }

    fn finish_turn(&self) {
        let had_leftovers = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.running_turn = false;
            st.active_turn_cancel = None;
            let mut leftovers = Vec::new();
            while let Some(m) = self.runtime_steer.try_pop() {
                leftovers.push(QueuedPrompt {
                    text: m.text,
                    attachments: m.attachments,
                    source: if m.kind == crate::runtimes::SteerKind::SystemNotice {
                        PromptSource::Subagent
                    } else {
                        PromptSource::User
                    },
                    already_emitted: m.already_emitted,
                    already_persisted: m.already_persisted,
                });
            }
            {
                let mut native_steer = self
                    .steering_queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for m in native_steer.drain(..) {
                    leftovers.push(QueuedPrompt {
                        text: m.text,
                        attachments: m.attachments,
                        source: if m.kind == crate::runtimes::SteerKind::SystemNotice {
                            PromptSource::Subagent
                        } else {
                            PromptSource::User
                        },
                        already_emitted: m.already_emitted,
                        already_persisted: false,
                    });
                }
            }
            if leftovers.is_empty() {
                false
            } else {
                for m in leftovers.into_iter().rev() {
                    st.queued.push_front(m);
                }
                let labels = queued_prompt_labels(&st.queued);
                self.emit_locked(
                    &mut st,
                    HarnessEvent::QueueUpdated {
                        queued_prompts: labels,
                    },
                );
                true
            }
        };
        if had_leftovers {
            self.wake.notify_one();
        }
    }

    /// Cancel the currently running turn (leaving the session alive & idle).
    pub fn cancel_turn(&self) {
        let tok = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.active_turn_cancel.clone()
        };
        if let Some(t) = tok {
            t.cancel();
        }
        if !self.managed_by_parent {
            self.gate.cancel_for_session(&self.session_id);
        }
    }

    /// Resolve an interactive approval request.
    pub fn resolve_approval(
        &self,
        request_id: &str,
        decision: blirp_core::model::ApprovalDecision,
        message: Option<String>,
    ) -> bool {
        self.gate.resolve(request_id, decision, message)
    }

    /// Update reasoning effort for subsequent turns and emit `EffortChanged`.
    pub fn set_effort(&self, store: &Store, effort: EffortLevel) -> Result<(), AgentError> {
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.effort = effort;
        }
        let _ = store.modify_session(&self.session_id, |s| {
            s.effort = Some(effort);
            s.last_activity_at = blirp_core::now_ms();
        })?;
        self.emit(HarnessEvent::EffortChanged { effort });
        Ok(())
    }

    /// Update tool permission mode for subsequent tool checks and emit `PermissionModeChanged`.
    pub fn set_permission_mode(
        &self,
        store: &Store,
        mode: PermissionMode,
    ) -> Result<(), AgentError> {
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.permission_mode = mode;
        }
        let _ = store.modify_session(&self.session_id, |s| {
            s.permission_mode = Some(mode);
            s.last_activity_at = blirp_core::now_ms();
        })?;
        self.emit(HarnessEvent::PermissionModeChanged { mode });
        Ok(())
    }

    /// Enable or disable Code Mode (JS REPL tool batching) for subsequent turns
    /// and emit `CodeModeChanged`.
    pub fn set_code_mode(&self, store: &Store, enabled: bool) -> Result<(), AgentError> {
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.code_mode = enabled;
        }
        let _ = store.modify_session(&self.session_id, |s| {
            s.code_mode = enabled;
            s.last_activity_at = blirp_core::now_ms();
        })?;
        if !enabled {
            let rt = self.code_mode_runtime.clone();
            tokio::spawn(async move {
                rt.reset().await;
            });
        }
        self.emit(HarnessEvent::CodeModeChanged { enabled });
        Ok(())
    }

    fn stop(&self) {
        self.cancel_turn();
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            for (_, tok) in st.bg_shell_cancels.drain() {
                tok.cancel();
            }
        }
        let rt = self.code_mode_runtime.clone();
        tokio::spawn(async move {
            rt.reset().await;
        });
        self.session_cancel.cancel();
        self.wake.notify_waiters();
    }

    fn apply_shell_action(&self, action: crate::runtimes::ExternalShellAction) {
        const MAX_BG_SHELLS: usize = 32;
        const MAX_TAIL_BYTES: usize = 16 * 1024;
        let append_tail = |buf: &mut String, chunk: &str| {
            if chunk.is_empty() {
                return;
            }
            if !buf.is_empty() && !buf.ends_with('\n') && !chunk.starts_with('\n') {
                buf.push('\n');
            }
            buf.push_str(chunk);
            if buf.len() > MAX_TAIL_BYTES {
                let mut start = buf.len() - MAX_TAIL_BYTES;
                while start < buf.len() && !buf.is_char_boundary(start) {
                    start += 1;
                }
                buf.drain(..start);
            }
        };

        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = blirp_core::now_ms();
        match action {
            crate::runtimes::ExternalShellAction::Upsert {
                id,
                command,
                description,
                origin,
                status,
                exit_code,
                output_chunk,
                call_id,
                can_kill,
            } => {
                if let Some(existing) = st.background_shells.iter_mut().find(|s| s.id == id) {
                    if !command.trim().is_empty() {
                        existing.command = command;
                    }
                    if description.is_some() {
                        existing.description = description;
                    }
                    existing.status = status;
                    if exit_code.is_some() {
                        existing.exit_code = exit_code;
                    }
                    if status != BackgroundShellStatus::Running && existing.ended_at.is_none() {
                        existing.ended_at = Some(now);
                    }
                    if let Some(chunk) = output_chunk {
                        append_tail(&mut existing.output_tail, &chunk);
                    }
                    existing.can_kill = can_kill && status == BackgroundShellStatus::Running;
                } else {
                    let mut output_tail = String::new();
                    if let Some(chunk) = output_chunk {
                        append_tail(&mut output_tail, &chunk);
                    }
                    st.background_shells.push(BackgroundShell {
                        id,
                        command,
                        description,
                        origin,
                        status,
                        exit_code,
                        started_at: now,
                        ended_at: (status != BackgroundShellStatus::Running).then_some(now),
                        output_tail,
                        call_id,
                        can_kill: can_kill && status == BackgroundShellStatus::Running,
                    });
                    if st.background_shells.len() > MAX_BG_SHELLS {
                        if let Some(idx) = st
                            .background_shells
                            .iter()
                            .position(|s| s.status != BackgroundShellStatus::Running)
                        {
                            st.background_shells.remove(idx);
                        } else {
                            st.background_shells.remove(0);
                        }
                    }
                }
            }
            crate::runtimes::ExternalShellAction::AppendOutput { id, chunk } => {
                if let Some(existing) = st.background_shells.iter_mut().find(|s| s.id == id) {
                    append_tail(&mut existing.output_tail, &chunk);
                } else {
                    return;
                }
            }
            crate::runtimes::ExternalShellAction::Finish {
                id,
                status,
                exit_code,
                summary,
            } => {
                st.bg_shell_cancels.remove(&id);
                if let Some(existing) = st.background_shells.iter_mut().find(|s| s.id == id) {
                    existing.status = status;
                    if exit_code.is_some() {
                        existing.exit_code = exit_code;
                    }
                    existing.ended_at = Some(now);
                    existing.can_kill = false;
                    if let Some(sum) = summary
                        && !sum.trim().is_empty()
                        && !existing.output_tail.contains(sum.trim())
                    {
                        append_tail(&mut existing.output_tail, &sum);
                    }
                } else {
                    return;
                }
            }
        }
        let snapshot = st.background_shells.clone();
        self.emit_locked(
            &mut st,
            HarnessEvent::BackgroundShellsUpdated { shells: snapshot },
        );
    }

    fn make_external_shell_callback(self: &Arc<Self>) -> crate::runtimes::ExternalShellCallback {
        let live = Arc::clone(self);
        Arc::new(move |action| {
            live.apply_shell_action(action);
        })
    }

    fn make_bg_shell_registrar(self: &Arc<Self>) -> crate::tools::BackgroundShellRegistrar {
        let live = Arc::clone(self);
        Arc::new(move |shell_id, cancel| {
            let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.bg_shell_cancels.insert(shell_id, cancel);
        })
    }

    fn kill_background_shell(&self, shell_id: &str) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(tok) = st.bg_shell_cancels.remove(shell_id) {
            tok.cancel();
        }
        if let Some(existing) = st.background_shells.iter_mut().find(|s| s.id == shell_id)
            && existing.status == BackgroundShellStatus::Running
        {
            existing.status = BackgroundShellStatus::Killed;
            existing.ended_at = Some(blirp_core::now_ms());
            existing.can_kill = false;
            let snapshot = st.background_shells.clone();
            self.emit_locked(
                &mut st,
                HarnessEvent::BackgroundShellsUpdated { shells: snapshot },
            );
        }
    }

    fn dismiss_background_shell(&self, shell_id: &str) {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let before = st.background_shells.len();
        st.background_shells
            .retain(|s| s.id != shell_id || s.status == BackgroundShellStatus::Running);
        if st.background_shells.len() != before {
            let snapshot = st.background_shells.clone();
            self.emit_locked(
                &mut st,
                HarnessEvent::BackgroundShellsUpdated { shells: snapshot },
            );
        }
    }
}

type QuotaProbeCache = Arc<tokio::sync::Mutex<Option<(Instant, Option<ProviderQuota>)>>>;
type RuntimeCommandsCache = Arc<RwLock<HashMap<(String, PathBuf), Vec<CustomCommandItem>>>>;

fn canonical_cwd_key(cwd: &Path) -> PathBuf {
    let canon = dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    blirp_core::paths::path_key(&canon)
}

/// Optional callback that supplies extra environment variables (e.g. worktree
/// ports and workspace paths) whenever a persisted session is attached to a
/// live harness worker without explicit `extra_env`.
pub type SessionEnvProvider = Arc<dyn Fn(&Session) -> Vec<(String, String)> + Send + Sync>;

/// Top-level coordinator owning all live native/runtime harness sessions,
/// HTTP client, MCP client pool, and OAuth PKCE state.
#[derive(Clone)]
pub struct HarnessManager {
    paths: Paths,
    store: Arc<Store>,
    config: Arc<RwLock<Config>>,
    http: reqwest::Client,
    mcp: McpManager,
    oauth: Arc<OAuthFlowStore>,
    quota: QuotaTracker,
    claude_quota_proxy: Arc<tokio::sync::OnceCell<Option<Arc<crate::quota::ClaudeQuotaProxy>>>>,
    runtime_commands: RuntimeCommandsCache,
    codex_quota_cache: QuotaProbeCache,
    agy_quota_cache: QuotaProbeCache,
    claude_quota_cache: QuotaProbeCache,
    sessions: Arc<RwLock<HashMap<String, Arc<LiveHarnessSession>>>>,
    server_events: Option<broadcast::Sender<ServerEvent>>,
    session_env_provider: Arc<RwLock<Option<SessionEnvProvider>>>,
}

const COST_BACKFILL_MARKER_KEY: &str = "harness.cost_backfill_v1";

struct BackfillNodeSummary {
    tokens_in: i64,
    tokens_out: i64,
    cache_read: i64,
    cache_write: i64,
    repaired_tokens_in_delta: i64,
    cost_before: f64,
    cost_after: f64,
}

fn backfill_session_tree(
    store: &Store,
    session: Session,
    visited: &mut HashSet<String>,
    updated_count: &mut usize,
) -> BackfillNodeSummary {
    if !visited.insert(session.id.clone()) {
        return BackfillNodeSummary {
            tokens_in: 0,
            tokens_out: 0,
            cache_read: 0,
            cache_write: 0,
            repaired_tokens_in_delta: 0,
            cost_before: 0.0,
            cost_after: 0.0,
        };
    }

    let cost_before = session.cost_usd;
    let mut child_in: i64 = 0;
    let mut child_out: i64 = 0;
    let mut child_cr: i64 = 0;
    let mut child_cw: i64 = 0;
    let mut child_repaired_in_delta: i64 = 0;
    let mut child_cost_before: f64 = 0.0;
    let mut child_cost_after: f64 = 0.0;

    if let Ok(children) = store.list_child_sessions(&session.id) {
        for child in children {
            if child.engine_kind == EngineKind::Pty {
                continue;
            }
            let sub = backfill_session_tree(store, child, visited, updated_count);
            child_in = child_in.saturating_add(sub.tokens_in);
            child_out = child_out.saturating_add(sub.tokens_out);
            child_cr = child_cr.saturating_add(sub.cache_read);
            child_cw = child_cw.saturating_add(sub.cache_write);
            child_repaired_in_delta =
                child_repaired_in_delta.saturating_add(sub.repaired_tokens_in_delta);
            child_cost_before += sub.cost_before;
            child_cost_after += sub.cost_after;
        }
    }

    let mut s = session;
    let mut total_repaired_in_delta = child_repaired_in_delta;
    let mut next_tokens_in = if child_repaired_in_delta > 0
        && s.tokens_in >= child_in.saturating_add(child_repaired_in_delta)
    {
        s.tokens_in.saturating_sub(child_repaired_in_delta)
    } else {
        s.tokens_in
    };

    let own_cost_recorded = (s.cost_usd - child_cost_before).max(0.0);
    let mut own_in = next_tokens_in.saturating_sub(child_in).max(0);
    let own_out = s.tokens_out.saturating_sub(child_out).max(0);
    let own_cr = s.cache_read_tokens.saturating_sub(child_cr).max(0);
    let own_cw = s.cache_write_tokens.saturating_sub(child_cw).max(0);

    if s.provider_id.as_deref() == Some("codex")
        && s.engine_kind == EngineKind::Runtime
        && own_cost_recorded <= 1e-9
        && own_cr > 0
        && own_in >= own_cr
    {
        own_in = own_in.saturating_sub(own_cr);
        next_tokens_in = next_tokens_in.saturating_sub(own_cr).max(0);
        total_repaired_in_delta = total_repaired_in_delta.saturating_add(own_cr);
    }

    let own_usage = crate::ir::UsageReport {
        tokens_in: own_in,
        tokens_out: own_out,
        cache_read: own_cr,
        cache_write: own_cw,
    };
    let provider = s.provider_id.as_deref().unwrap_or(&s.agent);
    let model = s.model_id.as_deref().unwrap_or("");
    let own_cost = if own_cost_recorded <= 1e-9
        && (own_usage.tokens_in > 0
            || own_usage.tokens_out > 0
            || own_usage.cache_read > 0
            || own_usage.cache_write > 0)
    {
        crate::catalog::estimate_cost_for_model(provider, model, &own_usage)
    } else {
        own_cost_recorded
    };

    let new_cost = child_cost_after + own_cost;
    let needs_tokens_update = next_tokens_in != s.tokens_in;
    let needs_cost_update = new_cost > s.cost_usd + 1e-9;
    if (needs_tokens_update || needs_cost_update)
        && let Ok(updated) = store.modify_session(&s.id, |row| {
            if needs_tokens_update {
                row.tokens_in = next_tokens_in;
            }
            if needs_cost_update {
                row.cost_usd = new_cost;
            }
        })
    {
        s = updated;
        *updated_count += 1;
    }

    BackfillNodeSummary {
        tokens_in: s.tokens_in,
        tokens_out: s.tokens_out,
        cache_read: s.cache_read_tokens,
        cache_write: s.cache_write_tokens,
        repaired_tokens_in_delta: total_repaired_in_delta,
        cost_before,
        cost_after: s.cost_usd,
    }
}

/// One-time idempotent backfill for missing `cost_usd` on historical harness
/// sessions (Antigravity, Codex, Gemini, etc.) and historical Codex runtime
/// `tokens_in >= cache_read_tokens` double-counting before pricing.
/// Gated by `harness.cost_backfill_v1` in the `settings` table so steady-state
/// startups are O(1) and unpriced Codex sessions are never stripped twice.
fn backfill_missing_harness_costs(store: &Store) -> usize {
    if store
        .get_setting(COST_BACKFILL_MARKER_KEY)
        .ok()
        .flatten()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return 0;
    }

    let mut visited = HashSet::new();
    let mut updated_count = 0usize;
    let mut cursor: Option<String> = None;

    for _ in 0..1000 {
        let Ok(page) = store.list_sessions(&SessionFilter {
            hide_children: true,
            limit: 500,
            cursor: cursor.clone(),
            ..Default::default()
        }) else {
            break;
        };
        if page.items.is_empty() {
            break;
        }
        for s in page.items {
            if s.engine_kind == EngineKind::Pty {
                continue;
            }
            let _ = backfill_session_tree(store, s, &mut visited, &mut updated_count);
        }
        match page.next_cursor {
            Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
            _ => break,
        }
    }

    let _ = store.set_setting(COST_BACKFILL_MARKER_KEY, &serde_json::Value::Bool(true));
    updated_count
}

impl HarnessManager {
    pub fn new(
        paths: Paths,
        store: Arc<Store>,
        config: Config,
        server_events: Option<broadcast::Sender<ServerEvent>>,
    ) -> Result<Self, AgentError> {
        let backfilled = backfill_missing_harness_costs(&store);
        if backfilled > 0 {
            tracing::info!(
                count = backfilled,
                "backfilled missing harness session costs"
            );
        }
        let http = providers::build_http_client()?;
        let quota_cache = paths.home().join("cache").join("quotas.json");
        Ok(Self {
            paths,
            store,
            config: Arc::new(RwLock::new(config)),
            http,
            mcp: McpManager::new(),
            oauth: Arc::new(OAuthFlowStore::new()),
            quota: QuotaTracker::with_cache_path(quota_cache),
            claude_quota_proxy: Arc::new(tokio::sync::OnceCell::new()),
            runtime_commands: Arc::new(RwLock::new(HashMap::new())),
            codex_quota_cache: Arc::new(tokio::sync::Mutex::new(None)),
            agy_quota_cache: Arc::new(tokio::sync::Mutex::new(None)),
            claude_quota_cache: Arc::new(tokio::sync::Mutex::new(None)),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            server_events,
            session_env_provider: Arc::new(RwLock::new(None)),
        })
    }

    pub fn set_session_env_provider(&self, provider: SessionEnvProvider) {
        *self
            .session_env_provider
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(provider);
    }

    pub fn http_client(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn mcp(&self) -> &McpManager {
        &self.mcp
    }

    pub fn oauth(&self) -> &Arc<OAuthFlowStore> {
        &self.oauth
    }

    pub fn current_config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn update_config(&self, config: Config) {
        *self.config.write().unwrap_or_else(PoisonError::into_inner) = config;
    }

    async fn ensure_claude_quota_proxy_url(&self) -> Option<String> {
        if std::env::var_os("BLIRP_LOOPBACK_ONLY").is_some_and(|v| v == "1")
            || std::env::var_os("ANTHROPIC_BASE_URL").is_some()
            || self
                .current_config()
                .providers
                .get("claude_code")
                .and_then(|p| p.base_url.as_deref())
                .is_some_and(|s| !s.trim().is_empty())
        {
            return None;
        }
        let proxy = self
            .claude_quota_proxy
            .get_or_init(|| {
                let http = self.http.clone();
                let quota_tracker = self.quota.clone();
                let sessions = self.sessions.clone();
                async move {
                    let on_quota: Arc<dyn Fn(ProviderQuota) + Send + Sync> =
                        Arc::new(move |quota| {
                            let quota_tracker = quota_tracker.clone();
                            let sessions = sessions.clone();
                            tokio::task::spawn_blocking(move || {
                                let pid = quota.provider_id.clone();
                                quota_tracker.record(quota.clone());
                                let merged = quota_tracker.get(&pid).unwrap_or(quota);
                                let live_sessions: Vec<Arc<LiveHarnessSession>> = sessions
                                    .read()
                                    .unwrap_or_else(PoisonError::into_inner)
                                    .values()
                                    .cloned()
                                    .collect();
                                for live in live_sessions {
                                    let matches_provider = {
                                        let st = live
                                            .state
                                            .lock()
                                            .unwrap_or_else(PoisonError::into_inner);
                                        st.provider_id == merged.provider_id
                                    };
                                    if matches_provider {
                                        live.emit(HarnessEvent::QuotaUpdated {
                                            quota: merged.clone(),
                                        });
                                    }
                                }
                            });
                        });
                    match crate::quota::ClaudeQuotaProxy::start(
                        http,
                        "https://api.anthropic.com".to_string(),
                        on_quota,
                    )
                    .await
                    {
                        Ok(p) => Some(Arc::new(p)),
                        Err(e) => {
                            tracing::debug!(error = %e, "failed to start claude quota proxy");
                            None
                        }
                    }
                }
            })
            .await;
        proxy.as_ref().map(|p| p.base_url().to_string())
    }

    async fn claude_proxy_extra_env(
        &self,
        provider_id: &str,
        extra_env: Vec<(String, String)>,
    ) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = extra_env
            .into_iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("BLIRP_MCP_CONTROL"))
            .collect();
        if provider_id == "claude_code"
            && !out
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("ANTHROPIC_BASE_URL"))
            && let Some(url) = self.ensure_claude_quota_proxy_url().await
        {
            out.push(("ANTHROPIC_BASE_URL".to_string(), url));
        }
        out
    }

    fn record_runtime_commands(
        &self,
        provider_id: &str,
        cwd: &Path,
        commands: Vec<CustomCommandItem>,
    ) {
        if commands.is_empty() {
            return;
        }
        let key = (provider_id.to_string(), canonical_cwd_key(cwd));
        let mut map = self
            .runtime_commands
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        map.insert(key, commands);
    }

    /// Return the latest runtime-advertised slash commands observed for
    /// `(provider_id, cwd)`.
    pub fn runtime_commands_for_session(
        &self,
        provider_id: &str,
        cwd: &Path,
    ) -> Vec<CustomCommandItem> {
        let key = (provider_id.to_string(), canonical_cwd_key(cwd));
        self.runtime_commands
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
            .unwrap_or_default()
    }

    /// Connect/reconnect configured MCP servers from the current config.
    pub async fn sync_mcp(&self) {
        let cfg = self.current_config();
        self.mcp.sync_from_config(&cfg.mcp).await;
    }

    /// Build a session-scoped MCP overview for `cwd` (global + `.blirp/mcp.json`/`.mcp.json`).
    pub async fn session_mcp_overview(&self, cwd: &Path) -> SessionMcpOverview {
        let cfg = self.current_config();
        self.mcp.session_overview(cwd, &cfg).await
    }

    /// Reconnect global and project-scoped MCP servers for `cwd`, returning the refreshed overview.
    pub async fn reconnect_session_mcp(&self, cwd: &Path) -> SessionMcpOverview {
        let cfg = self.current_config();
        self.mcp.reconnect_for_cwd(cwd, &cfg).await;
        self.mcp.session_overview(cwd, &cfg).await
    }

    /// Build the unified providers + models + MCP overview for `GET /api/providers`,
    /// optionally bypassing on-disk model catalog caches when `force_refresh` is true.
    pub async fn providers_overview_with_refresh(&self, force_refresh: bool) -> ProvidersOverview {
        let cfg = self.current_config();
        let mcp_statuses = self.mcp.statuses().await;
        build_providers_overview_with_refresh(
            &self.paths,
            &cfg,
            &self.http,
            mcp_statuses,
            force_refresh,
        )
        .await
    }

    /// Build the unified providers + models + MCP overview for `GET /api/providers`.
    pub async fn providers_overview(&self) -> ProvidersOverview {
        self.providers_overview_with_refresh(false).await
    }

    /// Number of currently live harness sessions managed in memory.
    pub fn live_count(&self) -> usize {
        self.sessions
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Look up an already-live harness session by id.
    pub fn get_live(&self, session_id: &str) -> Option<Arc<LiveHarnessSession>> {
        self.sessions
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session_id)
            .cloned()
    }

    /// Start and attach a live harness session, optionally queueing an initial prompt.
    pub fn start_session(
        &self,
        req: StartHarnessSession,
    ) -> Result<StartHarnessResult, AgentError> {
        let sid = req.session.id.clone();
        let live = Arc::new(LiveHarnessSession::new_with_env(
            &self.store,
            &req.session,
            req.cwd,
            req.inject_memory,
            req.handoff_markdown,
            req.extra_env,
        ));

        {
            let mut map = self
                .sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            map.insert(sid.clone(), live.clone());
        }

        self.spawn_worker(live.clone());

        if let Some(prompt) = req.initial_prompt.filter(|p| !p.trim().is_empty()) {
            live.enqueue_prompt(prompt, Vec::new(), PromptQueueMode::Queue);
        }

        let session = self.store.get_session(&sid)?.unwrap_or(req.session);
        self.notify_session_updated(&session);
        Ok(StartHarnessResult { session })
    }

    /// Ensure a persisted native/runtime session has a live worker attached
    /// (for resuming an idle/completed harness session from the UI).
    pub fn ensure_live_session(
        &self,
        session_id: &str,
    ) -> Result<Arc<LiveHarnessSession>, AgentError> {
        self.ensure_live_session_with_env(session_id, Vec::new())
    }

    /// Ensure a persisted native/runtime session has a live worker attached,
    /// injecting extra_env when creating a new live worker.
    pub fn ensure_live_session_with_env(
        &self,
        session_id: &str,
        extra_env: Vec<(String, String)>,
    ) -> Result<Arc<LiveHarnessSession>, AgentError> {
        if let Some(existing) = self.get_live(session_id) {
            return Ok(existing);
        }
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| AgentError::SessionNotFound(session_id.to_string()))?;
        if session.engine_kind == EngineKind::Pty {
            return Err(AgentError::Invalid(
                "cannot attach harness worker to a PTY session".into(),
            ));
        }
        if is_managed_child_session(&session) {
            return Err(AgentError::Invalid(
                "subagent transcripts are read-only and cannot be resumed".into(),
            ));
        }
        let updated = self.store.modify_session(session_id, |s| {
            if !s.status.is_live() {
                s.status = SessionStatus::Idle;
                s.ended_at = None;
                s.stopped_by_user = false;
                s.last_activity_at = blirp_core::now_ms();
            }
        })?;
        let cwd = PathBuf::from(&updated.cwd);
        let cfg = self.current_config();
        let extra_env = if extra_env.is_empty() {
            let provider = self
                .session_env_provider
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            provider.map(|p| p(&updated)).unwrap_or_default()
        } else {
            extra_env
        };
        let live = Arc::new(LiveHarnessSession::new_with_env(
            &self.store,
            &updated,
            cwd,
            cfg.memory.inject,
            None,
            extra_env,
        ));
        {
            let mut map = self
                .sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            map.insert(session_id.to_string(), live.clone());
        }
        self.spawn_worker(live.clone());
        self.notify_session_updated(&updated);
        Ok(live)
    }

    /// Build a read-only historical snapshot for an ended (non-live) native/runtime
    /// session without resurrecting it or spawning a worker.
    pub fn historical_snapshot(
        &self,
        session_id: &str,
    ) -> Result<(HarnessServerMessage, SessionStatus), AgentError> {
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| AgentError::SessionNotFound(session_id.to_string()))?;
        if session.engine_kind == EngineKind::Pty {
            return Err(AgentError::Invalid(
                "PTY sessions do not have a harness snapshot".into(),
            ));
        }
        let status = session.status;
        let board = self.store.get_harness_board(session_id).unwrap_or_default();
        let events = load_session_events(&self.store, session_id);
        let last_seq = events.last().map_or(0, |e| e.seq);
        let capabilities = capabilities_for_provider(
            session.engine_kind,
            session.provider_id.as_deref().unwrap_or_default(),
        );
        Ok((
            HarnessServerMessage::Snapshot {
                session,
                board,
                pending_approvals: Vec::new(),
                events,
                last_seq,
                queued_prompts: Vec::new(),
                subagent_ids: self
                    .store
                    .list_child_session_ids(session_id)
                    .unwrap_or_default(),
                loops: Vec::new(),
                background_shells: Vec::new(),
                capabilities,
            },
            status,
        ))
    }

    /// Dispatch a WebSocket [`HarnessClientMessage`] for `session_id`.
    pub async fn handle_client_message(
        &self,
        session_id: &str,
        msg: HarnessClientMessage,
    ) -> Result<(), AgentError> {
        let live = if let Some(live) = self.get_live(session_id) {
            live
        } else {
            let stored = self
                .store
                .get_session(session_id)?
                .ok_or_else(|| AgentError::SessionNotFound(session_id.to_string()))?;
            if is_managed_child_session(&stored) {
                return match msg {
                    HarnessClientMessage::CancelTurn => Ok(()),
                    _ => Err(AgentError::Invalid(
                        "completed subagent transcript is read-only".into(),
                    )),
                };
            }
            self.ensure_live_session(session_id)?
        };
        if live.managed_by_parent
            && matches!(
                msg,
                HarnessClientMessage::SwitchModel { .. }
                    | HarnessClientMessage::SetEffort { .. }
                    | HarnessClientMessage::SetPermissionMode { .. }
                    | HarnessClientMessage::SetCodeMode { .. }
                    | HarnessClientMessage::Compact { .. }
                    | HarnessClientMessage::CreateLoop { .. }
                    | HarnessClientMessage::CancelLoop { .. }
                    | HarnessClientMessage::RemoveQueuedPrompt { .. }
                    | HarnessClientMessage::SteerQueuedPrompt { .. }
            )
        {
            return Err(AgentError::Invalid(
                "action not allowed on subagent session".into(),
            ));
        }
        if live.externally_managed
            && matches!(
                msg,
                HarnessClientMessage::SendPrompt { .. } | HarnessClientMessage::CancelTurn
            )
        {
            return Err(AgentError::Invalid(
                "action not allowed on external subagent session".into(),
            ));
        }
        match msg {
            HarnessClientMessage::SendPrompt {
                text,
                attachments,
                mode,
            } => {
                if text.trim().is_empty() && attachments.is_empty() {
                    return Err(AgentError::Invalid("prompt text is empty".into()));
                }
                if live.managed_by_parent {
                    if let Some((provider_id, model_id, steer_text, steer_attachments)) =
                        live.steer_running_only(text, attachments)?
                    {
                        self.persist_runtime_steer(
                            session_id,
                            &provider_id,
                            &model_id,
                            &steer_text,
                            &steer_attachments,
                        );
                    }
                    return Ok(());
                }
                if let Some((provider_id, model_id, steer_text, steer_attachments)) =
                    live.enqueue_prompt_checked(text, attachments, mode)
                {
                    self.persist_runtime_steer(
                        session_id,
                        &provider_id,
                        &model_id,
                        &steer_text,
                        &steer_attachments,
                    );
                }
                Ok(())
            }
            HarnessClientMessage::CancelTurn => {
                if live.managed_by_parent {
                    live.stop();
                } else {
                    live.cancel_turn();
                }
                Ok(())
            }
            HarnessClientMessage::Approve {
                request_id,
                decision,
                message,
            } => {
                let _ = live.resolve_approval(&request_id, decision, message);
                Ok(())
            }
            HarnessClientMessage::SwitchModel {
                provider_id,
                model_id,
            } => {
                let _ = self.switch_model(session_id, &provider_id, &model_id)?;
                Ok(())
            }
            HarnessClientMessage::SetEffort { effort } => {
                live.set_effort(&self.store, effort)?;
                if let Ok(Some(s)) = self.store.get_session(session_id) {
                    self.notify_session_updated(&s);
                }
                Ok(())
            }
            HarnessClientMessage::SetPermissionMode { mode } => {
                live.set_permission_mode(&self.store, mode)?;
                if let Ok(Some(s)) = self.store.get_session(session_id) {
                    self.notify_session_updated(&s);
                }
                Ok(())
            }
            HarnessClientMessage::SetCodeMode { enabled } => {
                live.set_code_mode(&self.store, enabled)?;
                if let Ok(Some(s)) = self.store.get_session(session_id) {
                    self.notify_session_updated(&s);
                }
                Ok(())
            }
            HarnessClientMessage::Compact { focus } => {
                self.compact_session(session_id, focus.as_deref()).await
            }
            HarnessClientMessage::RemoveQueuedPrompt { index } => {
                let _ = live.remove_queued_prompt(index);
                Ok(())
            }
            HarnessClientMessage::SteerQueuedPrompt { index } => {
                if let Some((provider_id, model_id, steer_text, steer_attachments)) =
                    live.steer_queued_prompt_checked(index)
                {
                    self.persist_runtime_steer(
                        session_id,
                        &provider_id,
                        &model_id,
                        &steer_text,
                        &steer_attachments,
                    );
                }
                Ok(())
            }
            HarnessClientMessage::CancelSubagent { subagent_id } => {
                if let Ok(Some(child_session)) = self.store.get_session(&subagent_id)
                    && child_session.parent_session_id.as_deref() == Some(session_id)
                    && (child_session.origin == SessionOrigin::External
                        || child_session.agent.starts_with("subagent:")
                        || child_session.agent.starts_with("review:")
                        || child_session.spawned_by_tool_call_id.is_some())
                    && let Some(child) = self.get_live(&subagent_id)
                    && child.managed_by_parent
                    && !child.externally_managed
                {
                    child.stop();
                }
                Ok(())
            }
            HarnessClientMessage::SendSubagentMessage { subagent_id, text } => {
                let trimmed = text.trim().to_string();
                if trimmed.is_empty() {
                    return Ok(());
                }
                let child_session = self
                    .store
                    .get_session(&subagent_id)?
                    .ok_or_else(|| AgentError::SessionNotFound(subagent_id.clone()))?;
                if child_session.parent_session_id.as_deref() != Some(session_id) {
                    return Err(AgentError::Invalid(
                        "subagent does not belong to this session".into(),
                    ));
                }
                let Some(child) = self.get_live(&subagent_id) else {
                    return Err(AgentError::Invalid(
                        "completed subagent transcript is read-only".into(),
                    ));
                };
                if child.externally_managed {
                    return Err(AgentError::Invalid(
                        "external subagent sessions are read-only".into(),
                    ));
                }
                if let Some((pid, mid, steer_text, steer_att)) =
                    child.steer_running_only(trimmed, Vec::new())?
                {
                    self.persist_runtime_steer(&subagent_id, &pid, &mid, &steer_text, &steer_att);
                }
                Ok(())
            }
            HarnessClientMessage::CreateLoop {
                interval_secs,
                prompt,
            } => self.create_loop(session_id, interval_secs, prompt),
            HarnessClientMessage::CancelLoop { loop_id } => {
                self.cancel_loop(session_id, loop_id.as_deref())
            }
            HarnessClientMessage::KillBackgroundShell { shell_id } => {
                live.kill_background_shell(&shell_id);
                Ok(())
            }
            HarnessClientMessage::DismissBackgroundShell { shell_id } => {
                live.dismiss_background_shell(&shell_id);
                Ok(())
            }
        }
    }

    /// Create and start a recurring `/loop` schedule scoped to `session_id`.
    /// Immediately queues the first run and schedules subsequent ticks until
    /// cancelled, session stopped, or 3-day auto-expiry.
    pub fn create_loop(
        &self,
        session_id: &str,
        interval_secs: Option<u64>,
        prompt: String,
    ) -> Result<(), AgentError> {
        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() {
            return Err(AgentError::Invalid("loop prompt cannot be empty".into()));
        }
        let live = self.ensure_live_session(session_id)?;
        let interval = crate::loops::normalize_interval_secs(interval_secs);
        let now = blirp_core::now_ms();
        let loop_id = blirp_core::new_id();
        let loop_cancel = live.session_cancel.child_token();
        let jitter_ms = crate::loops::compute_jitter_ms(&loop_id, interval, 1);
        let next_run_at =
            now.saturating_add(i64::try_from(interval * 1000 + jitter_ms).unwrap_or(600_000));
        let expires_at = now.saturating_add(crate::loops::DEFAULT_LOOP_EXPIRY_MS);

        let info = blirp_core::model::SessionLoop {
            id: loop_id.clone(),
            interval_secs: interval,
            prompt: trimmed.clone(),
            created_at: now,
            next_run_at,
            expires_at,
            run_count: 1,
        };

        {
            let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.loops.len() >= crate::loops::MAX_LOOPS_PER_SESSION {
                return Err(AgentError::Invalid(format!(
                    "at most {} active loops per session",
                    crate::loops::MAX_LOOPS_PER_SESSION
                )));
            }
            st.loops.push(ActiveSessionLoop {
                info: info.clone(),
                cancel: loop_cancel.clone(),
            });
            let snapshot: Vec<blirp_core::model::SessionLoop> =
                st.loops.iter().map(|l| l.info.clone()).collect();
            live.emit_locked(&mut st, HarnessEvent::LoopsUpdated { loops: snapshot });
        }

        // Fire the first run immediately (matches Claude Code /loop semantics).
        live.enqueue_prompt_with_source(
            trimmed.clone(),
            Vec::new(),
            PromptQueueMode::Queue,
            PromptSource::Loop,
        );

        // Spawn background ticker tied to loop_cancel (child of session_cancel).
        let live_bg = live.clone();
        let id_bg = loop_id;
        let prompt_bg = trimmed;
        tokio::spawn(async move {
            let mut run_count: u32 = 1;
            let mut next_ts = next_run_at;
            loop {
                let wait_ms = (next_ts - blirp_core::now_ms()).max(1_000) as u64;
                tokio::select! {
                    biased;
                    () = loop_cancel.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                }
                let tick_now = blirp_core::now_ms();
                if tick_now >= expires_at {
                    let mut st = live_bg.state.lock().unwrap_or_else(PoisonError::into_inner);
                    st.loops.retain(|l| l.info.id != id_bg);
                    let snapshot = st.loops.iter().map(|l| l.info.clone()).collect();
                    live_bg.emit_locked(&mut st, HarnessEvent::LoopsUpdated { loops: snapshot });
                    break;
                }
                run_count = run_count.saturating_add(1);
                let next_jitter = crate::loops::compute_jitter_ms(&id_bg, interval, run_count);
                next_ts = tick_now.saturating_add(
                    i64::try_from(interval * 1000 + next_jitter).unwrap_or(600_000),
                );
                {
                    let mut st = live_bg.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(slot) = st.loops.iter_mut().find(|l| l.info.id == id_bg) {
                        slot.info.run_count = run_count;
                        slot.info.next_run_at = next_ts;
                    } else {
                        break;
                    }
                    let snapshot = st.loops.iter().map(|l| l.info.clone()).collect();
                    live_bg.emit_locked(&mut st, HarnessEvent::LoopsUpdated { loops: snapshot });
                }
                live_bg.enqueue_prompt_with_source(
                    prompt_bg.clone(),
                    Vec::new(),
                    PromptQueueMode::Queue,
                    PromptSource::Loop,
                );
            }
        });

        Ok(())
    }

    /// Cancel one loop (by id) or all loops (`loop_id == None`) on `session_id`.
    pub fn cancel_loop(&self, session_id: &str, loop_id: Option<&str>) -> Result<(), AgentError> {
        let live = self.ensure_live_session(session_id)?;
        let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
        match loop_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(target) => {
                for l in &st.loops {
                    if l.info.id == target || l.info.id.starts_with(target) {
                        l.cancel.cancel();
                    }
                }
                st.loops
                    .retain(|l| l.info.id != target && !l.info.id.starts_with(target));
            }
            None => {
                for l in &st.loops {
                    l.cancel.cancel();
                }
                st.loops.clear();
            }
        }
        let snapshot = st.loops.iter().map(|l| l.info.clone()).collect();
        live.emit_locked(&mut st, HarnessEvent::LoopsUpdated { loops: snapshot });
        Ok(())
    }

    fn persist_runtime_steer(
        &self,
        session_id: &str,
        provider_id: &str,
        model_id: &str,
        text: &str,
        attachments: &[String],
    ) {
        let segment_id = blirp_core::new_id();
        let canonical_json = serde_json::to_string(&CanonicalMessage::user_text(text))
            .unwrap_or_else(|_| "{}".into());
        let turn = StoredTurn {
            session_id: session_id.to_string(),
            turn_seq: -1,
            segment_id,
            engine_kind: "runtime".into(),
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            role: "user".into(),
            canonical_json,
            created_at: blirp_core::now_ms(),
        };
        let user_turn_seq = self.store.append_harness_turn(&turn).unwrap_or(0);
        if let Ok(seq) = self.store.next_event_seq(session_id) {
            let _ = self.store.insert_event(Event {
                session_id: session_id.to_string(),
                seq,
                ts: blirp_core::now_ms(),
                kind: EventKind::User,
                text: redact(text).into_owned(),
                meta: Some(serde_json::json!({
                    "turn_seq": user_turn_seq,
                    "attachments": attachments,
                    "steer": true,
                })),
            });
        }
    }

    /// Switch provider/model mid-session (`SwitchCoordinator`).
    ///
    /// - Fresh sessions with no conversation history use `SwitchMode::Initial`
    ///   without generating a handoff summary (preserving any explicit
    ///   pre-existing `pending_handoff`, such as from a forked session).
    /// - Native -> Native uses seamless `SwitchMode::NativeIr` (replaying the
    ///   canonical IR with provider-aware projection).
    /// - Crossing Native <-> Runtime or Runtime <-> Runtime uses
    ///   `SwitchMode::HandoffBridge`, preparing a structured handoff summary
    ///   for the next turn and resetting `external_session_id`.
    pub fn switch_model(
        &self,
        session_id: &str,
        to_provider: &str,
        to_model: &str,
    ) -> Result<SwitchMode, AgentError> {
        if to_provider.trim().is_empty() || to_model.trim().is_empty() {
            return Err(AgentError::Invalid(
                "provider_id and model_id must not be empty".into(),
            ));
        }
        let live = self.ensure_live_session(session_id)?;
        let cfg = self.current_config();
        let target_engine = if is_native_provider(to_provider, &cfg) {
            EngineKind::Native
        } else {
            EngineKind::Runtime
        };

        let (from_provider, from_model, from_engine) = {
            let st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
            (st.provider_id.clone(), st.model_id.clone(), st.engine_kind)
        };

        let has_history = {
            let st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.running_turn
                || st.external_session_id.is_some()
                || st.snapshot_events.iter().any(|e| {
                    matches!(
                        e.event,
                        HarnessEvent::UserMessage { .. }
                            | HarnessEvent::TurnStarted { .. }
                            | HarnessEvent::TextDelta { .. }
                            | HarnessEvent::ToolCallStarted { .. }
                            | HarnessEvent::TurnFinished { .. }
                            | HarnessEvent::Compacted { .. }
                    )
                })
        } || self
            .store
            .user_prompt_events(session_id, 1)
            .map(|v| !v.is_empty())
            .unwrap_or(false)
            || self
                .store
                .recent_events(session_id, 20)
                .map(|v| v.iter().any(|e| e.kind != EventKind::System))
                .unwrap_or(false);

        let mode = if !has_history {
            SwitchMode::Initial
        } else if from_engine == EngineKind::Native && target_engine == EngineKind::Native {
            SwitchMode::NativeIr
        } else if from_engine == EngineKind::Runtime
            && target_engine == EngineKind::Runtime
            && from_provider == to_provider
        {
            SwitchMode::SameRuntime
        } else {
            SwitchMode::HandoffBridge
        };

        let handoff = if mode == SwitchMode::HandoffBridge {
            self.store
                .get_session(session_id)?
                .map(|s| build_handoff_markdown(&self.store, &s))
        } else {
            None
        };

        {
            let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.engine_kind = target_engine;
            st.provider_id = to_provider.to_string();
            st.model_id = to_model.to_string();
            match mode {
                SwitchMode::HandoffBridge => {
                    st.external_session_id = None;
                    st.acp_code_mode_announced = None;
                    st.last_context_used = 0;
                    st.pending_handoff = handoff;
                }
                SwitchMode::Initial => {
                    st.external_session_id = None;
                    st.acp_code_mode_announced = None;
                    st.last_context_used = 0;
                }
                SwitchMode::NativeIr | SwitchMode::SameRuntime => {}
            }
        }

        let new_limit = lookup_model(to_provider, to_model).map_or_else(
            || crate::catalog::infer_context_limit(to_provider, to_model),
            |m| m.context_limit,
        );
        let updated = self.store.modify_session(session_id, |s| {
            s.engine_kind = target_engine;
            s.provider_id = Some(to_provider.to_string());
            s.model_id = Some(to_model.to_string());
            if matches!(mode, SwitchMode::HandoffBridge | SwitchMode::Initial) {
                s.agent_session_id = None;
            }
            if new_limit > 0 {
                s.context_limit = new_limit;
            }
            s.last_activity_at = blirp_core::now_ms();
        })?;

        live.emit(HarnessEvent::ModelSwitched {
            from_provider,
            from_model,
            to_provider: to_provider.to_string(),
            to_model: to_model.to_string(),
            mode,
            to_context_limit: new_limit,
        });
        self.notify_session_updated(&updated);
        Ok(mode)
    }

    /// Manually compact a session's conversation history across native and CLI
    /// runtimes (`claude_code`, `codex`, and ACP/handoff fallback).
    pub async fn compact_session(
        &self,
        session_id: &str,
        focus: Option<&str>,
    ) -> Result<(), AgentError> {
        let live = self.ensure_live_session(session_id)?;
        let (provider_id, model_id, engine_kind, external_session_id, running_turn) = {
            let st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                st.provider_id.clone(),
                st.model_id.clone(),
                st.engine_kind,
                st.external_session_id.clone(),
                st.running_turn,
            )
        };
        if running_turn {
            return Err(AgentError::Invalid(
                "cannot compact while a turn is in progress; wait or cancel first".into(),
            ));
        }

        let cfg = self.current_config();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let live_forward = live.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let _ = live_forward.emit(ev);
            }
        });

        let compact_res: Result<(), AgentError> = if engine_kind == EngineKind::Native {
            let (secret, _, _) = resolve_provider_secret(&self.paths, &provider_id);
            compact::compact_session(
                &self.http,
                &self.store,
                &cfg,
                session_id,
                &provider_id,
                &model_id,
                secret.as_deref(),
                focus,
                &tx,
                live.session_cancel.child_token(),
            )
            .await
            .map(|_| ())
            .map_err(AgentError::from)
        } else {
            let prior_context_used = self
                .store
                .get_session(session_id)
                .ok()
                .flatten()
                .map_or(0, |s| s.context_used);
            let native_rt_res = if let Some(ext_sid) = external_session_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                let extra_env = self
                    .claude_proxy_extra_env(&provider_id, live.extra_env.clone())
                    .await;
                crate::runtimes::compact_runtime_session(
                    &provider_id,
                    &cfg,
                    &live.cwd,
                    ext_sid,
                    (!model_id.is_empty()).then_some(model_id.as_str()),
                    focus,
                    prior_context_used,
                    &extra_env,
                    Some(self.quota.clone()),
                    live.session_cancel.child_token(),
                )
                .await
                .map_err(|e| AgentError::Invalid(format!("runtime compaction failed: {e}")))?
            } else {
                None
            };

            if let Some(rt) = native_rt_res {
                let now = blirp_core::now_ms();
                for q in rt.quota_updates {
                    let pid = q.provider_id.clone();
                    self.quota.record(q.clone());
                    let merged = self.quota.get(&pid).unwrap_or(q);
                    let _ = tx.send(HarnessEvent::QuotaUpdated { quota: merged });
                }
                let _ = self.store.modify_session(session_id, |s| {
                    s.compacted_at = Some(now);
                    s.context_near_full_at = None;
                    s.context_used = rt.after_tokens;
                    s.last_activity_at = now;
                });
                if let Ok(seq) = self.store.next_event_seq(session_id) {
                    let _ = self.store.insert_event(Event {
                        session_id: session_id.to_string(),
                        seq,
                        ts: now,
                        kind: EventKind::Summary,
                        text: redact(&rt.summary_preview).into_owned(),
                        meta: Some(serde_json::json!({
                            "compacted": true,
                            "before_tokens": rt.before_tokens,
                            "after_tokens": rt.after_tokens,
                        })),
                    });
                }
                let _ = tx.send(HarnessEvent::Compacted {
                    before_tokens: rt.before_tokens,
                    after_tokens: rt.after_tokens,
                    summary_preview: rt.summary_preview,
                });
                Ok(())
            } else {
                match compact::compact_runtime_handoff(
                    &self.store,
                    session_id,
                    &provider_id,
                    &model_id,
                    prior_context_used,
                    focus,
                    &tx,
                ) {
                    Ok(res) => {
                        let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
                        st.external_session_id = None;
                        st.acp_code_mode_announced = None;
                        st.last_context_used = 0;
                        st.pending_handoff = Some(format!(
                            "[Compacted earlier conversation summary]\n\n{}",
                            res.summary
                        ));
                        Ok(())
                    }
                    Err(e) => Err(AgentError::from(e)),
                }
            }
        };

        drop(tx);
        let _ = forwarder.await;

        compact_res?;
        live.code_mode_runtime.reset().await;
        if let Ok(Some(s)) = self.store.get_session(session_id) {
            self.notify_session_updated(&s);
        }
        Ok(())
    }

    /// Aggregate all file edits made during `session_id` into a [`SessionDiff`].
    pub fn session_diff(&self, session_id: &str) -> Result<SessionDiff, AgentError> {
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| AgentError::SessionNotFound(session_id.to_string()))?;
        let cwd = PathBuf::from(&session.cwd);
        let checkpoints = self.store.list_harness_checkpoints(session_id)?;

        // Checkpoints are newest-first; group by path keeping the earliest pre_blob
        // as the baseline and the newest checkpoint_id for one-click revert.
        let mut by_path: BTreeMap<String, (Option<String>, Option<Vec<u8>>)> = BTreeMap::new();
        for cp in &checkpoints {
            let entry = by_path
                .entry(cp.path.clone())
                .or_insert_with(|| (Some(cp.id.clone()), cp.pre_blob.clone()));
            // Overwrite baseline with older checkpoint's pre_blob as we iterate newest->oldest.
            entry.1 = cp.pre_blob.clone();
        }

        let mut files = Vec::new();
        let mut total_added: u32 = 0;
        let mut total_removed: u32 = 0;

        for (rel_path, (latest_cp_id, baseline_blob)) in by_path {
            let old_text = baseline_blob
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            let resolved = resolve_against_cwd(&cwd, Path::new(&rel_path));
            let new_text = std::fs::read(&resolved)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            let diff = compute_diff_default(&old_text, &new_text);
            if diff.hunks.is_empty() {
                continue;
            }
            total_added = total_added.saturating_add(diff.lines_added);
            total_removed = total_removed.saturating_add(diff.lines_removed);
            files.push(SessionDiffFile {
                path: rel_path,
                checkpoint_id: latest_cp_id,
                lines_added: diff.lines_added,
                lines_removed: diff.lines_removed,
                hunks: diff.hunks,
            });
        }

        Ok(SessionDiff {
            session_id: session_id.to_string(),
            files,
            total_added,
            total_removed,
        })
    }

    /// Revert one pre-edit file checkpoint for `session_id`.
    pub fn revert_checkpoint(
        &self,
        session_id: &str,
        checkpoint_id: &str,
    ) -> Result<RevertCheckpointResponse, AgentError> {
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| AgentError::SessionNotFound(session_id.to_string()))?;
        let cwd = PathBuf::from(&session.cwd);
        revert_checkpoint(
            &self.store,
            session_id,
            &cwd,
            self.paths.home(),
            checkpoint_id,
        )
        .map_err(AgentError::Revert)
    }

    /// Resolve a pending approval on a live session directly by session id
    /// (for HTTP clients such as the Attention Inbox without an open WS).
    pub fn resolve_approval_by_session(
        &self,
        session_id: &str,
        request_id: &str,
        decision: ApprovalDecision,
        message: Option<String>,
    ) -> Result<(), AgentError> {
        let live = self
            .get_live(session_id)
            .ok_or_else(|| AgentError::SessionNotFound(session_id.to_string()))?;
        if !live.resolve_approval(request_id, decision, message) {
            return Err(AgentError::Invalid(format!(
                "approval request `{request_id}` not found"
            )));
        }
        Ok(())
    }

    /// Return all live/waiting sessions requiring user attention (pending tool
    /// approvals, `ask_user` prompts, or `SessionStatus::Waiting`).
    pub fn attention_items(&self) -> Vec<AttentionItem> {
        let live_sessions: Vec<Arc<LiveHarnessSession>> = self
            .sessions
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();

        let mut seen: HashSet<String> = HashSet::new();
        let mut items = Vec::new();

        for live in live_sessions {
            if live.managed_by_parent {
                continue;
            }
            let pending = live.gate.pending_approvals();
            let stored = self.store.get_session(&live.session_id).ok().flatten();
            let is_waiting = stored
                .as_ref()
                .is_some_and(|s| s.status == SessionStatus::Waiting);
            if pending.is_empty() && !is_waiting {
                continue;
            }
            seen.insert(live.session_id.clone());
            let (machine_id, title, status, updated_at) = match stored {
                Some(s) => (
                    s.machine_id,
                    s.title.unwrap_or_else(|| s.agent.clone()),
                    if !pending.is_empty() {
                        SessionStatus::Waiting
                    } else {
                        s.status
                    },
                    s.last_activity_at,
                ),
                None => (
                    String::new(),
                    live.session_id.clone(),
                    SessionStatus::Waiting,
                    pending
                        .last()
                        .map_or_else(blirp_core::now_ms, |p| p.created_at),
                ),
            };
            items.push(AttentionItem {
                session_id: live.session_id.clone(),
                project_id: live.project_id.clone(),
                machine_id,
                title,
                status,
                pending_approvals: pending,
                updated_at,
            });
        }

        if let Ok(page) = self.store.list_sessions(&SessionFilter {
            status: Some(SessionStatus::Waiting),
            limit: 100,
            ..Default::default()
        }) {
            for s in page.items {
                if !seen.insert(s.id.clone()) {
                    continue;
                }
                items.push(AttentionItem {
                    session_id: s.id,
                    project_id: s.project_id,
                    machine_id: s.machine_id,
                    title: s.title.unwrap_or_else(|| s.agent.clone()),
                    status: s.status,
                    pending_approvals: Vec::new(),
                    updated_at: s.last_activity_at,
                });
            }
        }

        items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        items
    }

    /// Atomically rewind a session's code checkpoints and/or conversation turns
    /// to `req.target_turn_seq`, or fork a new session through `req.target_turn_seq`.
    pub fn rewind_session(
        &self,
        session_id: &str,
        req: RewindRequest,
    ) -> Result<RewindResponse, AgentError> {
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| AgentError::SessionNotFound(session_id.to_string()))?;

        if let Some(live) = self.get_live(session_id) {
            let is_running = {
                let st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.running_turn
            };
            if is_running {
                return Err(AgentError::Invalid(
                    "Cannot rewind while a turn is running; cancel the turn first.".into(),
                ));
            }
        }

        if req.fork {
            let now = blirp_core::now_ms();
            let fork_id = blirp_core::new_id();
            let base_title = session.title.as_deref().unwrap_or("Session");
            let forked = Session {
                id: fork_id.clone(),
                project_id: session.project_id.clone(),
                machine_id: session.machine_id.clone(),
                agent: session.agent.clone(),
                agent_session_id: None,
                origin: SessionOrigin::Blirp,
                cwd: session.cwd.clone(),
                title: Some(format!("{base_title} (fork)")),
                status: SessionStatus::Idle,
                branch: session.branch.clone(),
                worktree: session.worktree.clone(),
                transcript_path: None,
                started_at: now,
                ended_at: None,
                last_activity_at: now,
                exit_code: None,
                summary: None,
                distilled_through_seq: -1,
                tokens_in: 0,
                tokens_out: 0,
                cost_usd: 0.0,
                parent_session_id: Some(session_id.to_string()),
                stopped_by_user: false,
                title_updated_at: 0,
                project_updated_at: 0,
                compacted_at: None,
                context_near_full_at: None,
                engine_kind: session.engine_kind,
                provider_id: session.provider_id.clone(),
                model_id: session.model_id.clone(),
                effort: session.effort,
                permission_mode: session.permission_mode,
                context_used: 0,
                context_limit: session.context_limit,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                spawned_by_tool_call_id: None,
                agent_type: None,
                code_mode: session.code_mode,
            };
            self.store.insert_session(&forked)?;
            let _ = self.store.clone_harness_turns_through(
                session_id,
                &fork_id,
                req.target_turn_seq,
            )?;
            self.notify_session_updated(&forked);
            return Ok(RewindResponse {
                session_id: session_id.to_string(),
                restored_files: Vec::new(),
                removed_turns: 0,
                forked_session: Some(forked),
            });
        }

        let mut restored_files = Vec::new();
        let mut restored_set: HashSet<String> = HashSet::new();
        let mut removed_turns: i64 = 0;

        if req.restore_code {
            let cwd = PathBuf::from(&session.cwd);
            let checkpoints = self
                .store
                .list_harness_checkpoints_after(session_id, req.target_turn_seq)?;

            // Checkpoints are ordered newest-first; applying each restores files
            // in reverse chronological order back to their pre-turn state.
            for cp in checkpoints {
                let resolved =
                    ensure_safe_restore_target(&cwd, Path::new(&cp.path), self.paths.home())
                        .map_err(AgentError::Revert)?;
                match cp.pre_blob {
                    Some(bytes) => {
                        if let Some(parent) = resolved.parent() {
                            std::fs::create_dir_all(parent).map_err(|e| {
                                AgentError::Revert(format!(
                                    "failed to create directory {}: {e}",
                                    parent.display()
                                ))
                            })?;
                        }
                        std::fs::write(&resolved, &bytes).map_err(|e| {
                            AgentError::Revert(format!(
                                "failed to restore {}: {e}",
                                resolved.display()
                            ))
                        })?;
                    }
                    None => match std::fs::remove_file(&resolved) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(AgentError::Revert(format!(
                                "failed to remove {}: {e}",
                                resolved.display()
                            )));
                        }
                    },
                }
                if restored_set.insert(cp.path.clone()) {
                    restored_files.push(cp.path);
                }
            }
            let _ = self
                .store
                .delete_harness_checkpoints_after(session_id, req.target_turn_seq)?;
        }

        if req.restore_chat {
            let removed = self
                .store
                .truncate_harness_turns_after(session_id, req.target_turn_seq)?;
            let _ = self.store.delete_harness_events(session_id);
            removed_turns = i64::try_from(removed).unwrap_or(i64::MAX);
            // Reset CLI runtime session id so the external CLI does not retain
            // rewound turns; seed a fresh handoff from the truncated session.
            if session.engine_kind == EngineKind::Runtime {
                let _ = self.store.modify_session(session_id, |s| {
                    s.agent_session_id = None;
                });
            }
        }

        if let Some(live) = self.get_live(session_id) {
            let rebuilt = reconstruct_events_from_turns(&self.store, session_id);
            let rewind_handoff = if req.restore_chat && session.engine_kind == EngineKind::Runtime {
                self.store
                    .get_session(session_id)
                    .ok()
                    .flatten()
                    .map(|s| build_handoff_markdown(&self.store, &s))
            } else {
                None
            };
            {
                let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.snapshot_events.clear();
                st.snapshot_events.extend(rebuilt.iter().cloned());
                st.ring.clear();
                let rebuilt_next = rebuilt.last().map_or(1, |e| e.seq.saturating_add(1));
                st.ring.extend(rebuilt);
                if st.next_seq < rebuilt_next {
                    st.next_seq = rebuilt_next;
                }
                if req.restore_chat && st.engine_kind == EngineKind::Runtime {
                    st.external_session_id = None;
                    st.acp_code_mode_announced = None;
                    st.last_context_used = 0;
                    st.pending_handoff = rewind_handoff;
                }
            }
            if req.restore_chat {
                let rt = live.code_mode_runtime.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        rt.reset().await;
                    });
                }
            }
            live.emit(HarnessEvent::TurnRewound {
                target_turn_seq: req.target_turn_seq,
                restored_files: restored_files.clone(),
                removed_turns,
            });
        }

        Ok(RewindResponse {
            session_id: session_id.to_string(),
            restored_files,
            removed_turns,
            forked_session: None,
        })
    }

    /// Run a read-only (`PermissionMode::Plan`) cross-model code review child
    /// session against the session's current unified diff.
    pub async fn cross_model_review(
        &self,
        session_id: &str,
        req: CrossModelReviewRequest,
    ) -> Result<CrossModelReviewResponse, AgentError> {
        let parent_session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| AgentError::SessionNotFound(session_id.to_string()))?;

        let diff = self.session_diff(session_id)?;
        if diff.files.is_empty() {
            return Err(AgentError::Invalid(
                "No diff to review in this session".into(),
            ));
        }

        let cfg = self.current_config();
        let cur_provider = parent_session
            .provider_id
            .clone()
            .unwrap_or_else(|| cfg.harness.default_provider.clone());
        let cur_model = parent_session
            .model_id
            .clone()
            .unwrap_or_else(|| cfg.harness.default_model.clone());

        let req_provider = req
            .provider_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let req_model = req
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let (provider_id, model_id) = if let (Some(p), Some(m)) = (&req_provider, &req_model) {
            (p.clone(), m.clone())
        } else {
            let overview = self.providers_overview().await;
            if let Some(p) = req_provider {
                let m = req_model
                    .or_else(|| {
                        overview
                            .providers
                            .iter()
                            .find(|info| info.id == p)
                            .and_then(|info| info.models.first().map(|ms| ms.model_id.clone()))
                    })
                    .or_else(|| {
                        builtin_models_for_provider(&p)
                            .into_iter()
                            .next()
                            .map(|ms| ms.model_id)
                    })
                    .unwrap_or_else(|| cur_model.clone());
                (p, m)
            } else if let Some(alt) = overview.providers.iter().find(|info| {
                info.configured
                    && info.enabled
                    && info.id != cur_provider
                    && !info.models.is_empty()
            }) {
                let m = req_model.unwrap_or_else(|| alt.models[0].model_id.clone());
                (alt.id.clone(), m)
            } else {
                let alt_model = req_model.unwrap_or_else(|| {
                    overview
                        .providers
                        .iter()
                        .find(|info| info.id == cur_provider)
                        .and_then(|info| {
                            info.models
                                .iter()
                                .find(|m| m.model_id != cur_model)
                                .map(|m| m.model_id.clone())
                        })
                        .unwrap_or_else(|| cur_model.clone())
                });
                (cur_provider.clone(), alt_model)
            }
        };

        let diff_markdown = render_session_diff_for_review(&diff);
        let mut review_prompt = String::from(
            "You are performing an independent read-only code review of the changes below.\n\
             Focus on correctness bugs, security issues, edge cases, missing error handling, and behavioral regressions.\n\
             Be concrete, cite file paths and line numbers, and suggest fixes.\n\n",
        );
        if let Some(extra) = req
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            review_prompt.push_str("Additional review instructions:\n");
            review_prompt.push_str(extra);
            review_prompt.push_str("\n\n");
        }
        review_prompt.push_str("```diff\n");
        review_prompt.push_str(&diff_markdown);
        review_prompt.push_str("\n```\n");

        let child_engine = if is_native_provider(&provider_id, &cfg) {
            EngineKind::Native
        } else {
            EngineKind::Runtime
        };
        let child_ctx_limit = lookup_model(&provider_id, &model_id).map_or(0, |m| m.context_limit);
        let child_id = blirp_core::new_id();
        let now = blirp_core::now_ms();
        let child_session = Session {
            id: child_id.clone(),
            project_id: parent_session.project_id.clone(),
            machine_id: parent_session.machine_id.clone(),
            agent: format!("review:{provider_id}"),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: parent_session.cwd.clone(),
            title: Some(format!("[review · {provider_id}/{model_id}]")),
            status: SessionStatus::Working,
            branch: parent_session.branch.clone(),
            worktree: parent_session.worktree.clone(),
            transcript_path: None,
            started_at: now,
            ended_at: None,
            last_activity_at: now,
            exit_code: None,
            summary: None,
            distilled_through_seq: -1,
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: 0.0,
            parent_session_id: Some(session_id.to_string()),
            stopped_by_user: false,
            title_updated_at: 0,
            project_updated_at: 0,
            compacted_at: None,
            context_near_full_at: None,
            engine_kind: child_engine,
            provider_id: Some(provider_id.clone()),
            model_id: Some(model_id.clone()),
            effort: Some(EffortLevel::Medium),
            permission_mode: Some(PermissionMode::Plan),
            context_used: 0,
            context_limit: if child_ctx_limit > 0 {
                child_ctx_limit
            } else {
                parent_session.context_limit
            },
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            spawned_by_tool_call_id: None,
            agent_type: Some("reviewer".into()),
            code_mode: false,
        };
        self.store.insert_session(&child_session)?;

        let cwd = PathBuf::from(&parent_session.cwd);
        let (tx, _rx) = mpsc::unbounded_channel();
        let cancel = self
            .get_live(session_id)
            .map_or_else(CancellationToken::new, |l| l.session_cancel.child_token());

        let summary = match child_engine {
            EngineKind::Native | EngineKind::Pty => {
                let engine = NativeEngine::new(
                    self.paths.clone(),
                    self.store.clone(),
                    self.http.clone(),
                    ToolRegistry::new(self.mcp.clone()),
                );
                let res = engine
                    .run_turn(
                        &cfg,
                        NativeTurnParams {
                            session_id: child_id.clone(),
                            project_id: parent_session.project_id.clone(),
                            turn_id: blirp_core::new_id(),
                            cwd,
                            provider_id: provider_id.clone(),
                            model_id: model_id.clone(),
                            effort: EffortLevel::Medium,
                            permission_mode: PermissionMode::Plan,
                            prompt: review_prompt,
                            attachments: Vec::new(),
                            inject_memory: false,
                            handoff_prefix: None,
                            steering_queue: Arc::new(Mutex::new(Vec::new())),
                            subagent_spawner: None,
                            spawn_agent_hint: None,
                            external_shell: None,
                            register_bg_shell_cancel: None,
                            allowed_tools: None,
                            system_prompt_override: None,
                            code_mode: false,
                            code_mode_runtime: None,
                            extra_env: Vec::new(),
                        },
                        Arc::new(ApprovalGate::new()),
                        tx,
                        cancel,
                    )
                    .await;
                res.final_text
            }
            EngineKind::Runtime => {
                let engine = RuntimeEngine::new(self.store.clone(), self.quota.clone());
                let extra_env = self.claude_proxy_extra_env(&provider_id, Vec::new()).await;
                let res = engine
                    .run_turn(
                        &cfg,
                        RuntimeTurnParams {
                            session_id: child_id.clone(),
                            turn_id: blirp_core::new_id(),
                            cwd: cwd.clone(),
                            provider_id: provider_id.clone(),
                            model_id: model_id.clone(),
                            effort: EffortLevel::Medium,
                            permission_mode: PermissionMode::Plan,
                            prompt: review_prompt,
                            system_prompt: None,
                            code_mode_delta_prompt: None,
                            external_session_id: None,
                            extra_env,
                            attachments: Vec::new(),
                            blirp_home: self.paths.home().to_path_buf(),
                            steer: None,
                            external_subagent: None,
                            external_shell: None,
                            extra_mcp_servers: Vec::new(),
                            active_attached_subagents: None,
                            skip_user_persist: false,
                            code_mode_active: false,
                            ask_user_mcp_active: false,
                        },
                        Arc::new(ApprovalGate::new()),
                        tx,
                        cancel,
                    )
                    .await;
                self.record_runtime_commands(&provider_id, &cwd, res.discovered_commands);
                res.final_text
            }
        };

        let end_now = blirp_core::now_ms();
        let _ = self.store.modify_session(&child_id, |s| {
            s.status = SessionStatus::Completed;
            s.ended_at = Some(end_now);
            s.last_activity_at = end_now;
        });

        Ok(CrossModelReviewResponse {
            child_session_id: child_id,
            provider_id,
            model_id,
            summary,
        })
    }

    /// Query OpenRouter `/auth/key` for remaining balance and full quota metadata (3s timeout).
    async fn openrouter_key_details(&self) -> (Option<f64>, Option<ProviderQuota>) {
        let (secret, _, _) = resolve_provider_secret(&self.paths, "openrouter");
        let Some(key) = secret.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return (None, None);
        };
        let cfg = self.current_config();
        let base = cfg
            .providers
            .get("openrouter")
            .and_then(|p| p.base_url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_OPENROUTER_BASE_URL);
        let url = format!("{}/auth/key", base.trim_end_matches('/'));
        let Ok(resp) = self
            .http
            .get(&url)
            .bearer_auth(key)
            .timeout(Duration::from_secs(3))
            .send()
            .await
        else {
            return (None, None);
        };
        if !resp.status().is_success() {
            return (None, None);
        }
        let Ok(body) = resp.json::<serde_json::Value>().await else {
            return (None, None);
        };
        let Some(data) = body.get("data") else {
            return (None, None);
        };

        let limit_usd = data.get("limit").and_then(serde_json::Value::as_f64);
        let usage = data
            .get("usage")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let remaining = data
            .get("limit_remaining")
            .and_then(serde_json::Value::as_f64)
            .or_else(|| limit_usd.map(|l| (l - usage).max(0.0)));
        let usage_daily_usd = data.get("usage_daily").and_then(serde_json::Value::as_f64);
        let usage_weekly_usd = data.get("usage_weekly").and_then(serde_json::Value::as_f64);
        let plan_type = data
            .get("is_free_tier")
            .and_then(serde_json::Value::as_bool)
            .map(|free| {
                if free {
                    "Free".to_string()
                } else {
                    "Paid".to_string()
                }
            });
        let status = if remaining.is_some_and(|r| r <= 0.0) {
            "rejected"
        } else {
            "allowed"
        }
        .to_string();

        let quota = ProviderQuota {
            provider_id: "openrouter".to_string(),
            display_name: "OpenRouter".to_string(),
            status,
            plan_type,
            windows: Vec::new(),
            balance_usd: remaining,
            limit_usd,
            usage_daily_usd,
            usage_weekly_usd,
            detail: None,
            observed_at: blirp_core::now_ms(),
        };
        (remaining, Some(quota))
    }

    /// Query OpenRouter remaining credit balance (USD) via `/auth/key` with a 3s timeout.
    pub async fn openrouter_balance(&self) -> Option<f64> {
        self.openrouter_key_details().await.0
    }

    /// Aggregate live provider quota/rate-limit snapshots across tracked CLI runtimes
    /// (Claude Code, Codex, Antigravity), parallel on-demand probes, and OpenRouter `/auth/key`.
    pub async fn usage_quotas(&self) -> Vec<ProviderQuota> {
        self.usage_quotas_with_refresh(false).await
    }

    /// Aggregate live provider quota/rate-limit snapshots across tracked CLI runtimes.
    ///
    /// When `force_refresh` is `true` (explicit user Refresh action), cached probe TTLs
    /// are bypassed subject to a short anti-spam cooldown so Claude Code, Codex, and
    /// Antigravity all fetch fresh live readings.
    pub async fn usage_quotas_with_refresh(&self, force_refresh: bool) -> Vec<ProviderQuota> {
        const POSITIVE_TTL: Duration = Duration::from_secs(60);
        const NEGATIVE_TTL: Duration = Duration::from_secs(15);
        const FORCE_COOLDOWN: Duration = Duration::from_secs(10);
        const CLAUDE_POSITIVE_TTL: Duration = Duration::from_secs(300);
        const CLAUDE_NEGATIVE_TTL: Duration = Duration::from_secs(120);
        const CLAUDE_FORCE_COOLDOWN: Duration = Duration::from_secs(15);

        let now_ms = blirp_core::now_ms();
        let has_fresh_codex = !force_refresh
            && self
                .quota
                .get("codex")
                .is_some_and(|q| now_ms.saturating_sub(q.observed_at) < 60_000);
        let has_fresh_agy = !force_refresh
            && self
                .quota
                .get("antigravity")
                .is_some_and(|q| now_ms.saturating_sub(q.observed_at) < 60_000);
        let has_fresh_claude = !force_refresh
            && self.quota.get("claude_code").is_some_and(|q| {
                !q.windows.is_empty() && now_ms.saturating_sub(q.observed_at) < 300_000
            });

        let cfg = self.current_config();

        let or_fut = self.openrouter_key_details();
        let codex_fut = async {
            if has_fresh_codex {
                return None;
            }
            let mut guard = self.codex_quota_cache.lock().await;
            if let Some((_, q)) = guard.as_ref().filter(|(at, q)| {
                let ttl = if force_refresh {
                    FORCE_COOLDOWN
                } else if q.is_some() {
                    POSITIVE_TTL
                } else {
                    NEGATIVE_TTL
                };
                at.elapsed() < ttl
            }) {
                return q.clone();
            }
            let probed = crate::quota::probe_codex_rate_limits(&cfg).await;
            *guard = Some((Instant::now(), probed.clone()));
            probed
        };
        let agy_fut = async {
            if has_fresh_agy {
                return None;
            }
            let mut guard = self.agy_quota_cache.lock().await;
            if let Some((_, q)) = guard.as_ref().filter(|(at, q)| {
                let ttl = if force_refresh {
                    FORCE_COOLDOWN
                } else if q.is_some() {
                    POSITIVE_TTL
                } else {
                    NEGATIVE_TTL
                };
                at.elapsed() < ttl
            }) {
                return q.clone();
            }
            let probed = crate::quota::probe_agy_rate_limits(&cfg).await;
            *guard = Some((Instant::now(), probed.clone()));
            probed
        };
        let claude_fut = async {
            if has_fresh_claude {
                return None;
            }
            let mut guard = self.claude_quota_cache.lock().await;
            if let Some((_, q)) = guard.as_ref().filter(|(at, q)| {
                let ttl = if force_refresh {
                    CLAUDE_FORCE_COOLDOWN
                } else if q.is_some() {
                    CLAUDE_POSITIVE_TTL
                } else {
                    CLAUDE_NEGATIVE_TTL
                };
                at.elapsed() < ttl
            }) {
                return q.clone();
            }
            let started_at = blirp_core::now_ms();
            let proxy_url = self.ensure_claude_quota_proxy_url().await;
            let probed = crate::quota::probe_claude_rate_limits(&cfg, proxy_url)
                .await
                .or_else(|| {
                    // Fallback to any header-captured quota recorded by ClaudeQuotaProxy
                    // during the probe if CLI stdout omitted `rate_limit_event`.
                    self.quota
                        .get("claude_code")
                        .filter(|q| q.observed_at >= started_at && !q.windows.is_empty())
                });
            *guard = Some((Instant::now(), probed.clone()));
            probed
        };

        let ((_, or_quota), codex_quota, agy_quota, claude_quota) =
            tokio::join!(or_fut, codex_fut, agy_fut, claude_fut);

        for probed in [codex_quota, agy_quota, claude_quota].into_iter().flatten() {
            let pid = probed.provider_id.clone();
            self.quota.record(probed.clone());
            let effective = self.quota.get(&pid).unwrap_or(probed);
            self.broadcast_quota_updated(&effective);
        }

        let mut quotas = self.quota.list();
        if let Some(or_quota) = or_quota {
            quotas.retain(|q| q.provider_id != "openrouter");
            quotas.push(or_quota);
        }

        quotas.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));
        quotas
    }

    fn broadcast_quota_updated(&self, quota: &ProviderQuota) {
        let live_sessions: Vec<Arc<LiveHarnessSession>> = self
            .sessions
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for live in live_sessions {
            let matches_provider = {
                let st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.provider_id == quota.provider_id
            };
            if matches_provider {
                live.emit(HarnessEvent::QuotaUpdated {
                    quota: quota.clone(),
                });
            }
        }
    }

    /// Stop a live harness session, cancelling any running turn and marking it completed.
    pub fn stop_session(&self, session_id: &str) -> Result<(), AgentError> {
        if let Some(live) = self.get_live(session_id)
            && live.managed_by_parent
        {
            if live.externally_managed {
                return Err(AgentError::Invalid(
                    "external subagent sessions cannot be stopped individually".into(),
                ));
            }
            live.stop();
            return Ok(());
        }
        let removed = {
            let mut map = self
                .sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            map.remove(session_id)
        };
        if let Some(ref live) = removed {
            live.stop();
        }
        let now = blirp_core::now_ms();
        if let Ok(updated) = self.store.modify_session(session_id, |s| {
            s.status = SessionStatus::Completed;
            s.stopped_by_user = true;
            s.ended_at = Some(now);
            s.last_activity_at = now;
        }) {
            self.notify_session_updated(&updated);
        }
        if let Some(live) = removed {
            live.mark_closed();
        }
        Ok(())
    }

    /// Gracefully stop all live harness sessions and shut down MCP clients.
    pub async fn shutdown_all(&self) {
        let all: Vec<Arc<LiveHarnessSession>> = {
            let mut map = self
                .sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            map.drain().map(|(_, v)| v).collect()
        };
        let now = blirp_core::now_ms();
        for live in all {
            live.stop();
            let _ = self.store.modify_session(&live.session_id, |s| {
                if s.status.is_live() {
                    s.status = SessionStatus::Detached;
                    s.ended_at = Some(now);
                    s.last_activity_at = now;
                }
            });
            live.mark_closed();
        }
        self.mcp.shutdown().await;
    }

    /// One-shot text completion helper used by `blirp`'s `memory::distill`
    /// when `memory.summarizer = "native"` (or `"auto"`).
    pub async fn complete_oneshot(
        &self,
        provider_id: &str,
        model_id: &str,
        system_prompt: &str,
        user_prompt: &str,
        max_tokens: u32,
        cancel: CancellationToken,
    ) -> Result<String, AgentError> {
        let cfg = self.current_config();
        let (secret, _, _) = resolve_provider_secret(&self.paths, provider_id);
        let text = providers::complete_text(
            &self.http,
            provider_id,
            model_id,
            &cfg,
            secret.as_deref(),
            system_prompt,
            user_prompt,
            max_tokens,
            cancel,
        )
        .await?;
        Ok(text)
    }

    fn spawn_worker(&self, live: Arc<LiveHarnessSession>) {
        let mgr = self.clone();
        tokio::spawn(async move {
            loop {
                let next_turn = {
                    let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(queued) = st.queued.pop_front() {
                        let turn_id = blirp_core::new_id();
                        let turn_cancel = live.session_cancel.child_token();
                        st.running_turn = true;
                        st.active_turn_cancel = Some(turn_cancel.clone());
                        if queued.source == PromptSource::User {
                            let remaining = queued_prompt_labels(&st.queued);
                            live.emit_locked(
                                &mut st,
                                HarnessEvent::QueueUpdated {
                                    queued_prompts: remaining,
                                },
                            );
                        }
                        Some((
                            queued,
                            turn_id,
                            turn_cancel,
                            st.engine_kind,
                            st.provider_id.clone(),
                            st.model_id.clone(),
                            st.effort,
                            st.permission_mode,
                            st.code_mode,
                            st.acp_code_mode_announced,
                            st.inject_memory,
                            st.pending_handoff.take(),
                            st.external_session_id.clone(),
                        ))
                    } else {
                        None
                    }
                };

                let Some((
                    queued,
                    turn_id,
                    turn_cancel,
                    engine_kind,
                    provider_id,
                    model_id,
                    effort,
                    permission_mode,
                    code_mode,
                    acp_code_mode_announced,
                    inject_memory,
                    handoff_prefix,
                    external_session_id,
                )) = next_turn
                else {
                    if live.session_cancel.is_cancelled() {
                        break;
                    }
                    tokio::select! {
                        _ = live.session_cancel.cancelled() => break,
                        _ = live.wake.notified() => continue,
                    }
                };

                let expected_turn_seq = mgr
                    .store
                    .list_harness_turns(&live.session_id)
                    .ok()
                    .and_then(|turns| turns.last().map(|t| t.turn_seq + 1))
                    .unwrap_or(0);
                if !queued.already_emitted {
                    live.emit(HarnessEvent::UserMessage {
                        turn_id: turn_id.clone(),
                        turn_seq: Some(expected_turn_seq),
                        text: queued.text.clone(),
                        attachments: queued.attachments.clone(),
                        source: queued.source,
                    });
                }

                if let Ok(updated) = mgr.store.modify_session(&live.session_id, |s| {
                    s.status = SessionStatus::Working;
                    s.last_activity_at = blirp_core::now_ms();
                    if s.title.is_none() {
                        let first_line = queued.text.lines().next().unwrap_or("").trim();
                        if !first_line.is_empty() {
                            let clipped: String = first_line.chars().take(80).collect();
                            s.title = Some(clipped);
                        }
                    }
                }) {
                    mgr.notify_session_updated(&updated);
                }

                let (tx, mut rx) = mpsc::unbounded_channel();
                let live_fwd = live.clone();
                let mgr_fwd = mgr.clone();
                let compacted_mid_turn = Arc::new(AtomicBool::new(false));
                let compacted_fwd = compacted_mid_turn.clone();
                let fwd_task = tokio::spawn(async move {
                    while let Some(ev) = rx.recv().await {
                        match &ev {
                            HarnessEvent::ApprovalRequested { .. } => {
                                if let Ok(updated) =
                                    mgr_fwd.store.modify_session(&live_fwd.session_id, |s| {
                                        s.status = SessionStatus::Waiting;
                                        s.last_activity_at = blirp_core::now_ms();
                                    })
                                {
                                    mgr_fwd.notify_session_updated(&updated);
                                }
                            }
                            HarnessEvent::ApprovalResolved { .. } => {
                                let next_status = if live_fwd.gate.pending_approvals().is_empty() {
                                    SessionStatus::Working
                                } else {
                                    SessionStatus::Waiting
                                };
                                if let Ok(updated) =
                                    mgr_fwd.store.modify_session(&live_fwd.session_id, |s| {
                                        s.status = next_status;
                                        s.last_activity_at = blirp_core::now_ms();
                                    })
                                {
                                    mgr_fwd.notify_session_updated(&updated);
                                }
                            }
                            HarnessEvent::UsageUpdated { context_used, .. }
                                if *context_used > 0 =>
                            {
                                let mut st = live_fwd
                                    .state
                                    .lock()
                                    .unwrap_or_else(PoisonError::into_inner);
                                if detect_external_compaction_drop(
                                    st.last_context_used,
                                    *context_used,
                                ) {
                                    tracing::info!(
                                        session_id = %live_fwd.session_id,
                                        prev_context_used = st.last_context_used,
                                        new_context_used = *context_used,
                                        "detected external runtime compaction; will re-announce ACP code mode on next turn"
                                    );
                                    compacted_fwd.store(true, Ordering::Relaxed);
                                    st.acp_code_mode_announced = None;
                                }
                                st.last_context_used = *context_used;
                            }
                            _ => {}
                        }
                        let _ = live_fwd.emit(ev);
                    }
                });

                let cfg = mgr.current_config();
                match engine_kind {
                    EngineKind::Native | EngineKind::Pty => {
                        mgr.mcp.sync_project_mcp_json(&live.cwd, &cfg).await;
                        let engine = NativeEngine::new(
                            mgr.paths.clone(),
                            mgr.store.clone(),
                            mgr.http.clone(),
                            ToolRegistry::new(mgr.mcp.clone()),
                        );
                        let spawner = mgr.make_subagent_spawner(
                            live.clone(),
                            &provider_id,
                            &model_id,
                            turn_cancel.child_token(),
                            0,
                        );
                        let providers_hint = format_connected_providers_hint(
                            &mgr.connected_providers_catalog(&cfg).await,
                        );
                        let _ = engine
                            .run_turn(
                                &cfg,
                                NativeTurnParams {
                                    session_id: live.session_id.clone(),
                                    project_id: live.project_id.clone(),
                                    turn_id,
                                    cwd: live.cwd.clone(),
                                    provider_id,
                                    model_id,
                                    effort,
                                    permission_mode,
                                    prompt: queued.text,
                                    attachments: queued.attachments,
                                    inject_memory,
                                    handoff_prefix,
                                    steering_queue: live.steering_queue.clone(),
                                    subagent_spawner: Some(spawner),
                                    spawn_agent_hint: (!providers_hint.is_empty())
                                        .then_some(providers_hint),
                                    external_shell: Some(live.make_external_shell_callback()),
                                    register_bg_shell_cancel: Some(live.make_bg_shell_registrar()),
                                    allowed_tools: None,
                                    system_prompt_override: None,
                                    code_mode,
                                    code_mode_runtime: code_mode
                                        .then(|| live.code_mode_runtime.clone()),
                                    extra_env: live.extra_env.clone(),
                                },
                                live.gate.clone(),
                                tx,
                                turn_cancel,
                            )
                            .await;
                    }
                    EngineKind::Runtime => {
                        let engine = RuntimeEngine::new(mgr.store.clone(), mgr.quota.clone());
                        let prompt = match handoff_prefix {
                            Some(h) if !h.trim().is_empty() => format!("{h}\n\n{}", queued.text),
                            _ => queued.text,
                        };
                        let mcp_cancel = turn_cancel.child_token();
                        let spawner = mgr.make_subagent_spawner(
                            live.clone(),
                            &provider_id,
                            &model_id,
                            mcp_cancel.clone(),
                            0,
                        );
                        let providers_hint = format_connected_providers_hint(
                            &mgr.connected_providers_catalog(&cfg).await,
                        );
                        let code_exec_denied = crate::engine::runtime::is_code_exec_denied(
                            &cfg.harness.deny_rules,
                            None,
                        );
                        let effective_code_mode = code_mode
                            && !(provider_id == "claude_code"
                                && permission_mode == PermissionMode::Plan);
                        let code_mode_executor = if effective_code_mode && !code_exec_denied {
                            Some(mgr.make_runtime_code_mode_executor(
                                live.clone(),
                                &cfg,
                                turn_id.clone(),
                                expected_turn_seq,
                                permission_mode,
                                tx.clone(),
                                mcp_cancel.clone(),
                                Some(spawner.clone()),
                                None,
                            ))
                        } else {
                            None
                        };
                        let ask_user_denied = crate::engine::runtime::is_ask_user_denied(
                            &cfg.harness.deny_rules,
                            None,
                        );
                        let ask_user_executor = (provider_id != "claude_code" && !ask_user_denied)
                            .then(|| {
                                mgr.make_runtime_ask_user_executor(
                                    live.clone(),
                                    tx.clone(),
                                    mcp_cancel.clone(),
                                    cfg.harness.deny_rules.clone(),
                                )
                            });
                        let blirp_mcp =
                            match crate::runtimes::blirp_mcp::BlirpMcpServer::start_with_tools(
                                Some(spawner),
                                providers_hint.clone(),
                                code_mode_executor,
                                ask_user_executor,
                                mcp_cancel,
                            )
                            .await
                            {
                                Ok(server) => Some(server),
                                Err(err) => {
                                    tracing::warn!(
                                        error = %err,
                                        "failed to start blirp MCP server for runtime turn"
                                    );
                                    None
                                }
                            };
                        let extra_mcp_servers = blirp_mcp
                            .as_ref()
                            .map(|server| vec![server.mcp_config()])
                            .unwrap_or_default();
                        let announced_code_mode =
                            effective_code_mode && !code_exec_denied && blirp_mcp.is_some();
                        let has_ask_user_mcp =
                            provider_id != "claude_code" && !ask_user_denied && blirp_mcp.is_some();
                        let ask_user_native = !ask_user_denied && provider_id == "claude_code";
                        let had_external_session = external_session_id.is_some();
                        let code_mode_delta_prompt = if had_external_session
                            && acp_code_mode_announced != Some(effective_code_mode)
                        {
                            if announced_code_mode {
                                Some(format!(
                                    "## Code Mode Enabled (blirp MCP `code_exec`)\nCode Mode was just enabled for this session. Prefer `blirp`'s `code_exec` MCP tool over calling individual file/search/shell tools one by one.\n\n{}",
                                    crate::code_mode::CODE_MODE_SYSTEM_RULES
                                ))
                            } else if !effective_code_mode {
                                Some(
                                    "## Code Mode Disabled\nCode Mode was just disabled for this session. Use standard workspace tools directly instead of `code_exec`."
                                        .to_string(),
                                )
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let runtime_system = build_runtime_system_prompt(
                            &mgr.store,
                            &cfg,
                            &live.session_id,
                            &live.project_id,
                            &live.cwd,
                            mgr.paths.home(),
                            inject_memory,
                            blirp_mcp.as_ref().and(
                                (!providers_hint.is_empty()).then_some(providers_hint.as_str()),
                            ),
                            announced_code_mode,
                            has_ask_user_mcp,
                            ask_user_native,
                        );
                        let extra_env = mgr
                            .claude_proxy_extra_env(&provider_id, live.extra_env.clone())
                            .await;
                        let runtime_provider = provider_id.clone();
                        let (external_subagent, ext_subagent_task) =
                            mgr.spawn_external_subagent_router(live.clone());
                        let res = engine
                            .run_turn(
                                &cfg,
                                RuntimeTurnParams {
                                    session_id: live.session_id.clone(),
                                    turn_id,
                                    cwd: live.cwd.clone(),
                                    provider_id,
                                    model_id,
                                    effort,
                                    permission_mode,
                                    prompt,
                                    system_prompt: runtime_system,
                                    code_mode_delta_prompt,
                                    external_session_id,
                                    extra_env,
                                    attachments: queued.attachments,
                                    blirp_home: mgr.paths.home().to_path_buf(),
                                    steer: Some(live.runtime_steer.clone()),
                                    external_subagent: Some(external_subagent),
                                    external_shell: Some(live.make_external_shell_callback()),
                                    extra_mcp_servers,
                                    active_attached_subagents: Some(
                                        live.active_attached_subagents.clone(),
                                    ),
                                    skip_user_persist: queued.already_persisted,
                                    code_mode_active: announced_code_mode,
                                    ask_user_mcp_active: has_ask_user_mcp,
                                },
                                live.gate.clone(),
                                tx,
                                turn_cancel,
                            )
                            .await;
                        drop(blirp_mcp);
                        let _ = ext_subagent_task.await;
                        mgr.record_runtime_commands(
                            &runtime_provider,
                            &live.cwd,
                            res.discovered_commands,
                        );
                        if let Some(ext_id) = res.external_session_id {
                            let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
                            st.external_session_id = Some(ext_id);
                            if res.stop_reason != StopReason::Error {
                                st.acp_code_mode_announced = Some(announced_code_mode);
                            }
                        } else if had_external_session && res.stop_reason != StopReason::Error {
                            let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
                            st.acp_code_mode_announced = Some(announced_code_mode);
                        }
                    }
                }

                let _ = fwd_task.await;
                if compacted_mid_turn.load(Ordering::Relaxed) {
                    let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
                    st.acp_code_mode_announced = None;
                }

                live.finish_turn();

                let has_more_queued = !live
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .queued
                    .is_empty();

                if !live.session_cancel.is_cancelled() && !has_more_queued {
                    let next_status = if live.gate.pending_approvals().is_empty() {
                        SessionStatus::Idle
                    } else {
                        SessionStatus::Waiting
                    };
                    if let Ok(updated) = mgr.store.modify_session(&live.session_id, |s| {
                        if s.status.is_live() {
                            s.status = next_status;
                            s.last_activity_at = blirp_core::now_ms();
                        }
                    }) {
                        mgr.notify_session_updated(&updated);
                    }
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn make_runtime_code_mode_executor(
        &self,
        live: Arc<LiveHarnessSession>,
        cfg: &Config,
        turn_id: String,
        turn_seq: i64,
        permission_mode: PermissionMode,
        tx: mpsc::UnboundedSender<HarnessEvent>,
        cancel: CancellationToken,
        subagent_spawner: Option<SubagentSpawner>,
        allowed_tools: Option<Vec<String>>,
    ) -> crate::runtimes::blirp_mcp::CodeModeExecutor {
        let mgr = self.clone();
        let cfg = cfg.clone();
        let allow_rules = cfg.harness.allow_rules.clone();
        let deny_rules = cfg.harness.deny_rules.clone();
        let hooks = crate::hooks::collect_effective_hooks(&live.cwd, self.paths.home(), &cfg);
        let policy = crate::policy::PolicyEngine::new(&self.paths);
        let registry = ToolRegistry::new(self.mcp.clone());

        Arc::new(move |code, description, timeout_ms| {
            let mgr = mgr.clone();
            let cfg = cfg.clone();
            let live = live.clone();
            let turn_id = turn_id.clone();
            let tx = tx.clone();
            let cancel = cancel.clone();
            let allow_rules = allow_rules.clone();
            let deny_rules = deny_rules.clone();
            let hooks = hooks.clone();
            let policy = policy.clone();
            let registry = registry.clone();
            let subagent_spawner = subagent_spawner.clone();
            let allowed_tools = allowed_tools.clone();

            Box::pin(async move {
                if crate::engine::runtime::is_code_exec_denied(&deny_rules, None) {
                    return Err("code_exec is blocked by harness deny_rules".to_string());
                }

                // Cancel any lingering inner shell/tool calls if this MCP request
                // is dropped early (client timeout) or after eval returns.
                struct CancelOnDrop(CancellationToken);
                impl Drop for CancelOnDrop {
                    fn drop(&mut self) {
                        self.0.cancel();
                    }
                }
                let eval_cancel = cancel.child_token();
                let _cancel_guard = CancelOnDrop(eval_cancel.clone());

                mgr.mcp.sync_project_mcp_json(&live.cwd, &cfg).await;
                let mut specs = registry.specs_for_cwd(Some(&live.cwd)).await;
                if let Some(ref allowed) = allowed_tools {
                    specs.retain(|spec| allowed.iter().any(|name| name == &spec.name));
                }
                if subagent_spawner.is_none() {
                    specs
                        .retain(|spec| spec.name != "spawn_agent" && spec.name != "spawn_subagent");
                }
                let specs = Arc::new(specs);
                let host =
                    crate::code_mode::build_code_mode_host(crate::code_mode::CodeModeHostConfig {
                        cwd: live.cwd.clone(),
                        blirp_home: mgr.paths.home().to_path_buf(),
                        session_id: live.session_id.clone(),
                        project_id: live.project_id.clone(),
                        turn_id,
                        turn_seq,
                        permission_mode,
                        allow_rules,
                        deny_rules,
                        hooks,
                        allowed_tools,
                        specs,
                        registry,
                        policy,
                        store: mgr.store.clone(),
                        http: mgr.http.clone(),
                        gate: live.gate.clone(),
                        tx,
                        cancel: eval_cancel.clone(),
                        subagent_spawner,
                        external_shell: Some(live.make_external_shell_callback()),
                        register_bg_shell_cancel: Some(live.make_bg_shell_registrar()),
                        extra_env: live.extra_env.clone(),
                    });
                let outcome = live
                    .code_mode_runtime
                    .eval(&code, description.as_deref(), timeout_ms, host, eval_cancel)
                    .await;
                if outcome.ok {
                    Ok(outcome.text)
                } else {
                    Err(outcome.text)
                }
            })
        })
    }

    fn make_runtime_ask_user_executor(
        &self,
        live: Arc<LiveHarnessSession>,
        tx: mpsc::UnboundedSender<HarnessEvent>,
        cancel: CancellationToken,
        deny_rules: Vec<String>,
    ) -> crate::runtimes::blirp_mcp::AskUserExecutor {
        Arc::new(move |args| {
            let live = live.clone();
            let tx = tx.clone();
            let cancel = cancel.clone();
            let deny_rules = deny_rules.clone();
            Box::pin(async move {
                if crate::engine::runtime::is_ask_user_denied(&deny_rules, None) {
                    return Err("ask_user is blocked by harness deny_rules".to_string());
                }
                let call_id = format!("blirp-ask-{}", blirp_core::new_id());
                crate::tools::prompt_user_questions(
                    &live.session_id,
                    &call_id,
                    &args,
                    &live.gate,
                    &tx,
                    &cancel,
                )
                .await
            })
        })
    }

    fn deliver_background_subagent_notice(&self, start: Arc<LiveHarnessSession>, notice: String) {
        let mut target = start;
        let mut pending_notice = notice;
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(target.session_id.clone());

        loop {
            if target.session_cancel.is_cancelled() {
                if !target.managed_by_parent {
                    break;
                }
            } else {
                match target.try_deliver_system_notification(pending_notice, PromptSource::Subagent)
                {
                    Ok(Some((pid, mid, st_text, st_att))) => {
                        self.persist_runtime_steer(
                            &target.session_id,
                            &pid,
                            &mid,
                            &st_text,
                            &st_att,
                        );
                        break;
                    }
                    Ok(None) => break,
                    Err(returned_notice) => {
                        pending_notice = returned_notice;
                    }
                }
            }

            let mut next_pid = self
                .store
                .get_session(&target.session_id)
                .ok()
                .flatten()
                .and_then(|s| s.parent_session_id);
            let mut found_ancestor = None;
            while let Some(pid) = next_pid {
                if !visited.insert(pid.clone()) {
                    break;
                }
                if let Some(anc_live) = self.get_live(&pid) {
                    found_ancestor = Some(anc_live);
                    break;
                }
                next_pid = self
                    .store
                    .get_session(&pid)
                    .ok()
                    .flatten()
                    .and_then(|s| s.parent_session_id);
            }
            let Some(anc_live) = found_ancestor else {
                break;
            };
            target = anc_live;
        }
    }

    fn make_subagent_spawner(
        &self,
        parent_live: Arc<LiveHarnessSession>,
        default_provider: &str,
        default_model: &str,
        turn_cancel: CancellationToken,
        depth: u32,
    ) -> SubagentSpawner {
        let mgr = self.clone();
        let default_provider = default_provider.to_string();
        let default_model = default_model.to_string();

        Arc::new(move |req: SubagentRequest| {
            let mgr = mgr.clone();
            let parent = parent_live.clone();
            let default_provider = default_provider.clone();
            let default_model = default_model.clone();
            let turn_cancel = turn_cancel.clone();

            Box::pin(async move {
                if depth >= MAX_SUBAGENT_DEPTH {
                    return Err(format!(
                        "maximum subagent nesting depth ({MAX_SUBAGENT_DEPTH}) reached"
                    ));
                }

                let SubagentRequest {
                    description,
                    agent_type: raw_agent_type,
                    prompt,
                    provider_id: req_provider,
                    model_id: req_model,
                    isolated_worktree,
                    run_in_background,
                    permission_mode: req_mode,
                    call_id,
                } = req;
                let agent_type = crate::tools::normalize_agent_type(&raw_agent_type).to_string();
                let description = {
                    let trimmed = description.trim();
                    if trimmed.is_empty() {
                        prompt
                            .lines()
                            .next()
                            .unwrap_or(&agent_type)
                            .trim()
                            .chars()
                            .take(60)
                            .collect()
                    } else {
                        trimmed.to_string()
                    }
                };
                let cfg = mgr.current_config();
                let max_sub = cfg.harness.max_subagents as usize;
                let (parent_mode, parent_code_mode, _subagent_guard) = {
                    let mut st = parent.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if st.active_subagents >= max_sub {
                        return Err(format!(
                            "concurrent subagent limit ({max_sub}) reached for this session"
                        ));
                    }
                    st.active_subagents += 1;
                    (
                        st.permission_mode,
                        st.code_mode,
                        ActiveSubagentGuard {
                            parent: parent.clone(),
                        },
                    )
                };
                let connected = mgr.connected_providers_catalog(&cfg).await;
                let (provider, model) = resolve_subagent_provider_and_model(
                    req_provider.as_deref(),
                    req_model.as_deref(),
                    &default_provider,
                    &default_model,
                    &cfg,
                    &connected,
                );
                let child_engine = connected
                    .iter()
                    .find(|p| p.id == provider)
                    .map(|p| p.engine_kind)
                    .unwrap_or_else(|| {
                        if is_native_provider(&provider, &cfg) {
                            EngineKind::Native
                        } else {
                            EngineKind::Runtime
                        }
                    });
                let child_mode = if agent_type == "research"
                    || (agent_type == "reviewer" && child_engine == EngineKind::Runtime)
                {
                    PermissionMode::Plan
                } else {
                    req_mode.map_or(parent_mode, |m| min_permission_mode(parent_mode, m))
                };
                let child_ctx_limit = lookup_model(&provider, &model).map_or_else(
                    || crate::catalog::infer_context_limit(&provider, &model),
                    |m| m.context_limit,
                );

                let parent_session = mgr
                    .store
                    .get_session(&parent.session_id)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "parent session not found".to_string())?;
                let child_id = blirp_core::new_id();

                let (child_cwd, child_branch, child_worktree) = if isolated_worktree {
                    let parent_cwd = parent.cwd.clone();
                    let worktrees_dir = mgr.paths.worktrees_dir();
                    let short_id: String = child_id.chars().take(8).collect();
                    let branch_name = format!("blirp/sub-{short_id}");
                    let wt_path = worktrees_dir.join(&child_id);
                    let branch_clone = branch_name.clone();
                    let wt_clone = wt_path.clone();
                    tokio::task::spawn_blocking(move || -> Result<(), String> {
                        let repo = blirp_core::git::repo_info(&parent_cwd)
                            .map_err(|e| format!("failed to inspect git repo: {e}"))?
                            .ok_or_else(|| {
                                "isolated_worktree requires the session working directory to be inside a git repository".to_string()
                            })?;
                        std::fs::create_dir_all(&worktrees_dir).map_err(|e| {
                            format!(
                                "failed to create worktrees dir {}: {e}",
                                worktrees_dir.display()
                            )
                        })?;
                        blirp_core::git::worktree_add(&repo.toplevel, &wt_clone, &branch_clone)
                            .map_err(|e| format!("failed to create isolated worktree: {e}"))?;
                        Ok(())
                    })
                    .await
                    .map_err(|e| format!("worktree task failed: {e}"))??;
                    let wt_str = wt_path.to_string_lossy().into_owned();
                    (wt_path, Some(branch_name), Some(wt_str))
                } else {
                    (
                        parent.cwd.clone(),
                        parent_session.branch.clone(),
                        parent_session.worktree.clone(),
                    )
                };

                let now = blirp_core::now_ms();
                let child_code_mode = parent_code_mode
                    && !(provider == "claude_code" && child_mode == PermissionMode::Plan);
                let child_session = Session {
                    id: child_id.clone(),
                    project_id: parent_session.project_id.clone(),
                    machine_id: parent_session.machine_id.clone(),
                    agent: format!("subagent:{agent_type}"),
                    agent_session_id: None,
                    origin: SessionOrigin::Blirp,
                    cwd: child_cwd.to_string_lossy().into_owned(),
                    title: Some(description.clone()),
                    status: SessionStatus::Working,
                    branch: child_branch,
                    worktree: child_worktree,
                    transcript_path: None,
                    started_at: now,
                    ended_at: None,
                    last_activity_at: now,
                    exit_code: None,
                    summary: None,
                    distilled_through_seq: -1,
                    tokens_in: 0,
                    tokens_out: 0,
                    cost_usd: 0.0,
                    parent_session_id: Some(parent.session_id.clone()),
                    stopped_by_user: false,
                    title_updated_at: 0,
                    project_updated_at: 0,
                    compacted_at: None,
                    context_near_full_at: None,
                    engine_kind: child_engine,
                    provider_id: Some(provider.clone()),
                    model_id: Some(model.clone()),
                    effort: Some(EffortLevel::Medium),
                    permission_mode: Some(child_mode),
                    context_used: 0,
                    context_limit: if child_ctx_limit > 0 {
                        child_ctx_limit
                    } else {
                        parent_session.context_limit
                    },
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    spawned_by_tool_call_id: Some(call_id.clone()),
                    agent_type: Some(agent_type.clone()),
                    code_mode: child_code_mode,
                };
                mgr.store
                    .insert_session(&child_session)
                    .map_err(|e| e.to_string())?;
                mgr.notify_session_updated(&child_session);

                let parent_provider = parent_session
                    .provider_id
                    .as_deref()
                    .unwrap_or(&parent_session.agent)
                    .to_string();
                let is_acp_parent = matches!(
                    parent_provider.as_str(),
                    "antigravity" | "gemini" | "copilot" | "opencode"
                );
                let auto_bg_after = (!run_in_background && is_acp_parent)
                    .then_some(std::time::Duration::from_secs(150));
                const FG_STATE_RUNNING: u8 = 0;
                const FG_STATE_COMPLETED_INLINE: u8 = 1;
                const FG_STATE_PROMOTED: u8 = 2;
                const FG_STATE_CANCELLED: u8 = 3;
                let fg_state = Arc::new(AtomicU8::new(FG_STATE_RUNNING));
                let child_cancel = if run_in_background || auto_bg_after.is_some() {
                    parent.session_cancel.child_token()
                } else {
                    turn_cancel.child_token()
                };
                let child_turn_id = blirp_core::new_id();
                let child_live = Arc::new(LiveHarnessSession::new_managed_child(
                    &mgr.store,
                    &child_session,
                    child_cwd.clone(),
                    child_cancel.clone(),
                    parent.gate.clone(),
                ));
                {
                    let mut map = mgr.sessions.write().unwrap_or_else(PoisonError::into_inner);
                    map.insert(child_id.clone(), child_live.clone());
                }
                let role_label = format!("{agent_type} ({provider}/{model})");
                let managed_child_guard = ManagedChildGuard {
                    sessions: mgr.sessions.clone(),
                    child_id: child_id.clone(),
                    completed: false,
                    store: mgr.store.clone(),
                    parent: parent.clone(),
                    role_label: role_label.clone(),
                    description: description.clone(),
                    agent_type: agent_type.clone(),
                    model_id: model.clone(),
                    started_at: now,
                    call_id: call_id.clone(),
                    server_events: mgr.server_events.clone(),
                };
                child_live.emit(HarnessEvent::UserMessage {
                    turn_id: child_turn_id.clone(),
                    turn_seq: Some(0),
                    text: prompt.clone(),
                    attachments: Vec::new(),
                    source: PromptSource::User,
                });

                {
                    let mut st = parent.state.lock().unwrap_or_else(PoisonError::into_inner);
                    st.subagent_ids.push(child_id.clone());
                }
                parent.emit(HarnessEvent::SubagentSpawned {
                    child_session_id: child_id.clone(),
                    role: role_label.clone(),
                    status: SessionStatus::Working,
                    call_id: Some(call_id.clone()),
                    description: Some(description.clone()),
                    agent_type: Some(agent_type.clone()),
                    model_id: Some(model.clone()),
                    tokens_used: Some(0),
                    tool_uses: Some(0),
                    summary: None,
                    started_at: Some(now),
                    ended_at: None,
                });

                // Fire SubagentStart hooks.
                let eff_hooks =
                    crate::hooks::collect_effective_hooks(&child_cwd, mgr.paths.home(), &cfg);
                if !eff_hooks.is_empty() {
                    let rep = crate::hooks::run_hooks_detailed(
                        &eff_hooks,
                        blirp_core::config::HookEvent::SubagentStart,
                        Some(&agent_type),
                        &child_cwd,
                        serde_json::json!({
                            "parent_session_id": parent.session_id,
                            "subagent_session_id": child_id,
                            "role": agent_type,
                            "agent_type": agent_type,
                            "description": description,
                            "provider_id": provider,
                            "model_id": model,
                        }),
                    )
                    .await;
                    for rec in rep.records {
                        let _ = parent.emit(rec.into_harness_event());
                    }
                }

                let can_spawn_children = depth + 1 < MAX_SUBAGENT_DEPTH;
                let nested_mcp_cancel = child_cancel.child_token();
                let nested_spawner = can_spawn_children.then(|| {
                    mgr.make_subagent_spawner(
                        child_live.clone(),
                        &provider,
                        &model,
                        nested_mcp_cancel.clone(),
                        depth + 1,
                    )
                });
                let child_providers_hint = if can_spawn_children {
                    format_connected_providers_hint(&connected)
                } else {
                    String::new()
                };
                let allowed_tools =
                    crate::tools::allowed_tools_for_agent_type(&agent_type, can_spawn_children);
                let system_prompt_override = Some(crate::harness_rules::subagent_system_prompt(
                    &agent_type,
                    &cfg,
                ));

                let child_cancel_for_wait = child_cancel.clone();
                let run_child_fut = {
                    let fg_state_inner = fg_state.clone();
                    let mgr = mgr.clone();
                    let parent = parent.clone();
                    let child_live = child_live.clone();
                    let child_id = child_id.clone();
                    let child_cwd = child_cwd.clone();
                    let provider = provider.clone();
                    let model = model.clone();
                    let description = description.clone();
                    let agent_type = agent_type.clone();
                    let role_label = role_label.clone();
                    let call_id = call_id.clone();
                    let cfg = cfg.clone();
                    let eff_hooks = eff_hooks.clone();
                    let child_providers_hint = child_providers_hint.clone();
                    let mut managed_child_guard = managed_child_guard;
                    let _subagent_guard = _subagent_guard;

                    async move {
                        let (tx, mut rx) = mpsc::unbounded_channel::<HarnessEvent>();
                        let parent_fwd = parent.clone();
                        let child_fwd = child_live.clone();
                        let mgr_fwd = mgr.clone();
                        let child_id_fwd = child_id.clone();
                        let role_label_fwd = role_label.clone();
                        let call_id_fwd = call_id.clone();
                        let description_fwd = description.clone();
                        let agent_type_fwd = agent_type.clone();
                        let model_fwd = model.clone();
                        let started_at_fwd = now;
                        let fwd_task = tokio::spawn(async move {
                            let mut last_in: i64 = 0;
                            let mut last_out: i64 = 0;
                            let mut last_cr: i64 = 0;
                            let mut last_cw: i64 = 0;
                            let mut last_cost: f64 = 0.0;
                            let mut last_emitted_tokens: i64 = 0;
                            let mut tool_uses: u32 = 0;
                            let mut last_error: Option<String> = None;
                            let mut last_progress_emit: Option<tokio::time::Instant> = None;
                            let mut progress_dirty = false;
                            let mut progress_tick =
                                tokio::time::interval(std::time::Duration::from_millis(750));
                            progress_tick
                                .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                            // Consume the immediate first tick so trailing-edge flushes wait 750ms.
                            progress_tick.tick().await;

                            let emit_progress = |cur_tokens: i64, cur_tools: u32| {
                                parent_fwd.emit_subagent_progress(HarnessEvent::SubagentSpawned {
                                    child_session_id: child_id_fwd.clone(),
                                    role: role_label_fwd.clone(),
                                    status: SessionStatus::Working,
                                    call_id: Some(call_id_fwd.clone()),
                                    description: Some(description_fwd.clone()),
                                    agent_type: Some(agent_type_fwd.clone()),
                                    model_id: Some(model_fwd.clone()),
                                    tokens_used: Some(cur_tokens),
                                    tool_uses: Some(cur_tools),
                                    summary: None,
                                    started_at: Some(started_at_fwd),
                                    ended_at: None,
                                });
                            };

                            let maybe_emit_progress =
                                |cur_tokens: i64,
                                 cur_tools: u32,
                                 last_emit: &mut Option<tokio::time::Instant>,
                                 dirty: &mut bool| {
                                    let now_inst = tokio::time::Instant::now();
                                    let due = last_emit.is_none_or(|prev| {
                                        now_inst.duration_since(prev)
                                            >= std::time::Duration::from_millis(750)
                                    });
                                    if due {
                                        emit_progress(cur_tokens, cur_tools);
                                        *last_emit = Some(now_inst);
                                        *dirty = false;
                                    } else {
                                        *dirty = true;
                                    }
                                };

                            loop {
                                let ev = tokio::select! {
                                    biased;
                                    maybe_ev = rx.recv() => match maybe_ev {
                                        Some(ev) => ev,
                                        None => break,
                                    },
                                    _ = progress_tick.tick(), if progress_dirty => {
                                        let cur_tokens = last_in
                                            .saturating_add(last_out)
                                            .saturating_add(last_cr)
                                            .saturating_add(last_cw);
                                        last_emitted_tokens = last_emitted_tokens.max(cur_tokens);
                                        emit_progress(last_emitted_tokens, tool_uses);
                                        last_progress_emit = Some(tokio::time::Instant::now());
                                        progress_dirty = false;
                                        continue;
                                    }
                                };
                                let _ = child_fwd.emit(ev.clone());
                                match &ev {
                                    HarnessEvent::ToolCallStarted { .. } => {
                                        tool_uses = tool_uses.saturating_add(1);
                                        let cur_tokens = last_in
                                            .saturating_add(last_out)
                                            .saturating_add(last_cr)
                                            .saturating_add(last_cw);
                                        last_emitted_tokens = last_emitted_tokens.max(cur_tokens);
                                        maybe_emit_progress(
                                            cur_tokens,
                                            tool_uses,
                                            &mut last_progress_emit,
                                            &mut progress_dirty,
                                        );
                                    }
                                    HarnessEvent::Error { message, .. } => {
                                        last_error = Some(message.clone());
                                    }
                                    HarnessEvent::UsageUpdated {
                                        turn_id,
                                        tokens_in,
                                        tokens_out,
                                        cache_read,
                                        cache_write,
                                        cost_usd,
                                        ..
                                    } => {
                                        let (r_in, r_out, r_cr, r_cw, r_cost) =
                                            child_fwd.take_rolled_from_children();
                                        last_in = last_in.saturating_add(r_in);
                                        last_out = last_out.saturating_add(r_out);
                                        last_cr = last_cr.saturating_add(r_cr);
                                        last_cw = last_cw.saturating_add(r_cw);
                                        last_cost += r_cost;

                                        let d_in = tokens_in.saturating_sub(last_in);
                                        let d_out = tokens_out.saturating_sub(last_out);
                                        let d_cr = cache_read.saturating_sub(last_cr);
                                        let d_cw = cache_write.saturating_sub(last_cw);
                                        let d_cost = (*cost_usd - last_cost).max(0.0);
                                        last_in = last_in.max(*tokens_in);
                                        last_out = last_out.max(*tokens_out);
                                        last_cr = last_cr.max(*cache_read);
                                        last_cw = last_cw.max(*cache_write);
                                        if *cost_usd > last_cost {
                                            last_cost = *cost_usd;
                                        }
                                        let cur_tokens = last_in
                                            .saturating_add(last_out)
                                            .saturating_add(last_cr)
                                            .saturating_add(last_cw);
                                        if cur_tokens > last_emitted_tokens {
                                            last_emitted_tokens = cur_tokens;
                                            maybe_emit_progress(
                                                cur_tokens,
                                                tool_uses,
                                                &mut last_progress_emit,
                                                &mut progress_dirty,
                                            );
                                        }
                                        if d_in > 0
                                            || d_out > 0
                                            || d_cr > 0
                                            || d_cw > 0
                                            || d_cost > 0.0
                                        {
                                            let mut next_anc = Some(parent_fwd.session_id.clone());
                                            let mut visited = HashSet::new();
                                            for _ in 0..4 {
                                                let Some(anc_id) = next_anc.take() else {
                                                    break;
                                                };
                                                if !visited.insert(anc_id.clone()) {
                                                    break;
                                                }
                                                let Ok(updated_anc) =
                                                    mgr_fwd.store.modify_session(&anc_id, |s| {
                                                        s.tokens_in =
                                                            s.tokens_in.saturating_add(d_in);
                                                        s.tokens_out =
                                                            s.tokens_out.saturating_add(d_out);
                                                        s.cache_read_tokens = s
                                                            .cache_read_tokens
                                                            .saturating_add(d_cr);
                                                        s.cache_write_tokens = s
                                                            .cache_write_tokens
                                                            .saturating_add(d_cw);
                                                        s.cost_usd += d_cost;
                                                        s.last_activity_at = blirp_core::now_ms();
                                                    })
                                                else {
                                                    break;
                                                };
                                                mgr_fwd.notify_session_updated(&updated_anc);
                                                if let Some(anc_live) = mgr_fwd.get_live(&anc_id) {
                                                    if anc_live.managed_by_parent {
                                                        anc_live.add_rolled_from_children(
                                                            d_in, d_out, d_cr, d_cw, d_cost,
                                                        );
                                                    }
                                                    let _ =
                                                        anc_live.emit(HarnessEvent::UsageUpdated {
                                                            turn_id: turn_id.clone(),
                                                            tokens_in: updated_anc.tokens_in,
                                                            tokens_out: updated_anc.tokens_out,
                                                            cache_read: updated_anc
                                                                .cache_read_tokens,
                                                            cache_write: updated_anc
                                                                .cache_write_tokens,
                                                            context_used: updated_anc.context_used,
                                                            context_limit: updated_anc
                                                                .context_limit,
                                                            cost_usd: updated_anc.cost_usd,
                                                        });
                                                }
                                                if is_managed_child_session(&updated_anc) {
                                                    next_anc =
                                                        updated_anc.parent_session_id.clone();
                                                }
                                            }
                                        }
                                    }
                                    HarnessEvent::ApprovalRequested { .. } => {
                                        let _ = mgr_fwd.store.modify_session(&child_id_fwd, |s| {
                                            if s.status == SessionStatus::Waiting {
                                                s.status = SessionStatus::Working;
                                            }
                                        });
                                        if let Ok(updated) = mgr_fwd.store.modify_session(
                                            &parent_fwd.session_id,
                                            |s| {
                                                s.status = SessionStatus::Waiting;
                                                s.last_activity_at = blirp_core::now_ms();
                                            },
                                        ) {
                                            mgr_fwd.notify_session_updated(&updated);
                                        }
                                        let _ = parent_fwd.emit(ev);
                                    }
                                    HarnessEvent::ApprovalResolved { .. } => {
                                        let next_status =
                                            if !parent_fwd.gate.pending_approvals().is_empty() {
                                                SessionStatus::Waiting
                                            } else if parent_fwd.is_running_turn() {
                                                SessionStatus::Working
                                            } else {
                                                SessionStatus::Idle
                                            };
                                        if let Ok(updated) = mgr_fwd.store.modify_session(
                                            &parent_fwd.session_id,
                                            |s| {
                                                s.status = next_status;
                                                s.last_activity_at = blirp_core::now_ms();
                                            },
                                        ) {
                                            mgr_fwd.notify_session_updated(&updated);
                                        }
                                        let _ = parent_fwd.emit(ev);
                                    }
                                    _ => {}
                                }
                            }
                            let (r_in, r_out, r_cr, r_cw, _) =
                                child_fwd.take_rolled_from_children();
                            last_in = last_in.saturating_add(r_in);
                            last_out = last_out.saturating_add(r_out);
                            last_cr = last_cr.saturating_add(r_cr);
                            last_cw = last_cw.saturating_add(r_cw);
                            let total_tokens = last_in
                                .saturating_add(last_out)
                                .saturating_add(last_cr)
                                .saturating_add(last_cw);
                            (total_tokens, tool_uses, last_error)
                        });

                        let code_exec_denied = crate::engine::runtime::is_code_exec_denied(
                            &cfg.harness.deny_rules,
                            None,
                        );
                        let (final_text, stop_reason) = match child_engine {
                            EngineKind::Native | EngineKind::Pty => {
                                let engine = NativeEngine::new(
                                    mgr.paths.clone(),
                                    mgr.store.clone(),
                                    mgr.http.clone(),
                                    ToolRegistry::new(mgr.mcp.clone()),
                                );
                                let res = engine
                                    .run_turn(
                                        &cfg,
                                        NativeTurnParams {
                                            session_id: child_id.clone(),
                                            project_id: parent.project_id.clone(),
                                            turn_id: child_turn_id,
                                            cwd: child_cwd.clone(),
                                            provider_id: provider.clone(),
                                            model_id: model.clone(),
                                            effort: EffortLevel::Medium,
                                            permission_mode: child_mode,
                                            prompt,
                                            attachments: Vec::new(),
                                            inject_memory: false,
                                            handoff_prefix: None,
                                            steering_queue: child_live.steering_queue.clone(),
                                            spawn_agent_hint: (nested_spawner.is_some()
                                                && !child_providers_hint.is_empty())
                                            .then_some(child_providers_hint),
                                            subagent_spawner: nested_spawner,
                                            external_shell: Some(
                                                child_live.make_external_shell_callback(),
                                            ),
                                            register_bg_shell_cancel: Some(
                                                child_live.make_bg_shell_registrar(),
                                            ),
                                            allowed_tools,
                                            system_prompt_override,
                                            code_mode: child_code_mode && !code_exec_denied,
                                            code_mode_runtime: (child_code_mode
                                                && !code_exec_denied)
                                                .then(|| child_live.code_mode_runtime.clone()),
                                            extra_env: parent.extra_env.clone(),
                                        },
                                        parent.gate.clone(),
                                        tx,
                                        child_cancel.clone(),
                                    )
                                    .await;
                                (res.final_text, res.stop_reason)
                            }
                            EngineKind::Runtime => {
                                let engine =
                                    RuntimeEngine::new(mgr.store.clone(), mgr.quota.clone());
                                let extra_env = mgr
                                    .claude_proxy_extra_env(&provider, parent.extra_env.clone())
                                    .await;
                                let (ext_cb, ext_subagent_task) = if can_spawn_children {
                                    let (cb, task) =
                                        mgr.spawn_external_subagent_router(child_live.clone());
                                    (Some(cb), Some(task))
                                } else {
                                    (None, None)
                                };
                                let child_spawner =
                                    can_spawn_children.then_some(nested_spawner).flatten();
                                let child_code_mode_executor =
                                    (child_code_mode && !code_exec_denied).then(|| {
                                        mgr.make_runtime_code_mode_executor(
                                            child_live.clone(),
                                            &cfg,
                                            child_turn_id.clone(),
                                            0,
                                            child_mode,
                                            tx.clone(),
                                            nested_mcp_cancel.clone(),
                                            child_spawner.clone(),
                                            allowed_tools.clone(),
                                        )
                                    });
                                let blirp_mcp = if child_spawner.is_some()
                                    || child_code_mode_executor.is_some()
                                {
                                    match crate::runtimes::blirp_mcp::BlirpMcpServer::start_with_tools(
                                        child_spawner,
                                        child_providers_hint.clone(),
                                        child_code_mode_executor,
                                        None,
                                        nested_mcp_cancel,
                                    )
                                    .await
                                    {
                                        Ok(server) => Some(server),
                                        Err(err) => {
                                            tracing::warn!(
                                                error = %err,
                                                "failed to start blirp MCP server for nested runtime child"
                                            );
                                            None
                                        }
                                    }
                                } else {
                                    None
                                };
                                let child_code_mode_active =
                                    child_code_mode && !code_exec_denied && blirp_mcp.is_some();
                                let child_system_prompt = if child_code_mode_active {
                                    system_prompt_override.map(|base| {
                                        format!(
                                            "{base}\n\n## Code Mode (blirp MCP `code_exec`)\nPrefer `blirp`'s `code_exec` MCP tool over calling individual file/search/shell tools one by one.\n\n{}",
                                            crate::code_mode::CODE_MODE_SYSTEM_RULES
                                        )
                                    })
                                } else {
                                    system_prompt_override
                                };
                                let extra_mcp_servers = blirp_mcp
                                    .as_ref()
                                    .map(|server| vec![server.mcp_config()])
                                    .unwrap_or_default();
                                let res = engine
                                    .run_turn(
                                        &cfg,
                                        RuntimeTurnParams {
                                            session_id: child_id.clone(),
                                            turn_id: child_turn_id,
                                            cwd: child_cwd.clone(),
                                            provider_id: provider.clone(),
                                            model_id: model.clone(),
                                            effort: EffortLevel::Medium,
                                            permission_mode: child_mode,
                                            prompt,
                                            system_prompt: child_system_prompt,
                                            code_mode_delta_prompt: None,
                                            external_session_id: None,
                                            extra_env,
                                            attachments: Vec::new(),
                                            blirp_home: mgr.paths.home().to_path_buf(),
                                            steer: Some(child_live.runtime_steer.clone()),
                                            external_subagent: ext_cb,
                                            external_shell: Some(
                                                child_live.make_external_shell_callback(),
                                            ),
                                            extra_mcp_servers,
                                            active_attached_subagents: None,
                                            skip_user_persist: false,
                                            code_mode_active: child_code_mode_active,
                                            ask_user_mcp_active: false,
                                        },
                                        parent.gate.clone(),
                                        tx,
                                        child_cancel.clone(),
                                    )
                                    .await;
                                drop(blirp_mcp);
                                if let Some(task) = ext_subagent_task {
                                    let _ = task.await;
                                }
                                mgr.record_runtime_commands(
                                    &provider,
                                    &child_cwd,
                                    res.discovered_commands,
                                );
                                (res.final_text, res.stop_reason)
                            }
                        };
                        let (total_tokens, tool_uses, last_error) =
                            fwd_task.await.unwrap_or((0, 0, None));
                        child_live.finish_turn();
                        child_live.code_mode_runtime.reset().await;
                        for leftover in child_live.take_leftover_subagent_notices() {
                            mgr.deliver_background_subagent_notice(parent.clone(), leftover);
                        }
                        child_live.flush_persisted_events().await;

                        let final_status = match stop_reason {
                            StopReason::Error => SessionStatus::Failed,
                            StopReason::Cancelled => SessionStatus::Detached,
                            _ => SessionStatus::Completed,
                        };
                        let final_summary = match stop_reason {
                            StopReason::Cancelled => {
                                Some("Subagent was stopped by user.".to_string())
                            }
                            StopReason::Error => last_error.clone().or_else(|| {
                                (!final_text.trim().is_empty())
                                    .then(|| crate::runtimes::truncate_summary(&final_text, 16_000))
                            }),
                            _ => (!final_text.trim().is_empty())
                                .then(|| crate::runtimes::truncate_summary(&final_text, 16_000)),
                        };
                        let end_now = blirp_core::now_ms();
                        if let Ok(updated) = mgr.store.modify_session(&child_id, |s| {
                            s.status = final_status;
                            if stop_reason == StopReason::Cancelled {
                                s.stopped_by_user = true;
                            }
                            if let Some(ref sum) = final_summary {
                                s.summary = Some(serde_json::Value::String(sum.clone()));
                            }
                            s.ended_at = Some(end_now);
                            s.last_activity_at = end_now;
                        }) {
                            mgr.notify_session_updated(&updated);
                        }
                        if !eff_hooks.is_empty() {
                            let rep = crate::hooks::run_hooks_detailed(
                                &eff_hooks,
                                blirp_core::config::HookEvent::SubagentStop,
                                Some(&agent_type),
                                &child_cwd,
                                serde_json::json!({
                                    "parent_session_id": parent.session_id,
                                    "subagent_session_id": child_id,
                                    "role": agent_type,
                                    "agent_type": agent_type,
                                    "description": description,
                                    "status": final_status.as_str(),
                                }),
                            )
                            .await;
                            for rec in rep.records {
                                let _ = parent.emit(rec.into_harness_event());
                            }
                        }
                        parent.emit(HarnessEvent::SubagentSpawned {
                            child_session_id: child_id.clone(),
                            role: role_label,
                            status: final_status,
                            call_id: Some(call_id),
                            description: Some(description.clone()),
                            agent_type: Some(agent_type.clone()),
                            model_id: Some(model.clone()),
                            tokens_used: Some(total_tokens),
                            tool_uses: Some(tool_uses),
                            summary: final_summary.clone(),
                            started_at: Some(now),
                            ended_at: Some(end_now),
                        });
                        managed_child_guard.completed = true;
                        drop(managed_child_guard);
                        drop(_subagent_guard);

                        let should_deliver_bg_notice = if run_in_background {
                            true
                        } else if auto_bg_after.is_some() {
                            match fg_state_inner.compare_exchange(
                                FG_STATE_RUNNING,
                                FG_STATE_COMPLETED_INLINE,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            ) {
                                Ok(_) => false,
                                Err(FG_STATE_PROMOTED) => true,
                                Err(_) => false,
                            }
                        } else {
                            false
                        };
                        if should_deliver_bg_notice {
                            let summary_clip: String = final_text.chars().take(2000).collect();
                            let notice = format!(
                                "[Background subagent `{description}` ({child_id}) finished with status {}]\n\n{}",
                                final_status.as_str(),
                                if summary_clip.trim().is_empty() {
                                    "(no output)".to_string()
                                } else {
                                    summary_clip
                                }
                            );
                            mgr.deliver_background_subagent_notice(parent.clone(), notice);
                        }

                        match stop_reason {
                            StopReason::Error => Err(last_error
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| (!final_text.trim().is_empty()).then_some(final_text))
                                .unwrap_or_else(|| format!("subagent `{description}` failed"))),
                            StopReason::Cancelled => Ok("Subagent was stopped by user.".into()),
                            _ => Ok(final_text),
                        }
                    }
                };

                if run_in_background {
                    tokio::spawn(async move {
                        let _ = run_child_fut.await;
                    });
                    Ok(format!(
                        "Background subagent `{description}` started (session_id: {child_id}). It will report back automatically when complete."
                    ))
                } else if let Some(soft_deadline) = auto_bg_after {
                    let (res_tx, mut res_rx) = tokio::sync::oneshot::channel();
                    tokio::spawn(async move {
                        let r = run_child_fut.await;
                        let _ = res_tx.send(r);
                    });
                    tokio::select! {
                        biased;
                        res = &mut res_rx => res.unwrap_or_else(|_| Err(format!("subagent `{description}` task ended unexpectedly"))),
                        () = turn_cancel.cancelled() => {
                            match fg_state.compare_exchange(
                                FG_STATE_RUNNING,
                                FG_STATE_CANCELLED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            ) {
                                Ok(_) => {
                                    child_cancel_for_wait.cancel();
                                    Ok("Subagent was stopped by user.".into())
                                }
                                Err(FG_STATE_COMPLETED_INLINE) => res_rx
                                    .await
                                    .unwrap_or_else(|_| Err(format!("subagent `{description}` task ended unexpectedly"))),
                                Err(_) => Ok("Subagent was stopped by user.".into()),
                            }
                        }
                        () = tokio::time::sleep(soft_deadline) => {
                            match fg_state.compare_exchange(
                                FG_STATE_RUNNING,
                                FG_STATE_PROMOTED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            ) {
                                Ok(_) => Ok(format!(
                                    "Subagent `{description}` is still running in the background (session_id: {child_id}) to avoid the 3-minute MCP deadline. It will report back automatically when complete."
                                )),
                                Err(FG_STATE_COMPLETED_INLINE) => res_rx
                                    .await
                                    .unwrap_or_else(|_| Err(format!("subagent `{description}` task ended unexpectedly"))),
                                Err(_) => Ok("Subagent was stopped by user.".into()),
                            }
                        }
                    }
                } else {
                    run_child_fut.await
                }
            })
        })
    }

    /// Spawn an ordered async router that translates external runtime subagent
    /// lifecycle actions (such as Claude Code `parent_tool_use_id` frames and
    /// `system:task_*` notifications) into real child `Session` +
    /// `LiveHarnessSession` rows.
    ///
    /// Actions are dispatched through a single unbounded channel drained in
    /// strict FIFO order so `parse_claude_line` never blocks and `Finish`
    /// awaits `child_live.flush_persisted_events()` before removing the child
    /// from `mgr.sessions` and signaling `mark_closed()`.
    pub(crate) fn spawn_external_subagent_router(
        &self,
        parent_live: Arc<LiveHarnessSession>,
    ) -> (
        crate::runtimes::ExternalSubagentCallback,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, mut rx) = mpsc::unbounded_channel::<(
            crate::runtimes::ExternalSubagentAction,
            Option<AttachedSubagentGuard>,
        )>();
        let parent_cb = parent_live.clone();
        let callback: crate::runtimes::ExternalSubagentCallback = Arc::new(move |action| {
            let attached_guard = if matches!(
                action,
                crate::runtimes::ExternalSubagentAction::AttachTranscript { .. }
            ) {
                Some(AttachedSubagentGuard::acquire(
                    parent_cb.active_attached_subagents.clone(),
                ))
            } else {
                None
            };
            let _ = tx.send((action, attached_guard));
        });

        let mgr = self.clone();
        let handle = tokio::spawn(async move {
            use crate::runtimes::ExternalSubagentAction;

            let mut tracked: HashMap<String, ExternalChildTrack> = HashMap::new();

            while let Some((action, attached_guard)) = rx.recv().await {
                match action {
                    ExternalSubagentAction::Start {
                        call_id,
                        description,
                        agent_type,
                        prompt,
                        model_id,
                        started_at,
                    } => {
                        if tracked.contains_key(&call_id) {
                            continue;
                        }
                        let Ok(Some(parent_session)) =
                            mgr.store.get_session(&parent_live.session_id)
                        else {
                            continue;
                        };
                        let agent_type =
                            crate::tools::normalize_agent_type(&agent_type).to_string();
                        let description = if description.trim().is_empty() {
                            agent_type.clone()
                        } else {
                            description.trim().to_string()
                        };
                        let provider = parent_session
                            .provider_id
                            .clone()
                            .filter(|p| !p.trim().is_empty())
                            .unwrap_or_else(|| "runtime".into());
                        let eff_model = model_id
                            .filter(|m| !m.trim().is_empty())
                            .or_else(|| parent_session.model_id.clone());
                        let ctx_limit = eff_model
                            .as_deref()
                            .map(|m| crate::catalog::infer_context_limit(&provider, m))
                            .filter(|&n| n > 0)
                            .unwrap_or(parent_session.context_limit);
                        let child_id = blirp_core::new_id();
                        let now = started_at.unwrap_or_else(blirp_core::now_ms);
                        let child_session = Session {
                            id: child_id.clone(),
                            project_id: parent_session.project_id.clone(),
                            machine_id: parent_session.machine_id.clone(),
                            agent: format!("subagent:{agent_type}"),
                            agent_session_id: None,
                            origin: SessionOrigin::External,
                            cwd: parent_session.cwd.clone(),
                            title: Some(description.clone()),
                            status: SessionStatus::Working,
                            branch: parent_session.branch.clone(),
                            worktree: parent_session.worktree.clone(),
                            transcript_path: None,
                            started_at: now,
                            ended_at: None,
                            last_activity_at: now,
                            exit_code: None,
                            summary: None,
                            distilled_through_seq: -1,
                            tokens_in: 0,
                            tokens_out: 0,
                            cost_usd: 0.0,
                            parent_session_id: Some(parent_live.session_id.clone()),
                            stopped_by_user: false,
                            title_updated_at: 0,
                            project_updated_at: 0,
                            compacted_at: None,
                            context_near_full_at: None,
                            engine_kind: EngineKind::Runtime,
                            provider_id: Some(provider.clone()),
                            model_id: eff_model.clone(),
                            effort: parent_session.effort,
                            permission_mode: parent_session.permission_mode,
                            context_used: 0,
                            context_limit: ctx_limit,
                            cache_read_tokens: 0,
                            cache_write_tokens: 0,
                            spawned_by_tool_call_id: Some(call_id.clone()),
                            agent_type: Some(agent_type.clone()),
                            code_mode: false,
                        };
                        if let Err(e) = mgr.store.insert_session(&child_session) {
                            tracing::warn!(error = %e, %call_id, "failed to insert external subagent child session");
                            continue;
                        }
                        mgr.notify_session_updated(&child_session);

                        let child_live = Arc::new(LiveHarnessSession::new_managed_child(
                            &mgr.store,
                            &child_session,
                            parent_live.cwd.clone(),
                            parent_live.session_cancel.child_token(),
                            parent_live.gate.clone(),
                        ));
                        {
                            let mut map =
                                mgr.sessions.write().unwrap_or_else(PoisonError::into_inner);
                            map.insert(child_id.clone(), child_live.clone());
                        }
                        if !prompt.trim().is_empty() {
                            child_live.emit(HarnessEvent::UserMessage {
                                turn_id: format!("sub-{call_id}"),
                                turn_seq: Some(0),
                                text: prompt,
                                attachments: Vec::new(),
                                source: PromptSource::User,
                            });
                        }
                        child_live.emit(HarnessEvent::TurnStarted {
                            turn_id: format!("sub-{call_id}"),
                            provider_id: provider.clone(),
                            model_id: eff_model.clone().unwrap_or_default(),
                            effort: parent_session.effort.unwrap_or(EffortLevel::Medium),
                        });
                        {
                            let mut st = parent_live
                                .state
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            st.subagent_ids.push(child_id.clone());
                        }
                        let role_label = match &eff_model {
                            Some(m) => format!("{agent_type} ({provider}/{m})"),
                            None => format!("{agent_type} ({provider})"),
                        };
                        parent_live.emit(HarnessEvent::SubagentSpawned {
                            child_session_id: child_id.clone(),
                            role: role_label.clone(),
                            status: SessionStatus::Working,
                            call_id: Some(call_id.clone()),
                            description: Some(description.clone()),
                            agent_type: Some(agent_type.clone()),
                            model_id: eff_model.clone(),
                            tokens_used: Some(0),
                            tool_uses: Some(0),
                            summary: None,
                            started_at: Some(now),
                            ended_at: None,
                        });

                        tracked.insert(
                            call_id,
                            ExternalChildTrack {
                                child_id,
                                child_live,
                                description,
                                agent_type,
                                role_label,
                                model_id: eff_model,
                                started_at: now,
                                tokens_used: 0,
                                tool_uses: 0,
                                finished: false,
                            },
                        );
                    }
                    ExternalSubagentAction::Event { call_id, event } => {
                        let Some(track) = tracked.get_mut(&call_id) else {
                            continue;
                        };
                        if matches!(event, HarnessEvent::ToolCallStarted { .. }) {
                            track.tool_uses = track.tool_uses.saturating_add(1);
                        }
                        if let HarnessEvent::UsageUpdated {
                            tokens_in,
                            tokens_out,
                            cache_read,
                            cache_write,
                            context_used,
                            context_limit,
                            cost_usd,
                            ..
                        } = &event
                        {
                            let total = tokens_in
                                .saturating_add(*tokens_out)
                                .saturating_add(*cache_read)
                                .saturating_add(*cache_write);
                            track.tokens_used = track.tokens_used.max(total);
                            let _ = mgr.store.modify_session(&track.child_id, |s| {
                                s.tokens_in = s.tokens_in.max(*tokens_in);
                                s.tokens_out = s.tokens_out.max(*tokens_out);
                                s.cache_read_tokens = s.cache_read_tokens.max(*cache_read);
                                s.cache_write_tokens = s.cache_write_tokens.max(*cache_write);
                                if *context_limit > 0 {
                                    s.context_limit = *context_limit;
                                }
                                if *context_used > 0 {
                                    s.context_used =
                                        runtime::clamp_context_used(*context_used, s.context_limit);
                                }
                                if *cost_usd > 0.0 {
                                    s.cost_usd = s.cost_usd.max(*cost_usd);
                                } else if s.tokens_in > 0
                                    || s.tokens_out > 0
                                    || s.cache_read_tokens > 0
                                    || s.cache_write_tokens > 0
                                {
                                    let est = crate::catalog::estimate_cost_for_model(
                                        s.provider_id.as_deref().unwrap_or(&s.agent),
                                        s.model_id.as_deref().unwrap_or(""),
                                        &crate::ir::UsageReport {
                                            tokens_in: s.tokens_in,
                                            tokens_out: s.tokens_out,
                                            cache_read: s.cache_read_tokens,
                                            cache_write: s.cache_write_tokens,
                                        },
                                    );
                                    s.cost_usd = s.cost_usd.max(est);
                                }
                                s.last_activity_at = blirp_core::now_ms();
                            });
                        }
                        track.child_live.emit(event);
                    }
                    ExternalSubagentAction::Progress {
                        call_id,
                        tokens_used,
                        tool_uses,
                    } => {
                        let Some(track) = tracked.get_mut(&call_id) else {
                            continue;
                        };
                        if track.finished {
                            continue;
                        }
                        if let Some(tok) = tokens_used {
                            track.tokens_used = track.tokens_used.max(tok);
                        }
                        if let Some(uses) = tool_uses {
                            track.tool_uses = track.tool_uses.max(uses);
                        }
                        parent_live.emit_subagent_progress(HarnessEvent::SubagentSpawned {
                            child_session_id: track.child_id.clone(),
                            role: track.role_label.clone(),
                            status: SessionStatus::Working,
                            call_id: Some(call_id),
                            description: Some(track.description.clone()),
                            agent_type: Some(track.agent_type.clone()),
                            model_id: track.model_id.clone(),
                            tokens_used: Some(track.tokens_used),
                            tool_uses: Some(track.tool_uses),
                            summary: None,
                            started_at: Some(track.started_at),
                            ended_at: None,
                        });
                    }
                    ExternalSubagentAction::AttachTranscript { call_id, source } => {
                        let Some(track) = tracked.remove(&call_id) else {
                            continue;
                        };
                        let attached_guard = attached_guard.unwrap_or_else(|| {
                            AttachedSubagentGuard::acquire(
                                parent_live.active_attached_subagents.clone(),
                            )
                        });
                        tokio::spawn(tail_acp_subagent_transcript(
                            mgr.clone(),
                            parent_live.clone(),
                            call_id,
                            track,
                            source,
                            attached_guard,
                        ));
                    }
                    ExternalSubagentAction::Finish {
                        call_id,
                        status,
                        summary,
                        tokens_used,
                        tool_uses,
                    } => {
                        let Some(track) = tracked.get_mut(&call_id) else {
                            continue;
                        };
                        if track.finished {
                            continue;
                        }
                        track.finished = true;
                        if let Some(tok) = tokens_used {
                            track.tokens_used = track.tokens_used.max(tok);
                        }
                        if let Some(uses) = tool_uses {
                            track.tool_uses = track.tool_uses.max(uses);
                        }
                        let end_now = blirp_core::now_ms();
                        let stop_reason = match status {
                            SessionStatus::Failed => StopReason::Error,
                            SessionStatus::Detached => StopReason::Cancelled,
                            _ => StopReason::EndTurn,
                        };
                        track.child_live.emit(HarnessEvent::TurnFinished {
                            turn_id: format!("sub-{call_id}"),
                            stop_reason,
                            duration_ms: end_now.saturating_sub(track.started_at).max(0),
                        });
                        track.child_live.finish_turn();
                        track.child_live.flush_persisted_events().await;
                        if let Ok(updated) = mgr.store.modify_session(&track.child_id, |s| {
                            s.status = status;
                            if status == SessionStatus::Detached {
                                s.stopped_by_user = true;
                            }
                            if let Some(ref sum) = summary {
                                s.summary = Some(serde_json::Value::String(sum.clone()));
                            }
                            s.ended_at = Some(end_now);
                            s.last_activity_at = end_now;
                        }) {
                            mgr.notify_session_updated(&updated);
                        }
                        {
                            let mut map =
                                mgr.sessions.write().unwrap_or_else(PoisonError::into_inner);
                            map.remove(&track.child_id);
                        }
                        track.child_live.mark_closed();
                        parent_live.emit(HarnessEvent::SubagentSpawned {
                            child_session_id: track.child_id.clone(),
                            role: track.role_label.clone(),
                            status,
                            call_id: Some(call_id),
                            description: Some(track.description.clone()),
                            agent_type: Some(track.agent_type.clone()),
                            model_id: track.model_id.clone(),
                            tokens_used: Some(track.tokens_used),
                            tool_uses: Some(track.tool_uses),
                            summary,
                            started_at: Some(track.started_at),
                            ended_at: Some(end_now),
                        });
                    }
                }
            }

            // Safety net: finalize any external child that was still open when the
            // parent turn ended abnormally without emitting `Finish`.
            for (call_id, mut track) in tracked {
                if track.finished {
                    continue;
                }
                track.finished = true;
                let end_now = blirp_core::now_ms();
                track.child_live.emit(HarnessEvent::TurnFinished {
                    turn_id: format!("sub-{call_id}"),
                    stop_reason: StopReason::Cancelled,
                    duration_ms: end_now.saturating_sub(track.started_at).max(0),
                });
                track.child_live.finish_turn();
                track.child_live.flush_persisted_events().await;
                if let Ok(updated) = mgr.store.modify_session(&track.child_id, |s| {
                    s.status = SessionStatus::Detached;
                    s.stopped_by_user = true;
                    s.ended_at = Some(end_now);
                    s.last_activity_at = end_now;
                }) {
                    mgr.notify_session_updated(&updated);
                }
                {
                    let mut map = mgr.sessions.write().unwrap_or_else(PoisonError::into_inner);
                    map.remove(&track.child_id);
                }
                track.child_live.mark_closed();
                parent_live.emit(HarnessEvent::SubagentSpawned {
                    child_session_id: track.child_id,
                    role: track.role_label,
                    status: SessionStatus::Detached,
                    call_id: Some(call_id),
                    description: Some(track.description),
                    agent_type: Some(track.agent_type),
                    model_id: track.model_id,
                    tokens_used: Some(track.tokens_used),
                    tool_uses: Some(track.tool_uses),
                    summary: None,
                    started_at: Some(track.started_at),
                    ended_at: Some(end_now),
                });
            }
        });

        (callback, handle)
    }

    fn notify_session_updated(&self, session: &Session) {
        if let Some(ref tx) = self.server_events {
            let _ = tx.send(ServerEvent::SessionUpdated {
                session: session.clone(),
            });
        }
    }

    async fn connected_providers_catalog(&self, cfg: &Config) -> Vec<ProviderInfo> {
        let mut providers: Vec<ProviderInfo> = Vec::new();
        let builtin_native: [(&str, &str, bool); 5] = [
            ("anthropic", "Anthropic", false),
            ("openai", "OpenAI", false),
            ("deepseek", "DeepSeek", false),
            ("openrouter", "OpenRouter", true),
            ("gemini", "Google Gemini", false),
        ];

        let make_model_spec = |provider_id: &str, model_id: &str| ModelSpec {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            display_name: model_id.to_string(),
            engine_kind: EngineKind::Native,
            context_limit: crate::catalog::infer_context_limit(provider_id, model_id),
            max_output_tokens: crate::catalog::infer_max_output_tokens(provider_id, model_id),
            pricing: ModelPricing {
                input_per_million: 0.0,
                output_per_million: 0.0,
                cache_read_per_million: 0.0,
                cache_write_per_million: 0.0,
            },
            supports_tools: true,
            supports_vision: false,
            supports_cache: false,
            effort_levels: vec![EffortLevel::Medium],
        };

        for (id, display_name, supports_oauth) in builtin_native {
            let pcfg = cfg.providers.get(id);
            let enabled = pcfg.is_none_or(|p| p.enabled);
            if !enabled {
                continue;
            }
            let (secret, auth_source, auth_hint) = resolve_provider_secret(&self.paths, id);
            if secret.is_none() {
                continue;
            }
            let secret_base = read_provider_secret(&self.paths, id)
                .ok()
                .flatten()
                .and_then(|s| s.base_url);
            let base_url = pcfg.and_then(|p| p.base_url.clone()).or(secret_base);
            let mut models = builtin_models_for_provider(id);
            if let Some(dm) = pcfg
                .and_then(|p| p.default_model.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !models.iter().any(|m| m.model_id == dm)
            {
                models.insert(0, make_model_spec(id, dm));
            }
            providers.push(ProviderInfo {
                id: id.into(),
                display_name: display_name.into(),
                kind: ProviderKind::NativeApi,
                engine_kind: EngineKind::Native,
                enabled: true,
                configured: true,
                auth_source,
                auth_hint,
                base_url,
                supports_oauth,
                version: None,
                detail: None,
                models,
                capabilities: capabilities_for_provider(EngineKind::Native, id),
            });
        }

        // Local Ollama probe (mirrors `catalog.rs:1488-1514`).
        let ollama_cfg = cfg.providers.get("ollama");
        if ollama_cfg.is_none_or(|p| p.enabled) {
            let ollama_base = ollama_cfg
                .and_then(|p| p.base_url.clone())
                .or_else(|| {
                    read_provider_secret(&self.paths, "ollama")
                        .ok()
                        .flatten()
                        .and_then(|s| s.base_url)
                })
                .unwrap_or_else(|| crate::catalog::DEFAULT_OLLAMA_BASE_URL.to_string());
            if let Ok(mut ollama_models) =
                crate::catalog::probe_ollama_models(&self.http, &ollama_base).await
                && !ollama_models.is_empty()
            {
                if let Some(dm) = ollama_cfg
                    .and_then(|p| p.default_model.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && !ollama_models.iter().any(|m| m.model_id == dm)
                {
                    ollama_models.insert(0, make_model_spec("ollama", dm));
                }
                providers.push(ProviderInfo {
                    id: "ollama".into(),
                    display_name: "Ollama (Local)".into(),
                    kind: ProviderKind::NativeApi,
                    engine_kind: EngineKind::Native,
                    enabled: true,
                    configured: true,
                    auth_source: blirp_core::model::ProviderAuthSource::None,
                    auth_hint: None,
                    base_url: Some(ollama_base),
                    supports_oauth: false,
                    version: None,
                    detail: None,
                    models: ollama_models,
                    capabilities: capabilities_for_provider(EngineKind::Native, "ollama"),
                });
            }
        }

        // Custom OpenAI-compatible native providers in `[providers.<id>]`.
        for (id, pcfg) in &cfg.providers {
            if matches!(
                id.as_str(),
                "anthropic"
                    | "openai"
                    | "deepseek"
                    | "openrouter"
                    | "gemini"
                    | "ollama"
                    | "codex"
                    | "claude_code"
                    | "antigravity"
                    | "opencode"
                    | "copilot"
                    | "gemini_cli"
            ) || !pcfg.enabled
                || pcfg.command.is_some()
            {
                continue;
            }
            let (secret, auth_source, auth_hint) = resolve_provider_secret(&self.paths, id);
            let secret_base = read_provider_secret(&self.paths, id)
                .ok()
                .flatten()
                .and_then(|s| s.base_url);
            let base_url = pcfg.base_url.clone().or(secret_base);
            if base_url.is_none() && secret.is_none() {
                continue;
            }
            let mut models = Vec::new();
            if let Some(dm) = pcfg
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                models.push(make_model_spec(id, dm));
            }
            providers.push(ProviderInfo {
                id: id.clone(),
                display_name: id.clone(),
                kind: ProviderKind::NativeApi,
                engine_kind: EngineKind::Native,
                enabled: true,
                configured: true,
                auth_source,
                auth_hint,
                base_url,
                supports_oauth: false,
                version: None,
                detail: None,
                models,
                capabilities: capabilities_for_provider(EngineKind::Native, id),
            });
        }

        // All runtime providers (built-in subscription/ACP CLIs + custom ACP providers).
        let paths_owned = self.paths.clone();
        let cfg_owned = cfg.clone();
        let runtime_providers = tokio::task::spawn_blocking(move || {
            crate::runtimes::detect_runtime_providers(&paths_owned, &cfg_owned)
        })
        .await
        .unwrap_or_default();
        providers.extend(
            runtime_providers
                .into_iter()
                .filter(|p| p.enabled && p.configured),
        );

        providers
    }
}

fn format_connected_providers_hint(providers: &[ProviderInfo]) -> String {
    let mut parts = Vec::new();
    for p in providers {
        if !p.enabled || !p.configured {
            continue;
        }
        let sample_models: Vec<&str> = p
            .models
            .iter()
            .map(|m| m.model_id.trim())
            .filter(|m| !m.is_empty())
            .take(4)
            .collect();
        if sample_models.is_empty() {
            parts.push(p.id.clone());
        } else {
            parts.push(format!("{} ({})", p.id, sample_models.join(", ")));
        }
    }
    parts.join("; ")
}

fn provider_find_model_exact<'a>(provider: &'a ProviderInfo, target: &str) -> Option<&'a str> {
    provider
        .models
        .iter()
        .find(|m| m.model_id == target)
        .map(|m| m.model_id.as_str())
}

fn provider_find_model_fuzzy<'a>(provider: &'a ProviderInfo, target: &str) -> Option<&'a str> {
    let target_lower = target.trim().to_ascii_lowercase();
    if target_lower.is_empty() {
        return None;
    }
    let target_bare = target_lower.rsplit('/').next().unwrap_or(&target_lower);
    provider
        .models
        .iter()
        .find(|m| {
            let cand = m.model_id.trim().to_ascii_lowercase();
            if cand == target_lower {
                return true;
            }
            let cand_bare = cand.rsplit('/').next().unwrap_or(&cand);
            !target_bare.is_empty() && cand_bare == target_bare
        })
        .map(|m| m.model_id.as_str())
}

fn find_connected_by_family(
    connected: &[&ProviderInfo],
    preferred_ids: &[&str],
    model_prefix: &str,
) -> Option<String> {
    for &pref in preferred_ids {
        if let Some(p) = connected.iter().find(|p| p.id.eq_ignore_ascii_case(pref)) {
            return Some(p.id.clone());
        }
    }
    connected
        .iter()
        .find(|p| {
            p.models.iter().any(|m| {
                let lower = m.model_id.trim().to_ascii_lowercase();
                let bare = lower.rsplit('/').next().unwrap_or(&lower);
                lower.starts_with(model_prefix) || bare.starts_with(model_prefix)
            })
        })
        .map(|p| p.id.clone())
}

fn resolve_subagent_provider_and_model(
    req_provider: Option<&str>,
    req_model: Option<&str>,
    default_provider: &str,
    default_model: &str,
    cfg: &Config,
    connected: &[ProviderInfo],
) -> (String, String) {
    let active: Vec<&ProviderInfo> = connected
        .iter()
        .filter(|p| p.enabled && p.configured)
        .collect();
    let req_provider = req_provider.map(str::trim).filter(|s| !s.is_empty());
    let req_model = req_model.map(str::trim).filter(|s| !s.is_empty());

    let (provider, matched_model): (String, Option<String>) = match req_provider {
        Some(raw) => {
            let norm = raw.to_ascii_lowercase();
            if let Some(exact) = active
                .iter()
                .find(|p| p.id == norm || p.id.eq_ignore_ascii_case(raw))
            {
                let resolved_m = req_model.map(|m| {
                    provider_find_model_exact(exact, m)
                        .or_else(|| {
                            let qualified = format!("{norm}/{m}");
                            provider_find_model_exact(exact, &qualified)
                        })
                        .or_else(|| provider_find_model_fuzzy(exact, m))
                        .unwrap_or(m)
                        .to_string()
                });
                (exact.id.clone(), resolved_m)
            } else if raw.eq_ignore_ascii_case(default_provider) {
                (default_provider.to_string(), None)
            } else if let Some(m) = req_model
                && let Some((by_model_id, by_model_spec)) = active
                    .iter()
                    .find_map(|p| {
                        provider_find_model_exact(p, m).map(|mm| (p.id.clone(), mm.to_string()))
                    })
                    .or_else(|| {
                        let qualified = format!("{norm}/{m}");
                        active.iter().find_map(|p| {
                            provider_find_model_exact(p, &qualified)
                                .map(|mm| (p.id.clone(), mm.to_string()))
                        })
                    })
                    .or_else(|| {
                        active.iter().find_map(|p| {
                            provider_find_model_fuzzy(p, m).map(|mm| (p.id.clone(), mm.to_string()))
                        })
                    })
            {
                (by_model_id, Some(by_model_spec))
            } else {
                let family_match = match norm.as_str() {
                    "claude" | "anthropic" => {
                        find_connected_by_family(&active, &["claude_code", "anthropic"], "claude-")
                    }
                    "gpt" | "openai" => {
                        find_connected_by_family(&active, &["codex", "openai"], "gpt-")
                    }
                    "gemini" | "google" => find_connected_by_family(
                        &active,
                        &["antigravity", "gemini_cli", "gemini"],
                        "gemini-",
                    ),
                    "deepseek" => find_connected_by_family(&active, &["deepseek"], "deepseek"),
                    _ => None,
                };
                if let Some(found) = family_match {
                    (found, None)
                } else if let Some(by_name) = active.iter().find(|p| {
                    p.id.eq_ignore_ascii_case(raw) || p.display_name.eq_ignore_ascii_case(raw)
                }) {
                    (by_name.id.clone(), None)
                } else {
                    (raw.to_string(), None)
                }
            }
        }
        None => {
            if let Some(m) = req_model {
                let default_prov = active
                    .iter()
                    .find(|p| p.id.eq_ignore_ascii_case(default_provider));
                if let Some(exact_m) = default_prov.and_then(|p| provider_find_model_exact(p, m)) {
                    (default_provider.to_string(), Some(exact_m.to_string()))
                } else if let Some((exact_p, exact_m)) = active.iter().find_map(|p| {
                    provider_find_model_exact(p, m).map(|mm| (p.id.clone(), mm.to_string()))
                }) {
                    (exact_p, Some(exact_m))
                } else if m == default_model {
                    (default_provider.to_string(), Some(m.to_string()))
                } else if let Some((p, sub_m)) = m.split_once('/')
                    && !p.trim().is_empty()
                    && !sub_m.trim().is_empty()
                {
                    let p_trim = p.trim();
                    let sub_m_trim = sub_m.trim();
                    let qualified_norm = format!("{}/{sub_m_trim}", p_trim.to_ascii_lowercase());
                    if let Some((q_p, q_m)) = active.iter().find_map(|prov| {
                        provider_find_model_exact(prov, &qualified_norm)
                            .map(|mm| (prov.id.clone(), mm.to_string()))
                    }) {
                        (q_p, Some(q_m))
                    } else {
                        return resolve_subagent_provider_and_model(
                            Some(p_trim),
                            Some(sub_m_trim),
                            default_provider,
                            default_model,
                            cfg,
                            connected,
                        );
                    }
                } else if let Some(fuzzy_m) =
                    default_prov.and_then(|p| provider_find_model_fuzzy(p, m))
                {
                    (default_provider.to_string(), Some(fuzzy_m.to_string()))
                } else if let Some((fuzzy_p, fuzzy_m)) = active.iter().find_map(|p| {
                    provider_find_model_fuzzy(p, m).map(|mm| (p.id.clone(), mm.to_string()))
                }) {
                    (fuzzy_p, Some(fuzzy_m))
                } else {
                    let lower = m.to_ascii_lowercase();
                    let bare = lower.rsplit('/').next().unwrap_or(&lower);
                    let inferred = if bare.starts_with("claude") {
                        find_connected_by_family(&active, &["claude_code", "anthropic"], "claude-")
                    } else if bare.starts_with("gpt")
                        || bare.starts_with("o1")
                        || bare.starts_with("o3")
                        || bare.starts_with("o4")
                    {
                        find_connected_by_family(&active, &["codex", "openai"], "gpt-")
                    } else if bare.starts_with("gemini") {
                        find_connected_by_family(
                            &active,
                            &["antigravity", "gemini_cli", "gemini"],
                            "gemini-",
                        )
                    } else if bare.starts_with("deepseek") {
                        find_connected_by_family(&active, &["deepseek"], "deepseek")
                    } else {
                        None
                    };
                    (
                        inferred.unwrap_or_else(|| default_provider.to_string()),
                        None,
                    )
                }
            } else {
                (default_provider.to_string(), None)
            }
        }
    };

    let model = if let Some(mm) = matched_model {
        mm
    } else if let Some(m) = req_model {
        m.to_string()
    } else if provider == default_provider {
        default_model.to_string()
    } else if let Some(dm) = cfg
        .providers
        .get(&provider)
        .and_then(|p| p.default_model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        dm.to_string()
    } else if let Some(first_connected) = active
        .iter()
        .find(|p| p.id == provider)
        .and_then(|p| p.models.first())
        .map(|m| m.model_id.clone())
    {
        first_connected
    } else if let Some(first_builtin) = builtin_models_for_provider(&provider).into_iter().next() {
        first_builtin.model_id
    } else {
        "default".to_string()
    };

    (provider, model)
}

#[allow(clippy::too_many_arguments)]
fn build_runtime_system_prompt(
    store: &Store,
    config: &Config,
    session_id: &str,
    project_id: &str,
    cwd: &Path,
    blirp_home: &Path,
    inject_memory: bool,
    providers_hint: Option<&str>,
    code_mode: bool,
    ask_user_mcp: bool,
    ask_user_native: bool,
) -> Option<String> {
    let mut sections = Vec::new();
    if let Some(rules) =
        crate::harness_rules::render_runtime_rules_section(config, cwd, Some(blirp_home))
    {
        sections.push(rules);
    }
    if let Ok(board) = store.get_harness_board(session_id)
        && let Some(reminder) = crate::context::render_board_reminder(&board)
    {
        sections.push(reminder);
    }
    if inject_memory && let Some(mem_block) = render_project_memory_block(store, config, project_id)
    {
        sections.push(mem_block);
    }
    sections.extend(crate::skills::render_blirp_context_sections(
        cwd,
        Some(blirp_home),
        true,
    ));
    if let Some(hint) = providers_hint.map(str::trim).filter(|s| !s.is_empty()) {
        sections.push(format!(
            "## Cross-Model Subagents (blirp MCP)\n\
             blirp exposes a `spawn_agent` tool via its `blirp` MCP server to spawn real child subagents on any connected provider or model, with live progress and transcripts shown in the user's Agents tab. \
             Use `blirp`'s `spawn_agent` whenever delegating subtasks to another provider or model. \
             Connected providers: {hint}"
        ));
    }
    if code_mode {
        sections.push(format!(
            "## Code Mode (blirp MCP `code_exec`)\n\
             Prefer `blirp`'s `code_exec` MCP tool over calling individual file/search/shell tools one by one.\n\n{}",
            crate::code_mode::CODE_MODE_SYSTEM_RULES
        ));
    }
    if ask_user_mcp {
        sections.push(
            "## Interactive Questions (blirp MCP `ask_user`)\n\
             When asking the user clarifying or multiple-choice questions, prefer calling `blirp`'s `ask_user` MCP tool with structured `questions` and `options` so blirp opens an interactive picker UI instead of plain-text option lists."
                .to_string(),
        );
    } else if ask_user_native {
        sections.push(
            "## Interactive Questions (`AskUserQuestion`)\n\
             When asking the user clarifying or multiple-choice questions, prefer calling `AskUserQuestion` with structured `questions` and `options` so blirp opens an interactive picker UI instead of plain-text option lists."
                .to_string(),
        );
    }
    (!sections.is_empty()).then(|| sections.join("\n\n"))
}

fn render_session_diff_for_review(diff: &SessionDiff) -> String {
    const MAX_DIFF_CHARS: usize = 48_000;
    let mut out = String::new();
    for file in &diff.files {
        out.push_str(&format!("--- a/{0}\n+++ b/{0}\n", file.path));
        for hunk in &file.hunks {
            out.push_str(&format!(
                "@@ -{},{} +{},{} @@\n",
                hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
            ));
            for line in &hunk.lines {
                let prefix = match line.kind {
                    DiffLineKind::Context => ' ',
                    DiffLineKind::Added => '+',
                    DiffLineKind::Removed => '-',
                };
                out.push(prefix);
                out.push_str(&line.text);
                out.push('\n');
                if out.len() >= MAX_DIFF_CHARS {
                    out.push_str("\n... [diff truncated]\n");
                    return out;
                }
            }
        }
    }
    out
}

struct ExternalChildTrack {
    child_id: String,
    child_live: Arc<LiveHarnessSession>,
    description: String,
    agent_type: String,
    role_label: String,
    model_id: Option<String>,
    started_at: i64,
    tokens_used: i64,
    tool_uses: u32,
    finished: bool,
}

fn unwrap_acp_transcript_args(raw: Option<&serde_json::Value>) -> serde_json::Value {
    let Some(val) = raw else {
        return serde_json::json!({});
    };
    match val {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let unwrapped = match v {
                    serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
                        .unwrap_or_else(|_| serde_json::Value::String(s.clone())),
                    other => other.clone(),
                };
                out.insert(k.clone(), unwrapped);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::String(s) => {
            serde_json::from_str::<serde_json::Value>(s).unwrap_or_else(|_| serde_json::json!({}))
        }
        other => other.clone(),
    }
}

struct AttachedSubagentGuard(Arc<AtomicUsize>);

impl AttachedSubagentGuard {
    fn acquire(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}

impl Drop for AttachedSubagentGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptMatch {
    Match,
    Mismatch,
    Unreadable,
}

async fn child_transcript_matches_prompt(path: &Path, prompt_needle: &str) -> PromptMatch {
    use tokio::io::AsyncReadExt;

    const MAX_INSPECT_BYTES: u64 = 64 * 1024;

    let Ok(file) = tokio::fs::File::open(path).await else {
        return PromptMatch::Unreadable;
    };
    let mut buf = Vec::new();
    if file
        .take(MAX_INSPECT_BYTES)
        .read_to_end(&mut buf)
        .await
        .is_err()
        || buf.is_empty()
    {
        return PromptMatch::Unreadable;
    }
    let text = String::from_utf8_lossy(&buf);
    let mut saw_parsed_content = false;
    let mut saw_any_line = false;
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(4)
    {
        saw_any_line = true;
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line)
            && let Some(content) = val.get("content").and_then(serde_json::Value::as_str)
        {
            saw_parsed_content = true;
            if collapse_whitespace(content).contains(prompt_needle) {
                return PromptMatch::Match;
            }
        } else if collapse_whitespace(line).contains(prompt_needle) {
            return PromptMatch::Match;
        }
    }
    if !saw_any_line {
        return PromptMatch::Unreadable;
    }
    if saw_parsed_content {
        return PromptMatch::Mismatch;
    }
    if buf.len() == MAX_INSPECT_BYTES as usize {
        return PromptMatch::Unreadable;
    }
    PromptMatch::Mismatch
}

fn extract_parent_subagent_transcript_path(
    trimmed: &str,
    parent_transcript_path: &Path,
) -> Option<PathBuf> {
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    if val.get("type").and_then(serde_json::Value::as_str) != Some("GENERIC") {
        return None;
    }
    let content = val.get("content").and_then(serde_json::Value::as_str)?;
    let has_subagent_envelope = content
        .trim_start()
        .starts_with("Created the following subagent:")
        || content
            .find('{')
            .zip(content.rfind('}'))
            .filter(|(s, e)| s < e)
            .and_then(|(s, e)| serde_json::from_str::<serde_json::Value>(&content[s..=e]).ok())
            .and_then(|v| v.as_object().cloned())
            .is_some_and(|obj| {
                obj.get("conversationId")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|v| !v.is_empty())
                    && obj
                        .get("logAbsoluteUri")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|v| !v.is_empty())
            });
    if !has_subagent_envelope {
        return None;
    }
    let path = crate::runtimes::acp::extract_acp_subagent_transcript_path(content)?;
    if path == parent_transcript_path {
        return None;
    }
    Some(path)
}

async fn discover_agy_subagent_transcript(
    parent_transcript_path: &Path,
    start_offset: u64,
    prompt_hint: &str,
    claimed: &Arc<Mutex<HashSet<PathBuf>>>,
    cancel: &CancellationToken,
) -> Option<PathBuf> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
    const POLL_INTERVAL: Duration = Duration::from_millis(200);
    const SINGLE_FALLBACK_AFTER: Duration = Duration::from_millis(800);
    const MULTI_FALLBACK_AFTER: Duration = Duration::from_millis(2000);
    const MAX_PARENT_SCAN_BYTES: u64 = 2 * 1024 * 1024;

    let prompt_needle: String = collapse_whitespace(prompt_hint).chars().take(60).collect();
    let started = Instant::now();

    loop {
        if cancel.is_cancelled() {
            return None;
        }

        let mut raw_candidates: Vec<PathBuf> = Vec::new();
        let mut seen_in_scan: HashSet<PathBuf> = HashSet::new();
        if let Ok(mut file) = tokio::fs::File::open(parent_transcript_path).await {
            let meta_len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
            let base_from = if meta_len < start_offset {
                0
            } else {
                start_offset
            };
            let tail_floor = meta_len.saturating_sub(MAX_PARENT_SCAN_BYTES);
            let read_from = base_from.max(tail_floor);
            let clamped_mid_file = read_from > base_from && read_from > 0;
            if meta_len > read_from && file.seek(std::io::SeekFrom::Start(read_from)).await.is_ok()
            {
                let mut buf = Vec::new();
                if (&mut file)
                    .take(MAX_PARENT_SCAN_BYTES)
                    .read_to_end(&mut buf)
                    .await
                    .is_ok()
                {
                    let text = String::from_utf8_lossy(&buf);
                    let scan_text = if clamped_mid_file {
                        text.split_once('\n').map_or("", |(_, rest)| rest)
                    } else {
                        text.as_ref()
                    };
                    for line in scan_text.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Some(path) =
                            extract_parent_subagent_transcript_path(trimmed, parent_transcript_path)
                            && seen_in_scan.insert(path.clone())
                        {
                            raw_candidates.push(path);
                        }
                    }
                }
            }
        }

        let candidates: Vec<PathBuf> = {
            let guard = claimed.lock().unwrap_or_else(PoisonError::into_inner);
            raw_candidates
                .into_iter()
                .filter(|p| !guard.contains(p))
                .collect()
        };

        if !candidates.is_empty() {
            if !prompt_needle.is_empty() {
                let mut unreadable_candidates: Vec<PathBuf> = Vec::new();
                for cand in &candidates {
                    match child_transcript_matches_prompt(cand, &prompt_needle).await {
                        PromptMatch::Match => {
                            let mut guard = claimed.lock().unwrap_or_else(PoisonError::into_inner);
                            if guard.insert(cand.clone()) {
                                return Some(cand.clone());
                            }
                        }
                        PromptMatch::Unreadable => {
                            unreadable_candidates.push(cand.clone());
                        }
                        PromptMatch::Mismatch => {}
                    }
                }

                let elapsed = started.elapsed();
                if unreadable_candidates.len() == 1
                    && candidates.len() == 1
                    && elapsed >= SINGLE_FALLBACK_AFTER
                {
                    let cand = unreadable_candidates[0].clone();
                    let mut guard = claimed.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.insert(cand.clone()) {
                        return Some(cand);
                    }
                }

                if elapsed >= MULTI_FALLBACK_AFTER {
                    let mut guard = claimed.lock().unwrap_or_else(PoisonError::into_inner);
                    for cand in unreadable_candidates {
                        if guard.insert(cand.clone()) {
                            return Some(cand);
                        }
                    }
                }
            } else {
                let elapsed = started.elapsed();
                if candidates.len() == 1 && elapsed >= SINGLE_FALLBACK_AFTER {
                    let cand = candidates[0].clone();
                    let mut guard = claimed.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.insert(cand.clone()) {
                        return Some(cand);
                    }
                }

                if elapsed >= MULTI_FALLBACK_AFTER {
                    let mut guard = claimed.lock().unwrap_or_else(PoisonError::into_inner);
                    for cand in candidates {
                        if guard.insert(cand.clone()) {
                            return Some(cand);
                        }
                    }
                }
            }
        }

        if started.elapsed() >= DISCOVERY_TIMEOUT {
            return None;
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => return None,
            () = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
}

async fn tail_acp_subagent_transcript(
    mgr: HarnessManager,
    parent_live: Arc<LiveHarnessSession>,
    call_id: String,
    mut track: ExternalChildTrack,
    source: crate::runtimes::ExternalSubagentTranscriptSource,
    attached_guard: AttachedSubagentGuard,
) {
    let _attached_guard = attached_guard;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    const POLL_INTERVAL: Duration = Duration::from_millis(300);
    const MISSING_FILE_TIMEOUT: Duration = Duration::from_secs(30);
    const IDLE_TIMEOUT: Duration = Duration::from_secs(20 * 60);
    const POST_SEND_IDLE_GRACE: Duration = Duration::from_secs(8);
    const MAX_READ_CHUNK_BYTES: u64 = 256 * 1024;
    const MAX_PARTIAL_LINE_BYTES: usize = 4 * 1024 * 1024;

    let sub_turn_id = format!("sub-{call_id}");
    let mut pending_tool_calls: VecDeque<(String, String, ToolCategory, Instant)> = VecDeque::new();
    let mut total_in: i64 = 0;
    let mut total_out: i64 = 0;
    let mut total_cache_read: i64 = 0;
    let mut last_send_message: Option<String> = None;
    let mut sent_message_to_parent = false;
    let mut last_planner_text: Option<String> = None;
    let mut seq_counter: u64 = 0;

    let resolved_path = match source {
        crate::runtimes::ExternalSubagentTranscriptSource::Direct(p) => {
            parent_live
                .claimed_agy_transcripts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(p.clone());
            Some(p)
        }
        crate::runtimes::ExternalSubagentTranscriptSource::ParentDiscovery {
            parent_transcript_path,
            start_offset,
            prompt_hint,
        } => {
            discover_agy_subagent_transcript(
                &parent_transcript_path,
                start_offset,
                &prompt_hint,
                &parent_live.claimed_agy_transcripts,
                &parent_live.session_cancel,
            )
            .await
        }
    };

    let mut offset: u64 = 0;
    let mut partial_line: Vec<u8> = Vec::new();
    let mut discarding_oversized_line = false;
    let mut file_seen = false;
    let started_wait = Instant::now();
    let mut last_progress = Instant::now();

    let mut discovery_failed = false;
    let final_status = if let Some(transcript_path) = resolved_path {
        'tail: loop {
            match tokio::fs::File::open(&transcript_path).await {
                Ok(mut file) => {
                    file_seen = true;
                    let meta_len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
                    if meta_len > offset
                        && file.seek(std::io::SeekFrom::Start(offset)).await.is_ok()
                    {
                        let mut chunk = Vec::new();
                        if let Ok(n) = (&mut file)
                            .take(MAX_READ_CHUNK_BYTES)
                            .read_to_end(&mut chunk)
                            .await
                            && n > 0
                        {
                            offset = offset.saturating_add(u64::try_from(n).unwrap_or(0));
                            last_progress = Instant::now();
                            partial_line.extend_from_slice(&chunk);
                            let mut pos = 0usize;
                            while let Some(rel) =
                                partial_line[pos..].iter().position(|&b| b == b'\n')
                            {
                                let end = pos + rel;
                                let line_slice = &partial_line[pos..end];
                                pos = end + 1;
                                if discarding_oversized_line {
                                    discarding_oversized_line = false;
                                    continue;
                                }
                                let line_str = String::from_utf8_lossy(line_slice);
                                let trimmed = line_str.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
                                else {
                                    continue;
                                };
                                match val.get("type").and_then(serde_json::Value::as_str) {
                                    Some("PLANNER_RESPONSE") => {
                                        let step_in = val
                                            .get("input_tokens")
                                            .and_then(serde_json::Value::as_i64)
                                            .unwrap_or(0);
                                        let step_out = val
                                            .get("output_tokens")
                                            .and_then(serde_json::Value::as_i64)
                                            .unwrap_or(0);
                                        let step_cr = val
                                            .get("cache_read_tokens")
                                            .and_then(serde_json::Value::as_i64)
                                            .unwrap_or(0);
                                        if step_in > 0 || step_out > 0 || step_cr > 0 {
                                            total_in = total_in.saturating_add(step_in);
                                            total_out = total_out.saturating_add(step_out);
                                            total_cache_read =
                                                total_cache_read.saturating_add(step_cr);
                                            let total = total_in
                                                .saturating_add(total_out)
                                                .saturating_add(total_cache_read);
                                            track.tokens_used = track.tokens_used.max(total);
                                            track.child_live.emit(HarnessEvent::UsageUpdated {
                                                turn_id: sub_turn_id.clone(),
                                                tokens_in: total_in,
                                                tokens_out: total_out,
                                                cache_read: total_cache_read,
                                                cache_write: 0,
                                                context_used: step_in.saturating_add(step_cr),
                                                context_limit: 0,
                                                cost_usd: 0.0,
                                            });
                                            let _ =
                                                mgr.store.modify_session(&track.child_id, |s| {
                                                    s.tokens_in = total_in;
                                                    s.tokens_out = total_out;
                                                    s.cache_read_tokens = total_cache_read;
                                                    s.last_activity_at = blirp_core::now_ms();
                                                });
                                        }

                                        if let Some(thinking) = val
                                            .get("thinking")
                                            .and_then(serde_json::Value::as_str)
                                            .filter(|s| !s.is_empty())
                                        {
                                            track.child_live.emit(HarnessEvent::ThinkingDelta {
                                                turn_id: sub_turn_id.clone(),
                                                text: thinking.to_string(),
                                            });
                                            track.child_live.emit(HarnessEvent::ThinkingDone {
                                                turn_id: sub_turn_id.clone(),
                                                duration_ms: 0,
                                            });
                                        }

                                        let tool_calls = val
                                            .get("tool_calls")
                                            .and_then(serde_json::Value::as_array);
                                        let has_tool_calls =
                                            tool_calls.is_some_and(|arr| !arr.is_empty());
                                        if let Some(tcs) = tool_calls {
                                            for tc in tcs {
                                                let raw_name = tc
                                                    .get("name")
                                                    .and_then(serde_json::Value::as_str)
                                                    .unwrap_or("tool");
                                                let clean_args =
                                                    unwrap_acp_transcript_args(tc.get("args"));
                                                if raw_name.eq_ignore_ascii_case("send_message")
                                                    && let Some(msg) = clean_args
                                                        .get("Message")
                                                        .or_else(|| clean_args.get("message"))
                                                        .and_then(serde_json::Value::as_str)
                                                        .map(str::trim)
                                                        .filter(|s| !s.is_empty())
                                                {
                                                    last_send_message = Some(msg.to_string());
                                                }
                                                let (canon_name, cat, norm_input) =
                                                    crate::runtimes::normalize_tool_call(
                                                        raw_name, None, clean_args,
                                                    );
                                                seq_counter = seq_counter.saturating_add(1);
                                                let sub_call_id =
                                                    format!("acp-tr-{call_id}-{seq_counter}");
                                                track.child_live.emit(
                                                    HarnessEvent::ToolCallStarted {
                                                        turn_id: sub_turn_id.clone(),
                                                        call_id: sub_call_id.clone(),
                                                        name: canon_name,
                                                        category: cat,
                                                        input_preview: norm_input,
                                                    },
                                                );
                                                pending_tool_calls.push_back((
                                                    sub_call_id,
                                                    raw_name.to_string(),
                                                    cat,
                                                    Instant::now(),
                                                ));
                                                track.tool_uses = track.tool_uses.saturating_add(1);
                                            }
                                        }

                                        parent_live.emit_subagent_progress(
                                            HarnessEvent::SubagentSpawned {
                                                child_session_id: track.child_id.clone(),
                                                role: track.role_label.clone(),
                                                status: SessionStatus::Working,
                                                call_id: Some(call_id.clone()),
                                                description: Some(track.description.clone()),
                                                agent_type: Some(track.agent_type.clone()),
                                                model_id: track.model_id.clone(),
                                                tokens_used: Some(track.tokens_used),
                                                tool_uses: Some(track.tool_uses),
                                                summary: None,
                                                started_at: Some(track.started_at),
                                                ended_at: None,
                                            },
                                        );

                                        let status = val
                                            .get("status")
                                            .and_then(serde_json::Value::as_str)
                                            .unwrap_or_default();
                                        if matches!(status, "FAILED" | "ERROR") {
                                            if let Some(content) = val
                                                .get("content")
                                                .and_then(serde_json::Value::as_str)
                                                .map(str::trim)
                                                .filter(|s| !s.is_empty())
                                            {
                                                last_planner_text = Some(content.to_string());
                                            }
                                            break 'tail SessionStatus::Failed;
                                        }
                                        if matches!(status, "CANCELLED" | "CANCELED") {
                                            break 'tail SessionStatus::Detached;
                                        }
                                        if status == "DONE" && !has_tool_calls {
                                            if let Some(content) = val
                                                .get("content")
                                                .and_then(serde_json::Value::as_str)
                                                .map(str::trim)
                                                .filter(|s| !s.is_empty())
                                            {
                                                last_planner_text = Some(content.to_string());
                                            }
                                            if sent_message_to_parent
                                                || last_send_message.is_some()
                                                || last_planner_text.is_some()
                                            {
                                                break 'tail SessionStatus::Completed;
                                            }
                                        }
                                    }
                                    Some("GENERIC") => {
                                        if let Some((tc_id, tc_name, tc_cat, tc_started)) =
                                            pending_tool_calls.pop_front()
                                        {
                                            let content = val
                                                .get("content")
                                                .and_then(serde_json::Value::as_str)
                                                .unwrap_or_default();
                                            if tc_name.eq_ignore_ascii_case("send_message")
                                                || content.starts_with("Message sent to ")
                                                || content.contains("Message sent to")
                                            {
                                                sent_message_to_parent = true;
                                            }
                                            if !content.is_empty() {
                                                let clipped: String =
                                                    content.chars().take(8192).collect();
                                                track.child_live.emit(
                                                    HarnessEvent::ToolOutputDelta {
                                                        turn_id: sub_turn_id.clone(),
                                                        call_id: tc_id.clone(),
                                                        stream: OutputStream::Stdout,
                                                        chunk: clipped,
                                                    },
                                                );
                                            }
                                            let duration_ms =
                                                i64::try_from(tc_started.elapsed().as_millis())
                                                    .unwrap_or(0);
                                            let summary = crate::runtimes::compact_tool_summary(
                                                tc_cat,
                                                true,
                                                (!content.is_empty()).then_some(content),
                                                "ok",
                                            );
                                            track.child_live.emit(HarnessEvent::ToolCallFinished {
                                                turn_id: sub_turn_id.clone(),
                                                call_id: tc_id,
                                                ok: true,
                                                duration_ms,
                                                summary,
                                            });
                                        }
                                    }
                                    _ => {
                                        let status = val
                                            .get("status")
                                            .and_then(serde_json::Value::as_str)
                                            .unwrap_or_default();
                                        if matches!(status, "FAILED" | "ERROR") {
                                            if let Some(content) = val
                                                .get("content")
                                                .and_then(serde_json::Value::as_str)
                                                .map(str::trim)
                                                .filter(|s| !s.is_empty())
                                            {
                                                last_planner_text = Some(content.to_string());
                                            }
                                            break 'tail SessionStatus::Failed;
                                        }
                                        if matches!(status, "CANCELLED" | "CANCELED") {
                                            break 'tail SessionStatus::Detached;
                                        }
                                    }
                                }
                            }
                            if pos > 0 {
                                partial_line.drain(..pos);
                            }
                            if partial_line.len() > MAX_PARTIAL_LINE_BYTES {
                                partial_line.clear();
                                discarding_oversized_line = true;
                            }
                        }
                    }
                }
                Err(_) => {
                    if !file_seen && started_wait.elapsed() >= MISSING_FILE_TIMEOUT {
                        break 'tail SessionStatus::Detached;
                    }
                    if file_seen && last_progress.elapsed() >= IDLE_TIMEOUT {
                        break 'tail SessionStatus::Detached;
                    }
                }
            }

            if sent_message_to_parent && last_progress.elapsed() >= POST_SEND_IDLE_GRACE {
                break 'tail SessionStatus::Completed;
            }
            if file_seen && last_progress.elapsed() >= IDLE_TIMEOUT {
                break 'tail if last_send_message.is_some() || last_planner_text.is_some() {
                    SessionStatus::Completed
                } else {
                    SessionStatus::Detached
                };
            }

            tokio::select! {
                biased;
                () = parent_live.session_cancel.cancelled() => {
                    break 'tail SessionStatus::Detached;
                }
                () = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        }
    } else if parent_live.session_cancel.is_cancelled() {
        SessionStatus::Detached
    } else {
        discovery_failed = true;
        SessionStatus::Failed
    };

    track.finished = true;
    let ok_final = final_status == SessionStatus::Completed;
    while let Some((tc_id, _tc_name, _tc_cat, tc_started)) = pending_tool_calls.pop_front() {
        let duration_ms = i64::try_from(tc_started.elapsed().as_millis()).unwrap_or(0);
        track.child_live.emit(HarnessEvent::ToolCallFinished {
            turn_id: sub_turn_id.clone(),
            call_id: tc_id,
            ok: ok_final,
            duration_ms,
            summary: if ok_final { "ok" } else { "cancelled" }.to_string(),
        });
    }

    let final_text = last_send_message.or(last_planner_text);
    if let Some(ref text) = final_text
        && !text.trim().is_empty()
    {
        track.child_live.emit(HarnessEvent::TextDelta {
            turn_id: sub_turn_id.clone(),
            text: text.clone(),
        });
    }
    let summary = final_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| crate::runtimes::truncate_summary(s, 16_000))
        .or_else(|| {
            discovery_failed
                .then(|| "Could not locate Antigravity subagent transcript.".to_string())
        });

    let end_now = blirp_core::now_ms();
    let stop_reason = match final_status {
        SessionStatus::Failed => StopReason::Error,
        SessionStatus::Detached => StopReason::Cancelled,
        _ => StopReason::EndTurn,
    };
    track.child_live.emit(HarnessEvent::TurnFinished {
        turn_id: sub_turn_id,
        stop_reason,
        duration_ms: end_now.saturating_sub(track.started_at).max(0),
    });
    track.child_live.finish_turn();
    track.child_live.flush_persisted_events().await;
    if let Ok(updated) = mgr.store.modify_session(&track.child_id, |s| {
        s.status = final_status;
        if final_status == SessionStatus::Detached {
            s.stopped_by_user = true;
        }
        if let Some(ref sum) = summary {
            s.summary = Some(serde_json::Value::String(sum.clone()));
        }
        s.tokens_in = total_in;
        s.tokens_out = total_out;
        s.cache_read_tokens = total_cache_read;
        s.ended_at = Some(end_now);
        s.last_activity_at = end_now;
    }) {
        mgr.notify_session_updated(&updated);
    }
    {
        let mut map = mgr.sessions.write().unwrap_or_else(PoisonError::into_inner);
        map.remove(&track.child_id);
    }
    track.child_live.mark_closed();
    parent_live.emit(HarnessEvent::SubagentSpawned {
        child_session_id: track.child_id,
        role: track.role_label,
        status: final_status,
        call_id: Some(call_id),
        description: Some(track.description),
        agent_type: Some(track.agent_type),
        model_id: track.model_id,
        tokens_used: Some(track.tokens_used),
        tool_uses: Some(track.tool_uses),
        summary,
        started_at: Some(track.started_at),
        ended_at: Some(end_now),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use blirp_core::model::{PendingApproval, RiskLevel};
    use blirp_core::store::StoredCheckpoint;

    #[tokio::test]
    async fn tool_output_and_summary_are_redacted_before_persistence() {
        let (_dir, _, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();
        let live = mgr.ensure_live_session(&session.id).unwrap();
        let mut rx = live.events_tx.subscribe();
        let secret = "a7B9k4P2v8Z1x0Q3";
        live.emit(HarnessEvent::ToolOutputDelta {
            turn_id: "t".into(),
            call_id: "c".into(),
            stream: OutputStream::Stdout,
            chunk: format!("Authorization: Bearer {secret}"),
        });
        live.emit(HarnessEvent::ToolCallFinished {
            turn_id: "t".into(),
            call_id: "c".into(),
            ok: true,
            duration_ms: 1,
            summary: serde_json::json!({"token": secret}).to_string(),
        });
        live.flush_persisted_events().await;
        let rows = store.list_harness_events(&session.id).unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            let sent = rx.try_recv().unwrap();
            assert_eq!(sent.seq, row.seq);
            for event in [sent.event, row.event] {
                let text = match event {
                    HarnessEvent::ToolOutputDelta { chunk, .. } => chunk,
                    HarnessEvent::ToolCallFinished { summary, .. } => summary,
                    _ => panic!("unexpected event"),
                };
                assert!(!text.contains(secret));
            }
        }
    }

    #[tokio::test]
    async fn enriched_tool_start_updates_original_row_without_disrupting_deltas() {
        let (_dir, _, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();
        let live = mgr.ensure_live_session(&session.id).unwrap();
        let start = |turn: &str, input_preview| HarnessEvent::ToolCallStarted {
            turn_id: turn.into(),
            call_id: "c".into(),
            name: "Read".into(),
            category: ToolCategory::Read,
            input_preview,
        };
        let delta = || HarnessEvent::TextDelta {
            turn_id: "t".into(),
            text: "x".into(),
        };
        let first = live.emit(start("t", serde_json::json!({})));
        live.emit(delta());
        live.flush_persisted_events().await;
        let enriched = live.emit(start(
            "t",
            serde_json::json!({"path":"lib.rs", "header":"Authorization: Bearer a7B9k4P2v8Z1x0Q3"}),
        ));
        assert!(enriched.seq > first.seq);
        live.emit(delta());
        live.emit(start("other", serde_json::json!({})));
        live.flush_persisted_events().await;
        let rows = store.list_harness_events(&session.id).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].seq, first.seq);
        assert!(
            matches!(&rows[0].event, HarnessEvent::ToolCallStarted { input_preview, .. }
            if input_preview["path"] == "lib.rs" && !input_preview.to_string().contains("a7B9k4P2v8Z1x0Q3"))
        );
        assert!(matches!(&rows[1].event, HarnessEvent::TextDelta { text, .. } if text == "xx"));
        assert!(
            matches!(&rows[2].event, HarnessEvent::ToolCallStarted { turn_id, .. } if turn_id == "other")
        );
        let state = live.state.lock().unwrap();
        assert_eq!(state.snapshot_events.len(), 3);
        assert_eq!(state.snapshot_events[0].seq, first.seq);
    }

    #[tokio::test]
    async fn backfill_preserves_parent_input_when_child_repair_exceeds_it() {
        let (_dir, _, store, work, _mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        parent.tokens_in = 10;
        let mut child = make_session(&project.id, &work, PermissionMode::AutoEdit);
        child.agent = "subagent:general".into();
        child.parent_session_id = Some(parent.id.clone());
        child.spawned_by_tool_call_id = Some("call_child_1".into());
        child.engine_kind = EngineKind::Runtime;
        child.provider_id = Some("codex".into());
        child.model_id = Some("gpt-5.4".into());
        child.tokens_in = 80;
        child.cache_read_tokens = 60;
        store.insert_session(&parent).unwrap();
        store.insert_session(&child).unwrap();
        backfill_session_tree(&store, parent.clone(), &mut HashSet::new(), &mut 0);
        assert_eq!(store.get_session(&child.id).unwrap().unwrap().tokens_in, 20);
        assert_eq!(
            store.get_session(&parent.id).unwrap().unwrap().tokens_in,
            10
        );
    }

    fn make_manager() -> (
        tempfile::TempDir,
        Paths,
        Arc<Store>,
        PathBuf,
        HarnessManager,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        paths.ensure_dirs().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let store = Arc::new(Store::open(&paths.db_file()).unwrap());
        let mgr =
            HarnessManager::new(paths.clone(), store.clone(), Config::default(), None).unwrap();
        (dir, paths, store, work, mgr)
    }

    fn make_session(project_id: &str, cwd: &Path, mode: PermissionMode) -> Session {
        let now = blirp_core::now_ms();
        Session {
            id: blirp_core::new_id(),
            project_id: project_id.to_string(),
            machine_id: "m1".into(),
            agent: "native".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: cwd.to_string_lossy().into_owned(),
            title: Some("Test session".into()),
            status: SessionStatus::Idle,
            branch: None,
            worktree: None,
            transcript_path: None,
            started_at: now,
            ended_at: None,
            last_activity_at: now,
            exit_code: None,
            summary: None,
            distilled_through_seq: -1,
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: 0.0,
            parent_session_id: None,
            stopped_by_user: false,
            title_updated_at: 0,
            project_updated_at: 0,
            compacted_at: None,
            context_near_full_at: None,
            engine_kind: EngineKind::Native,
            provider_id: Some("anthropic".into()),
            model_id: Some("claude-sonnet-4-6".into()),
            effort: Some(EffortLevel::Medium),
            permission_mode: Some(mode),
            context_used: 0,
            context_limit: 200_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            spawned_by_tool_call_id: None,
            agent_type: None,
            code_mode: false,
        }
    }

    #[tokio::test]
    async fn rewind_session_restores_files_truncates_turns_and_supports_fork() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();

        // Write initial file and simulate turns 0..=3 with file edits at turn 2 and 3.
        let file_a = work.join("a.txt");
        let file_b = work.join("b.txt");
        std::fs::write(&file_a, "v2").unwrap();
        std::fs::write(&file_b, "created").unwrap();

        for seq in 0..=3 {
            store
                .append_harness_turn(&StoredTurn {
                    session_id: session.id.clone(),
                    turn_seq: seq,
                    segment_id: "seg1".into(),
                    engine_kind: "native".into(),
                    provider_id: "anthropic".into(),
                    model_id: "claude-sonnet-4-6".into(),
                    role: if seq % 2 == 0 {
                        "user".into()
                    } else {
                        "assistant".into()
                    },
                    canonical_json: serde_json::to_string(&CanonicalMessage::user_text(format!(
                        "msg {seq}"
                    )))
                    .unwrap(),
                    created_at: 1_000 + seq * 10,
                })
                .unwrap();
        }

        // Checkpoint at turn 2: a.txt changed from v0 -> v1
        store
            .insert_harness_checkpoint(&StoredCheckpoint {
                id: "cp2".into(),
                session_id: session.id.clone(),
                turn_seq: 2,
                path: "a.txt".into(),
                pre_hash: Some("h0".into()),
                pre_blob: Some(b"v0".to_vec()),
                post_hash: Some("h1".into()),
                created_at: 2_000,
            })
            .unwrap();
        // Checkpoint at turn 3: a.txt changed from v1 -> v2, and b.txt was created
        store
            .insert_harness_checkpoint(&StoredCheckpoint {
                id: "cp3a".into(),
                session_id: session.id.clone(),
                turn_seq: 3,
                path: "a.txt".into(),
                pre_hash: Some("h1".into()),
                pre_blob: Some(b"v1".to_vec()),
                post_hash: Some("h2".into()),
                created_at: 3_000,
            })
            .unwrap();
        store
            .insert_harness_checkpoint(&StoredCheckpoint {
                id: "cp3b".into(),
                session_id: session.id.clone(),
                turn_seq: 3,
                path: "b.txt".into(),
                pre_hash: None,
                pre_blob: None,
                post_hash: Some("hb".into()),
                created_at: 3_010,
            })
            .unwrap();

        // 1. Fork mode clones turns 0..=1 into a new child session without mutating original.
        let fork_res = mgr
            .rewind_session(
                &session.id,
                RewindRequest {
                    target_turn_seq: 1,
                    restore_code: true,
                    restore_chat: true,
                    fork: true,
                },
            )
            .unwrap();
        let forked = fork_res.forked_session.expect("forked session");
        assert_eq!(
            forked.parent_session_id.as_deref(),
            Some(session.id.as_str())
        );
        assert_eq!(store.list_harness_turns(&forked.id).unwrap().len(), 2);
        assert_eq!(store.list_harness_turns(&session.id).unwrap().len(), 4);
        assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "v2");

        // 2. Attach live session so TurnRewound event is emitted during actual rewind.
        let live = mgr.ensure_live_session(&session.id).unwrap();
        let mut rx = live.subscribe();

        let res = mgr
            .rewind_session(
                &session.id,
                RewindRequest {
                    target_turn_seq: 1,
                    restore_code: true,
                    restore_chat: true,
                    fork: false,
                },
            )
            .unwrap();
        assert_eq!(res.removed_turns, 2);
        assert!(res.restored_files.contains(&"a.txt".to_string()));
        assert!(res.restored_files.contains(&"b.txt".to_string()));
        assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "v0");
        assert!(!file_b.exists());
        assert_eq!(store.list_harness_turns(&session.id).unwrap().len(), 2);
        assert!(
            store
                .list_harness_checkpoints(&session.id)
                .unwrap()
                .is_empty()
        );

        let ev = rx.try_recv().unwrap();
        assert!(matches!(
            ev.event,
            HarnessEvent::TurnRewound {
                target_turn_seq: 1,
                removed_turns: 2,
                ..
            }
        ));

        // Rebuilt ring must contain only the 2 remaining turns (0 and 1) plus TurnRewound.
        let snap = live.snapshot(&store).unwrap();
        let HarnessServerMessage::Snapshot { events, .. } = snap else {
            panic!("expected Snapshot");
        };
        let user_turn_seqs: Vec<Option<i64>> = events
            .iter()
            .filter_map(|e| match &e.event {
                HarnessEvent::UserMessage { turn_seq, .. } => Some(*turn_seq),
                _ => None,
            })
            .collect();
        assert_eq!(user_turn_seqs, vec![Some(0), Some(1)]);
        assert!(matches!(
            events.last().map(|e| &e.event),
            Some(HarnessEvent::TurnRewound {
                target_turn_seq: 1,
                removed_turns: 2,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn rewind_rejects_running_turn_and_symlink_checkpoint() {
        let (dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();
        let live = mgr.ensure_live_session(&session.id).unwrap();

        // 1. Reject rewind while a turn is running.
        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = true;
        }
        let err = mgr
            .rewind_session(
                &session.id,
                RewindRequest {
                    target_turn_seq: 0,
                    restore_code: true,
                    restore_chat: true,
                    fork: false,
                },
            )
            .unwrap_err();
        assert!(
            matches!(err, AgentError::Invalid(ref msg) if msg.contains("Cannot rewind while a turn is running")),
            "unexpected error: {err:?}"
        );
        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = false;
        }

        // 2. Reject symlink target during rewind.
        let outside = dir.path().join("outside_secret.txt");
        std::fs::write(&outside, "untouched").unwrap();
        let link = work.join("escape_link.txt");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside, &link).is_ok();

        if linked {
            store
                .insert_harness_checkpoint(&StoredCheckpoint {
                    id: "cp_sym".into(),
                    session_id: session.id.clone(),
                    turn_seq: 2,
                    path: "escape_link.txt".into(),
                    pre_hash: Some("h".into()),
                    pre_blob: Some(b"pwned".to_vec()),
                    post_hash: None,
                    created_at: 2_000,
                })
                .unwrap();

            let sym_err = mgr.rewind_session(
                &session.id,
                RewindRequest {
                    target_turn_seq: 1,
                    restore_code: true,
                    restore_chat: false,
                    fork: false,
                },
            );
            assert!(sym_err.is_err(), "expected symlink rewind to fail");
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");
        }
    }

    #[tokio::test]
    async fn subagent_permission_ceiling_and_attention_resolution() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::Ask);
        store.insert_session(&session).unwrap();

        let live = mgr.ensure_live_session(&session.id).unwrap();

        // Verify make_subagent_spawner clamps requested Bypass down to parent's Ask
        // and honors stricter requested Plan mode in persisted child sessions.
        let spawner = mgr.make_subagent_spawner(
            live.clone(),
            "anthropic",
            "claude-sonnet-4-6",
            CancellationToken::new(),
            0,
        );
        let res1 = (spawner)(SubagentRequest {
            description: "Worker task".into(),
            agent_type: "coder".into(),
            prompt: "test ceiling".into(),
            provider_id: Some("anthropic".into()),
            model_id: Some("claude-sonnet-4-6".into()),
            isolated_worktree: false,
            run_in_background: false,
            permission_mode: Some(PermissionMode::Bypass),
            call_id: "call-sub-1".into(),
        })
        .await;
        assert!(
            res1.is_err(),
            "failed subagent must return Err to spawn_agent, got {res1:?}"
        );
        assert_eq!(live.state.lock().unwrap().active_subagents, 0);
        let child_id = {
            let st = live.state.lock().unwrap();
            st.subagent_ids[0].clone()
        };
        let child_sess = store.get_session(&child_id).unwrap().unwrap();
        assert_eq!(child_sess.permission_mode, Some(PermissionMode::Ask));
        assert_eq!(child_sess.status, SessionStatus::Failed);
        assert_eq!(
            child_sess.spawned_by_tool_call_id.as_deref(),
            Some("call-sub-1")
        );
        assert_eq!(child_sess.agent_type.as_deref(), Some("coder"));

        let cancel_tok = CancellationToken::new();
        cancel_tok.cancel();
        let cancelled_spawner = mgr.make_subagent_spawner(
            live.clone(),
            "anthropic",
            "claude-sonnet-4-6",
            cancel_tok,
            0,
        );
        let res_cancelled = (cancelled_spawner)(SubagentRequest {
            description: "Cancelled worker".into(),
            agent_type: "general".into(),
            prompt: "test cancel".into(),
            provider_id: Some("anthropic".into()),
            model_id: Some("claude-sonnet-4-6".into()),
            isolated_worktree: false,
            run_in_background: false,
            permission_mode: Some(PermissionMode::Plan),
            call_id: "call-sub-2".into(),
        })
        .await;
        assert_eq!(res_cancelled.unwrap(), "Subagent was stopped by user.");
        let cancelled_child_id = {
            let st = live.state.lock().unwrap();
            st.subagent_ids[1].clone()
        };
        let cancelled_sess = store.get_session(&cancelled_child_id).unwrap().unwrap();
        assert_eq!(cancelled_sess.status, SessionStatus::Detached);
        assert!(cancelled_sess.stopped_by_user);

        let _ = (spawner)(SubagentRequest {
            description: "Reviewer task".into(),
            agent_type: "reviewer".into(),
            prompt: "test stricter".into(),
            provider_id: Some("anthropic".into()),
            model_id: Some("claude-sonnet-4-6".into()),
            isolated_worktree: false,
            run_in_background: false,
            permission_mode: Some(PermissionMode::Plan),
            call_id: "call-sub-3".into(),
        })
        .await;
        assert_eq!(live.state.lock().unwrap().active_subagents, 0);
        let child_id_2 = {
            let st = live.state.lock().unwrap();
            st.subagent_ids[2].clone()
        };
        let child_sess_2 = store.get_session(&child_id_2).unwrap().unwrap();
        assert_eq!(child_sess_2.permission_mode, Some(PermissionMode::Plan));

        // Register a pending approval on the session gate and verify attention_items +
        // resolve_approval_by_session work without opening a WS.
        let rx = live.gate.register(PendingApproval {
            request_id: "req-1".into(),
            call_id: "call-1".into(),
            tool: "ask_user".into(),
            summary: "Proceed?".into(),
            command_or_path: None,
            risk: RiskLevel::Low,
            created_at: blirp_core::now_ms(),
            questions: Vec::new(),
            session_id: None,
        });

        let items = mgr.attention_items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].session_id, session.id);
        assert_eq!(items[0].pending_approvals.len(), 1);

        mgr.resolve_approval_by_session(
            &session.id,
            "req-1",
            ApprovalDecision::AllowOnce,
            Some("Yes, proceed".into()),
        )
        .unwrap();
        assert_eq!(
            rx.await.unwrap(),
            (ApprovalDecision::AllowOnce, Some("Yes, proceed".into()))
        );
        assert!(mgr.attention_items().is_empty());
    }

    #[tokio::test]
    async fn snapshot_coalesces_streaming_deltas_without_evicting_user_message() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();
        let live = mgr.ensure_live_session(&session.id).unwrap();

        let user_ev = live.emit(HarnessEvent::UserMessage {
            turn_id: "t1".into(),
            turn_seq: Some(0),
            text: "Explain this codebase".into(),
            attachments: vec!["shot.png".into()],
            source: PromptSource::User,
        });
        assert_eq!(user_ev.seq, 1);

        for i in 0..5_000 {
            live.emit(HarnessEvent::TextDelta {
                turn_id: "t1".into(),
                text: format!("{i} "),
            });
        }

        let snap = live.snapshot(&store).unwrap();
        let HarnessServerMessage::Snapshot {
            events, last_seq, ..
        } = snap
        else {
            panic!("expected Snapshot");
        };
        assert_eq!(last_seq, 5_001);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0].event,
            HarnessEvent::UserMessage {
                text,
                attachments,
                ..
            } if text == "Explain this codebase" && attachments == &vec!["shot.png".to_string()]
        ));
        match &events[1].event {
            HarnessEvent::TextDelta { turn_id, text } => {
                assert_eq!(turn_id, "t1");
                assert!(text.starts_with("0 1 2 "));
                assert!(text.ends_with("4999 "));
            }
            other => panic!("expected coalesced TextDelta, got {other:?}"),
        }
        assert_eq!(events[1].seq, 5_001);

        // `replay_since` returns exact incremental raw events without duplication.
        let replay = live.replay_since(4_998);
        let HarnessServerMessage::Replay {
            events: replay_events,
            last_seq: replay_last,
        } = replay
        else {
            panic!("expected Replay");
        };
        assert_eq!(replay_last, 5_001);
        assert_eq!(replay_events.len(), 3);
        assert_eq!(replay_events[0].seq, 4_999);
        assert_eq!(replay_events[1].seq, 5_000);
        assert_eq!(replay_events[2].seq, 5_001);
    }

    #[tokio::test]
    async fn replay_since_returns_lag_reset_when_after_seq_exceeds_last_seq() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();
        let live = mgr.ensure_live_session(&session.id).unwrap();

        assert!(matches!(
            live.replay_since(5),
            HarnessServerMessage::LagReset
        ));
        assert!(matches!(
            live.replay_since(0),
            HarnessServerMessage::Replay {
                ref events,
                last_seq: 0,
            } if events.is_empty()
        ));

        let first = live.emit(HarnessEvent::TextDelta {
            turn_id: "t1".into(),
            text: "one".into(),
        });
        let second = live.emit(HarnessEvent::TextDelta {
            turn_id: "t1".into(),
            text: "two".into(),
        });
        assert_eq!(first.seq, 1);
        assert_eq!(second.seq, 2);

        assert!(matches!(
            live.replay_since(50),
            HarnessServerMessage::LagReset
        ));
        assert!(matches!(
            live.replay_since(2),
            HarnessServerMessage::Replay {
                ref events,
                last_seq: 2,
            } if events.is_empty()
        ));
        assert!(matches!(
            live.replay_since(1),
            HarnessServerMessage::Replay {
                ref events,
                last_seq: 2,
            } if events.len() == 1 && events[0].seq == 2
        ));
    }

    #[tokio::test]
    async fn snapshot_coalescing_thinking_delta_preserves_start_ts() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();
        let live = mgr.ensure_live_session(&session.id).unwrap();

        let first = live.emit(HarnessEvent::ThinkingDelta {
            turn_id: "t1".into(),
            text: "Step 1. ".into(),
        });
        tokio::time::sleep(Duration::from_millis(15)).await;
        let second = live.emit(HarnessEvent::ThinkingDelta {
            turn_id: "t1".into(),
            text: "Step 2.".into(),
        });
        assert!(second.ts > first.ts);

        let snap = live.snapshot(&store).unwrap();
        let HarnessServerMessage::Snapshot {
            events, last_seq, ..
        } = snap
        else {
            panic!("expected Snapshot");
        };
        assert_eq!(last_seq, second.seq);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].ts, first.ts);
        assert_eq!(events[0].seq, second.seq);
        assert_eq!(
            events[0].event,
            HarnessEvent::ThinkingDelta {
                turn_id: "t1".into(),
                text: "Step 1. Step 2.".into(),
            }
        );
    }

    #[tokio::test]
    async fn reconstruct_events_from_turns_aligns_attachments_by_turn_seq_after_rewind() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();

        let append_user = |turn_seq: i64, text: &str, attachments: &[&str]| {
            let assigned = store
                .append_harness_turn(&StoredTurn {
                    session_id: session.id.clone(),
                    turn_seq,
                    segment_id: "seg1".into(),
                    engine_kind: "native".into(),
                    provider_id: "anthropic".into(),
                    model_id: "claude-sonnet-4-6".into(),
                    role: "user".into(),
                    canonical_json: serde_json::to_string(&CanonicalMessage::user_text(text))
                        .unwrap(),
                    created_at: 1_000 + turn_seq * 10,
                })
                .unwrap();
            let ev_seq = store.next_event_seq(&session.id).unwrap();
            store
                .insert_event(blirp_core::model::Event {
                    session_id: session.id.clone(),
                    seq: ev_seq,
                    ts: 1_000 + ev_seq,
                    kind: EventKind::User,
                    text: text.to_string(),
                    meta: Some(serde_json::json!({
                        "turn_id": format!("t-{ev_seq}"),
                        "turn_seq": assigned,
                        "attachments": attachments,
                    })),
                })
                .unwrap();
        };

        // Initial turns: 0 (user + a.png), 1 (assistant), 2 (user + old.png).
        append_user(0, "first", &["a.png"]);
        store
            .append_harness_turn(&StoredTurn {
                session_id: session.id.clone(),
                turn_seq: 1,
                segment_id: "seg1".into(),
                engine_kind: "native".into(),
                provider_id: "anthropic".into(),
                model_id: "claude-sonnet-4-6".into(),
                role: "assistant".into(),
                canonical_json: serde_json::to_string(&CanonicalMessage::assistant_text("reply 1"))
                    .unwrap(),
                created_at: 1_010,
            })
            .unwrap();
        append_user(2, "old second", &["old.png"]);

        // Rewind to turn_seq 1 (removes turn 2 from harness_turns; events table keeps history).
        mgr.rewind_session(
            &session.id,
            RewindRequest {
                target_turn_seq: 1,
                restore_code: false,
                restore_chat: true,
                fork: false,
            },
        )
        .unwrap();

        // Append a new turn at turn_seq 2 with a different attachment.
        append_user(2, "new second", &["new.png"]);

        let events = reconstruct_events_from_turns(&store, &session.id);
        let user_msgs: Vec<(Option<i64>, String, Vec<String>)> = events
            .into_iter()
            .filter_map(|e| match e.event {
                HarnessEvent::UserMessage {
                    turn_seq,
                    text,
                    attachments,
                    ..
                } => Some((turn_seq, text, attachments)),
                _ => None,
            })
            .collect();

        assert_eq!(
            user_msgs,
            vec![
                (Some(0), "first".to_string(), vec!["a.png".to_string()]),
                (
                    Some(2),
                    "new second".to_string(),
                    vec!["new.png".to_string()]
                ),
            ]
        );
    }

    #[tokio::test]
    async fn remove_queued_prompt_removes_item_and_emits_queue_updated() {
        let (_dir, _paths, store, work, _mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();
        let live = LiveHarnessSession::new(&store, &session, work.clone(), false, None);
        let mut rx = live.subscribe();

        live.enqueue_prompt("first".into(), Vec::new(), PromptQueueMode::Queue);
        let ev1 = rx.try_recv().unwrap();
        assert_eq!(
            ev1.event,
            HarnessEvent::QueueUpdated {
                queued_prompts: vec!["first".to_string()],
            }
        );

        live.enqueue_prompt("second".into(), Vec::new(), PromptQueueMode::Queue);
        let ev2 = rx.try_recv().unwrap();
        assert_eq!(
            ev2.event,
            HarnessEvent::QueueUpdated {
                queued_prompts: vec!["first".to_string(), "second".to_string()],
            }
        );

        assert!(!live.remove_queued_prompt(5));
        assert!(rx.try_recv().is_err());

        assert!(live.remove_queued_prompt(0));
        let ev3 = rx.try_recv().unwrap();
        assert_eq!(
            ev3.event,
            HarnessEvent::QueueUpdated {
                queued_prompts: vec!["second".to_string()],
            }
        );

        let snap = live.snapshot(&store).unwrap();
        let HarnessServerMessage::Snapshot {
            events,
            queued_prompts,
            ..
        } = snap
        else {
            panic!("expected Snapshot");
        };
        assert_eq!(queued_prompts, vec!["second".to_string()]);
        assert!(
            events
                .iter()
                .all(|e| !matches!(e.event, HarnessEvent::QueueUpdated { .. })),
            "QueueUpdated should not be stored in snapshot_events"
        );
    }

    #[tokio::test]
    async fn steer_queued_prompt_native_steers_without_duplicating() {
        let (_dir, _paths, store, work, _mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();
        let live = LiveHarnessSession::new(&store, &session, work.clone(), false, None);

        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = true;
            st.engine_kind = EngineKind::Native;
        }
        live.enqueue_prompt("first".into(), Vec::new(), PromptQueueMode::Queue);
        live.enqueue_prompt(
            "second".into(),
            vec!["uploads/pic.png".into()],
            PromptQueueMode::Queue,
        );

        let mut rx = live.subscribe();
        assert!(live.steer_queued_prompt(1));

        {
            let st = live.state.lock().unwrap();
            let remaining: Vec<String> = st.queued.iter().map(|q| q.text.clone()).collect();
            assert_eq!(remaining, vec!["first".to_string()]);
        }
        {
            let steer = live.steering_queue.lock().unwrap();
            assert_eq!(
                *steer,
                vec![SteeringMessage {
                    text: "second".to_string(),
                    attachments: vec!["uploads/pic.png".to_string()],
                    kind: crate::runtimes::SteerKind::User,
                    already_emitted: true,
                }]
            );
        }

        let ev_q = rx.try_recv().unwrap();
        assert_eq!(
            ev_q.event,
            HarnessEvent::QueueUpdated {
                queued_prompts: vec!["first".to_string()],
            }
        );
        let ev_u = rx.try_recv().unwrap();
        assert!(matches!(
            ev_u.event,
            HarnessEvent::UserMessage {
                ref text,
                ref attachments,
                turn_seq: None,
                ..
            } if text == "second" && attachments == &vec!["uploads/pic.png".to_string()]
        ));
    }

    #[tokio::test]
    async fn steer_queued_prompt_runtime_pushes_to_steer_queue_without_cancelling_turn() {
        let (_dir, _paths, store, work, _mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        session.engine_kind = EngineKind::Runtime;
        session.provider_id = Some("codex".into());
        store.insert_session(&session).unwrap();
        let live = LiveHarnessSession::new(&store, &session, work.clone(), false, None);

        let cancel_tok = CancellationToken::new();
        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = true;
            st.engine_kind = EngineKind::Runtime;
            st.active_turn_cancel = Some(cancel_tok.clone());
        }
        live.enqueue_prompt("first".into(), Vec::new(), PromptQueueMode::Queue);
        live.enqueue_prompt(
            "second".into(),
            vec!["uploads/doc.txt".into()],
            PromptQueueMode::Queue,
        );

        let mut rx = live.subscribe();
        assert!(live.steer_queued_prompt(1));

        {
            let st = live.state.lock().unwrap();
            let queued: Vec<String> = st.queued.iter().map(|q| q.text.clone()).collect();
            assert_eq!(queued, vec!["first".to_string()]);
        }
        assert!(!cancel_tok.is_cancelled());
        assert_eq!(
            live.runtime_steer.try_pop(),
            Some(crate::runtimes::RuntimeSteerMessage {
                text: "second".to_string(),
                attachments: vec!["uploads/doc.txt".to_string()],
                kind: crate::runtimes::SteerKind::User,
                already_emitted: true,
                already_persisted: true,
            })
        );

        let ev_q = rx.try_recv().unwrap();
        assert_eq!(
            ev_q.event,
            HarnessEvent::QueueUpdated {
                queued_prompts: vec!["first".to_string()],
            }
        );
        let ev_u = rx.try_recv().unwrap();
        assert!(matches!(
            ev_u.event,
            HarnessEvent::UserMessage {
                ref text,
                ref attachments,
                turn_seq: None,
                ..
            } if text == "second" && attachments == &vec!["uploads/doc.txt".to_string()]
        ));
    }

    #[tokio::test]
    async fn runtime_steer_pushes_to_steer_queue_without_cancelling_turn() {
        let (_dir, _paths, store, work, _mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        session.engine_kind = EngineKind::Runtime;
        session.provider_id = Some("codex".into());
        store.insert_session(&session).unwrap();
        let live = LiveHarnessSession::new(&store, &session, work.clone(), false, None);

        let cancel_tok = CancellationToken::new();
        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = true;
            st.engine_kind = EngineKind::Runtime;
            st.active_turn_cancel = Some(cancel_tok.clone());
        }
        live.enqueue_prompt("queued".into(), Vec::new(), PromptQueueMode::Queue);

        let mut rx = live.subscribe();
        live.enqueue_prompt(
            "urgent".into(),
            vec!["uploads/spec.md".into()],
            PromptQueueMode::Steer,
        );

        {
            let st = live.state.lock().unwrap();
            let queued: Vec<String> = st.queued.iter().map(|q| q.text.clone()).collect();
            assert_eq!(queued, vec!["queued".to_string()]);
        }
        assert!(!cancel_tok.is_cancelled());
        assert_eq!(
            live.runtime_steer.try_pop(),
            Some(crate::runtimes::RuntimeSteerMessage {
                text: "urgent".to_string(),
                attachments: vec!["uploads/spec.md".to_string()],
                kind: crate::runtimes::SteerKind::User,
                already_emitted: true,
                already_persisted: true,
            })
        );

        let ev_u = rx.try_recv().unwrap();
        assert!(matches!(
            ev_u.event,
            HarnessEvent::UserMessage {
                ref text,
                ref attachments,
                turn_seq: None,
                ..
            } if text == "urgent" && attachments == &vec!["uploads/spec.md".to_string()]
        ));
    }

    #[tokio::test]
    async fn switch_model_updates_context_limit_for_runtime_models() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();

        let live = mgr.ensure_live_session(&session.id).unwrap();
        let mut rx = live.subscribe();

        let mode = mgr
            .switch_model(&session.id, "antigravity", "gemini-4-neon-high")
            .unwrap();
        assert_eq!(mode, SwitchMode::Initial);

        let updated = store.get_session(&session.id).unwrap().unwrap();
        assert_eq!(updated.context_limit, 1_000_000);

        let ev = rx.try_recv().unwrap();
        assert!(matches!(
            ev.event,
            HarnessEvent::ModelSwitched {
                ref to_provider,
                ref to_model,
                mode: SwitchMode::Initial,
                to_context_limit: 1_000_000,
                ..
            } if to_provider == "antigravity" && to_model == "gemini-4-neon-high"
        ));
    }

    #[tokio::test]
    async fn switch_model_on_empty_session_skips_handoff_and_preserves_fork_handoff() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();

        // 1. Fresh blank session -> SwitchMode::Initial and pending_handoff remains None.
        let mut blank = make_session(&project.id, &work, PermissionMode::AutoEdit);
        blank.agent_session_id = Some("stale-agent-id".into());
        store.insert_session(&blank).unwrap();
        let live_blank = mgr.ensure_live_session(&blank.id).unwrap();
        {
            let mut st = live_blank.state.lock().unwrap();
            st.external_session_id = None;
            st.acp_code_mode_announced = Some(true);
            st.last_context_used = 42;
        }
        let mode = mgr
            .switch_model(&blank.id, "antigravity", "gemini-4-neon-high")
            .unwrap();
        assert_eq!(mode, SwitchMode::Initial);
        {
            let st = live_blank.state.lock().unwrap();
            assert_eq!(st.pending_handoff, None);
            assert_eq!(st.external_session_id, None);
            assert_eq!(st.acp_code_mode_announced, None);
            assert_eq!(st.last_context_used, 0);
            assert_eq!(st.provider_id, "antigravity");
            assert_eq!(st.model_id, "gemini-4-neon-high");
        }
        let persisted_blank = store.get_session(&blank.id).unwrap().unwrap();
        assert_eq!(persisted_blank.agent_session_id, None);

        // 2. Fresh session with pre-existing pending_handoff (e.g. from fork) preserves it.
        let fork = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&fork).unwrap();
        let live_fork = mgr.ensure_live_session(&fork.id).unwrap();
        {
            let mut st = live_fork.state.lock().unwrap();
            st.pending_handoff = Some("fork context".into());
        }
        let fork_mode = mgr
            .switch_model(&fork.id, "antigravity", "gemini-4-neon-high")
            .unwrap();
        assert_eq!(fork_mode, SwitchMode::Initial);
        {
            let st = live_fork.state.lock().unwrap();
            assert_eq!(st.pending_handoff.as_deref(), Some("fork context"));
        }
    }

    #[tokio::test]
    async fn switch_model_after_turn_uses_handoff_bridge() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();

        let live = mgr.ensure_live_session(&session.id).unwrap();
        live.emit(HarnessEvent::UserMessage {
            turn_id: "turn-1".into(),
            turn_seq: Some(1),
            text: "hello world".into(),
            attachments: Vec::new(),
            source: PromptSource::User,
        });

        let mode = mgr
            .switch_model(&session.id, "antigravity", "gemini-4-neon-high")
            .unwrap();
        assert_eq!(mode, SwitchMode::HandoffBridge);
        let st = live.state.lock().unwrap();
        assert!(st.pending_handoff.is_some());
    }

    #[tokio::test]
    async fn switch_model_on_empty_worktree_session_with_system_event_uses_initial() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&session).unwrap();

        let seq = store.next_event_seq(&session.id).unwrap();
        store
            .insert_event(Event {
                session_id: session.id.clone(),
                seq,
                ts: blirp_core::now_ms(),
                kind: EventKind::System,
                text: "Worktree setup script completed".into(),
                meta: None,
            })
            .unwrap();

        let live = mgr.ensure_live_session(&session.id).unwrap();
        let mode = mgr
            .switch_model(&session.id, "antigravity", "gemini-4-neon-high")
            .unwrap();
        assert_eq!(mode, SwitchMode::Initial);
        let st = live.state.lock().unwrap();
        assert_eq!(st.pending_handoff, None);
    }

    #[tokio::test]
    async fn historical_snapshot_hydrates_subagent_ids_from_store() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        parent.status = SessionStatus::Completed;
        parent.ended_at = Some(blirp_core::now_ms());
        store.insert_session(&parent).unwrap();

        let mut child_a = make_session(&project.id, &work, PermissionMode::Plan);
        child_a.agent = "subagent:worker".into();
        child_a.parent_session_id = Some(parent.id.clone());
        child_a.started_at = parent.started_at + 10;
        store.insert_session(&child_a).unwrap();

        let mut child_b = make_session(&project.id, &work, PermissionMode::Plan);
        child_b.agent = "subagent:reviewer".into();
        child_b.parent_session_id = Some(parent.id.clone());
        child_b.started_at = parent.started_at + 20;
        store.insert_session(&child_b).unwrap();

        let (snap, status) = mgr.historical_snapshot(&parent.id).unwrap();
        assert_eq!(status, SessionStatus::Completed);
        let HarnessServerMessage::Snapshot { subagent_ids, .. } = snap else {
            panic!("expected Snapshot");
        };
        assert_eq!(subagent_ids, vec![child_a.id.clone(), child_b.id.clone()]);

        let live = LiveHarnessSession::new(&store, &parent, work.clone(), false, None);
        let live_snap = live.snapshot(&store).unwrap();
        let HarnessServerMessage::Snapshot {
            subagent_ids: live_subagents,
            ..
        } = live_snap
        else {
            panic!("expected Snapshot");
        };
        assert_eq!(live_subagents, vec![child_a.id, child_b.id]);
    }

    #[tokio::test]
    async fn cancel_subagent_ignores_continue_from_and_stops_managed_child() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&parent).unwrap();
        let _parent_live = mgr.ensure_live_session(&parent.id).unwrap();

        // A live continue_from / fork session has parent_session_id == Some(parent.id),
        // origin = Blirp, agent = "claude_code", and managed_by_parent = false.
        let mut fork = make_session(&project.id, &work, PermissionMode::AutoEdit);
        fork.agent = "claude_code".into();
        fork.origin = SessionOrigin::Blirp;
        fork.parent_session_id = Some(parent.id.clone());
        store.insert_session(&fork).unwrap();
        let fork_live = mgr.ensure_live_session(&fork.id).unwrap();
        assert!(!fork_live.managed_by_parent);

        mgr.handle_client_message(
            &parent.id,
            HarnessClientMessage::CancelSubagent {
                subagent_id: fork.id.clone(),
            },
        )
        .await
        .unwrap();
        assert!(
            !fork_live.session_cancel.is_cancelled(),
            "CancelSubagent must not stop a live continue_from/fork session"
        );

        // ensure_live_session refuses to resume managed subagent child rows.
        let mut unmanaged_sub = make_session(&project.id, &work, PermissionMode::Plan);
        unmanaged_sub.agent = "subagent:worker".into();
        unmanaged_sub.origin = SessionOrigin::Blirp;
        unmanaged_sub.parent_session_id = Some(parent.id.clone());
        store.insert_session(&unmanaged_sub).unwrap();
        assert!(matches!(
            mgr.ensure_live_session(&unmanaged_sub.id),
            Err(AgentError::Invalid(_))
        ));

        // Even if an unmanaged LiveHarnessSession (managed_by_parent = false) is
        // present in `mgr.sessions`, CancelSubagent must still not stop it.
        let unmanaged_live = Arc::new(LiveHarnessSession::new(
            &store,
            &unmanaged_sub,
            work.clone(),
            false,
            None,
        ));
        mgr.sessions
            .write()
            .unwrap()
            .insert(unmanaged_sub.id.clone(), unmanaged_live.clone());
        assert!(!unmanaged_live.managed_by_parent);

        mgr.handle_client_message(
            &parent.id,
            HarnessClientMessage::CancelSubagent {
                subagent_id: unmanaged_sub.id.clone(),
            },
        )
        .await
        .unwrap();
        assert!(
            !unmanaged_live.session_cancel.is_cancelled(),
            "CancelSubagent must require managed_by_parent == true"
        );

        // A managed subagent child IS stopped.
        let mut managed_sub = make_session(&project.id, &work, PermissionMode::Plan);
        managed_sub.agent = "subagent:worker".into();
        managed_sub.origin = SessionOrigin::Blirp;
        managed_sub.parent_session_id = Some(parent.id.clone());
        store.insert_session(&managed_sub).unwrap();
        let child_cancel = CancellationToken::new();
        let managed_live = Arc::new(LiveHarnessSession::new_managed_child(
            &store,
            &managed_sub,
            work.clone(),
            child_cancel.clone(),
            Arc::new(ApprovalGate::new()),
        ));
        mgr.sessions
            .write()
            .unwrap()
            .insert(managed_sub.id.clone(), managed_live.clone());

        mgr.handle_client_message(
            &parent.id,
            HarnessClientMessage::CancelSubagent {
                subagent_id: managed_sub.id.clone(),
            },
        )
        .await
        .unwrap();
        assert!(
            child_cancel.is_cancelled(),
            "CancelSubagent must stop a managed subagent child"
        );
    }

    #[tokio::test]
    async fn managed_child_guard_drop_finalizes_on_abort_and_skips_when_completed() {
        let (_dir, paths, store, work, _mgr) = make_manager();
        let (server_tx, mut server_rx) = broadcast::channel::<ServerEvent>(16);
        let mgr =
            HarnessManager::new(paths, store.clone(), Config::default(), Some(server_tx)).unwrap();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&parent).unwrap();
        let parent_live = Arc::new(LiveHarnessSession::new(
            &store,
            &parent,
            work.clone(),
            false,
            None,
        ));
        let mut parent_rx = parent_live.subscribe();

        // 1. Aborted guard (completed = false) marks DB row Detached, notifies ServerEvent,
        //    emits terminal SubagentSpawned, and removes child from live sessions.
        let mut child_aborted = make_session(&project.id, &work, PermissionMode::Plan);
        child_aborted.agent = "subagent:worker".into();
        child_aborted.status = SessionStatus::Working;
        child_aborted.parent_session_id = Some(parent.id.clone());
        store.insert_session(&child_aborted).unwrap();
        let aborted_live = Arc::new(LiveHarnessSession::new_managed_child(
            &store,
            &child_aborted,
            work.clone(),
            CancellationToken::new(),
            parent_live.gate.clone(),
        ));
        let aborted_closed = aborted_live.subscribe_closed();
        assert!(!*aborted_closed.borrow());
        mgr.sessions
            .write()
            .unwrap()
            .insert(child_aborted.id.clone(), aborted_live);

        {
            let _guard = ManagedChildGuard {
                sessions: mgr.sessions.clone(),
                child_id: child_aborted.id.clone(),
                completed: false,
                store: store.clone(),
                parent: parent_live.clone(),
                role_label: "worker (anthropic/claude-sonnet-4-6)".into(),
                description: "Worker task".into(),
                agent_type: "general".into(),
                model_id: "claude-sonnet-4-6".into(),
                started_at: child_aborted.started_at,
                call_id: "call-abort-1".into(),
                server_events: mgr.server_events.clone(),
            };
        }

        assert!(*aborted_closed.borrow());
        assert!(mgr.get_live(&child_aborted.id).is_none());
        let stored_aborted = store.get_session(&child_aborted.id).unwrap().unwrap();
        assert_eq!(stored_aborted.status, SessionStatus::Detached);
        assert!(stored_aborted.stopped_by_user);
        assert!(stored_aborted.ended_at.is_some());

        let srv_ev = server_rx.try_recv().unwrap();
        assert!(matches!(
            srv_ev,
            ServerEvent::SessionUpdated { ref session }
                if session.id == child_aborted.id && session.status == SessionStatus::Detached
        ));

        let parent_ev = parent_rx.try_recv().unwrap();
        assert!(matches!(
            parent_ev.event,
            HarnessEvent::SubagentSpawned {
                ref child_session_id,
                ref role,
                status: SessionStatus::Detached,
                ref call_id,
                ref description,
                ref agent_type,
                ref model_id,
                ended_at: Some(_),
                ..
            } if child_session_id == &child_aborted.id
                && role == "worker (anthropic/claude-sonnet-4-6)"
                && call_id.as_deref() == Some("call-abort-1")
                && description.as_deref() == Some("Worker task")
                && agent_type.as_deref() == Some("general")
                && model_id.as_deref() == Some("claude-sonnet-4-6")
        ));

        // 2. Normal completion (completed = true) removes child from live sessions without
        //    overwriting Completed status or emitting a duplicate SubagentSpawned event.
        let mut child_done = make_session(&project.id, &work, PermissionMode::Plan);
        child_done.agent = "subagent:worker".into();
        child_done.status = SessionStatus::Completed;
        child_done.ended_at = Some(blirp_core::now_ms());
        child_done.parent_session_id = Some(parent.id.clone());
        store.insert_session(&child_done).unwrap();
        let done_live = Arc::new(LiveHarnessSession::new_managed_child(
            &store,
            &child_done,
            work.clone(),
            CancellationToken::new(),
            parent_live.gate.clone(),
        ));
        let done_closed = done_live.subscribe_closed();
        assert!(!*done_closed.borrow());
        mgr.sessions
            .write()
            .unwrap()
            .insert(child_done.id.clone(), done_live);

        {
            let mut guard = ManagedChildGuard {
                sessions: mgr.sessions.clone(),
                child_id: child_done.id.clone(),
                completed: false,
                store: store.clone(),
                parent: parent_live.clone(),
                role_label: "worker (anthropic/claude-sonnet-4-6)".into(),
                description: "Done task".into(),
                agent_type: "general".into(),
                model_id: "claude-sonnet-4-6".into(),
                started_at: child_done.started_at,
                call_id: "call-done-1".into(),
                server_events: mgr.server_events.clone(),
            };
            guard.completed = true;
        }

        assert!(*done_closed.borrow());
        assert!(mgr.get_live(&child_done.id).is_none());
        let stored_done = store.get_session(&child_done.id).unwrap().unwrap();
        assert_eq!(stored_done.status, SessionStatus::Completed);
        assert!(server_rx.try_recv().is_err());
        assert!(parent_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn finish_turn_requeues_leftover_runtime_steers_in_fifo_order() {
        let (_dir, _paths, store, work, _mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        session.engine_kind = EngineKind::Runtime;
        session.provider_id = Some("codex".into());
        store.insert_session(&session).unwrap();
        let live = LiveHarnessSession::new(&store, &session, work.clone(), false, None);

        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = true;
            st.engine_kind = EngineKind::Runtime;
            st.active_turn_cancel = Some(CancellationToken::new());
        }
        live.enqueue_prompt("existing".into(), Vec::new(), PromptQueueMode::Queue);
        live.enqueue_prompt("first".into(), vec!["a.png".into()], PromptQueueMode::Steer);
        live.enqueue_prompt(
            "second".into(),
            vec!["b.png".into()],
            PromptQueueMode::Steer,
        );

        let mut rx = live.subscribe();
        live.finish_turn();

        {
            let st = live.state.lock().unwrap();
            assert!(!st.running_turn);
            assert!(st.active_turn_cancel.is_none());
            let items: Vec<(String, Vec<String>)> = st
                .queued
                .iter()
                .map(|q| (q.text.clone(), q.attachments.clone()))
                .collect();
            assert_eq!(
                items,
                vec![
                    ("first".to_string(), vec!["a.png".to_string()]),
                    ("second".to_string(), vec!["b.png".to_string()]),
                    ("existing".to_string(), Vec::new()),
                ]
            );
        }
        assert!(live.runtime_steer.try_pop().is_none());

        let ev = rx.try_recv().unwrap();
        assert_eq!(
            ev.event,
            HarnessEvent::QueueUpdated {
                queued_prompts: vec![
                    "first".to_string(),
                    "second".to_string(),
                    "existing".to_string(),
                ],
            }
        );
    }

    #[tokio::test]
    async fn runtime_steer_via_handle_client_message_persists_user_turn_and_event() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        session.engine_kind = EngineKind::Runtime;
        session.provider_id = Some("codex".into());
        session.model_id = Some("gpt-5.4".into());
        store.insert_session(&session).unwrap();
        let live = mgr.ensure_live_session(&session.id).unwrap();

        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = true;
            st.engine_kind = EngineKind::Runtime;
            st.provider_id = "codex".into();
            st.model_id = "gpt-5.4".into();
        }

        // 1. Direct runtime steer via SendPrompt { mode: Steer }.
        mgr.handle_client_message(
            &session.id,
            HarnessClientMessage::SendPrompt {
                text: "steer directly".into(),
                attachments: vec!["uploads/a.png".into()],
                mode: PromptQueueMode::Steer,
            },
        )
        .await
        .unwrap();

        // 2. Steer a queued prompt via SteerQueuedPrompt.
        live.enqueue_prompt(
            "queued to steer".into(),
            vec!["uploads/b.png".into()],
            PromptQueueMode::Queue,
        );
        mgr.handle_client_message(
            &session.id,
            HarnessClientMessage::SteerQueuedPrompt { index: 0 },
        )
        .await
        .unwrap();

        let turns = store.list_harness_turns(&session.id).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].role, "user");
        assert_eq!(turns[0].provider_id, "codex");
        assert_eq!(turns[0].model_id, "gpt-5.4");
        let msg0: CanonicalMessage = serde_json::from_str(&turns[0].canonical_json).unwrap();
        assert_eq!(msg0.plain_text(), "steer directly");

        assert_eq!(turns[1].role, "user");
        let msg1: CanonicalMessage = serde_json::from_str(&turns[1].canonical_json).unwrap();
        assert_eq!(msg1.plain_text(), "queued to steer");

        let (events, _) = store.events_page(&session.id, -1, 50).unwrap();
        let user_events: Vec<_> = events
            .into_iter()
            .filter(|e| e.kind == EventKind::User)
            .collect();
        assert_eq!(user_events.len(), 2);
        assert_eq!(user_events[0].text, "steer directly");
        assert_eq!(
            user_events[0].meta.as_ref().unwrap()["attachments"],
            serde_json::json!(["uploads/a.png"])
        );
        assert_eq!(
            user_events[0].meta.as_ref().unwrap()["turn_seq"],
            serde_json::json!(turns[0].turn_seq)
        );
        assert_eq!(user_events[1].text, "queued to steer");
        assert_eq!(
            user_events[1].meta.as_ref().unwrap()["attachments"],
            serde_json::json!(["uploads/b.png"])
        );
        assert_eq!(
            user_events[1].meta.as_ref().unwrap()["turn_seq"],
            serde_json::json!(turns[1].turn_seq)
        );
    }

    #[test]
    fn runtime_commands_are_scoped_by_provider_and_cwd() {
        let (dir, _paths, _store, work_a, mgr) = make_manager();
        let work_b = dir.path().join("work_b");
        std::fs::create_dir_all(&work_b).unwrap();

        let cmd_a = CustomCommandItem {
            name: "/alpha".into(),
            description: "Repo A command".into(),
            source: "cli:claude".into(),
            prompt: "/alpha $ARGUMENTS".into(),
        };
        let cmd_b = CustomCommandItem {
            name: "/beta".into(),
            description: "Repo B command".into(),
            source: "cli:claude".into(),
            prompt: "/beta $ARGUMENTS".into(),
        };

        mgr.record_runtime_commands("claude_code", &work_a, vec![cmd_a.clone()]);
        mgr.record_runtime_commands("claude_code", &work_b, vec![cmd_b.clone()]);

        assert_eq!(
            mgr.runtime_commands_for_session("claude_code", &work_a),
            vec![cmd_a]
        );
        assert_eq!(
            mgr.runtime_commands_for_session("claude_code", &work_b),
            vec![cmd_b]
        );
        assert!(
            mgr.runtime_commands_for_session("codex", &work_a)
                .is_empty()
        );
    }

    fn sse_text_response(text: &str, input_tokens: i64, output_tokens: i64) -> String {
        let escaped = serde_json::to_string(text).unwrap();
        format!(
            "event: message_start\n\
             data: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":{input_tokens},\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}}}}\n\n\
             event: content_block_start\n\
             data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
             event: content_block_delta\n\
             data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":{escaped}}}}}\n\n\
             event: content_block_stop\n\
             data: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
             event: message_delta\n\
             data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":{output_tokens}}}}}\n\n\
             event: message_stop\n\
             data: {{\"type\":\"message_stop\"}}\n\n"
        )
    }

    fn sse_tool_calls_response(
        calls: &[(&str, &str, serde_json::Value)],
        input_tokens: i64,
        output_tokens: i64,
    ) -> String {
        let mut out = format!(
            "event: message_start\n\
             data: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":{input_tokens},\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}}}}\n\n"
        );
        for (idx, (id, name, input)) in calls.iter().enumerate() {
            let input_str = serde_json::to_string(input).unwrap();
            let partial_json = serde_json::to_string(&input_str).unwrap();
            out.push_str(&format!(
                "event: content_block_start\n\
                 data: {{\"type\":\"content_block_start\",\"index\":{idx},\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"{name}\",\"input\":{{}}}}}}\n\n\
                 event: content_block_delta\n\
                 data: {{\"type\":\"content_block_delta\",\"index\":{idx},\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{partial_json}}}}}\n\n\
                 event: content_block_stop\n\
                 data: {{\"type\":\"content_block_stop\",\"index\":{idx}}}\n\n"
            ));
        }
        out.push_str(&format!(
            "event: message_delta\n\
             data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"tool_use\"}},\"usage\":{{\"output_tokens\":{output_tokens}}}}}\n\n\
             event: message_stop\n\
             data: {{\"type\":\"message_stop\"}}\n\n"
        ));
        out
    }

    fn setup_mock_anthropic_manager(
        addr: std::net::SocketAddr,
    ) -> (
        tempfile::TempDir,
        Paths,
        Arc<Store>,
        PathBuf,
        HarnessManager,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        paths.ensure_dirs().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        blirp_core::secrets::store_provider_secret(
            &paths,
            "anthropic",
            &blirp_core::secrets::ProviderSecretPayload {
                api_key: Some("sk-ant-test-key-12345678".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.providers.insert(
            "anthropic".into(),
            blirp_core::config::ProviderConfig {
                enabled: true,
                base_url: Some(format!("http://{addr}")),
                ..Default::default()
            },
        );
        let store = Arc::new(Store::open(&paths.db_file()).unwrap());
        let mgr = HarnessManager::new(paths.clone(), store.clone(), cfg, None).unwrap();
        (dir, paths, store, work, mgr)
    }

    async fn wait_for_turn_finished(
        rx: &mut broadcast::Receiver<SequencedHarnessEvent>,
    ) -> StopReason {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        if let HarnessEvent::TurnFinished { stop_reason, .. } = ev.event {
                            return stop_reason;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        panic!("broadcast channel closed before TurnFinished");
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for TurnFinished")
    }

    #[tokio::test]
    async fn spawn_agent_research_isolation_and_rollup() {
        use axum::{Router, extract::State, response::IntoResponse, routing::post};

        #[derive(Clone, Default)]
        struct CaptureState {
            parent_bodies: Arc<Mutex<Vec<serde_json::Value>>>,
            child_bodies: Arc<Mutex<Vec<serde_json::Value>>>,
        }

        let state = CaptureState::default();
        let app = Router::new()
            .route(
                "/v1/messages",
                post(|State(st): State<CaptureState>, body: String| async move {
                    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let sys_str = parsed
                        .get("system")
                        .map(serde_json::Value::to_string)
                        .unwrap_or_default();
                    let is_research_child = sys_str.contains("read-only codebase researcher");
                    let sse = if is_research_child {
                        let step = {
                            let mut v = st.child_bodies.lock().unwrap();
                            v.push(parsed);
                            v.len() - 1
                        };
                        if step == 0 {
                            // Try both allowed `read_file` and disallowed `write_file`.
                            sse_tool_calls_response(
                                &[
                                    (
                                        "toolu_child_read",
                                        "read_file",
                                        serde_json::json!({ "path": "note.txt" }),
                                    ),
                                    (
                                        "toolu_child_write",
                                        "write_file",
                                        serde_json::json!({ "path": "hack.txt", "content": "nope" }),
                                    ),
                                ],
                                400,
                                60,
                            )
                        } else {
                            sse_text_response("Summary: note contains SECRET_LINE_42.", 500, 40)
                        }
                    } else {
                        let step = {
                            let mut v = st.parent_bodies.lock().unwrap();
                            v.push(parsed);
                            v.len() - 1
                        };
                        if step == 0 {
                            sse_tool_calls_response(
                                &[(
                                    "toolu_spawn_1",
                                    "spawn_agent",
                                    serde_json::json!({
                                        "description": "Inspect note file",
                                        "agent_type": "research",
                                        "prompt": "Read note.txt and summarize SECRET_LINE_42."
                                    }),
                                )],
                                100,
                                30,
                            )
                        } else {
                            sse_text_response("Parent done: SECRET_LINE_42 verified.", 150, 20)
                        }
                    };
                    ([("content-type", "text/event-stream")], sse).into_response()
                }),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (_dir, _paths, store, work, mgr) = setup_mock_anthropic_manager(addr);
        std::fs::write(
            work.join("note.txt"),
            "SECRET_LINE_42\nRAW_EXTRA_LINE_NEVER_IN_PARENT\n",
        )
        .unwrap();

        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::Bypass);
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();
        let mut parent_rx = parent_live.subscribe();

        parent_live.enqueue_prompt(
            "PARENT_SECRET_CONTEXT_DO_NOT_LEAK: please inspect note.txt via research agent".into(),
            Vec::new(),
            PromptQueueMode::Queue,
        );
        let stop_reason = wait_for_turn_finished(&mut parent_rx).await;
        assert_eq!(stop_reason, StopReason::EndTurn);
        parent_live.flush_persisted_events().await;

        // 1. Exactly 1 child session exists with expected metadata and Plan mode.
        let children = store.list_child_sessions(&parent.id).unwrap();
        assert_eq!(children.len(), 1);
        let child = &children[0];
        assert_eq!(child.parent_session_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!(
            child.spawned_by_tool_call_id.as_deref(),
            Some("toolu_spawn_1")
        );
        assert_eq!(child.agent_type.as_deref(), Some("research"));
        assert_eq!(child.permission_mode, Some(PermissionMode::Plan));
        assert_eq!(child.status, SessionStatus::Completed);
        assert_eq!(child.title.as_deref(), Some("Inspect note file"));

        // 2. Child had fresh isolated history (no parent prompt) and read-only tools only.
        {
            let child_reqs = state.child_bodies.lock().unwrap();
            assert_eq!(child_reqs.len(), 2);
            let first_child_str = child_reqs[0].to_string();
            assert!(!first_child_str.contains("PARENT_SECRET_CONTEXT_DO_NOT_LEAK"));
            let child_tool_names: Vec<&str> = child_reqs[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["name"].as_str())
                .collect();
            assert!(child_tool_names.contains(&"read_file"));
            assert!(child_tool_names.contains(&"glob"));
            assert!(child_tool_names.contains(&"grep"));
            assert!(!child_tool_names.contains(&"edit_file"));
            assert!(!child_tool_names.contains(&"write_file"));
            assert!(!child_tool_names.contains(&"run_shell"));
            // Attempted write_file was rejected and never created hack.txt.
            assert!(!work.join("hack.txt").exists());
            assert!(
                child_reqs[1]
                    .to_string()
                    .contains("not allowed for this agent type")
            );
        }

        // 3. Parent has 0 read_file calls and canonical turns only hold child's final summary,
        //    never the raw note.txt contents.
        let parent_turns = store.list_harness_turns(&parent.id).unwrap();
        let parent_turns_concat: String = parent_turns
            .iter()
            .map(|t| t.canonical_json.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(parent_turns_concat.contains("Summary: note contains SECRET_LINE_42."));
        assert!(!parent_turns_concat.contains("RAW_EXTRA_LINE_NEVER_IN_PARENT"));
        assert!(!parent_turns_concat.contains("\"read_file\""));

        // 4. Child events persisted live in `harness_events` with `session_id == child.id`.
        let child_events = store.list_harness_events(&child.id).unwrap();
        assert!(!child_events.is_empty());
        assert!(child_events.iter().all(|e| e.session_id == child.id));
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::ToolCallStarted { name, .. } if name == "read_file"
        )));
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::TextDelta { text, .. } if text.contains("SECRET_LINE_42")
        )));
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
                ..
            }
        )));

        // 5. Child tokens & cost rolled up into parent without overwriting parent's context_used.
        let updated_parent = store.get_session(&parent.id).unwrap().unwrap();
        // Parent own: 100 + 150 = 250 in, 30 + 20 = 50 out. Child: 400 + 500 = 900 in, 60 + 40 = 100 out.
        assert_eq!(updated_parent.tokens_in, 1_150);
        assert_eq!(updated_parent.tokens_out, 150);
        assert!(updated_parent.cost_usd > 0.0);
        assert_eq!(updated_parent.context_used, 150);

        // 6. Completed child transcript stays read-only (SendPrompt refused).
        let ro_err = mgr
            .handle_client_message(
                &child.id,
                HarnessClientMessage::SendPrompt {
                    text: "wake up".into(),
                    attachments: Vec::new(),
                    mode: PromptQueueMode::Steer,
                },
            )
            .await;
        assert!(ro_err.is_err());

        server_task.abort();
    }

    #[tokio::test]
    async fn spawn_agent_parallel_three_run_concurrently() {
        use axum::{Router, extract::State, response::IntoResponse, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct ParallelState {
            parent_step: Arc<AtomicUsize>,
            barrier: Arc<tokio::sync::Barrier>,
        }

        let state = ParallelState {
            parent_step: Arc::new(AtomicUsize::new(0)),
            barrier: Arc::new(tokio::sync::Barrier::new(3)),
        };

        let app = Router::new()
            .route(
                "/v1/messages",
                post(|State(st): State<ParallelState>, body: String| async move {
                    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let sys = parsed
                        .get("system")
                        .map(serde_json::Value::to_string)
                        .unwrap_or_default();
                    let is_child = sys.contains("child agent");
                    let sse = if is_child {
                        // All 3 children MUST arrive concurrently or this times out!
                        tokio::time::timeout(Duration::from_secs(5), st.barrier.wait())
                            .await
                            .expect("expected 3 subagents to execute concurrently");
                        sse_text_response("parallel worker ok", 50, 10)
                    } else {
                        let step = st.parent_step.fetch_add(1, Ordering::SeqCst);
                        if step == 0 {
                            sse_tool_calls_response(
                                &[
                                    (
                                        "toolu_p1",
                                        "spawn_agent",
                                        serde_json::json!({
                                            "description": "Worker 1",
                                            "agent_type": "research",
                                            "prompt": "Task 1"
                                        }),
                                    ),
                                    (
                                        "toolu_p2",
                                        "spawn_agent",
                                        serde_json::json!({
                                            "description": "Worker 2",
                                            "agent_type": "research",
                                            "prompt": "Task 2"
                                        }),
                                    ),
                                    (
                                        "toolu_p3",
                                        "spawn_agent",
                                        serde_json::json!({
                                            "description": "Worker 3",
                                            "agent_type": "research",
                                            "prompt": "Task 3"
                                        }),
                                    ),
                                ],
                                100,
                                40,
                            )
                        } else {
                            sse_text_response("All 3 finished.", 120, 15)
                        }
                    };
                    ([("content-type", "text/event-stream")], sse).into_response()
                }),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (_dir, _paths, store, work, mgr) = setup_mock_anthropic_manager(addr);
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::Bypass);
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();
        let mut parent_rx = parent_live.subscribe();

        parent_live.enqueue_prompt("Run 3 agents".into(), Vec::new(), PromptQueueMode::Queue);
        assert_eq!(
            wait_for_turn_finished(&mut parent_rx).await,
            StopReason::EndTurn
        );

        let children = store.list_child_sessions(&parent.id).unwrap();
        assert_eq!(children.len(), 3);
        let ids: HashSet<&str> = children.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
        assert!(
            children
                .iter()
                .all(|c| c.status == SessionStatus::Completed)
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn spawn_agent_steer_child_without_interrupting_parent() {
        use axum::{Router, extract::State, response::IntoResponse, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct SteerChildState {
            parent_step: Arc<AtomicUsize>,
            child_step: Arc<AtomicUsize>,
            child_entered: Arc<Notify>,
            release_child: Arc<Notify>,
            child_second_body: Arc<Mutex<Option<String>>>,
        }

        let state = SteerChildState {
            parent_step: Arc::new(AtomicUsize::new(0)),
            child_step: Arc::new(AtomicUsize::new(0)),
            child_entered: Arc::new(Notify::new()),
            release_child: Arc::new(Notify::new()),
            child_second_body: Arc::new(Mutex::new(None)),
        };

        let app = Router::new()
            .route(
                "/v1/messages",
                post(
                    |State(st): State<SteerChildState>, body: String| async move {
                        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                        let sys = parsed
                            .get("system")
                            .map(serde_json::Value::to_string)
                            .unwrap_or_default();
                        let is_child = sys.contains("child agent");
                        let sse = if is_child {
                            let step = st.child_step.fetch_add(1, Ordering::SeqCst);
                            if step == 0 {
                                st.child_entered.notify_one();
                                let _ = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    st.release_child.notified(),
                                )
                                .await;
                                sse_text_response("initial child answer", 60, 15)
                            } else {
                                *st.child_second_body.lock().unwrap() = Some(body);
                                sse_text_response(
                                    "steered child answer with steered-token-99",
                                    80,
                                    20,
                                )
                            }
                        } else {
                            let step = st.parent_step.fetch_add(1, Ordering::SeqCst);
                            if step == 0 {
                                sse_tool_calls_response(
                                    &[(
                                        "toolu_steer_1",
                                        "spawn_agent",
                                        serde_json::json!({
                                            "description": "Steerable worker",
                                            "agent_type": "coder",
                                            "prompt": "Do work"
                                        }),
                                    )],
                                    90,
                                    20,
                                )
                            } else {
                                sse_text_response("Parent got steered result.", 110, 15)
                            }
                        };
                        ([("content-type", "text/event-stream")], sse).into_response()
                    },
                ),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (_dir, _paths, store, work, mgr) = setup_mock_anthropic_manager(addr);
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::Bypass);
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();
        let mut parent_rx = parent_live.subscribe();

        parent_live.enqueue_prompt("Delegate task".into(), Vec::new(), PromptQueueMode::Queue);

        // Wait until child has started its first provider call.
        tokio::time::timeout(Duration::from_secs(5), state.child_entered.notified())
            .await
            .expect("child should enter mock server");

        let children = store.list_child_sessions(&parent.id).unwrap();
        assert_eq!(children.len(), 1);
        let child_id = children[0].id.clone();

        // Steer the running child via its own WS SendPrompt without touching parent.
        mgr.handle_client_message(
            &child_id,
            HarnessClientMessage::SendPrompt {
                text: "Also include steered-token-99".into(),
                attachments: Vec::new(),
                mode: PromptQueueMode::Queue,
            },
        )
        .await
        .unwrap();

        state.release_child.notify_one();

        assert_eq!(
            wait_for_turn_finished(&mut parent_rx).await,
            StopReason::EndTurn
        );
        parent_live.flush_persisted_events().await;

        // Child saw the steering prompt on its second step.
        let second_body = state
            .child_second_body
            .lock()
            .unwrap()
            .clone()
            .expect("child should run second step for steer message");
        assert!(second_body.contains("Also include steered-token-99"));

        // Child's persisted events contain the live UserMessage steer.
        let child_events = store.list_harness_events(&child_id).unwrap();
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::UserMessage { text, .. } if text == "Also include steered-token-99"
        )));

        // Parent transcript was NOT polluted with the child steer UserMessage, and parent received final steered answer.
        let parent_events = store.list_harness_events(&parent.id).unwrap();
        assert!(!parent_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::UserMessage { text, .. } if text.contains("steered-token-99")
        )));
        let parent_turns = store.list_harness_turns(&parent.id).unwrap();
        assert!(parent_turns.iter().any(|t| {
            t.canonical_json
                .contains("steered child answer with steered-token-99")
        }));

        server_task.abort();
    }

    #[tokio::test]
    async fn spawn_agent_stop_single_child_parent_continues() {
        use axum::{Router, extract::State, response::IntoResponse, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct StopChildState {
            parent_step: Arc<AtomicUsize>,
            slow_entered: Arc<Notify>,
            parent_second_body: Arc<Mutex<Option<String>>>,
        }

        let state = StopChildState {
            parent_step: Arc::new(AtomicUsize::new(0)),
            slow_entered: Arc::new(Notify::new()),
            parent_second_body: Arc::new(Mutex::new(None)),
        };

        let app = Router::new()
            .route(
                "/v1/messages",
                post(
                    |State(st): State<StopChildState>, body: String| async move {
                        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                        let sys = parsed
                            .get("system")
                            .map(serde_json::Value::to_string)
                            .unwrap_or_default();
                        let is_child = sys.contains("child agent");
                        let sse = if is_child {
                            if body.contains("SLOW_CHILD_MARKER") {
                                st.slow_entered.notify_one();
                                // Wait long enough for the test to stop only this child.
                                tokio::time::sleep(Duration::from_secs(30)).await;
                                sse_text_response("should have been stopped", 10, 5)
                            } else {
                                sse_text_response("FAST_CHILD_OK", 40, 10)
                            }
                        } else {
                            let step = st.parent_step.fetch_add(1, Ordering::SeqCst);
                            if step == 0 {
                                sse_tool_calls_response(
                                    &[
                                        (
                                            "toolu_slow",
                                            "spawn_agent",
                                            serde_json::json!({
                                                "description": "Slow child",
                                                "agent_type": "research",
                                                "prompt": "SLOW_CHILD_MARKER"
                                            }),
                                        ),
                                        (
                                            "toolu_fast",
                                            "spawn_agent",
                                            serde_json::json!({
                                                "description": "Fast child",
                                                "agent_type": "research",
                                                "prompt": "FAST_CHILD_MARKER"
                                            }),
                                        ),
                                    ],
                                    100,
                                    30,
                                )
                            } else {
                                *st.parent_second_body.lock().unwrap() = Some(body);
                                sse_text_response("Parent continued cleanly.", 120, 15)
                            }
                        };
                        ([("content-type", "text/event-stream")], sse).into_response()
                    },
                ),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (_dir, _paths, store, work, mgr) = setup_mock_anthropic_manager(addr);
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::Bypass);
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();
        let mut parent_rx = parent_live.subscribe();

        parent_live.enqueue_prompt(
            "Run two children".into(),
            Vec::new(),
            PromptQueueMode::Queue,
        );

        tokio::time::timeout(Duration::from_secs(5), state.slow_entered.notified())
            .await
            .expect("slow child should start");

        let children = store.list_child_sessions(&parent.id).unwrap();
        let slow_child = children
            .iter()
            .find(|c| c.spawned_by_tool_call_id.as_deref() == Some("toolu_slow"))
            .expect("slow child in store");

        // Cancel ONLY the slow child via its own WS CancelTurn.
        mgr.handle_client_message(&slow_child.id, HarnessClientMessage::CancelTurn)
            .await
            .unwrap();

        assert_eq!(
            wait_for_turn_finished(&mut parent_rx).await,
            StopReason::EndTurn
        );

        let updated_children = store.list_child_sessions(&parent.id).unwrap();
        let slow_after = updated_children
            .iter()
            .find(|c| c.spawned_by_tool_call_id.as_deref() == Some("toolu_slow"))
            .unwrap();
        let fast_after = updated_children
            .iter()
            .find(|c| c.spawned_by_tool_call_id.as_deref() == Some("toolu_fast"))
            .unwrap();
        assert_eq!(slow_after.status, SessionStatus::Detached);
        assert!(slow_after.stopped_by_user);
        assert_eq!(fast_after.status, SessionStatus::Completed);
        assert!(!fast_after.stopped_by_user);

        let parent_body = state
            .parent_second_body
            .lock()
            .unwrap()
            .clone()
            .expect("parent should run step 2 after child stop");
        assert!(parent_body.contains("Subagent was stopped by user."));
        assert!(parent_body.contains("FAST_CHILD_OK"));

        server_task.abort();
    }

    #[tokio::test]
    async fn spawn_agent_nested_depth_limit() {
        use axum::{Router, extract::State, response::IntoResponse, routing::post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone, Default)]
        struct NestedState {
            parent_step: Arc<AtomicUsize>,
            child_step: Arc<AtomicUsize>,
            grandchild_step: Arc<AtomicUsize>,
            grandchild_tools: Arc<Mutex<Vec<String>>>,
            grandchild_second_body: Arc<Mutex<Option<String>>>,
        }

        let state = NestedState::default();
        let app = Router::new()
            .route(
                "/v1/messages",
                post(|State(st): State<NestedState>, body: String| async move {
                    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let first_msg = parsed["messages"][0].to_string();
                    let sse = if first_msg.contains("GRANDCHILD_LEVEL_2") {
                        let step = st.grandchild_step.fetch_add(1, Ordering::SeqCst);
                        if step == 0 {
                            let names: Vec<String> = parsed["tools"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .filter_map(|t| t["name"].as_str().map(str::to_string))
                                .collect();
                            *st.grandchild_tools.lock().unwrap() = names;
                            // Even if model fabricates a spawn_agent call at depth 2, engine must block it.
                            sse_tool_calls_response(
                                &[(
                                    "toolu_depth3",
                                    "spawn_agent",
                                    serde_json::json!({
                                        "description": "Great-grandchild",
                                        "agent_type": "coder",
                                        "prompt": "GREAT_GRANDCHILD_LEVEL_3"
                                    }),
                                )],
                                40,
                                15,
                            )
                        } else {
                            *st.grandchild_second_body.lock().unwrap() = Some(body);
                            sse_text_response("grandchild-done", 45, 10)
                        }
                    } else if first_msg.contains("CHILD_LEVEL_1") {
                        let step = st.child_step.fetch_add(1, Ordering::SeqCst);
                        if step == 0 {
                            sse_tool_calls_response(
                                &[(
                                    "toolu_depth2",
                                    "spawn_agent",
                                    serde_json::json!({
                                        "description": "Grandchild worker",
                                        "agent_type": "coder",
                                        "prompt": "GRANDCHILD_LEVEL_2"
                                    }),
                                )],
                                60,
                                20,
                            )
                        } else {
                            sse_text_response("child-done", 70, 10)
                        }
                    } else {
                        let step = st.parent_step.fetch_add(1, Ordering::SeqCst);
                        if step == 0 {
                            sse_tool_calls_response(
                                &[(
                                    "toolu_depth1",
                                    "spawn_agent",
                                    serde_json::json!({
                                        "description": "Child worker",
                                        "agent_type": "coder",
                                        "prompt": "CHILD_LEVEL_1"
                                    }),
                                )],
                                80,
                                20,
                            )
                        } else {
                            sse_text_response("parent-done", 90, 10)
                        }
                    };
                    ([("content-type", "text/event-stream")], sse).into_response()
                }),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (_dir, _paths, store, work, mgr) = setup_mock_anthropic_manager(addr);
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::Bypass);
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();
        let mut parent_rx = parent_live.subscribe();

        parent_live.enqueue_prompt(
            "Spawn nested chain".into(),
            Vec::new(),
            PromptQueueMode::Queue,
        );
        assert_eq!(
            wait_for_turn_finished(&mut parent_rx).await,
            StopReason::EndTurn
        );

        let depth1 = store.list_child_sessions(&parent.id).unwrap();
        assert_eq!(depth1.len(), 1);
        let depth2 = store.list_child_sessions(&depth1[0].id).unwrap();
        assert_eq!(depth2.len(), 1);
        assert_eq!(depth2[0].status, SessionStatus::Completed);
        let depth3 = store.list_child_sessions(&depth2[0].id).unwrap();
        assert!(
            depth3.is_empty(),
            "depth 3 great-grandchild must be blocked"
        );

        // Verify depth-2 grandchild usage rolled up to BOTH depth-1 and depth-0 root
        // without double-counting when depth-1 ran its subsequent step!
        // depth-2 own: 40 + 45 = 85 in, 15 + 10 = 25 out
        // depth-1 own: 60 + 70 = 130 in, 20 + 10 = 30 out -> total with depth-2 = 215 in, 55 out
        // depth-0 own: 80 + 90 = 170 in, 20 + 10 = 30 out -> total with depth-1 + depth-2 = 385 in, 85 out
        let stored_d2 = store.get_session(&depth2[0].id).unwrap().unwrap();
        let stored_d1 = store.get_session(&depth1[0].id).unwrap().unwrap();
        let stored_root = store.get_session(&parent.id).unwrap().unwrap();
        assert_eq!((stored_d2.tokens_in, stored_d2.tokens_out), (85, 25));
        assert_eq!((stored_d1.tokens_in, stored_d1.tokens_out), (215, 55));
        assert_eq!((stored_root.tokens_in, stored_root.tokens_out), (385, 85));

        {
            let gc_tools = state.grandchild_tools.lock().unwrap();
            assert!(!gc_tools.iter().any(|t| t == "spawn_agent"));
            assert!(!gc_tools.iter().any(|t| t == "spawn_subagent"));
        }

        let gc_body = state
            .grandchild_second_body
            .lock()
            .unwrap()
            .clone()
            .expect("grandchild step 2");
        assert!(gc_body.contains("disabled at this nesting depth"));

        // Direct invocation at MAX_SUBAGENT_DEPTH also returns explicit error.
        let blocked_spawner = mgr.make_subagent_spawner(
            parent_live,
            "anthropic",
            "claude-sonnet-4-6",
            CancellationToken::new(),
            MAX_SUBAGENT_DEPTH,
        );
        let err = (blocked_spawner)(SubagentRequest {
            description: "Blocked".into(),
            agent_type: "general".into(),
            prompt: "Should fail".into(),
            provider_id: None,
            model_id: None,
            isolated_worktree: false,
            run_in_background: false,
            permission_mode: None,
            call_id: "call_blocked".into(),
        })
        .await
        .unwrap_err();
        assert!(err.contains("maximum subagent nesting depth (2) reached"));

        server_task.abort();
    }

    #[tokio::test]
    async fn claude_parent_tool_use_id_routes_to_real_child_session() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        parent.engine_kind = EngineKind::Runtime;
        parent.provider_id = Some("claude_code".into());
        parent.model_id = Some("claude-sonnet-4-6".into());
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();

        let (cb, router_task) = mgr.spawn_external_subagent_router(parent_live.clone());
        let mut claude_state = crate::runtimes::claude::ClaudeStreamState {
            active_model: Some("claude-sonnet-4-6".into()),
            context_limit: 1_000_000,
            ..Default::default()
        };

        let frames = [
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_agent_1","name":"Agent","input":{"description":"Explore quota","subagent_type":"Explore","prompt":"Inspect crates/blirp-agent/src/quota.rs"}}]}}"#,
            r#"{"type":"system","subtype":"task_started","task_id":"task_42","tool_use_id":"toolu_agent_1","description":"Explore quota","task_type":"Explore"}"#,
            r#"{"type":"assistant","parent_tool_use_id":"toolu_agent_1","message":{"content":[{"type":"thinking","thinking":"Opening quota.rs"},{"type":"tool_use","id":"toolu_read_1","name":"Read","input":{"file_path":"crates/blirp-agent/src/quota.rs"}}],"usage":{"input_tokens":2000,"output_tokens":120,"cache_read_input_tokens":500,"cache_creation_input_tokens":0}}}"#,
            r#"{"type":"user","parent_tool_use_id":"toolu_agent_1","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_read_1","is_error":false,"content":"pub struct QuotaTracker"}]}}"#,
            r#"{"type":"assistant","parent_tool_use_id":"toolu_agent_1","message":{"content":[{"type":"text","text":"QuotaTracker tracks per-provider limits."}],"usage":{"input_tokens":500,"output_tokens":80}}}"#,
            r#"{"type":"system","subtype":"task_progress","task_id":"task_42","usage":{"total_tokens":3200,"tool_uses":1}}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"task_42","status":"completed","summary":"Found quota tracker","usage":{"total_tokens":3500,"tool_uses":1}}"#,
        ];

        let mut parent_emitted = Vec::new();
        for line in frames {
            let parsed = crate::runtimes::claude::parse_claude_line(
                "turn_claude_1",
                line,
                &mut claude_state,
            )
            .unwrap();
            for ev in parsed.events {
                parent_emitted.push(ev.clone());
                parent_live.emit(ev);
            }
            for action in parsed.subagent_actions {
                cb(action);
            }
        }
        drop(cb);
        router_task.await.unwrap();
        parent_live.flush_persisted_events().await;

        let children = store.list_child_sessions(&parent.id).unwrap();
        assert_eq!(children.len(), 1);
        let child = &children[0];
        assert_eq!(child.origin, SessionOrigin::External);
        assert_eq!(child.parent_session_id.as_deref(), Some(parent.id.as_str()));
        assert_eq!(
            child.spawned_by_tool_call_id.as_deref(),
            Some("toolu_agent_1")
        );
        assert_eq!(child.agent_type.as_deref(), Some("research"));
        assert_eq!(child.title.as_deref(), Some("Explore quota"));
        assert_eq!(child.status, SessionStatus::Completed);
        assert_eq!(
            child.summary.as_ref().and_then(serde_json::Value::as_str),
            Some("Found quota tracker")
        );
        assert!(mgr.get_live(&child.id).is_none());

        // Because ExternalSubagentAction::Finish awaits flush_persisted_events()
        // before returning, all child events including TurnFinished are already committed.
        let child_events = store.list_harness_events(&child.id).unwrap();
        assert!(child_events.iter().all(|e| e.session_id == child.id));
        assert!(child_events.iter().any(|e| matches!(
            &e.event, HarnessEvent::TurnStarted { turn_id, .. } if turn_id == "sub-toolu_agent_1"
        )));
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::UserMessage { text, .. } if text.contains("quota.rs")
        )));
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::ThinkingDelta { text, .. } if text == "Opening quota.rs"
        )));
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::ToolCallStarted { name, .. } if name == "Read"
        )));
        assert!(
            child_events
                .iter()
                .any(|e| matches!(&e.event, HarnessEvent::ToolCallFinished { ok: true, .. }))
        );
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::TextDelta { text, .. } if text.contains("QuotaTracker")
        )));
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
                turn_id, ..
            } if turn_id == "sub-toolu_agent_1"
        )));

        // Child thinking/Read/text NEVER leaked onto parent events!
        let parent_events = store.list_harness_events(&parent.id).unwrap();
        assert!(!parent_events.iter().any(|e| match &e.event {
            HarnessEvent::ThinkingDelta { .. } | HarnessEvent::TextDelta { .. } => true,
            HarnessEvent::ToolCallStarted { name, .. } => name == "Read",
            _ => false,
        }));
        assert!(
            parent_emitted
                .iter()
                .all(|e| !matches!(e, HarnessEvent::SubagentEvent { .. }))
        );

        // Parent received final SubagentSpawned with summary/tokens/tool_uses.
        assert!(parent_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::SubagentSpawned {
                child_session_id,
                status: SessionStatus::Completed,
                call_id,
                summary,
                tokens_used: Some(3500),
                tool_uses: Some(1),
                ..
            } if child_session_id == &child.id
                && call_id.as_deref() == Some("toolu_agent_1")
                && summary.as_deref() == Some("Found quota tracker")
        )));
    }

    #[tokio::test]
    async fn child_guards_reject_disallowed_messages_and_stop_session_defers_to_guard() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&parent).unwrap();
        let _parent_live = mgr.ensure_live_session(&parent.id).unwrap();

        // 1. Managed Blirp subagent child: rejects SwitchModel/SetEffort/SetPermissionMode/
        //    Compact/CreateLoop/CancelLoop/RemoveQueuedPrompt/SteerQueuedPrompt, and
        //    stop_session cancels the token without removing or setting Completed.
        let mut child = make_session(&project.id, &work, PermissionMode::Plan);
        child.agent = "subagent:coder".into();
        child.status = SessionStatus::Working;
        child.parent_session_id = Some(parent.id.clone());
        store.insert_session(&child).unwrap();
        let child_cancel = CancellationToken::new();
        let child_live = Arc::new(LiveHarnessSession::new_managed_child(
            &store,
            &child,
            work.clone(),
            child_cancel.clone(),
            Arc::new(ApprovalGate::new()),
        ));
        let closed_rx = child_live.subscribe_closed();
        assert!(!*closed_rx.borrow());
        mgr.sessions
            .write()
            .unwrap()
            .insert(child.id.clone(), child_live.clone());

        for msg in [
            HarnessClientMessage::SwitchModel {
                provider_id: "anthropic".into(),
                model_id: "claude-opus-4-6".into(),
            },
            HarnessClientMessage::SetEffort {
                effort: EffortLevel::High,
            },
            HarnessClientMessage::SetPermissionMode {
                mode: PermissionMode::Bypass,
            },
            HarnessClientMessage::SetCodeMode { enabled: true },
            HarnessClientMessage::Compact { focus: None },
            HarnessClientMessage::CreateLoop {
                interval_secs: Some(60),
                prompt: "loop".into(),
            },
            HarnessClientMessage::CancelLoop { loop_id: None },
            HarnessClientMessage::RemoveQueuedPrompt { index: 0 },
            HarnessClientMessage::SteerQueuedPrompt { index: 0 },
        ] {
            assert!(
                matches!(
                    mgr.handle_client_message(&child.id, msg).await,
                    Err(AgentError::Invalid(_))
                ),
                "disallowed client message on managed child must fail"
            );
        }

        mgr.stop_session(&child.id).unwrap();
        assert!(child_cancel.is_cancelled());
        assert!(
            mgr.get_live(&child.id).is_some(),
            "stop_session must leave managed child in map until its runner/guard cleans up"
        );
        assert_eq!(
            store.get_session(&child.id).unwrap().unwrap().status,
            SessionStatus::Working
        );

        // 2. External Claude Code child: also rejects SendPrompt, CancelTurn, and stop_session.
        let mut ext_child = make_session(&project.id, &work, PermissionMode::AutoEdit);
        ext_child.origin = SessionOrigin::External;
        ext_child.agent = "subagent:research".into();
        ext_child.status = SessionStatus::Working;
        ext_child.parent_session_id = Some(parent.id.clone());
        store.insert_session(&ext_child).unwrap();
        let ext_live = Arc::new(LiveHarnessSession::new_managed_child(
            &store,
            &ext_child,
            work.clone(),
            CancellationToken::new(),
            Arc::new(ApprovalGate::new()),
        ));
        assert!(ext_live.externally_managed);
        mgr.sessions
            .write()
            .unwrap()
            .insert(ext_child.id.clone(), ext_live);

        assert!(matches!(
            mgr.handle_client_message(
                &ext_child.id,
                HarnessClientMessage::SendPrompt {
                    text: "steer".into(),
                    attachments: Vec::new(),
                    mode: PromptQueueMode::Steer,
                }
            )
            .await,
            Err(AgentError::Invalid(_))
        ));
        assert!(matches!(
            mgr.handle_client_message(&ext_child.id, HarnessClientMessage::CancelTurn)
                .await,
            Err(AgentError::Invalid(_))
        ));
        assert!(matches!(
            mgr.stop_session(&ext_child.id),
            Err(AgentError::Invalid(_))
        ));

        // 3. Non-child stop_session marks closed watch = true.
        let parent_closed = mgr.get_live(&parent.id).unwrap().subscribe_closed();
        assert!(!*parent_closed.borrow());
        mgr.stop_session(&parent.id).unwrap();
        assert!(*parent_closed.borrow());
    }

    #[test]
    fn resolve_subagent_provider_and_model_handles_all_connected_and_custom_providers() {
        use blirp_core::config::ProviderConfig;
        use blirp_core::model::ProviderAuthSource;

        let make_provider =
            |id: &str, kind: ProviderKind, engine_kind: EngineKind, models: &[&str]| ProviderInfo {
                id: id.into(),
                display_name: id.into(),
                kind,
                engine_kind,
                enabled: true,
                configured: true,
                auth_source: ProviderAuthSource::None,
                auth_hint: None,
                base_url: None,
                supports_oauth: false,
                version: None,
                detail: None,
                models: models
                    .iter()
                    .map(|m| ModelSpec {
                        provider_id: id.into(),
                        model_id: (*m).into(),
                        display_name: (*m).into(),
                        engine_kind,
                        context_limit: 128_000,
                        max_output_tokens: 8_192,
                        pricing: ModelPricing {
                            input_per_million: 0.0,
                            output_per_million: 0.0,
                            cache_read_per_million: 0.0,
                            cache_write_per_million: 0.0,
                        },
                        supports_tools: true,
                        supports_vision: false,
                        supports_cache: false,
                        effort_levels: vec![EffortLevel::Medium],
                    })
                    .collect(),
                capabilities: capabilities_for_provider(engine_kind, id),
            };

        let mut cfg = Config::default();
        cfg.providers.insert(
            "custom_gateway".into(),
            ProviderConfig {
                enabled: true,
                base_url: Some("https://gw.example/v1".into()),
                default_model: Some("gw-fast-1".into()),
                ..ProviderConfig::default()
            },
        );
        cfg.providers.insert(
            "my_acp_bot".into(),
            ProviderConfig {
                enabled: true,
                command: Some("my-acp-bot".into()),
                default_model: Some("bot-v2".into()),
                ..ProviderConfig::default()
            },
        );

        let connected = vec![
            make_provider(
                "codex",
                ProviderKind::RuntimeSubscription,
                EngineKind::Runtime,
                &["gpt-5.4", "gpt-5.3-codex"],
            ),
            make_provider(
                "claude_code",
                ProviderKind::RuntimeSubscription,
                EngineKind::Runtime,
                &["claude-sonnet-4-6", "claude-opus-4-6"],
            ),
            make_provider(
                "antigravity",
                ProviderKind::AcpRuntime,
                EngineKind::Runtime,
                &["gemini-3.1-pro-high", "gemini-3-flash"],
            ),
            make_provider(
                "opencode",
                ProviderKind::AcpRuntime,
                EngineKind::Runtime,
                &["opencode/big-pickle"],
            ),
            make_provider(
                "custom_gateway",
                ProviderKind::NativeApi,
                EngineKind::Native,
                &["gw-fast-1"],
            ),
            make_provider(
                "my_acp_bot",
                ProviderKind::AcpRuntime,
                EngineKind::Runtime,
                &["bot-v2"],
            ),
        ];

        // 1. Exact connected providers (including custom ACP and custom OpenAI-compatible).
        assert_eq!(
            resolve_subagent_provider_and_model(
                Some("custom_gateway"),
                None,
                "codex",
                "gpt-5.4",
                &cfg,
                &connected,
            ),
            ("custom_gateway".into(), "gw-fast-1".into())
        );
        assert_eq!(
            resolve_subagent_provider_and_model(
                Some("my_acp_bot"),
                None,
                "codex",
                "gpt-5.4",
                &cfg,
                &connected,
            ),
            ("my_acp_bot".into(), "bot-v2".into())
        );

        // 2. Model-only resolution (`opencode/big-pickle` and custom model).
        assert_eq!(
            resolve_subagent_provider_and_model(
                None,
                Some("opencode/big-pickle"),
                "codex",
                "gpt-5.4",
                &cfg,
                &connected,
            ),
            ("opencode".into(), "opencode/big-pickle".into())
        );
        assert_eq!(
            resolve_subagent_provider_and_model(
                None,
                Some("gw-fast-1"),
                "codex",
                "gpt-5.4",
                &cfg,
                &connected,
            ),
            ("custom_gateway".into(), "gw-fast-1".into())
        );

        // 3. Unconfigured-provider family fallback (`gemini` -> `antigravity`, `claude` -> `claude_code`, `gpt` -> `codex`).
        assert_eq!(
            resolve_subagent_provider_and_model(
                Some("gemini"),
                None,
                "codex",
                "gpt-5.4",
                &cfg,
                &connected,
            ),
            ("antigravity".into(), "gemini-3.1-pro-high".into())
        );
        assert_eq!(
            resolve_subagent_provider_and_model(
                Some("claude"),
                None,
                "codex",
                "gpt-5.4",
                &cfg,
                &connected,
            ),
            ("claude_code".into(), "claude-sonnet-4-6".into())
        );
        assert_eq!(
            resolve_subagent_provider_and_model(
                Some("gpt"),
                None,
                "claude_code",
                "claude-sonnet-4-6",
                &cfg,
                &connected,
            ),
            ("codex".into(), "gpt-5.4".into())
        );

        // 4. Prefer native `anthropic` directly when `anthropic` IS connected.
        let mut connected_with_anthropic = connected.clone();
        connected_with_anthropic.push(make_provider(
            "anthropic",
            ProviderKind::NativeApi,
            EngineKind::Native,
            &["claude-opus-4-6", "claude-sonnet-4-6"],
        ));
        assert_eq!(
            resolve_subagent_provider_and_model(
                Some("anthropic"),
                Some("claude-opus-4-6"),
                "codex",
                "gpt-5.4",
                &cfg,
                &connected_with_anthropic,
            ),
            ("anthropic".into(), "claude-opus-4-6".into())
        );

        // 5. Formatting connected providers hint includes custom & built-in providers cleanly.
        let hint = format_connected_providers_hint(&connected);
        assert!(hint.contains("codex (gpt-5.4, gpt-5.3-codex)"));
        assert!(hint.contains("opencode (opencode/big-pickle)"));
        assert!(hint.contains("custom_gateway (gw-fast-1)"));
        assert!(hint.contains("my_acp_bot (bot-v2)"));

        // 6. End-to-end `parse_spawn_agent_args` -> `resolve_subagent_provider_and_model`
        //    preserving slash-containing model IDs and resolving provider/model shorthands.
        let parsed_opencode = crate::tools::parse_spawn_agent_args(
            &serde_json::json!({
                "prompt": "Check opencode model",
                "model": "opencode/big-pickle"
            }),
            "c1".into(),
        )
        .unwrap();
        assert_eq!(
            resolve_subagent_provider_and_model(
                parsed_opencode.provider_id.as_deref(),
                parsed_opencode.model_id.as_deref(),
                "codex",
                "gpt-5.4",
                &cfg,
                &connected,
            ),
            ("opencode".into(), "opencode/big-pickle".into())
        );

        let only_openrouter = vec![make_provider(
            "openrouter",
            ProviderKind::NativeApi,
            EngineKind::Native,
            &["anthropic/claude-opus-4.6"],
        )];
        let parsed_or_qualified = crate::tools::parse_spawn_agent_args(
            &serde_json::json!({
                "prompt": "Review via OpenRouter",
                "model": "anthropic/claude-opus-4.6"
            }),
            "c2".into(),
        )
        .unwrap();
        assert_eq!(
            resolve_subagent_provider_and_model(
                parsed_or_qualified.provider_id.as_deref(),
                parsed_or_qualified.model_id.as_deref(),
                "codex",
                "gpt-5.4",
                &cfg,
                &only_openrouter,
            ),
            ("openrouter".into(), "anthropic/claude-opus-4.6".into())
        );

        let parsed_or_bare = crate::tools::parse_spawn_agent_args(
            &serde_json::json!({
                "prompt": "Review bare via OpenRouter",
                "model": "claude-opus-4.6"
            }),
            "c3".into(),
        )
        .unwrap();
        assert_eq!(
            resolve_subagent_provider_and_model(
                parsed_or_bare.provider_id.as_deref(),
                parsed_or_bare.model_id.as_deref(),
                "codex",
                "gpt-5.4",
                &cfg,
                &only_openrouter,
            ),
            ("openrouter".into(), "anthropic/claude-opus-4.6".into())
        );

        let codex_luna = vec![make_provider(
            "codex",
            ProviderKind::RuntimeSubscription,
            EngineKind::Runtime,
            &["gpt-6-luna"],
        )];
        let parsed_codex_slash = crate::tools::parse_spawn_agent_args(
            &serde_json::json!({
                "prompt": "Delegate to codex",
                "model": "codex/gpt-6-luna"
            }),
            "c4".into(),
        )
        .unwrap();
        assert_eq!(
            resolve_subagent_provider_and_model(
                parsed_codex_slash.provider_id.as_deref(),
                parsed_codex_slash.model_id.as_deref(),
                "claude_code",
                "claude-sonnet-4-6",
                &cfg,
                &codex_luna,
            ),
            ("codex".into(), "gpt-6-luna".into())
        );
    }

    #[tokio::test]
    async fn set_code_mode_persists_to_store_and_emits_event() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::Ask);
        store.insert_session(&session).unwrap();

        mgr.start_session(StartHarnessSession {
            session: session.clone(),
            cwd: work.clone(),
            initial_prompt: None,
            inject_memory: false,
            handoff_markdown: None,
            extra_env: Vec::new(),
        })
        .unwrap();

        let live = mgr.get_live(&session.id).unwrap();
        let mut rx = live.subscribe();

        mgr.handle_client_message(
            &session.id,
            HarnessClientMessage::SetCodeMode { enabled: true },
        )
        .await
        .unwrap();
        assert!(store.get_session(&session.id).unwrap().unwrap().code_mode);
        let ev1 = rx.recv().await.unwrap();
        assert!(matches!(
            ev1.event,
            HarnessEvent::CodeModeChanged { enabled: true }
        ));

        mgr.handle_client_message(
            &session.id,
            HarnessClientMessage::SetCodeMode { enabled: false },
        )
        .await
        .unwrap();
        assert!(!store.get_session(&session.id).unwrap().unwrap().code_mode);
        let ev2 = rx.recv().await.unwrap();
        assert!(matches!(
            ev2.event,
            HarnessEvent::CodeModeChanged { enabled: false }
        ));

        mgr.stop_session(&session.id).unwrap();
    }

    #[test]
    fn detect_external_compaction_drop_flags_large_context_reductions() {
        // Real observed Antigravity auto-compaction drop (526k -> 45k).
        assert!(detect_external_compaction_drop(526_100, 45_941));
        assert!(detect_external_compaction_drop(100_000, 40_000));
        // Small sessions or normal minor fluctuations must not trigger.
        assert!(!detect_external_compaction_drop(50_000, 20_000));
        assert!(!detect_external_compaction_drop(200_000, 150_000));
        assert!(!detect_external_compaction_drop(200_000, 0));
        assert!(!detect_external_compaction_drop(0, 45_000));
    }

    #[tokio::test]
    async fn background_subagent_notice_auto_steers_without_polluting_user_queue() {
        let (_dir, _paths, store, work, _mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        session.engine_kind = EngineKind::Runtime;
        session.provider_id = Some("codex".into());
        session.model_id = Some("gpt-5.4".into());
        store.insert_session(&session).unwrap();
        let live = LiveHarnessSession::new(&store, &session, work.clone(), false, None);

        // 1. Running runtime turn: auto-steers as SystemNotice without polluting queued_prompts.
        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = true;
            st.engine_kind = EngineKind::Runtime;
            st.provider_id = "codex".into();
            st.model_id = "gpt-5.4".into();
        }
        live.enqueue_prompt("user queued".into(), Vec::new(), PromptQueueMode::Queue);
        let mut rx = live.subscribe();

        let dispatched =
            live.deliver_system_notification("Subagent A finished".into(), PromptSource::Subagent);
        assert_eq!(
            dispatched,
            Some((
                "codex".to_string(),
                "gpt-5.4".to_string(),
                "Subagent A finished".to_string(),
                Vec::new(),
            ))
        );
        let steer_msg = live.runtime_steer.try_pop().expect("system notice steer");
        assert_eq!(steer_msg.kind, crate::runtimes::SteerKind::SystemNotice);
        assert!(steer_msg.already_emitted);
        assert!(steer_msg.already_persisted);

        let ev = rx.try_recv().unwrap();
        assert!(matches!(
            ev.event,
            HarnessEvent::UserMessage {
                ref text,
                source: PromptSource::Subagent,
                ..
            } if text == "Subagent A finished"
        ));
        assert!(rx.try_recv().is_err(), "no QueueUpdated for system notice");

        // 2. Idle session: inserts ahead of user queue, coalesces consecutive Subagent notices,
        //    stays hidden from queued_prompts, and user remove(0) only removes the user prompt.
        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = false;
        }
        assert!(
            live.deliver_system_notification("Subagent B finished".into(), PromptSource::Subagent)
                .is_none()
        );
        assert!(
            live.deliver_system_notification("Subagent C finished".into(), PromptSource::Subagent)
                .is_none()
        );
        assert!(
            rx.try_recv().is_err(),
            "idle system notice must not emit QueueUpdated"
        );

        let snap = live.snapshot(&store).unwrap();
        let HarnessServerMessage::Snapshot { queued_prompts, .. } = snap else {
            panic!("expected Snapshot");
        };
        assert_eq!(queued_prompts, vec!["user queued".to_string()]);

        {
            let st = live.state.lock().unwrap();
            assert_eq!(st.queued.len(), 2);
            assert_eq!(st.queued[0].source, PromptSource::Subagent);
            assert_eq!(
                st.queued[0].text,
                "Subagent B finished\n\n---\n\nSubagent C finished"
            );
            assert_eq!(st.queued[1].source, PromptSource::User);
            assert_eq!(st.queued[1].text, "user queued");
        }

        // Removing user-visible index 0 removes "user queued", leaving the coalesced subagent notice.
        assert!(live.remove_queued_prompt(0));
        let st = live.state.lock().unwrap();
        assert_eq!(st.queued.len(), 1);
        assert_eq!(st.queued[0].source, PromptSource::Subagent);
        assert!(queued_prompt_labels(&st.queued).is_empty());
    }

    #[tokio::test]
    async fn requeued_steer_does_not_duplicate_user_message() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut session = make_session(&project.id, &work, PermissionMode::AutoEdit);
        session.engine_kind = EngineKind::Runtime;
        session.provider_id = Some("codex".into());
        session.model_id = Some("gpt-5.4".into());
        store.insert_session(&session).unwrap();
        let live = mgr.ensure_live_session(&session.id).unwrap();

        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = true;
            st.engine_kind = EngineKind::Runtime;
            st.provider_id = "codex".into();
            st.model_id = "gpt-5.4".into();
        }

        let mut rx = live.subscribe();
        mgr.handle_client_message(
            &session.id,
            HarnessClientMessage::SendPrompt {
                text: "late steer".into(),
                attachments: Vec::new(),
                mode: PromptQueueMode::Steer,
            },
        )
        .await
        .unwrap();

        // First emit + persist happened when steer was accepted.
        let ev1 = rx.try_recv().unwrap();
        assert!(matches!(
            ev1.event,
            HarnessEvent::UserMessage { ref text, .. } if text == "late steer"
        ));
        assert_eq!(store.list_harness_turns(&session.id).unwrap().len(), 1);

        // Steer was not consumed before the turn ended -> finish_turn requeues it with flags preserved.
        live.finish_turn();
        let requeued = {
            let st = live.state.lock().unwrap();
            st.queued.front().cloned().expect("requeued steer")
        };
        assert_eq!(requeued.text, "late steer");
        assert!(requeued.already_emitted);
        assert!(requeued.already_persisted);

        // Drain QueueUpdated from finish_turn.
        let _ = rx.try_recv();

        // Re-steering the already-emitted/persisted queued prompt does not duplicate UserMessage or DB persist.
        {
            let mut st = live.state.lock().unwrap();
            st.running_turn = true;
        }
        let (ok, dispatched) = live.steer_queued_prompt_inner(0);
        assert!(ok);
        assert!(
            dispatched.is_none(),
            "already_persisted steer must not trigger duplicate persist_runtime_steer"
        );
        let ev_q = rx.try_recv().unwrap();
        assert!(matches!(ev_q.event, HarnessEvent::QueueUpdated { .. }));
        assert!(
            rx.try_recv().is_err(),
            "already_emitted steer must not emit a duplicate UserMessage"
        );

        // Verify RuntimeEngine::run_turn with skip_user_persist=true does not insert a duplicate user turn/event.
        let rt_engine = RuntimeEngine::new(store.clone(), mgr.quota.clone());
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (tx, _rx) = mpsc::unbounded_channel();
        let _ = rt_engine
            .run_turn(
                &Config::default(),
                RuntimeTurnParams {
                    session_id: session.id.clone(),
                    turn_id: blirp_core::new_id(),
                    cwd: work.clone(),
                    provider_id: "unknown_provider_noop".into(),
                    model_id: "gpt-5.4".into(),
                    effort: EffortLevel::Medium,
                    permission_mode: PermissionMode::AutoEdit,
                    prompt: "late steer".into(),
                    system_prompt: None,
                    code_mode_delta_prompt: None,
                    external_session_id: None,
                    extra_env: Vec::new(),
                    attachments: Vec::new(),
                    blirp_home: mgr.paths.home().to_path_buf(),
                    steer: None,
                    external_subagent: None,
                    external_shell: None,
                    extra_mcp_servers: Vec::new(),
                    active_attached_subagents: None,
                    skip_user_persist: true,
                    code_mode_active: false,
                    ask_user_mcp_active: false,
                },
                Arc::new(ApprovalGate::new()),
                tx,
                cancel,
            )
            .await;

        assert_eq!(
            store.list_harness_turns(&session.id).unwrap().len(),
            1,
            "skip_user_persist=true must not persist a duplicate StoredTurn"
        );
        let (events, _) = store.events_page(&session.id, -1, 50).unwrap();
        let user_events: Vec<_> = events
            .into_iter()
            .filter(|e| e.kind == EventKind::User)
            .collect();
        assert_eq!(
            user_events.len(),
            1,
            "skip_user_persist=true must not persist a duplicate EventKind::User row"
        );
    }

    #[tokio::test]
    async fn cancel_turn_preserves_child_approvals() {
        let (_dir, _paths, store, work, _mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::Ask);
        store.insert_session(&parent).unwrap();
        let live = LiveHarnessSession::new(&store, &parent, work.clone(), false, None);

        let parent_req = PendingApproval {
            request_id: "req_parent".into(),
            call_id: "call_parent".into(),
            tool: "run_shell".into(),
            summary: "parent shell".into(),
            command_or_path: Some("echo parent".into()),
            risk: RiskLevel::Medium,
            created_at: blirp_core::now_ms(),
            questions: Vec::new(),
            session_id: Some(parent.id.clone()),
        };
        let child_req = PendingApproval {
            request_id: "req_child".into(),
            call_id: "call_child".into(),
            tool: "run_shell".into(),
            summary: "child shell".into(),
            command_or_path: Some("echo child".into()),
            risk: RiskLevel::Medium,
            created_at: blirp_core::now_ms(),
            questions: Vec::new(),
            session_id: Some("child-session-1".into()),
        };

        let parent_rx = live.gate.register(parent_req);
        let mut child_rx = live.gate.register(child_req);

        live.cancel_turn();

        let (parent_dec, _) = parent_rx.await.unwrap();
        assert_eq!(parent_dec, ApprovalDecision::Deny);
        assert!(
            child_rx.try_recv().is_err(),
            "cancel_turn on parent must preserve child approval"
        );
        let remaining = live.gate.pending_approvals();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].request_id, "req_child");
    }

    #[tokio::test]
    async fn steer_running_only_rejects_idle_child() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&parent).unwrap();
        let _parent_live = mgr.ensure_live_session(&parent.id).unwrap();

        let mut child = make_session(&project.id, &work, PermissionMode::AutoEdit);
        child.agent = "subagent:coder".into();
        child.status = SessionStatus::Working;
        child.parent_session_id = Some(parent.id.clone());
        store.insert_session(&child).unwrap();
        let child_live = Arc::new(LiveHarnessSession::new_managed_child(
            &store,
            &child,
            work.clone(),
            CancellationToken::new(),
            Arc::new(ApprovalGate::new()),
        ));
        mgr.sessions
            .write()
            .unwrap()
            .insert(child.id.clone(), child_live.clone());

        // While child is running_turn == true, steer succeeds.
        assert!(child_live.is_running_turn());
        mgr.handle_client_message(
            &child.id,
            HarnessClientMessage::SendPrompt {
                text: "focus on tests".into(),
                attachments: Vec::new(),
                mode: PromptQueueMode::Steer,
            },
        )
        .await
        .unwrap();
        assert_eq!(child_live.steering_queue.lock().unwrap().len(), 1);

        // Once child finishes its turn (running_turn == false), both SendPrompt and
        // SendSubagentMessage atomically fail without dead-queueing into st.queued.
        child_live.finish_turn();
        child_live.state.lock().unwrap().queued.clear();
        assert!(!child_live.is_running_turn());

        let err1 = mgr
            .handle_client_message(
                &child.id,
                HarnessClientMessage::SendPrompt {
                    text: "too late".into(),
                    attachments: Vec::new(),
                    mode: PromptQueueMode::Steer,
                },
            )
            .await;
        assert!(matches!(err1, Err(AgentError::Invalid(_))));

        let err2 = mgr
            .handle_client_message(
                &parent.id,
                HarnessClientMessage::SendSubagentMessage {
                    subagent_id: child.id.clone(),
                    text: "too late".into(),
                },
            )
            .await;
        assert!(matches!(err2, Err(AgentError::Invalid(_))));
        assert!(
            child_live.state.lock().unwrap().queued.is_empty(),
            "rejected steer must never dead-queue onto an idle managed child"
        );
    }

    #[tokio::test]
    async fn managed_child_try_deliver_rejects_idle_and_leftovers_drain() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();

        let mut child = make_session(&project.id, &work, PermissionMode::AutoEdit);
        child.agent = "subagent:coder".into();
        child.status = SessionStatus::Working;
        child.parent_session_id = Some(parent.id.clone());
        store.insert_session(&child).unwrap();
        let child_live = Arc::new(LiveHarnessSession::new_managed_child(
            &store,
            &child,
            work.clone(),
            CancellationToken::new(),
            Arc::new(ApprovalGate::new()),
        ));
        mgr.sessions
            .write()
            .unwrap()
            .insert(child.id.clone(), child_live.clone());

        // While running, depth-2 Subagent notice and a user steer both land in child's steer queue.
        assert!(
            child_live
                .try_deliver_system_notification("depth-2 notice A".into(), PromptSource::Subagent)
                .is_ok()
        );
        child_live
            .steer_running_only("late user steer".into(), Vec::new())
            .unwrap();
        assert!(
            child_live
                .try_deliver_system_notification("depth-2 notice B".into(), PromptSource::Subagent)
                .is_ok()
        );

        // finish_turn moves unconsumed steers into child_live.state.queued.
        child_live.finish_turn();
        assert!(!child_live.is_running_turn());

        // After finish_turn, try_deliver_system_notification atomically rejects and returns Err(text)
        // without pushing into the dead child's queue.
        let rejected = child_live
            .try_deliver_system_notification("too late notice".into(), PromptSource::Subagent);
        assert_eq!(rejected, Err("too late notice".to_string()));

        // take_leftover_subagent_notices drains ONLY PromptSource::Subagent entries in FIFO order,
        // leaving non-Subagent entries intact.
        let drained = child_live.take_leftover_subagent_notices();
        assert_eq!(
            drained,
            vec![
                "depth-2 notice A".to_string(),
                "depth-2 notice B".to_string()
            ]
        );
        {
            let st = child_live.state.lock().unwrap();
            assert_eq!(st.queued.len(), 1);
            assert_eq!(st.queued[0].source, PromptSource::User);
            assert_eq!(st.queued[0].text, "late user steer");
        }

        // Escalating via deliver_background_subagent_notice starting at the finished child
        // walks up to the live parent session and delivers there.
        mgr.deliver_background_subagent_notice(child_live.clone(), "escalated depth-2".into());
        {
            let st = parent_live.state.lock().unwrap();
            assert!(
                st.queued
                    .iter()
                    .any(|q| q.source == PromptSource::Subagent && q.text == "escalated depth-2"),
                "expected escalated notice to land in parent session queue"
            );
        }
    }

    #[tokio::test]
    async fn tail_acp_subagent_transcript_streams_tools_tokens_and_completes() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        parent.engine_kind = EngineKind::Runtime;
        parent.provider_id = Some("antigravity".into());
        parent.model_id = Some("gemini-3.1-pro".into());
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();
        let mut parent_rx = parent_live.subscribe();

        let transcript_dir = tempfile::tempdir().unwrap();
        let transcript_path = transcript_dir.path().join("transcript.jsonl");
        let launch_ts = blirp_core::now_ms().saturating_sub(2_500);

        let (cb, router_task) = mgr.spawn_external_subagent_router(parent_live.clone());
        cb(crate::runtimes::ExternalSubagentAction::Start {
            call_id: "call_agy_tail_1".into(),
            description: "Inspect ACP subagent".into(),
            agent_type: "research".into(),
            prompt: "Inspect src/main.rs".into(),
            model_id: None,
            started_at: Some(launch_ts),
        });
        cb(crate::runtimes::ExternalSubagentAction::AttachTranscript {
            call_id: "call_agy_tail_1".into(),
            source: crate::runtimes::ExternalSubagentTranscriptSource::Direct(
                transcript_path.clone(),
            ),
        });
        // Fix #1: counter must increment synchronously inside the callback before
        // the async router task even polls `rx.recv()`.
        assert_eq!(
            parent_live
                .active_attached_subagents
                .load(Ordering::Acquire),
            1
        );
        // Dropping the router callback simulates the parent turn finishing immediately
        // after invoke_subagent launched: the detached tailer must NOT be cancelled.
        drop(cb);
        router_task.await.unwrap();

        // Write chunk 1: planner step with thinking, tokens, and read_file tool call + GENERIC result.
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&transcript_path).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "status": "RUNNING",
                    "thinking": "Reading src/main.rs first",
                    "input_tokens": 1200,
                    "output_tokens": 150,
                    "cache_read_tokens": 300,
                    "tool_calls": [{
                        "name": "read_file",
                        "args": {
                            "Path": "\"src/main.rs\""
                        }
                    }]
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": "fn main() { println!(\"hello\"); }"
                })
            )
            .unwrap();
            f.flush().unwrap();
        }

        // Wait for live Working progress update with tool_uses=1 and tokens_used=1650.
        let working_ev = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let seq_ev = parent_rx.recv().await.unwrap();
                if let HarnessEvent::SubagentSpawned {
                    status: SessionStatus::Working,
                    call_id: Some(ref cid),
                    tokens_used: Some(tok),
                    tool_uses: Some(uses),
                    started_at: Some(st),
                    ..
                } = seq_ev.event
                    && cid == "call_agy_tail_1"
                    && uses >= 1
                    && tok >= 1650
                {
                    assert_eq!(st, launch_ts);
                    break seq_ev.event;
                }
            }
        })
        .await
        .expect("expected live Working progress update from transcript tailer");
        assert!(matches!(
            working_ev,
            HarnessEvent::SubagentSpawned {
                tokens_used: Some(1650),
                tool_uses: Some(1),
                ..
            }
        ));

        // Write chunk 2: send_message tool call + GENERIC ack + final DONE planner response.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript_path)
                .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "status": "RUNNING",
                    "input_tokens": 400,
                    "output_tokens": 100,
                    "cache_read_tokens": 200,
                    "tool_calls": [{
                        "name": "send_message",
                        "args": {
                            "Recipient": "\"parent\"",
                            "Message": "\"Audit finished: main.rs looks clean.\""
                        }
                    }]
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": "Message sent to parent"
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "Done"
                })
            )
            .unwrap();
            f.flush().unwrap();
        }

        // Wait for terminal Completed SubagentSpawned event.
        let completed_ev = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let seq_ev = parent_rx.recv().await.unwrap();
                if let HarnessEvent::SubagentSpawned {
                    status: SessionStatus::Completed,
                    call_id: Some(ref cid),
                    ..
                } = seq_ev.event
                    && cid == "call_agy_tail_1"
                {
                    break seq_ev.event;
                }
            }
        })
        .await
        .expect("expected terminal Completed SubagentSpawned event");

        let child_id = match completed_ev {
            HarnessEvent::SubagentSpawned {
                child_session_id,
                status: SessionStatus::Completed,
                tokens_used: Some(total_tokens),
                tool_uses: Some(total_tools),
                summary: Some(summary),
                started_at: Some(st),
                ended_at: Some(et),
                ..
            } => {
                assert_eq!(total_tokens, 2350);
                assert_eq!(total_tools, 2);
                assert_eq!(summary, "Audit finished: main.rs looks clean.");
                assert_eq!(st, launch_ts);
                assert!(et > st, "expected positive duration: {et} > {st}");
                child_session_id
            }
            other => panic!("unexpected completed event: {other:?}"),
        };

        let child = store.get_session(&child_id).unwrap().unwrap();
        assert_eq!(child.status, SessionStatus::Completed);
        assert_eq!(child.started_at, launch_ts);
        assert!(child.ended_at.is_some());
        assert_eq!(child.tokens_in, 1600);
        assert_eq!(child.tokens_out, 250);
        assert_eq!(child.cache_read_tokens, 500);
        assert_eq!(
            child.summary.as_ref().and_then(serde_json::Value::as_str),
            Some("Audit finished: main.rs looks clean.")
        );
        assert!(mgr.get_live(&child_id).is_none());

        let child_events = store.list_harness_events(&child_id).unwrap();
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::ThinkingDelta { text, .. } if text == "Reading src/main.rs first"
        )));
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::ToolCallStarted {
                name,
                category: ToolCategory::Read,
                input_preview,
                ..
            } if name == "Read"
                && input_preview.get("file_path").and_then(serde_json::Value::as_str)
                    == Some("src/main.rs")
        )));
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::ToolOutputDelta { chunk, .. } if chunk.contains("fn main()")
        )));
        assert!(
            child_events
                .iter()
                .any(|e| matches!(&e.event, HarnessEvent::ToolCallFinished { ok: true, .. }))
        );
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::TextDelta { text, .. } if text == "Audit finished: main.rs looks clean."
        )));
        assert!(child_events.iter().any(|e| matches!(
            &e.event,
            HarnessEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
                ..
            }
        )));

        // Wait briefly for the tailer task to drop its AttachedSubagentGuard after emitting.
        tokio::time::timeout(Duration::from_secs(2), async {
            while parent_live
                .active_attached_subagents
                .load(Ordering::Acquire)
                != 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("expected active_attached_subagents counter to return to 0 after completion");
    }

    #[tokio::test]
    async fn tail_acp_subagent_transcript_handles_failed_and_cancelled_statuses() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        parent.engine_kind = EngineKind::Runtime;
        parent.provider_id = Some("antigravity".into());
        parent.model_id = Some("gemini-3.1-pro".into());
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();
        let mut parent_rx = parent_live.subscribe();

        let transcript_dir = tempfile::tempdir().unwrap();
        let failed_path = transcript_dir.path().join("failed.jsonl");
        let cancelled_path = transcript_dir.path().join("cancelled.jsonl");
        std::fs::write(
            &failed_path,
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "status": "FAILED",
                    "content": "Upstream model error"
                })
            ),
        )
        .unwrap();
        std::fs::write(
            &cancelled_path,
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "status": "CANCELLED"
                })
            ),
        )
        .unwrap();

        let (cb, router_task) = mgr.spawn_external_subagent_router(parent_live.clone());
        cb(crate::runtimes::ExternalSubagentAction::Start {
            call_id: "call_failed".into(),
            description: "Failing child".into(),
            agent_type: "research".into(),
            prompt: "Run".into(),
            model_id: None,
            started_at: Some(blirp_core::now_ms()),
        });
        cb(crate::runtimes::ExternalSubagentAction::AttachTranscript {
            call_id: "call_failed".into(),
            source: crate::runtimes::ExternalSubagentTranscriptSource::Direct(failed_path),
        });
        cb(crate::runtimes::ExternalSubagentAction::Start {
            call_id: "call_cancelled".into(),
            description: "Cancelled child".into(),
            agent_type: "research".into(),
            prompt: "Run".into(),
            model_id: None,
            started_at: Some(blirp_core::now_ms()),
        });
        cb(crate::runtimes::ExternalSubagentAction::AttachTranscript {
            call_id: "call_cancelled".into(),
            source: crate::runtimes::ExternalSubagentTranscriptSource::Direct(cancelled_path),
        });
        assert_eq!(
            parent_live
                .active_attached_subagents
                .load(Ordering::Acquire),
            2
        );
        drop(cb);
        router_task.await.unwrap();

        let mut saw_failed = false;
        let mut saw_cancelled = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !(saw_failed && saw_cancelled) {
                let seq_ev = parent_rx.recv().await.unwrap();
                if let HarnessEvent::SubagentSpawned {
                    status,
                    call_id: Some(ref cid),
                    summary,
                    ..
                } = seq_ev.event
                {
                    if cid == "call_failed" && status == SessionStatus::Failed {
                        assert_eq!(summary.as_deref(), Some("Upstream model error"));
                        saw_failed = true;
                    } else if cid == "call_cancelled" && status == SessionStatus::Detached {
                        saw_cancelled = true;
                    }
                }
            }
        })
        .await
        .expect("expected Failed and Detached terminal SubagentSpawned events");

        tokio::time::timeout(Duration::from_secs(2), async {
            while parent_live
                .active_attached_subagents
                .load(Ordering::Acquire)
                != 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("expected active_attached_subagents counter to return to 0");
    }

    #[tokio::test]
    async fn parent_discovery_claims_parallel_subagent_transcripts_by_prompt_and_completes() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        parent.engine_kind = EngineKind::Runtime;
        parent.provider_id = Some("antigravity".into());
        parent.model_id = Some("gemini-3.1-pro".into());
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();
        let mut parent_rx = parent_live.subscribe();

        let root = tempfile::tempdir().unwrap();
        let parent_transcript = root.path().join("parent_transcript.jsonl");
        let dir_old = root.path().join("child_old");
        let dir_a = root.path().join("child_a");
        let dir_b = root.path().join("child_b");
        std::fs::create_dir_all(&dir_old).unwrap();
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let path_old = dir_old.join("transcript.jsonl");
        let path_a = dir_a.join("transcript.jsonl");
        let path_b = dir_b.join("transcript.jsonl");

        let to_file_uri = |p: &Path| -> String {
            let s = p.to_string_lossy().replace('\\', "/").replace(' ', "%20");
            if s.starts_with('/') {
                format!("file://{s}")
            } else {
                format!("file:///{s}")
            }
        };

        // Pre-existing turn line before `start_offset` must be ignored.
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&parent_transcript).unwrap();
            let old_inner = serde_json::json!({
                "conversationId": "conv-old",
                "logAbsoluteUri": to_file_uri(&path_old),
            });
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": format!("Created the following subagent: {old_inner}")
                })
            )
            .unwrap();
            f.flush().unwrap();
        }
        let start_offset = std::fs::metadata(&parent_transcript).unwrap().len();

        let prompt_a = "Inspect crates/blirp-agent/src/runtimes/acp.rs\n  for   parser bugs";
        let prompt_b = "Audit crates/blirp-agent/src/engine/mod.rs for session cleanup";

        // Write both child transcripts with distinct L0 prompts, tools, tokens, and summaries.
        {
            use std::io::Write;
            let mut fa = std::fs::File::create(&path_a).unwrap();
            writeln!(
                fa,
                "{}",
                serde_json::json!({
                    "type": "USER_INPUT",
                    "content": "Context:\nInspect crates/blirp-agent/src/runtimes/acp.rs for parser bugs\nPlease report back."
                })
            )
            .unwrap();
            writeln!(
                fa,
                "{}",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "status": "RUNNING",
                    "input_tokens": 500,
                    "output_tokens": 100,
                    "cache_read_tokens": 50,
                    "tool_calls": [{
                        "name": "read_file",
                        "args": { "Path": "\"crates/blirp-agent/src/runtimes/acp.rs\"" }
                    }]
                })
            )
            .unwrap();
            writeln!(
                fa,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": "acp.rs contents"
                })
            )
            .unwrap();
            writeln!(
                fa,
                "{}",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "status": "RUNNING",
                    "input_tokens": 200,
                    "output_tokens": 50,
                    "tool_calls": [{
                        "name": "send_message",
                        "args": {
                            "Recipient": "\"parent\"",
                            "Message": "\"Result A: acp.rs parser verified.\""
                        }
                    }]
                })
            )
            .unwrap();
            writeln!(
                fa,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": "Message sent to parent"
                })
            )
            .unwrap();
            writeln!(
                fa,
                "{}",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "Done"
                })
            )
            .unwrap();
            fa.flush().unwrap();

            let mut fb = std::fs::File::create(&path_b).unwrap();
            writeln!(
                fb,
                "{}",
                serde_json::json!({
                    "type": "USER_INPUT",
                    "content": "Audit crates/blirp-agent/src/engine/mod.rs for session cleanup"
                })
            )
            .unwrap();
            writeln!(
                fb,
                "{}",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "status": "RUNNING",
                    "input_tokens": 1100,
                    "output_tokens": 200,
                    "tool_calls": [{
                        "name": "send_message",
                        "args": {
                            "Recipient": "\"parent\"",
                            "Message": "\"Result B: engine cleanup verified.\""
                        }
                    }]
                })
            )
            .unwrap();
            writeln!(
                fb,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": "Message sent to parent"
                })
            )
            .unwrap();
            writeln!(
                fb,
                "{}",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "Done"
                })
            )
            .unwrap();
            fb.flush().unwrap();
        }

        // Launch both subagents concurrently via ParentDiscovery before parent transcript flushes.
        let (cb, router_task) = mgr.spawn_external_subagent_router(parent_live.clone());
        cb(crate::runtimes::ExternalSubagentAction::Start {
            call_id: "call_par_a".into(),
            description: "Agent A".into(),
            agent_type: "research".into(),
            prompt: prompt_a.into(),
            model_id: None,
            started_at: Some(blirp_core::now_ms()),
        });
        cb(crate::runtimes::ExternalSubagentAction::AttachTranscript {
            call_id: "call_par_a".into(),
            source: crate::runtimes::ExternalSubagentTranscriptSource::ParentDiscovery {
                parent_transcript_path: parent_transcript.clone(),
                start_offset,
                prompt_hint: prompt_a.into(),
            },
        });
        cb(crate::runtimes::ExternalSubagentAction::Start {
            call_id: "call_par_b".into(),
            description: "Agent B".into(),
            agent_type: "research".into(),
            prompt: prompt_b.into(),
            model_id: None,
            started_at: Some(blirp_core::now_ms()),
        });
        cb(crate::runtimes::ExternalSubagentAction::AttachTranscript {
            call_id: "call_par_b".into(),
            source: crate::runtimes::ExternalSubagentTranscriptSource::ParentDiscovery {
                parent_transcript_path: parent_transcript.clone(),
                start_offset,
                prompt_hint: prompt_b.into(),
            },
        });
        assert_eq!(
            parent_live
                .active_attached_subagents
                .load(Ordering::Acquire),
            2
        );
        drop(cb);
        router_task.await.unwrap();

        // Append BOTH subagents to `parent_transcript.jsonl` in REVERSE order (`child_b` first,
        // then `child_a`) to prove L0 prompt matching claims the right transcript rather than FIFO.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&parent_transcript)
                .unwrap();
            let inner_b = serde_json::json!({
                "conversationId": "conv-b",
                "logAbsoluteUri": to_file_uri(&path_b),
            });
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": format!("Created the following subagent: {inner_b}")
                })
            )
            .unwrap();
            let inner_a = serde_json::json!({
                "conversationId": "conv-a",
                "logAbsoluteUri": to_file_uri(&path_a),
            });
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": format!("Created the following subagent: {inner_a}")
                })
            )
            .unwrap();
            f.flush().unwrap();
        }

        struct DoneSubagent {
            child_id: String,
            summary: Option<String>,
            tokens_used: Option<i64>,
            tool_uses: Option<u32>,
        }
        let mut done_a: Option<DoneSubagent> = None;
        let mut done_b: Option<DoneSubagent> = None;
        tokio::time::timeout(Duration::from_secs(5), async {
            while done_a.is_none() || done_b.is_none() {
                let seq_ev = parent_rx.recv().await.unwrap();
                if let HarnessEvent::SubagentSpawned {
                    child_session_id,
                    status: SessionStatus::Completed,
                    call_id: Some(ref cid),
                    summary,
                    tokens_used,
                    tool_uses,
                    ..
                } = seq_ev.event
                {
                    let info = DoneSubagent {
                        child_id: child_session_id,
                        summary,
                        tokens_used,
                        tool_uses,
                    };
                    if cid == "call_par_a" {
                        done_a = Some(info);
                    } else if cid == "call_par_b" {
                        done_b = Some(info);
                    }
                }
            }
        })
        .await
        .expect("expected both parallel subagents to discover, tail, and complete");

        let done_a = done_a.unwrap();
        let done_b = done_b.unwrap();
        assert_ne!(done_a.child_id, done_b.child_id);
        assert_eq!(
            done_a.summary.as_deref(),
            Some("Result A: acp.rs parser verified.")
        );
        assert_eq!(done_a.tokens_used, Some(900));
        assert_eq!(done_a.tool_uses, Some(2));
        assert_eq!(
            done_b.summary.as_deref(),
            Some("Result B: engine cleanup verified.")
        );
        assert_eq!(done_b.tokens_used, Some(1300));
        assert_eq!(done_b.tool_uses, Some(1));

        let claimed_count = parent_live
            .claimed_agy_transcripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        assert_eq!(claimed_count, 2);

        tokio::time::timeout(Duration::from_secs(2), async {
            while parent_live
                .active_attached_subagents
                .load(Ordering::Acquire)
                != 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("expected active_attached_subagents counter to return to 0");
    }

    #[tokio::test]
    async fn parent_discovery_ignores_non_subagent_uris_and_scans_tail_past_2mib() {
        use std::io::Write;

        let root = tempfile::tempdir().unwrap();
        let parent_transcript = root.path().join("parent_transcript.jsonl");
        let fake_dir = root.path().join("fake_child");
        let real_dir = root.path().join("real_child");
        std::fs::create_dir_all(&fake_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let fake_path = fake_dir.join("transcript.jsonl");
        let real_path = real_dir.join("transcript.jsonl");

        let to_file_uri = |p: &Path| -> String {
            let s = p.to_string_lossy().replace('\\', "/").replace(' ', "%20");
            if s.starts_with('/') {
                format!("file://{s}")
            } else {
                format!("file:///{s}")
            }
        };

        let prompt = "Inspect tail window discovery behavior";
        {
            let mut f_fake = std::fs::File::create(&fake_path).unwrap();
            writeln!(
                f_fake,
                "{}",
                serde_json::json!({
                    "type": "USER_INPUT",
                    "content": prompt
                })
            )
            .unwrap();
            f_fake.flush().unwrap();

            let mut f_real = std::fs::File::create(&real_path).unwrap();
            writeln!(
                f_real,
                "{}",
                serde_json::json!({
                    "type": "USER_INPUT",
                    "content": prompt
                })
            )
            .unwrap();
            f_real.flush().unwrap();
        }

        {
            let mut f = std::fs::File::create(&parent_transcript).unwrap();
            let fake_uri = to_file_uri(&fake_path);

            // Non-subagent lines before filler.
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "USER_INPUT",
                    "content": format!("Here is a fake logAbsoluteUri: {{\"conversationId\":\"fake-1\",\"logAbsoluteUri\":\"{fake_uri}\"}}")
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "content": format!("Created the following subagent: {{\"conversationId\":\"fake-2\",\"logAbsoluteUri\":\"{fake_uri}\"}}")
                })
            )
            .unwrap();

            // >2 MiB of filler GENERIC lines without a subagent envelope.
            let filler_payload = "x".repeat(4000);
            let filler_line = serde_json::json!({
                "type": "GENERIC",
                "content": filler_payload
            })
            .to_string();
            let mut written: usize = 0;
            while written < 2 * 1024 * 1024 + 64 * 1024 {
                writeln!(f, "{filler_line}").unwrap();
                written += filler_line.len() + 1;
            }

            // Also place fake non-subagent lines inside the 2 MiB tail window to prove
            // the parser actively ignores them even when scanned.
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "USER_INPUT",
                    "content": format!("Created the following subagent: {{\"conversationId\":\"fake-3\",\"logAbsoluteUri\":\"{fake_uri}\"}}")
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "PLANNER_RESPONSE",
                    "content": format!("Created the following subagent: {{\"conversationId\":\"fake-4\",\"logAbsoluteUri\":\"{fake_uri}\"}}")
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": format!("Unrelated logAbsoluteUri without envelope: {fake_uri}")
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": format!(
                        "Created the following subagent: {}",
                        serde_json::json!({
                            "conversationId": "self-ref",
                            "logAbsoluteUri": to_file_uri(&parent_transcript),
                        })
                    )
                })
            )
            .unwrap();

            // Real subagent entry past 2 MiB.
            let real_inner = serde_json::json!({
                "conversationId": "conv-real",
                "logAbsoluteUri": to_file_uri(&real_path),
            });
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": format!("Created the following subagent: {real_inner}")
                })
            )
            .unwrap();
            f.flush().unwrap();
        }

        assert!(
            std::fs::metadata(&parent_transcript).unwrap().len() > 2 * 1024 * 1024,
            "parent transcript must exceed 2 MiB"
        );

        let claimed = Arc::new(Mutex::new(HashSet::new()));
        let cancel = CancellationToken::new();
        let found =
            discover_agy_subagent_transcript(&parent_transcript, 0, prompt, &claimed, &cancel)
                .await;
        assert_eq!(found.as_deref(), Some(real_path.as_path()));
        let guard = claimed.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(guard.contains(&real_path));
        assert!(!guard.contains(&fake_path));
        assert!(!guard.contains(&parent_transcript));
    }

    #[tokio::test]
    async fn parent_discovery_does_not_steal_mismatched_sibling_after_single_fallback_window() {
        use std::io::Write;

        let root = tempfile::tempdir().unwrap();
        let parent_transcript = root.path().join("parent_transcript.jsonl");
        let dir_a = root.path().join("child_a");
        let dir_b = root.path().join("child_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let path_a = dir_a.join("transcript.jsonl");
        let path_b = dir_b.join("transcript.jsonl");

        let to_file_uri = |p: &Path| -> String {
            let s = p.to_string_lossy().replace('\\', "/").replace(' ', "%20");
            if s.starts_with('/') {
                format!("file://{s}")
            } else {
                format!("file:///{s}")
            }
        };

        let prompt_a = "Subagent A prompt: check Cargo.toml dependencies";
        let prompt_b = "Subagent B prompt: inspect websocket reconnection";

        // Write sibling B's child transcript and parent entry immediately.
        {
            let mut fb = std::fs::File::create(&path_b).unwrap();
            writeln!(
                fb,
                "{}",
                serde_json::json!({
                    "type": "USER_INPUT",
                    "content": prompt_b
                })
            )
            .unwrap();
            fb.flush().unwrap();

            let mut fp = std::fs::File::create(&parent_transcript).unwrap();
            let inner_b = serde_json::json!({
                "conversationId": "conv-b",
                "logAbsoluteUri": to_file_uri(&path_b),
            });
            writeln!(
                fp,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": format!("Created the following subagent: {inner_b}")
                })
            )
            .unwrap();
            fp.flush().unwrap();
        }

        let claimed = Arc::new(Mutex::new(HashSet::new()));
        let cancel = CancellationToken::new();

        let parent_clone = parent_transcript.clone();
        let claimed_clone = claimed.clone();
        let cancel_clone = cancel.clone();
        let discovery_a = tokio::spawn(async move {
            discover_agy_subagent_transcript(
                &parent_clone,
                0,
                prompt_a,
                &claimed_clone,
                &cancel_clone,
            )
            .await
        });

        // Wait past SINGLE_FALLBACK_AFTER (800ms) while only sibling B exists.
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert!(
            !discovery_a.is_finished(),
            "caller A must not steal mismatched sibling B after SINGLE_FALLBACK_AFTER"
        );
        assert!(
            !claimed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&path_b)
        );

        // Now write A's child transcript and append A's entry to the parent log.
        {
            let mut fa = std::fs::File::create(&path_a).unwrap();
            writeln!(
                fa,
                "{}",
                serde_json::json!({
                    "type": "USER_INPUT",
                    "content": prompt_a
                })
            )
            .unwrap();
            fa.flush().unwrap();

            let mut fp = std::fs::OpenOptions::new()
                .append(true)
                .open(&parent_transcript)
                .unwrap();
            let inner_a = serde_json::json!({
                "conversationId": "conv-a",
                "logAbsoluteUri": to_file_uri(&path_a),
            });
            writeln!(
                fp,
                "{}",
                serde_json::json!({
                    "type": "GENERIC",
                    "content": format!("Created the following subagent: {inner_a}")
                })
            )
            .unwrap();
            fp.flush().unwrap();
        }

        let found_a = tokio::time::timeout(Duration::from_secs(3), discovery_a)
            .await
            .expect("discovery A timed out")
            .unwrap();
        assert_eq!(found_a.as_deref(), Some(path_a.as_path()));
        let guard = claimed.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(guard.contains(&path_a));
        assert!(!guard.contains(&path_b));
    }

    #[tokio::test]
    async fn parent_discovery_cancellation_returns_detached_and_clears_counter() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut parent = make_session(&project.id, &work, PermissionMode::AutoEdit);
        parent.engine_kind = EngineKind::Runtime;
        parent.provider_id = Some("antigravity".into());
        parent.model_id = Some("gemini-3.1-pro".into());
        store.insert_session(&parent).unwrap();
        let parent_live = mgr.ensure_live_session(&parent.id).unwrap();
        let mut parent_rx = parent_live.subscribe();

        let root = tempfile::tempdir().unwrap();
        let missing_parent_transcript = root.path().join("nonexistent_parent.jsonl");

        let (cb, router_task) = mgr.spawn_external_subagent_router(parent_live.clone());
        cb(crate::runtimes::ExternalSubagentAction::Start {
            call_id: "call_cancel_1".into(),
            description: "Cancelled agent".into(),
            agent_type: "research".into(),
            prompt: "Never arrives".into(),
            model_id: None,
            started_at: Some(blirp_core::now_ms()),
        });
        cb(crate::runtimes::ExternalSubagentAction::AttachTranscript {
            call_id: "call_cancel_1".into(),
            source: crate::runtimes::ExternalSubagentTranscriptSource::ParentDiscovery {
                parent_transcript_path: missing_parent_transcript,
                start_offset: 0,
                prompt_hint: "Never arrives".into(),
            },
        });
        assert_eq!(
            parent_live
                .active_attached_subagents
                .load(Ordering::Acquire),
            1
        );
        drop(cb);
        router_task.await.unwrap();

        parent_live.session_cancel.cancel();

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let seq_ev = parent_rx.recv().await.unwrap();
                if let HarnessEvent::SubagentSpawned {
                    status: SessionStatus::Detached,
                    call_id: Some(ref cid),
                    ..
                } = seq_ev.event
                    && cid == "call_cancel_1"
                {
                    break;
                }
            }
        })
        .await
        .expect("expected SubagentSpawned with SessionStatus::Detached after cancellation");

        tokio::time::timeout(Duration::from_secs(2), async {
            while parent_live
                .active_attached_subagents
                .load(Ordering::Acquire)
                != 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("expected active_attached_subagents counter to return to 0");
    }

    #[test]
    fn runtime_system_prompt_interactive_questions_respects_flags() {
        let (_dir, paths, store, work, _mgr) = make_manager();
        let cfg = Config::default();

        // Both flags false -> Interactive Questions omitted
        let none_prompt = build_runtime_system_prompt(
            &store,
            &cfg,
            "s1",
            "p1",
            &work,
            paths.home(),
            false,
            None,
            false,
            false,
            false,
        );
        assert!(
            !none_prompt
                .as_deref()
                .unwrap_or_default()
                .contains("Interactive Questions"),
            "expected Interactive Questions to be omitted when both flags are false"
        );

        // ask_user_mcp == true -> includes blirp MCP `ask_user`
        let mcp_prompt = build_runtime_system_prompt(
            &store,
            &cfg,
            "s1",
            "p1",
            &work,
            paths.home(),
            false,
            None,
            false,
            true,
            false,
        )
        .expect("expected prompt when ask_user_mcp is true");
        assert!(
            mcp_prompt.contains("blirp MCP `ask_user`"),
            "expected blirp MCP `ask_user` section in prompt: {mcp_prompt}"
        );
        assert!(!mcp_prompt.contains("AskUserQuestion"));

        // ask_user_native == true -> includes AskUserQuestion
        let native_prompt = build_runtime_system_prompt(
            &store,
            &cfg,
            "s1",
            "p1",
            &work,
            paths.home(),
            false,
            None,
            false,
            false,
            true,
        )
        .expect("expected prompt when ask_user_native is true");
        assert!(
            native_prompt.contains("AskUserQuestion"),
            "expected AskUserQuestion section in prompt: {native_prompt}"
        );
        assert!(!native_prompt.contains("blirp MCP `ask_user`"));
    }

    #[tokio::test]
    async fn runtime_ask_user_executor_enforces_deny_rules() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::Ask);
        store.insert_session(&session).unwrap();
        let live = Arc::new(LiveHarnessSession::new(
            &store,
            &session,
            work.clone(),
            false,
            None,
        ));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        for deny_rules in [
            vec!["tool:ask_user".to_string()],
            vec!["mcp:blirp__ask_user".to_string()],
        ] {
            let exec = mgr.make_runtime_ask_user_executor(
                live.clone(),
                tx.clone(),
                cancel.clone(),
                deny_rules.clone(),
            );
            let err = (exec)(serde_json::json!({
                "question": "Pick one?",
                "options": ["A", "B"]
            }))
            .await
            .unwrap_err();
            assert!(
                err.contains("deny_rules"),
                "expected deny_rules error for {deny_rules:?}, got: {err}"
            );
            assert!(
                live.gate.pending_approvals().is_empty(),
                "denied ask_user must not register anything on live.gate"
            );
            assert!(
                rx.try_recv().is_err(),
                "denied ask_user must not emit any HarnessEvent"
            );
        }
    }

    #[tokio::test]
    async fn runtime_code_mode_executor_enforces_deny_rules_and_filters_specs() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let session = make_session(&project.id, &work, PermissionMode::Ask);
        store.insert_session(&session).unwrap();
        let live = Arc::new(LiveHarnessSession::new(
            &store,
            &session,
            work.clone(),
            false,
            None,
        ));
        let (tx, _rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        // (a) deny_rules targeting tool:code_exec / mcp:blirp__code_exec / mcp:* reject immediately
        for deny_rules in [
            vec!["tool:code_exec".to_string()],
            vec!["mcp:blirp__code_exec".to_string()],
            vec!["mcp:*".to_string()],
        ] {
            let mut cfg = Config::default();
            cfg.harness.deny_rules = deny_rules.clone();
            let exec = mgr.make_runtime_code_mode_executor(
                live.clone(),
                &cfg,
                "turn-deny".into(),
                0,
                PermissionMode::Ask,
                tx.clone(),
                cancel.clone(),
                None,
                None,
            );
            let err = (exec)("1 + 1".into(), None, Some(5_000)).await.unwrap_err();
            assert!(
                err.contains("deny_rules"),
                "expected deny_rules error for {deny_rules:?}, got: {err}"
            );
        }

        // (b) searchTools() respects allowed_tools and drops spawn_agent when subagent_spawner is None
        let cfg = Config::default();
        let restricted_exec = mgr.make_runtime_code_mode_executor(
            live.clone(),
            &cfg,
            "turn-filter".into(),
            1,
            PermissionMode::Ask,
            tx.clone(),
            cancel.clone(),
            None,
            Some(vec!["read_file".into(), "grep".into()]),
        );
        let out = (restricted_exec)(
            r#"(await searchTools("", 50)).map(t => t.name)"#.into(),
            Some("List visible tools".into()),
            Some(15_000),
        )
        .await;
        match out {
            Ok(text) => {
                let names: Vec<String> = serde_json::from_str(&text).unwrap_or_else(|e| {
                    panic!("expected JSON array of tool names, got `{text}`: {e}")
                });
                assert!(
                    names.iter().any(|n| n == "read_file"),
                    "expected read_file in searchTools output: {names:?}"
                );
                assert!(
                    names.iter().any(|n| n == "grep"),
                    "expected grep in searchTools output: {names:?}"
                );
                for forbidden in [
                    "edit_file",
                    "write_file",
                    "run_shell",
                    "spawn_agent",
                    "spawn_subagent",
                    "ask_user",
                ] {
                    assert!(
                        !names.iter().any(|n| n == forbidden),
                        "expected `{forbidden}` to be filtered out, got: {names:?}"
                    );
                }

                // Also verify subagent_spawner = None drops spawn_agent even when allowed_tools is None
                let no_spawner_exec = mgr.make_runtime_code_mode_executor(
                    live.clone(),
                    &cfg,
                    "turn-nospawner".into(),
                    2,
                    PermissionMode::Ask,
                    tx.clone(),
                    cancel.clone(),
                    None,
                    None,
                );
                let out_all = (no_spawner_exec)(
                    r#"(await searchTools("", 100)).map(t => t.name)"#.into(),
                    Some("List tools without spawner".into()),
                    Some(15_000),
                )
                .await
                .expect("expected searchTools without spawner to succeed");
                let all_names: Vec<String> = serde_json::from_str(&out_all).unwrap();
                assert!(
                    !all_names
                        .iter()
                        .any(|n| n == "spawn_agent" || n == "spawn_subagent"),
                    "expected spawn_agent/spawn_subagent to be omitted when subagent_spawner is None: {all_names:?}"
                );
            }
            Err(err) if err.contains("requires Node.js") => {
                // Skip JS eval portion only if neither node nor bun is installed on PATH.
            }
            Err(err) => panic!("unexpected code_exec error: {err}"),
        }

        live.code_mode_runtime.reset().await;
    }

    #[tokio::test]
    async fn subagent_inherits_parent_code_mode_flag() {
        let (_dir, _paths, store, work, mgr) = make_manager();
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let mut session = make_session(&project.id, &work, PermissionMode::Ask);
        session.code_mode = true;
        store.insert_session(&session).unwrap();

        let live = mgr.ensure_live_session(&session.id).unwrap();
        assert!(live.state.lock().unwrap().code_mode);

        // 1. Parent with code_mode == true -> spawned child inherits code_mode == true
        //    and ManagedChildGuard cleans up the live child entry after exit.
        let cancel_on = CancellationToken::new();
        cancel_on.cancel();
        let spawner_on =
            mgr.make_subagent_spawner(live.clone(), "anthropic", "claude-sonnet-4-6", cancel_on, 0);
        let res_on = (spawner_on)(SubagentRequest {
            description: "Code mode child".into(),
            agent_type: "research".into(),
            prompt: "inspect repo".into(),
            provider_id: Some("anthropic".into()),
            model_id: Some("claude-sonnet-4-6".into()),
            isolated_worktree: false,
            run_in_background: false,
            permission_mode: None,
            call_id: "call-cm-on".into(),
        })
        .await;
        assert_eq!(res_on.unwrap(), "Subagent was stopped by user.");
        let child_on_id = live.state.lock().unwrap().subagent_ids[0].clone();
        let child_on_sess = store.get_session(&child_on_id).unwrap().unwrap();
        assert!(
            child_on_sess.code_mode,
            "expected child session to inherit code_mode == true"
        );
        assert!(
            mgr.get_live(&child_on_id).is_none(),
            "expected ManagedChildGuard to remove live child session"
        );
        assert_eq!(live.state.lock().unwrap().active_subagents, 0);

        // 2. Parent with code_mode == false -> spawned child inherits code_mode == false
        live.state.lock().unwrap().code_mode = false;
        let cancel_off = CancellationToken::new();
        cancel_off.cancel();
        let spawner_off = mgr.make_subagent_spawner(
            live.clone(),
            "anthropic",
            "claude-sonnet-4-6",
            cancel_off,
            0,
        );
        let res_off = (spawner_off)(SubagentRequest {
            description: "Standard child".into(),
            agent_type: "research".into(),
            prompt: "inspect repo".into(),
            provider_id: Some("anthropic".into()),
            model_id: Some("claude-sonnet-4-6".into()),
            isolated_worktree: false,
            run_in_background: false,
            permission_mode: None,
            call_id: "call-cm-off".into(),
        })
        .await;
        assert_eq!(res_off.unwrap(), "Subagent was stopped by user.");
        let child_off_id = live.state.lock().unwrap().subagent_ids[1].clone();
        let child_off_sess = store.get_session(&child_off_id).unwrap().unwrap();
        assert!(
            !child_off_sess.code_mode,
            "expected child session to inherit code_mode == false"
        );
        assert!(
            mgr.get_live(&child_off_id).is_none(),
            "expected ManagedChildGuard to remove live child session"
        );
        assert_eq!(live.state.lock().unwrap().active_subagents, 0);

        // 3. ManagedChildGuard resets child's CodeModeRuntime when dropped
        let mut child_guard_sess = make_session(&project.id, &work, PermissionMode::Ask);
        child_guard_sess.parent_session_id = Some(session.id.clone());
        child_guard_sess.code_mode = true;
        store.insert_session(&child_guard_sess).unwrap();
        let child_live = Arc::new(LiveHarnessSession::new_managed_child(
            &store,
            &child_guard_sess,
            work.clone(),
            CancellationToken::new(),
            live.gate.clone(),
        ));
        let child_rt = child_live.code_mode_runtime.clone();
        let cfg = Config::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let exec = mgr.make_runtime_code_mode_executor(
            child_live.clone(),
            &cfg,
            "turn-guard-reset".into(),
            0,
            PermissionMode::Ask,
            tx.clone(),
            CancellationToken::new(),
            None,
            Some(vec!["read_file".into()]),
        );
        let seeded = (exec)(
            "var guardMarker = 99; guardMarker".into(),
            None,
            Some(15_000),
        )
        .await;
        mgr.sessions
            .write()
            .unwrap()
            .insert(child_guard_sess.id.clone(), child_live.clone());
        let child_closed = child_live.subscribe_closed();
        {
            let mut guard = ManagedChildGuard {
                sessions: mgr.sessions.clone(),
                child_id: child_guard_sess.id.clone(),
                completed: false,
                store: store.clone(),
                parent: live.clone(),
                role_label: "research (anthropic/claude-sonnet-4-6)".into(),
                description: "Reset check".into(),
                agent_type: "research".into(),
                model_id: "claude-sonnet-4-6".into(),
                started_at: child_guard_sess.started_at,
                call_id: "call-cm-reset".into(),
                server_events: mgr.server_events.clone(),
            };
            guard.completed = true;
        }
        assert!(*child_closed.borrow());
        assert!(mgr.get_live(&child_guard_sess.id).is_none());

        if seeded.is_ok() {
            // Wait briefly for ManagedChildGuard's spawned `rt.reset().await` task to complete.
            let mut reset_observed = false;
            for _ in 0..40 {
                tokio::time::sleep(Duration::from_millis(25)).await;
                let check_exec = mgr.make_runtime_code_mode_executor(
                    child_live.clone(),
                    &cfg,
                    "turn-guard-check".into(),
                    1,
                    PermissionMode::Ask,
                    tx.clone(),
                    CancellationToken::new(),
                    None,
                    Some(vec!["read_file".into()]),
                );
                if let Ok(val) = (check_exec)("typeof guardMarker".into(), None, Some(10_000)).await
                    && val.trim().trim_matches('"') == "undefined"
                {
                    reset_observed = true;
                    break;
                }
            }
            assert!(
                reset_observed,
                "expected ManagedChildGuard drop to reset child code_mode_runtime"
            );
            child_rt.reset().await;
        }
    }

    #[tokio::test]
    async fn in_place_subagent_update_preserves_distinct_db_rows_and_blocks_late_progress() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("blirp.db")).unwrap());
        let sess = Session {
            id: "parent-coalesce".into(),
            project_id: "proj".into(),
            machine_id: "m1".into(),
            agent: "native".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: dir.path().display().to_string(),
            title: None,
            status: SessionStatus::Working,
            branch: None,
            worktree: None,
            transcript_path: None,
            started_at: 1,
            ended_at: None,
            last_activity_at: 1,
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
            engine_kind: EngineKind::Native,
            provider_id: Some("anthropic".into()),
            model_id: Some("claude-sonnet-4-6".into()),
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
        store.insert_session(&sess).unwrap();

        let live = LiveHarnessSession::new(&store, &sess, dir.path().to_path_buf(), false, None);

        // 1. Initial SubagentSpawned (Working) persisted.
        live.emit(HarnessEvent::SubagentSpawned {
            child_session_id: "child-1".into(),
            role: "research".into(),
            status: SessionStatus::Working,
            call_id: Some("c1".into()),
            description: Some("Research".into()),
            agent_type: Some("research".into()),
            model_id: None,
            tokens_used: Some(0),
            tool_uses: Some(0),
            summary: None,
            started_at: Some(10),
            ended_at: None,
        });
        // 2. Ephemeral progress tick should NOT persist to SQLite.
        live.emit_subagent_progress(HarnessEvent::SubagentSpawned {
            child_session_id: "child-1".into(),
            role: "research".into(),
            status: SessionStatus::Working,
            call_id: Some("c1".into()),
            description: Some("Research".into()),
            agent_type: Some("research".into()),
            model_id: None,
            tokens_used: Some(500),
            tool_uses: Some(3),
            summary: None,
            started_at: Some(10),
            ended_at: None,
        });
        // 3. Parent emits UsageUpdated (now snapshot_events.back()).
        live.emit(HarnessEvent::UsageUpdated {
            turn_id: "t1".into(),
            tokens_in: 100,
            tokens_out: 20,
            cache_read: 0,
            cache_write: 0,
            context_used: 120,
            context_limit: 1000,
            cost_usd: 0.01,
        });
        // 4. Child completes (updates older slot in place, persisted at its own seq).
        live.emit(HarnessEvent::SubagentSpawned {
            child_session_id: "child-1".into(),
            role: "research".into(),
            status: SessionStatus::Completed,
            call_id: Some("c1".into()),
            description: Some("Research".into()),
            agent_type: Some("research".into()),
            model_id: None,
            tokens_used: Some(900),
            tool_uses: Some(5),
            summary: Some("Done".into()),
            started_at: Some(10),
            ended_at: Some(20),
        });
        // 5. Parent emits another UsageUpdated (coalesces into back(), must NOT overwrite row from #4!).
        live.emit(HarnessEvent::UsageUpdated {
            turn_id: "t1".into(),
            tokens_in: 200,
            tokens_out: 40,
            cache_read: 0,
            cache_write: 0,
            context_used: 240,
            context_limit: 1000,
            cost_usd: 0.02,
        });
        // 6. Late Working progress tick must NOT overwrite Completed in snapshot_events.
        live.emit_subagent_progress(HarnessEvent::SubagentSpawned {
            child_session_id: "child-1".into(),
            role: "research".into(),
            status: SessionStatus::Working,
            call_id: Some("c1".into()),
            description: Some("Research".into()),
            agent_type: Some("research".into()),
            model_id: None,
            tokens_used: Some(600),
            tool_uses: Some(4),
            summary: None,
            started_at: Some(10),
            ended_at: None,
        });

        live.flush_persisted_events().await;
        let persisted = store.list_harness_events("parent-coalesce").unwrap();

        let sub_rows: Vec<_> = persisted
            .iter()
            .filter(|e| matches!(e.event, HarnessEvent::SubagentSpawned { .. }))
            .collect();
        // Exactly 2 persisted SubagentSpawned rows: initial Working + terminal Completed (NOT ephemeral progress).
        assert_eq!(sub_rows.len(), 2, "got {sub_rows:?}");
        assert!(matches!(
            sub_rows[1].event,
            HarnessEvent::SubagentSpawned {
                status: SessionStatus::Completed,
                tokens_used: Some(900),
                ..
            }
        ));

        let usage_rows: Vec<_> = persisted
            .iter()
            .filter(|e| matches!(e.event, HarnessEvent::UsageUpdated { .. }))
            .collect();
        // Coalesced into 1 UsageUpdated row with latest tokens_in=200.
        assert_eq!(usage_rows.len(), 1, "got {usage_rows:?}");
        assert!(matches!(
            usage_rows[0].event,
            HarnessEvent::UsageUpdated { tokens_in: 200, .. }
        ));

        // Live snapshot must still show Completed (late Working tick ignored).
        let snap = live.snapshot(&store).unwrap();
        let HarnessServerMessage::Snapshot { events, .. } = snap else {
            panic!("expected snapshot");
        };
        let snap_subs: Vec<_> = events
            .iter()
            .filter(|e| matches!(e.event, HarnessEvent::SubagentSpawned { .. }))
            .collect();
        assert_eq!(snap_subs.len(), 1);
        assert!(matches!(
            snap_subs[0].event,
            HarnessEvent::SubagentSpawned {
                status: SessionStatus::Completed,
                ..
            }
        ));
    }

    #[test]
    fn backfill_missing_harness_costs_repairs_codex_and_parent_child_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("blirp.db")).unwrap());

        let make_session = |id: &str,
                            agent: &str,
                            provider: &str,
                            model: &str,
                            parent_id: Option<&str>,
                            tokens_in: i64,
                            tokens_out: i64,
                            cache_read: i64,
                            cache_write: i64,
                            cost_usd: f64| Session {
            id: id.into(),
            project_id: "proj-backfill".into(),
            machine_id: "m1".into(),
            agent: agent.into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: dir.path().display().to_string(),
            title: None,
            status: SessionStatus::Completed,
            branch: None,
            worktree: None,
            transcript_path: None,
            started_at: 100,
            ended_at: Some(200),
            last_activity_at: 200,
            exit_code: Some(0),
            summary: None,
            distilled_through_seq: blirp_core::model::NOT_DISTILLED,
            tokens_in,
            tokens_out,
            cost_usd,
            parent_session_id: parent_id.map(str::to_string),
            stopped_by_user: false,
            title_updated_at: 0,
            project_updated_at: 0,
            compacted_at: None,
            context_near_full_at: None,
            engine_kind: EngineKind::Runtime,
            provider_id: Some(provider.into()),
            model_id: Some(model.into()),
            effort: None,
            permission_mode: None,
            context_used: 0,
            context_limit: 1_000_000,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            spawned_by_tool_call_id: None,
            agent_type: None,
            code_mode: false,
        };

        // Antigravity parent has own tokens (200k in, 20k out, 100k cr) plus rolled-up
        // Claude child (50k in, 5k out, 25k cr, 5k cw) and historical pre-repair Codex child
        // (80k double-counted in = 20k uncached + 60k cached, 4k out, 60k cr), total 330k in.
        let parent = make_session(
            "parent-agy",
            "antigravity",
            "antigravity",
            "gemini-4-neon-high",
            None,
            330_000,
            29_000,
            185_000,
            5_000,
            0.0,
        );
        // Claude Code child already has authoritative cost_usd = 0.25.
        let claude_child = make_session(
            "child-claude",
            "subagent:research",
            "claude_code",
            "claude-sonnet-4-6",
            Some("parent-agy"),
            50_000,
            5_000,
            25_000,
            5_000,
            0.25,
        );
        // Historical Codex child had double-counted tokens_in = 80k (20k uncached + 60k cached)
        // and cost_usd = 0.0.
        let codex_child = make_session(
            "child-codex",
            "subagent:codex",
            "codex",
            "gpt-6-luna",
            Some("parent-agy"),
            80_000,
            4_000,
            60_000,
            0,
            0.0,
        );

        store.insert_session(&parent).unwrap();
        store.insert_session(&claude_child).unwrap();
        store.insert_session(&codex_child).unwrap();

        let first_updated = backfill_missing_harness_costs(&store);
        assert_eq!(
            first_updated, 2,
            "expected Codex child + Antigravity parent updated"
        );

        let codex_after = store.get_session("child-codex").unwrap().unwrap();
        assert_eq!(
            codex_after.tokens_in, 20_000,
            "Codex double-counted cached tokens must be subtracted"
        );
        assert_eq!(codex_after.cache_read_tokens, 60_000);
        let expected_codex_cost = crate::catalog::estimate_cost_for_model(
            "codex",
            "gpt-6-luna",
            &crate::ir::UsageReport {
                tokens_in: 20_000,
                tokens_out: 4_000,
                cache_read: 60_000,
                cache_write: 0,
            },
        );
        assert!(expected_codex_cost > 0.0);
        assert!((codex_after.cost_usd - expected_codex_cost).abs() < 1e-9);

        let claude_after = store.get_session("child-claude").unwrap().unwrap();
        assert!((claude_after.cost_usd - 0.25).abs() < 1e-9);

        let parent_after = store.get_session("parent-agy").unwrap().unwrap();
        let expected_parent_own_cost = crate::catalog::estimate_cost_for_model(
            "antigravity",
            "gemini-4-neon-high",
            &crate::ir::UsageReport {
                tokens_in: 200_000,
                tokens_out: 20_000,
                cache_read: 100_000,
                cache_write: 0,
            },
        );
        let expected_parent_total = 0.25 + expected_codex_cost + expected_parent_own_cost;
        assert!(expected_parent_own_cost > 0.0);
        assert!((parent_after.cost_usd - expected_parent_total).abs() < 1e-9);

        // Second run must be 100% idempotent (0 updates, identical DB state).
        let second_updated = backfill_missing_harness_costs(&store);
        assert_eq!(second_updated, 0);
        assert_eq!(
            store.get_session("child-codex").unwrap().unwrap(),
            codex_after
        );
        assert_eq!(
            store.get_session("child-claude").unwrap().unwrap(),
            claude_after
        );
        assert_eq!(
            store.get_session("parent-agy").unwrap().unwrap(),
            parent_after
        );
    }
}
