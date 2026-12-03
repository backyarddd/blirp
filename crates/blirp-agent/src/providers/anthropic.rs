//! Anthropic Messages API streaming SSE adapter (`/v1/messages`).

use crate::ir::{
    CanonicalRole, CompletionRequest, ContentPart, ProviderDelta, UsageReport,
    project_messages_for_provider,
};
use crate::providers::ProviderError;
use crate::providers::sse::SseDecoder;
use blirp_core::model::{EffortLevel, StopReason};
use futures_util::StreamExt;
use serde_json::{Value as JsonValue, json};
use std::collections::HashMap;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_BASE: &str = "https://api.anthropic.com";

fn messages_url(base_url: Option<&str>) -> String {
    let base = base_url.unwrap_or(DEFAULT_BASE).trim_end_matches('/');
    if base.ends_with("/v1/messages") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

fn effort_str(effort: EffortLevel) -> &'static str {
    match effort {
        EffortLevel::Low => "low",
        EffortLevel::Medium => "medium",
        EffortLevel::High => "high",
        EffortLevel::Xhigh => "max",
    }
}

fn build_request_body(req: &CompletionRequest) -> JsonValue {
    let projected = project_messages_for_provider(&req.messages, "anthropic");

    // System blocks with ephemeral prompt caching on the static prefix.
    let mut system_blocks: Vec<JsonValue> = Vec::new();
    if !req.system_static.trim().is_empty() {
        system_blocks.push(json!({
            "type": "text",
            "text": req.system_static,
            "cache_control": { "type": "ephemeral" },
        }));
    }
    if !req.system_dynamic.trim().is_empty() {
        system_blocks.push(json!({
            "type": "text",
            "text": req.system_dynamic,
        }));
    }

    // Tools with cache_control breakpoint on the final tool definition.
    let mut tools_json: Vec<JsonValue> = req
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.input_schema,
            })
        })
        .collect();
    if let Some(last_tool) = tools_json.last_mut()
        && let Some(obj) = last_tool.as_object_mut()
    {
        obj.insert("cache_control".into(), json!({ "type": "ephemeral" }));
    }

    // Convert canonical messages into strictly alternating Anthropic messages.
    let mut anth_messages: Vec<(String, Vec<JsonValue>)> = Vec::new();
    for msg in projected {
        let role = match msg.role {
            CanonicalRole::User | CanonicalRole::Tool => "user",
            CanonicalRole::Assistant => "assistant",
        };
        let mut blocks = Vec::new();
        for part in msg.parts {
            match part {
                ContentPart::Text { text } => {
                    if !text.is_empty() {
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                }
                ContentPart::Thinking {
                    text,
                    signature: Some(sig),
                    ..
                } => {
                    blocks.push(json!({
                        "type": "thinking",
                        "thinking": text,
                        "signature": sig,
                    }));
                }
                ContentPart::Thinking { .. } => {}
                ContentPart::ToolCall {
                    id,
                    name,
                    arguments,
                } => {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": arguments,
                    }));
                }
                ContentPart::ToolResult {
                    call_id,
                    content,
                    is_error,
                    ..
                } => {
                    blocks.push(json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": content,
                        "is_error": is_error,
                    }));
                }
                ContentPart::Image { media_type, base64 } => {
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": media_type,
                            "data": base64,
                        }
                    }));
                }
            }
        }
        if blocks.is_empty() {
            continue;
        }
        if let Some((last_role, last_blocks)) = anth_messages.last_mut()
            && last_role == role
        {
            last_blocks.extend(blocks);
        } else {
            anth_messages.push((role.to_string(), blocks));
        }
    }

    // Place an ephemeral cache breakpoint on the penultimate message to reuse
    // prefix cache across multi-turn ReAct loops.
    if anth_messages.len() >= 2 {
        let penult_idx = anth_messages.len() - 2;
        if let Some(last_block) = anth_messages[penult_idx].1.last_mut()
            && let Some(obj) = last_block.as_object_mut()
        {
            obj.insert("cache_control".into(), json!({ "type": "ephemeral" }));
        }
    }

    let messages_json: Vec<JsonValue> = anth_messages
        .into_iter()
        .map(|(role, content)| json!({ "role": role, "content": content }))
        .collect();

    let mut body = json!({
        "model": req.model_id,
        "max_tokens": req.max_tokens.max(1024),
        "stream": true,
        "messages": messages_json,
    });

    if let Some(obj) = body.as_object_mut() {
        if !system_blocks.is_empty() {
            obj.insert("system".into(), JsonValue::Array(system_blocks));
        }
        if !tools_json.is_empty() {
            obj.insert("tools".into(), JsonValue::Array(tools_json));
        }
        if let Some(temp) = req.temperature {
            obj.insert("temperature".into(), json!(temp));
        }
        // Adaptive thinking + effort configuration for Claude 4.5/4.6 models.
        obj.insert("thinking".into(), json!({ "type": "adaptive" }));
        obj.insert(
            "output_config".into(),
            json!({ "effort": effort_str(req.effort) }),
        );
    }

    body
}

#[derive(Debug)]
enum ActiveBlock {
    Text,
    Thinking,
    ToolUse {
        id: String,
        name: String,
        json_buf: String,
    },
}

pub async fn stream_completion(
    client: &reqwest::Client,
    base_url: Option<&str>,
    api_key: &str,
    req: &CompletionRequest,
    cancel: CancellationToken,
) -> Result<mpsc::UnboundedReceiver<Result<ProviderDelta, ProviderError>>, ProviderError> {
    let url = messages_url(base_url);
    let body = build_request_body(req);

    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        r = client
            .post(&url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("x-api-key", api_key)
            .header("content-type", "application/json")
            .json(&body)
            .send() => r.map_err(|e| ProviderError::Transport(e.to_string()))?,
    };

    let status = resp.status();
    if !status.is_success() {
        let code = status.as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err(ProviderError::http_status("anthropic", code, text));
    }

    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut stream = resp.bytes_stream();
        let mut decoder = SseDecoder::new();
        let mut blocks: HashMap<usize, ActiveBlock> = HashMap::new();
        let mut usage = UsageReport::default();
        let mut stop_reason = StopReason::EndTurn;
        let mut done_emitted = false;

        loop {
            let next_chunk = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = tx.send(Err(ProviderError::Cancelled));
                    return;
                }
                c = stream.next() => c,
            };

            let (events, eof) = match next_chunk {
                Some(Ok(bytes)) => (decoder.push(&bytes), false),
                Some(Err(e)) => {
                    let _ = tx.send(Err(ProviderError::Transport(e.to_string())));
                    return;
                }
                None => (decoder.finish(), true),
            };

            for ev in events {
                if let Err(err) = handle_sse_event(
                    &ev.event,
                    &ev.data,
                    &mut blocks,
                    &mut usage,
                    &mut stop_reason,
                    &mut done_emitted,
                    &tx,
                ) {
                    let _ = tx.send(Err(err));
                    return;
                }
            }

            if eof {
                break;
            }
        }

        if !done_emitted {
            let _ = tx.send(Ok(ProviderDelta::Usage(usage)));
            let _ = tx.send(Ok(ProviderDelta::Done { stop_reason }));
        }
    });

    Ok(rx)
}

fn handle_sse_event(
    event_name: &Option<String>,
    data: &str,
    blocks: &mut HashMap<usize, ActiveBlock>,
    usage: &mut UsageReport,
    stop_reason: &mut StopReason,
    done_emitted: &mut bool,
    tx: &mpsc::UnboundedSender<Result<ProviderDelta, ProviderError>>,
) -> Result<(), ProviderError> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let val: JsonValue = serde_json::from_str(trimmed)
        .map_err(|e| ProviderError::Protocol(format!("anthropic invalid SSE JSON: {e}")))?;

    let ev_type = event_name
        .as_deref()
        .or_else(|| val.get("type").and_then(JsonValue::as_str))
        .unwrap_or("");

    match ev_type {
        "message_start" => {
            if let Some(u) = val.pointer("/message/usage") {
                if let Some(n) = u.get("input_tokens").and_then(JsonValue::as_i64) {
                    usage.tokens_in = n;
                }
                if let Some(n) = u.get("cache_read_input_tokens").and_then(JsonValue::as_i64) {
                    usage.cache_read = n;
                }
                if let Some(n) = u
                    .get("cache_creation_input_tokens")
                    .and_then(JsonValue::as_i64)
                {
                    usage.cache_write = n;
                }
            }
        }
        "content_block_start" => {
            let idx = val
                .get("index")
                .and_then(JsonValue::as_u64)
                .map(|n| n as usize)
                .unwrap_or(0);
            if let Some(cb) = val.get("content_block") {
                match cb.get("type").and_then(JsonValue::as_str) {
                    Some("text") => {
                        blocks.insert(idx, ActiveBlock::Text);
                        if let Some(text) = cb.get("text").and_then(JsonValue::as_str)
                            && !text.is_empty()
                        {
                            let _ = tx.send(Ok(ProviderDelta::TextDelta(text.to_string())));
                        }
                    }
                    Some("thinking") => {
                        blocks.insert(idx, ActiveBlock::Thinking);
                        if let Some(t) = cb.get("thinking").and_then(JsonValue::as_str)
                            && !t.is_empty()
                        {
                            let _ = tx.send(Ok(ProviderDelta::ThinkingDelta(t.to_string())));
                        }
                    }
                    Some("tool_use") => {
                        let id = cb
                            .get("id")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("")
                            .to_string();
                        let name = cb
                            .get("name")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("")
                            .to_string();
                        blocks.insert(
                            idx,
                            ActiveBlock::ToolUse {
                                id,
                                name,
                                json_buf: String::new(),
                            },
                        );
                    }
                    _ => {}
                }
            }
        }
        "content_block_delta" => {
            let idx = val
                .get("index")
                .and_then(JsonValue::as_u64)
                .map(|n| n as usize)
                .unwrap_or(0);
            if let Some(delta) = val.get("delta") {
                match delta.get("type").and_then(JsonValue::as_str) {
                    Some("text_delta") => {
                        if let Some(t) = delta.get("text").and_then(JsonValue::as_str)
                            && !t.is_empty()
                        {
                            let _ = tx.send(Ok(ProviderDelta::TextDelta(t.to_string())));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(t) = delta.get("thinking").and_then(JsonValue::as_str)
                            && !t.is_empty()
                        {
                            let _ = tx.send(Ok(ProviderDelta::ThinkingDelta(t.to_string())));
                        }
                    }
                    Some("signature_delta") => {
                        if let Some(sig) = delta.get("signature").and_then(JsonValue::as_str)
                            && !sig.is_empty()
                        {
                            let _ = tx.send(Ok(ProviderDelta::ThinkingSignature(sig.to_string())));
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta.get("partial_json").and_then(JsonValue::as_str)
                            && let Some(ActiveBlock::ToolUse { json_buf, .. }) =
                                blocks.get_mut(&idx)
                        {
                            json_buf.push_str(partial);
                        }
                    }
                    _ => {}
                }
            }
        }
        "content_block_stop" => {
            let idx = val
                .get("index")
                .and_then(JsonValue::as_u64)
                .map(|n| n as usize)
                .unwrap_or(0);
            if let Some(ActiveBlock::ToolUse { id, name, json_buf }) = blocks.remove(&idx) {
                let arguments = if json_buf.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&json_buf).unwrap_or_else(|_| json!({ "_raw": json_buf }))
                };
                let _ = tx.send(Ok(ProviderDelta::ToolCall {
                    id,
                    name,
                    arguments,
                }));
            }
        }
        "message_delta" => {
            if let Some(u) = val.get("usage")
                && let Some(out) = u.get("output_tokens").and_then(JsonValue::as_i64)
            {
                usage.tokens_out = out;
            }
            if let Some(sr) = val
                .pointer("/delta/stop_reason")
                .and_then(JsonValue::as_str)
            {
                *stop_reason = match sr {
                    "max_tokens" => StopReason::MaxTokens,
                    _ => StopReason::EndTurn,
                };
            }
        }
        "message_stop" => {
            *done_emitted = true;
            let _ = tx.send(Ok(ProviderDelta::Usage(*usage)));
            let _ = tx.send(Ok(ProviderDelta::Done {
                stop_reason: *stop_reason,
            }));
        }
        "error" => {
            let msg = val
                .pointer("/error/message")
                .and_then(JsonValue::as_str)
                .unwrap_or("Anthropic stream error");
            let err_type = val
                .pointer("/error/type")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let retryable = matches!(err_type, "overloaded_error" | "rate_limit_error");
            return Err(ProviderError::Api {
                provider: "anthropic".into(),
                message: msg.to_string(),
                retryable,
            });
        }
        _ => {}
    }

    Ok(())
}
