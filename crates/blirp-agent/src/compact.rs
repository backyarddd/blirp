//! Context token estimation, auto-compaction trigger, and session compaction.

use crate::ir::{CanonicalMessage, CanonicalRole, ContentPart};
use crate::providers::{self, ProviderError};
use blirp_core::config::Config;
use blirp_core::model::{Event, EventKind, HarnessEvent};
use blirp_core::redact::redact;
use blirp_core::store::{Store, StoredTurn};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const KEEP_RECENT_TURNS: usize = 4;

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

/// Summarize older canonical turns of `session_id` into a single compacted turn,
/// update `harness_turns` + `Session.compacted_at`, and emit `HarnessEvent::Compacted`.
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
    if turns.len() <= 2 {
        return Err(CompactError::NothingToCompact);
    }

    let keep_count = if turns.len() > KEEP_RECENT_TURNS {
        KEEP_RECENT_TURNS
    } else {
        1
    };
    let split_idx = turns.len() - keep_count;
    let older = &turns[..split_idx];
    let recent = &turns[split_idx..];

    let all_msgs: Vec<CanonicalMessage> = turns
        .iter()
        .filter_map(|t| serde_json::from_str::<CanonicalMessage>(&t.canonical_json).ok())
        .collect();
    let before_tokens = estimate_messages_tokens(&all_msgs);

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
                        transcript.push_str(&format!("{role_tag}: {}\n", clip(text, 2000)));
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

    let system_prompt = "You are compacting a coding agent session's earlier conversation history into a concise, high-signal continuation checkpoint. Preserve: user goals, key architectural decisions, modified file paths, open bugs/TODOs, test outcomes, and exact symbol names. Omit verbose tool dumps.";
    let mut user_prompt = format!(
        "Summarize the following earlier conversation turns into a crisp continuation summary (<= 600 words):\n\n{}",
        clip(&transcript, 40_000)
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
        2048,
        cancel,
    )
    .await?;

    let summary_clean = summary.trim().to_string();
    let summary_msg = CanonicalMessage::user_text(format!(
        "[Compacted earlier conversation summary]\n\n{summary_clean}"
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
/// established external session id) by summarizing stored canonical turns into
/// a continuation checkpoint, compacting `harness_turns`, recording a `Summary`
/// event, and emitting `HarnessEvent::Compacted`.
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

    let mut summary =
        String::from("Compacted earlier conversation context. Continue cleanly from this state:\n");
    if let Some(f) = focus.map(str::trim).filter(|s| !s.is_empty()) {
        summary.push_str(&format!("\nFocus: {f}\n"));
    }
    let keep_count = turns.len().min(KEEP_RECENT_TURNS);
    let older_end = turns.len().saturating_sub(keep_count);
    let mut bullet_count = 0usize;
    for t in &turns[..older_end.max(turns.len())] {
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
            if !text.is_empty() && bullet_count < 16 {
                summary.push_str(&format!("- {role_tag}: {}\n", clip(&text, 280)));
                bullet_count += 1;
            }
        }
    }

    let summary_clean = summary.trim().to_string();
    let summary_msg = CanonicalMessage::user_text(format!(
        "[Compacted earlier conversation summary]\n\n{summary_clean}"
    ));
    let summary_json = serde_json::to_string(&summary_msg).unwrap_or_else(|_| "{}".into());

    let keep_from_seq = if turns.len() > 2 {
        turns[turns.len() - 2].turn_seq
    } else {
        turns.last().map_or(0, |t| t.turn_seq + 1)
    };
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
}
