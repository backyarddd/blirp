//! Canonical provider-agnostic conversation IR (`CanonicalMessage`,
//! `ContentPart`, `ToolSpec`, `CompletionRequest`, `ProviderDelta`,
//! `UsageReport`) plus cross-provider projection and tool-call ID
//! normalization.

use blirp_core::model::{EffortLevel, StopReason};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalRole {
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_blob: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_provider: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: JsonValue,
    },
    ToolResult {
        call_id: String,
        name: String,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
    Image {
        media_type: String,
        base64: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonicalMessage {
    pub role: CanonicalRole,
    pub parts: Vec<ContentPart>,
}

impl CanonicalMessage {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: CanonicalRole::User,
            parts: vec![ContentPart::Text { text: text.into() }],
        }
    }

    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self {
            role: CanonicalRole::Assistant,
            parts: vec![ContentPart::Text { text: text.into() }],
        }
    }

    /// Concatenate all `Text` parts in order.
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            if let ContentPart::Text { text } = part {
                if !out.is_empty() && !text.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }

    /// Extract DeepSeek / reasoning text if present on an assistant message.
    pub fn reasoning_text(&self) -> Option<String> {
        let mut buf = String::new();
        for part in &self.parts {
            if let ContentPart::Thinking { text, .. } = part
                && !text.is_empty()
            {
                if !buf.is_empty() {
                    buf.push('\n');
                }
                buf.push_str(text);
            }
        }
        (!buf.is_empty()).then_some(buf)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: JsonValue,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompletionRequest {
    pub model_id: String,
    /// Static system instruction block (cacheable prefix Block 0).
    pub system_static: String,
    /// Dynamic session/project context block (memory brief, AGENTS.md, cwd).
    pub system_dynamic: String,
    pub messages: Vec<CanonicalMessage>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
    pub effort: EffortLevel,
    pub temperature: Option<f32>,
}

impl CompletionRequest {
    /// Combined system prompt for providers that take a single system string.
    pub fn combined_system_prompt(&self) -> String {
        match (
            self.system_static.trim().is_empty(),
            self.system_dynamic.trim().is_empty(),
        ) {
            (true, true) => String::new(),
            (false, true) => self.system_static.clone(),
            (true, false) => self.system_dynamic.clone(),
            (false, false) => format!("{}\n\n{}", self.system_static, self.system_dynamic),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageReport {
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

impl UsageReport {
    pub fn total_context_tokens(&self) -> i64 {
        self.tokens_in
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProviderDelta {
    TextDelta(String),
    ThinkingDelta(String),
    ThinkingSignature(String),
    EncryptedReasoning(String),
    ToolCall {
        id: String,
        name: String,
        arguments: JsonValue,
    },
    Usage(UsageReport),
    Done {
        stop_reason: StopReason,
    },
}

/// Normalize a tool call ID for the target provider's syntax constraints.
///
/// - `anthropic`: `[a-zA-Z0-9_-]{1,64}`
/// - `openai` / `deepseek` / `openrouter` / `ollama` / `gemini`: safe ASCII
///   identifier up to 64 chars so round-trips remain deterministic across
///   provider switches.
pub fn normalize_tool_call_id(provider_id: &str, raw_id: &str) -> String {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return "call_0".to_string();
    }

    let max_len = match provider_id {
        "anthropic" => 64,
        "openai" => 64,
        _ => 64,
    };

    let valid_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if trimmed.len() <= max_len && trimmed.chars().all(valid_char) {
        return trimmed.to_string();
    }

    // Deterministic sanitization with a short blake3 suffix so collisions are impossible.
    let hash = blake3::hash(trimmed.as_bytes());
    let suffix = &hash.to_hex()[..12];
    let mut prefix: String = trimmed
        .chars()
        .map(|c| if valid_char(c) { c } else { '_' })
        .take(max_len.saturating_sub(suffix.len() + 1))
        .collect();
    if prefix.is_empty() {
        prefix.push_str("call");
    }
    format!("{prefix}_{suffix}")
}

/// Project canonical conversation history for `target_provider`.
///
/// Rules:
/// - Anthropic `signature` on `Thinking` parts is preserved ONLY when
///   `origin_provider == "anthropic"` and `target_provider == "anthropic"`.
/// - OpenAI Responses `encrypted_blob` on `Thinking` parts is preserved ONLY
///   when `origin_provider == "openai"` and `target_provider == "openai"`.
/// - DeepSeek `Thinking` text (`reasoning_content`) is preserved ONLY when
///   `origin_provider == "deepseek"` and `target_provider == "deepseek"`.
/// - When switching across providers, provider-opaque thinking blobs and
///   signatures are stripped cleanly (and cross-provider thinking blocks are
///   omitted so the target API never rejects foreign/unsigned thinking blocks).
/// - All `ToolCall.id` and `ToolResult.call_id` fields are deterministically
///   normalized via [`normalize_tool_call_id`] so pairs always remain linked.
pub fn project_messages_for_provider(
    messages: &[CanonicalMessage],
    target_provider: &str,
) -> Vec<CanonicalMessage> {
    let mut projected = Vec::with_capacity(messages.len());

    for msg in messages {
        let mut parts = Vec::with_capacity(msg.parts.len());

        for part in &msg.parts {
            match part {
                ContentPart::Thinking {
                    text,
                    signature,
                    encrypted_blob,
                    origin_provider,
                } => {
                    let origin = origin_provider.as_deref();
                    let same_provider = origin == Some(target_provider);
                    if !same_provider {
                        // Never leak opaque provider-bound reasoning blobs or
                        // unsigned thinking blocks across provider boundaries.
                        continue;
                    }
                    match target_provider {
                        "anthropic" => {
                            // Anthropic requires a valid signature on replayed thinking blocks.
                            if let Some(sig) = signature.as_ref().filter(|s| !s.is_empty()) {
                                parts.push(ContentPart::Thinking {
                                    text: text.clone(),
                                    signature: Some(sig.clone()),
                                    encrypted_blob: None,
                                    origin_provider: Some("anthropic".into()),
                                });
                            }
                        }
                        "openai" => {
                            if let Some(blob) = encrypted_blob.as_ref().filter(|s| !s.is_empty()) {
                                parts.push(ContentPart::Thinking {
                                    text: text.clone(),
                                    signature: None,
                                    encrypted_blob: Some(blob.clone()),
                                    origin_provider: Some("openai".into()),
                                });
                            }
                        }
                        "deepseek" => {
                            if !text.is_empty() {
                                parts.push(ContentPart::Thinking {
                                    text: text.clone(),
                                    signature: None,
                                    encrypted_blob: None,
                                    origin_provider: Some("deepseek".into()),
                                });
                            }
                        }
                        _ => {
                            if !text.is_empty() {
                                parts.push(ContentPart::Thinking {
                                    text: text.clone(),
                                    signature: None,
                                    encrypted_blob: None,
                                    origin_provider: origin.map(str::to_string),
                                });
                            }
                        }
                    }
                }
                ContentPart::ToolCall {
                    id,
                    name,
                    arguments,
                } => {
                    parts.push(ContentPart::ToolCall {
                        id: normalize_tool_call_id(target_provider, id),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    });
                }
                ContentPart::ToolResult {
                    call_id,
                    name,
                    content,
                    is_error,
                } => {
                    parts.push(ContentPart::ToolResult {
                        call_id: normalize_tool_call_id(target_provider, call_id),
                        name: name.clone(),
                        content: content.clone(),
                        is_error: *is_error,
                    });
                }
                ContentPart::Text { text } => {
                    parts.push(ContentPart::Text { text: text.clone() });
                }
                ContentPart::Image { media_type, base64 } => {
                    parts.push(ContentPart::Image {
                        media_type: media_type.clone(),
                        base64: base64.clone(),
                    });
                }
            }
        }

        if !parts.is_empty() {
            projected.push(CanonicalMessage {
                role: msg.role,
                parts,
            });
        }
    }

    projected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_tool_call_id_enforces_anthropic_charset_and_length() {
        assert_eq!(
            normalize_tool_call_id("anthropic", "toolu_123-abc"),
            "toolu_123-abc"
        );

        let bad = "call:with/invalid chars!@#".repeat(4);
        let norm = normalize_tool_call_id("anthropic", &bad);
        assert!(norm.len() <= 64);
        assert!(!norm.is_empty());
        assert!(
            norm.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
        // Deterministic across repeated calls
        assert_eq!(norm, normalize_tool_call_id("anthropic", &bad));
    }

    #[test]
    fn cross_provider_projection_preserves_and_strips_opaque_blobs() {
        let msgs = vec![
            CanonicalMessage::user_text("Fix the bug"),
            CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: vec![
                    ContentPart::Thinking {
                        text: "deep anthropic thought".into(),
                        signature: Some("sig_anth_123".into()),
                        encrypted_blob: None,
                        origin_provider: Some("anthropic".into()),
                    },
                    ContentPart::ToolCall {
                        id: "call.with:dots".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "src/main.rs"}),
                    },
                ],
            },
            CanonicalMessage {
                role: CanonicalRole::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id: "call.with:dots".into(),
                    name: "read_file".into(),
                    content: "fn main() {}".into(),
                    is_error: false,
                }],
            },
            CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: vec![
                    ContentPart::Thinking {
                        text: "openai summary".into(),
                        signature: None,
                        encrypted_blob: Some("enc_openai_xyz".into()),
                        origin_provider: Some("openai".into()),
                    },
                    ContentPart::Text {
                        text: "All fixed.".into(),
                    },
                ],
            },
        ];

        // Target anthropic: keeps anthropic signature, strips openai encrypted_blob
        let for_anth = project_messages_for_provider(&msgs, "anthropic");
        assert_eq!(for_anth.len(), 4);
        assert!(matches!(
            &for_anth[1].parts[0],
            ContentPart::Thinking { signature: Some(s), encrypted_blob: None, .. } if s == "sig_anth_123"
        ));
        // OpenAI thinking was dropped for anthropic, leaving only Text
        assert_eq!(for_anth[3].parts.len(), 1);
        assert!(
            matches!(&for_anth[3].parts[0], ContentPart::Text { text } if text == "All fixed.")
        );
        // Tool call & result IDs remain matched after normalization
        let call_id = match &for_anth[1].parts[1] {
            ContentPart::ToolCall { id, .. } => id.clone(),
            other => panic!("expected ToolCall, got {other:?}"),
        };
        let res_id = match &for_anth[2].parts[0] {
            ContentPart::ToolResult { call_id, .. } => call_id.clone(),
            other => panic!("expected ToolResult, got {other:?}"),
        };
        assert_eq!(call_id, res_id);

        // Target openai: drops anthropic thinking, preserves openai encrypted_blob
        let for_openai = project_messages_for_provider(&msgs, "openai");
        assert_eq!(for_openai[1].parts.len(), 1); // only ToolCall
        assert!(matches!(
            &for_openai[3].parts[0],
            ContentPart::Thinking { signature: None, encrypted_blob: Some(b), .. } if b == "enc_openai_xyz"
        ));
    }

    #[test]
    fn deepseek_reasoning_content_preserved_only_for_deepseek() {
        let msgs = vec![
            CanonicalMessage::user_text("Solve X"),
            CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: vec![
                    ContentPart::Thinking {
                        text: "step 1: check invariants".into(),
                        signature: None,
                        encrypted_blob: None,
                        origin_provider: Some("deepseek".into()),
                    },
                    ContentPart::ToolCall {
                        id: "call_1".into(),
                        name: "grep".into(),
                        arguments: serde_json::json!({"pattern": "foo"}),
                    },
                ],
            },
        ];

        let ds = project_messages_for_provider(&msgs, "deepseek");
        assert_eq!(
            ds[1].reasoning_text().as_deref(),
            Some("step 1: check invariants")
        );

        let anth = project_messages_for_provider(&msgs, "anthropic");
        assert_eq!(anth[1].reasoning_text(), None);
        assert_eq!(anth[1].parts.len(), 1);
    }
}
