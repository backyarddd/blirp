//! Curated `models.dev`-aligned model catalog, dynamic OpenRouter/Ollama model
//! discovery, cost estimation, and unified `ProvidersOverview` builder.

use crate::ir::UsageReport;
use blirp_core::config::Config;
use blirp_core::model::{
    EffortLevel, EngineCapabilities, EngineKind, McpServerStatus, ModelPricing, ModelSpec,
    PermissionMode, ProviderAuthSource, ProviderInfo, ProviderKind, ProvidersOverview,
    SteerCapability,
};
use blirp_core::paths::Paths;
use blirp_core::secrets::{read_provider_secret, resolve_provider_secret};
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

/// Canonical capability manifest for a `(engine_kind, provider_id)` pair.
///
/// The frontend and orchestrator use this instead of scattering hardcoded
/// provider-string checks across components.
pub fn capabilities_for_provider(engine_kind: EngineKind, provider_id: &str) -> EngineCapabilities {
    match engine_kind {
        EngineKind::Native => EngineCapabilities {
            steer_mode: SteerCapability::Inject,
            supports_effort: true,
            supports_cost_usd: provider_id != "ollama",
            supports_code_rewind: true,
            supports_ask_user: true,
            supports_background_shells: true,
            supports_subagent_control: true,
            supports_native_compact: true,
            supports_code_mode: true,
            supported_permission_modes: PermissionMode::ALL.to_vec(),
        },
        EngineKind::Runtime => match provider_id {
            "claude_code" => EngineCapabilities {
                steer_mode: SteerCapability::Inject,
                supports_effort: true,
                supports_cost_usd: true,
                supports_code_rewind: false,
                supports_ask_user: true,
                supports_background_shells: true,
                supports_subagent_control: false,
                supports_native_compact: true,
                supports_code_mode: true,
                supported_permission_modes: PermissionMode::ALL.to_vec(),
            },
            "codex" => EngineCapabilities {
                steer_mode: SteerCapability::Inject,
                supports_effort: true,
                supports_cost_usd: true,
                supports_code_rewind: false,
                supports_ask_user: true,
                supports_background_shells: true,
                supports_subagent_control: false,
                supports_native_compact: true,
                supports_code_mode: true,
                supported_permission_modes: PermissionMode::ALL.to_vec(),
            },
            "antigravity" => EngineCapabilities {
                steer_mode: SteerCapability::Interrupt,
                supports_effort: true,
                supports_cost_usd: true,
                supports_code_rewind: false,
                supports_ask_user: true,
                supports_background_shells: true,
                supports_subagent_control: false,
                supports_native_compact: false,
                supports_code_mode: true,
                supported_permission_modes: PermissionMode::ALL.to_vec(),
            },
            _ => EngineCapabilities {
                steer_mode: SteerCapability::Interrupt,
                supports_effort: false,
                supports_cost_usd: true,
                supports_code_rewind: false,
                supports_ask_user: true,
                supports_background_shells: true,
                supports_subagent_control: false,
                supports_native_compact: false,
                supports_code_mode: true,
                supported_permission_modes: PermissionMode::ALL.to_vec(),
            },
        },
        EngineKind::Pty => EngineCapabilities {
            steer_mode: SteerCapability::None,
            supports_effort: false,
            supports_cost_usd: false,
            supports_code_rewind: false,
            supports_ask_user: false,
            supports_background_shells: false,
            supports_subagent_control: false,
            supports_native_compact: false,
            supports_code_mode: false,
            supported_permission_modes: Vec::new(),
        },
    }
}

pub const DEFAULT_OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434";
pub const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const MODELS_DEV_URL: &str = "https://models.dev/api.json";
const MODELS_DEV_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const OPENROUTER_MODELS_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const MODELS_DEV_MAX_PER_PROVIDER: usize = 24;
const SKIP_MODEL_SUBSTRINGS: &[&str] = &[
    "audio",
    "tts",
    "live",
    "image",
    "imagen",
    "embedding",
    "whisper",
    "dall-e",
    "moderation",
    "realtime",
    "transcribe",
];

fn is_offline_or_test() -> bool {
    cfg!(test) || std::env::var_os("BLIRP_LOOPBACK_ONLY").is_some_and(|v| v == "1")
}

fn is_cache_fresh(path: &Path, ttl: Duration) -> bool {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < ttl)
}

fn write_cache_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        tracing::debug!(path = %parent.display(), error = %e, "failed to create catalog cache dir");
        return;
    }
    let suffix = match blirp_core::random_hex::<8>() {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(path = %path.display(), error = %e, "failed to generate catalog cache temp suffix");
            return;
        }
    };
    let tmp = path.with_extension(format!("{suffix}.tmp"));
    let write_res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| std::io::Write::write_all(&mut f, bytes))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        tracing::debug!(path = %path.display(), error = %e, "failed to atomically write catalog cache");
    }
}

async fn read_bounded_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(format!("response body exceeds {max_bytes} byte limit"));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("response body read failed: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response body exceeds {max_bytes} byte limit"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn all_efforts() -> Vec<EffortLevel> {
    vec![
        EffortLevel::Low,
        EffortLevel::Medium,
        EffortLevel::High,
        EffortLevel::Xhigh,
    ]
}

fn std_efforts() -> Vec<EffortLevel> {
    vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]
}

/// Built-in curated models for a native provider id.
pub fn builtin_models_for_provider(provider_id: &str) -> Vec<ModelSpec> {
    match provider_id {
        "anthropic" => vec![
            ModelSpec {
                provider_id: "anthropic".into(),
                model_id: "claude-opus-5-5".into(),
                display_name: "Claude Opus 5.5".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 64_000,
                pricing: ModelPricing {
                    input_per_million: 5.0,
                    output_per_million: 25.0,
                    cache_read_per_million: 0.50,
                    cache_write_per_million: 6.25,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "anthropic".into(),
                model_id: "claude-sonnet-5-5".into(),
                display_name: "Claude Sonnet 5.5".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 64_000,
                pricing: ModelPricing {
                    input_per_million: 3.0,
                    output_per_million: 15.0,
                    cache_read_per_million: 0.30,
                    cache_write_per_million: 3.75,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "anthropic".into(),
                model_id: "claude-fable-5-2".into(),
                display_name: "Claude Fable 5.2".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 64_000,
                pricing: ModelPricing {
                    input_per_million: 3.0,
                    output_per_million: 15.0,
                    cache_read_per_million: 0.30,
                    cache_write_per_million: 3.75,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "anthropic".into(),
                model_id: "claude-opus-5".into(),
                display_name: "Claude Opus 5".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 64_000,
                pricing: ModelPricing {
                    input_per_million: 5.0,
                    output_per_million: 25.0,
                    cache_read_per_million: 0.50,
                    cache_write_per_million: 6.25,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "anthropic".into(),
                model_id: "claude-opus-4-7".into(),
                display_name: "Claude Opus 4.7".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 64_000,
                pricing: ModelPricing {
                    input_per_million: 5.0,
                    output_per_million: 25.0,
                    cache_read_per_million: 0.50,
                    cache_write_per_million: 6.25,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "anthropic".into(),
                model_id: "claude-opus-4-6".into(),
                display_name: "Claude Opus 4.6".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 5.0,
                    output_per_million: 25.0,
                    cache_read_per_million: 0.50,
                    cache_write_per_million: 6.25,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "anthropic".into(),
                model_id: "claude-sonnet-4-6".into(),
                display_name: "Claude Sonnet 4.6".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 16_384,
                pricing: ModelPricing {
                    input_per_million: 3.0,
                    output_per_million: 15.0,
                    cache_read_per_million: 0.30,
                    cache_write_per_million: 3.75,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "anthropic".into(),
                model_id: "claude-haiku-4-5".into(),
                display_name: "Claude Haiku 4.5".into(),
                engine_kind: EngineKind::Native,
                context_limit: 200_000,
                max_output_tokens: 8_192,
                pricing: ModelPricing {
                    input_per_million: 1.0,
                    output_per_million: 5.0,
                    cache_read_per_million: 0.10,
                    cache_write_per_million: 1.25,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
        ],
        "openai" => vec![
            ModelSpec {
                provider_id: "openai".into(),
                model_id: "gpt-6.2-sol".into(),
                display_name: "GPT-6.2 Sol".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_050_000,
                max_output_tokens: 128_000,
                pricing: ModelPricing {
                    input_per_million: 2.50,
                    output_per_million: 15.0,
                    cache_read_per_million: 0.625,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "openai".into(),
                model_id: "gpt-6.1-sol".into(),
                display_name: "GPT-6.1 Sol".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_050_000,
                max_output_tokens: 128_000,
                pricing: ModelPricing {
                    input_per_million: 2.50,
                    output_per_million: 15.0,
                    cache_read_per_million: 0.625,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "openai".into(),
                model_id: "gpt-5.6".into(),
                display_name: "GPT-5.6".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_050_000,
                max_output_tokens: 128_000,
                pricing: ModelPricing {
                    input_per_million: 2.50,
                    output_per_million: 15.0,
                    cache_read_per_million: 0.625,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "openai".into(),
                model_id: "gpt-5.4".into(),
                display_name: "GPT-5.4".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 2.50,
                    output_per_million: 15.0,
                    cache_read_per_million: 0.625,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "openai".into(),
                model_id: "gpt-5".into(),
                display_name: "GPT-5".into(),
                engine_kind: EngineKind::Native,
                context_limit: 400_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 1.25,
                    output_per_million: 10.0,
                    cache_read_per_million: 0.125,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "openai".into(),
                model_id: "gpt-5-mini".into(),
                display_name: "GPT-5 mini".into(),
                engine_kind: EngineKind::Native,
                context_limit: 400_000,
                max_output_tokens: 16_384,
                pricing: ModelPricing {
                    input_per_million: 0.25,
                    output_per_million: 2.0,
                    cache_read_per_million: 0.025,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
            ModelSpec {
                provider_id: "openai".into(),
                model_id: "o3".into(),
                display_name: "o3".into(),
                engine_kind: EngineKind::Native,
                context_limit: 200_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 2.0,
                    output_per_million: 8.0,
                    cache_read_per_million: 0.50,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
            ModelSpec {
                provider_id: "openai".into(),
                model_id: "o4-mini".into(),
                display_name: "o4-mini".into(),
                engine_kind: EngineKind::Native,
                context_limit: 200_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 1.10,
                    output_per_million: 4.40,
                    cache_read_per_million: 0.275,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
        ],
        "deepseek" => vec![
            ModelSpec {
                provider_id: "deepseek".into(),
                model_id: "deepseek-v4-pro".into(),
                display_name: "DeepSeek V4 Pro".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 64_000,
                pricing: ModelPricing {
                    input_per_million: 0.30,
                    output_per_million: 0.50,
                    cache_read_per_million: 0.03,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: false,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "deepseek".into(),
                model_id: "deepseek-v4-flash".into(),
                display_name: "DeepSeek V4 Flash".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 0.14,
                    output_per_million: 0.28,
                    cache_read_per_million: 0.014,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: false,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
            ModelSpec {
                provider_id: "deepseek".into(),
                model_id: "deepseek-flash".into(),
                display_name: "DeepSeek V4.1 Flash".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 0.14,
                    output_per_million: 0.28,
                    cache_read_per_million: 0.014,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: false,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
            ModelSpec {
                provider_id: "deepseek".into(),
                model_id: "deepseek-reasoner".into(),
                display_name: "DeepSeek Reasoner (R1/V3.2)".into(),
                engine_kind: EngineKind::Native,
                context_limit: 128_000,
                max_output_tokens: 16_384,
                pricing: ModelPricing {
                    input_per_million: 0.28,
                    output_per_million: 0.42,
                    cache_read_per_million: 0.028,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: false,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
            ModelSpec {
                provider_id: "deepseek".into(),
                model_id: "deepseek-chat".into(),
                display_name: "DeepSeek Chat (V3)".into(),
                engine_kind: EngineKind::Native,
                context_limit: 128_000,
                max_output_tokens: 8_192,
                pricing: ModelPricing {
                    input_per_million: 0.28,
                    output_per_million: 0.42,
                    cache_read_per_million: 0.028,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: false,
                supports_cache: true,
                effort_levels: vec![EffortLevel::Medium],
            },
        ],
        "openrouter" => vec![
            ModelSpec {
                provider_id: "openrouter".into(),
                model_id: "anthropic/claude-opus-4.6".into(),
                display_name: "Claude Opus 4.6 (OpenRouter)".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 5.0,
                    output_per_million: 25.0,
                    cache_read_per_million: 0.50,
                    cache_write_per_million: 6.25,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "openrouter".into(),
                model_id: "anthropic/claude-sonnet-4.6".into(),
                display_name: "Claude Sonnet 4.6 (OpenRouter)".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 16_384,
                pricing: ModelPricing {
                    input_per_million: 3.0,
                    output_per_million: 15.0,
                    cache_read_per_million: 0.30,
                    cache_write_per_million: 3.75,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "openrouter".into(),
                model_id: "deepseek/deepseek-r1".into(),
                display_name: "DeepSeek R1 (OpenRouter)".into(),
                engine_kind: EngineKind::Native,
                context_limit: 128_000,
                max_output_tokens: 16_384,
                pricing: ModelPricing {
                    input_per_million: 0.55,
                    output_per_million: 2.19,
                    cache_read_per_million: 0.14,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: false,
                supports_cache: false,
                effort_levels: std_efforts(),
            },
            ModelSpec {
                provider_id: "openrouter".into(),
                model_id: "openai/gpt-5".into(),
                display_name: "GPT-5 (OpenRouter)".into(),
                engine_kind: EngineKind::Native,
                context_limit: 400_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 1.25,
                    output_per_million: 10.0,
                    cache_read_per_million: 0.125,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "openrouter".into(),
                model_id: "google/gemini-2.5-pro".into(),
                display_name: "Gemini 2.5 Pro (OpenRouter)".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 1.25,
                    output_per_million: 10.0,
                    cache_read_per_million: 0.3125,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
            ModelSpec {
                provider_id: "openrouter".into(),
                model_id: "qwen/qwen3-coder".into(),
                display_name: "Qwen3 Coder (OpenRouter)".into(),
                engine_kind: EngineKind::Native,
                context_limit: 256_000,
                max_output_tokens: 16_384,
                pricing: ModelPricing {
                    input_per_million: 0.30,
                    output_per_million: 1.20,
                    cache_read_per_million: 0.0,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: false,
                supports_cache: false,
                effort_levels: std_efforts(),
            },
        ],
        "gemini" => vec![
            ModelSpec {
                provider_id: "gemini".into(),
                model_id: "gemini-4-neon".into(),
                display_name: "Gemini 4 Neon".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 65_536,
                pricing: ModelPricing {
                    input_per_million: 1.25,
                    output_per_million: 10.0,
                    cache_read_per_million: 0.3125,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "gemini".into(),
                model_id: "gemini-4-hydrogen".into(),
                display_name: "Gemini 4 Hydrogen".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 65_536,
                pricing: ModelPricing {
                    input_per_million: 1.25,
                    output_per_million: 10.0,
                    cache_read_per_million: 0.3125,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "gemini".into(),
                model_id: "gemini-4-carbon".into(),
                display_name: "Gemini 4 Carbon".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 65_536,
                pricing: ModelPricing {
                    input_per_million: 1.25,
                    output_per_million: 10.0,
                    cache_read_per_million: 0.3125,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "gemini".into(),
                model_id: "gemini-4-argon".into(),
                display_name: "Gemini 4 Argon".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 65_536,
                pricing: ModelPricing {
                    input_per_million: 1.25,
                    output_per_million: 10.0,
                    cache_read_per_million: 0.3125,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: all_efforts(),
            },
            ModelSpec {
                provider_id: "gemini".into(),
                model_id: "gemini-3.7-flash".into(),
                display_name: "Gemini 3.7 Flash".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 65_536,
                pricing: ModelPricing {
                    input_per_million: 0.30,
                    output_per_million: 2.50,
                    cache_read_per_million: 0.075,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
            ModelSpec {
                provider_id: "gemini".into(),
                model_id: "gemini-2.5-pro".into(),
                display_name: "Gemini 2.5 Pro".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 32_768,
                pricing: ModelPricing {
                    input_per_million: 1.25,
                    output_per_million: 10.0,
                    cache_read_per_million: 0.3125,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
            ModelSpec {
                provider_id: "gemini".into(),
                model_id: "gemini-2.5-flash".into(),
                display_name: "Gemini 2.5 Flash".into(),
                engine_kind: EngineKind::Native,
                context_limit: 1_000_000,
                max_output_tokens: 16_384,
                pricing: ModelPricing {
                    input_per_million: 0.30,
                    output_per_million: 2.50,
                    cache_read_per_million: 0.075,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: true,
                supports_cache: true,
                effort_levels: std_efforts(),
            },
        ],
        _ => Vec::new(),
    }
}

/// Built-in default base URLs for native API providers.
pub fn default_base_url(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "anthropic" => Some("https://api.anthropic.com"),
        "openai" => Some("https://api.openai.com"),
        "deepseek" => Some("https://api.deepseek.com/v1"),
        "openrouter" => Some(DEFAULT_OPENROUTER_BASE_URL),
        "gemini" => Some("https://generativelanguage.googleapis.com"),
        "ollama" => Some(DEFAULT_OLLAMA_BASE_URL),
        _ => None,
    }
}

/// Returns true if `provider_id` is handled by the native HTTP/SSE SDK rather
/// than a headless CLI/ACP runtime adapter.
pub fn is_native_provider(provider_id: &str, config: &Config) -> bool {
    if matches!(
        provider_id,
        "anthropic" | "openai" | "deepseek" | "openrouter" | "gemini" | "ollama"
    ) {
        return true;
    }
    config
        .providers
        .get(provider_id)
        .is_some_and(|p| p.base_url.is_some() && p.command.is_none())
}

/// Look up a curated [`ModelSpec`] by `(provider_id, model_id)`.
pub fn lookup_model(provider_id: &str, model_id: &str) -> Option<ModelSpec> {
    builtin_models_for_provider(provider_id)
        .into_iter()
        .find(|m| m.model_id == model_id)
}

fn strip_effort_suffix(model_id: &str) -> &str {
    for suffix in ["-xhigh", "-medium", "-high", "-low", "-max"] {
        if model_id.len() > suffix.len() {
            let cut = model_id.len() - suffix.len();
            if model_id.is_char_boundary(cut) && model_id[cut..].eq_ignore_ascii_case(suffix) {
                return &model_id[..cut];
            }
        }
    }
    model_id
}

fn lookup_builtin_inferred(provider_id: &str, model_id: &str) -> Option<ModelSpec> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = lookup_model(provider_id, trimmed) {
        return Some(exact);
    }
    let stripped = strip_effort_suffix(trimmed);
    let unprefixed = stripped.rsplit_once('/').map_or(stripped, |(_, tail)| tail);
    for builtin_provider in ["anthropic", "openai", "deepseek", "gemini", "openrouter"] {
        for spec in builtin_models_for_provider(builtin_provider) {
            if spec.model_id.eq_ignore_ascii_case(stripped)
                || spec.model_id.eq_ignore_ascii_case(unprefixed)
                || spec
                    .model_id
                    .rsplit_once('/')
                    .is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(unprefixed))
            {
                return Some(spec);
            }
        }
    }
    None
}

fn infer_model_limits_heuristic(model_id: &str) -> (i64, i64) {
    let stripped = strip_effort_suffix(model_id.trim());
    let unprefixed = stripped.rsplit_once('/').map_or(stripped, |(_, tail)| tail);
    let lower = unprefixed.to_ascii_lowercase();

    if lower.contains("gemini-") || lower.contains("gemini_") {
        return (1_000_000, 65_536);
    }
    if lower.contains("claude-opus-4-6")
        || lower.contains("claude-opus-4-7")
        || lower.contains("claude-opus-5")
        || lower.contains("claude-sonnet-4-6")
        || lower.contains("claude-sonnet-5")
        || lower.contains("claude-fable-5")
        || lower.contains("[1m]")
    {
        return (1_000_000, 64_000);
    }
    if lower.contains("claude-") {
        let max_out = if lower.contains("haiku") {
            8_192
        } else {
            16_384
        };
        return (200_000, max_out);
    }
    if lower.contains("gpt-6") {
        return (1_050_000, 128_000);
    }
    if lower.contains("gpt-5") {
        return (400_000, 128_000);
    }
    if lower == "o3"
        || lower.starts_with("o3-")
        || lower.starts_with("o3_")
        || lower == "o4"
        || lower.starts_with("o4-")
        || lower.starts_with("o4_")
    {
        return (200_000, 100_000);
    }
    if lower.contains("deepseek") {
        return (128_000, 32_768);
    }
    (200_000, 32_000)
}

/// Infer a model's context window token limit from builtins or model-ID heuristics.
pub fn infer_context_limit(provider_id: &str, model_id: &str) -> i64 {
    if let Some(spec) = lookup_builtin_inferred(provider_id, model_id) {
        return spec.context_limit;
    }
    infer_model_limits_heuristic(model_id).0
}

/// Infer a model's max output token limit from builtins or model-ID heuristics.
pub fn infer_max_output_tokens(provider_id: &str, model_id: &str) -> i64 {
    if let Some(spec) = lookup_builtin_inferred(provider_id, model_id) {
        return spec.max_output_tokens;
    }
    infer_model_limits_heuristic(model_id).1
}

fn estimate_cost_with_pricing(p: &ModelPricing, usage: &UsageReport) -> f64 {
    let per_m = 1_000_000.0;
    let input = (usage.tokens_in.max(0) as f64 / per_m) * p.input_per_million;
    let output = (usage.tokens_out.max(0) as f64 / per_m) * p.output_per_million;
    let cache_read = (usage.cache_read.max(0) as f64 / per_m) * p.cache_read_per_million;
    let cache_write = (usage.cache_write.max(0) as f64 / per_m) * p.cache_write_per_million;
    input + output + cache_read + cache_write
}

/// Infer per-million-token pricing for a `(provider_id, model_id)` pair from
/// built-in specs or model-family heuristics.
pub fn infer_model_pricing(provider_id: &str, model_id: &str) -> Option<ModelPricing> {
    if provider_id.eq_ignore_ascii_case("ollama") {
        return None;
    }
    if let Some(spec) = lookup_builtin_inferred(provider_id, model_id)
        && (spec.pricing.input_per_million > 0.0 || spec.pricing.output_per_million > 0.0)
    {
        return Some(spec.pricing);
    }
    let stripped = strip_effort_suffix(model_id.trim());
    let unprefixed = stripped.rsplit_once('/').map_or(stripped, |(_, tail)| tail);
    let lower = unprefixed.to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }

    let mp =
        |input_per_million, output_per_million, cache_read_per_million, cache_write_per_million| {
            Some(ModelPricing {
                input_per_million,
                output_per_million,
                cache_read_per_million,
                cache_write_per_million,
            })
        };

    // Gemini family
    if lower.contains("gemini-4")
        || lower.contains("gemini-pro-orchestrator")
        || lower.contains("orchestrator-neon")
        || lower.contains("orchestrator-carbon")
        || lower.contains("orchestrator-argon")
    {
        return if lower.contains("flash") || lower.contains("lite") {
            mp(0.30, 2.50, 0.075, 0.0)
        } else {
            mp(1.25, 10.0, 0.3125, 0.0)
        };
    }
    if lower.contains("gemini-3") {
        return if lower.contains("flash") {
            mp(0.30, 2.50, 0.075, 0.0)
        } else {
            mp(2.0, 12.0, 0.20, 0.0)
        };
    }
    if lower.contains("gemini-2.5-flash-lite") {
        return mp(0.10, 0.40, 0.01, 0.0);
    }
    if lower.contains("gemini-2.5-flash") {
        return mp(0.30, 2.50, 0.075, 0.0);
    }
    if lower.contains("gemini-2.5-pro") {
        return mp(1.25, 10.0, 0.3125, 0.0);
    }
    if lower.contains("gemini-2.0-flash") {
        return mp(0.10, 0.40, 0.025, 0.0);
    }
    if lower.contains("gemini") {
        return mp(1.25, 10.0, 0.3125, 0.0);
    }

    // Anthropic / Claude family
    if lower.contains("opus-4-1")
        || lower.contains("opus-4-0")
        || lower.contains("opus-4-2025")
        || lower.contains("3-opus")
    {
        return mp(15.0, 75.0, 1.50, 18.75);
    }
    if lower.contains("opus") {
        return mp(5.0, 25.0, 0.50, 6.25);
    }
    if lower.contains("sonnet") || lower.contains("fable") {
        return mp(3.0, 15.0, 0.30, 3.75);
    }
    if lower.contains("3-5-haiku") {
        return mp(0.80, 4.0, 0.08, 1.0);
    }
    if lower.contains("3-haiku") {
        return mp(0.25, 1.25, 0.025, 0.3125);
    }
    if lower.contains("haiku") {
        return mp(1.0, 5.0, 0.10, 1.25);
    }

    // OpenAI / Codex family
    if lower.contains("gpt-6") {
        return mp(2.50, 15.0, 0.25, 0.0);
    }
    if lower.contains("gpt-5-nano") {
        return mp(0.05, 0.40, 0.005, 0.0);
    }
    if lower.contains("gpt-5-mini") {
        return mp(0.25, 2.0, 0.025, 0.0);
    }
    if lower.contains("gpt-5.6") || lower.contains("gpt-5.4") {
        return mp(2.0, 12.0, 0.20, 0.0);
    }
    if lower.contains("codex-mini") {
        return mp(1.50, 6.0, 0.375, 0.0);
    }
    if lower.contains("gpt-5") {
        return mp(1.25, 10.0, 0.125, 0.0);
    }
    if lower.contains("gpt-4.1-nano") {
        return mp(0.10, 0.40, 0.025, 0.0);
    }
    if lower.contains("gpt-4.1-mini") {
        return mp(0.40, 1.60, 0.10, 0.0);
    }
    if lower.contains("gpt-4.1") {
        return mp(2.0, 8.0, 0.50, 0.0);
    }
    if lower.contains("gpt-4o-mini") {
        return mp(0.15, 0.60, 0.075, 0.0);
    }
    if lower.contains("gpt-4o") {
        return mp(2.50, 10.0, 1.25, 0.0);
    }
    if lower.contains("o4-mini") {
        return mp(1.10, 4.40, 0.275, 0.0);
    }
    if lower == "o3" || lower.starts_with("o3-") || lower.starts_with("o3_") {
        return mp(2.0, 8.0, 0.50, 0.0);
    }

    // DeepSeek family
    if lower.contains("deepseek") {
        return mp(0.28, 0.42, 0.028, 0.0);
    }

    None
}

/// Compute USD cost from a [`ModelSpec`] and [`UsageReport`].
pub fn estimate_cost(model: &ModelSpec, usage: &UsageReport) -> f64 {
    estimate_cost_with_pricing(&model.pricing, usage)
}

/// Compute USD cost for a `(provider_id, model_id)` pair using built-in or
/// inferred model pricing. Returns `0.0` for Ollama or unknown models.
pub fn estimate_cost_for_model(provider_id: &str, model_id: &str, usage: &UsageReport) -> f64 {
    let Some(pricing) = infer_model_pricing(provider_id, model_id) else {
        return 0.0;
    };
    estimate_cost_with_pricing(&pricing, usage)
}

#[derive(Debug, Deserialize)]
struct OpenRouterModelsResponse {
    #[serde(default)]
    data: Vec<OpenRouterModelEntry>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterModelEntry {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context_length: Option<i64>,
    #[serde(default)]
    pricing: Option<OpenRouterPricing>,
    #[serde(default)]
    top_provider: Option<OpenRouterTopProvider>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterPricing {
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    completion: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterTopProvider {
    #[serde(default)]
    max_completion_tokens: Option<i64>,
}

fn parse_openrouter_price(raw: Option<&str>) -> f64 {
    let Some(per_tok) = raw.and_then(|s| s.parse::<f64>().ok()) else {
        return 0.0;
    };
    if per_tok.is_finite() {
        sanitize_price(Some(per_tok * 1_000_000.0))
    } else {
        0.0
    }
}

/// Fetch live model metadata from OpenRouter's `/api/v1/models` endpoint.
pub async fn fetch_openrouter_models(
    client: &reqwest::Client,
    api_key: Option<&str>,
) -> Result<Vec<ModelSpec>, String> {
    let url = format!("{DEFAULT_OPENROUTER_BASE_URL}/models");
    let mut req = client
        .get(&url)
        .timeout(Duration::from_secs(10))
        .header("X-Title", "blirp");
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        req = req.bearer_auth(key);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("openrouter models fetch failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("openrouter models returned HTTP {}", resp.status()));
    }
    let bytes = read_bounded_body(resp, 8 * 1024 * 1024)
        .await
        .map_err(|e| format!("openrouter models read failed: {e}"))?;
    let body: OpenRouterModelsResponse = serde_json::from_slice(&bytes)
        .map_err(|e| format!("openrouter models parse failed: {e}"))?;

    let models = body
        .data
        .into_iter()
        .take(200)
        .map(|entry| {
            let input_per_million =
                parse_openrouter_price(entry.pricing.as_ref().and_then(|p| p.prompt.as_deref()));
            let output_per_million = parse_openrouter_price(
                entry.pricing.as_ref().and_then(|p| p.completion.as_deref()),
            );
            ModelSpec {
                provider_id: "openrouter".into(),
                display_name: entry.name.unwrap_or_else(|| entry.id.clone()),
                model_id: entry.id,
                engine_kind: EngineKind::Native,
                context_limit: entry.context_length.unwrap_or(128_000),
                max_output_tokens: entry
                    .top_provider
                    .and_then(|t| t.max_completion_tokens)
                    .unwrap_or(16_384),
                pricing: ModelPricing {
                    input_per_million,
                    output_per_million,
                    cache_read_per_million: 0.0,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: false,
                supports_cache: false,
                effort_levels: std_efforts(),
            }
        })
        .collect();
    Ok(models)
}

#[derive(Debug, Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaTagEntry>,
}

#[derive(Debug, Deserialize)]
struct OllamaTagEntry {
    name: String,
}

/// Probe a local Ollama instance's `/api/tags` endpoint to list pulled models.
pub async fn probe_ollama_models(
    client: &reqwest::Client,
    base_url: &str,
) -> Result<Vec<ModelSpec>, String> {
    let trimmed = base_url.trim_end_matches('/');
    let trimmed = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    let url = format!("{trimmed}/api/tags");
    let resp = client
        .get(&url)
        .timeout(Duration::from_millis(1500))
        .send()
        .await
        .map_err(|e| format!("ollama probe failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("ollama returned HTTP {}", resp.status()));
    }
    let body: OllamaTagsResponse = resp
        .json()
        .await
        .map_err(|e| format!("ollama tags parse failed: {e}"))?;
    Ok(body
        .models
        .into_iter()
        .map(|m| ModelSpec {
            provider_id: "ollama".into(),
            display_name: m.name.clone(),
            model_id: m.name,
            engine_kind: EngineKind::Native,
            context_limit: 128_000,
            max_output_tokens: 8_192,
            pricing: ModelPricing {
                input_per_million: 0.0,
                output_per_million: 0.0,
                cache_read_per_million: 0.0,
                cache_write_per_million: 0.0,
            },
            supports_tools: true,
            supports_vision: false,
            supports_cache: false,
            effort_levels: vec![EffortLevel::Medium],
        })
        .collect())
}

#[derive(Debug, Default)]
struct ModelsDevCatalog {
    anthropic: Vec<ModelSpec>,
    openai: Vec<ModelSpec>,
    deepseek: Vec<ModelSpec>,
    gemini: Vec<ModelSpec>,
}

#[derive(Debug, Deserialize)]
struct ModelsDevModel {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    tool_call: Option<bool>,
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default)]
    attachment: Option<bool>,
    #[serde(default)]
    modalities: Option<ModelsDevModalities>,
    #[serde(default)]
    cost: Option<ModelsDevCost>,
    #[serde(default)]
    limit: Option<ModelsDevLimit>,
}

#[derive(Debug, Deserialize)]
struct ModelsDevModalities {
    #[serde(default)]
    input: Vec<String>,
    #[serde(default)]
    output: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ModelsDevCost {
    #[serde(default)]
    input: Option<f64>,
    #[serde(default)]
    output: Option<f64>,
    #[serde(default)]
    cache_read: Option<f64>,
    #[serde(default)]
    cache_write: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ModelsDevLimit {
    #[serde(default)]
    context: Option<i64>,
    #[serde(default)]
    output: Option<i64>,
}

fn sanitize_price(v: Option<f64>) -> f64 {
    v.filter(|x| x.is_finite() && *x > 0.0).unwrap_or(0.0)
}

/// Parse one provider's model entries from a `models.dev/api.json` document.
/// Filters to chat/tool-capable models, sorts newest `release_date` first,
/// caps at 24 entries, and maps pricing and context/output limits.
pub(crate) fn parse_models_dev_provider(
    root: &serde_json::Value,
    source_key: &str,
    target_provider_id: &str,
) -> Vec<ModelSpec> {
    let Some(models_map) = root
        .get(source_key)
        .and_then(|p| p.get("models"))
        .and_then(|m| m.as_object())
    else {
        return Vec::new();
    };

    let mut entries: Vec<(String, ModelSpec)> = Vec::new();
    for (key, val) in models_map {
        let Ok(entry) = serde_json::from_value::<ModelsDevModel>(val.clone()) else {
            continue;
        };
        if entry.tool_call == Some(false) {
            continue;
        }
        if let Some(ref mods) = entry.modalities
            && !mods.output.is_empty()
            && !mods.output.iter().any(|o| o.eq_ignore_ascii_case("text"))
        {
            continue;
        }
        let model_id = entry
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(key)
            .to_string();
        if model_id.is_empty() {
            continue;
        }
        let id_lower = model_id.to_ascii_lowercase();
        if SKIP_MODEL_SUBSTRINGS.iter().any(|s| id_lower.contains(s)) {
            continue;
        }
        let display_name = entry
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&model_id)
            .to_string();
        let cost = entry.cost.as_ref();
        let input_per_million = sanitize_price(cost.and_then(|c| c.input));
        let output_per_million = sanitize_price(cost.and_then(|c| c.output));
        let cache_read_per_million = sanitize_price(cost.and_then(|c| c.cache_read));
        let cache_write_per_million = sanitize_price(cost.and_then(|c| c.cache_write));
        let context_limit = entry
            .limit
            .as_ref()
            .and_then(|l| l.context)
            .filter(|&n| n > 0)
            .unwrap_or(128_000);
        let max_output_tokens = entry
            .limit
            .as_ref()
            .and_then(|l| l.output)
            .filter(|&n| n > 0)
            .unwrap_or(16_384);
        let supports_vision = entry
            .modalities
            .as_ref()
            .is_some_and(|m| m.input.iter().any(|i| i.eq_ignore_ascii_case("image")))
            || entry.attachment.unwrap_or(false);
        let supports_cache = cache_read_per_million > 0.0 || cache_write_per_million > 0.0;
        let effort_levels = if entry.reasoning == Some(true) {
            all_efforts()
        } else {
            std_efforts()
        };
        let release_date = entry
            .release_date
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        entries.push((
            release_date,
            ModelSpec {
                provider_id: target_provider_id.to_string(),
                model_id,
                display_name,
                engine_kind: EngineKind::Native,
                context_limit,
                max_output_tokens,
                pricing: ModelPricing {
                    input_per_million,
                    output_per_million,
                    cache_read_per_million,
                    cache_write_per_million,
                },
                supports_tools: true,
                supports_vision,
                supports_cache,
                effort_levels,
            },
        ));
    }

    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.model_id.cmp(&b.1.model_id)));
    entries.truncate(MODELS_DEV_MAX_PER_PROVIDER);
    entries.into_iter().map(|(_, spec)| spec).collect()
}

fn parse_models_dev_catalog(root: &serde_json::Value) -> ModelsDevCatalog {
    ModelsDevCatalog {
        anthropic: parse_models_dev_provider(root, "anthropic", "anthropic"),
        openai: parse_models_dev_provider(root, "openai", "openai"),
        deepseek: parse_models_dev_provider(root, "deepseek", "deepseek"),
        gemini: parse_models_dev_provider(root, "google", "gemini"),
    }
}

fn read_models_dev_cache(path: &Path) -> Option<ModelsDevCatalog> {
    let bytes = std::fs::read(path).ok()?;
    let root: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(parse_models_dev_catalog(&root))
}

async fn load_models_dev_catalog(
    paths: &Paths,
    config: &Config,
    client: &reqwest::Client,
    force_refresh: bool,
) -> ModelsDevCatalog {
    if is_offline_or_test() {
        return ModelsDevCatalog::default();
    }
    let cache_path = paths.home().join("cache").join("models_dev.json");
    if !force_refresh
        && is_cache_fresh(&cache_path, MODELS_DEV_TTL)
        && let Some(cat) = read_models_dev_cache(&cache_path)
    {
        return cat;
    }

    if config.harness.refresh_catalog || force_refresh {
        match client
            .get(MODELS_DEV_URL)
            .timeout(Duration::from_secs(10))
            .header("User-Agent", "blirp")
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                match read_bounded_body(resp, 16 * 1024 * 1024).await {
                    Ok(bytes) => {
                        if let Ok(root) = serde_json::from_slice::<serde_json::Value>(&bytes)
                            && root.is_object()
                        {
                            write_cache_bytes(&cache_path, &bytes);
                            return parse_models_dev_catalog(&root);
                        }
                    }
                    Err(e) => {
                        tracing::debug!(error = %e, "models.dev body read failed");
                    }
                }
            }
            Ok(resp) => {
                tracing::debug!(status = %resp.status(), "models.dev returned non-success");
            }
            Err(e) => {
                tracing::debug!(error = %e, "models.dev fetch failed");
            }
        }
    }

    read_models_dev_cache(&cache_path).unwrap_or_default()
}

fn read_cached_models(path: &Path) -> Option<Vec<ModelSpec>> {
    let bytes = std::fs::read(path).ok()?;
    let models: Vec<ModelSpec> = serde_json::from_slice(&bytes).ok()?;
    (!models.is_empty()).then_some(models)
}

async fn load_openrouter_models(
    paths: &Paths,
    config: &Config,
    client: &reqwest::Client,
    api_key: Option<&str>,
    force_refresh: bool,
) -> Vec<ModelSpec> {
    if is_offline_or_test() || api_key.is_none() {
        return builtin_models_for_provider("openrouter");
    }
    let cache_path = paths.home().join("cache").join("openrouter_models.json");
    if !force_refresh
        && is_cache_fresh(&cache_path, OPENROUTER_MODELS_TTL)
        && let Some(models) = read_cached_models(&cache_path)
    {
        return models;
    }

    if config.harness.refresh_catalog || force_refresh {
        match fetch_openrouter_models(client, api_key).await {
            Ok(models) if !models.is_empty() => {
                if let Ok(bytes) = serde_json::to_vec(&models) {
                    write_cache_bytes(&cache_path, &bytes);
                }
                return models;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(error = %e, "openrouter models refresh failed");
            }
        }
    }

    read_cached_models(&cache_path).unwrap_or_else(|| builtin_models_for_provider("openrouter"))
}

/// Build the unified [`ProvidersOverview`] combining built-in native API
/// providers, custom OpenAI-compatible providers, Ollama discovery, and
/// headless subscription/ACP runtimes detected by `crate::runtimes`.
pub async fn build_providers_overview(
    paths: &Paths,
    config: &Config,
    client: &reqwest::Client,
    mcp_statuses: Vec<McpServerStatus>,
) -> ProvidersOverview {
    build_providers_overview_with_refresh(paths, config, client, mcp_statuses, false).await
}

/// Like [`build_providers_overview`], optionally bypassing on-disk model
/// catalog caches when `force_refresh` is true.
pub async fn build_providers_overview_with_refresh(
    paths: &Paths,
    config: &Config,
    client: &reqwest::Client,
    mcp_statuses: Vec<McpServerStatus>,
    force_refresh: bool,
) -> ProvidersOverview {
    let mut providers: Vec<ProviderInfo> = Vec::new();
    let live_catalog = load_models_dev_catalog(paths, config, client, force_refresh).await;

    let builtin_native: [(&str, &str, bool); 5] = [
        ("anthropic", "Anthropic", false),
        ("openai", "OpenAI", false),
        ("deepseek", "DeepSeek", false),
        ("openrouter", "OpenRouter", true),
        ("gemini", "Google Gemini", false),
    ];

    for (id, display_name, supports_oauth) in builtin_native {
        let cfg = config.providers.get(id);
        let enabled = cfg.is_none_or(|c| c.enabled);
        let (secret, auth_source, auth_hint) = resolve_provider_secret(paths, id);
        let secret_base = read_provider_secret(paths, id)
            .ok()
            .flatten()
            .and_then(|s| s.base_url);
        let base_url = cfg
            .and_then(|c| c.base_url.clone())
            .or(secret_base)
            .or_else(|| default_base_url(id).map(str::to_string));

        let models = match id {
            "anthropic" if !live_catalog.anthropic.is_empty() => live_catalog.anthropic.clone(),
            "openai" if !live_catalog.openai.is_empty() => live_catalog.openai.clone(),
            "deepseek" if !live_catalog.deepseek.is_empty() => live_catalog.deepseek.clone(),
            "gemini" if !live_catalog.gemini.is_empty() => live_catalog.gemini.clone(),
            "openrouter" => {
                load_openrouter_models(paths, config, client, secret.as_deref(), force_refresh)
                    .await
            }
            _ => builtin_models_for_provider(id),
        };
        providers.push(ProviderInfo {
            id: id.into(),
            display_name: display_name.into(),
            kind: ProviderKind::NativeApi,
            engine_kind: EngineKind::Native,
            enabled,
            configured: secret.is_some(),
            auth_source,
            auth_hint,
            base_url,
            supports_oauth,
            version: None,
            detail: None,
            models,
            capabilities: capabilities_for_provider(EngineKind::Native, id),
        });
    }

    // Ollama local probe.
    let ollama_cfg = config.providers.get("ollama");
    let ollama_enabled = ollama_cfg.is_none_or(|c| c.enabled);
    let ollama_base = ollama_cfg
        .and_then(|c| c.base_url.clone())
        .or_else(|| {
            read_provider_secret(paths, "ollama")
                .ok()
                .flatten()
                .and_then(|s| s.base_url)
        })
        .unwrap_or_else(|| DEFAULT_OLLAMA_BASE_URL.to_string());
    let (ollama_models, ollama_detail, ollama_configured) = if ollama_enabled {
        match probe_ollama_models(client, &ollama_base).await {
            Ok(models) => {
                let configured = !models.is_empty();
                let detail = if configured {
                    None
                } else {
                    Some("Ollama reachable; no models pulled".into())
                };
                (models, detail, configured)
            }
            Err(_) => (Vec::new(), Some("Ollama not reachable".into()), false),
        }
    } else {
        (Vec::new(), Some("Disabled".into()), false)
    };
    providers.push(ProviderInfo {
        id: "ollama".into(),
        display_name: "Ollama (Local)".into(),
        kind: ProviderKind::NativeApi,
        engine_kind: EngineKind::Native,
        enabled: ollama_enabled,
        configured: ollama_configured,
        auth_source: ProviderAuthSource::None,
        auth_hint: None,
        base_url: Some(ollama_base),
        supports_oauth: false,
        version: None,
        detail: ollama_detail,
        models: ollama_models,
        capabilities: capabilities_for_provider(EngineKind::Native, "ollama"),
    });

    // User-defined custom OpenAI-compatible providers in `[providers.<id>]`.
    for (id, cfg) in &config.providers {
        if matches!(
            id.as_str(),
            "anthropic" | "openai" | "deepseek" | "openrouter" | "gemini" | "ollama"
        ) || cfg.command.is_some()
        {
            continue;
        }
        let (secret, auth_source, auth_hint) = resolve_provider_secret(paths, id);
        let secret_base = read_provider_secret(paths, id)
            .ok()
            .flatten()
            .and_then(|s| s.base_url);
        let base_url = cfg.base_url.clone().or(secret_base);
        let mut models = Vec::new();
        if let Some(ref model_id) = cfg.default_model {
            models.push(ModelSpec {
                provider_id: id.clone(),
                model_id: model_id.clone(),
                display_name: model_id.clone(),
                engine_kind: EngineKind::Native,
                context_limit: 128_000,
                max_output_tokens: 8_192,
                pricing: ModelPricing {
                    input_per_million: 0.0,
                    output_per_million: 0.0,
                    cache_read_per_million: 0.0,
                    cache_write_per_million: 0.0,
                },
                supports_tools: true,
                supports_vision: false,
                supports_cache: false,
                effort_levels: vec![EffortLevel::Medium],
            });
        }
        providers.push(ProviderInfo {
            id: id.clone(),
            display_name: id.clone(),
            kind: ProviderKind::NativeApi,
            engine_kind: EngineKind::Native,
            enabled: cfg.enabled,
            configured: base_url.is_some() || secret.is_some(),
            auth_source,
            auth_hint,
            base_url,
            supports_oauth: false,
            version: None,
            detail: None,
            models,
            capabilities: capabilities_for_provider(EngineKind::Native, id),
        });
    }

    // Merge detected headless subscription & ACP runtimes from sibling module.
    let paths_owned = paths.clone();
    let config_owned = config.clone();
    let anthropic_live = live_catalog.anthropic;
    let google_live = live_catalog.gemini;
    let runtime_providers = tokio::task::spawn_blocking(move || {
        crate::runtimes::detect_runtime_providers_with_catalog(
            &paths_owned,
            &config_owned,
            &anthropic_live,
            &google_live,
            force_refresh,
        )
    })
    .await
    .unwrap_or_default();
    providers.extend(runtime_providers);

    ProvidersOverview {
        default_provider: config.harness.default_provider.clone(),
        default_model: config.harness.default_model.clone(),
        providers,
        mcp_servers: mcp_statuses,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_and_cost_calculation() {
        let opus = lookup_model("anthropic", "claude-opus-4-6").unwrap();
        assert_eq!(opus.context_limit, 1_000_000);
        let usage = UsageReport {
            tokens_in: 1_000_000,
            tokens_out: 100_000,
            cache_read: 500_000,
            cache_write: 0,
        };
        let cost = estimate_cost(&opus, &usage);
        // 5.0 + 2.5 + 0.25 = 7.75
        assert!((cost - 7.75).abs() < 1e-9, "got {cost}");

        let ds = lookup_model("deepseek", "deepseek-reasoner").unwrap();
        let ds_cost = estimate_cost(
            &ds,
            &UsageReport {
                tokens_in: 1_000_000,
                tokens_out: 1_000_000,
                cache_read: 1_000_000,
                cache_write: 0,
            },
        );
        // 0.28 + 0.42 + 0.028 = 0.728
        assert!((ds_cost - 0.728).abs() < 1e-9, "got {ds_cost}");
    }

    #[test]
    fn parse_models_dev_provider_filters_sorts_and_maps_pricing() {
        let doc = serde_json::json!({
            "google": {
                "models": {
                    "gemini-2.5-pro": {
                        "id": "gemini-2.5-pro",
                        "name": "Gemini 2.5 Pro",
                        "release_date": "2025-06-17",
                        "tool_call": true,
                        "reasoning": true,
                        "modalities": { "input": ["text", "image"], "output": ["text"] },
                        "cost": { "input": 1.25, "output": 10.0, "cache_read": 0.3125 },
                        "limit": { "context": 1000000, "output": 65536 }
                    },
                    "gemini-4-carbon": {
                        "id": "gemini-4-carbon",
                        "name": "Gemini 4 Carbon",
                        "release_date": "2026-10-01",
                        "tool_call": true,
                        "reasoning": true,
                        "modalities": { "input": ["text", "image"], "output": ["text"] },
                        "cost": { "input": 2.0, "output": 12.0, "cache_read": 0.5, "cache_write": 2.5 },
                        "limit": { "context": 1000000, "output": 65536 }
                    },
                    "gemini-2.5-flash-preview-tts": {
                        "id": "gemini-2.5-flash-preview-tts",
                        "name": "Gemini 2.5 Flash TTS",
                        "release_date": "2026-11-01",
                        "tool_call": true,
                        "modalities": { "input": ["text"], "output": ["audio"] }
                    },
                    "gemini-2.5-flash-image": {
                        "id": "gemini-2.5-flash-image",
                        "name": "Gemini 2.5 Flash Image",
                        "release_date": "2026-11-01",
                        "tool_call": true,
                        "modalities": { "input": ["text"], "output": ["image"] }
                    },
                    "text-embedding-004": {
                        "id": "text-embedding-004",
                        "name": "Text Embedding 004",
                        "release_date": "2026-11-01",
                        "tool_call": false
                    },
                    "gemini-no-tools": {
                        "id": "gemini-no-tools",
                        "name": "Gemini No Tools",
                        "release_date": "2026-11-01",
                        "tool_call": false
                    },
                    "gemini-2.5-flash-live": {
                        "id": "gemini-2.5-flash-live",
                        "name": "Gemini 2.5 Flash Live",
                        "release_date": "2026-11-01",
                        "tool_call": true
                    }
                }
            }
        });

        let parsed = parse_models_dev_provider(&doc, "google", "gemini");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].provider_id, "gemini");
        assert_eq!(parsed[0].model_id, "gemini-4-carbon");
        assert_eq!(parsed[0].display_name, "Gemini 4 Carbon");
        assert_eq!(parsed[0].context_limit, 1_000_000);
        assert_eq!(parsed[0].max_output_tokens, 65_536);
        assert!((parsed[0].pricing.input_per_million - 2.0).abs() < 1e-9);
        assert!((parsed[0].pricing.output_per_million - 12.0).abs() < 1e-9);
        assert!((parsed[0].pricing.cache_read_per_million - 0.5).abs() < 1e-9);
        assert!((parsed[0].pricing.cache_write_per_million - 2.5).abs() < 1e-9);
        assert!(parsed[0].supports_vision);
        assert!(parsed[0].supports_cache);
        assert_eq!(parsed[1].model_id, "gemini-2.5-pro");
    }

    #[test]
    fn parse_models_dev_handles_malformed_json_and_clamps_negative_pricing() {
        // Non-object root or malformed models field yields empty results without panicking.
        let array_root = serde_json::json!(["not-an-object"]);
        let cat = parse_models_dev_catalog(&array_root);
        assert!(cat.anthropic.is_empty());
        assert!(cat.openai.is_empty());
        assert!(cat.deepseek.is_empty());
        assert!(cat.gemini.is_empty());

        let bad_models_field = serde_json::json!({
            "openai": { "models": "not-a-map" }
        });
        assert!(parse_models_dev_provider(&bad_models_field, "openai", "openai").is_empty());

        // Malformed JSON file on disk returns None from cache reader.
        let dir = tempfile::tempdir().unwrap();
        let bad_file = dir.path().join("models_dev.json");
        std::fs::write(&bad_file, b"{truncated json").unwrap();
        assert!(read_models_dev_cache(&bad_file).is_none());

        // Negative pricing is clamped to 0.0 and malformed sibling entries are skipped.
        let doc = serde_json::json!({
            "openai": {
                "models": {
                    "broken-entry": {
                        "id": "broken-entry",
                        "cost": "not-an-object"
                    },
                    "negative-cost-model": {
                        "id": "negative-cost-model",
                        "name": "Negative Cost",
                        "tool_call": true,
                        "cost": {
                            "input": -5.0,
                            "output": -12.5,
                            "cache_read": -0.25,
                            "cache_write": -1.0
                        },
                        "limit": { "context": -100, "output": 0 }
                    }
                }
            }
        });
        let parsed = parse_models_dev_provider(&doc, "openai", "openai");
        assert_eq!(parsed.len(), 1);
        let m = &parsed[0];
        assert_eq!(m.model_id, "negative-cost-model");
        assert_eq!(m.pricing.input_per_million, 0.0);
        assert_eq!(m.pricing.output_per_million, 0.0);
        assert_eq!(m.pricing.cache_read_per_million, 0.0);
        assert_eq!(m.pricing.cache_write_per_million, 0.0);
        assert!(!m.supports_cache);
        assert_eq!(m.context_limit, 128_000);
        assert_eq!(m.max_output_tokens, 16_384);
    }

    #[test]
    fn sanitize_and_openrouter_pricing_reject_negative_nan_and_infinity() {
        for bad in [
            None,
            Some(-1.0),
            Some(-0.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
        ] {
            let v = sanitize_price(bad);
            assert!(
                v.is_finite() && v == 0.0,
                "expected 0.0 for {bad:?}, got {v}"
            );
        }
        assert!((sanitize_price(Some(2.5)) - 2.5).abs() < 1e-9);

        for bad_str in [
            None,
            Some(""),
            Some("not-a-number"),
            Some("NaN"),
            Some("inf"),
            Some("-inf"),
            Some("infinity"),
            Some("-0.000005"),
            Some("1e305"),
        ] {
            let v = parse_openrouter_price(bad_str);
            assert!(
                v.is_finite() && v == 0.0,
                "expected 0.0 for {bad_str:?}, got {v}"
            );
        }
        assert!((parse_openrouter_price(Some("0.000003")) - 3.0).abs() < 1e-9);
    }

    #[test]
    fn infer_context_and_max_output_limits_cover_builtins_and_heuristics() {
        assert!(lookup_model("gemini", "gemini-4-neon").is_some());
        assert!(lookup_model("gemini", "gemini-4-hydrogen").is_some());

        assert_eq!(
            infer_context_limit("antigravity", "gemini-4-neon-high"),
            1_000_000
        );
        assert_eq!(
            infer_max_output_tokens("antigravity", "gemini-4-neon-high"),
            65_536
        );

        assert_eq!(
            infer_context_limit("antigravity", "gemini-pro-orchestrator-neon"),
            1_000_000
        );
        assert_eq!(
            infer_max_output_tokens("antigravity", "gemini-pro-orchestrator-neon"),
            65_536
        );

        assert_eq!(
            infer_context_limit("opencode", "google/gemini-4-neon"),
            1_000_000
        );
        assert_eq!(
            infer_max_output_tokens("opencode", "google/gemini-4-neon"),
            65_536
        );

        assert_eq!(
            infer_context_limit("antigravity", "claude-opus-5-5-high"),
            1_000_000
        );
        assert_eq!(
            infer_max_output_tokens("antigravity", "claude-opus-5-5-high"),
            64_000
        );

        assert_eq!(
            infer_context_limit("anthropic", "claude-haiku-4-5"),
            200_000
        );
        assert_eq!(
            infer_max_output_tokens("anthropic", "claude-haiku-4-5"),
            8_192
        );

        assert_eq!(infer_context_limit("openai", "gpt-6.2-sol"), 1_050_000);
        assert_eq!(infer_max_output_tokens("openai", "gpt-6.2-sol"), 128_000);

        assert_eq!(infer_context_limit("openai", "gpt-5.4"), 1_000_000);
        assert_eq!(infer_context_limit("codex", "gpt-5.3-codex"), 400_000);
        assert_eq!(infer_max_output_tokens("codex", "gpt-5.3-codex"), 128_000);

        assert_eq!(infer_context_limit("openai", "o3"), 200_000);
        assert_eq!(infer_context_limit("codex", "o3-pro"), 200_000);
        assert_eq!(infer_max_output_tokens("codex", "o3-pro"), 100_000);

        assert_eq!(infer_context_limit("deepseek", "deepseek-chat"), 128_000);
        assert_eq!(infer_context_limit("custom", "deepseek-v3-custom"), 128_000);
        assert_eq!(
            infer_max_output_tokens("custom", "deepseek-v3-custom"),
            32_768
        );

        assert_eq!(infer_context_limit("custom", "unknown-model"), 200_000);
        assert_eq!(infer_max_output_tokens("custom", "unknown-model"), 32_000);
    }

    #[test]
    fn estimate_cost_for_model_covers_runtime_2026_models_and_ollama() {
        let usage = UsageReport {
            tokens_in: 1_000_000,
            tokens_out: 100_000,
            cache_read: 500_000,
            cache_write: 200_000,
        };

        // Antigravity Gemini 4 models (exact, effort-suffixed, and orchestrator).
        let expected_gemini4 = 1.25 + 1.0 + 0.15625;
        assert!(
            (estimate_cost_for_model("antigravity", "gemini-4-neon", &usage) - expected_gemini4)
                .abs()
                < 1e-9
        );
        assert!(
            (estimate_cost_for_model("antigravity", "gemini-4-neon-high", &usage)
                - expected_gemini4)
                .abs()
                < 1e-9
        );
        assert!(
            (estimate_cost_for_model("antigravity", "gemini-pro-orchestrator-neon", &usage)
                - expected_gemini4)
                .abs()
                < 1e-9
        );

        // Codex 2026 models.
        let expected_gpt6 = 2.50 + 1.50 + 0.125;
        assert!(
            (estimate_cost_for_model("codex", "gpt-6-luna", &usage) - expected_gpt6).abs() < 1e-9
        );
        let expected_gpt56 = 2.0 + 1.20 + 0.10;
        assert!(
            (estimate_cost_for_model("codex", "gpt-5.6-luna", &usage) - expected_gpt56).abs()
                < 1e-9
        );

        // Claude Code 2026 models.
        let expected_haiku = 1.0 + 0.50 + 0.05 + 0.25;
        assert!(
            (estimate_cost_for_model("claude_code", "claude-haiku-5-5", &usage) - expected_haiku)
                .abs()
                < 1e-9
        );
        let expected_fable = 3.0 + 1.50 + 0.15 + 0.75;
        assert!(
            (estimate_cost_for_model("claude_code", "claude-fable-5-2", &usage) - expected_fable)
                .abs()
                < 1e-9
        );

        // Ollama is always free; unknown models return 0.0.
        assert_eq!(
            estimate_cost_for_model("ollama", "gemini-4-neon", &usage),
            0.0
        );
        assert_eq!(estimate_cost_for_model("ollama", "llama3.3", &usage), 0.0);
        assert_eq!(
            estimate_cost_for_model("custom", "completely-unknown-model", &usage),
            0.0
        );
    }
}
