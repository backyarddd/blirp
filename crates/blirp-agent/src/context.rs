//! Unified blirp harness context, steer framing, task-board reminders,
//! request-time microcompaction, and lossless session handoffs.
//!
//! All execution backends — native API models (Anthropic, OpenAI, Gemini,
//! DeepSeek, OpenRouter, Ollama) and headless CLI runtimes (Claude Code,
//! Codex, Antigravity/ACP) — route through these helpers so context continuity
//! behaves consistently under blirp's harness rules.

use crate::ir::{CanonicalMessage, CanonicalRole, ContentPart};
use blirp_core::model::{BoardItem, BoardStatus, EventKind, Session};
use blirp_core::store::Store;
use std::collections::HashSet;

const KEEP_RECENT_TOOL_MSGS: usize = 6;
const MICROCOMPACT_CHAR_THRESHOLD: usize = 1_500;
const MICROCOMPACT_PREVIEW_CHARS: usize = 240;

const PRESERVED_TOOLS: &[&str] = &[
    "edit_file",
    "write_file",
    "update_board",
    "ask_user",
    "spawn_agent",
    "spawn_subagent",
];

/// Render the session's live task board as a concise, high-signal reminder
/// section for injection into system/steer context.
pub fn render_board_reminder(items: &[BoardItem]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let mut pending_or_active = 0usize;
    let mut out = String::from(
        "# Active task checklist (blirp harness)\n\
         Track every item below. Do not drop pending or in-progress items when handling follow-ups or steers unless the user explicitly cancels them:\n",
    );
    for item in items {
        let tag = match item.status {
            BoardStatus::Pending => {
                pending_or_active += 1;
                "pending"
            }
            BoardStatus::InProgress => {
                pending_or_active += 1;
                "in_progress"
            }
            BoardStatus::Done => "done",
            BoardStatus::Blocked => {
                pending_or_active += 1;
                "blocked"
            }
        };
        out.push_str(&format!("- [{tag}] {}\n", item.title.trim()));
    }
    if pending_or_active == 0 {
        return None;
    }
    Some(out.trim_end().to_string())
}

/// Frame a mid-turn user steer message consistently across all blirp backends.
///
/// - When `interrupted_turn` is `true` (e.g. ACP `session/cancel` -> `session/prompt`
///   or Codex `turn/interrupt` -> `turn/start` fallback), explicitly clarifies that
///   the previous turn was paused *only* to deliver this update (not abandoned) and
///   re-anchors the active request + live checklist so earlier items (A, B) are never
///   dropped when adding new items (E).
/// - When `interrupted_turn` is `false` (native mid-turn injection, Claude Code live
///   stdin injection, Codex live `turn/steer`), frames the message concisely as an
///   additive mid-turn update alongside any active checklist items.
pub fn format_mid_turn_steer(
    steer_text: &str,
    active_prompt: Option<&str>,
    board: &[BoardItem],
    interrupted_turn: bool,
) -> String {
    let trimmed = steer_text.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let mut sections = Vec::new();
    if interrupted_turn {
        sections.push(
            "[Mid-turn user update (blirp harness) — your previous turn was paused ONLY to deliver this message, NOT cancelled. Continue working and complete every still-pending item from the active request and checklist below unless this update explicitly removes or replaces it.]".to_string(),
        );
        if let Some(prev) = active_prompt.map(str::trim).filter(|s| !s.is_empty()) {
            sections.push(format!(
                "Active request before this update:\n{}",
                clip_head_tail(prev, 4_000)
            ));
        }
    } else {
        sections.push(
            "[Mid-turn user update (blirp harness) — incorporate this into your active turn and keep every still-pending item from the user's earlier request and checklist unless this update explicitly cancels or replaces it.]".to_string(),
        );
    }

    if let Some(checklist) = render_board_reminder(board) {
        sections.push(checklist);
    }

    sections.push(format!("New message from user:\n{trimmed}"));
    sections.join("\n\n")
}

/// Frame a completed background subagent notification consistently across all
/// blirp backends as a system `<task-notification>` update rather than a new
/// user message.
pub fn format_subagent_notification_steer(
    notice: &str,
    active_prompt: Option<&str>,
    board: &[BoardItem],
    interrupted_turn: bool,
) -> String {
    let trimmed = notice.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let mut sections = Vec::new();
    if interrupted_turn {
        sections.push(
            "[Background subagent notification (blirp harness) - your previous step paused at a clean tool boundary to deliver completed background subagent result(s). Incorporate the result(s) below and continue completing every still-pending item from the active request and checklist.]".to_string(),
        );
        if let Some(prev) = active_prompt.map(str::trim).filter(|s| !s.is_empty()) {
            sections.push(format!(
                "Active request before this update:\n{}",
                clip_head_tail(prev, 4_000)
            ));
        }
    } else {
        sections.push(
            "[Background subagent notification (blirp harness) - incorporate the completed background subagent result(s) below into your active turn and keep every still-pending item from the active request and checklist.]".to_string(),
        );
    }

    if let Some(checklist) = render_board_reminder(board) {
        sections.push(checklist);
    }

    sections.push(format!(
        "<task-notification>\n{trimmed}\n</task-notification>"
    ));
    sections.join("\n\n")
}

/// Produce an in-memory microcompacted copy of `messages` for native API calls
/// without mutating persisted `harness_turns`.
///
/// Preserves every user prompt, assistant message, recent tool outputs, small
/// tool outputs, and edit/board/subagent results verbatim; trims older verbose
/// read/search/shell outputs into compact stubs so user goals stay prominent and
/// context lasts much longer before full compaction.
pub fn microcompact_messages(messages: &[CanonicalMessage]) -> Vec<CanonicalMessage> {
    let tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| (m.role == CanonicalRole::Tool).then_some(idx))
        .collect();
    if tool_indices.len() <= KEEP_RECENT_TOOL_MSGS {
        return messages.to_vec();
    }
    let keep_from = tool_indices[tool_indices.len() - KEEP_RECENT_TOOL_MSGS];

    messages
        .iter()
        .enumerate()
        .map(|(idx, msg)| {
            if msg.role != CanonicalRole::Tool || idx >= keep_from {
                return msg.clone();
            }
            let parts = msg
                .parts
                .iter()
                .map(|part| match part {
                    ContentPart::ToolResult {
                        call_id,
                        name,
                        content,
                        is_error,
                    } if !*is_error
                        && !PRESERVED_TOOLS.iter().any(|t| t == name)
                        && content.chars().count() > MICROCOMPACT_CHAR_THRESHOLD =>
                    {
                        let char_len = content.chars().count();
                        let preview: String = content
                            .chars()
                            .take(MICROCOMPACT_PREVIEW_CHARS)
                            .collect();
                        ContentPart::ToolResult {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            content: format!(
                                "[Earlier `{name}` output ({char_len} chars) trimmed by blirp harness to preserve working context; re-run if needed]\n{preview}…"
                            ),
                            is_error: false,
                        }
                    }
                    other => other.clone(),
                })
                .collect();
            CanonicalMessage {
                role: msg.role,
                parts,
            }
        })
        .collect()
}

/// Clip `text` to at most `max_chars` characters while keeping BOTH the head
/// (30%, preserving initial goals/setup) and the tail (70%, preserving latest
/// state), instead of truncating away the recent end.
pub fn clip_head_tail(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    if max_chars < 64 {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        return out;
    }
    let marker_budget = 48usize;
    let body_budget = max_chars.saturating_sub(marker_budget);
    let head_len = (body_budget * 3) / 10;
    let tail_len = body_budget.saturating_sub(head_len);
    let omitted = total.saturating_sub(head_len + tail_len);

    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(total.saturating_sub(tail_len)).collect();
    format!("{head}\n\n[... {omitted} chars omitted ...]\n\n{tail}")
}

/// Build a lossless continuation handoff markdown from a session's live board,
/// all chronological user prompts/steers, modified files, and most recent events.
///
/// Used both on cross-engine model switches and as an automatic resume fallback
/// whenever an external CLI runtime (`session/load`, `thread/resume`) starts a
/// fresh external session for an existing blirp session.
pub fn build_handoff_markdown(store: &Store, session: &Session) -> String {
    const MAX_USER_PROMPT_CHARS: usize = 1_500;
    const MAX_TOTAL_USER_CHARS: usize = 12_000;

    let mut out = String::from(
        "[blirp harness session continuation — resume this session seamlessly without dropping any prior uncompleted requests]\n",
    );
    if let Some(ref title) = session.title {
        out.push_str(&format!("Session title: {title}\n"));
    }

    if let Ok(board) = store.get_harness_board(&session.id)
        && !board.is_empty()
    {
        out.push_str("\nTask checklist:\n");
        for item in board {
            out.push_str(&format!("- [{}] {}\n", item.status, item.title));
        }
    }

    if let Ok(user_events) = store.user_prompt_events(&session.id, 20)
        && !user_events.is_empty()
    {
        out.push_str("\nUser requests in chronological order:\n");
        let mut used_chars = 0usize;
        for (idx, ev) in user_events.iter().enumerate() {
            let trimmed = ev.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let remaining = MAX_TOTAL_USER_CHARS.saturating_sub(used_chars);
            if remaining < 80 {
                break;
            }
            let clipped = clip_head_tail(trimmed, MAX_USER_PROMPT_CHARS.min(remaining));
            used_chars = used_chars.saturating_add(clipped.chars().count());
            let is_steer = ev
                .meta
                .as_ref()
                .and_then(|m| m.get("steer"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let tag = if is_steer { "steer" } else { "prompt" };
            out.push_str(&format!("{}. ({tag}) {clipped}\n", idx + 1));
        }
    }

    if let Ok(recent) = store.recent_events(&session.id, 40)
        && !recent.is_empty()
    {
        let mut edited_files = Vec::new();
        let mut seen_files = HashSet::new();
        for ev in &recent {
            if ev.kind == EventKind::FileEdit {
                let path_hint = ev
                    .meta
                    .as_ref()
                    .and_then(|m| m.get("path"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| ev.text.lines().next().unwrap_or("").trim().to_string());
                if !path_hint.is_empty() && seen_files.insert(path_hint.clone()) {
                    edited_files.push(path_hint);
                }
            }
        }
        if !edited_files.is_empty() {
            out.push_str("\nRecently edited files:\n");
            for f in edited_files.into_iter().take(16) {
                out.push_str(&format!("- {f}\n"));
            }
        }

        out.push_str("\nMost recent conversation activity:\n");
        let start = recent.len().saturating_sub(18);
        for ev in &recent[start..] {
            let snippet = clip_head_tail(ev.text.trim(), 500);
            if !snippet.is_empty() {
                out.push_str(&format!("[{}] {snippet}\n", ev.kind));
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use blirp_core::model::{EngineKind, Event, SessionOrigin, SessionStatus};

    #[test]
    fn format_mid_turn_steer_preserves_active_request_and_board_on_interrupt() {
        let board = vec![
            BoardItem {
                id: "1".into(),
                title: "Item A".into(),
                status: BoardStatus::Done,
            },
            BoardItem {
                id: "2".into(),
                title: "Item B".into(),
                status: BoardStatus::InProgress,
            },
            BoardItem {
                id: "3".into(),
                title: "Item C".into(),
                status: BoardStatus::Pending,
            },
        ];
        let framed =
            format_mid_turn_steer("Also add item E", Some("Do A, B, C, and D"), &board, true);
        assert!(framed.contains("paused ONLY to deliver this message, NOT cancelled"));
        assert!(framed.contains("Do A, B, C, and D"));
        assert!(framed.contains("- [in_progress] Item B"));
        assert!(framed.contains("- [pending] Item C"));
        assert!(framed.contains("Also add item E"));

        let additive = format_mid_turn_steer("Also add item E", None, &board, false);
        assert!(additive.contains("incorporate this into your active turn"));
        assert!(!additive.contains("paused ONLY"));
        assert!(additive.contains("- [pending] Item C"));
        assert!(additive.contains("Also add item E"));
    }

    #[test]
    fn render_board_reminder_skips_fully_completed_boards() {
        let all_done = vec![BoardItem {
            id: "1".into(),
            title: "Done task".into(),
            status: BoardStatus::Done,
        }];
        assert!(render_board_reminder(&all_done).is_none());

        let mixed = vec![
            BoardItem {
                id: "1".into(),
                title: "Done task".into(),
                status: BoardStatus::Done,
            },
            BoardItem {
                id: "2".into(),
                title: "Pending task".into(),
                status: BoardStatus::Pending,
            },
        ];
        let reminder = render_board_reminder(&mixed).expect("reminder present");
        assert!(reminder.contains("- [done] Done task"));
        assert!(reminder.contains("- [pending] Pending task"));
    }

    #[test]
    fn microcompact_messages_trims_only_old_large_non_edit_tool_results() {
        let mut msgs = vec![CanonicalMessage::user_text("Do A, B, C, D")];
        for i in 0..8 {
            msgs.push(CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: vec![ContentPart::ToolCall {
                    id: format!("c{i}"),
                    name: if i == 0 { "edit_file" } else { "read_file" }.into(),
                    arguments: serde_json::json!({}),
                }],
            });
            msgs.push(CanonicalMessage {
                role: CanonicalRole::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id: format!("c{i}"),
                    name: if i == 0 { "edit_file" } else { "read_file" }.into(),
                    content: format!("payload-{i}-{}", "x".repeat(2_000)),
                    is_error: false,
                }],
            });
        }

        let compacted = microcompact_messages(&msgs);
        assert_eq!(compacted.len(), msgs.len());

        // User prompt untouched.
        assert_eq!(compacted[0], msgs[0]);

        // Index 2 is old `edit_file` result -> preserved verbatim.
        if let ContentPart::ToolResult { content, .. } = &compacted[2].parts[0] {
            assert!(content.len() > 2_000);
        } else {
            panic!("expected edit_file ToolResult");
        }

        // Index 4 is old `read_file` result -> trimmed to compact stub.
        if let ContentPart::ToolResult { content, .. } = &compacted[4].parts[0] {
            assert!(content.contains("trimmed by blirp harness"));
            assert!(content.len() < 500);
        } else {
            panic!("expected trimmed read_file ToolResult");
        }

        // Index 16 (most recent tool result) -> preserved verbatim.
        if let ContentPart::ToolResult { content, .. } = &compacted[16].parts[0] {
            assert!(content.len() > 2_000);
        } else {
            panic!("expected recent read_file ToolResult");
        }
    }

    #[test]
    fn clip_head_tail_preserves_both_ends() {
        let text = format!("START_MARKER_{}_END_MARKER", "m".repeat(500));
        let clipped = clip_head_tail(&text, 150);
        assert!(clipped.contains("START_MARKER"));
        assert!(clipped.contains("END_MARKER"));
        assert!(clipped.contains("chars omitted"));
    }

    #[test]
    fn build_handoff_markdown_reads_recent_events_and_all_user_prompts_past_40() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(&dir.path().join("blirp.db")).expect("store");
        let now = blirp_core::now_ms();
        let sess = Session {
            id: "s1".into(),
            project_id: "p1".into(),
            machine_id: "m1".into(),
            agent: "antigravity".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: "/tmp/demo".into(),
            title: Some("Long session".into()),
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
            engine_kind: EngineKind::Runtime,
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

        // Event 0: original user request A B C D
        store
            .insert_event(Event {
                session_id: "s1".into(),
                seq: 0,
                ts: now,
                kind: EventKind::User,
                text: "Please do A, B, C, and D".into(),
                meta: None,
            })
            .expect("ev 0");
        // Events 1..=55: intermediate tool calls/results
        for i in 1..=55 {
            store
                .insert_event(Event {
                    session_id: "s1".into(),
                    seq: i,
                    ts: now + i,
                    kind: EventKind::ToolResult,
                    text: format!("tool-step-{i}"),
                    meta: None,
                })
                .expect("tool ev");
        }
        // Event 56: late steer E
        store
            .insert_event(Event {
                session_id: "s1".into(),
                seq: 56,
                ts: now + 56,
                kind: EventKind::User,
                text: "Also add E to the list".into(),
                meta: Some(serde_json::json!({ "steer": true })),
            })
            .expect("ev 56");

        store
            .put_harness_board(
                "s1",
                &[BoardItem {
                    id: "b1".into(),
                    title: "Finish A and B".into(),
                    status: BoardStatus::Pending,
                }],
            )
            .expect("board");

        let md = build_handoff_markdown(&store, &sess);
        assert!(
            md.contains("Please do A, B, C, and D"),
            "missing initial prompt: {md}"
        );
        assert!(
            md.contains("Also add E to the list"),
            "missing late steer past seq 40: {md}"
        );
        assert!(
            md.contains("tool-step-55"),
            "missing latest activity past seq 40: {md}"
        );
        assert!(md.contains("Finish A and B"), "missing board item: {md}");
    }

    #[test]
    fn format_subagent_notification_steer_formats_cleanly() {
        let board = vec![BoardItem {
            id: "b1".into(),
            title: "Merge findings".into(),
            status: BoardStatus::Pending,
        }];

        assert_eq!(
            format_subagent_notification_steer("   \n\t  ", Some("orig"), &board, true),
            ""
        );

        let interrupted = format_subagent_notification_steer(
            "Subagent research finished: found 3 callers.",
            Some("Audit all callers and update docs"),
            &board,
            true,
        );
        assert!(interrupted.contains(
            "[Background subagent notification (blirp harness) - your previous step paused at a clean tool boundary to deliver completed background subagent result(s). Incorporate the result(s) below and continue completing every still-pending item from the active request and checklist.]"
        ));
        assert!(
            interrupted
                .contains("Active request before this update:\nAudit all callers and update docs")
        );
        assert!(interrupted.contains("Merge findings"));
        assert!(interrupted.ends_with(
            "<task-notification>\nSubagent research finished: found 3 callers.\n</task-notification>"
        ));
        assert!(!interrupted.contains("New message from user:"));

        let live = format_subagent_notification_steer(
            "  Subagent tests passed.  ",
            Some("Audit all callers and update docs"),
            &board,
            false,
        );
        assert!(live.contains(
            "[Background subagent notification (blirp harness) - incorporate the completed background subagent result(s) below into your active turn and keep every still-pending item from the active request and checklist.]"
        ));
        assert!(!live.contains("Active request before this update:"));
        assert!(live.contains("Merge findings"));
        assert!(
            live.ends_with("<task-notification>\nSubagent tests passed.\n</task-notification>")
        );
        assert!(!live.contains("New message from user:"));
    }
}
