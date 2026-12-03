//! In-process project memory tools (`mem_search`, `mem_brief`, `mem_record`)
//! querying `blirp_core::store::Store` directly with zero stdio MCP overhead.

use crate::tools::{ToolContext, ToolOutput};
use blirp_core::model::{Record, RecordKind, RecordStatus, SearchHitKind};
use blirp_core::store::RecordFilter;
use serde_json::Value as JsonValue;

/// Execute `mem_search`: FTS5 full-text search across records and past transcripts.
pub fn mem_search(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(query) = args.get("query").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `query`");
    };
    let project_scope = args
        .get("project")
        .and_then(JsonValue::as_str)
        .unwrap_or("current");
    let project_id = match project_scope {
        "all" => None,
        "current" | "" => Some(ctx.project_id.as_str()),
        other => Some(other),
    };
    let kind = args
        .get("kind")
        .and_then(JsonValue::as_str)
        .and_then(|s| s.parse::<SearchHitKind>().ok());
    let limit = args
        .get("limit")
        .and_then(JsonValue::as_i64)
        .unwrap_or(10)
        .clamp(1, 50);

    let hits = match ctx.store.search(query, project_id, kind, limit) {
        Ok(h) => h,
        Err(e) => return ToolOutput::err(format!("memory search failed: {e}")),
    };

    if hits.is_empty() {
        return ToolOutput::ok(
            format!("No memory matches for `{query}`."),
            format!("mem_search `{query}` (0 hits)"),
        );
    }

    let mut out = String::new();
    for hit in &hits {
        let snippet = hit.snippet.replace(['\u{2}', '\u{3}'], "**");
        match hit.kind {
            SearchHitKind::Record => {
                out.push_str(&format!(
                    "- [record {}] {}: {}\n",
                    hit.record_id.as_deref().unwrap_or("?"),
                    hit.title.as_deref().unwrap_or("(untitled)"),
                    snippet
                ));
            }
            SearchHitKind::Event => {
                out.push_str(&format!(
                    "- [session {} seq {}] {}: {}\n",
                    hit.session_id.as_deref().unwrap_or("?"),
                    hit.seq.unwrap_or(0),
                    hit.title.as_deref().unwrap_or("(untitled)"),
                    snippet
                ));
            }
        }
    }

    ToolOutput::ok(out, format!("mem_search `{query}` ({} hits)", hits.len()))
}

/// Execute `mem_brief`: return the current project's brief and active records.
pub fn mem_brief(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let project_id = args
        .get("project")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty() && *s != "current")
        .unwrap_or(ctx.project_id.as_str());

    let brief = match ctx.store.get_brief(project_id) {
        Ok(b) => b,
        Err(e) => return ToolOutput::err(format!("failed to load brief: {e}")),
    };
    let records = match ctx.store.list_records(
        project_id,
        &RecordFilter {
            status: Some(RecordStatus::Active),
            kind: None,
        },
    ) {
        Ok(r) => r,
        Err(e) => return ToolOutput::err(format!("failed to load records: {e}")),
    };

    let mut out = String::new();
    match brief {
        Some(b) if !b.body_md.trim().is_empty() => {
            out.push_str("# Project Brief\n\n");
            out.push_str(b.body_md.trim());
            out.push_str("\n\n");
        }
        _ => {
            out.push_str("# Project Brief\n\n(No brief recorded yet.)\n\n");
        }
    }

    if !records.is_empty() {
        out.push_str("## Active Records\n");
        for r in &records {
            out.push_str(&format!(
                "- [{}] {} (id {}{}): {}\n",
                r.kind,
                r.title,
                r.id,
                if r.pinned { ", pinned" } else { "" },
                r.body.replace('\n', " ")
            ));
        }
    }

    ToolOutput::ok(out, format!("mem_brief ({} active records)", records.len()))
}

/// Execute `mem_record`: save a project memory record (decision/plan/note/open_thread/gotcha).
pub fn mem_record(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(kind_str) = args.get("kind").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `kind`");
    };
    let kind: RecordKind = match kind_str.parse() {
        Ok(k) => k,
        Err(_) => {
            return ToolOutput::err(format!(
                "invalid kind `{kind_str}`; expected one of: decision, plan, note, open_thread, gotcha"
            ));
        }
    };
    let Some(title) = args.get("title").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `title`");
    };
    let Some(body) = args.get("body").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `body`");
    };

    let now = blirp_core::now_ms();
    let rec = Record {
        id: blirp_core::new_id(),
        project_id: ctx.project_id.clone(),
        kind,
        title: title.trim().to_string(),
        body: body.trim().to_string(),
        status: RecordStatus::Active,
        pinned: false,
        source_session_id: Some(ctx.session_id.clone()),
        created_at: now,
        updated_at: now,
        updated_by: "agent".into(),
    };

    match ctx.store.create_record(rec) {
        Ok(saved) => ToolOutput::ok(
            format!(
                "Saved {} record `{}` (id {}).",
                saved.kind, saved.title, saved.id
            ),
            format!("mem_record [{}] {}", saved.kind, saved.title),
        ),
        Err(e) => ToolOutput::err(format!("failed to save record: {e}")),
    }
}
