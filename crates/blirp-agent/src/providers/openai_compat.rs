//! OpenAI Chat Completions SSE adapter for DeepSeek, OpenRouter, Ollama, and
//! custom OpenAI-compatible endpoints.
//!
//! DeepSeek note: preserves `reasoning_content` verbatim on assistant messages
//! across tool-call loops and captures `delta.reasoning_content` +
//! `prompt_cache_hit_tokens` from usage.

use crate::catalog::{DEFAULT_OLLAMA_BASE_URL, DEFAULT_OPENROUTER_BASE_URL, default_base_url};
use crate::ir::{
    CanonicalRole, CompletionRequest, ContentPart, ProviderDelta, UsageReport,
    project_messages_for_provider,
};
use crate::providers::ProviderError;
use crate::providers::sse::SseDecoder;
use blirp_core::model::{EffortLevel, StopReason};
use futures_util::StreamExt;
use serde_json::{Value as JsonValue, json};
use std::collections::BTreeMap;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn completions_url(provider_id: &str, base_url: Option<&str>) -> String {
    let raw = base_url
        .or_else(|| default_base_url(provider_id))
        .unwrap_or(if provider_id == "ollama" {
            DEFAULT_OLLAMA_BASE_URL
        } else {
            DEFAULT_OPENROUTER_BASE_URL
        });
    let base = raw.trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else if base.ends_with("/v1") || base.ends_with("/api/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

fn openrouter_effort_str(effort: EffortLevel) -> &'static str {
    match effort {
        EffortLevel::Low => "low",
        EffortLevel::Medium => "medium",
        EffortLevel::High => "high",
        EffortLevel::Xhigh => "high",
    }
}

fn openrouter_supports_reasoning(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    lower.contains("claude")
        || lower.contains("deepseek-r1")
        || lower.contains("reasoner")
        || lower.contains("gpt-5")
        || lower.contains("/o3")
        || lower.contains("/o4")
        || lower.contains("gemini-2.5")
}

fn build_request_body(provider_id: &str, req: &CompletionRequest) -> JsonValue {
    let projected = project_messages_for_provider(&req.messages, provider_id);
    let mut messages: Vec<JsonValue> = Vec::new();

    let system = req.combined_system_prompt();
    if !system.trim().is_empty() {
        messages.push(json!({ "role": "system", "content": system }));
    }

    for msg in projected {
        match msg.role {
            CanonicalRole::User => {
                let has_image = msg
                    .parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::Image { .. }));
                if !has_image {
                    let text = msg.plain_text();
                    if !text.is_empty() {
                        messages.push(json!({ "role": "user", "content": text }));
                    }
                } else {
                    let mut parts = Vec::new();
                    for part in msg.parts {
                        match part {
                            ContentPart::Text { text } if !text.is_empty() => {
                                parts.push(json!({ "type": "text", "text": text }));
                            }
                            ContentPart::Image { media_type, base64 } => {
                                parts.push(json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("data:{media_type};base64,{base64}"),
                                    },
                                }));
                            }
                            _ => {}
                        }
                    }
                    if !parts.is_empty() {
                        messages.push(json!({ "role": "user", "content": parts }));
                    }
                }
            }
            CanonicalRole::Assistant => {
                let text = msg.plain_text();
                let reasoning = if provider_id == "deepseek" {
                    msg.reasoning_text()
                } else {
                    None
                };
                let tool_calls: Vec<JsonValue> = msg
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::ToolCall {
                            id,
                            name,
                            arguments,
                        } => Some(json!({
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": arguments.to_string(),
                            },
                        })),
                        _ => None,
                    })
                    .collect();

                if text.is_empty() && tool_calls.is_empty() && reasoning.is_none() {
                    continue;
                }

                let mut obj = serde_json::Map::new();
                obj.insert("role".into(), json!("assistant"));
                if text.is_empty() && !tool_calls.is_empty() {
                    obj.insert("content".into(), JsonValue::Null);
                } else {
                    obj.insert("content".into(), JsonValue::String(text));
                }
                if let Some(rc) = reasoning {
                    // CRITICAL for DeepSeek tool-calling loops: preserve verbatim.
                    obj.insert("reasoning_content".into(), JsonValue::String(rc));
                }
                if !tool_calls.is_empty() {
                    obj.insert("tool_calls".into(), JsonValue::Array(tool_calls));
                }
                messages.push(JsonValue::Object(obj));
            }
            CanonicalRole::Tool => {
                for part in msg.parts {
                    if let ContentPart::ToolResult {
                        call_id, content, ..
                    } = part
                    {
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": content,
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
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema,
                }
            })
        })
        .collect();

    let mut body = json!({
        "model": req.model_id,
        "stream": true,
        "messages": messages,
    });

    if let Some(obj) = body.as_object_mut() {
        if req.max_tokens > 0 {
            obj.insert("max_tokens".into(), json!(req.max_tokens));
        }
        if provider_id != "ollama" {
            obj.insert("stream_options".into(), json!({ "include_usage": true }));
        }
        if !tools_json.is_empty() {
            obj.insert("tools".into(), JsonValue::Array(tools_json));
        }
        if let Some(temp) = req.temperature {
            obj.insert("temperature".into(), json!(temp));
        }
        if provider_id == "openrouter" && openrouter_supports_reasoning(&req.model_id) {
            obj.insert(
                "reasoning".into(),
                json!({ "effort": openrouter_effort_str(req.effort) }),
            );
        }
    }

    body
}

#[derive(Debug, Default)]
struct PendingToolCall {
    id: String,
    name: String,
    args_buf: String,
}

pub async fn stream_completion(
    client: &reqwest::Client,
    provider_id: &str,
    base_url: Option<&str>,
    api_key: Option<&str>,
    req: &CompletionRequest,
    cancel: CancellationToken,
) -> Result<mpsc::UnboundedReceiver<Result<ProviderDelta, ProviderError>>, ProviderError> {
    let url = completions_url(provider_id, base_url);
    let body = build_request_body(provider_id, req);

    let mut builder = client
        .post(&url)
        .header("content-type", "application/json")
        .json(&body);

    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        builder = builder.bearer_auth(key);
    }
    if provider_id == "openrouter" {
        builder = builder
            .header("HTTP-Referer", "https://github.com/backyarddd/blirp")
            .header("X-Title", "blirp");
    }

    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        r = builder.send() => r.map_err(|e| ProviderError::Transport(e.to_string()))?,
    };

    let status = resp.status();
    if !status.is_success() {
        let code = status.as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err(ProviderError::http_status(provider_id, code, text));
    }

    let provider_owned = provider_id.to_string();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut stream = resp.bytes_stream();
        let mut decoder = SseDecoder::new();
        let mut pending_calls: BTreeMap<usize, PendingToolCall> = BTreeMap::new();
        let mut usage = UsageReport::default();
        let mut saw_usage = false;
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
                let trimmed = ev.data.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed == "[DONE]" {
                    flush_tool_calls(&mut pending_calls, &tx);
                    if saw_usage {
                        let _ = tx.send(Ok(ProviderDelta::Usage(usage)));
                    }
                    let _ = tx.send(Ok(ProviderDelta::Done { stop_reason }));
                    done_emitted = true;
                    break;
                }

                let val: JsonValue = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = tx.send(Err(ProviderError::Protocol(format!(
                            "{provider_owned} invalid SSE JSON: {e}"
                        ))));
                        return;
                    }
                };

                if let Some(err_obj) = val.get("error") {
                    let msg = err_obj
                        .get("message")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("upstream error");
                    let _ = tx.send(Err(ProviderError::Api {
                        provider: provider_owned,
                        message: msg.to_string(),
                        retryable: false,
                    }));
                    return;
                }

                if let Some(u) = val.get("usage").filter(|u| !u.is_null()) {
                    saw_usage = true;
                    let prompt_tokens = u
                        .get("prompt_tokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                    let cache_hit = u
                        .get("prompt_cache_hit_tokens")
                        .and_then(JsonValue::as_i64)
                        .or_else(|| {
                            u.pointer("/prompt_tokens_details/cached_tokens")
                                .and_then(JsonValue::as_i64)
                        })
                        .unwrap_or(0);
                    let cache_miss = u
                        .get("prompt_cache_miss_tokens")
                        .and_then(JsonValue::as_i64);
                    usage.cache_read = cache_hit;
                    usage.tokens_in =
                        cache_miss.unwrap_or_else(|| prompt_tokens.saturating_sub(cache_hit));
                    usage.tokens_out = u
                        .get("completion_tokens")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                }

                if let Some(choice) = val
                    .get("choices")
                    .and_then(JsonValue::as_array)
                    .and_then(|arr| arr.first())
                {
                    if let Some(delta) = choice.get("delta") {
                        // DeepSeek / OpenRouter reasoning stream fields.
                        if let Some(rc) = delta
                            .get("reasoning_content")
                            .or_else(|| delta.get("reasoning"))
                            .and_then(JsonValue::as_str)
                            && !rc.is_empty()
                        {
                            let _ = tx.send(Ok(ProviderDelta::ThinkingDelta(rc.to_string())));
                        }
                        if let Some(content) = delta.get("content").and_then(JsonValue::as_str)
                            && !content.is_empty()
                        {
                            let _ = tx.send(Ok(ProviderDelta::TextDelta(content.to_string())));
                        }
                        if let Some(tcs) = delta.get("tool_calls").and_then(JsonValue::as_array) {
                            for tc in tcs {
                                let idx = tc
                                    .get("index")
                                    .and_then(JsonValue::as_u64)
                                    .map(|n| n as usize)
                                    .unwrap_or(0);
                                let entry = pending_calls.entry(idx).or_default();
                                if let Some(id) = tc.get("id").and_then(JsonValue::as_str)
                                    && !id.is_empty()
                                {
                                    entry.id = id.to_string();
                                }
                                if let Some(func) = tc.get("function") {
                                    if let Some(name) = func.get("name").and_then(JsonValue::as_str)
                                        && !name.is_empty()
                                    {
                                        entry.name.push_str(name);
                                    }
                                    if let Some(args) =
                                        func.get("arguments").and_then(JsonValue::as_str)
                                    {
                                        entry.args_buf.push_str(args);
                                    }
                                }
                            }
                        }
                    }

                    if let Some(fr) = choice.get("finish_reason").and_then(JsonValue::as_str) {
                        stop_reason = match fr {
                            "length" => StopReason::MaxTokens,
                            _ => StopReason::EndTurn,
                        };
                    }
                }
            }

            if done_emitted || eof {
                break;
            }
        }

        if !done_emitted {
            flush_tool_calls(&mut pending_calls, &tx);
            if saw_usage {
                let _ = tx.send(Ok(ProviderDelta::Usage(usage)));
            }
            let _ = tx.send(Ok(ProviderDelta::Done { stop_reason }));
        }
    });

    Ok(rx)
}

fn flush_tool_calls(
    pending_calls: &mut BTreeMap<usize, PendingToolCall>,
    tx: &mpsc::UnboundedSender<Result<ProviderDelta, ProviderError>>,
) {
    let drained: Vec<(usize, PendingToolCall)> =
        std::mem::take(pending_calls).into_iter().collect();
    for (idx, call) in drained {
        if call.name.is_empty() {
            continue;
        }
        let id = if call.id.is_empty() {
            format!("call_{idx}")
        } else {
            call.id
        };
        let arguments = if call.args_buf.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&call.args_buf)
                .unwrap_or_else(|_| json!({ "_raw": call.args_buf }))
        };
        let _ = tx.send(Ok(ProviderDelta::ToolCall {
            id,
            name: call.name,
            arguments,
        }));
    }
}
