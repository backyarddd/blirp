//! `RuntimeEngine`: delegates turns to the sibling `crate::runtimes` module
//! (Codex app-server, Claude Code stream-json, ACP runtimes), forwards
//! interactive approvals through [`ApprovalGate`], and persists redacted
//! `Event` rows + `external_session_id`.

use crate::ir::CanonicalMessage;
use crate::policy::ApprovalGate;
use crate::runtimes::{ApprovalResponder, RuntimeError, RuntimeTurnRequest, run_runtime_turn};
use blirp_core::config::Config;
use blirp_core::model::{
    ApprovalDecision, EffortLevel, Event, EventKind, HarnessEvent, PendingApproval, PermissionMode,
    SessionStatus, StopReason,
};
use blirp_core::redact::redact;
use blirp_core::store::{Store, StoredTurn};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct RuntimeTurnParams {
    pub session_id: String,
    pub turn_id: String,
    pub cwd: PathBuf,
    pub provider_id: String,
    pub model_id: String,
    pub effort: EffortLevel,
    pub permission_mode: PermissionMode,
    pub prompt: String,
    pub system_prompt: Option<String>,
    pub external_session_id: Option<String>,
    pub extra_env: Vec<(String, String)>,
    pub attachments: Vec<String>,
    pub blirp_home: PathBuf,
}

#[derive(Debug, Clone)]
pub struct RuntimeEngineResult {
    pub external_session_id: Option<String>,
    pub final_text: String,
    pub stop_reason: StopReason,
}

/// Bridge from `HarnessManager` into `crate::runtimes::run_runtime_turn`.
pub struct RuntimeEngine {
    store: Arc<Store>,
}

impl RuntimeEngine {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    pub async fn run_turn(
        &self,
        config: &Config,
        params: RuntimeTurnParams,
        gate: Arc<ApprovalGate>,
        tx: mpsc::UnboundedSender<HarnessEvent>,
        cancel: CancellationToken,
    ) -> RuntimeEngineResult {
        let started = Instant::now();
        let _ = tx.send(HarnessEvent::TurnStarted {
            turn_id: params.turn_id.clone(),
            provider_id: params.provider_id.clone(),
            model_id: params.model_id.clone(),
            effort: params.effort,
        });

        let segment_id = blirp_core::new_id();
        let user_turn_seq = self.persist_canonical_turn(
            &params.session_id,
            &segment_id,
            &params.provider_id,
            &params.model_id,
            "user",
            &CanonicalMessage::user_text(&params.prompt),
        );
        self.persist_event(
            &params.session_id,
            EventKind::User,
            &params.prompt,
            Some(json!({
                "turn_id": params.turn_id,
                "turn_seq": user_turn_seq,
                "attachments": params.attachments,
            })),
        );

        let approve_store = self.store.clone();
        let approve_sid = params.session_id.clone();
        let approve_tx = tx.clone();
        let approve_gate = gate.clone();
        let approve_cancel = cancel.clone();

        let responder: Arc<ApprovalResponder> = Arc::new(Box::new(
            move |approval: PendingApproval| {
                let store = approve_store.clone();
                let sid = approve_sid.clone();
                let tx = approve_tx.clone();
                let gate = approve_gate.clone();
                let cancel = approve_cancel.clone();
                Box::pin(async move {
                    let req_id = approval.request_id.clone();
                    let rx = gate.register(approval.clone());
                    let _ = store.modify_session(&sid, |s| {
                        s.status = SessionStatus::Waiting;
                        s.last_activity_at = blirp_core::now_ms();
                    });
                    let _ = tx.send(HarnessEvent::ApprovalRequested { approval });

                    let res = tokio::select! {
                        _ = cancel.cancelled() => {
                            gate.resolve(&req_id, ApprovalDecision::Deny, Some("Turn cancelled".into()));
                            (ApprovalDecision::Deny, Some("Turn cancelled".into()))
                        }
                        r = rx => r.unwrap_or((ApprovalDecision::Deny, Some("Approval channel closed".into()))),
                    };

                    let _ = store.modify_session(&sid, |s| {
                        s.status = SessionStatus::Working;
                        s.last_activity_at = blirp_core::now_ms();
                    });
                    let _ = tx.send(HarnessEvent::ApprovalResolved {
                        request_id: req_id,
                        decision: res.0,
                    });
                    res
                })
            },
        ));

        let req = RuntimeTurnRequest {
            session_id: params.session_id.clone(),
            turn_id: params.turn_id.clone(),
            cwd: params.cwd,
            prompt: params.prompt,
            system_prompt: params.system_prompt,
            model_id: (!params.model_id.is_empty()).then_some(params.model_id.clone()),
            effort: params.effort,
            permission_mode: params.permission_mode,
            external_session_id: params.external_session_id.clone(),
            extra_env: params.extra_env,
            attachments: params.attachments,
            blirp_home: params.blirp_home,
        };

        let result = run_runtime_turn(
            &params.provider_id,
            config,
            req,
            tx.clone(),
            responder,
            cancel,
        )
        .await;

        let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);

        match result {
            Ok(rt) => {
                if let Some(ref ext_id) = rt.external_session_id {
                    let _ = self.store.modify_session(&params.session_id, |s| {
                        s.agent_session_id = Some(ext_id.clone());
                        s.last_activity_at = blirp_core::now_ms();
                    });
                }
                if !rt.final_text.trim().is_empty() {
                    self.persist_canonical_turn(
                        &params.session_id,
                        &segment_id,
                        &params.provider_id,
                        &params.model_id,
                        "assistant",
                        &CanonicalMessage::assistant_text(&rt.final_text),
                    );
                    self.persist_event(
                        &params.session_id,
                        EventKind::Assistant,
                        &rt.final_text,
                        Some(json!({ "turn_id": params.turn_id })),
                    );
                }
                let _ = tx.send(HarnessEvent::TurnFinished {
                    turn_id: params.turn_id,
                    stop_reason: StopReason::EndTurn,
                    duration_ms,
                });
                RuntimeEngineResult {
                    external_session_id: rt.external_session_id,
                    final_text: rt.final_text,
                    stop_reason: StopReason::EndTurn,
                }
            }
            Err(RuntimeError::Cancelled) => {
                let _ = tx.send(HarnessEvent::TurnFinished {
                    turn_id: params.turn_id,
                    stop_reason: StopReason::Cancelled,
                    duration_ms,
                });
                RuntimeEngineResult {
                    external_session_id: params.external_session_id,
                    final_text: String::new(),
                    stop_reason: StopReason::Cancelled,
                }
            }
            Err(err) => {
                let (code, msg) = match err {
                    RuntimeError::NotInstalled(m) => ("runtime_not_installed", m),
                    RuntimeError::Spawn(m) => ("runtime_spawn_failed", m),
                    RuntimeError::Protocol(m) => ("runtime_protocol_error", m),
                    RuntimeError::Exited(m) => ("runtime_exited", m),
                    RuntimeError::Cancelled => ("cancelled", "cancelled".into()),
                };
                let _ = tx.send(HarnessEvent::Error {
                    code: code.into(),
                    message: msg,
                    retryable: false,
                });
                let _ = tx.send(HarnessEvent::TurnFinished {
                    turn_id: params.turn_id,
                    stop_reason: StopReason::Error,
                    duration_ms,
                });
                RuntimeEngineResult {
                    external_session_id: params.external_session_id,
                    final_text: String::new(),
                    stop_reason: StopReason::Error,
                }
            }
        }
    }

    fn persist_canonical_turn(
        &self,
        session_id: &str,
        segment_id: &str,
        provider_id: &str,
        model_id: &str,
        role: &str,
        msg: &CanonicalMessage,
    ) -> i64 {
        let canonical_json = serde_json::to_string(msg).unwrap_or_else(|_| "{}".into());
        let turn = StoredTurn {
            session_id: session_id.to_string(),
            turn_seq: -1,
            segment_id: segment_id.to_string(),
            engine_kind: "runtime".into(),
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            role: role.to_string(),
            canonical_json,
            created_at: blirp_core::now_ms(),
        };
        self.store.append_harness_turn(&turn).unwrap_or(0)
    }

    fn persist_event(
        &self,
        session_id: &str,
        kind: EventKind,
        text: &str,
        meta: Option<serde_json::Value>,
    ) {
        let Ok(seq) = self.store.next_event_seq(session_id) else {
            return;
        };
        let _ = self.store.insert_event(Event {
            session_id: session_id.to_string(),
            seq,
            ts: blirp_core::now_ms(),
            kind,
            text: redact(text).into_owned(),
            meta,
        });
    }
}
