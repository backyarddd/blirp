//! OpenAI Responses API streaming SSE adapter (`/v1/responses`).

use crate::ir::{
    CanonicalRole, CompletionRequest, ContentPart, ProviderDelta, UsageReport,
    project_messages_for_provider,
};
use crate::providers::ProviderError;
use crate::providers::sse::SseDecoder;
use blirp_core::model::{EffortLevel, StopReason};
use futures_util::StreamExt;
use serde_json::{Value as JsonValue, json};
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const DEFAULT_BASE: &str = "https://api.openai.com";

fn responses_url(base_url: Option<&str>) -> String {
    let base = base_url.unwrap_or(DEFAULT_BASE).trim_end_matches('/');
    if base.ends_with("/v1/responses") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/responses")
    } else {
        format!("{base}/v1/responses")
    }
}

fn effort_str(model_id: &str, effort: EffortLevel) -> &'static str {
    match effort {
        EffortLevel::Low => "low",
        EffortLevel::Medium => "medium",
        EffortLevel::High => "high",
        EffortLevel::Xhigh => {
            if model_id.starts_with("gpt-5.4") {
                "xhigh"
            } else {
                "high"
            }
        }
    }
}

fn build_request_body(req: &CompletionRequest) -> JsonValue {
    let projected = project_messages_for_provider(&req.messages, "openai");
    let mut input: Vec<JsonValue> = Vec::new();

    for msg in projected {
        match msg.role {
            CanonicalRole::User => {
                let mut content = Vec::new();
                for part in msg.parts {
                    match part {
                        ContentPart::Text { text } if !text.is_empty() => {
                            content.push(json!({ "type": "input_text", "text": text }));
                        }
                        ContentPart::Image { media_type, base64 } => {
                            content.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{media_type};base64,{base64}"),
                            }));
                        }
                        _ => {}
                    }
                }
                if !content.is_empty() {
                    input.push(json!({ "role": "user", "content": content }));
                }
            }
            CanonicalRole::Assistant => {
                let mut text_blocks = Vec::new();
                let mut call_items = Vec::new();

                for part in msg.parts {
                    match part {
                        ContentPart::Thinking {
                            text,
                            encrypted_blob: Some(blob),
                            ..
                        } => {
                            let summary = if text.is_empty() {
                                Vec::new()
                            } else {
                                vec![json!({ "type": "summary_text", "text": text })]
                            };
                            input.push(json!({
                                "type": "reasoning",
                                "encrypted_content": blob,
                                "summary": summary,
                            }));
                        }
                        ContentPart::Text { text } if !text.is_empty() => {
                            text_blocks.push(json!({ "type": "output_text", "text": text }));
                        }
                        ContentPart::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            call_items.push(json!({
                                "type": "function_call",
                                "call_id": id,
                                "name": name,
                                "arguments": arguments.to_string(),
                            }));
                        }
                        _ => {}
                    }
                }

                if !text_blocks.is_empty() {
                    input.push(json!({ "role": "assistant", "content": text_blocks }));
                }
                input.extend(call_items);
            }
            CanonicalRole::Tool => {
                for part in msg.parts {
                    if let ContentPart::ToolResult {
                        call_id, content, ..
                    } = part
                    {
                        input.push(json!({
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": content,
                        }));
                    }
                }
            }
        }
    }

    let tools_json: Vec<JsonValue> = req
        .tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.input_schema,
            })
        })
        .collect();

    let mut body = json!({
        "model": req.model_id,
        "stream": true,
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "reasoning": { "effort": effort_str(&req.model_id, req.effort) },
        "max_output_tokens": req.max_tokens.max(1024),
        "input": input,
    });

    if let Some(obj) = body.as_object_mut() {
        let instructions = req.combined_system_prompt();
        if !instructions.trim().is_empty() {
            obj.insert("instructions".into(), JsonValue::String(instructions));
        }
        if !tools_json.is_empty() {
            obj.insert("tools".into(), JsonValue::Array(tools_json));
        }
    }

    body
}

#[derive(Debug, Default)]
struct PendingCall {
    call_id: String,
    name: String,
    args_buf: String,
}

pub async fn stream_completion(
    client: &reqwest::Client,
    base_url: Option<&str>,
    api_key: &str,
    req: &CompletionRequest,
    cancel: CancellationToken,
) -> Result<mpsc::UnboundedReceiver<Result<ProviderDelta, ProviderError>>, ProviderError> {
    let url = responses_url(base_url);
    let body = build_request_body(req);

    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        r = client
            .post(&url)
            .bearer_auth(api_key)
            .header("content-type", "application/json")
            .json(&body)
            .send() => r.map_err(|e| ProviderError::Transport(e.to_string()))?,
    };

    let status = resp.status();
    if !status.is_success() {
        let code = status.as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err(ProviderError::http_status("openai", code, text));
    }

    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut stream = resp.bytes_stream();
        let mut decoder = SseDecoder::new();
        let mut calls: HashMap<String, PendingCall> = HashMap::new();
        let mut emitted_calls: HashSet<String> = HashSet::new();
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
                    &mut calls,
                    &mut emitted_calls,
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

#[allow(clippy::too_many_arguments)]
fn handle_sse_event(
    event_name: &Option<String>,
    data: &str,
    calls: &mut HashMap<String, PendingCall>,
    emitted_calls: &mut HashSet<String>,
    usage: &mut UsageReport,
    stop_reason: &mut StopReason,
    done_emitted: &mut bool,
    tx: &mpsc::UnboundedSender<Result<ProviderDelta, ProviderError>>,
) -> Result<(), ProviderError> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(());
    }
    let val: JsonValue = serde_json::from_str(trimmed)
        .map_err(|e| ProviderError::Protocol(format!("openai responses invalid SSE JSON: {e}")))?;

    let ev_type = event_name
        .as_deref()
        .or_else(|| val.get("type").and_then(JsonValue::as_str))
        .unwrap_or("");

    match ev_type {
        "response.output_text.delta" => {
            if let Some(delta) = val.get("delta").and_then(JsonValue::as_str)
                && !delta.is_empty()
            {
                let _ = tx.send(Ok(ProviderDelta::TextDelta(delta.to_string())));
            }
        }
        "response.reasoning_summary_text.delta" => {
            if let Some(delta) = val.get("delta").and_then(JsonValue::as_str)
                && !delta.is_empty()
            {
                let _ = tx.send(Ok(ProviderDelta::ThinkingDelta(delta.to_string())));
            }
        }
        "response.output_item.added" => {
            if let Some(item) = val.get("item")
                && item.get("type").and_then(JsonValue::as_str) == Some("function_call")
            {
                let item_id = item
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                let call_id = item
                    .get("call_id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or(&item_id)
                    .to_string();
                let name = item
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                calls.insert(
                    item_id,
                    PendingCall {
                        call_id,
                        name,
                        args_buf: String::new(),
                    },
                );
            }
        }
        "response.function_call_arguments.delta" => {
            let item_id = val.get("item_id").and_then(JsonValue::as_str).unwrap_or("");
            if let Some(delta) = val.get("delta").and_then(JsonValue::as_str)
                && let Some(entry) = calls.get_mut(item_id)
            {
                entry.args_buf.push_str(delta);
            }
        }
        "response.output_item.done" => {
            if let Some(item) = val.get("item") {
                match item.get("type").and_then(JsonValue::as_str) {
                    Some("reasoning") => {
                        if let Some(enc) = item.get("encrypted_content").and_then(JsonValue::as_str)
                            && !enc.is_empty()
                        {
                            let _ = tx.send(Ok(ProviderDelta::EncryptedReasoning(enc.to_string())));
                        }
                    }
                    Some("function_call") => {
                        let item_id = item.get("id").and_then(JsonValue::as_str).unwrap_or("");
                        let tracked = calls.remove(item_id);
                        let call_id = item
                            .get("call_id")
                            .and_then(JsonValue::as_str)
                            .map(str::to_string)
                            .or_else(|| tracked.as_ref().map(|t| t.call_id.clone()))
                            .unwrap_or_else(|| item_id.to_string());
                        let name = item
                            .get("name")
                            .and_then(JsonValue::as_str)
                            .map(str::to_string)
                            .or_else(|| tracked.as_ref().map(|t| t.name.clone()))
                            .unwrap_or_default();
                        let raw_args = item
                            .get("arguments")
                            .and_then(JsonValue::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .or_else(|| tracked.map(|t| t.args_buf))
                            .unwrap_or_default();
                        if emitted_calls.insert(call_id.clone()) {
                            let arguments = if raw_args.trim().is_empty() {
                                json!({})
                            } else {
                                serde_json::from_str(&raw_args)
                                    .unwrap_or_else(|_| json!({ "_raw": raw_args }))
                            };
                            let _ = tx.send(Ok(ProviderDelta::ToolCall {
                                id: call_id,
                                name,
                                arguments,
                            }));
                        }
                    }
                    _ => {}
                }
            }
        }
        "response.completed" | "response.incomplete" => {
            if let Some(u) = val.pointer("/response/usage") {
                let raw_in = u
                    .get("input_tokens")
                    .and_then(JsonValue::as_i64)
                    .unwrap_or(0);
                let cached = u
                    .pointer("/input_tokens_details/cached_tokens")
                    .and_then(JsonValue::as_i64)
                    .unwrap_or(0);
                usage.tokens_in = raw_in.saturating_sub(cached);
                usage.cache_read = cached;
                usage.tokens_out = u
                    .get("output_tokens")
                    .and_then(JsonValue::as_i64)
                    .unwrap_or(0);
            }
            *stop_reason = if ev_type == "response.incomplete" {
                StopReason::MaxTokens
            } else {
                StopReason::EndTurn
            };
            *done_emitted = true;
            let _ = tx.send(Ok(ProviderDelta::Usage(*usage)));
            let _ = tx.send(Ok(ProviderDelta::Done {
                stop_reason: *stop_reason,
            }));
        }
        "response.failed" | "error" => {
            let msg = val
                .pointer("/response/error/message")
                .or_else(|| val.pointer("/error/message"))
                .and_then(JsonValue::as_str)
                .unwrap_or("OpenAI Responses stream error");
            return Err(ProviderError::Api {
                provider: "openai".into(),
                message: msg.to_string(),
                retryable: false,
            });
        }
        _ => {}
    }

    Ok(())
}
