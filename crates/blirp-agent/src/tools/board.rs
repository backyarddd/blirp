//! Built-in `update_board` task-board tool backed by `Store::put_harness_board`.

use crate::tools::{ToolContext, ToolOutput};
use blirp_core::model::{BoardItem, HarnessEvent};
use serde_json::Value as JsonValue;

/// Execute `update_board`: persist the session's task board items and emit
/// `HarnessEvent::BoardUpdated`.
pub fn update_board(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(raw_items) = args.get("items") else {
        return ToolOutput::err("missing required array argument `items`");
    };
    let items: Vec<BoardItem> = match serde_json::from_value(raw_items.clone()) {
        Ok(list) => list,
        Err(e) => return ToolOutput::err(format!("invalid `items` array: {e}")),
    };

    if let Err(e) = ctx.store.put_harness_board(&ctx.session_id, &items) {
        return ToolOutput::err(format!("failed to persist task board: {e}"));
    }

    let count = items.len();
    let _ = ctx.tx.send(HarnessEvent::BoardUpdated { items });

    ToolOutput::ok(
        format!("Updated task board ({count} items)."),
        format!("board updated ({count} items)"),
    )
}
