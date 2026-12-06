//! `HarnessManager` and `LiveHarnessSession`: lifecycle supervisor for native
//! and headless-runtime agent sessions, bounded 4096-event ring buffer +
//! broadcast bus for `/api/sessions/:id/ws`, model switching (`SwitchCoordinator`),
//! prompt queueing/steering, session diffs, checkpoint revert, and one-shot
//! completion for `Summarizer::Native`.

pub mod native;
pub mod runtime;

use crate::catalog::{
    DEFAULT_OPENROUTER_BASE_URL, build_providers_overview_with_refresh,
    builtin_models_for_provider, is_native_provider, lookup_model,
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
    ApprovalDecision, AttentionItem, CrossModelReviewRequest, CrossModelReviewResponse,
    DiffLineKind, EffortLevel, EngineKind, Event, EventKind, HarnessClientMessage, HarnessEvent,
    HarnessServerMessage, OutputStream, PermissionMode, PromptQueueMode, ProviderQuota,
    ProvidersOverview, RevertCheckpointResponse, RewindRequest, RewindResponse,
    SequencedHarnessEvent, ServerEvent, Session, SessionDiff, SessionDiffFile, SessionMcpOverview,
    SessionOrigin, SessionStatus, StopReason, SwitchMode,
};
use blirp_core::paths::Paths;
use blirp_core::redact::redact;
use blirp_core::secrets::resolve_provider_secret;
use blirp_core::store::{SessionFilter, Store, StoreError, StoredTurn};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio_util::sync::CancellationToken;

const RING_BUFFER_CAPACITY: usize = 4096;
const REPLAY_RING_CAPACITY: usize = 8192;
const BROADCAST_CAPACITY: usize = 2048;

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
}

/// Result returned when starting a harness session.
#[derive(Debug, Clone)]
pub struct StartHarnessResult {
    pub session: Session,
}

type DispatchedRuntimeSteer = (String, String, String, Vec<String>);

#[derive(Debug, Clone)]
struct QueuedPrompt {
    text: String,
    attachments: Vec<String>,
}

fn queued_prompt_labels(queued: &VecDeque<QueuedPrompt>) -> Vec<String> {
    queued
        .iter()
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

struct ActiveSessionLoop {
    info: blirp_core::model::SessionLoop,
    cancel: CancellationToken,
}

struct SessionRuntimeState {
    engine_kind: EngineKind,
    provider_id: String,
    model_id: String,
    effort: EffortLevel,
    permission_mode: PermissionMode,
    inject_memory: bool,
    pending_handoff: Option<String>,
    external_session_id: Option<String>,
    running_turn: bool,
    active_turn_cancel: Option<CancellationToken>,
    queued: VecDeque<QueuedPrompt>,
    loops: Vec<ActiveSessionLoop>,
    subagent_ids: Vec<String>,
    active_subagents: usize,
    next_seq: i64,
    snapshot_events: VecDeque<SequencedHarnessEvent>,
    ring: VecDeque<SequencedHarnessEvent>,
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
    call_id: String,
    server_events: Option<broadcast::Sender<ServerEvent>>,
}

impl Drop for ManagedChildGuard {
    fn drop(&mut self) {
        {
            let mut map = self
                .sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            map.remove(&self.child_id);
        }
        if !self.completed {
            let end_now = blirp_core::now_ms();
            if let Ok(updated) = self.store.modify_session(&self.child_id, |s| {
                s.status = SessionStatus::Detached;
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
            });
        }
    }
}

/// Active in-memory harness session coordinating WebSocket snapshot/replay,
/// turn queue, approvals, cancellation, and live model/effort/mode switches.
pub struct LiveHarnessSession {
    pub session_id: String,
    pub project_id: String,
    pub cwd: PathBuf,
    managed_by_parent: bool,
    state: Mutex<SessionRuntimeState>,
    steering_queue: Arc<Mutex<Vec<SteeringMessage>>>,
    runtime_steer: crate::runtimes::RuntimeSteerQueue,
    gate: Arc<ApprovalGate>,
    events_tx: broadcast::Sender<SequencedHarnessEvent>,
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
        out.push(SequencedHarnessEvent { seq, ts, event });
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

impl LiveHarnessSession {
    fn new(
        store: &Store,
        session: &Session,
        cwd: PathBuf,
        inject_memory: bool,
        pending_handoff: Option<String>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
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
        let history = reconstruct_events_from_turns(store, &session.id);
        let next_seq = history.last().map_or(1, |e| e.seq.saturating_add(1));
        let mut snapshot_events = VecDeque::with_capacity(RING_BUFFER_CAPACITY);
        snapshot_events.extend(history.iter().cloned());
        let mut ring = VecDeque::with_capacity(REPLAY_RING_CAPACITY);
        ring.extend(history);
        Self {
            session_id: session.id.clone(),
            project_id: session.project_id.clone(),
            cwd,
            managed_by_parent: false,
            state: Mutex::new(SessionRuntimeState {
                engine_kind,
                provider_id,
                model_id,
                effort: session.effort.unwrap_or_default(),
                permission_mode: session.permission_mode.unwrap_or_default(),
                inject_memory,
                pending_handoff,
                external_session_id: session.agent_session_id.clone(),
                running_turn: false,
                active_turn_cancel: None,
                queued: VecDeque::new(),
                loops: Vec::new(),
                subagent_ids: store
                    .list_child_session_ids(&session.id)
                    .unwrap_or_default(),
                active_subagents: 0,
                next_seq,
                snapshot_events,
                ring,
            }),
            steering_queue: Arc::new(Mutex::new(Vec::new())),
            runtime_steer: crate::runtimes::RuntimeSteerQueue::new(),
            gate: Arc::new(ApprovalGate::new()),
            events_tx,
            wake: Notify::new(),
            session_cancel: CancellationToken::new(),
        }
    }

    fn new_managed_child(
        store: &Store,
        session: &Session,
        cwd: PathBuf,
        cancel: CancellationToken,
        gate: Arc<ApprovalGate>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(BROADCAST_CAPACITY);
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
        let history = reconstruct_events_from_turns(store, &session.id);
        let next_seq = history.last().map_or(1, |e| e.seq.saturating_add(1));
        let mut snapshot_events = VecDeque::with_capacity(RING_BUFFER_CAPACITY);
        snapshot_events.extend(history.iter().cloned());
        let mut ring = VecDeque::with_capacity(REPLAY_RING_CAPACITY);
        ring.extend(history);
        Self {
            session_id: session.id.clone(),
            project_id: session.project_id.clone(),
            cwd,
            managed_by_parent: true,
            state: Mutex::new(SessionRuntimeState {
                engine_kind,
                provider_id,
                model_id,
                effort: session.effort.unwrap_or_default(),
                permission_mode: session.permission_mode.unwrap_or_default(),
                inject_memory: false,
                pending_handoff: None,
                external_session_id: session.agent_session_id.clone(),
                running_turn: true,
                active_turn_cancel: Some(cancel.clone()),
                queued: VecDeque::new(),
                loops: Vec::new(),
                subagent_ids: store
                    .list_child_session_ids(&session.id)
                    .unwrap_or_default(),
                active_subagents: 0,
                next_seq,
                snapshot_events,
                ring,
            }),
            steering_queue: Arc::new(Mutex::new(Vec::new())),
            runtime_steer: crate::runtimes::RuntimeSteerQueue::new(),
            gate,
            events_tx,
            wake: Notify::new(),
            session_cancel: cancel,
        }
    }

    /// Subscribe to live sequenced harness events for `/api/sessions/:id/ws`.
    pub fn subscribe(&self) -> broadcast::Receiver<SequencedHarnessEvent> {
        self.events_tx.subscribe()
    }

    fn emit_locked(
        &self,
        st: &mut SessionRuntimeState,
        event: HarnessEvent,
    ) -> SequencedHarnessEvent {
        let seq = st.next_seq;
        st.next_seq = seq.saturating_add(1);
        let entry = SequencedHarnessEvent {
            seq,
            ts: blirp_core::now_ms(),
            event,
        };
        if st.ring.len() >= REPLAY_RING_CAPACITY {
            let _ = st.ring.pop_front();
        }
        st.ring.push_back(entry.clone());

        if !matches!(entry.event, HarnessEvent::QueueUpdated { .. }) {
            let coalesced = match (st.snapshot_events.back_mut(), &entry.event) {
                (
                    Some(SequencedHarnessEvent {
                        seq: back_seq,
                        ts: back_ts,
                        event:
                            HarnessEvent::TextDelta {
                                turn_id: t1,
                                text: existing,
                            },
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
                _ => false,
            };
            if !coalesced {
                if st.snapshot_events.len() >= RING_BUFFER_CAPACITY {
                    let _ = st.snapshot_events.pop_front();
                }
                st.snapshot_events.push_back(entry.clone());
            }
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

    /// Build a full initial [`HarnessServerMessage::Snapshot`] for a connecting WS client.
    pub fn snapshot(&self, store: &Store) -> Result<HarnessServerMessage, AgentError> {
        let session = store
            .get_session(&self.session_id)?
            .ok_or_else(|| AgentError::SessionNotFound(self.session_id.clone()))?;
        let board = store
            .get_harness_board(&self.session_id)
            .unwrap_or_default();
        let pending_approvals = self.gate.pending_approvals();
        let (events, last_seq, queued_prompts, subagent_ids, loops) = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let events: Vec<SequencedHarnessEvent> = st.snapshot_events.iter().cloned().collect();
            let last_seq = st.next_seq.saturating_sub(1);
            let queued_prompts = queued_prompt_labels(&st.queued);
            let subagent_ids = st.subagent_ids.clone();
            let loops: Vec<blirp_core::model::SessionLoop> =
                st.loops.iter().map(|l| l.info.clone()).collect();
            (events, last_seq, queued_prompts, subagent_ids, loops)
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
                });
                drop(steer);
                self.emit_locked(
                    &mut st,
                    HarnessEvent::UserMessage {
                        turn_id: blirp_core::new_id(),
                        turn_seq: None,
                        text,
                        attachments,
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
                });
            self.emit_locked(
                &mut st,
                HarnessEvent::UserMessage {
                    turn_id: blirp_core::new_id(),
                    turn_seq: None,
                    text: text.clone(),
                    attachments: attachments.clone(),
                },
            );
            drop(st);
            return Some((provider_id, model_id, text, attachments));
        }
        st.queued.push_back(QueuedPrompt { text, attachments });
        let labels = queued_prompt_labels(&st.queued);
        self.emit_locked(
            &mut st,
            HarnessEvent::QueueUpdated {
                queued_prompts: labels,
            },
        );
        drop(st);
        self.wake.notify_one();
        None
    }

    /// Remove a queued prompt at `index` and broadcast the updated queue.
    pub fn remove_queued_prompt(&self, index: usize) -> bool {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.queued.remove(index).is_none() {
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
        let Some(item) = st.queued.remove(index) else {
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
            });
            drop(steer);
            let labels = queued_prompt_labels(&st.queued);
            self.emit_locked(
                &mut st,
                HarnessEvent::QueueUpdated {
                    queued_prompts: labels,
                },
            );
            self.emit_locked(
                &mut st,
                HarnessEvent::UserMessage {
                    turn_id: blirp_core::new_id(),
                    turn_seq: None,
                    text: item.text,
                    attachments: item.attachments,
                },
            );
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
                });
            let labels = queued_prompt_labels(&st.queued);
            self.emit_locked(
                &mut st,
                HarnessEvent::QueueUpdated {
                    queued_prompts: labels,
                },
            );
            self.emit_locked(
                &mut st,
                HarnessEvent::UserMessage {
                    turn_id: blirp_core::new_id(),
                    turn_seq: None,
                    text: item.text.clone(),
                    attachments: item.attachments.clone(),
                },
            );
            drop(st);
            return (
                true,
                Some((provider_id, model_id, item.text, item.attachments)),
            );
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
                leftovers.push(m);
            }
            if leftovers.is_empty() {
                false
            } else {
                for m in leftovers.into_iter().rev() {
                    st.queued.push_front(QueuedPrompt {
                        text: m.text,
                        attachments: m.attachments,
                    });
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
            self.gate.cancel_all();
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

    fn stop(&self) {
        self.cancel_turn();
        self.session_cancel.cancel();
        self.wake.notify_waiters();
    }
}

type QuotaProbeCache = Arc<tokio::sync::Mutex<Option<(Instant, Option<ProviderQuota>)>>>;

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
    codex_quota_cache: QuotaProbeCache,
    agy_quota_cache: QuotaProbeCache,
    sessions: Arc<RwLock<HashMap<String, Arc<LiveHarnessSession>>>>,
    server_events: Option<broadcast::Sender<ServerEvent>>,
}

impl HarnessManager {
    pub fn new(
        paths: Paths,
        store: Arc<Store>,
        config: Config,
        server_events: Option<broadcast::Sender<ServerEvent>>,
    ) -> Result<Self, AgentError> {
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
            codex_quota_cache: Arc::new(tokio::sync::Mutex::new(None)),
            agy_quota_cache: Arc::new(tokio::sync::Mutex::new(None)),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            server_events,
        })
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
        let live = Arc::new(LiveHarnessSession::new(
            &self.store,
            &req.session,
            req.cwd,
            req.inject_memory,
            req.handoff_markdown,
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
        let live = Arc::new(LiveHarnessSession::new(
            &self.store,
            &updated,
            cwd,
            cfg.memory.inject,
            None,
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
        let events = reconstruct_events_from_turns(&self.store, session_id);
        let last_seq = events.last().map_or(0, |e| e.seq);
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
        let live = self.ensure_live_session(session_id)?;
        match msg {
            HarnessClientMessage::SendPrompt {
                text,
                attachments,
                mode,
            } => {
                if text.trim().is_empty() && attachments.is_empty() {
                    return Err(AgentError::Invalid("prompt text is empty".into()));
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
                live.cancel_turn();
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
                        || child_session.agent.starts_with("review:"))
                    && let Some(child) = self.get_live(&subagent_id)
                    && child.managed_by_parent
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
                if let Some(child) = self.get_live(&subagent_id) {
                    if let Some((pid, mid, steer_text, steer_att)) =
                        child.enqueue_prompt_checked(trimmed, Vec::new(), PromptQueueMode::Steer)
                    {
                        self.persist_runtime_steer(
                            &subagent_id,
                            &pid,
                            &mid,
                            &steer_text,
                            &steer_att,
                        );
                    }
                } else {
                    // Child finished its initial turn; wake it back up as a live mini-session
                    // and run the user's follow-up message.
                    let resumed = self.ensure_live_session(&subagent_id)?;
                    resumed.enqueue_prompt(trimmed, Vec::new(), PromptQueueMode::Queue);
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
        live.enqueue_prompt(trimmed.clone(), Vec::new(), PromptQueueMode::Queue);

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
                live_bg.enqueue_prompt(prompt_bg.clone(), Vec::new(), PromptQueueMode::Queue);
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

        let mode = if from_engine == EngineKind::Native && target_engine == EngineKind::Native {
            SwitchMode::NativeIr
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
            if mode == SwitchMode::HandoffBridge {
                st.external_session_id = None;
                st.pending_handoff = handoff;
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
            if mode == SwitchMode::HandoffBridge {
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
                crate::runtimes::compact_runtime_session(
                    &provider_id,
                    &cfg,
                    &live.cwd,
                    ext_sid,
                    (!model_id.is_empty()).then_some(model_id.as_str()),
                    focus,
                    prior_context_used,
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
                    self.quota.record(q.clone());
                    let _ = tx.send(HarnessEvent::QuotaUpdated { quota: q });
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
            removed_turns = i64::try_from(removed).unwrap_or(i64::MAX);
        }

        if let Some(live) = self.get_live(session_id) {
            let rebuilt = reconstruct_events_from_turns(&self.store, session_id);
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
                let res = engine
                    .run_turn(
                        &cfg,
                        RuntimeTurnParams {
                            session_id: child_id.clone(),
                            turn_id: blirp_core::new_id(),
                            cwd,
                            provider_id: provider_id.clone(),
                            model_id: model_id.clone(),
                            effort: EffortLevel::Medium,
                            permission_mode: PermissionMode::Plan,
                            prompt: review_prompt,
                            system_prompt: None,
                            external_session_id: None,
                            extra_env: Vec::new(),
                            attachments: Vec::new(),
                            blirp_home: self.paths.home().to_path_buf(),
                            steer: None,
                        },
                        Arc::new(ApprovalGate::new()),
                        tx,
                        cancel,
                    )
                    .await;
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
    /// (Claude Code, Codex, Antigravity), parallel on-demand probes (60s positive / 15s negative TTL),
    /// and OpenRouter `/auth/key`.
    pub async fn usage_quotas(&self) -> Vec<ProviderQuota> {
        const POSITIVE_TTL: Duration = Duration::from_secs(60);
        const NEGATIVE_TTL: Duration = Duration::from_secs(15);

        let mut quotas = self.quota.list();
        let now_ms = blirp_core::now_ms();
        let has_fresh_codex = self
            .quota
            .get("codex")
            .is_some_and(|q| now_ms.saturating_sub(q.observed_at) < 60_000);
        let has_fresh_agy = self
            .quota
            .get("antigravity")
            .is_some_and(|q| now_ms.saturating_sub(q.observed_at) < 60_000);

        let cfg = self.current_config();

        let or_fut = self.openrouter_key_details();
        let codex_fut = async {
            if has_fresh_codex {
                return None;
            }
            let mut guard = self.codex_quota_cache.lock().await;
            if let Some((_, q)) = guard.as_ref().filter(|(at, q)| {
                let ttl = if q.is_some() {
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
                let ttl = if q.is_some() {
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

        let ((_, or_quota), codex_quota, agy_quota) = tokio::join!(or_fut, codex_fut, agy_fut);

        if let Some(or_quota) = or_quota {
            quotas.retain(|q| q.provider_id != "openrouter");
            quotas.push(or_quota);
        }

        for probed in [codex_quota, agy_quota].into_iter().flatten() {
            let pid = probed.provider_id.clone();
            self.quota.record(probed.clone());
            self.broadcast_quota_updated(&probed);
            quotas.retain(|existing| existing.provider_id != pid);
            quotas.push(probed);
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
        let removed = {
            let mut map = self
                .sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            map.remove(session_id)
        };
        if let Some(live) = removed {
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
                        let remaining = queued_prompt_labels(&st.queued);
                        live.emit_locked(
                            &mut st,
                            HarnessEvent::QueueUpdated {
                                queued_prompts: remaining,
                            },
                        );
                        Some((
                            queued,
                            turn_id,
                            turn_cancel,
                            st.engine_kind,
                            st.provider_id.clone(),
                            st.model_id.clone(),
                            st.effort,
                            st.permission_mode,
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
                live.emit(HarnessEvent::UserMessage {
                    turn_id: turn_id.clone(),
                    turn_seq: Some(expected_turn_seq),
                    text: queued.text.clone(),
                    attachments: queued.attachments.clone(),
                });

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
                        let runtime_system = build_runtime_system_prompt(
                            &mgr.store,
                            &cfg,
                            &live.project_id,
                            &live.cwd,
                            mgr.paths.home(),
                            inject_memory,
                        );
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
                                    external_session_id,
                                    extra_env: Vec::new(),
                                    attachments: queued.attachments,
                                    blirp_home: mgr.paths.home().to_path_buf(),
                                    steer: Some(live.runtime_steer.clone()),
                                },
                                live.gate.clone(),
                                tx,
                                turn_cancel,
                            )
                            .await;
                        if let Some(ext_id) = res.external_session_id {
                            let mut st = live.state.lock().unwrap_or_else(PoisonError::into_inner);
                            st.external_session_id = Some(ext_id);
                        }
                    }
                }

                let _ = fwd_task.await;

                live.finish_turn();

                if !live.session_cancel.is_cancelled()
                    && let Ok(updated) = mgr.store.modify_session(&live.session_id, |s| {
                        if s.status.is_live() {
                            s.status = SessionStatus::Idle;
                            s.last_activity_at = blirp_core::now_ms();
                        }
                    })
                {
                    mgr.notify_session_updated(&updated);
                }
            }
        });
    }

    fn make_subagent_spawner(
        &self,
        parent_live: Arc<LiveHarnessSession>,
        default_provider: &str,
        default_model: &str,
        turn_cancel: CancellationToken,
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
                let SubagentRequest {
                    role,
                    prompt,
                    provider_id: req_provider,
                    model_id: req_model,
                    isolated_worktree,
                    run_in_background,
                    permission_mode: req_mode,
                    call_id,
                } = req;
                let cfg = mgr.current_config();
                let max_sub = cfg.harness.max_subagents as usize;
                let (parent_mode, _subagent_guard) = {
                    let mut st = parent.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if st.active_subagents >= max_sub {
                        return Err(format!(
                            "concurrent subagent limit ({max_sub}) reached for this session"
                        ));
                    }
                    st.active_subagents += 1;
                    (
                        st.permission_mode,
                        ActiveSubagentGuard {
                            parent: parent.clone(),
                        },
                    )
                };
                let child_mode =
                    req_mode.map_or(parent_mode, |m| min_permission_mode(parent_mode, m));

                let provider = req_provider.unwrap_or_else(|| default_provider.clone());
                let model = req_model.unwrap_or_else(|| {
                    if provider == default_provider {
                        default_model.clone()
                    } else if let Some(m) = cfg
                        .providers
                        .get(&provider)
                        .and_then(|p| p.default_model.clone())
                    {
                        m
                    } else if let Some(m) =
                        builtin_models_for_provider(&provider).into_iter().next()
                    {
                        m.model_id
                    } else {
                        match provider.as_str() {
                            "codex" => "gpt-5.4".to_string(),
                            "claude_code" => "claude-sonnet-4-6".to_string(),
                            "gemini_cli" => "gemini-2.5-pro".to_string(),
                            _ => "default".to_string(),
                        }
                    }
                });
                let child_engine = if is_native_provider(&provider, &cfg) {
                    EngineKind::Native
                } else {
                    EngineKind::Runtime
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
                let child_session = Session {
                    id: child_id.clone(),
                    project_id: parent_session.project_id.clone(),
                    machine_id: parent_session.machine_id.clone(),
                    agent: format!("subagent:{role}"),
                    agent_session_id: None,
                    origin: SessionOrigin::Blirp,
                    cwd: child_cwd.to_string_lossy().into_owned(),
                    title: Some(format!(
                        "[{role} · {model}] {}",
                        prompt.chars().take(50).collect::<String>()
                    )),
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
                };
                mgr.store
                    .insert_session(&child_session)
                    .map_err(|e| e.to_string())?;
                mgr.notify_session_updated(&child_session);

                let child_cancel = if run_in_background {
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
                let role_label = format!("{role} ({provider}/{model})");
                let managed_child_guard = ManagedChildGuard {
                    sessions: mgr.sessions.clone(),
                    child_id: child_id.clone(),
                    completed: false,
                    store: mgr.store.clone(),
                    parent: parent.clone(),
                    role_label: role_label.clone(),
                    call_id: call_id.clone(),
                    server_events: mgr.server_events.clone(),
                };
                child_live.emit(HarnessEvent::UserMessage {
                    turn_id: child_turn_id.clone(),
                    turn_seq: Some(0),
                    text: prompt.clone(),
                    attachments: Vec::new(),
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
                });

                // Fire SubagentStart hooks.
                let eff_hooks =
                    crate::hooks::collect_effective_hooks(&child_cwd, mgr.paths.home(), &cfg);
                if !eff_hooks.is_empty() {
                    let rep = crate::hooks::run_hooks_detailed(
                        &eff_hooks,
                        blirp_core::config::HookEvent::SubagentStart,
                        Some(&role),
                        &child_cwd,
                        serde_json::json!({
                            "parent_session_id": parent.session_id,
                            "subagent_session_id": child_id,
                            "role": role,
                            "provider_id": provider,
                            "model_id": model,
                        }),
                    )
                    .await;
                    for rec in rep.records {
                        let _ = parent.emit(rec.into_harness_event());
                    }
                }

                let run_child_fut = {
                    let mgr = mgr.clone();
                    let parent = parent.clone();
                    let child_live = child_live.clone();
                    let child_id = child_id.clone();
                    let child_cwd = child_cwd.clone();
                    let provider = provider.clone();
                    let model = model.clone();
                    let role = role.clone();
                    let role_label = role_label.clone();
                    let call_id = call_id.clone();
                    let cfg = cfg.clone();
                    let eff_hooks = eff_hooks.clone();
                    let mut managed_child_guard = managed_child_guard;
                    let _subagent_guard = _subagent_guard;

                    async move {
                        let (tx, mut rx) = mpsc::unbounded_channel::<HarnessEvent>();
                        let parent_fwd = parent.clone();
                        let child_fwd = child_live.clone();
                        let mgr_fwd = mgr.clone();
                        let child_id_fwd = child_id.clone();
                        let fwd_task = tokio::spawn(async move {
                            while let Some(ev) = rx.recv().await {
                                let _ = child_fwd.emit(ev.clone());
                                match &ev {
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
                                            if parent_fwd.gate.pending_approvals().is_empty() {
                                                SessionStatus::Working
                                            } else {
                                                SessionStatus::Waiting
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
                        });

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
                                            subagent_spawner: None,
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
                                            system_prompt: build_runtime_system_prompt(
                                                &mgr.store,
                                                &cfg,
                                                &parent.project_id,
                                                &child_cwd,
                                                mgr.paths.home(),
                                                false,
                                            ),
                                            external_session_id: None,
                                            extra_env: Vec::new(),
                                            attachments: Vec::new(),
                                            blirp_home: mgr.paths.home().to_path_buf(),
                                            steer: Some(child_live.runtime_steer.clone()),
                                        },
                                        parent.gate.clone(),
                                        tx,
                                        child_cancel.clone(),
                                    )
                                    .await;
                                (res.final_text, res.stop_reason)
                            }
                        };
                        let _ = fwd_task.await;

                        let final_status = match stop_reason {
                            StopReason::Error => SessionStatus::Failed,
                            StopReason::Cancelled => SessionStatus::Detached,
                            _ => SessionStatus::Completed,
                        };
                        let end_now = blirp_core::now_ms();
                        if let Ok(updated) = mgr.store.modify_session(&child_id, |s| {
                            s.status = final_status;
                            s.ended_at = Some(end_now);
                            s.last_activity_at = end_now;
                        }) {
                            mgr.notify_session_updated(&updated);
                        }
                        if !eff_hooks.is_empty() {
                            let rep = crate::hooks::run_hooks_detailed(
                                &eff_hooks,
                                blirp_core::config::HookEvent::SubagentStop,
                                Some(&role),
                                &child_cwd,
                                serde_json::json!({
                                    "parent_session_id": parent.session_id,
                                    "subagent_session_id": child_id,
                                    "role": role,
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
                        });
                        managed_child_guard.completed = true;
                        drop(managed_child_guard);
                        drop(_subagent_guard);

                        if run_in_background && !parent.session_cancel.is_cancelled() {
                            let summary_clip: String = final_text.chars().take(2000).collect();
                            let notice = format!(
                                "[Background subagent `{role}` ({child_id}) finished with status {}]\n\n{}",
                                final_status.as_str(),
                                if summary_clip.trim().is_empty() {
                                    "(no output)".to_string()
                                } else {
                                    summary_clip
                                }
                            );
                            parent.enqueue_prompt(notice, Vec::new(), PromptQueueMode::Queue);
                        }

                        match stop_reason {
                            StopReason::Error => Err(if final_text.trim().is_empty() {
                                format!("subagent `{role}` failed")
                            } else {
                                final_text
                            }),
                            StopReason::Cancelled => {
                                Err(format!("subagent `{role}` was cancelled"))
                            }
                            _ => Ok(final_text),
                        }
                    }
                };

                if run_in_background {
                    tokio::spawn(async move {
                        let _ = run_child_fut.await;
                    });
                    Ok(format!(
                        "Background subagent `{role}` started (session_id: {child_id}). It will report back automatically when complete."
                    ))
                } else {
                    run_child_fut.await
                }
            })
        })
    }

    fn notify_session_updated(&self, session: &Session) {
        if let Some(ref tx) = self.server_events {
            let _ = tx.send(ServerEvent::SessionUpdated {
                session: session.clone(),
            });
        }
    }
}

fn build_runtime_system_prompt(
    store: &Store,
    config: &Config,
    project_id: &str,
    cwd: &Path,
    blirp_home: &Path,
    inject_memory: bool,
) -> Option<String> {
    let mut sections = Vec::new();
    if inject_memory && let Some(mem_block) = render_project_memory_block(store, config, project_id)
    {
        sections.push(mem_block);
    }
    sections.extend(crate::skills::render_blirp_context_sections(
        cwd,
        Some(blirp_home),
        true,
    ));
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

#[cfg(test)]
mod tests {
    use super::*;
    use blirp_core::model::{PendingApproval, RiskLevel};
    use blirp_core::store::StoredCheckpoint;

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
        );
        let res1 = (spawner)(SubagentRequest {
            role: "worker".into(),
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
            "failed subagent must return Err to spawn_subagent, got {res1:?}"
        );
        assert_eq!(live.state.lock().unwrap().active_subagents, 0);
        let child_id = {
            let st = live.state.lock().unwrap();
            st.subagent_ids[0].clone()
        };
        let child_sess = store.get_session(&child_id).unwrap().unwrap();
        assert_eq!(child_sess.permission_mode, Some(PermissionMode::Ask));
        assert_eq!(child_sess.status, SessionStatus::Failed);

        let cancel_tok = CancellationToken::new();
        cancel_tok.cancel();
        let cancelled_spawner =
            mgr.make_subagent_spawner(live.clone(), "anthropic", "claude-sonnet-4-6", cancel_tok);
        let res_cancelled = (cancelled_spawner)(SubagentRequest {
            role: "cancelled-worker".into(),
            prompt: "test cancel".into(),
            provider_id: Some("anthropic".into()),
            model_id: Some("claude-sonnet-4-6".into()),
            isolated_worktree: false,
            run_in_background: false,
            permission_mode: Some(PermissionMode::Plan),
            call_id: "call-sub-2".into(),
        })
        .await;
        assert_eq!(
            res_cancelled.unwrap_err(),
            "subagent `cancelled-worker` was cancelled"
        );

        let _ = (spawner)(SubagentRequest {
            role: "reviewer".into(),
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
        assert_eq!(mode, SwitchMode::HandoffBridge);

        let updated = store.get_session(&session.id).unwrap().unwrap();
        assert_eq!(updated.context_limit, 1_000_000);

        let ev = rx.try_recv().unwrap();
        assert!(matches!(
            ev.event,
            HarnessEvent::ModelSwitched {
                ref to_provider,
                ref to_model,
                to_context_limit: 1_000_000,
                ..
            } if to_provider == "antigravity" && to_model == "gemini-4-neon-high"
        ));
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

        // An unmanaged session with agent = "subagent:worker" must also not be stopped.
        let mut unmanaged_sub = make_session(&project.id, &work, PermissionMode::Plan);
        unmanaged_sub.agent = "subagent:worker".into();
        unmanaged_sub.origin = SessionOrigin::Blirp;
        unmanaged_sub.parent_session_id = Some(parent.id.clone());
        store.insert_session(&unmanaged_sub).unwrap();
        let unmanaged_live = mgr.ensure_live_session(&unmanaged_sub.id).unwrap();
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
                call_id: "call-abort-1".into(),
                server_events: mgr.server_events.clone(),
            };
        }

        assert!(mgr.get_live(&child_aborted.id).is_none());
        let stored_aborted = store.get_session(&child_aborted.id).unwrap().unwrap();
        assert_eq!(stored_aborted.status, SessionStatus::Detached);
        assert!(stored_aborted.ended_at.is_some());

        let srv_ev = server_rx.try_recv().unwrap();
        assert!(matches!(
            srv_ev,
            ServerEvent::SessionUpdated { ref session }
                if session.id == child_aborted.id && session.status == SessionStatus::Detached
        ));

        let parent_ev = parent_rx.try_recv().unwrap();
        assert_eq!(
            parent_ev.event,
            HarnessEvent::SubagentSpawned {
                child_session_id: child_aborted.id.clone(),
                role: "worker (anthropic/claude-sonnet-4-6)".into(),
                status: SessionStatus::Detached,
                call_id: Some("call-abort-1".into()),
            }
        );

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
                call_id: "call-done-1".into(),
                server_events: mgr.server_events.clone(),
            };
            guard.completed = true;
        }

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
}
