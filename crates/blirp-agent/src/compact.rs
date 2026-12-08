//! Context token estimation, auto-compaction trigger, and structured session compaction.

use crate::context;
use crate::ir::{CanonicalMessage, CanonicalRole, ContentPart};
use crate::providers::{self, ProviderError};
use blirp_core::config::Config;
use blirp_core::model::{Event, EventKind, HarnessEvent};
use blirp_core::redact::redact;
use blirp_core::store::{Store, StoredTurn};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MIN_KEEP_USER_TURNS: usize = 2;
const MIN_KEEP_MESSAGES: usize = 6;
const COMPACT_TRANSCRIPT_CHAR_BUDGET: usize = 48_000;
const COMPACT_USER_MSG_CHAR_LIMIT: usize = 6_000;

#[derive(Debug, Clone)]
pub struct CompactResult {
    pub before_tokens: i64,
    pub after_tokens: i64,
    pub summary: String,
}

#[derive(Debug, thiserror::Error)]
pub enum CompactError {
    #[error("nothing to compact (conversation is already short)")]
    NothingToCompact,
    #[error("provider error during compaction: {0}")]
    Provider(#[from] ProviderError),
    #[error("store error during compaction: {0}")]
    Store(#[from] blirp_core::store::StoreError),
}

/// Fast, conservative heuristic (~4 chars per token + structural overhead).
pub fn estimate_messages_tokens(messages: &[CanonicalMessage]) -> i64 {
    let mut total: usize = 0;
    for msg in messages {
        total += 8;
        for part in &msg.parts {
            match part {
                ContentPart::Text { text } => {
                    total += text.len().div_ceil(4);
                }
                ContentPart::Thinking { text, .. } => {
                    total += text.len().div_ceil(4);
                }
                ContentPart::ToolCall {
                    name, arguments, ..
                } => {
                    total += name.len().div_ceil(4) + arguments.to_string().len().div_ceil(4) + 12;
                }
                ContentPart::ToolResult { content, .. } => {
                    total += content.len().div_ceil(4) + 10;
                }
                ContentPart::Image { .. } => {
                    total += 1024;
                }
            }
        }
    }
    i64::try_from(total).unwrap_or(i64::MAX)
}

/// Returns `true` when `context_used / context_limit >= threshold`.
pub fn should_auto_compact(context_used: i64, context_limit: i64, threshold: f64) -> bool {
    if context_limit <= 0 || context_used <= 0 {
        return false;
    }
    let clamped = threshold.clamp(0.5, 0.98);
    (context_used as f64 / context_limit as f64) >= clamped
}

fn turn_role(turn: &StoredTurn) -> CanonicalRole {
    if let Ok(msg) = serde_json::from_str::<CanonicalMessage>(&turn.canonical_json) {
        return msg.role;
    }
    match turn.role.as_str() {
        "assistant" => CanonicalRole::Assistant,
        "tool" => CanonicalRole::Tool,
        _ => CanonicalRole::User,
    }
}

/// Choose a safe compaction boundary index `split_idx` into `turns` such that:
/// - `older = &turns[..split_idx]` is non-empty (returns `None` if there is nothing safe to compact),
/// - `recent = &turns[split_idx..]` preserves at least the last `min_keep_user_turns` user turns
///   and at least `min_keep_msgs` messages when available, and
/// - `recent[0]` is NEVER a `CanonicalRole::Tool` message (so an `Assistant(ToolCall)` and its
///   matching `Tool(ToolResult)` are never severed across the compaction boundary).
pub fn find_safe_split_index(
    turns: &[StoredTurn],
    min_keep_user_turns: usize,
    min_keep_msgs: usize,
) -> Option<usize> {
    if turns.len() <= 2 {
        return None;
    }
    let roles: Vec<CanonicalRole> = turns.iter().map(turn_role).collect();

    // Start from `turns.len().saturating_sub(min_keep_msgs)` and walk backwards
    // until we have kept at least `min_keep_user_turns` user messages (when enough exist).
    let mut split_idx = turns.len().saturating_sub(min_keep_msgs.max(1));
    let user_count_after = |idx: usize| -> usize {
        roles[idx..]
            .iter()
            .filter(|r| **r == CanonicalRole::User)
            .count()
    };
    while split_idx > 0 && user_count_after(split_idx) < min_keep_user_turns {
        split_idx -= 1;
    }

    // If walking back for `min_keep_user_turns` consumed the entire history
    // (e.g. a single huge user turn with 30 tool steps), fall back to keeping
    // the latest `min_keep_msgs` messages so long single turns can still compact.
    if split_idx == 0 {
        split_idx = turns.len().saturating_sub(min_keep_msgs.max(2));
    }

    // Never start `recent` on a `Tool` message (which would orphan it from its
    // preceding `Assistant(ToolCall)`). Walk backwards to include the matching assistant turn.
    while split_idx > 0 && roles[split_idx] == CanonicalRole::Tool {
        split_idx -= 1;
    }

    // If walking back hit 0 (every earlier row was paired), try advancing forward
    // past the leading Tool messages instead so we still compact older context safely.
    if split_idx == 0 {
        let mut forward = turns.len().saturating_sub(min_keep_msgs.max(1)).max(1);
        while forward < turns.len() && roles[forward] == CanonicalRole::Tool {
            forward += 1;
        }
        if forward < turns.len() {
            split_idx = forward;
        }
    }

    (split_idx > 0 && split_idx < turns.len()).then_some(split_idx)
}

/// Summarize older canonical turns of `session_id` into a structured continuation
/// checkpoint, update `harness_turns` + `Session.compacted_at`, and emit
/// `HarnessEvent::Compacted`.
#[allow(clippy::too_many_arguments)]
pub async fn compact_session(
    client: &reqwest::Client,
    store: &Store,
    config: &Config,
    session_id: &str,
    provider_id: &str,
    model_id: &str,
    secret: Option<&str>,
    focus: Option<&str>,
    tx: &mpsc::UnboundedSender<HarnessEvent>,
    cancel: CancellationToken,
) -> Result<CompactResult, CompactError> {
    let turns = store.list_harness_turns(session_id)?;
    let Some(split_idx) = find_safe_split_index(&turns, MIN_KEEP_USER_TURNS, MIN_KEEP_MESSAGES)
    else {
        return Err(CompactError::NothingToCompact);
    };
    let older = &turns[..split_idx];
    let recent = &turns[split_idx..];

    let all_msgs: Vec<CanonicalMessage> = turns
        .iter()
        .filter_map(|t| serde_json::from_str::<CanonicalMessage>(&t.canonical_json).ok())
        .collect();
    let before_tokens = estimate_messages_tokens(&all_msgs);

    let mut user_requests = Vec::new();
    let mut transcript = String::new();
    for t in older {
        if let Ok(msg) = serde_json::from_str::<CanonicalMessage>(&t.canonical_json) {
            let role_tag = match msg.role {
                CanonicalRole::User => "USER",
                CanonicalRole::Assistant => "ASSISTANT",
                CanonicalRole::Tool => "TOOL",
            };
            for part in &msg.parts {
                match part {
                    ContentPart::Text { text } if !text.trim().is_empty() => {
                        let limit = if msg.role == CanonicalRole::User {
                            user_requests.push(context::clip_head_tail(
                                text.trim(),
                                COMPACT_USER_MSG_CHAR_LIMIT,
                            ));
                            COMPACT_USER_MSG_CHAR_LIMIT
                        } else {
                            2_500
                        };
                        transcript.push_str(&format!(
                            "{role_tag}: {}\n",
                            context::clip_head_tail(text.trim(), limit)
                        ));
                    }
                    ContentPart::ToolCall {
                        name, arguments, ..
                    } => {
                        transcript.push_str(&format!(
                            "TOOL_CALL {name}: {}\n",
                            clip(&arguments.to_string(), 400)
                        ));
                    }
                    ContentPart::ToolResult {
                        name,
                        content,
                        is_error,
                        ..
                    } => {
                        let status = if *is_error { "ERROR" } else { "OK" };
                        transcript.push_str(&format!(
                            "TOOL_RESULT {name} ({status}): {}\n",
                            clip(content, 600)
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    let board = store.get_harness_board(session_id).unwrap_or_default();
    let board_section = context::render_board_reminder(&board)
        .map(|b| format!("\n\nCurrent task checklist from blirp harness:\n{b}"))
        .unwrap_or_default();

    let user_requests_section = if user_requests.is_empty() {
        String::new()
    } else {
        let mut s = String::from(
            "\n\nChronological user prompts & steers in compacted window (preserve EVERY uncompleted item verbatim):\n",
        );
        for (i, req_text) in user_requests.iter().enumerate() {
            s.push_str(&format!("{}. {req_text}\n", i + 1));
        }
        s
    };

    let system_prompt = "\
You are compacting a coding agent session's earlier history for blirp's harness into a structured continuation checkpoint.
You MUST preserve every user requirement, steer addendum, and pending task without dropping earlier items.
Format your response with these exact sections:
## Active & Completed User Requests
- Itemized list of every requested item (including items added by mid-turn steers), explicitly marked [done], [in_progress], or [pending].
## Key Decisions & Constraints
- Architectural decisions, user preferences, explicit constraints, and rejected approaches.
## Files Read & Modified
- Exact file paths, key symbols/line numbers, and what changed.
## Current State & Exact Next Step
- Latest test/build status, open bugs/blockers, and the immediate next action to continue seamlessly.
Omit verbose raw file/command dumps.";

    let mut user_prompt = format!(
        "Produce a crisp, lossless continuation checkpoint (<= 900 words) covering the earlier conversation below.{board_section}{user_requests_section}\n\nEarlier conversation transcript:\n{}",
        context::clip_head_tail(&transcript, COMPACT_TRANSCRIPT_CHAR_BUDGET)
    );
    if let Some(f) = focus.filter(|s| !s.trim().is_empty()) {
        user_prompt.push_str(&format!("\n\nExtra focus requested by user: {f}"));
    }

    let summary = providers::complete_text(
        client,
        provider_id,
        model_id,
        config,
        secret,
        system_prompt,
        &user_prompt,
        3072,
        cancel,
    )
    .await?;

    let summary_clean = summary.trim().to_string();
    let summary_msg = CanonicalMessage::user_text(format!(
        "[Compacted earlier conversation checkpoint — preserve all still-pending items listed below]\n\n{summary_clean}"
    ));
    let summary_json = serde_json::to_string(&summary_msg).unwrap_or_else(|_| "{}".into());

    let keep_from_seq = recent.first().map_or(0, |t| t.turn_seq);
    let summary_seq = keep_from_seq.saturating_sub(1).max(0);
    let now = blirp_core::now_ms();
    let summary_turn = StoredTurn {
        session_id: session_id.to_string(),
        turn_seq: summary_seq,
        segment_id: blirp_core::new_id(),
        engine_kind: "native".into(),
        provider_id: provider_id.to_string(),
        model_id: model_id.to_string(),
        role: "user".into(),
        canonical_json: summary_json,
        created_at: now,
    };

    store.compact_harness_turns(session_id, keep_from_seq, &summary_turn)?;

    let mut after_msgs = vec![summary_msg];
    for t in recent {
        if let Ok(m) = serde_json::from_str::<CanonicalMessage>(&t.canonical_json) {
            after_msgs.push(m);
        }
    }
    let after_tokens = estimate_messages_tokens(&after_msgs);

    let _ = store.modify_session(session_id, |s| {
        s.compacted_at = Some(now);
        s.context_near_full_at = None;
        s.context_used = after_tokens;
        s.last_activity_at = now;
    });

    // Record a redacted Summary event in the replicated transcript table.
    if let Ok(seq) = store.next_event_seq(session_id) {
        let _ = store.insert_event(Event {
            session_id: session_id.to_string(),
            seq,
            ts: now,
            kind: EventKind::Summary,
            text: redact(&summary_clean).into_owned(),
            meta: Some(serde_json::json!({
                "compacted": true,
                "before_tokens": before_tokens,
                "after_tokens": after_tokens,
            })),
        });
    }

    let summary_preview: String = summary_clean.chars().take(240).collect();
    let _ = tx.send(HarnessEvent::Compacted {
        before_tokens,
        after_tokens,
        summary_preview,
    });

    Ok(CompactResult {
        before_tokens,
        after_tokens,
        summary: summary_clean,
    })
}

/// Compact a non-native runtime session (e.g. ACP or a runtime without an
/// established external session id) by building a lossless continuation
/// checkpoint preserving the task board, chronological user prompts/steers,
/// modified files, and most recent activity, compacting `harness_turns`,
/// recording a `Summary` event, and emitting `HarnessEvent::Compacted`.
pub fn compact_runtime_handoff(
    store: &Store,
    session_id: &str,
    provider_id: &str,
    model_id: &str,
    prior_context_used: i64,
    focus: Option<&str>,
    tx: &mpsc::UnboundedSender<HarnessEvent>,
) -> Result<CompactResult, CompactError> {
    let turns = store.list_harness_turns(session_id)?;
    if turns.is_empty() {
        return Err(CompactError::NothingToCompact);
    }

    let all_msgs: Vec<CanonicalMessage> = turns
        .iter()
        .filter_map(|t| serde_json::from_str::<CanonicalMessage>(&t.canonical_json).ok())
        .collect();
    let est_before = estimate_messages_tokens(&all_msgs);
    let before_tokens = prior_context_used.max(est_before);

    let mut summary = if let Ok(Some(session)) = store.get_session(session_id) {
        context::build_handoff_markdown(store, &session)
    } else {
        String::from(
            "[blirp harness session continuation — resume seamlessly without dropping prior requests]\n",
        )
    };

    // If the session has turns in `harness_turns` that weren't captured in `events`
    // (for instance in isolated unit tests), include the initial user prompt plus
    // the most recent user/assistant turns (tail-prioritized, not truncated at 16).
    let has_user_events = store
        .user_prompt_events(session_id, 1)
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if !has_user_events {
        let mut text_turns: Vec<(&str, String)> = Vec::new();
        for t in &turns {
            if let Ok(msg) = serde_json::from_str::<CanonicalMessage>(&t.canonical_json) {
                let role_tag = match msg.role {
                    CanonicalRole::User => "User",
                    CanonicalRole::Assistant => "Assistant",
                    CanonicalRole::Tool => continue,
                };
                let text: String = msg
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text { text } if !text.trim().is_empty() => Some(text.trim()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                if !text.is_empty() {
                    text_turns.push((role_tag, text));
                }
            }
        }
        if !text_turns.is_empty() {
            summary.push_str("\nConversation highlights:\n");
            let total = text_turns.len();
            let tail_start = total.saturating_sub(14);
            if tail_start > 0 {
                let (role, text) = &text_turns[0];
                summary.push_str(&format!(
                    "- {role} (initial): {}\n",
                    context::clip_head_tail(text, 1_000)
                ));
            }
            for (role, text) in &text_turns[tail_start..] {
                let limit = if *role == "User" { 1_000 } else { 500 };
                summary.push_str(&format!(
                    "- {role}: {}\n",
                    context::clip_head_tail(text, limit)
                ));
            }
        }
    }

    if let Some(f) = focus.map(str::trim).filter(|s| !s.is_empty()) {
        summary.push_str(&format!("\nFocus: {f}\n"));
    }

    let summary_clean = summary.trim().to_string();
    let summary_msg = CanonicalMessage::user_text(format!(
        "[Compacted earlier conversation checkpoint]\n\n{summary_clean}"
    ));
    let summary_json = serde_json::to_string(&summary_msg).unwrap_or_else(|_| "{}".into());

    let keep_from_seq = find_safe_split_index(&turns, 1, 2)
        .map(|idx| turns[idx].turn_seq)
        .unwrap_or_else(|| turns.last().map_or(0, |t| t.turn_seq + 1));
    let summary_seq = keep_from_seq.saturating_sub(1).max(0);
    let now = blirp_core::now_ms();
    let summary_turn = StoredTurn {
        session_id: session_id.to_string(),
        turn_seq: summary_seq,
        segment_id: blirp_core::new_id(),
        engine_kind: "runtime".into(),
        provider_id: provider_id.to_string(),
        model_id: model_id.to_string(),
        role: "user".into(),
        canonical_json: summary_json,
        created_at: now,
    };
    store.compact_harness_turns(session_id, keep_from_seq, &summary_turn)?;

    let after_tokens = estimate_messages_tokens(&[summary_msg]);
    let _ = store.modify_session(session_id, |s| {
        s.compacted_at = Some(now);
        s.context_near_full_at = None;
        s.context_used = after_tokens;
        s.last_activity_at = now;
    });
    if let Ok(seq) = store.next_event_seq(session_id) {
        let _ = store.insert_event(Event {
            session_id: session_id.to_string(),
            seq,
            ts: now,
            kind: EventKind::Summary,
            text: redact(&summary_clean).into_owned(),
            meta: Some(serde_json::json!({
                "compacted": true,
                "before_tokens": before_tokens,
                "after_tokens": after_tokens,
            })),
        });
    }

    let summary_preview: String = summary_clean.chars().take(240).collect();
    let _ = tx.send(HarnessEvent::Compacted {
        before_tokens,
        after_tokens,
        summary_preview,
    });

    Ok(CompactResult {
        before_tokens,
        after_tokens,
        summary: summary_clean,
    })
}

fn clip(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_turn(seq: i64, msg: &CanonicalMessage) -> StoredTurn {
        let role = match msg.role {
            CanonicalRole::User => "user",
            CanonicalRole::Assistant => "assistant",
            CanonicalRole::Tool => "tool",
        };
        StoredTurn {
            session_id: "s1".into(),
            turn_seq: seq,
            segment_id: "seg".into(),
            engine_kind: "native".into(),
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet-4-6".into(),
            role: role.into(),
            canonical_json: serde_json::to_string(msg).expect("json"),
            created_at: seq,
        }
    }

    #[test]
    fn token_estimator_and_threshold_checks() {
        let msgs = vec![
            CanonicalMessage::user_text("a".repeat(400)),
            CanonicalMessage::assistant_text("b".repeat(800)),
        ];
        let est = estimate_messages_tokens(&msgs);
        assert!((300..=350).contains(&est), "got {est}");

        assert!(!should_auto_compact(80_000, 100_000, 0.90));
        assert!(should_auto_compact(90_000, 100_000, 0.90));
        assert!(!should_auto_compact(1000, 0, 0.90));
    }

    #[test]
    fn find_safe_split_index_never_orphans_tool_result() {
        let mut turns = Vec::new();
        let mut seq = 0;
        turns.push(mk_turn(seq, &CanonicalMessage::user_text("Do A, B, C, D")));
        seq += 1;
        for i in 0..8 {
            turns.push(mk_turn(
                seq,
                &CanonicalMessage {
                    role: CanonicalRole::Assistant,
                    parts: vec![ContentPart::ToolCall {
                        id: format!("c{i}"),
                        name: "read_file".into(),
                        arguments: serde_json::json!({}),
                    }],
                },
            ));
            seq += 1;
            turns.push(mk_turn(
                seq,
                &CanonicalMessage {
                    role: CanonicalRole::Tool,
                    parts: vec![ContentPart::ToolResult {
                        call_id: format!("c{i}"),
                        name: "read_file".into(),
                        content: "ok".into(),
                        is_error: false,
                    }],
                },
            ));
            seq += 1;
        }
        turns.push(mk_turn(seq, &CanonicalMessage::assistant_text("done")));

        let split = find_safe_split_index(&turns, 2, 5).expect("safe split");
        assert!(split > 0 && split < turns.len());
        assert_ne!(
            turn_role(&turns[split]),
            CanonicalRole::Tool,
            "recent window must never start with an orphan ToolResult"
        );
    }

    #[test]
    fn compact_runtime_handoff_preserves_late_prompts_past_16_turns() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(&dir.path().join("blirp.db")).expect("store");
        let now = blirp_core::now_ms();
        let sess = blirp_core::model::Session {
            id: "s1".into(),
            project_id: "p1".into(),
            machine_id: "m1".into(),
            agent: "antigravity".into(),
            agent_session_id: None,
            origin: blirp_core::model::SessionOrigin::Blirp,
            cwd: "/tmp/demo".into(),
            title: Some("Multi-step".into()),
            status: blirp_core::model::SessionStatus::Working,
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
            engine_kind: blirp_core::model::EngineKind::Runtime,
            provider_id: Some("antigravity".into()),
            model_id: Some("default".into()),
            effort: None,
            permission_mode: None,
            context_used: 0,
            context_limit: 200_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            spawned_by_tool_call_id: None,
            agent_type: None,
            code_mode: false,
        };
        store.insert_session(&sess).expect("session");

        for i in 0..24 {
            let msg = if i == 0 {
                CanonicalMessage::user_text("Initial request: A, B, C, D")
            } else if i == 22 {
                CanonicalMessage::user_text("Late steer: also add E")
            } else if i % 2 == 0 {
                CanonicalMessage::user_text(format!("follow-up {i}"))
            } else {
                CanonicalMessage::assistant_text(format!("reply {i}"))
            };
            let turn = mk_turn(-1, &msg);
            store.append_harness_turn(&turn).expect("append turn");
        }

        let (tx, _rx) = mpsc::unbounded_channel();
        let res =
            compact_runtime_handoff(&store, "s1", "antigravity", "default", 50_000, None, &tx)
                .expect("compact runtime handoff");
        assert!(res.summary.contains("Initial request: A, B, C, D"));
        assert!(res.summary.contains("Late steer: also add E"));
    }
}
