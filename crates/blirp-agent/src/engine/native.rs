//! `NativeEngine`: streaming multi-provider ReAct agent loop with parallel
//! read-only tool execution, serial mutating execution, policy/approval gates,
//! exponential backoff retry, usage/cost persistence, and auto-compaction.

use crate::catalog::{estimate_cost, is_native_provider, lookup_model};
use crate::compact::{self, estimate_messages_tokens};
use crate::hooks::{HookOutcome, collect_effective_hooks, run_hooks_detailed};
use crate::ir::{
    CanonicalMessage, CanonicalRole, CompletionRequest, ContentPart, ProviderDelta, UsageReport,
};
use crate::policy::{ApprovalGate, PolicyCheck, PolicyDecision, PolicyEngine};
use crate::providers::{self, ProviderError};
use crate::tools::{SubagentSpawner, ToolContext, ToolOutput, ToolRegistry};
use blirp_core::config::{Config, HookEvent};
use blirp_core::model::{
    ApprovalDecision, EffortLevel, Event, EventKind, HarnessEvent, PendingApproval, PermissionMode,
    RecordStatus, StopReason, SwitchMode,
};
use blirp_core::paths::Paths;
use blirp_core::redact::{redact, redact_json};
use blirp_core::secrets::resolve_provider_secret;
use blirp_core::store::{RecordFilter, Store, StoredTurn};
use serde_json::{Value as JsonValue, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const MAX_REACT_STEPS: usize = 40;
const MAX_PARALLEL_READ_TOOLS: usize = 8;
const MAX_RETRY_ATTEMPTS: usize = 3;

/// A user steering message queued mid-turn for [`NativeEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteeringMessage {
    pub text: String,
    pub attachments: Vec<String>,
    pub kind: crate::runtimes::SteerKind,
    pub already_emitted: bool,
}

/// Parameters for executing one turn in [`NativeEngine`].
pub struct NativeTurnParams {
    pub session_id: String,
    pub project_id: String,
    pub turn_id: String,
    pub cwd: PathBuf,
    pub provider_id: String,
    pub model_id: String,
    pub effort: EffortLevel,
    pub permission_mode: PermissionMode,
    pub prompt: String,
    pub attachments: Vec<String>,
    pub inject_memory: bool,
    pub handoff_prefix: Option<String>,
    pub steering_queue: Arc<Mutex<Vec<SteeringMessage>>>,
    pub subagent_spawner: Option<SubagentSpawner>,
    pub spawn_agent_hint: Option<String>,
    pub external_shell: Option<crate::runtimes::ExternalShellCallback>,
    pub register_bg_shell_cancel: Option<crate::tools::BackgroundShellRegistrar>,
    pub allowed_tools: Option<Vec<String>>,
    pub system_prompt_override: Option<String>,
    pub code_mode: bool,
    pub code_mode_runtime: Option<Arc<crate::code_mode::CodeModeRuntime>>,
    pub extra_env: Vec<(String, String)>,
}

/// Result of one completed turn in [`NativeEngine`].
#[derive(Debug, Clone)]
pub struct NativeTurnResult {
    pub final_text: String,
    pub stop_reason: StopReason,
}

/// Core ReAct execution engine for native API providers.
pub struct NativeEngine {
    pub paths: Paths,
    pub store: Arc<Store>,
    pub http: reqwest::Client,
    pub tools: ToolRegistry,
    pub policy: PolicyEngine,
}

/// Render the project's brief and active records into a single memory block
/// capped at `config.memory.inject_max_chars`. Returns `None` for chat buckets
/// or projects with no memory yet.
pub fn render_project_memory_block(
    store: &Store,
    config: &Config,
    project_id: &str,
) -> Option<String> {
    if let Ok(Some(proj)) = store.get_project(project_id)
        && proj.chats
    {
        return None;
    }
    let max_chars = config.memory.inject_max_chars as usize;
    let mut mem = String::new();
    if let Ok(Some(brief)) = store.get_brief(project_id)
        && !brief.body_md.trim().is_empty()
    {
        mem.push_str(brief.body_md.trim());
        mem.push_str("\n\n");
    }
    if let Ok(records) = store.list_records(
        project_id,
        &RecordFilter {
            status: Some(RecordStatus::Active),
            kind: None,
        },
    ) && !records.is_empty()
    {
        mem.push_str("## Active records\n");
        for r in records.iter().take(20) {
            mem.push_str(&format!("- [{}] {}: {}\n", r.kind, r.title, r.body));
        }
    }
    let trimmed = mem.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clipped: String = trimmed.chars().take(max_chars).collect();
    Some(format!("# blirp memory\n\n{clipped}"))
}

impl NativeEngine {
    pub fn new(
        paths: Paths,
        store: Arc<Store>,
        http: reqwest::Client,
        tools: ToolRegistry,
    ) -> Self {
        let policy = PolicyEngine::new(&paths);
        Self {
            paths,
            store,
            http,
            tools,
            policy,
        }
    }

    fn build_user_message(
        &self,
        session_id: &str,
        cwd: &Path,
        text: &str,
        attachments: &[String],
        handoff_prefix: Option<&str>,
    ) -> CanonicalMessage {
        let mut user_parts = Vec::new();
        let mut prompt_text = String::new();
        if let Some(handoff) = handoff_prefix
            && !handoff.trim().is_empty()
        {
            prompt_text.push_str(handoff.trim());
            prompt_text.push_str("\n\n");
        }
        prompt_text.push_str(text);
        prompt_text = crate::runtimes::format_prompt_with_attachments(&prompt_text, attachments);
        let mut attached_images = Vec::new();
        for att in attachments {
            if let Some((_path, media_type, base64)) =
                crate::runtimes::load_runtime_image_attachment(
                    cwd,
                    self.paths.home(),
                    session_id,
                    att,
                )
            {
                attached_images.push(ContentPart::Image {
                    media_type: media_type.to_string(),
                    base64,
                });
            }
        }
        user_parts.push(ContentPart::Text { text: prompt_text });
        user_parts.extend(attached_images);
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: user_parts,
        }
    }

    /// Execute one full user turn (potentially spanning multiple ReAct tool steps).
    pub async fn run_turn(
        &self,
        config: &Config,
        params: NativeTurnParams,
        gate: Arc<ApprovalGate>,
        tx: mpsc::UnboundedSender<HarnessEvent>,
        cancel: CancellationToken,
    ) -> NativeTurnResult {
        let turn_started = Instant::now();
        let _ = tx.send(HarnessEvent::TurnStarted {
            turn_id: params.turn_id.clone(),
            provider_id: params.provider_id.clone(),
            model_id: params.model_id.clone(),
            effort: params.effort,
        });

        // Build and persist the user turn.
        let user_msg = self.build_user_message(
            &params.session_id,
            &params.cwd,
            &params.prompt,
            &params.attachments,
            params.handoff_prefix.as_deref(),
        );

        let mut messages = self.load_messages(&params.session_id);
        let segment_id = blirp_core::new_id();
        let mut last_turn_seq = self.persist_turn(
            &params.session_id,
            &segment_id,
            &params.provider_id,
            &params.model_id,
            &user_msg,
        );
        messages.push(user_msg);

        self.persist_event(
            &params.session_id,
            EventKind::User,
            &params.prompt,
            Some(json!({
                "turn_id": params.turn_id,
                "turn_seq": last_turn_seq,
                "attachments": params.attachments,
            })),
        );

        let system_dynamic = self.build_dynamic_system_prompt(
            config,
            &params.project_id,
            &params.cwd,
            params.inject_memory,
        );
        let mut tool_specs = self.tools.specs_for_cwd(Some(&params.cwd)).await;
        if let Some(ref allowed) = params.allowed_tools {
            tool_specs.retain(|spec| allowed.iter().any(|name| name == &spec.name));
        }
        if params.subagent_spawner.is_none() {
            tool_specs.retain(|spec| !is_spawn_agent_tool(&spec.name));
        } else if let Some(ref hint) = params.spawn_agent_hint
            && let Some(spec) = tool_specs.iter_mut().find(|s| s.name == "spawn_agent")
        {
            spec.description = crate::tools::spawn_agent_description(Some(hint));
        }
        let catalog_specs = Arc::new(tool_specs.clone());
        let code_mode_active = params.code_mode && params.code_mode_runtime.is_some();
        if code_mode_active {
            tool_specs = vec![crate::code_mode::code_exec_tool_spec()];
        }
        let mut system_static = params
            .system_prompt_override
            .clone()
            .unwrap_or_else(|| crate::harness_rules::native_static_system_prompt(config));
        if code_mode_active {
            system_static.push_str("\n\n");
            system_static.push_str(crate::code_mode::CODE_MODE_SYSTEM_RULES);
        }
        let mut active_provider = params.provider_id.clone();
        let mut active_model = params.model_id.clone();
        let mut model_spec = lookup_model(&active_provider, &active_model);
        let mut context_limit = model_spec.as_ref().map_or_else(
            || crate::catalog::infer_context_limit(&active_provider, &active_model),
            |m| m.context_limit,
        );
        let mut max_output_tokens = model_spec
            .as_ref()
            .and_then(|m| u32::try_from(m.max_output_tokens).ok())
            .unwrap_or_else(|| {
                u32::try_from(crate::catalog::infer_max_output_tokens(
                    &active_provider,
                    &active_model,
                ))
                .unwrap_or(16_384)
            });

        let (mut secret, _, _) = resolve_provider_secret(&self.paths, &active_provider);
        let mut final_text = String::new();
        let mut stop_reason = StopReason::EndTurn;

        for _step in 0..MAX_REACT_STEPS {
            if cancel.is_cancelled() {
                stop_reason = StopReason::Cancelled;
                break;
            }

            // Enforce per-session spend cap before each model call.
            if config.harness.max_session_usd > 0.0
                && let Ok(Some(sess)) = self.store.get_session(&params.session_id)
                && sess.cost_usd >= config.harness.max_session_usd
            {
                let _ = tx.send(HarnessEvent::Error {
                    code: "budget_exceeded".into(),
                    message: format!(
                        "Session spend (${:.4}) reached configured max_session_usd (${:.4}).",
                        sess.cost_usd, config.harness.max_session_usd
                    ),
                    retryable: false,
                });
                stop_reason = StopReason::Error;
                break;
            }

            // Inject any user steering messages queued mid-turn before calling the model,
            // framed with blirp's continuation header + live task checklist so the model
            // treats them as addenda without dropping earlier uncompleted items.
            let board_items = self
                .store
                .get_harness_board(&params.session_id)
                .unwrap_or_default();
            let steered: Vec<SteeringMessage> = {
                let mut q = params
                    .steering_queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                std::mem::take(&mut *q)
            };
            let mut coalesced: Vec<SteeringMessage> = Vec::with_capacity(steered.len());
            for s in steered {
                if s.kind == crate::runtimes::SteerKind::SystemNotice
                    && let Some(prev) = coalesced.last_mut()
                    && prev.kind == crate::runtimes::SteerKind::SystemNotice
                    && s.attachments.is_empty()
                    && prev.attachments.is_empty()
                {
                    if !s.text.trim().is_empty() {
                        if !prev.text.trim().is_empty() {
                            prev.text.push_str("\n\n---\n\n");
                        }
                        prev.text.push_str(&s.text);
                    }
                    continue;
                }
                coalesced.push(s);
            }
            for s in coalesced {
                let framed_text = match s.kind {
                    crate::runtimes::SteerKind::SystemNotice => {
                        let framed = crate::context::format_subagent_notification_steer(
                            &s.text,
                            None,
                            &board_items,
                            false,
                        );
                        if framed.is_empty() {
                            s.text.clone()
                        } else {
                            framed
                        }
                    }
                    crate::runtimes::SteerKind::User => {
                        crate::context::format_mid_turn_steer(&s.text, None, &board_items, false)
                    }
                };
                let steer_msg = self.build_user_message(
                    &params.session_id,
                    &params.cwd,
                    &framed_text,
                    &s.attachments,
                    None,
                );
                last_turn_seq = self.persist_turn(
                    &params.session_id,
                    &segment_id,
                    &active_provider,
                    &active_model,
                    &steer_msg,
                );
                messages.push(steer_msg);
                self.persist_event(
                    &params.session_id,
                    EventKind::User,
                    &s.text,
                    Some(if s.attachments.is_empty() {
                        json!({ "steer": true })
                    } else {
                        json!({ "attachments": s.attachments, "steer": true })
                    }),
                );
            }

            let step_system_dynamic = match crate::context::render_board_reminder(&board_items) {
                Some(reminder) => format!("{system_dynamic}\n\n{reminder}"),
                None => system_dynamic.clone(),
            };
            let request_messages = crate::context::microcompact_messages(&messages);

            let req = CompletionRequest {
                model_id: active_model.clone(),
                system_static: system_static.clone(),
                system_dynamic: step_system_dynamic,
                messages: request_messages,
                tools: tool_specs.clone(),
                max_tokens: max_output_tokens,
                effort: params.effort,
                temperature: None,
            };

            let step_outcome = self
                .stream_with_retry(
                    config,
                    &active_provider,
                    secret.as_deref(),
                    &req,
                    &params.turn_id,
                    &tx,
                    cancel.clone(),
                )
                .await;

            let (step, used_provider, used_model) = match step_outcome {
                Ok(s) => s,
                Err(ProviderError::Cancelled) => {
                    stop_reason = StopReason::Cancelled;
                    break;
                }
                Err(err) => {
                    let _ = tx.send(HarnessEvent::Error {
                        code: err.code().into(),
                        message: err.to_string(),
                        retryable: err.is_retryable(),
                    });
                    stop_reason = StopReason::Error;
                    break;
                }
            };

            if used_provider != active_provider || used_model != active_model {
                active_provider = used_provider;
                active_model = used_model;
                model_spec = lookup_model(&active_provider, &active_model);
                context_limit = model_spec.as_ref().map_or_else(
                    || crate::catalog::infer_context_limit(&active_provider, &active_model),
                    |m| m.context_limit,
                );
                max_output_tokens = model_spec
                    .as_ref()
                    .and_then(|m| u32::try_from(m.max_output_tokens).ok())
                    .unwrap_or_else(|| {
                        u32::try_from(crate::catalog::infer_max_output_tokens(
                            &active_provider,
                            &active_model,
                        ))
                        .unwrap_or(16_384)
                    });
                let (next_secret, _, _) = resolve_provider_secret(&self.paths, &active_provider);
                secret = next_secret;
            }

            if !step.text.is_empty() {
                final_text = step.text.clone();
            }

            // Update session usage, cost, and context watermark.
            if let Some(usage) = step.usage {
                let step_cost = match model_spec.as_ref() {
                    Some(m)
                        if m.pricing.input_per_million > 0.0
                            || m.pricing.output_per_million > 0.0 =>
                    {
                        estimate_cost(m, &usage)
                    }
                    _ => crate::catalog::estimate_cost_for_model(
                        &active_provider,
                        &active_model,
                        &usage,
                    ),
                };
                let reported_ctx = usage.total_context_tokens();
                let ctx_used = if reported_ctx > 0 {
                    reported_ctx
                } else {
                    estimate_messages_tokens(&messages)
                };
                let now = blirp_core::now_ms();
                let updated = self.store.modify_session(&params.session_id, |s| {
                    s.tokens_in = s.tokens_in.saturating_add(usage.tokens_in);
                    s.tokens_out = s.tokens_out.saturating_add(usage.tokens_out);
                    s.cache_read_tokens = s.cache_read_tokens.saturating_add(usage.cache_read);
                    s.cache_write_tokens = s.cache_write_tokens.saturating_add(usage.cache_write);
                    s.cost_usd += step_cost;
                    s.context_used = ctx_used;
                    s.context_limit = context_limit;
                    s.last_activity_at = now;
                    if context_limit > 0 && (ctx_used as f64 / context_limit as f64) >= 0.90 {
                        s.context_near_full_at.get_or_insert(now);
                    }
                });
                let (total_in, total_out, total_cache_read, total_cache_write, total_cost) =
                    match updated.as_ref() {
                        Ok(s) => (
                            s.tokens_in,
                            s.tokens_out,
                            s.cache_read_tokens,
                            s.cache_write_tokens,
                            s.cost_usd,
                        ),
                        Err(_) => (
                            usage.tokens_in,
                            usage.tokens_out,
                            usage.cache_read,
                            usage.cache_write,
                            step_cost,
                        ),
                    };
                let _ = tx.send(HarnessEvent::UsageUpdated {
                    turn_id: params.turn_id.clone(),
                    tokens_in: total_in,
                    tokens_out: total_out,
                    cache_read: total_cache_read,
                    cache_write: total_cache_write,
                    context_used: ctx_used,
                    context_limit,
                    cost_usd: total_cost,
                });
            }

            // Persist the canonical assistant message.
            let mut assistant_parts = Vec::new();
            if !step.thinking.is_empty()
                || step.thinking_signature.is_some()
                || step.encrypted_reasoning.is_some()
            {
                assistant_parts.push(ContentPart::Thinking {
                    text: step.thinking,
                    signature: step.thinking_signature,
                    encrypted_blob: step.encrypted_reasoning,
                    origin_provider: Some(active_provider.clone()),
                });
            }
            if !step.text.is_empty() {
                assistant_parts.push(ContentPart::Text {
                    text: step.text.clone(),
                });
            }
            for call in &step.tool_calls {
                assistant_parts.push(ContentPart::ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                });
            }
            if !assistant_parts.is_empty() {
                let assistant_msg = CanonicalMessage {
                    role: CanonicalRole::Assistant,
                    parts: assistant_parts,
                };
                last_turn_seq = self.persist_turn(
                    &params.session_id,
                    &segment_id,
                    &active_provider,
                    &active_model,
                    &assistant_msg,
                );
                messages.push(assistant_msg);
            }

            if !step.text.is_empty() {
                self.persist_event(
                    &params.session_id,
                    EventKind::Assistant,
                    &step.text,
                    Some(json!({ "turn_id": params.turn_id })),
                );
            }

            if step.tool_calls.is_empty() {
                let has_steering = !cancel.is_cancelled()
                    && !params
                        .steering_queue
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_empty();
                if has_steering {
                    continue;
                }
                stop_reason = step.stop_reason;
                break;
            }

            // Execute tool calls: batch read-only calls and subagents in parallel,
            // and execute other mutating/interactive calls serially with policy/hooks.
            let results = self
                .execute_tool_calls(
                    config,
                    &params,
                    last_turn_seq,
                    &step.tool_calls,
                    &catalog_specs,
                    &gate,
                    &tx,
                    cancel.clone(),
                )
                .await;

            if cancel.is_cancelled() {
                stop_reason = StopReason::Cancelled;
                break;
            }

            let tool_msg = CanonicalMessage {
                role: CanonicalRole::Tool,
                parts: results,
            };
            last_turn_seq = self.persist_turn(
                &params.session_id,
                &segment_id,
                &active_provider,
                &active_model,
                &tool_msg,
            );
            messages.push(tool_msg);
        }

        // Auto-compact if context utilization crossed threshold and turn succeeded.
        if matches!(stop_reason, StopReason::EndTurn | StopReason::MaxTokens)
            && !cancel.is_cancelled()
            && let Ok(Some(sess)) = self.store.get_session(&params.session_id)
            && compact::should_auto_compact(
                sess.context_used,
                sess.context_limit,
                config.harness.auto_compact_threshold,
            )
        {
            let eff_hooks = collect_effective_hooks(&params.cwd, self.paths.home(), config);
            let hook_report = run_hooks_detailed(
                &eff_hooks,
                HookEvent::PreCompact,
                None,
                &params.cwd,
                json!({
                    "session_id": params.session_id,
                    "turn_id": params.turn_id,
                    "context_used": sess.context_used,
                    "context_limit": sess.context_limit,
                }),
            )
            .await;
            for rec in hook_report.records {
                let _ = tx.send(rec.into_harness_event());
            }
            if hook_report.outcome == HookOutcome::Allow {
                let _ = compact::compact_session(
                    &self.http,
                    &self.store,
                    config,
                    &params.session_id,
                    &active_provider,
                    &active_model,
                    secret.as_deref(),
                    None,
                    &tx,
                    cancel.clone(),
                )
                .await;
            }
        }

        let stop_hooks = collect_effective_hooks(&params.cwd, self.paths.home(), config);
        let stop_report = run_hooks_detailed(
            &stop_hooks,
            HookEvent::Stop,
            None,
            &params.cwd,
            json!({
                "session_id": params.session_id,
                "turn_id": params.turn_id,
                "stop_reason": stop_reason.as_str(),
            }),
        )
        .await;
        for rec in stop_report.records {
            let _ = tx.send(rec.into_harness_event());
        }

        let duration_ms = i64::try_from(turn_started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let _ = tx.send(HarnessEvent::TurnFinished {
            turn_id: params.turn_id,
            stop_reason,
            duration_ms,
        });

        NativeTurnResult {
            final_text,
            stop_reason,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_once(
        &self,
        config: &Config,
        provider_id: &str,
        secret: Option<&str>,
        req: &CompletionRequest,
        turn_id: &str,
        tx: &mpsc::UnboundedSender<HarnessEvent>,
        cancel: CancellationToken,
    ) -> Result<StepOutput, (ProviderError, bool)> {
        let mut rx = providers::stream_provider_completion(
            &self.http,
            provider_id,
            config,
            secret,
            req,
            cancel,
        )
        .await
        .map_err(|e| (e, false))?;

        let mut out = StepOutput::default();
        let mut emitted_any = false;
        let mut thinking_started: Option<Instant> = None;
        let mut thinking_finished = false;
        let mut stream_err: Option<ProviderError> = None;

        while let Some(item) = rx.recv().await {
            match item {
                Ok(ProviderDelta::ThinkingDelta(chunk)) => {
                    emitted_any = true;
                    thinking_started.get_or_insert_with(Instant::now);
                    out.thinking.push_str(&chunk);
                    let _ = tx.send(HarnessEvent::ThinkingDelta {
                        turn_id: turn_id.to_string(),
                        text: chunk,
                    });
                }
                Ok(ProviderDelta::ThinkingSignature(sig)) => {
                    out.thinking_signature
                        .get_or_insert_with(String::new)
                        .push_str(&sig);
                }
                Ok(ProviderDelta::EncryptedReasoning(enc)) => {
                    out.encrypted_reasoning = Some(enc);
                }
                Ok(ProviderDelta::TextDelta(chunk)) => {
                    emitted_any = true;
                    if let Some(ts) = thinking_started
                        && !thinking_finished
                    {
                        thinking_finished = true;
                        let ms = i64::try_from(ts.elapsed().as_millis()).unwrap_or(0);
                        let _ = tx.send(HarnessEvent::ThinkingDone {
                            turn_id: turn_id.to_string(),
                            duration_ms: ms,
                        });
                    }
                    out.text.push_str(&chunk);
                    let _ = tx.send(HarnessEvent::TextDelta {
                        turn_id: turn_id.to_string(),
                        text: chunk,
                    });
                }
                Ok(ProviderDelta::ToolCall {
                    id,
                    name,
                    arguments,
                }) => {
                    emitted_any = true;
                    if let Some(ts) = thinking_started
                        && !thinking_finished
                    {
                        thinking_finished = true;
                        let ms = i64::try_from(ts.elapsed().as_millis()).unwrap_or(0);
                        let _ = tx.send(HarnessEvent::ThinkingDone {
                            turn_id: turn_id.to_string(),
                            duration_ms: ms,
                        });
                    }
                    out.tool_calls.push(PendingCall {
                        id,
                        name,
                        arguments,
                    });
                }
                Ok(ProviderDelta::Usage(u)) => {
                    out.usage = Some(u);
                }
                Ok(ProviderDelta::Done { stop_reason }) => {
                    out.stop_reason = stop_reason;
                    break;
                }
                Err(e) => {
                    stream_err = Some(e);
                    break;
                }
            }
        }

        if let Some(ts) = thinking_started
            && !thinking_finished
        {
            let ms = i64::try_from(ts.elapsed().as_millis()).unwrap_or(0);
            let _ = tx.send(HarnessEvent::ThinkingDone {
                turn_id: turn_id.to_string(),
                duration_ms: ms,
            });
        }

        match stream_err {
            None => Ok(out),
            Some(err) => Err((err, emitted_any)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_with_retry(
        &self,
        config: &Config,
        provider_id: &str,
        secret: Option<&str>,
        req: &CompletionRequest,
        turn_id: &str,
        tx: &mpsc::UnboundedSender<HarnessEvent>,
        cancel: CancellationToken,
    ) -> Result<(StepOutput, String, String), ProviderError> {
        let mut backoff_ms = 1000u64;
        let mut last_err: Option<ProviderError> = None;

        for attempt in 0..=MAX_RETRY_ATTEMPTS {
            match self
                .stream_once(
                    config,
                    provider_id,
                    secret,
                    req,
                    turn_id,
                    tx,
                    cancel.clone(),
                )
                .await
            {
                Ok(out) => {
                    return Ok((out, provider_id.to_string(), req.model_id.clone()));
                }
                Err((err, false)) if err.is_retryable() && attempt < MAX_RETRY_ATTEMPTS => {
                    tracing::warn!(
                        provider = %provider_id,
                        attempt,
                        backoff_ms,
                        error = %err,
                        "retryable provider error; backing off"
                    );
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                    }
                    backoff_ms = (backoff_ms * 2).min(16_000);
                }
                Err((err, false)) if err.is_retryable() => {
                    last_err = Some(err);
                    break;
                }
                Err((err, _)) => return Err(err),
            }
        }

        // Primary exhausted retries with a retryable error before emitting any output:
        // try configured fallback providers (`"provider/model"`).
        if let Some(primary_err) = last_err {
            let mut prev_provider = provider_id.to_string();
            let mut prev_model = req.model_id.clone();

            for entry in &config.harness.fallback_providers {
                let Some((fb_provider, fb_model)) = entry.split_once('/') else {
                    continue;
                };
                let fb_provider = fb_provider.trim();
                let fb_model = fb_model.trim();
                if fb_provider.is_empty()
                    || fb_model.is_empty()
                    || (fb_provider == provider_id && fb_model == req.model_id)
                {
                    continue;
                }
                if !is_native_provider(fb_provider, config) {
                    continue;
                }
                let (fb_secret, _, _) = resolve_provider_secret(&self.paths, fb_provider);
                let has_creds = fb_provider == "ollama"
                    || fb_secret.as_deref().is_some_and(|s| !s.is_empty())
                    || config
                        .providers
                        .get(fb_provider)
                        .is_some_and(|p| p.base_url.is_some());
                if !has_creds {
                    continue;
                }

                tracing::warn!(
                    from_provider = %prev_provider,
                    from_model = %prev_model,
                    to_provider = %fb_provider,
                    to_model = %fb_model,
                    "falling back to alternate native provider"
                );
                let _ = tx.send(HarnessEvent::ModelSwitched {
                    from_provider: prev_provider.clone(),
                    from_model: prev_model.clone(),
                    to_provider: fb_provider.to_string(),
                    to_model: fb_model.to_string(),
                    mode: SwitchMode::NativeIr,
                    to_context_limit: crate::catalog::infer_context_limit(fb_provider, fb_model),
                });
                prev_provider = fb_provider.to_string();
                prev_model = fb_model.to_string();

                let mut fb_req = req.clone();
                fb_req.model_id = fb_model.to_string();
                match self
                    .stream_once(
                        config,
                        fb_provider,
                        fb_secret.as_deref(),
                        &fb_req,
                        turn_id,
                        tx,
                        cancel.clone(),
                    )
                    .await
                {
                    Ok(out) => return Ok((out, fb_provider.to_string(), fb_model.to_string())),
                    Err((ProviderError::Cancelled, _)) => return Err(ProviderError::Cancelled),
                    Err((err, true)) => return Err(err),
                    Err((err, false)) => {
                        tracing::warn!(
                            provider = %fb_provider,
                            model = %fb_model,
                            error = %err,
                            "fallback provider failed"
                        );
                    }
                }
            }
            return Err(primary_err);
        }

        Err(ProviderError::Transport(
            "exhausted retry attempts".to_string(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_tool_calls(
        &self,
        config: &Config,
        params: &NativeTurnParams,
        turn_seq: i64,
        calls: &[PendingCall],
        catalog_specs: &Arc<Vec<crate::ir::ToolSpec>>,
        gate: &Arc<ApprovalGate>,
        tx: &mpsc::UnboundedSender<HarnessEvent>,
        cancel: CancellationToken,
    ) -> Vec<ContentPart> {
        let mut results: Vec<Option<ContentPart>> = vec![None; calls.len()];
        let mut idx = 0usize;

        while idx < calls.len() {
            if cancel.is_cancelled() {
                break;
            }
            // Collect a contiguous batch of strictly read-only calls to run in parallel.
            if ToolRegistry::is_read_only(&calls[idx].name) {
                let batch_start = idx;
                while idx < calls.len()
                    && ToolRegistry::is_read_only(&calls[idx].name)
                    && (idx - batch_start) < MAX_PARALLEL_READ_TOOLS
                {
                    idx += 1;
                }
                let mut set: JoinSet<(usize, PendingCall, ToolOutput, i64, bool)> = JoinSet::new();
                for (offset, call) in calls[batch_start..idx].iter().enumerate() {
                    let pos = batch_start + offset;
                    let category = ToolRegistry::category(&call.name);
                    let _ = tx.send(HarnessEvent::ToolCallStarted {
                        turn_id: params.turn_id.clone(),
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        category,
                        input_preview: call.arguments.clone(),
                    });
                    self.persist_tool_call_event(&params.session_id, &params.turn_id, call);

                    if let Err(reason) = check_tool_allowed(params, &call.name) {
                        let out = ToolOutput::err(reason);
                        self.finish_tool_call(params, call, &out, 0, tx);
                        results[pos] = Some(ContentPart::ToolResult {
                            call_id: call.id.clone(),
                            name: call.name.clone(),
                            content: out.content,
                            is_error: out.is_error,
                        });
                        continue;
                    }

                    let target_path = ToolRegistry::target_path(&call.name, &call.arguments);
                    let decision = self.policy.evaluate_with_rules(
                        &self.store,
                        &PolicyCheck {
                            mode: params.permission_mode,
                            tool: &call.name,
                            category,
                            target_path: target_path.as_deref(),
                            command: None,
                            cwd: &params.cwd,
                            project_id: &params.project_id,
                            session_id: &params.session_id,
                        },
                        &config.harness.allow_rules,
                        &config.harness.deny_rules,
                    );
                    if let PolicyDecision::Deny { reason } = decision {
                        let out = ToolOutput::err(reason);
                        self.finish_tool_call(params, call, &out, 0, tx);
                        results[pos] = Some(ContentPart::ToolResult {
                            call_id: call.id.clone(),
                            name: call.name.clone(),
                            content: out.content,
                            is_error: out.is_error,
                        });
                        continue;
                    }

                    let ctx = self.make_tool_context(params, &call.id, turn_seq, gate, tx, &cancel);
                    let registry = self.tools.clone();
                    let call_cloned = call.clone();
                    let hooks_cfg = collect_effective_hooks(&params.cwd, self.paths.home(), config);
                    let cwd = params.cwd.clone();
                    let session_id = params.session_id.clone();
                    let turn_id = params.turn_id.clone();
                    let tx_hook = tx.clone();
                    set.spawn(async move {
                        let start = Instant::now();
                        let pre = run_hooks_detailed(
                            &hooks_cfg,
                            HookEvent::PreToolUse,
                            Some(&call_cloned.name),
                            &cwd,
                            json!({
                                "session_id": session_id,
                                "turn_id": turn_id,
                                "call_id": call_cloned.id,
                                "tool": call_cloned.name,
                                "arguments": call_cloned.arguments,
                            }),
                        )
                        .await;
                        for rec in pre.records {
                            let _ = tx_hook.send(rec.into_harness_event());
                        }
                        if let HookOutcome::Block(reason) = pre.outcome {
                            let ms = i64::try_from(start.elapsed().as_millis()).unwrap_or(0);
                            return (pos, call_cloned, ToolOutput::err(reason), ms, false);
                        }
                        let args = pre.updated_input.as_ref().unwrap_or(&call_cloned.arguments);
                        let out = registry.execute(&ctx, &call_cloned.name, args).await;
                        let ms = i64::try_from(start.elapsed().as_millis()).unwrap_or(0);
                        (pos, call_cloned, out, ms, true)
                    });
                }

                loop {
                    let joined = tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            set.abort_all();
                            break;
                        }
                        res = set.join_next() => match res {
                            Some(j) => j,
                            None => break,
                        },
                    };
                    if let Ok((pos, call, mut out, ms, executed)) = joined {
                        if executed {
                            self.run_post_tool_hooks(config, params, &call, &mut out, tx)
                                .await;
                        }
                        self.finish_tool_call(params, &call, &out, ms, tx);
                        results[pos] = Some(ContentPart::ToolResult {
                            call_id: call.id,
                            name: call.name,
                            content: out.content,
                            is_error: out.is_error,
                        });
                    }
                }
            } else if is_spawn_agent_tool(&calls[idx].name) {
                // Batch consecutive `spawn_agent` / `spawn_subagent` calls concurrently via `JoinSet`.
                let max_sub = (config.harness.max_subagents as usize).clamp(1, 8);
                let batch_start = idx;
                while idx < calls.len()
                    && is_spawn_agent_tool(&calls[idx].name)
                    && (idx - batch_start) < max_sub
                {
                    idx += 1;
                }

                let mut set: JoinSet<(usize, PendingCall, ToolOutput, i64, bool)> = JoinSet::new();
                for (offset, call) in calls[batch_start..idx].iter().enumerate() {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let pos = batch_start + offset;
                    let category = ToolRegistry::category(&call.name);
                    let _ = tx.send(HarnessEvent::ToolCallStarted {
                        turn_id: params.turn_id.clone(),
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        category,
                        input_preview: call.arguments.clone(),
                    });
                    self.persist_tool_call_event(&params.session_id, &params.turn_id, call);

                    if let Err(reason) = check_tool_allowed(params, &call.name) {
                        let out = ToolOutput::err(reason);
                        self.finish_tool_call(params, call, &out, 0, tx);
                        results[pos] = Some(ContentPart::ToolResult {
                            call_id: call.id.clone(),
                            name: call.name.clone(),
                            content: out.content,
                            is_error: out.is_error,
                        });
                        continue;
                    }

                    match self
                        .authorize_tool_call(config, params, call, category, gate, tx, &cancel)
                        .await
                    {
                        Ok(()) => {}
                        Err(out) => {
                            self.finish_tool_call(params, call, &out, 0, tx);
                            results[pos] = Some(ContentPart::ToolResult {
                                call_id: call.id.clone(),
                                name: call.name.clone(),
                                content: out.content,
                                is_error: out.is_error,
                            });
                            continue;
                        }
                    }

                    let ctx = self.make_tool_context(params, &call.id, turn_seq, gate, tx, &cancel);
                    let registry = self.tools.clone();
                    let call_cloned = call.clone();
                    let hooks_cfg = collect_effective_hooks(&params.cwd, self.paths.home(), config);
                    let cwd = params.cwd.clone();
                    let session_id = params.session_id.clone();
                    let turn_id = params.turn_id.clone();
                    let tx_hook = tx.clone();
                    set.spawn(async move {
                        let start = Instant::now();
                        let pre = run_hooks_detailed(
                            &hooks_cfg,
                            HookEvent::PreToolUse,
                            Some(&call_cloned.name),
                            &cwd,
                            json!({
                                "session_id": session_id,
                                "turn_id": turn_id,
                                "call_id": call_cloned.id,
                                "tool": call_cloned.name,
                                "arguments": call_cloned.arguments,
                            }),
                        )
                        .await;
                        for rec in pre.records {
                            let _ = tx_hook.send(rec.into_harness_event());
                        }
                        if let HookOutcome::Block(reason) = pre.outcome {
                            let ms = i64::try_from(start.elapsed().as_millis()).unwrap_or(0);
                            return (pos, call_cloned, ToolOutput::err(reason), ms, false);
                        }
                        let args = pre.updated_input.as_ref().unwrap_or(&call_cloned.arguments);
                        let out = registry.execute(&ctx, &call_cloned.name, args).await;
                        let ms = i64::try_from(start.elapsed().as_millis()).unwrap_or(0);
                        (pos, call_cloned, out, ms, true)
                    });
                }

                loop {
                    let joined = tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
                            while let Ok(Some(_)) = tokio::time::timeout_at(deadline, set.join_next()).await {}
                            set.abort_all();
                            break;
                        }
                        res = set.join_next() => match res {
                            Some(j) => j,
                            None => break,
                        },
                    };
                    if let Ok((pos, call, mut out, ms, executed)) = joined {
                        if executed {
                            self.run_post_tool_hooks(config, params, &call, &mut out, tx)
                                .await;
                        }
                        self.finish_tool_call(params, &call, &out, ms, tx);
                        results[pos] = Some(ContentPart::ToolResult {
                            call_id: call.id,
                            name: call.name,
                            content: out.content,
                            is_error: out.is_error,
                        });
                    }
                }
            } else {
                // Mutating / interactive tool: evaluate policy, run hooks & execute serially.
                let call = &calls[idx];
                let category = ToolRegistry::category(&call.name);
                let _ = tx.send(HarnessEvent::ToolCallStarted {
                    turn_id: params.turn_id.clone(),
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    category,
                    input_preview: call.arguments.clone(),
                });
                self.persist_tool_call_event(&params.session_id, &params.turn_id, call);

                let start = Instant::now();
                let mut executed = false;
                let mut out = if let Err(reason) = check_tool_allowed(params, &call.name) {
                    ToolOutput::err(reason)
                } else {
                    match self
                        .authorize_tool_call(config, params, call, category, gate, tx, &cancel)
                        .await
                    {
                        Ok(()) => {
                            let eff_hooks =
                                collect_effective_hooks(&params.cwd, self.paths.home(), config);
                            let pre = run_hooks_detailed(
                                &eff_hooks,
                                HookEvent::PreToolUse,
                                Some(&call.name),
                                &params.cwd,
                                json!({
                                    "session_id": params.session_id,
                                    "turn_id": params.turn_id,
                                    "call_id": call.id,
                                    "tool": call.name,
                                    "arguments": call.arguments,
                                }),
                            )
                            .await;
                            for rec in pre.records {
                                let _ = tx.send(rec.into_harness_event());
                            }
                            match pre.outcome {
                                HookOutcome::Block(reason) => ToolOutput::err(reason),
                                HookOutcome::Allow => {
                                    executed = true;
                                    let args =
                                        pre.updated_input.as_ref().unwrap_or(&call.arguments);
                                    if call.name == "code_exec"
                                        && let Some(ref runtime) = params.code_mode_runtime
                                    {
                                        self.execute_code_exec(
                                            config,
                                            params,
                                            runtime,
                                            catalog_specs,
                                            &call.id,
                                            turn_seq,
                                            args,
                                            gate,
                                            tx,
                                            cancel.clone(),
                                        )
                                        .await
                                    } else {
                                        let ctx = self.make_tool_context(
                                            params, &call.id, turn_seq, gate, tx, &cancel,
                                        );
                                        self.tools.execute(&ctx, &call.name, args).await
                                    }
                                }
                            }
                        }
                        Err(denied) => denied,
                    }
                };

                if executed {
                    self.run_post_tool_hooks(config, params, call, &mut out, tx)
                        .await;
                }

                let ms = i64::try_from(start.elapsed().as_millis()).unwrap_or(0);
                self.finish_tool_call(params, call, &out, ms, tx);
                results[idx] = Some(ContentPart::ToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    content: out.content,
                    is_error: out.is_error,
                });
                idx += 1;
            }
        }

        results.into_iter().flatten().collect()
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_code_exec(
        &self,
        config: &Config,
        params: &NativeTurnParams,
        runtime: &Arc<crate::code_mode::CodeModeRuntime>,
        catalog_specs: &Arc<Vec<crate::ir::ToolSpec>>,
        call_id: &str,
        turn_seq: i64,
        args: &JsonValue,
        gate: &Arc<ApprovalGate>,
        tx: &mpsc::UnboundedSender<HarnessEvent>,
        cancel: CancellationToken,
    ) -> ToolOutput {
        let code = args
            .get("code")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_string();
        if code.trim().is_empty() {
            return ToolOutput::err("missing required string argument `code`");
        }
        let description = args
            .get("description")
            .and_then(JsonValue::as_str)
            .map(str::to_string);
        let timeout_ms = args.get("timeout_ms").and_then(JsonValue::as_u64);

        let host = crate::code_mode::build_code_mode_host(crate::code_mode::CodeModeHostConfig {
            cwd: params.cwd.clone(),
            blirp_home: self.paths.home().to_path_buf(),
            session_id: params.session_id.clone(),
            project_id: params.project_id.clone(),
            turn_id: params.turn_id.clone(),
            turn_seq,
            permission_mode: params.permission_mode,
            allow_rules: config.harness.allow_rules.clone(),
            deny_rules: config.harness.deny_rules.clone(),
            hooks: collect_effective_hooks(&params.cwd, self.paths.home(), config),
            allowed_tools: params.allowed_tools.clone(),
            specs: catalog_specs.clone(),
            registry: self.tools.clone(),
            policy: self.policy.clone(),
            store: self.store.clone(),
            http: self.http.clone(),
            gate: gate.clone(),
            tx: tx.clone(),
            cancel: cancel.clone(),
            subagent_spawner: params.subagent_spawner.clone(),
            external_shell: params.external_shell.clone(),
            register_bg_shell_cancel: params.register_bg_shell_cancel.clone(),
            extra_env: params.extra_env.clone(),
        });

        let outcome = runtime
            .eval(&code, description.as_deref(), timeout_ms, host, cancel)
            .await;

        if !outcome.text.is_empty() {
            let _ = tx.send(HarnessEvent::ToolOutputDelta {
                turn_id: params.turn_id.clone(),
                call_id: call_id.to_string(),
                stream: if outcome.ok {
                    blirp_core::model::OutputStream::Stdout
                } else {
                    blirp_core::model::OutputStream::Stderr
                },
                chunk: outcome.text.clone(),
            });
        }

        ToolOutput {
            content: outcome.text,
            is_error: !outcome.ok,
            summary: outcome.summary,
        }
    }

    fn make_tool_context(
        &self,
        params: &NativeTurnParams,
        call_id: &str,
        turn_seq: i64,
        gate: &Arc<ApprovalGate>,
        tx: &mpsc::UnboundedSender<HarnessEvent>,
        cancel: &CancellationToken,
    ) -> ToolContext {
        ToolContext {
            session_id: params.session_id.clone(),
            project_id: params.project_id.clone(),
            turn_id: params.turn_id.clone(),
            call_id: call_id.to_string(),
            cwd: params.cwd.clone(),
            blirp_home: self.paths.home().to_path_buf(),
            turn_seq,
            store: self.store.clone(),
            tx: tx.clone(),
            cancel: cancel.clone(),
            subagent_spawner: params.subagent_spawner.clone(),
            external_shell: params.external_shell.clone(),
            register_bg_shell_cancel: params.register_bg_shell_cancel.clone(),
            http: self.http.clone(),
            gate: Some(gate.clone()),
            extra_env: params.extra_env.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn authorize_tool_call(
        &self,
        config: &Config,
        params: &NativeTurnParams,
        call: &PendingCall,
        category: blirp_core::model::ToolCategory,
        gate: &Arc<ApprovalGate>,
        tx: &mpsc::UnboundedSender<HarnessEvent>,
        cancel: &CancellationToken,
    ) -> Result<(), ToolOutput> {
        // `code_exec` executes inside a sandboxed VM with zero direct OS/FS access;
        // every side-effecting inner op (`edit`, `write`, `$`, `tools.*`) is
        // authorized individually by `PolicyEngine` + `ApprovalGate` inside
        // `build_code_mode_host`. Honor explicit user deny rules targeting `code_exec`.
        if call.name == "code_exec" && params.code_mode && params.code_mode_runtime.is_some() {
            if config
                .harness
                .deny_rules
                .iter()
                .any(|r| crate::policy::matches_rule(r, "code_exec", None))
            {
                return Err(ToolOutput::err(
                    "code_exec is blocked by harness deny_rules",
                ));
            }
            return Ok(());
        }

        let target_path = ToolRegistry::target_path(&call.name, &call.arguments);
        let command_str = if call.name == "run_shell" {
            call.arguments.get("command").and_then(JsonValue::as_str)
        } else {
            None
        };

        let decision = self.policy.evaluate_with_rules(
            &self.store,
            &PolicyCheck {
                mode: params.permission_mode,
                tool: &call.name,
                category,
                target_path: target_path.as_deref(),
                command: command_str,
                cwd: &params.cwd,
                project_id: &params.project_id,
                session_id: &params.session_id,
            },
            &config.harness.allow_rules,
            &config.harness.deny_rules,
        );

        match decision {
            PolicyDecision::Allow => Ok(()),
            PolicyDecision::Deny { reason } => Err(ToolOutput::err(reason)),
            PolicyDecision::Prompt { risk, reason } => {
                let hard_guard = crate::policy::is_hard_guard_reason(&reason);
                let cmd_or_path = ToolRegistry::command_preview(&call.name, &call.arguments);
                let request_id = blirp_core::new_id();
                let approval = PendingApproval {
                    request_id: request_id.clone(),
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    summary: reason,
                    command_or_path: cmd_or_path.clone(),
                    risk,
                    created_at: blirp_core::now_ms(),
                    questions: Vec::new(),
                    session_id: Some(params.session_id.clone()),
                };
                let rx = gate.register(approval.clone());
                let _ = tx.send(HarnessEvent::ApprovalRequested { approval });

                let resolved = tokio::select! {
                    _ = cancel.cancelled() => {
                        gate.resolve(&request_id, ApprovalDecision::Deny, Some("Turn cancelled".into()));
                        (ApprovalDecision::Deny, Some("Turn cancelled".into()))
                    }
                    res = rx => res.unwrap_or((ApprovalDecision::Deny, Some("Approval channel closed".into()))),
                };

                let _ = tx.send(HarnessEvent::ApprovalResolved {
                    request_id,
                    decision: resolved.0,
                });

                match resolved.0 {
                    ApprovalDecision::AllowOnce
                    | ApprovalDecision::AllowSession
                    | ApprovalDecision::AllowProject => {
                        if !hard_guard {
                            PolicyEngine::record_allow(
                                &self.store,
                                resolved.0,
                                &params.project_id,
                                &params.session_id,
                                &call.name,
                                cmd_or_path.as_deref(),
                            );
                        }
                        Ok(())
                    }
                    ApprovalDecision::Deny => {
                        let msg = resolved
                            .1
                            .filter(|m| !m.trim().is_empty())
                            .unwrap_or_else(|| "User denied tool execution.".into());
                        Err(ToolOutput::err(msg))
                    }
                }
            }
        }
    }

    async fn run_post_tool_hooks(
        &self,
        config: &Config,
        params: &NativeTurnParams,
        call: &PendingCall,
        out: &mut ToolOutput,
        tx: &mpsc::UnboundedSender<HarnessEvent>,
    ) {
        let eff_hooks = collect_effective_hooks(&params.cwd, self.paths.home(), config);
        if eff_hooks.is_empty() {
            return;
        }
        let payload = json!({
            "session_id": params.session_id,
            "turn_id": params.turn_id,
            "call_id": call.id,
            "tool": call.name,
            "arguments": call.arguments,
            "ok": !out.is_error,
            "summary": out.summary,
        });

        if matches!(call.name.as_str(), "edit_file" | "write_file") && !out.is_error {
            let rep = run_hooks_detailed(
                &eff_hooks,
                HookEvent::PostEdit,
                Some(&call.name),
                &params.cwd,
                payload.clone(),
            )
            .await;
            for rec in rep.records {
                let _ = tx.send(rec.into_harness_event());
            }
            if let HookOutcome::Block(feedback) = rep.outcome {
                out.content
                    .push_str(&format!("\n\n[PostEdit hook feedback]:\n{feedback}"));
            }
        }

        let post_ev = if out.is_error {
            HookEvent::PostToolUseFailure
        } else {
            HookEvent::PostToolUse
        };
        let rep =
            run_hooks_detailed(&eff_hooks, post_ev, Some(&call.name), &params.cwd, payload).await;
        for rec in rep.records {
            let _ = tx.send(rec.into_harness_event());
        }
        if let HookOutcome::Block(feedback) = rep.outcome {
            out.content
                .push_str(&format!("\n\n[PostToolUse hook feedback]:\n{feedback}"));
        } else if let Some(ctx) = rep.additional_context {
            out.content.push_str(&format!("\n\n[Hook context]:\n{ctx}"));
        }
    }

    fn finish_tool_call(
        &self,
        params: &NativeTurnParams,
        call: &PendingCall,
        out: &ToolOutput,
        duration_ms: i64,
        tx: &mpsc::UnboundedSender<HarnessEvent>,
    ) {
        let _ = tx.send(HarnessEvent::ToolCallFinished {
            turn_id: params.turn_id.clone(),
            call_id: call.id.clone(),
            ok: !out.is_error,
            duration_ms,
            summary: out.summary.clone(),
        });

        let kind = if matches!(call.name.as_str(), "edit_file" | "write_file") && !out.is_error {
            EventKind::FileEdit
        } else {
            EventKind::ToolResult
        };
        let clipped: String = out.content.chars().take(4000).collect();
        self.persist_event(
            &params.session_id,
            kind,
            &format!("{}: {}", call.name, clipped),
            Some(json!({
                "turn_id": params.turn_id,
                "call_id": call.id,
                "tool": call.name,
                "ok": !out.is_error,
                "summary": out.summary,
            })),
        );
    }

    fn load_messages(&self, session_id: &str) -> Vec<CanonicalMessage> {
        let Ok(turns) = self.store.list_harness_turns(session_id) else {
            return Vec::new();
        };
        turns
            .into_iter()
            .filter_map(|t| serde_json::from_str::<CanonicalMessage>(&t.canonical_json).ok())
            .collect()
    }

    fn persist_turn(
        &self,
        session_id: &str,
        segment_id: &str,
        provider_id: &str,
        model_id: &str,
        msg: &CanonicalMessage,
    ) -> i64 {
        let role = match msg.role {
            CanonicalRole::User => "user",
            CanonicalRole::Assistant => "assistant",
            CanonicalRole::Tool => "tool",
        };
        let canonical_json = serde_json::to_string(msg).unwrap_or_else(|_| "{}".into());
        let turn = StoredTurn {
            session_id: session_id.to_string(),
            turn_seq: -1,
            segment_id: segment_id.to_string(),
            engine_kind: "native".into(),
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            role: role.into(),
            canonical_json,
            created_at: blirp_core::now_ms(),
        };
        self.store.append_harness_turn(&turn).unwrap_or(0)
    }

    fn persist_tool_call_event(&self, session_id: &str, turn_id: &str, call: &PendingCall) {
        let preview: String = call.arguments.to_string().chars().take(1000).collect();
        self.persist_event(
            session_id,
            EventKind::ToolCall,
            &format!("{}({preview})", call.name),
            Some(json!({
                "turn_id": turn_id,
                "call_id": call.id,
                "tool": call.name,
                "arguments": call.arguments,
            })),
        );
    }

    fn persist_event(
        &self,
        session_id: &str,
        kind: EventKind,
        text: &str,
        mut meta: Option<JsonValue>,
    ) {
        let Ok(seq) = self.store.next_event_seq(session_id) else {
            return;
        };
        let redacted_text = redact(text).into_owned();
        if let Some(ref mut m) = meta {
            redact_json(m);
        }
        let _ = self.store.insert_event(Event {
            session_id: session_id.to_string(),
            seq,
            ts: blirp_core::now_ms(),
            kind,
            text: redacted_text,
            meta,
        });
    }

    fn build_dynamic_system_prompt(
        &self,
        config: &Config,
        project_id: &str,
        cwd: &Path,
        inject_memory: bool,
    ) -> String {
        let mut sections = Vec::new();
        sections.push(format!("Workspace directory: {}", cwd.display()));

        if inject_memory
            && let Some(mem_block) = render_project_memory_block(&self.store, config, project_id)
        {
            sections.push(mem_block);
        }

        if let Some(rules) =
            crate::harness_rules::render_custom_rules_section(config, cwd, Some(self.paths.home()))
        {
            sections.push(rules);
        }

        sections.extend(crate::skills::render_blirp_context_sections(
            cwd,
            Some(self.paths.home()),
            false,
        ));

        sections.join("\n\n")
    }
}

fn is_spawn_agent_tool(name: &str) -> bool {
    matches!(name, "spawn_agent" | "spawn_subagent")
}

fn check_tool_allowed(params: &NativeTurnParams, name: &str) -> Result<(), String> {
    if name == "code_exec" && params.code_mode && params.code_mode_runtime.is_some() {
        return Ok(());
    }
    if params.subagent_spawner.is_none() && is_spawn_agent_tool(name) {
        return Err("subagent spawning is disabled at this nesting depth".into());
    }
    if let Some(ref allowed) = params.allowed_tools
        && !allowed.iter().any(|a| a == name)
    {
        return Err(format!("tool `{name}` is not allowed for this agent type"));
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct PendingCall {
    id: String,
    name: String,
    arguments: JsonValue,
}

#[derive(Debug)]
struct StepOutput {
    text: String,
    thinking: String,
    thinking_signature: Option<String>,
    encrypted_reasoning: Option<String>,
    tool_calls: Vec<PendingCall>,
    usage: Option<UsageReport>,
    stop_reason: StopReason,
}

impl Default for StepOutput {
    fn default() -> Self {
        Self {
            text: String::new(),
            thinking: String::new(),
            thinking_signature: None,
            encrypted_reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
            stop_reason: StopReason::EndTurn,
        }
    }
}

pub use crate::context::build_handoff_markdown;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::mcp::McpManager;
    use axum::{Router, extract::State, response::IntoResponse, routing::post};
    use blirp_core::config::ProviderConfig;
    use blirp_core::model::{EngineKind, Session, SessionOrigin, SessionStatus};
    use blirp_core::secrets::{ProviderSecretPayload, store_provider_secret};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn native_engine_executes_tool_loop_against_mock_axum_sse() {
        let counter = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/v1/messages",
                post(
                    |State(cnt): State<Arc<AtomicUsize>>, _body: String| async move {
                        let step = cnt.fetch_add(1, Ordering::SeqCst);
                        let sse_body = if step == 0 {
                            concat!(
                                "event: message_start\n",
                                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n\n",
                                "event: content_block_start\n",
                                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"read_file\",\"input\":{}}}\n\n",
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"note.txt\\\"}\"}}\n\n",
                                "event: content_block_stop\n",
                                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                                "event: message_delta\n",
                                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":25}}\n\n",
                                "event: message_stop\n",
                                "data: {\"type\":\"message_stop\"}\n\n",
                            )
                        } else {
                            concat!(
                                "event: message_start\n",
                                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":200,\"cache_read_input_tokens\":50,\"cache_creation_input_tokens\":0}}}\n\n",
                                "event: content_block_start\n",
                                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"The note says: hello world!\"}}\n\n",
                                "event: content_block_stop\n",
                                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                                "event: message_delta\n",
                                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12}}\n\n",
                                "event: message_stop\n",
                                "data: {\"type\":\"message_stop\"}\n\n",
                            )
                        };
                        ([("content-type", "text/event-stream")], sse_body).into_response()
                    },
                ),
            )
            .with_state(counter.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        paths.ensure_dirs().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("note.txt"), "hello world!\n").unwrap();

        store_provider_secret(
            &paths,
            "anthropic",
            &ProviderSecretPayload {
                api_key: Some("sk-ant-test-key-12345678".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let store = Arc::new(Store::open(&paths.db_file()).unwrap());
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let now = blirp_core::now_ms();
        let session = Session {
            id: blirp_core::new_id(),
            project_id: project.id.clone(),
            machine_id: "m1".into(),
            agent: "native".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: work.to_string_lossy().into_owned(),
            title: Some("Test native".into()),
            status: SessionStatus::Working,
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
            permission_mode: Some(PermissionMode::Ask),
            context_used: 0,
            context_limit: 1_000_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            spawned_by_tool_call_id: None,
            agent_type: None,
            code_mode: false,
        };
        store.insert_session(&session).unwrap();

        let mut cfg = Config::default();
        cfg.providers.insert(
            "anthropic".into(),
            ProviderConfig {
                enabled: true,
                base_url: Some(format!("http://{addr}")),
                ..Default::default()
            },
        );

        let http = providers::build_http_client().unwrap();
        let engine = NativeEngine::new(
            paths,
            store.clone(),
            http,
            ToolRegistry::new(McpManager::new()),
        );
        let gate = Arc::new(ApprovalGate::new());
        let (tx, mut rx) = mpsc::unbounded_channel();

        let res = engine
            .run_turn(
                &cfg,
                NativeTurnParams {
                    session_id: session.id.clone(),
                    project_id: project.id.clone(),
                    turn_id: "turn_1".into(),
                    cwd: work,
                    provider_id: "anthropic".into(),
                    model_id: "claude-sonnet-4-6".into(),
                    effort: EffortLevel::Medium,
                    permission_mode: PermissionMode::Ask,
                    prompt: "Read note.txt and tell me what it says.".into(),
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
                gate,
                tx,
                CancellationToken::new(),
            )
            .await;

        assert_eq!(res.stop_reason, StopReason::EndTurn);
        assert_eq!(res.final_text, "The note says: hello world!");
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        // Verify persisted turns and usage in SQLite.
        let turns = store.list_harness_turns(&session.id).unwrap();
        assert_eq!(turns.len(), 4); // user, assistant(tool_use), tool(result), assistant(text)

        let updated = store.get_session(&session.id).unwrap().unwrap();
        assert_eq!(updated.tokens_in, 320);
        assert_eq!(updated.tokens_out, 37);
        assert_eq!(updated.cache_read_tokens, 50);

        // Verify streamed HarnessEvents include ToolCallStarted, ToolCallFinished, TextDelta, TurnFinished.
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(events.iter().any(
            |e| matches!(e, HarnessEvent::ToolCallStarted { name, .. } if name == "read_file")
        ));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, HarnessEvent::ToolCallFinished { ok: true, .. }))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            HarnessEvent::TurnFinished {
                stop_reason: StopReason::EndTurn,
                ..
            }
        )));

        server_task.abort();
    }

    #[tokio::test]
    async fn native_engine_continues_on_steering_message_after_no_tool_call_step() {
        #[derive(Clone)]
        struct MockSteerState {
            counter: Arc<AtomicUsize>,
            steering_queue: Arc<Mutex<Vec<SteeringMessage>>>,
            captured_bodies: Arc<Mutex<Vec<String>>>,
        }

        let counter = Arc::new(AtomicUsize::new(0));
        let steering_queue = Arc::new(Mutex::new(Vec::<SteeringMessage>::new()));
        let captured_bodies = Arc::new(Mutex::new(Vec::<String>::new()));

        let app = Router::new()
            .route(
                "/v1/messages",
                post(|State(state): State<MockSteerState>, body: String| async move {
                    state.captured_bodies.lock().unwrap().push(body);
                    let step = state.counter.fetch_add(1, Ordering::SeqCst);
                    let sse_body = if step == 0 {
                        state
                            .steering_queue
                            .lock()
                            .unwrap()
                            .push(SteeringMessage {
                                text: "Follow up with the screenshot".into(),
                                attachments: vec!["uploads/pic.png".into()],
                                kind: crate::runtimes::SteerKind::User,
                                already_emitted: false,
                            });
                        concat!(
                            "event: message_start\n",
                            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n\n",
                            "event: content_block_start\n",
                            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Initial reply\"}}\n\n",
                            "event: content_block_stop\n",
                            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "event: message_delta\n",
                            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":8}}\n\n",
                            "event: message_stop\n",
                            "data: {\"type\":\"message_stop\"}\n\n",
                        )
                    } else {
                        concat!(
                            "event: message_start\n",
                            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":80,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n\n",
                            "event: content_block_start\n",
                            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Handled steered follow-up\"}}\n\n",
                            "event: content_block_stop\n",
                            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "event: message_delta\n",
                            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":10}}\n\n",
                            "event: message_stop\n",
                            "data: {\"type\":\"message_stop\"}\n\n",
                        )
                    };
                    ([("content-type", "text/event-stream")], sse_body).into_response()
                }),
            )
            .with_state(MockSteerState {
                counter: counter.clone(),
                steering_queue: steering_queue.clone(),
                captured_bodies: captured_bodies.clone(),
            });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join("home"));
        paths.ensure_dirs().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();

        store_provider_secret(
            &paths,
            "anthropic",
            &ProviderSecretPayload {
                api_key: Some("sk-ant-test-key-12345678".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let store = Arc::new(Store::open(&paths.db_file()).unwrap());
        let project = store.register_project("m1", &work, Some("Demo")).unwrap();
        let now = blirp_core::now_ms();
        let session = Session {
            id: blirp_core::new_id(),
            project_id: project.id.clone(),
            machine_id: "m1".into(),
            agent: "native".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: work.to_string_lossy().into_owned(),
            title: Some("Test native steer".into()),
            status: SessionStatus::Working,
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
            permission_mode: Some(PermissionMode::Ask),
            context_used: 0,
            context_limit: 1_000_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            spawned_by_tool_call_id: None,
            agent_type: None,
            code_mode: false,
        };
        store.insert_session(&session).unwrap();

        let mut cfg = Config::default();
        cfg.providers.insert(
            "anthropic".into(),
            ProviderConfig {
                enabled: true,
                base_url: Some(format!("http://{addr}")),
                ..Default::default()
            },
        );

        let http = providers::build_http_client().unwrap();
        let engine = NativeEngine::new(
            paths,
            store.clone(),
            http,
            ToolRegistry::new(McpManager::new()),
        );
        let gate = Arc::new(ApprovalGate::new());
        let (tx, _rx) = mpsc::unbounded_channel();

        let res = engine
            .run_turn(
                &cfg,
                NativeTurnParams {
                    session_id: session.id.clone(),
                    project_id: project.id.clone(),
                    turn_id: "turn_steer".into(),
                    cwd: work,
                    provider_id: "anthropic".into(),
                    model_id: "claude-sonnet-4-6".into(),
                    effort: EffortLevel::Medium,
                    permission_mode: PermissionMode::Ask,
                    prompt: "Initial prompt".into(),
                    attachments: Vec::new(),
                    inject_memory: false,
                    handoff_prefix: None,
                    steering_queue: steering_queue.clone(),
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
                gate,
                tx,
                CancellationToken::new(),
            )
            .await;

        assert_eq!(res.stop_reason, StopReason::EndTurn);
        assert_eq!(res.final_text, "Handled steered follow-up");
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        assert!(steering_queue.lock().unwrap().is_empty());

        let bodies = captured_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[1].contains("Mid-turn user update (blirp harness)"));
        assert!(bodies[1].contains("Follow up with the screenshot"));
        assert!(bodies[1].contains("uploads/pic.png"));

        let turns = store.list_harness_turns(&session.id).unwrap();
        assert_eq!(turns.len(), 4); // user, assistant, steered user, assistant
        assert!(turns[2].canonical_json.contains("uploads/pic.png"));

        let (events, _) = store.events_page(&session.id, -1, 50).unwrap();
        let steered_ev = events
            .iter()
            .find(|e| e.kind == EventKind::User && e.text == "Follow up with the screenshot")
            .expect("steered user event persisted");
        assert_eq!(
            steered_ev
                .meta
                .as_ref()
                .and_then(|m| m.get("attachments"))
                .cloned(),
            Some(json!(["uploads/pic.png"]))
        );

        server_task.abort();
    }
}
