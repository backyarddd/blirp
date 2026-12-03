//! Curated `models.dev`-aligned model catalog, dynamic OpenRouter/Ollama model
//! discovery, cost estimation, and unified `ProvidersOverview` builder.

use crate::ir::UsageReport;
use blirp_core::config::Config;
use blirp_core::model::{
    EffortLevel, EngineKind, McpServerStatus, ModelPricing, ModelSpec, ProviderAuthSource,
    ProviderInfo, ProviderKind, ProvidersOverview,
};
use blirp_core::paths::Paths;
use blirp_core::secrets::{read_provider_secret, resolve_provider_secret};
use serde::Deserialize;
use std::time::Duration;

pub const DEFAULT_OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434";
pub const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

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

/// Compute USD cost from a [`ModelSpec`] and [`UsageReport`].
pub fn estimate_cost(model: &ModelSpec, usage: &UsageReport) -> f64 {
    let p = &model.pricing;
    let per_m = 1_000_000.0;
    let input = (usage.tokens_in.max(0) as f64 / per_m) * p.input_per_million;
    let output = (usage.tokens_out.max(0) as f64 / per_m) * p.output_per_million;
    let cache_read = (usage.cache_read.max(0) as f64 / per_m) * p.cache_read_per_million;
    let cache_write = (usage.cache_write.max(0) as f64 / per_m) * p.cache_write_per_million;
    input + output + cache_read + cache_write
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
    let body: OpenRouterModelsResponse = resp
        .json()
        .await
        .map_err(|e| format!("openrouter models parse failed: {e}"))?;

    let models = body
        .data
        .into_iter()
        .take(200)
        .map(|entry| {
            let prompt_per_tok = entry
                .pricing
                .as_ref()
                .and_then(|p| p.prompt.as_deref())
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);
            let comp_per_tok = entry
                .pricing
                .as_ref()
                .and_then(|p| p.completion.as_deref())
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);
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
                    input_per_million: (prompt_per_tok * 1_000_000.0).max(0.0),
                    output_per_million: (comp_per_tok * 1_000_000.0).max(0.0),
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

/// Build the unified [`ProvidersOverview`] combining built-in native API
/// providers, custom OpenAI-compatible providers, Ollama discovery, and
/// headless subscription/ACP runtimes detected by `crate::runtimes`.
pub async fn build_providers_overview(
    paths: &Paths,
    config: &Config,
    client: &reqwest::Client,
    mcp_statuses: Vec<McpServerStatus>,
) -> ProvidersOverview {
    let mut providers: Vec<ProviderInfo> = Vec::new();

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

        let models = builtin_models_for_provider(id);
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
        });
    }

    // Merge detected headless subscription & ACP runtimes from sibling module.
    providers.extend(crate::runtimes::detect_runtime_providers(paths, config));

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
}
