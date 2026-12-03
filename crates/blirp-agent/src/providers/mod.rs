//! Multi-provider native HTTP/SSE SDK: Anthropic Messages, OpenAI Responses,
//! OpenAI Chat Completions compatible (DeepSeek, OpenRouter, Ollama, custom),
//! Google Gemini, and OpenRouter OAuth PKCE.

pub mod anthropic;
pub mod gemini;
pub mod oauth;
pub mod openai_compat;
pub mod openai_responses;
pub mod sse;

use crate::ir::{CanonicalMessage, CompletionRequest, ProviderDelta};
use blirp_core::config::Config;
use blirp_core::model::EffortLevel;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("missing API credentials for provider `{0}`")]
    MissingAuth(String),
    #[error("HTTP client error: {0}")]
    Client(String),
    #[error("network transport error: {0}")]
    Transport(String),
    #[error("{provider} returned HTTP {status}: {body}")]
    HttpStatus {
        provider: String,
        status: u16,
        body: String,
        retryable: bool,
    },
    #[error("{provider} API error: {message}")]
    Api {
        provider: String,
        message: String,
        retryable: bool,
    },
    #[error("provider protocol error: {0}")]
    Protocol(String),
    #[error("unsupported native provider `{0}`")]
    Unsupported(String),
    #[error("request cancelled")]
    Cancelled,
}

impl ProviderError {
    pub fn http_status(provider: &str, status: u16, body: String) -> Self {
        let retryable = matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529);
        let clipped: String = body.chars().take(600).collect();
        Self::HttpStatus {
            provider: provider.to_string(),
            status,
            body: clipped,
            retryable,
        }
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::HttpStatus { retryable, .. } | Self::Api { retryable, .. } => *retryable,
            Self::Transport(_) => true,
            _ => false,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::MissingAuth(_) => "missing_auth",
            Self::HttpStatus {
                status: 401 | 403, ..
            } => "auth_error",
            Self::HttpStatus { status: 429, .. } => "rate_limited",
            Self::HttpStatus { status: 529, .. } => "overloaded",
            Self::HttpStatus { .. } => "http_error",
            Self::Transport(_) => "network_error",
            Self::Api { .. } => "provider_error",
            Self::Protocol(_) => "protocol_error",
            Self::Unsupported(_) => "unsupported_provider",
            Self::Cancelled => "cancelled",
            Self::Client(_) => "client_error",
        }
    }
}

/// Build the shared streaming HTTP client for native providers and catalog probes.
pub fn build_http_client() -> Result<reqwest::Client, ProviderError> {
    reqwest::Client::builder()
        .user_agent(concat!("blirp/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| ProviderError::Client(e.to_string()))
}

/// Dispatch a streaming completion request to the configured native provider adapter.
pub async fn stream_provider_completion(
    client: &reqwest::Client,
    provider_id: &str,
    config: &Config,
    secret: Option<&str>,
    req: &CompletionRequest,
    cancel: CancellationToken,
) -> Result<mpsc::UnboundedReceiver<Result<ProviderDelta, ProviderError>>, ProviderError> {
    let base_url = config
        .providers
        .get(provider_id)
        .and_then(|c| c.base_url.as_deref());

    match provider_id {
        "anthropic" => {
            let key = secret
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ProviderError::MissingAuth("anthropic".into()))?;
            anthropic::stream_completion(client, base_url, key, req, cancel).await
        }
        "openai" => {
            let key = secret
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ProviderError::MissingAuth("openai".into()))?;
            openai_responses::stream_completion(client, base_url, key, req, cancel).await
        }
        "deepseek" | "openrouter" => {
            let key = secret
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ProviderError::MissingAuth(provider_id.into()))?;
            openai_compat::stream_completion(client, provider_id, base_url, Some(key), req, cancel)
                .await
        }
        "ollama" => {
            openai_compat::stream_completion(client, "ollama", base_url, secret, req, cancel).await
        }
        "gemini" => {
            let key = secret
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ProviderError::MissingAuth("gemini".into()))?;
            gemini::stream_completion(client, base_url, key, req, cancel).await
        }
        other => {
            if config
                .providers
                .get(other)
                .is_some_and(|c| c.base_url.is_some())
            {
                openai_compat::stream_completion(client, other, base_url, secret, req, cancel).await
            } else {
                Err(ProviderError::Unsupported(other.to_string()))
            }
        }
    }
}

/// One-shot text completion helper used by `Summarizer::Native` and context compaction.
#[allow(clippy::too_many_arguments)]
pub async fn complete_text(
    client: &reqwest::Client,
    provider_id: &str,
    model_id: &str,
    config: &Config,
    secret: Option<&str>,
    system_prompt: &str,
    user_prompt: &str,
    max_tokens: u32,
    cancel: CancellationToken,
) -> Result<String, ProviderError> {
    let req = CompletionRequest {
        model_id: model_id.to_string(),
        system_static: system_prompt.to_string(),
        system_dynamic: String::new(),
        messages: vec![CanonicalMessage::user_text(user_prompt)],
        tools: Vec::new(),
        max_tokens,
        effort: EffortLevel::Low,
        temperature: Some(0.2),
    };

    let mut rx =
        stream_provider_completion(client, provider_id, config, secret, &req, cancel).await?;
    let mut output = String::new();
    while let Some(item) = rx.recv().await {
        match item? {
            ProviderDelta::TextDelta(t) => output.push_str(&t),
            ProviderDelta::Done { .. } => break,
            _ => {}
        }
    }
    Ok(output)
}
