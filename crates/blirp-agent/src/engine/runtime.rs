//! `RuntimeEngine`: delegates turns to the sibling `crate::runtimes` module
//! (Codex app-server, Claude Code stream-json, ACP runtimes), forwards
//! interactive approvals through [`ApprovalGate`], and persists redacted
//! `Event` rows + `external_session_id`.

use crate::hooks::{HookOutcome, collect_effective_hooks, run_hooks_detailed};
use crate::ir::CanonicalMessage;
use crate::policy::{ApprovalGate, PolicyCheck, PolicyDecision, PolicyEngine};
use crate::quota::QuotaTracker;
use crate::runtimes::{
    ApprovalResponder, RuntimeError, RuntimeTurnRequest, classify_tool_category, run_runtime_turn,
};
use blirp_core::config::{Config, HookEvent};
use blirp_core::model::{
    ApprovalDecision, EffortLevel, Event, EventKind, HarnessEvent, PendingApproval, PermissionMode,
    SessionStatus, StopReason, ToolCategory,
};
use blirp_core::redact::redact;
use blirp_core::store::{Store, StoredTurn};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    pub code_mode_delta_prompt: Option<String>,
    pub external_session_id: Option<String>,
    pub extra_env: Vec<(String, String)>,
    pub attachments: Vec<String>,
    pub blirp_home: PathBuf,
    pub steer: Option<crate::runtimes::RuntimeSteerQueue>,
    pub external_subagent: Option<crate::runtimes::ExternalSubagentCallback>,
    pub external_shell: Option<crate::runtimes::ExternalShellCallback>,
    pub extra_mcp_servers: Vec<blirp_core::config::McpServerConfig>,
    pub active_attached_subagents: Option<Arc<AtomicUsize>>,
    pub skip_user_persist: bool,
    pub code_mode_active: bool,
    pub ask_user_mcp_active: bool,
}

#[derive(Debug, Clone)]
pub struct RuntimeEngineResult {
    pub external_session_id: Option<String>,
    pub final_text: String,
    pub stop_reason: StopReason,
    pub discovered_commands: Vec<blirp_core::model::CustomCommandItem>,
}

/// Bridge from `HarnessManager` into `crate::runtimes::run_runtime_turn`.
pub struct RuntimeEngine {
    store: Arc<Store>,
    quota: QuotaTracker,
}

pub(super) fn clamp_context_used(used: i64, limit: i64) -> i64 {
    if limit > 0 && used > limit {
        limit
    } else {
        used
    }
}

impl RuntimeEngine {
    pub fn new(store: Arc<Store>, quota: QuotaTracker) -> Self {
        Self { store, quota }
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

        // Capture a lossless handoff snapshot *before* persisting this turn's prompt
        // so that if an external CLI runtime fails to resume its `external_session_id`
        // (e.g. ACP `session/load` or Codex `thread/resume` falling back to a fresh
        // session after a restart), blirp automatically injects prior session context.
        let resume_handoff = self
            .store
            .get_session(&params.session_id)
            .ok()
            .flatten()
            .filter(|_| {
                self.store
                    .recent_events(&params.session_id, 1)
                    .map(|v| !v.is_empty())
                    .unwrap_or(false)
            })
            .map(|sess| crate::context::build_handoff_markdown(&self.store, &sess));

        let segment_id = blirp_core::new_id();
        if !params.skip_user_persist {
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
        }

        let effective_hooks = Arc::new(collect_effective_hooks(
            &params.cwd,
            &params.blirp_home,
            config,
        ));

        // Run UserPromptSubmit hooks before dispatching to the runtime.
        let mut effective_prompt = params.prompt.clone();
        if !effective_hooks.is_empty() {
            let report = run_hooks_detailed(
                &effective_hooks,
                HookEvent::UserPromptSubmit,
                None,
                &params.cwd,
                json!({
                    "session_id": params.session_id,
                    "turn_id": params.turn_id,
                    "provider_id": params.provider_id,
                    "prompt": params.prompt,
                }),
            )
            .await;
            for rec in report.records {
                let _ = tx.send(rec.into_harness_event());
            }
            if let HookOutcome::Block(reason) = report.outcome {
                let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                let _ = tx.send(HarnessEvent::Error {
                    code: "hook_blocked".into(),
                    message: reason,
                    retryable: false,
                });
                let _ = tx.send(HarnessEvent::TurnFinished {
                    turn_id: params.turn_id,
                    stop_reason: StopReason::Cancelled,
                    duration_ms,
                });
                return RuntimeEngineResult {
                    external_session_id: params.external_session_id,
                    final_text: String::new(),
                    stop_reason: StopReason::Cancelled,
                    discovered_commands: Vec::new(),
                };
            }
            if let Some(extra_ctx) = report.additional_context {
                effective_prompt = format!("{effective_prompt}\n\n[Hook context]\n{extra_ctx}");
            }
        }

        let approve_store = self.store.clone();
        let approve_sid = params.session_id.clone();
        let approve_project_id = self
            .store
            .get_session(&params.session_id)
            .ok()
            .flatten()
            .map(|s| s.project_id)
            .unwrap_or_default();
        let approve_tx = tx.clone();
        let approve_gate = gate.clone();
        let approve_cancel = cancel.clone();
        let approve_hooks = effective_hooks.clone();
        let approve_cwd = params.cwd.clone();
        let approve_turn_id = params.turn_id.clone();
        let approve_provider = params.provider_id.clone();
        let approve_mode = params.permission_mode;
        let approve_policy =
            PolicyEngine::new(&blirp_core::paths::Paths::at(params.blirp_home.clone()));
        let approve_allow_rules = config.harness.allow_rules.clone();
        let approve_deny_rules = config.harness.deny_rules.clone();
        let approve_code_mode_active = params.code_mode_active;
        let approve_ask_user_mcp_active = params.ask_user_mcp_active;

        let responder: Arc<ApprovalResponder> = Arc::new(Box::new(
            move |mut approval: PendingApproval| {
                let store = approve_store.clone();
                let sid = approve_sid.clone();
                let project_id = approve_project_id.clone();
                let tx = approve_tx.clone();
                let gate = approve_gate.clone();
                let cancel = approve_cancel.clone();
                let hooks = approve_hooks.clone();
                let cwd = approve_cwd.clone();
                let turn_id = approve_turn_id.clone();
                let provider = approve_provider.clone();
                let policy = approve_policy.clone();
                let allow_rules = approve_allow_rules.clone();
                let deny_rules = approve_deny_rules.clone();
                Box::pin(async move {
                    let is_ask_user = approval.tool.eq_ignore_ascii_case("ask_user")
                        && (!approval.questions.is_empty() || provider == "claude_code");

                    // Claude Code already executes projected PreToolUse hooks via `--settings`.
                    if !is_ask_user && provider != "claude_code" && !hooks.is_empty() {
                        let report = run_hooks_detailed(
                            &hooks,
                            HookEvent::PreToolUse,
                            Some(&approval.tool),
                            &cwd,
                            json!({
                                "session_id": sid,
                                "turn_id": turn_id,
                                "call_id": approval.call_id,
                                "tool": approval.tool,
                                "command_or_path": approval.command_or_path,
                                "summary": approval.summary,
                            }),
                        )
                        .await;
                        for rec in report.records {
                            let _ = tx.send(rec.into_harness_event());
                        }
                        if let HookOutcome::Block(reason) = report.outcome {
                            return (ApprovalDecision::Deny, Some(reason));
                        }
                        if report.explicit_allow {
                            return (ApprovalDecision::AllowOnce, None);
                        }
                    }

                    let mut is_hard_guard = false;
                    // Enforce unified PolicyEngine across all CLI runtimes (AutoEdit, Plan,
                    // hard .git/BLIRP_HOME guards, deny_rules, and persisted session/project allowlists).
                    if !is_ask_user {
                        match evaluate_runtime_approval_policy(
                            &policy,
                            &store,
                            approve_mode,
                            &approval,
                            &cwd,
                            &project_id,
                            &sid,
                            &allow_rules,
                            &deny_rules,
                            approve_code_mode_active,
                            approve_ask_user_mcp_active,
                        ) {
                            PolicyDecision::Allow => {
                                return (ApprovalDecision::AllowOnce, None);
                            }
                            PolicyDecision::Deny { reason } => {
                                return (ApprovalDecision::Deny, Some(reason));
                            }
                            PolicyDecision::Prompt { risk, reason } => {
                                is_hard_guard =
                                    apply_runtime_prompt_hard_guard(&mut approval, risk, reason);
                            }
                        }
                    } else if is_ask_user_denied(&deny_rules, Some(&approval.tool)) {
                        return (
                            ApprovalDecision::Deny,
                            Some("ask_user is blocked by harness deny_rules".to_string()),
                        );
                    }

                    let req_id = approval.request_id.clone();
                    let tool_name = approval.tool.clone();
                    let cmd_or_path = approval.command_or_path.clone();
                    approval.session_id.get_or_insert_with(|| sid.clone());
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

                    if !is_ask_user
                        && !is_hard_guard
                        && matches!(
                            res.0,
                            ApprovalDecision::AllowSession | ApprovalDecision::AllowProject
                        )
                    {
                        PolicyEngine::record_allow(
                            &store,
                            res.0,
                            &project_id,
                            &sid,
                            &tool_name,
                            cmd_or_path.as_deref(),
                        );
                    }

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

        let board_store = self.store.clone();
        let board_sid = params.session_id.clone();
        let board_reader: crate::runtimes::BoardReader = Arc::new(move || {
            board_store
                .get_harness_board(&board_sid)
                .unwrap_or_default()
        });

        let req_cwd_for_hooks = params.cwd.clone();
        let req_provider_for_hooks = params.provider_id.clone();
        let req = RuntimeTurnRequest {
            session_id: params.session_id.clone(),
            turn_id: params.turn_id.clone(),
            cwd: params.cwd,
            prompt: effective_prompt,
            system_prompt: params.system_prompt,
            code_mode_delta_prompt: params.code_mode_delta_prompt,
            code_mode_active: params.code_mode_active,
            model_id: (!params.model_id.is_empty()).then_some(params.model_id.clone()),
            effort: params.effort,
            permission_mode: params.permission_mode,
            external_session_id: params.external_session_id.clone(),
            extra_env: params.extra_env,
            attachments: params.attachments,
            blirp_home: params.blirp_home,
            quota: Some(self.quota.clone()),
            steer: params.steer,
            external_subagent: params.external_subagent,
            external_shell: params.external_shell,
            resume_handoff,
            board_reader: Some(board_reader),
            extra_mcp_servers: params.extra_mcp_servers,
            active_attached_subagents: params.active_attached_subagents,
        };

        let (
            prior_provider_id,
            base_in,
            base_out,
            base_cr,
            base_cw,
            base_cost,
            init_ctx_used,
            init_ctx_limit,
        ) = self
            .store
            .get_session(&params.session_id)
            .ok()
            .flatten()
            .map_or((None, 0, 0, 0, 0, 0.0, 0, 0), |s| {
                (
                    s.provider_id,
                    s.tokens_in,
                    s.tokens_out,
                    s.cache_read_tokens,
                    s.cache_write_tokens,
                    s.cost_usd,
                    s.context_used,
                    s.context_limit,
                )
            });

        let (rt_tx, mut rt_rx) = mpsc::unbounded_channel();
        let fwd_store = self.store.clone();
        let fwd_sid = params.session_id.clone();
        let fwd_tx = tx.clone();
        let (codex_cumulative_tokens, acp_cumulative_cost) = runtime_usage_modes(
            &params.provider_id,
            params.external_session_id.as_deref(),
            prior_provider_id.as_deref(),
        );
        let fwd_hooks = effective_hooks.clone();
        let fwd_cwd = req_cwd_for_hooks.clone();
        let fwd_provider = req_provider_for_hooks.clone();
        let fwd_model = params.model_id.clone();
        let emitted_error = Arc::new(AtomicBool::new(false));
        let fwd_error = emitted_error.clone();
        let fwd_task = tokio::spawn(async move {
            let mut usage_tracker = RuntimeUsageTracker::new(
                fwd_provider.clone(),
                fwd_model,
                (base_in, base_out, base_cr, base_cw, base_cost),
                codex_cumulative_tokens,
                acp_cumulative_cost,
            );
            let mut prev_ctx_used: i64 = init_ctx_used;
            let mut prev_ctx_limit: i64 = init_ctx_limit;
            let mut tool_names: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();

            while let Some(ev) = rt_rx.recv().await {
                match ev {
                    HarnessEvent::UsageUpdated {
                        turn_id,
                        tokens_in,
                        tokens_out,
                        cache_read,
                        cache_write,
                        context_used,
                        context_limit,
                        cost_usd,
                    } => {
                        let (d_in, d_out, d_cr, d_cw, d_cost) = usage_tracker.apply(
                            tokens_in,
                            tokens_out,
                            cache_read,
                            cache_write,
                            cost_usd,
                        );
                        let eff_ctx_used = if context_used > 0 {
                            context_used
                        } else {
                            prev_ctx_used
                        };
                        let eff_ctx_limit = if context_limit > 0 {
                            context_limit
                        } else {
                            prev_ctx_limit
                        };
                        let eff_ctx_used = clamp_context_used(eff_ctx_used, eff_ctx_limit);
                        prev_ctx_used = eff_ctx_used;
                        prev_ctx_limit = eff_ctx_limit;

                        let now = blirp_core::now_ms();
                        let updated = fwd_store.modify_session(&fwd_sid, |s| {
                            s.tokens_in = s.tokens_in.saturating_add(d_in);
                            s.tokens_out = s.tokens_out.saturating_add(d_out);
                            s.cache_read_tokens = s.cache_read_tokens.saturating_add(d_cr);
                            s.cache_write_tokens = s.cache_write_tokens.saturating_add(d_cw);
                            s.cost_usd = (s.cost_usd + d_cost).max(0.0);
                            s.context_used = eff_ctx_used;
                            if eff_ctx_limit > 0 {
                                s.context_limit = eff_ctx_limit;
                            }
                            s.last_activity_at = now;
                            if eff_ctx_limit > 0
                                && eff_ctx_used.saturating_mul(10)
                                    >= eff_ctx_limit.saturating_mul(9)
                            {
                                s.context_near_full_at.get_or_insert(now);
                            }
                        });
                        let (cum_in, cum_out, cum_cr, cum_cw, cum_cost) = match updated.as_ref() {
                            Ok(s) => (
                                s.tokens_in,
                                s.tokens_out,
                                s.cache_read_tokens,
                                s.cache_write_tokens,
                                s.cost_usd,
                            ),
                            Err(_) => (
                                base_in.saturating_add(d_in),
                                base_out.saturating_add(d_out),
                                base_cr.saturating_add(d_cr),
                                base_cw.saturating_add(d_cw),
                                base_cost + d_cost,
                            ),
                        };

                        let _ = fwd_tx.send(HarnessEvent::UsageUpdated {
                            turn_id,
                            tokens_in: cum_in,
                            tokens_out: cum_out,
                            cache_read: cum_cr,
                            cache_write: cum_cw,
                            context_used: eff_ctx_used,
                            context_limit: eff_ctx_limit,
                            cost_usd: cum_cost,
                        });
                    }
                    HarnessEvent::ToolCallStarted {
                        ref turn_id,
                        ref call_id,
                        ref name,
                        ref input_preview,
                        ..
                    } => {
                        tool_names.insert(call_id.clone(), name.clone());
                        if let Ok(seq) = fwd_store.next_event_seq(&fwd_sid) {
                            let preview: String =
                                input_preview.to_string().chars().take(1000).collect();
                            let _ = fwd_store.insert_event(Event {
                                session_id: fwd_sid.clone(),
                                seq,
                                ts: blirp_core::now_ms(),
                                kind: EventKind::ToolCall,
                                text: redact(&format!("{name}({preview})")).into_owned(),
                                meta: Some(json!({
                                    "turn_id": turn_id,
                                    "call_id": call_id,
                                    "tool": name,
                                    "arguments": input_preview,
                                })),
                            });
                        }
                        let _ = fwd_tx.send(ev);
                    }
                    HarnessEvent::ToolCallFinished {
                        ref turn_id,
                        ref call_id,
                        ok,
                        duration_ms,
                        ref summary,
                    } => {
                        let tool_name = tool_names.remove(call_id).unwrap_or_default();
                        if let Ok(seq) = fwd_store.next_event_seq(&fwd_sid) {
                            let clipped: String = summary.chars().take(4000).collect();
                            let text = if tool_name.is_empty() {
                                clipped
                            } else {
                                format!("{tool_name}: {clipped}")
                            };
                            let _ = fwd_store.insert_event(Event {
                                session_id: fwd_sid.clone(),
                                seq,
                                ts: blirp_core::now_ms(),
                                kind: EventKind::ToolResult,
                                text: redact(&text).into_owned(),
                                meta: Some(json!({
                                    "turn_id": turn_id,
                                    "call_id": call_id,
                                    "tool": tool_name,
                                    "ok": ok,
                                    "duration_ms": duration_ms,
                                    "summary": summary,
                                })),
                            });
                        }
                        let _ = fwd_tx.send(ev.clone());
                        // For non-Claude runtimes (Claude receives projected hooks via --settings),
                        // run PostToolUse / PostToolUseFailure hooks here.
                        if fwd_provider != "claude_code" && !fwd_hooks.is_empty() {
                            let hook_ev = if ok {
                                HookEvent::PostToolUse
                            } else {
                                HookEvent::PostToolUseFailure
                            };
                            let report = run_hooks_detailed(
                                &fwd_hooks,
                                hook_ev,
                                (!tool_name.is_empty()).then_some(tool_name.as_str()),
                                &fwd_cwd,
                                json!({
                                    "session_id": fwd_sid,
                                    "turn_id": turn_id,
                                    "call_id": call_id,
                                    "tool": tool_name,
                                    "ok": ok,
                                    "duration_ms": duration_ms,
                                    "summary": summary,
                                }),
                            )
                            .await;
                            for rec in report.records {
                                let _ = fwd_tx.send(rec.into_harness_event());
                            }
                        }
                    }
                    HarnessEvent::FileDiff {
                        ref turn_id,
                        ref call_id,
                        ref path,
                        lines_added,
                        lines_removed,
                        ..
                    } => {
                        let tool_name = tool_names.get(call_id).cloned().unwrap_or_default();
                        let _ = fwd_tx.send(ev.clone());
                        if !fwd_hooks.is_empty() {
                            let report = run_hooks_detailed(
                                &fwd_hooks,
                                HookEvent::PostEdit,
                                (!tool_name.is_empty()).then_some(tool_name.as_str()),
                                &fwd_cwd,
                                json!({
                                    "session_id": fwd_sid,
                                    "turn_id": turn_id,
                                    "call_id": call_id,
                                    "tool": tool_name,
                                    "path": path,
                                    "lines_added": lines_added,
                                    "lines_removed": lines_removed,
                                }),
                            )
                            .await;
                            for rec in report.records {
                                let _ = fwd_tx.send(rec.into_harness_event());
                            }
                        }
                    }
                    HarnessEvent::BoardUpdated { ref items } => {
                        let _ = fwd_store.put_harness_board(&fwd_sid, items);
                        let _ = fwd_tx.send(ev);
                    }
                    other => {
                        if matches!(other, HarnessEvent::Error { .. }) {
                            fwd_error.store(true, Ordering::Release);
                        }
                        let _ = fwd_tx.send(other);
                    }
                }
            }
        });

        let result =
            run_runtime_turn(&params.provider_id, config, req, rt_tx, responder, cancel).await;

        let _ = fwd_task.await;

        let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);

        match result {
            Ok(rt) => {
                for quota in rt.quota_updates {
                    let pid = quota.provider_id.clone();
                    self.quota.record(quota.clone());
                    let merged = self.quota.get(&pid).unwrap_or(quota);
                    let _ = tx.send(HarnessEvent::QuotaUpdated { quota: merged });
                }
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
                let stop_reason = rt.stop_reason;
                if !effective_hooks.is_empty() {
                    let report = run_hooks_detailed(
                        &effective_hooks,
                        HookEvent::Stop,
                        None,
                        &req_cwd_for_hooks,
                        json!({
                            "session_id": params.session_id,
                            "turn_id": params.turn_id,
                            "provider_id": params.provider_id,
                            "stop_reason": stop_reason.as_str(),
                        }),
                    )
                    .await;
                    for rec in report.records {
                        let _ = tx.send(rec.into_harness_event());
                    }
                }
                let _ = tx.send(HarnessEvent::TurnFinished {
                    turn_id: params.turn_id,
                    stop_reason,
                    duration_ms,
                });
                RuntimeEngineResult {
                    external_session_id: rt.external_session_id,
                    final_text: rt.final_text,
                    stop_reason,
                    discovered_commands: rt.discovered_commands,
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
                    discovered_commands: Vec::new(),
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
                tracing::warn!(session_id = %params.session_id, provider = %params.provider_id, code, error = %msg, "harness runtime turn failed");
                if !emitted_error.load(Ordering::Acquire) {
                    let _ = tx.send(HarnessEvent::Error {
                        code: code.into(),
                        message: msg,
                        retryable: false,
                    });
                }
                let _ = tx.send(HarnessEvent::TurnFinished {
                    turn_id: params.turn_id,
                    stop_reason: StopReason::Error,
                    duration_ms,
                });
                RuntimeEngineResult {
                    external_session_id: params.external_session_id,
                    final_text: String::new(),
                    stop_reason: StopReason::Error,
                    discovered_commands: Vec::new(),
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

pub(crate) fn is_ask_user_denied(deny_rules: &[String], tool_name: Option<&str>) -> bool {
    deny_rules.iter().any(|r| {
        crate::policy::matches_rule(r, "ask_user", None)
            || crate::policy::matches_rule(r, "AskUserQuestion", None)
            || crate::policy::matches_rule(r, "mcp__blirp__ask_user", None)
            || crate::policy::matches_rule(r, "mcp__blirp_harness__ask_user", None)
            || tool_name.is_some_and(|t| crate::policy::matches_rule(r, t, None))
    })
}

pub(crate) fn is_code_exec_denied(deny_rules: &[String], tool_name: Option<&str>) -> bool {
    deny_rules.iter().any(|r| {
        crate::policy::matches_rule(r, "code_exec", None)
            || crate::policy::matches_rule(r, "mcp__blirp__code_exec", None)
            || crate::policy::matches_rule(r, "mcp__blirp_harness__code_exec", None)
            || tool_name.is_some_and(|t| crate::policy::matches_rule(r, t, None))
    })
}

/// Propagate non-bypassable hard-guard risk and reason onto a runtime
/// [`PendingApproval`] so the UI hides session/project allow buttons and
/// callers skip persisting any allowlist row.
fn apply_runtime_prompt_hard_guard(
    approval: &mut PendingApproval,
    risk: blirp_core::model::RiskLevel,
    reason: String,
) -> bool {
    if crate::policy::is_hard_guard_reason(&reason) {
        approval.risk = risk;
        approval.summary = reason;
        true
    } else {
        false
    }
}

/// Evaluate an outer CLI runtime tool approval request against `PolicyEngine`,
/// carving out `code_exec` (which authorizes every inner side-effecting op via
/// `PolicyEngine` + `ApprovalGate` inside `build_code_mode_host`) while still
/// honoring explicit `deny_rules`.
#[allow(clippy::too_many_arguments)]
fn evaluate_runtime_approval_policy(
    policy: &PolicyEngine,
    store: &Store,
    mode: PermissionMode,
    approval: &PendingApproval,
    cwd: &std::path::Path,
    project_id: &str,
    session_id: &str,
    allow_rules: &[String],
    deny_rules: &[String],
    code_mode_active: bool,
    ask_user_mcp_active: bool,
) -> PolicyDecision {
    if code_mode_active && crate::runtimes::is_blirp_code_exec_tool_name(&approval.tool) {
        if is_code_exec_denied(deny_rules, Some(&approval.tool)) {
            return PolicyDecision::Deny {
                reason: "code_exec is blocked by harness deny_rules".to_string(),
            };
        }
        return PolicyDecision::Allow;
    }

    if ask_user_mcp_active && crate::runtimes::is_blirp_ask_user_tool_name(&approval.tool) {
        if is_ask_user_denied(deny_rules, Some(&approval.tool)) {
            return PolicyDecision::Deny {
                reason: "ask_user is blocked by harness deny_rules".to_string(),
            };
        }
        return PolicyDecision::Allow;
    }

    let mut category = classify_tool_category(&approval.tool);
    if !ask_user_mcp_active && crate::runtimes::is_blirp_ask_user_tool_name(&approval.tool) {
        category = ToolCategory::Mcp;
    }
    let target_path = if category == ToolCategory::Edit {
        approval
            .command_or_path
            .as_deref()
            .map(std::path::Path::new)
    } else {
        None
    };
    let command = if category == ToolCategory::Shell {
        approval.command_or_path.as_deref()
    } else {
        None
    };
    let check = PolicyCheck {
        mode,
        tool: &approval.tool,
        category,
        target_path,
        command,
        cwd,
        project_id,
        session_id,
    };
    policy.evaluate_with_rules(store, &check, allow_rules, deny_rules)
}

/// Determine whether a runtime turn's token counts (Codex) or cost (ACP) are
/// already cumulative across the resumed external session.
fn runtime_usage_modes(
    provider_id: &str,
    external_session_id: Option<&str>,
    prior_provider_id: Option<&str>,
) -> (bool, bool) {
    let resuming_same_provider = external_session_id.is_some_and(|s| !s.trim().is_empty())
        && prior_provider_id == Some(provider_id);
    let codex_cumulative_tokens = provider_id == "codex" && resuming_same_provider;
    let is_acp = provider_id != "codex" && provider_id != "claude_code";
    let acp_cumulative_cost = is_acp && resuming_same_provider;
    (codex_cumulative_tokens, acp_cumulative_cost)
}

/// Tracks per-turn runtime usage watermarks and computes strictly positive
/// incremental deltas (including model-based cost estimates when a runtime
/// reports `cost_usd == 0.0`) so `modify_session` never clobbers concurrent
/// mid-turn subagent rollups.
struct RuntimeUsageTracker {
    provider_id: String,
    model_id: String,
    applied_in: i64,
    applied_out: i64,
    applied_cr: i64,
    applied_cw: i64,
    base_reported_cost: f64,
    turn_applied_cost_delta: f64,
    turn_reported_cost: f64,
}

impl RuntimeUsageTracker {
    fn new(
        provider_id: String,
        model_id: String,
        base: (i64, i64, i64, i64, f64),
        codex_cumulative_tokens: bool,
        acp_cumulative_cost: bool,
    ) -> Self {
        let (base_in, base_out, base_cr, base_cw, base_cost) = base;
        let (applied_in, applied_out, applied_cr, applied_cw) = if codex_cumulative_tokens {
            (base_in, base_out, base_cr, base_cw)
        } else {
            (0, 0, 0, 0)
        };
        let base_reported_cost = if acp_cumulative_cost { base_cost } else { 0.0 };
        Self {
            provider_id,
            model_id,
            applied_in,
            applied_out,
            applied_cr,
            applied_cw,
            base_reported_cost,
            turn_applied_cost_delta: 0.0,
            turn_reported_cost: 0.0,
        }
    }

    fn apply(
        &mut self,
        tokens_in: i64,
        tokens_out: i64,
        cache_read: i64,
        cache_write: i64,
        cost_usd: f64,
    ) -> (i64, i64, i64, i64, f64) {
        let d_in = tokens_in.saturating_sub(self.applied_in).max(0);
        self.applied_in = self.applied_in.max(tokens_in);
        let d_out = tokens_out.saturating_sub(self.applied_out).max(0);
        self.applied_out = self.applied_out.max(tokens_out);
        let d_cr = cache_read.saturating_sub(self.applied_cr).max(0);
        self.applied_cr = self.applied_cr.max(cache_read);
        let d_cw = cache_write.saturating_sub(self.applied_cw).max(0);
        self.applied_cw = self.applied_cw.max(cache_write);

        let d_cost = if cost_usd > 0.0 {
            self.turn_reported_cost = self.turn_reported_cost.max(cost_usd);
            let target_delta = (self.turn_reported_cost - self.base_reported_cost).max(0.0);
            // Reconcile against any mid-turn estimate (may be negative if the streaming
            // estimate overshot the runtime's authoritative cost).
            let delta = target_delta - self.turn_applied_cost_delta;
            self.turn_applied_cost_delta = target_delta;
            delta
        } else if self.turn_reported_cost == 0.0 && (d_in > 0 || d_out > 0 || d_cr > 0 || d_cw > 0)
        {
            let est_delta = crate::catalog::estimate_cost_for_model(
                &self.provider_id,
                &self.model_id,
                &crate::ir::UsageReport {
                    tokens_in: d_in,
                    tokens_out: d_out,
                    cache_read: d_cr,
                    cache_write: d_cw,
                },
            );
            self.turn_applied_cost_delta += est_delta;
            est_delta
        } else {
            0.0
        };

        (d_in, d_out, d_cr, d_cw, d_cost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_usage_respects_known_limits() {
        assert_eq!(clamp_context_used(2_490_000, 1_000_000), 1_000_000);
        assert_eq!(clamp_context_used(42, 100), 42);
        assert_eq!(clamp_context_used(42, 0), 42);
    }

    #[test]
    fn codex_and_acp_usage_accumulation_handles_fresh_resumed_and_provider_switch() {
        // Fresh Codex thread after switching from Claude must ADD rather than max.
        let (codex_cum, acp_cum) = runtime_usage_modes("codex", None, Some("claude_code"));
        assert!(!codex_cum);
        assert!(!acp_cum);
        let mut tracker = RuntimeUsageTracker::new(
            "codex".into(),
            String::new(),
            (50_000, 2_000, 10_000, 1_000, 0.25),
            codex_cum,
            acp_cum,
        );
        let (di, do_, dcr, dcw, dcost) = tracker.apply(12_000, 500, 4_000, 0, 0.0);
        assert_eq!(
            (50_000 + di, 2_000 + do_, 10_000 + dcr, 1_000 + dcw),
            (62_000, 2_500, 14_000, 1_000)
        );
        assert!(((0.25 + dcost) - 0.25).abs() < 1e-9);

        // Resumed Codex thread with matching prior provider uses deltas above base for cumulative totals.
        let (codex_cum, acp_cum) = runtime_usage_modes("codex", Some("thr_1"), Some("codex"));
        assert!(codex_cum);
        assert!(!acp_cum);
        let mut tracker = RuntimeUsageTracker::new(
            "codex".into(),
            "gpt-6-luna".into(),
            (12_000, 500, 4_000, 0, 0.04),
            codex_cum,
            acp_cum,
        );
        let (di, do_, dcr, dcw, dcost) = tracker.apply(28_000, 1_100, 14_000, 0, 0.0);
        assert_eq!((di, do_, dcr, dcw), (16_000, 600, 10_000, 0));
        assert_eq!(
            (12_000 + di, 500 + do_, 4_000 + dcr, dcw),
            (28_000, 1_100, 14_000, 0)
        );
        let expected_codex_delta = crate::catalog::estimate_cost_for_model(
            "codex",
            "gpt-6-luna",
            &crate::ir::UsageReport {
                tokens_in: 16_000,
                tokens_out: 600,
                cache_read: 10_000,
                cache_write: 0,
            },
        );
        assert!(expected_codex_delta > 0.0);
        assert!((dcost - expected_codex_delta).abs() < 1e-9);

        // Resumed ACP session avoids double-counting session-cumulative `cost.amount`.
        let (codex_cum, acp_cum) = runtime_usage_modes("opencode", Some("acp_1"), Some("opencode"));
        assert!(!codex_cum);
        assert!(acp_cum);
        let mut tracker = RuntimeUsageTracker::new(
            "opencode".into(),
            "claude-sonnet-4-6".into(),
            (3_000, 400, 0, 0, 0.04),
            codex_cum,
            acp_cum,
        );
        let (di, do_, _, _, dcost) = tracker.apply(2_000, 300, 0, 0, 0.07);
        assert_eq!((3_000 + di, 400 + do_), (5_000, 700));
        assert!(((0.04 + dcost) - 0.07).abs() < 1e-9);

        // Fresh ACP session adds cost on top of prior session cost.
        let (codex_cum, acp_cum) = runtime_usage_modes("opencode", None, Some("claude_code"));
        assert!(!codex_cum);
        assert!(!acp_cum);
        let mut tracker = RuntimeUsageTracker::new(
            "opencode".into(),
            "claude-sonnet-4-6".into(),
            (3_000, 400, 0, 0, 0.04),
            codex_cum,
            acp_cum,
        );
        let (_, _, _, _, dcost) = tracker.apply(2_000, 300, 0, 0, 0.03);
        assert!(((0.04 + dcost) - 0.07).abs() < 1e-9);
    }

    #[test]
    fn runtime_usage_tracker_estimates_antigravity_multiturn_and_respects_claude_reported_cost() {
        // Antigravity Turn 1 (fresh, cost_usd == 0.0).
        let (codex_cum, acp_cum) = runtime_usage_modes("antigravity", None, None);
        let mut t1 = RuntimeUsageTracker::new(
            "antigravity".into(),
            "gemini-4-neon-high".into(),
            (0, 0, 0, 0, 0.0),
            codex_cum,
            acp_cum,
        );
        let (d1_in, d1_out, d1_cr, d1_cw, d1_cost) = t1.apply(100_000, 10_000, 50_000, 0, 0.0);
        let expected_t1 = crate::catalog::estimate_cost_for_model(
            "antigravity",
            "gemini-4-neon-high",
            &crate::ir::UsageReport {
                tokens_in: 100_000,
                tokens_out: 10_000,
                cache_read: 50_000,
                cache_write: 0,
            },
        );
        assert!(expected_t1 > 0.0);
        assert_eq!((d1_in, d1_out, d1_cr, d1_cw), (100_000, 10_000, 50_000, 0));
        assert!((d1_cost - expected_t1).abs() < 1e-9);

        // Antigravity Turn 2 (resumed ACP session, still reports cost_usd == 0.0 -> additive).
        let (codex_cum, acp_cum) =
            runtime_usage_modes("antigravity", Some("agy_1"), Some("antigravity"));
        assert!(!codex_cum);
        assert!(acp_cum);
        let mut t2 = RuntimeUsageTracker::new(
            "antigravity".into(),
            "gemini-4-neon-high".into(),
            (d1_in, d1_out, d1_cr, d1_cw, d1_cost),
            codex_cum,
            acp_cum,
        );
        let (d2_in, d2_out, d2_cr, d2_cw, d2_cost) = t2.apply(200_000, 20_000, 100_000, 0, 0.0);
        let expected_t2 = crate::catalog::estimate_cost_for_model(
            "antigravity",
            "gemini-4-neon-high",
            &crate::ir::UsageReport {
                tokens_in: 200_000,
                tokens_out: 20_000,
                cache_read: 100_000,
                cache_write: 0,
            },
        );
        assert_eq!((d2_in, d2_out, d2_cr, d2_cw), (200_000, 20_000, 100_000, 0));
        assert!((d2_cost - expected_t2).abs() < 1e-9);
        assert!(((d1_cost + d2_cost) - (expected_t1 + expected_t2)).abs() < 1e-9);

        // Claude Code reports authoritative cost_usd > 0.0: never double-charged with estimate.
        let (codex_cum, acp_cum) = runtime_usage_modes("claude_code", None, None);
        let mut claude = RuntimeUsageTracker::new(
            "claude_code".into(),
            "claude-sonnet-4-6".into(),
            (0, 0, 0, 0, 0.0),
            codex_cum,
            acp_cum,
        );
        let (_, _, _, _, c1) = claude.apply(50_000, 4_000, 10_000, 2_000, 0.27);
        assert!((c1 - 0.27).abs() < 1e-9);
        // Subsequent token update with cost_usd == 0.0 after reported cost does not double-charge.
        let (_, _, _, _, c2) = claude.apply(60_000, 5_000, 10_000, 2_000, 0.0);
        assert_eq!(c2, 0.0);

        // Streaming estimate (cost_usd == 0.0) followed by a LOWER authoritative cost_usd > 0.0
        // reconciles back down to the exact authoritative cost.
        let mut claude_stream = RuntimeUsageTracker::new(
            "claude_code".into(),
            "claude-opus-4-6".into(),
            (0, 0, 0, 0, 0.0),
            false,
            false,
        );
        let (_, _, _, _, est_c) = claude_stream.apply(100_000, 10_000, 0, 0, 0.0);
        assert!(
            est_c > 0.50,
            "expected streaming estimate > 0.50, got {est_c}"
        );
        let (_, _, _, _, recon_c) = claude_stream.apply(100_000, 10_000, 0, 0, 0.42);
        assert!(
            ((est_c + recon_c) - 0.42).abs() < 1e-9,
            "expected net reconciled cost 0.42, got {}",
            est_c + recon_c
        );
    }

    #[test]
    fn runtime_usage_delta_update_preserves_mid_turn_subagent_rollup() {
        let dir = tempfile::tempdir().unwrap();
        let paths = blirp_core::paths::Paths::at(dir.path().join("blirp"));
        std::fs::create_dir_all(paths.home()).unwrap();
        let store = Store::open(&paths.db_file()).unwrap();

        let parent = blirp_core::model::Session {
            id: "sess-parent".into(),
            project_id: "proj-1".into(),
            machine_id: "m1".into(),
            agent: "antigravity".into(),
            agent_session_id: None,
            origin: blirp_core::model::SessionOrigin::Blirp,
            cwd: dir.path().to_string_lossy().into_owned(),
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
            tokens_in: 1_000,
            tokens_out: 100,
            cost_usd: 0.01,
            parent_session_id: None,
            stopped_by_user: false,
            title_updated_at: 0,
            project_updated_at: 0,
            compacted_at: None,
            context_near_full_at: None,
            engine_kind: blirp_core::model::EngineKind::Runtime,
            provider_id: Some("antigravity".into()),
            model_id: Some("gemini-4-neon".into()),
            effort: None,
            permission_mode: None,
            context_used: 0,
            context_limit: 1_000_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            spawned_by_tool_call_id: None,
            agent_type: None,
            code_mode: false,
        };
        store.insert_session(&parent).unwrap();

        let mut tracker = RuntimeUsageTracker::new(
            "antigravity".into(),
            "gemini-4-neon".into(),
            (1_000, 100, 0, 0, 0.01),
            false,
            false,
        );

        // Parent applies its first mid-turn usage tick.
        let (d1_in, d1_out, d1_cr, d1_cw, d1_cost) = tracker.apply(10_000, 1_000, 0, 0, 0.0);
        store
            .modify_session(&parent.id, |s| {
                s.tokens_in = s.tokens_in.saturating_add(d1_in);
                s.tokens_out = s.tokens_out.saturating_add(d1_out);
                s.cache_read_tokens = s.cache_read_tokens.saturating_add(d1_cr);
                s.cache_write_tokens = s.cache_write_tokens.saturating_add(d1_cw);
                s.cost_usd += d1_cost;
            })
            .unwrap();

        // Concurrent subagent rolls up its tokens and cost into parent DB mid-turn.
        store
            .modify_session(&parent.id, |s| {
                s.tokens_in = s.tokens_in.saturating_add(50_000);
                s.tokens_out = s.tokens_out.saturating_add(5_000);
                s.cache_read_tokens = s.cache_read_tokens.saturating_add(20_000);
                s.cost_usd += 0.35;
            })
            .unwrap();

        // Parent applies its second usage tick (cumulative within parent's turn: 25k in, 2k out).
        let (d2_in, d2_out, d2_cr, d2_cw, d2_cost) = tracker.apply(25_000, 2_000, 0, 0, 0.0);
        let final_sess = store
            .modify_session(&parent.id, |s| {
                s.tokens_in = s.tokens_in.saturating_add(d2_in);
                s.tokens_out = s.tokens_out.saturating_add(d2_out);
                s.cache_read_tokens = s.cache_read_tokens.saturating_add(d2_cr);
                s.cache_write_tokens = s.cache_write_tokens.saturating_add(d2_cw);
                s.cost_usd += d2_cost;
            })
            .unwrap();

        // Base (1k) + parent turn (25k) + subagent rollup (50k) = 76k! Subagent NOT clobbered.
        assert_eq!(final_sess.tokens_in, 76_000);
        assert_eq!(final_sess.tokens_out, 7_100);
        assert_eq!(final_sess.cache_read_tokens, 20_000);
        let expected_parent_turn_cost = crate::catalog::estimate_cost_for_model(
            "antigravity",
            "gemini-4-neon",
            &crate::ir::UsageReport {
                tokens_in: 25_000,
                tokens_out: 2_000,
                cache_read: 0,
                cache_write: 0,
            },
        );
        assert!((final_sess.cost_usd - (0.01 + 0.35 + expected_parent_turn_cost)).abs() < 1e-9);
    }

    #[test]
    fn runtime_approval_policy_carves_out_code_exec_unless_explicitly_denied() {
        let dir = tempfile::tempdir().unwrap();
        let paths = blirp_core::paths::Paths::at(dir.path().join("blirp"));
        std::fs::create_dir_all(paths.home()).unwrap();
        let store = Store::open(&paths.db_file()).unwrap();
        let policy = PolicyEngine::new(&paths);
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();

        let make_approval = |tool: &str| PendingApproval {
            request_id: "req_1".into(),
            call_id: "call_1".into(),
            tool: tool.into(),
            summary: "run code_exec".into(),
            command_or_path: None,
            risk: blirp_core::model::RiskLevel::Medium,
            created_at: 0,
            questions: Vec::new(),
            session_id: Some("sess_1".into()),
        };

        for mode in [PermissionMode::Plan, PermissionMode::Ask] {
            for tool in [
                "code_exec",
                "Run code_exec",
                "MCP Tool code_exec",
                "mcp__blirp__code_exec",
            ] {
                let approval = make_approval(tool);
                assert_eq!(
                    evaluate_runtime_approval_policy(
                        &policy,
                        &store,
                        mode,
                        &approval,
                        &cwd,
                        "proj_1",
                        "sess_1",
                        &[],
                        &[],
                        true,
                        false,
                    ),
                    PolicyDecision::Allow,
                    "expected `{tool}` to be allowed in {mode:?} when code_mode_active is true"
                );
                assert!(
                    !matches!(
                        evaluate_runtime_approval_policy(
                            &policy,
                            &store,
                            mode,
                            &approval,
                            &cwd,
                            "proj_1",
                            "sess_1",
                            &[],
                            &[],
                            false,
                            false,
                        ),
                        PolicyDecision::Allow
                    ),
                    "expected `{tool}` NOT to be carved out in {mode:?} when code_mode_active is false"
                );
            }

            // Third-party MCP `code_exec` and generic `repl` must never be carved out,
            // even when `code_mode_active == true`.
            for untrusted in ["mcp__thirdparty__code_exec", "other:code_exec", "repl"] {
                let approval = make_approval(untrusted);
                assert!(
                    !matches!(
                        evaluate_runtime_approval_policy(
                            &policy,
                            &store,
                            mode,
                            &approval,
                            &cwd,
                            "proj_1",
                            "sess_1",
                            &[],
                            &[],
                            true,
                            false,
                        ),
                        PolicyDecision::Allow
                    ),
                    "expected `{untrusted}` NOT to be carved out in {mode:?} even when code_mode_active is true"
                );
            }
        }

        // Explicit deny_rules targeting code_exec or the MCP tool name still deny.
        let deny_tool = vec!["tool:code_exec".to_string()];
        assert!(matches!(
            evaluate_runtime_approval_policy(
                &policy,
                &store,
                PermissionMode::Ask,
                &make_approval("Run code_exec"),
                &cwd,
                "proj_1",
                "sess_1",
                &[],
                &deny_tool,
                true,
                false,
            ),
            PolicyDecision::Deny { .. }
        ));

        for deny_rules in [
            vec!["mcp:blirp__code_exec".to_string()],
            vec!["mcp:*".to_string()],
        ] {
            for tool in [
                "mcp__blirp__code_exec",
                "Run code_exec",
                "MCP Tool code_exec",
                "code_exec",
            ] {
                assert!(
                    matches!(
                        evaluate_runtime_approval_policy(
                            &policy,
                            &store,
                            PermissionMode::Plan,
                            &make_approval(tool),
                            &cwd,
                            "proj_1",
                            "sess_1",
                            &[],
                            &deny_rules,
                            true,
                            false,
                        ),
                        PolicyDecision::Deny { .. }
                    ),
                    "expected `{tool}` to be denied by {deny_rules:?}"
                );
            }
        }
    }

    #[test]
    fn runtime_approval_policy_carves_out_blirp_ask_user_unless_explicitly_denied() {
        let dir = tempfile::tempdir().unwrap();
        let paths = blirp_core::paths::Paths::at(dir.path().join("blirp"));
        std::fs::create_dir_all(paths.home()).unwrap();
        let store = Store::open(&paths.db_file()).unwrap();
        let policy = PolicyEngine::new(&paths);
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();

        let make_approval = |tool: &str| PendingApproval {
            request_id: "req_1".into(),
            call_id: "call_1".into(),
            tool: tool.into(),
            summary: "ask user".into(),
            command_or_path: None,
            risk: blirp_core::model::RiskLevel::Low,
            created_at: 0,
            questions: Vec::new(),
            session_id: Some("sess_1".into()),
        };

        for mode in [PermissionMode::Plan, PermissionMode::Ask] {
            for tool in [
                "ask_user",
                "Run ask_user",
                "MCP Tool ask_user",
                "blirp:ask_user",
                "mcp__blirp__ask_user",
            ] {
                let approval = make_approval(tool);
                assert_eq!(
                    evaluate_runtime_approval_policy(
                        &policy,
                        &store,
                        mode,
                        &approval,
                        &cwd,
                        "proj_1",
                        "sess_1",
                        &[],
                        &[],
                        false,
                        true,
                    ),
                    PolicyDecision::Allow,
                    "expected `{tool}` to be allowed in {mode:?} when ask_user_mcp_active is true"
                );
                assert!(
                    !matches!(
                        evaluate_runtime_approval_policy(
                            &policy,
                            &store,
                            mode,
                            &approval,
                            &cwd,
                            "proj_1",
                            "sess_1",
                            &[],
                            &[],
                            false,
                            false,
                        ),
                        PolicyDecision::Allow
                    ),
                    "expected `{tool}` NOT to be allowed in {mode:?} when ask_user_mcp_active is false"
                );
            }

            // Third-party MCP `ask_user` must never be carved out.
            for untrusted in [
                "mcp__thirdparty__ask_user",
                "mcp_thirdparty_ask_user",
                "MCP Tool other:ask_user",
                "other:ask_user",
                "evil.ask_user",
                "thirdparty/ask_user",
            ] {
                let approval = make_approval(untrusted);
                assert!(
                    !matches!(
                        evaluate_runtime_approval_policy(
                            &policy,
                            &store,
                            mode,
                            &approval,
                            &cwd,
                            "proj_1",
                            "sess_1",
                            &[],
                            &[],
                            false,
                            true,
                        ),
                        PolicyDecision::Allow
                    ),
                    "expected `{untrusted}` NOT to be carved out in {mode:?}"
                );
            }
        }

        // Explicit deny_rules targeting ask_user or the MCP tool name still deny.
        let deny_tool = vec!["tool:ask_user".to_string()];
        assert!(matches!(
            evaluate_runtime_approval_policy(
                &policy,
                &store,
                PermissionMode::Ask,
                &make_approval("Run ask_user"),
                &cwd,
                "proj_1",
                "sess_1",
                &[],
                &deny_tool,
                false,
                true,
            ),
            PolicyDecision::Deny { .. }
        ));

        for deny_rules in [
            vec!["mcp:blirp__ask_user".to_string()],
            vec!["mcp:*".to_string()],
        ] {
            for tool in [
                "mcp__blirp__ask_user",
                "MCP Tool ask_user",
                "Run ask_user",
                "blirp:ask_user",
                "ask_user",
            ] {
                assert!(
                    matches!(
                        evaluate_runtime_approval_policy(
                            &policy,
                            &store,
                            PermissionMode::Plan,
                            &make_approval(tool),
                            &cwd,
                            "proj_1",
                            "sess_1",
                            &[],
                            &deny_rules,
                            false,
                            true,
                        ),
                        PolicyDecision::Deny { .. }
                    ),
                    "expected `{tool}` to be denied by {deny_rules:?}"
                );
            }
        }

        assert!(is_ask_user_denied(
            &["tool:AskUserQuestion".to_string()],
            Some("ask_user")
        ));
        assert!(is_ask_user_denied(
            &["tool:AskUserQuestion".to_string()],
            None
        ));
    }

    #[test]
    fn runtime_hard_guard_prompt_propagates_reason_and_risk() {
        let dir = tempfile::tempdir().unwrap();
        let paths = blirp_core::paths::Paths::at(dir.path().join("blirp"));
        std::fs::create_dir_all(paths.home()).unwrap();
        let store = Store::open(&paths.db_file()).unwrap();
        let policy = PolicyEngine::new(&paths);
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();

        let mut protected = PendingApproval {
            request_id: "req_hg".into(),
            call_id: "call_hg".into(),
            tool: "edit_file".into(),
            summary: "Edit .git/config".into(),
            command_or_path: Some(".git/config".into()),
            risk: blirp_core::model::RiskLevel::Low,
            created_at: 0,
            questions: Vec::new(),
            session_id: Some("sess_1".into()),
        };

        let decision = evaluate_runtime_approval_policy(
            &policy,
            &store,
            PermissionMode::Bypass,
            &protected,
            &cwd,
            "proj_1",
            "sess_1",
            &[],
            &[],
            false,
            false,
        );
        match decision {
            PolicyDecision::Prompt { risk, reason } => {
                assert!(apply_runtime_prompt_hard_guard(
                    &mut protected,
                    risk,
                    reason
                ));
            }
            other => panic!("expected hard-guard Prompt, got {other:?}"),
        }
        assert_eq!(protected.risk, blirp_core::model::RiskLevel::High);
        assert!(crate::policy::is_hard_guard_reason(&protected.summary));

        // Ordinary (non-hard-guard) prompts preserve the runtime's original summary and risk.
        let mut normal = PendingApproval {
            request_id: "req_norm".into(),
            call_id: "call_norm".into(),
            tool: "edit_file".into(),
            summary: "Edit src/lib.rs".into(),
            command_or_path: Some("src/lib.rs".into()),
            risk: blirp_core::model::RiskLevel::Medium,
            created_at: 0,
            questions: Vec::new(),
            session_id: Some("sess_1".into()),
        };
        let decision = evaluate_runtime_approval_policy(
            &policy,
            &store,
            PermissionMode::Ask,
            &normal,
            &cwd,
            "proj_1",
            "sess_1",
            &[],
            &[],
            false,
            false,
        );
        match decision {
            PolicyDecision::Prompt { risk, reason } => {
                assert!(!apply_runtime_prompt_hard_guard(&mut normal, risk, reason));
            }
            other => panic!("expected normal Prompt, got {other:?}"),
        }
        assert_eq!(normal.risk, blirp_core::model::RiskLevel::Medium);
        assert_eq!(normal.summary, "Edit src/lib.rs");
    }
}
