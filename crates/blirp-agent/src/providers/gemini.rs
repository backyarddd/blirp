//! Google Gemini streaming SSE adapter
//! (`POST /v1beta/models/{model}:streamGenerateContent?alt=sse&key=...`).

use crate::ir::{
    CanonicalRole, CompletionRequest, ContentPart, ProviderDelta, UsageReport,
    project_messages_for_provider,
};
use crate::providers::ProviderError;
use crate::providers::sse::SseDecoder;
use blirp_core::model::{EffortLevel, StopReason};
use futures_util::StreamExt;
use serde_json::{Value as JsonValue, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const DEFAULT_BASE: &str = "https://generativelanguage.googleapis.com";

fn stream_url(base_url: Option<&str>, model_id: &str, api_key: &str) -> String {
    let base = base_url.unwrap_or(DEFAULT_BASE).trim_end_matches('/');
    let base = base.strip_suffix("/v1beta").unwrap_or(base);
    format!("{base}/v1beta/models/{model_id}:streamGenerateContent?alt=sse&key={api_key}")
}

fn thinking_budget(effort: EffortLevel) -> u32 {
    match effort {
        EffortLevel::Low => 1024,
        EffortLevel::Medium => 4096,
        EffortLevel::High => 12_288,
        EffortLevel::Xhigh => 24_576,
    }
}

fn build_request_body(req: &CompletionRequest) -> JsonValue {
    let projected = project_messages_for_provider(&req.messages, "gemini");
    let mut contents: Vec<JsonValue> = Vec::new();

    for msg in projected {
        let role = match msg.role {
            CanonicalRole::User | CanonicalRole::Tool => "user",
            CanonicalRole::Assistant => "model",
        };
        let mut parts: Vec<JsonValue> = Vec::new();
        for part in msg.parts {
            match part {
                ContentPart::Text { text } if !text.is_empty() => {
                    parts.push(json!({ "text": text }));
                }
                ContentPart::Image { media_type, base64 } => {
                    parts.push(json!({
                        "inlineData": {
                            "mimeType": media_type,
                            "data": base64,
                        }
                    }));
                }
                ContentPart::ToolCall {
                    name, arguments, ..
                } => {
                    parts.push(json!({
                        "functionCall": {
                            "name": name,
                            "args": arguments,
                        }
                    }));
                }
                ContentPart::ToolResult {
                    name,
                    content,
                    is_error,
                    ..
                } => {
                    parts.push(json!({
                        "functionResponse": {
                            "name": name,
                            "response": {
                                "result": content,
                                "isError": is_error,
                            }
                        }
                    }));
                }
                ContentPart::Thinking { .. } | ContentPart::Text { .. } => {}
            }
        }
        if !parts.is_empty() {
            contents.push(json!({ "role": role, "parts": parts }));
        }
    }

    let mut gen_cfg = json!({
        "maxOutputTokens": req.max_tokens.max(1024),
        "thinkingConfig": {
            "includeThoughts": true,
            "thinkingBudget": thinking_budget(req.effort),
        }
    });
    if let Some(temp) = req.temperature
        && let Some(obj) = gen_cfg.as_object_mut()
    {
        obj.insert("temperature".into(), json!(temp));
    }

    let mut body = json!({
        "contents": contents,
        "generationConfig": gen_cfg,
    });

    if let Some(obj) = body.as_object_mut() {
        let sys = req.combined_system_prompt();
        if !sys.trim().is_empty() {
            obj.insert(
                "systemInstruction".into(),
                json!({ "parts": [{ "text": sys }] }),
            );
        }
        if !req.tools.is_empty() {
            let decls: Vec<JsonValue> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    })
                })
                .collect();
            obj.insert("tools".into(), json!([{ "functionDeclarations": decls }]));
        }
    }

    body
}

pub async fn stream_completion(
    client: &reqwest::Client,
    base_url: Option<&str>,
    api_key: &str,
    req: &CompletionRequest,
    cancel: CancellationToken,
) -> Result<mpsc::UnboundedReceiver<Result<ProviderDelta, ProviderError>>, ProviderError> {
    let url = stream_url(base_url, &req.model_id, api_key);
    let body = build_request_body(req);

    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        r = client
            .post(&url)
            .header("content-type", "application/json")
            .json(&body)
            .send() => r.map_err(|e| ProviderError::Transport(e.to_string()))?,
    };

    let status = resp.status();
    if !status.is_success() {
        let code = status.as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err(ProviderError::http_status("gemini", code, text));
    }

    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut stream = resp.bytes_stream();
        let mut decoder = SseDecoder::new();
        let mut usage = UsageReport::default();
        let mut saw_usage = false;
        let mut stop_reason = StopReason::EndTurn;
        let mut call_counter: usize = 0;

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
                let val: JsonValue = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = tx.send(Err(ProviderError::Protocol(format!(
                            "gemini invalid SSE JSON: {e}"
                        ))));
                        return;
                    }
                };

                if let Some(u) = val.get("usageMetadata") {
                    saw_usage = true;
                    let prompt = u
                        .get("promptTokenCount")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                    let cached = u
                        .get("cachedContentTokenCount")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                    usage.cache_read = cached;
                    usage.tokens_in = prompt.saturating_sub(cached);
                    usage.tokens_out = u
                        .get("candidatesTokenCount")
                        .and_then(JsonValue::as_i64)
                        .unwrap_or(0);
                }

                if let Some(cand) = val
                    .get("candidates")
                    .and_then(JsonValue::as_array)
                    .and_then(|a| a.first())
                {
                    if let Some(parts) =
                        cand.pointer("/content/parts").and_then(JsonValue::as_array)
                    {
                        for part in parts {
                            let is_thought = part
                                .get("thought")
                                .and_then(JsonValue::as_bool)
                                .unwrap_or(false);
                            if let Some(text) = part.get("text").and_then(JsonValue::as_str)
                                && !text.is_empty()
                            {
                                if is_thought {
                                    let _ =
                                        tx.send(Ok(ProviderDelta::ThinkingDelta(text.to_string())));
                                } else {
                                    let _ = tx.send(Ok(ProviderDelta::TextDelta(text.to_string())));
                                }
                            }
                            if let Some(fc) = part.get("functionCall") {
                                call_counter += 1;
                                let name = fc
                                    .get("name")
                                    .and_then(JsonValue::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let arguments =
                                    fc.get("args").cloned().unwrap_or_else(|| json!({}));
                                let id = fc
                                    .get("id")
                                    .and_then(JsonValue::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| format!("gemini_call_{call_counter}"));
                                let _ = tx.send(Ok(ProviderDelta::ToolCall {
                                    id,
                                    name,
                                    arguments,
                                }));
                            }
                        }
                    }

                    if let Some(fr) = cand.get("finishReason").and_then(JsonValue::as_str) {
                        stop_reason = match fr {
                            "MAX_TOKENS" => StopReason::MaxTokens,
                            _ => StopReason::EndTurn,
                        };
                    }
                }
            }

            if eof {
                break;
            }
        }

        if saw_usage {
            let _ = tx.send(Ok(ProviderDelta::Usage(usage)));
        }
        let _ = tx.send(Ok(ProviderDelta::Done { stop_reason }));
    });

    Ok(rx)
}
