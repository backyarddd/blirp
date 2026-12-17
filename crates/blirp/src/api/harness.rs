//! Native agent harness HTTP & WebSocket endpoints:
//! - `GET /api/providers`
//! - `PUT /api/providers/{id}/secret` (local admin only)
//! - `DELETE /api/providers/{id}/secret` (local admin only)
//! - `POST /api/providers/openrouter/oauth/start` (local admin only)
//! - `GET /api/providers/openrouter/oauth/callback` (local public, CSRF-state validated)
//! - `GET /api/sessions/{id}/diff`
//! - `POST /api/sessions/{id}/revert`
//! - `POST /api/sessions/{id}/rewind`
//! - `POST /api/sessions/{id}/review`
//! - `POST /api/sessions/{id}/git/stage`
//! - `POST /api/sessions/{id}/git/commit`
//! - `GET /api/sessions/{id}/git/pr`
//! - `POST /api/sessions/{id}/git/pr`
//! - `GET /api/sessions/{id}/mentions`
//! - `GET /api/sessions/{id}/commands`
//! - `GET /api/sessions/{id}/file`
//! - `PUT /api/sessions/{id}/file`
//! - `POST /api/sessions/{id}/approvals/{request_id}`
//! - `GET /api/usage`
//! - `GET /api/attention`
//! - `GET /api/sessions/{id}/ws`

use super::{
    Admin, ApiError, ApiJson, ApiPath, ApiQuery, ApiResult, Control, FilesAccess, Principal,
    blocking,
};
use crate::state::SharedState;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use blirp_agent::providers::oauth::OAuthError;
use blirp_agent::{AgentError, LiveHarnessSession};
use blirp_core::git::{self, GitError};
use blirp_core::model::{
    ApprovalDecision, AttentionItem, CrossModelReviewRequest, CustomCommandItem, EngineKind,
    FileEntry, FileKind, GitCommitRequest, GitCommitResponse, GitCreatePrRequest, GitMergeRequest,
    GitPrMergeRequest, GitPrWatchRequest, GitPrWatchStatus, GitRebaseRequest, GitStageRequest,
    HarnessClientMessage, HarnessEvent, HarnessServerMessage, MentionItem, OAuthStartResponse,
    PromptQueueMode, ProviderAuthSource, ProviderInfo, ProviderKind, ProvidersOverview,
    RecordStatus, RevertCheckpointRequest, RewindRequest, SaveHooksRequest, SaveSessionFileRequest,
    SequencedHarnessEvent, ServerEvent, Session, SessionFileResponse, SessionHooksOverview,
    SessionStatus, SetProviderSecret, SuggestPromptRequest, SuggestPromptResponse, UsageSummary,
};
use blirp_core::secrets::{
    ProviderSecretPayload, SecretError, clear_provider_secret, read_provider_secret,
    resolve_provider_secret, store_provider_secret,
};
use blirp_core::store::{RecordFilter, SessionFilter};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::sync::broadcast::error::RecvError;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/providers", get(providers))
        .route("/api/usage", get(usage_summary))
        .route("/api/attention", get(attention_list))
        .route("/api/sessions/{id}/diff", get(session_diff))
        .route("/api/sessions/{id}/revert", post(revert_checkpoint))
        .route("/api/sessions/{id}/rewind", post(rewind_session))
        .route("/api/sessions/{id}/review", post(cross_model_review))
        .route("/api/sessions/{id}/suggest-prompt", post(suggest_prompt))
        .route("/api/sessions/{id}/git/status", get(session_git_status))
        .route("/api/sessions/{id}/git/stage", post(session_git_stage))
        .route("/api/sessions/{id}/git/commit", post(session_git_commit))
        .route("/api/sessions/{id}/git/merge", post(session_git_merge))
        .route("/api/sessions/{id}/git/rebase", post(session_git_rebase))
        .route(
            "/api/sessions/{id}/git/pr",
            get(session_git_pr).post(session_git_create_pr),
        )
        .route(
            "/api/sessions/{id}/git/pr/merge",
            post(session_git_pr_merge),
        )
        .route("/api/sessions/{id}/git/pr/logs", get(session_git_pr_logs))
        .route(
            "/api/sessions/{id}/git/pr/comments",
            get(session_git_pr_comments),
        )
        .route(
            "/api/sessions/{id}/git/pr/watch",
            get(session_git_pr_watch_get).post(session_git_pr_watch_set),
        )
        .route("/api/sessions/{id}/mentions", get(session_mentions))
        .route("/api/sessions/{id}/commands", get(session_commands))
        .route(
            "/api/sessions/{id}/file",
            get(get_session_file).put(save_session_file),
        )
        .route(
            "/api/sessions/{id}/hooks",
            get(session_hooks).put(save_session_hooks),
        )
        .route("/api/sessions/{id}/mcp", get(session_mcp))
        .route(
            "/api/sessions/{id}/mcp/reconnect",
            post(session_mcp_reconnect),
        )
        .route(
            "/api/sessions/{id}/approvals/{request_id}",
            post(resolve_session_approval),
        )
        .route("/api/sessions/{id}/ws", get(session_ws))
}

/// Admin routes mounted on `Listener::Local` only.
pub fn local_routes() -> Router<SharedState> {
    Router::new()
        .route(
            "/api/providers/{id}/secret",
            put(put_provider_secret).delete(delete_provider_secret),
        )
        .route(
            "/api/providers/openrouter/oauth/start",
            post(openrouter_oauth_start),
        )
}

/// Public callback route mounted on `Listener::Local` before `require_auth`.
/// Browser redirects from OpenRouter cannot attach an `Authorization` header;
/// this route is protected by `check_local_host` and the cryptographic CSRF
/// `state` token stored in `OAuthFlowStore`.
pub fn public_local_routes() -> Router<SharedState> {
    Router::new().route(
        "/api/providers/openrouter/oauth/callback",
        get(openrouter_oauth_callback),
    )
}

fn agent_err(e: AgentError) -> ApiError {
    match e {
        AgentError::SessionNotFound(_) => ApiError::not_found("session"),
        AgentError::Invalid(m) => ApiError::bad_request(m),
        AgentError::Revert(m) => ApiError::conflict("revert_failed", m),
        AgentError::Store(se) => ApiError::from(se),
        AgentError::Provider(pe) => {
            ApiError::new(StatusCode::BAD_GATEWAY, pe.code(), pe.to_string())
        }
        AgentError::Compact(ce) => ApiError::internal("compacting session", ce),
    }
}

fn agent_err_code(e: &AgentError) -> &'static str {
    match e {
        AgentError::SessionNotFound(_) => "session_not_found",
        AgentError::Invalid(_) => "invalid_request",
        AgentError::Revert(_) => "revert_failed",
        AgentError::Store(_) => "store_error",
        AgentError::Provider(pe) => pe.code(),
        AgentError::Compact(_) => "compact_error",
    }
}

fn secret_err(e: SecretError) -> ApiError {
    match e {
        SecretError::InvalidProvider(_)
        | SecretError::Empty
        | SecretError::TooLong
        | SecretError::Malformed => ApiError::bad_request(e.to_string()),
        other => ApiError::internal("storing provider secret", other),
    }
}

#[derive(Deserialize)]
struct ProvidersQuery {
    refresh: Option<String>,
}

async fn providers(
    State(s): State<SharedState>,
    ApiQuery(q): ApiQuery<ProvidersQuery>,
) -> Json<ProvidersOverview> {
    let force_refresh = q.refresh.as_deref().is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    });
    Json(
        s.harness
            .providers_overview_with_refresh(force_refresh)
            .await,
    )
}

async fn put_provider_secret(
    State(s): State<SharedState>,
    _: Admin,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<SetProviderSecret>,
) -> ApiResult<Json<ProviderInfo>> {
    let cleaned_base_url = match body.base_url {
        Some(ref raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Some(None)
            } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                Some(Some(trimmed.to_string()))
            } else {
                return Err(ApiError::bad_request(
                    "base_url must start with http:// or https://",
                ));
            }
        }
        None => None,
    };

    let guard = crate::sync::lock_transition(&s).await;
    let st = s.clone();
    let pid = id.clone();
    let api_key = body.api_key;
    blocking(move || {
        let mut payload = match read_provider_secret(&st.paths, &pid) {
            Ok(Some(existing)) => existing,
            Ok(None) => ProviderSecretPayload::default(),
            Err(e) => return Err(secret_err(e)),
        };
        if let Some(key) = api_key {
            payload.api_key = Some(key);
        }
        if let Some(ref url_opt) = cleaned_base_url {
            payload.base_url = url_opt.clone();
        }
        store_provider_secret(&st.paths, &pid, &payload).map_err(secret_err)?;

        if let Some(url_opt) = cleaned_base_url {
            let mut cfg = st.config();
            cfg.providers.entry(pid).or_default().base_url = url_opt;
            cfg.validate()
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
            cfg.save(&st.paths.config_file())
                .map_err(|e| ApiError::internal("writing config.toml", e))?;
            st.set_config(cfg);
        }
        Ok(())
    })
    .await?;
    drop(guard);

    let overview = s.harness.providers_overview().await;
    if let Some(info) = overview.providers.into_iter().find(|p| p.id == id) {
        return Ok(Json(info));
    }

    let paths = s.paths.clone();
    let pid = id.clone();
    let (secret, auth_source, auth_hint) =
        blocking(move || Ok(resolve_provider_secret(&paths, &pid))).await?;
    let base_url = s
        .config()
        .providers
        .get(&id)
        .and_then(|c| c.base_url.clone());
    Ok(Json(ProviderInfo {
        id: id.clone(),
        display_name: id.clone(),
        kind: ProviderKind::NativeApi,
        engine_kind: EngineKind::Native,
        enabled: true,
        configured: secret.is_some() || base_url.is_some(),
        auth_source,
        auth_hint,
        base_url,
        supports_oauth: false,
        version: None,
        detail: None,
        models: Vec::new(),
        capabilities: blirp_agent::catalog::capabilities_for_provider(EngineKind::Native, &id),
    }))
}

async fn delete_provider_secret(
    State(s): State<SharedState>,
    _: Admin,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<ProviderInfo>> {
    let paths = s.paths.clone();
    let pid = id.clone();
    blocking(move || {
        clear_provider_secret(&paths, &pid).map_err(secret_err)?;
        Ok(())
    })
    .await?;

    let overview = s.harness.providers_overview().await;
    if let Some(info) = overview.providers.into_iter().find(|p| p.id == id) {
        return Ok(Json(info));
    }
    Ok(Json(ProviderInfo {
        id: id.clone(),
        display_name: id.clone(),
        kind: ProviderKind::NativeApi,
        engine_kind: EngineKind::Native,
        enabled: true,
        configured: false,
        auth_source: ProviderAuthSource::None,
        auth_hint: None,
        base_url: None,
        supports_oauth: false,
        version: None,
        detail: None,
        models: Vec::new(),
        capabilities: blirp_agent::catalog::capabilities_for_provider(EngineKind::Native, &id),
    }))
}

async fn openrouter_oauth_start(
    State(s): State<SharedState>,
    _: Admin,
) -> ApiResult<Json<OAuthStartResponse>> {
    let callback = format!(
        "http://127.0.0.1:{}/api/providers/openrouter/oauth/callback",
        s.port
    );
    let resp = s
        .harness
        .oauth()
        .start_openrouter(&callback)
        .map_err(|e| ApiError::internal("starting OpenRouter OAuth flow", e))?;
    Ok(Json(resp))
}

#[derive(Deserialize)]
struct OAuthCallbackQuery {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

fn oauth_html(title: &str, body: &str) -> String {
    let t = html_escape(title);
    let b = html_escape(body);
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>{t}</title>\
         <style>body{{font-family:system-ui,-apple-system,sans-serif;max-width:34rem;margin:4rem auto;padding:0 1.25rem;color:#111;background:#fafafa}}\
         h1{{font-size:1.25rem;margin:0 0 .5rem}}p{{color:#444;line-height:1.5}}</style></head>\
         <body><h1>{t}</h1><p>{b}</p></body></html>"
    )
}

async fn openrouter_oauth_callback(
    State(s): State<SharedState>,
    Query(q): Query<OAuthCallbackQuery>,
) -> Response {
    if let Some(err) = q.error.filter(|e| !e.trim().is_empty()) {
        return (
            StatusCode::BAD_REQUEST,
            Html(oauth_html(
                "OpenRouter connection failed",
                &format!("OpenRouter returned an error: {err}"),
            )),
        )
            .into_response();
    }

    let (Some(state), Some(code)) = (
        q.state.filter(|v| !v.trim().is_empty()),
        q.code.filter(|v| !v.trim().is_empty()),
    ) else {
        return (
            StatusCode::BAD_REQUEST,
            Html(oauth_html(
                "Invalid OAuth callback",
                "Missing required state or code parameter.",
            )),
        )
            .into_response();
    };

    match s
        .harness
        .oauth()
        .complete_openrouter(s.harness.http_client(), &s.paths, &state, &code)
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Html(oauth_html(
                "OpenRouter connected",
                "OpenRouter connected to blirp. You can close this tab.",
            )),
        )
            .into_response(),
        Err(OAuthError::InvalidState) => (
            StatusCode::BAD_REQUEST,
            Html(oauth_html(
                "Invalid or expired OAuth state",
                "This OAuth request is invalid or expired. Start the connection again from blirp.",
            )),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Html(oauth_html(
                "OpenRouter connection failed",
                &format!("Could not complete OpenRouter login: {e}"),
            )),
        )
            .into_response(),
    }
}

async fn session_diff(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    principal: Principal,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/diff");
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let mgr = s.harness.clone();
    let diff = blocking(move || mgr.session_diff(&id).map_err(agent_err)).await?;
    Ok(Json(diff).into_response())
}

async fn revert_checkpoint(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<RevertCheckpointRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/revert");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing revert request", e))?;
        return crate::sync::forward_body(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(("application/json", axum::body::Bytes::from(payload))),
        )
        .await;
    }
    let mgr = s.harness.clone();
    let cp = body.checkpoint_id;
    let resp = blocking(move || mgr.revert_checkpoint(&id, &cp).map_err(agent_err)).await?;
    Ok(Json(resp).into_response())
}

fn git_err(e: GitError) -> ApiError {
    match e {
        GitError::NotInstalled => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "git_not_installed",
            "git is not installed or not on PATH",
        ),
        GitError::DirtyTree(msg) => ApiError::conflict("dirty_tree", msg),
        GitError::Failed { ref stderr, .. } => {
            let msg = if stderr.is_empty() {
                e.to_string()
            } else {
                stderr.clone()
            };
            ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "git_failed", msg)
        }
        other => ApiError::internal("git", other),
    }
}

async fn rewind_session(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<RewindRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/rewind");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing rewind request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }
    let mgr = s.harness.clone();
    let resp = blocking(move || mgr.rewind_session(&id, body).map_err(agent_err)).await?;
    Ok(Json(resp).into_response())
}

async fn cross_model_review(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<CrossModelReviewRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/review");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing review request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }
    let resp = s
        .harness
        .cross_model_review(&id, body)
        .await
        .map_err(agent_err)?;
    Ok(Json(resp).into_response())
}

const SUGGEST_CACHE_TTL: Duration = Duration::from_secs(600);
const SUGGEST_CACHE_MAX: usize = 64;
const SUGGEST_NATIVE_TIMEOUT: Duration = Duration::from_secs(8);
const SUGGEST_RUNTIME_TIMEOUT: Duration = Duration::from_secs(15);
const SUGGEST_SYSTEM_PROMPT: &str = "You predict the user's next message in a coding assistant chat. Read the assistant's latest message carefully—especially any question, offer, option, fix, or next step it just proposed—and write the single most natural, specific reply the user is likely to type next. Output ONLY the raw reply text (3 to 18 words, plain text, no quotes, no markdown, no bullets, no explanation). Never output generic boilerplate that ignores what the assistant actually said. If the conversation is completely finished with no natural follow-up, output NONE.";

type SuggestCacheMap = HashMap<(String, i64), (Option<String>, Instant)>;

static SUGGEST_CACHE: LazyLock<Mutex<SuggestCacheMap>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn suggest_cache_get(session_id: &str, last_seq: i64) -> Option<Option<String>> {
    let mut map = SUGGEST_CACHE.lock().ok()?;
    let now = Instant::now();
    map.retain(|_, (_, ts)| now.saturating_duration_since(*ts) <= SUGGEST_CACHE_TTL);
    map.get(&(session_id.to_string(), last_seq))
        .map(|(val, _)| val.clone())
}

fn suggest_cache_put(session_id: String, last_seq: i64, value: Option<String>) {
    if let Ok(mut map) = SUGGEST_CACHE.lock() {
        let now = Instant::now();
        map.retain(|_, (_, ts)| now.saturating_duration_since(*ts) <= SUGGEST_CACHE_TTL);
        while map.len() >= SUGGEST_CACHE_MAX {
            let oldest = map
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest {
                map.remove(&key);
            } else {
                break;
            }
        }
        map.insert((session_id, last_seq), (value, now));
    }
}

fn truncate_tail_chars(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_string();
    }
    s.chars().skip(total - max_chars).collect()
}

fn sanitize_suggestion(raw: &str) -> Option<String> {
    let first_line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut s = first_line.trim();
    for prefix in ["- ", "* ", "• ", "> "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
            break;
        }
    }
    fn trim_quotes(mut text: &str) -> &str {
        loop {
            let trimmed = text.trim_matches(|c| matches!(c, '"' | '\'' | '`'));
            if trimmed.len() == text.len() {
                return text;
            }
            text = trimmed.trim();
        }
    }
    s = trim_quotes(s);
    for role_prefix in ["user: ", "reply: "] {
        if s.len() >= role_prefix.len()
            && s.is_char_boundary(role_prefix.len())
            && s[..role_prefix.len()].eq_ignore_ascii_case(role_prefix)
        {
            s = s[role_prefix.len()..].trim();
            break;
        }
    }
    s = trim_quotes(s);
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let char_count = collapsed.chars().count();
    if !(2..=160).contains(&char_count) {
        return None;
    }
    let lower = collapsed.to_ascii_lowercase();
    if matches!(lower.as_str(), "none" | "none." | "n/a" | "null") {
        return None;
    }
    Some(collapsed)
}

fn is_native_provider_id(provider_id: &str, config: &blirp_core::config::Config) -> bool {
    matches!(
        provider_id,
        "anthropic" | "openai" | "gemini" | "deepseek" | "openrouter" | "ollama"
    ) || config
        .providers
        .get(provider_id)
        .is_some_and(|p| p.base_url.is_some())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SuggestBackend {
    Native {
        provider_id: String,
        model_id: String,
        secret: Option<String>,
    },
    Runtime {
        provider_id: String,
        model_id: Option<String>,
    },
}

fn resolve_suggest_backend(
    paths: &blirp_core::paths::Paths,
    config: &blirp_core::config::Config,
    session: &Session,
) -> Option<SuggestBackend> {
    let provider_id = session
        .provider_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .or_else(|| {
            let fallback = config.harness.default_provider.trim();
            (!fallback.is_empty()).then_some(fallback)
        })?;

    if config
        .providers
        .get(provider_id)
        .is_some_and(|p| !p.enabled)
    {
        return None;
    }

    let mut model_id = session
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            config
                .providers
                .get(provider_id)
                .and_then(|p| p.default_model.as_deref())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(ToString::to_string)
        })
        .or_else(|| {
            if provider_id == config.harness.default_provider.trim() {
                let fallback = config.harness.default_model.trim();
                (!fallback.is_empty()).then(|| fallback.to_string())
            } else {
                None
            }
        });

    if is_native_provider_id(provider_id, config) {
        if model_id.is_none() {
            model_id = blirp_agent::catalog::builtin_models_for_provider(provider_id)
                .into_iter()
                .next()
                .map(|m| m.model_id);
        }
        let model_id = model_id?;
        let (secret, _src, secret_base_url) = resolve_provider_secret(paths, provider_id);
        let has_secret = secret.as_deref().is_some_and(|v| !v.is_empty());
        let has_custom_base = secret_base_url.is_some()
            || config
                .providers
                .get(provider_id)
                .is_some_and(|p| p.base_url.is_some());
        if has_secret || has_custom_base || provider_id == "ollama" {
            return Some(SuggestBackend::Native {
                provider_id: provider_id.to_string(),
                model_id,
                secret,
            });
        }
        return None;
    }

    let is_runtime = matches!(
        provider_id,
        "antigravity" | "claude_code" | "codex" | "opencode" | "copilot" | "gemini_cli"
    ) || config
        .providers
        .get(provider_id)
        .and_then(|p| p.command.as_deref())
        .is_some_and(|c| !c.trim().is_empty());

    if is_runtime {
        return Some(SuggestBackend::Runtime {
            provider_id: provider_id.to_string(),
            model_id,
        });
    }

    None
}

fn build_suggest_user_prompt(
    last_user: &str,
    last_assistant: &str,
    edited_files: &[String],
    had_recent_error: bool,
) -> String {
    // Redact full text BEFORE truncating so secrets straddling the tail boundary cannot leak.
    let redacted_user_full = blirp_core::redact::redact(last_user.trim());
    let redacted_assistant_full = blirp_core::redact::redact(last_assistant.trim());
    let redacted_user = truncate_tail_chars(&redacted_user_full, 500);
    let redacted_assistant = truncate_tail_chars(&redacted_assistant_full, 2400);

    let mut prompt = String::new();
    if !redacted_user.is_empty() {
        prompt.push_str("Last user message:\n");
        prompt.push_str(&redacted_user);
        prompt.push_str("\n\n");
    }
    prompt.push_str("Last assistant message:\n");
    prompt.push_str(&redacted_assistant);

    let mut context_parts: Vec<String> = Vec::new();
    let files: Vec<String> = edited_files
        .iter()
        .map(|p| blirp_core::redact::redact(p.trim()).into_owned())
        .filter(|p| !p.is_empty())
        .take(5)
        .collect();
    if !files.is_empty() {
        context_parts.push(format!("edited_files=[{}]", files.join(", ")));
    }
    if had_recent_error {
        context_parts.push("recent_errors=true".to_string());
    }
    if !context_parts.is_empty() {
        prompt.push_str("\n\nSession context: ");
        prompt.push_str(&context_parts.join(", "));
    }
    prompt
}

async fn suggest_prompt(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<SuggestPromptRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/suggest-prompt");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing suggest-prompt request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }

    let config = s.config();
    if !config.harness.prompt_suggestions {
        return Ok(Json(SuggestPromptResponse {
            suggestion: None,
            source: "disabled".into(),
        })
        .into_response());
    }

    let _ = &body.last_seq;
    let store = s.store.clone();
    let sid = id.clone();
    let (session, latest_seq) = blocking(move || {
        let session = store
            .get_session(&sid)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        if session.engine_kind == EngineKind::Pty
            || session.status == SessionStatus::Working
            || session.status == SessionStatus::Starting
        {
            return Ok((session, None));
        }
        let latest = store.latest_harness_seq(&sid)?;
        Ok((session, latest))
    })
    .await?;

    let Some(effective_last_seq) = latest_seq else {
        return Ok(Json(SuggestPromptResponse {
            suggestion: None,
            source: "none".into(),
        })
        .into_response());
    };

    if let Some(cached) = suggest_cache_get(&id, effective_last_seq) {
        return Ok(Json(SuggestPromptResponse {
            suggestion: cached,
            source: "cached".into(),
        })
        .into_response());
    }

    let store = s.store.clone();
    let sid = id.clone();
    let events = blocking(move || Ok(store.list_harness_events_tail(&sid, 200)?)).await?;

    let mut last_user = String::new();
    let mut last_user_seq: i64 = 0;
    let mut current_assistant = String::new();
    let mut last_assistant = String::new();
    let mut last_assistant_seq: i64 = 0;
    let mut edited_files: Vec<String> = Vec::new();
    let mut had_recent_error = false;

    for ev in &events {
        match &ev.event {
            HarnessEvent::UserMessage { text, .. } => {
                last_user = text.clone();
                last_user_seq = ev.seq;
                current_assistant.clear();
                edited_files.clear();
                had_recent_error = false;
            }
            HarnessEvent::TurnStarted { .. } => {
                current_assistant.clear();
                edited_files.clear();
                had_recent_error = false;
            }
            HarnessEvent::TextDelta { text, .. } => {
                current_assistant.push_str(text);
                if !current_assistant.trim().is_empty() {
                    last_assistant = current_assistant.clone();
                    last_assistant_seq = ev.seq;
                }
            }
            HarnessEvent::FileDiff { path, .. } => {
                let p = path.trim();
                if !p.is_empty()
                    && edited_files.len() < 5
                    && !edited_files.iter().any(|existing| existing == p)
                {
                    edited_files.push(p.to_string());
                }
            }
            HarnessEvent::ToolCallFinished { ok: false, .. } => {
                had_recent_error = true;
            }
            HarnessEvent::Error { .. } => {
                had_recent_error = true;
            }
            _ => {}
        }
    }

    if last_assistant.trim().is_empty() || last_user_seq > last_assistant_seq {
        return Ok(Json(SuggestPromptResponse {
            suggestion: None,
            source: "none".into(),
        })
        .into_response());
    }

    let paths = s.paths.clone();
    let cfg_clone = config.clone();
    let session_clone = session.clone();
    let backend = blocking(move || Ok(resolve_suggest_backend(&paths, &cfg_clone, &session_clone)))
        .await
        .ok()
        .flatten();

    let Some(backend) = backend else {
        tracing::debug!(
            session_id = %id,
            provider = ?session.provider_id,
            model = ?session.model_id,
            "prompt suggestion skipped: no eligible provider/backend"
        );
        return Ok(Json(SuggestPromptResponse {
            suggestion: None,
            source: "none".into(),
        })
        .into_response());
    };

    let user_prompt =
        build_suggest_user_prompt(&last_user, &last_assistant, &edited_files, had_recent_error);

    let raw_opt = match backend {
        SuggestBackend::Native {
            provider_id,
            model_id,
            secret,
        } => match blirp_agent::providers::build_http_client() {
            Ok(client) => {
                let cancel = tokio_util::sync::CancellationToken::new();
                let _cancel_guard = cancel.clone().drop_guard();
                let fut = blirp_agent::providers::complete_text(
                    &client,
                    &provider_id,
                    &model_id,
                    &config,
                    secret.as_deref(),
                    SUGGEST_SYSTEM_PROMPT,
                    &user_prompt,
                    64,
                    cancel.clone(),
                );
                match tokio::time::timeout(SUGGEST_NATIVE_TIMEOUT, fut).await {
                    Ok(Ok(raw)) => Some(raw),
                    Ok(Err(e)) => {
                        tracing::debug!(
                            provider = %provider_id,
                            model = %model_id,
                            error = %e,
                            "prompt suggestion native LLM call failed"
                        );
                        None
                    }
                    Err(_) => {
                        cancel.cancel();
                        tracing::debug!(
                            provider = %provider_id,
                            model = %model_id,
                            "prompt suggestion native LLM call timed out"
                        );
                        None
                    }
                }
            }
            Err(e) => {
                tracing::debug!(
                    provider = %provider_id,
                    model = %model_id,
                    error = %e,
                    "prompt suggestion HTTP client build failed"
                );
                None
            }
        },
        SuggestBackend::Runtime {
            provider_id,
            model_id,
        } => {
            let scratch_candidate = s.paths.cache_dir().join("suggest-scratch");
            let scratch_dir = blocking(move || {
                if std::fs::create_dir_all(&scratch_candidate).is_ok() {
                    Ok(scratch_candidate)
                } else {
                    Ok(std::env::temp_dir())
                }
            })
            .await
            .unwrap_or_else(|_| std::env::temp_dir());

            let req = blirp_agent::runtimes::RuntimeTurnRequest {
                session_id: format!("suggest-{id}"),
                turn_id: blirp_core::new_id(),
                cwd: scratch_dir,
                prompt: user_prompt,
                system_prompt: Some(SUGGEST_SYSTEM_PROMPT.into()),
                code_mode_delta_prompt: None,
                code_mode_active: false,
                model_id: model_id.clone(),
                effort: blirp_core::model::EffortLevel::Low,
                permission_mode: blirp_core::model::PermissionMode::Plan,
                external_session_id: None,
                extra_env: Vec::new(),
                attachments: Vec::new(),
                blirp_home: s.paths.home().to_path_buf(),
                quota: None,
                steer: None,
                external_subagent: None,
                external_shell: None,
                resume_handoff: None,
                board_reader: None,
                extra_mcp_servers: Vec::new(),
                active_attached_subagents: None,
            };

            let approve: Arc<blirp_agent::runtimes::ApprovalResponder> =
                Arc::new(Box::new(|_pending| {
                    Box::pin(async {
                        (
                            ApprovalDecision::Deny,
                            Some("Read-only prompt suggestion".into()),
                        )
                    })
                }));

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let cancel = tokio_util::sync::CancellationToken::new();
            let _cancel_guard = cancel.clone().drop_guard();

            let fut = blirp_agent::runtimes::run_runtime_turn(
                &provider_id,
                &config,
                req,
                tx,
                approve,
                cancel.clone(),
            );
            match tokio::time::timeout(SUGGEST_RUNTIME_TIMEOUT, fut).await {
                Ok(Ok(res)) => {
                    if !res.final_text.trim().is_empty() {
                        Some(res.final_text)
                    } else {
                        let mut streamed = String::new();
                        while let Ok(ev) = rx.try_recv() {
                            if let HarnessEvent::TextDelta { text, .. } = ev {
                                streamed.push_str(&text);
                            }
                        }
                        Some(streamed)
                    }
                }
                Ok(Err(e)) => {
                    tracing::debug!(
                        provider = %provider_id,
                        model = ?model_id,
                        error = %e,
                        "prompt suggestion runtime call failed"
                    );
                    None
                }
                Err(_) => {
                    cancel.cancel();
                    tracing::debug!(
                        provider = %provider_id,
                        model = ?model_id,
                        "prompt suggestion runtime call timed out"
                    );
                    None
                }
            }
        }
    };

    if let Some(raw) = raw_opt {
        let suggestion = sanitize_suggestion(&raw);
        suggest_cache_put(id, effective_last_seq, suggestion.clone());
        return Ok(Json(SuggestPromptResponse {
            suggestion,
            source: "llm".into(),
        })
        .into_response());
    }

    Ok(Json(SuggestPromptResponse {
        suggestion: None,
        source: "none".into(),
    })
    .into_response())
}

async fn session_git_status(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    principal: Principal,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/status");
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let store = s.store.clone();
    let status = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        git::status(&cwd).map_err(git_err)
    })
    .await?;
    Ok(Json(status).into_response())
}

async fn session_git_stage(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<GitStageRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/stage");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing git stage request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }
    let store = s.store.clone();
    let status = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        if body.unstage {
            git::unstage_files(&cwd, &body.paths).map_err(git_err)?;
        } else {
            git::stage_files(&cwd, &body.paths).map_err(git_err)?;
        }
        git::status(&cwd).map_err(git_err)
    })
    .await?;
    Ok(Json(status).into_response())
}

async fn session_git_commit(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<GitCommitRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/commit");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing git commit request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }
    let store = s.store.clone();
    let resp = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        if !body.paths.is_empty() {
            git::stage_files(&cwd, &body.paths).map_err(git_err)?;
        }
        let commit_sha = git::commit(&cwd, &body.message).map_err(git_err)?;
        if body.push {
            git::push(&cwd, None, None).map_err(git_err)?;
        }
        let branch = git::current_branch(&cwd);
        Ok(GitCommitResponse {
            commit_sha,
            branch,
            pushed: body.push,
        })
    })
    .await?;
    Ok(Json(resp).into_response())
}

async fn session_git_pr(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    principal: Principal,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/pr");
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let store = s.store.clone();
    let status = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        Ok(git::pr_status(&cwd))
    })
    .await?;
    Ok(Json(status).into_response())
}

async fn session_git_create_pr(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<GitCreatePrRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/pr");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing git create PR request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }
    let store = s.store.clone();
    let status = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        git::create_pr(&cwd, &body).map_err(git_err)
    })
    .await?;
    Ok(Json(status).into_response())
}

async fn session_git_merge(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<GitMergeRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/merge");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing git merge request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }
    let store = s.store.clone();
    let resp = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        git::merge_into(&cwd, &body).map_err(git_err)
    })
    .await?;
    Ok(Json(resp).into_response())
}

async fn session_git_rebase(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<GitRebaseRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/rebase");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing git rebase request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }
    let store = s.store.clone();
    let resp = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        git::rebase_onto(&cwd, &body).map_err(git_err)
    })
    .await?;
    Ok(Json(resp).into_response())
}

async fn session_git_pr_merge(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<GitPrMergeRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/pr/merge");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing PR merge request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }
    let store = s.store.clone();
    let resp = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        git::pr_merge(&cwd, &body).map_err(git_err)
    })
    .await?;
    Ok(Json(resp).into_response())
}

#[derive(Deserialize)]
struct PrLogsQuery {
    run_id: Option<u64>,
}

async fn session_git_pr_logs(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<PrLogsQuery>,
    principal: Principal,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = match q.run_id {
            Some(rid) => format!("/api/sessions/{id}/git/pr/logs?run_id={rid}"),
            None => format!("/api/sessions/{id}/git/pr/logs"),
        };
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let store = s.store.clone();
    let resp = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        git::pr_failed_logs(&cwd, q.run_id).map_err(git_err)
    })
    .await?;
    Ok(Json(resp).into_response())
}

async fn session_git_pr_comments(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    principal: Principal,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/pr/comments");
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let store = s.store.clone();
    let resp = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        git::pr_review_comments(&cwd).map_err(git_err)
    })
    .await?;
    Ok(Json(resp).into_response())
}

const DEFAULT_PR_WATCH_MAX_WAKES: u32 = 3;
const DEFAULT_PR_WATCH_INTERVAL_SECS: u64 = 30;

struct PrWatchEntry {
    token: u64,
    handle: Option<tokio::task::JoinHandle<()>>,
    status: Arc<Mutex<GitPrWatchStatus>>,
}

static WATCHES: LazyLock<Mutex<HashMap<String, PrWatchEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static WATCH_TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_watch_status() -> GitPrWatchStatus {
    GitPrWatchStatus {
        enabled: false,
        wakes_used: 0,
        max_wakes: DEFAULT_PR_WATCH_MAX_WAKES,
        poll_interval_secs: DEFAULT_PR_WATCH_INTERVAL_SECS,
        last_checked_at: None,
        last_event: None,
    }
}

fn watch_session_live(s: &SharedState, id: &str) -> bool {
    if s.harness.get_live(id).is_none() {
        return false;
    }
    s.store
        .get_session(id)
        .ok()
        .flatten()
        .is_some_and(|sess| sess.status.is_live())
}

async fn session_git_pr_watch_get(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    principal: Principal,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/pr/watch");
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let st = {
        let map = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&id)
            .map(|entry| {
                entry
                    .status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            })
            .unwrap_or_else(default_watch_status)
    };
    Ok(Json(st).into_response())
}

async fn session_git_pr_watch_set(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<GitPrWatchRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/git/pr/watch");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing PR watch request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }

    if !body.enabled {
        let mut out = default_watch_status();
        let mut map = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = map.remove(&id) {
            if let Some(handle) = prev.handle {
                handle.abort();
            }
            let mut st = prev.status.lock().unwrap_or_else(|e| e.into_inner());
            st.enabled = false;
            st.last_event = Some("stopped".into());
            out = st.clone();
        }
        return Ok(Json(out).into_response());
    }

    let store = s.store.clone();
    let sid = id.clone();
    let session = blocking(move || {
        store
            .get_session(&sid)?
            .ok_or_else(|| ApiError::not_found("session"))
    })
    .await?;
    if !watch_session_live(&s, &id) {
        return Err(ApiError::conflict(
            "session_not_live",
            "cannot watch PR for a session that is not live",
        ));
    }

    let max_wakes = body
        .max_wakes
        .unwrap_or(DEFAULT_PR_WATCH_MAX_WAKES)
        .clamp(1, 20);
    let poll_interval_secs = body
        .poll_interval_secs
        .unwrap_or(DEFAULT_PR_WATCH_INTERVAL_SECS)
        .clamp(10, 300);
    let cwd = PathBuf::from(&session.cwd);

    let initial = GitPrWatchStatus {
        enabled: true,
        wakes_used: 0,
        max_wakes,
        poll_interval_secs,
        last_checked_at: None,
        last_event: Some("watching".into()),
    };
    let status = Arc::new(Mutex::new(initial.clone()));

    // Remove + spawn + insert under ONE WATCHES lock with a unique per-task token.
    {
        let mut map = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = map.remove(&id)
            && let Some(handle) = prev.handle
        {
            handle.abort();
        }
        let token = WATCH_TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
        let handle = tokio::spawn(run_pr_watch(
            s.clone(),
            id.clone(),
            cwd,
            token,
            status.clone(),
            max_wakes,
            poll_interval_secs,
        ));
        map.insert(
            id,
            PrWatchEntry {
                token,
                handle: Some(handle),
                status,
            },
        );
    }

    Ok(Json(initial).into_response())
}

async fn run_pr_watch(
    s: SharedState,
    id: String,
    cwd: PathBuf,
    token: u64,
    status: Arc<Mutex<GitPrWatchStatus>>,
    max_wakes: u32,
    poll_interval_secs: u64,
) {
    let mut events_rx = s.events.subscribe();
    let mut first_iteration = true;
    let mut checks_baseline_ready = false;
    let mut comments_baseline_ready = false;
    let mut seen_checks: HashMap<String, String> = HashMap::new();
    let mut seen_comments: HashSet<u64> = HashSet::new();
    let mut wakes_used: u32 = 0;
    let mut session_deleted = false;

    loop {
        if !first_iteration {
            let sleep = tokio::time::sleep(Duration::from_secs(poll_interval_secs));
            tokio::pin!(sleep);
            let mut should_exit = false;
            loop {
                tokio::select! {
                    () = &mut sleep => break,
                    ev = events_rx.recv() => {
                        match ev {
                            Ok(ServerEvent::SessionDeleted { session_id }) if session_id == id => {
                                session_deleted = true;
                                should_exit = true;
                                break;
                            }
                            Ok(ServerEvent::SessionUpdated { session })
                                if session.id == id && !session.status.is_live() =>
                            {
                                should_exit = true;
                                break;
                            }
                            Err(RecvError::Closed) => {
                                should_exit = true;
                                break;
                            }
                            Ok(_) | Err(RecvError::Lagged(_)) => {}
                        }
                    }
                }
            }
            if should_exit {
                break;
            }
        }
        first_iteration = false;

        // Always verify session is still live before polling.
        if !watch_session_live(&s, &id) {
            if s.store.get_session(&id).ok().flatten().is_none() {
                session_deleted = true;
            }
            break;
        }

        let poll_cwd = cwd.clone();
        let polled = tokio::task::spawn_blocking(move || {
            let pr = git::pr_status(&poll_cwd);
            let comments = if pr.number.is_some() {
                git::pr_review_comments(&poll_cwd)
                    .ok()
                    .filter(|r| r.pr_number.is_some())
                    .map(|r| r.comments)
            } else {
                None
            };
            (pr, comments)
        })
        .await;

        let Ok((pr, comments_opt)) = polled else {
            break;
        };

        {
            let mut st = status.lock().unwrap_or_else(|e| e.into_inner());
            st.last_checked_at = Some(blirp_core::now_ms());
        }

        if matches!(pr.state.as_deref(), Some("MERGED" | "CLOSED")) {
            let mut st = status.lock().unwrap_or_else(|e| e.into_inner());
            st.enabled = false;
            st.last_event = Some(format!(
                "PR {} — watch stopped",
                pr.state.as_deref().unwrap_or("closed").to_lowercase()
            ));
            break;
        }

        let mut new_failures = Vec::new();
        // Only update/retain seen_checks when PR exists and checks are non-empty.
        if pr.number.is_some() && !pr.checks.is_empty() {
            for c in &pr.checks {
                let sig = format!("{}|{}", c.state, c.url.as_deref().unwrap_or(""));
                if c.state == "failing" {
                    let prev = seen_checks.get(&c.name);
                    if checks_baseline_ready && prev.map(String::as_str) != Some(sig.as_str()) {
                        new_failures.push(c.clone());
                    }
                    seen_checks.insert(c.name.clone(), sig);
                } else if c.state == "passing" {
                    // Remove passing checks so a repeat failure wakes again.
                    seen_checks.remove(&c.name);
                }
            }
        }
        if pr.number.is_some() {
            checks_baseline_ready = true;
        }

        let mut new_comments = Vec::new();
        if let Some(comments) = comments_opt {
            for c in comments {
                if !git::is_trusted_comment(&c) {
                    continue;
                }
                if comments_baseline_ready && !seen_comments.contains(&c.id) {
                    new_comments.push(c.clone());
                }
                seen_comments.insert(c.id);
            }
            comments_baseline_ready = true;
        }

        if new_failures.is_empty() && new_comments.is_empty() {
            continue;
        }

        if wakes_used >= max_wakes {
            let mut st = status.lock().unwrap_or_else(|e| e.into_inner());
            st.enabled = false;
            st.last_event = Some("wake cap reached".into());
            break;
        }

        // Verify live again right before waking so an ended session is NEVER revived.
        if !watch_session_live(&s, &id) {
            if s.store.get_session(&id).ok().flatten().is_none() {
                session_deleted = true;
            }
            break;
        }
        let Some(live) = s.harness.get_live(&id) else {
            break;
        };

        let mut sections = Vec::new();
        if !new_failures.is_empty() {
            let mut lines = Vec::new();
            for check in &new_failures {
                let mut line = format!("- **{}** ({})", check.name, check.state);
                if let Some(ref url) = check.url {
                    line.push_str(&format!(" — {url}"));
                }
                lines.push(line);
            }
            // Fetch redacted tail log for the first failing check with a run_id.
            let first_run = new_failures.iter().find_map(|c| c.run_id);
            let mut log_snippet = String::new();
            if let Some(rid) = first_run {
                let log_cwd = cwd.clone();
                if let Ok(Ok(res)) =
                    tokio::task::spawn_blocking(move || git::pr_failed_logs(&log_cwd, Some(rid)))
                        .await
                    && !res.logs.trim().is_empty()
                {
                    log_snippet =
                        format!("\n\nFailed log tail (run {rid}):\n```\n{}\n```", res.logs);
                }
            }
            sections.push(format!(
                "New failing CI checks on PR #{}:\n{}{}",
                pr.number.unwrap_or(0),
                lines.join("\n"),
                log_snippet
            ));
        }

        if !new_comments.is_empty() {
            let lines: Vec<String> = new_comments
                .iter()
                .map(|c| {
                    let loc = match (&c.path, c.line) {
                        (Some(p), Some(l)) => format!(" (`{p}:{l}`)"),
                        (Some(p), None) => format!(" (`{p}`)"),
                        _ => String::new(),
                    };
                    format!("- **@{}**{loc}: {}", c.author, c.body.trim())
                })
                .collect();
            sections.push(format!(
                "New PR review comments on PR #{}:\n{}",
                pr.number.unwrap_or(0),
                lines.join("\n")
            ));
        }

        let prompt = format!(
            "PR Watch detected updates that need attention:\n\n{}\n\nPlease investigate and fix these issues.",
            sections.join("\n\n")
        );
        live.enqueue_prompt(prompt, Vec::new(), PromptQueueMode::Queue);

        wakes_used += 1;
        {
            let mut st = status.lock().unwrap_or_else(|e| e.into_inner());
            st.wakes_used = wakes_used;
            st.last_event = Some(format!(
                "woke agent ({wakes_used}/{max_wakes}): {} CI failure(s), {} comment(s)",
                new_failures.len(),
                new_comments.len()
            ));
            if wakes_used >= max_wakes {
                st.enabled = false;
            }
        }
        if wakes_used >= max_wakes {
            break;
        }
    }

    // Mark disabled. On session deletion remove the entry; otherwise clear the
    // task handle and preserve status (wakes_used, max_wakes, last_event) so
    // `GET .../git/pr/watch` shows why watching stopped.
    {
        let mut st = status.lock().unwrap_or_else(|e| e.into_inner());
        st.enabled = false;
    }
    let mut map = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
    if session_deleted {
        if map.get(&id).is_some_and(|entry| entry.token == token) {
            map.remove(&id);
        }
    } else if let Some(entry) = map.get_mut(&id)
        && entry.token == token
    {
        entry.handle = None;
    }
}

#[derive(Deserialize)]
struct MentionQuery {
    q: Option<String>,
}

const MENTION_SKIP_DIRS: &[&str] = &[".git", "node_modules", "target", "dist", ".next"];
const MENTION_MAX_WALK: usize = 2000;
const MENTION_MAX_FILES: usize = 30;

fn collect_workspace_files(root: &Path, query_lower: &str) -> Vec<String> {
    let mut stack = vec![root.to_path_buf()];
    let mut walked = 0usize;
    let mut matches = Vec::new();

    while let Some(dir) = stack.pop() {
        if walked >= MENTION_MAX_WALK || matches.len() >= MENTION_MAX_FILES {
            break;
        }
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = read_dir.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for entry in entries {
            if walked >= MENTION_MAX_WALK || matches.len() >= MENTION_MAX_FILES {
                break;
            }
            walked += 1;
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if ft.is_dir() {
                if !MENTION_SKIP_DIRS.contains(&name_str.as_ref()) {
                    subdirs.push(entry.path());
                }
            } else if ft.is_file() {
                let path = entry.path();
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if query_lower.is_empty() || rel.to_ascii_lowercase().contains(query_lower) {
                    matches.push(rel);
                }
            }
        }
        // Push in reverse so lexicographically earlier dirs are popped first.
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    matches
}

async fn session_mentions(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<MentionQuery>,
    principal: Principal,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let mut path = format!("/api/sessions/{id}/mentions");
        if let Some(ref query) = q.q
            && let Ok(mut url) = reqwest::Url::parse(&format!("http://blirp.local{path}"))
        {
            url.query_pairs_mut().append_pair("q", query);
            if let Some(qs) = url.query() {
                path = format!("{path}?{qs}");
            }
        }
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let store = s.store.clone();
    let blirp_home = s.paths.home().to_path_buf();
    let query_lower =
        q.q.as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_ascii_lowercase();
    let items = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        let mut out: Vec<MentionItem> = Vec::new();

        for rel in collect_workspace_files(&cwd, &query_lower) {
            out.push(MentionItem {
                kind: "file".into(),
                label: rel.clone(),
                value: rel,
                detail: None,
            });
        }

        for skill in blirp_agent::skills::discover_skills_in(&cwd, Some(&blirp_home)) {
            if query_lower.is_empty()
                || skill.name.to_ascii_lowercase().contains(&query_lower)
                || skill
                    .description
                    .to_ascii_lowercase()
                    .contains(&query_lower)
            {
                let detail = (!skill.description.is_empty()).then_some(skill.description);
                out.push(MentionItem {
                    kind: "skill".into(),
                    label: skill.name.clone(),
                    value: skill.name,
                    detail,
                });
            }
        }

        if let Ok(records) = store.list_records(
            &session.project_id,
            &RecordFilter {
                status: Some(RecordStatus::Active),
                kind: None,
            },
        ) {
            let mut mem_count = 0usize;
            for rec in records {
                if mem_count >= 10 {
                    break;
                }
                if query_lower.is_empty()
                    || rec.title.to_ascii_lowercase().contains(&query_lower)
                    || rec.body.to_ascii_lowercase().contains(&query_lower)
                {
                    out.push(MentionItem {
                        kind: "memory".into(),
                        label: rec.title,
                        value: format!("memory:{}", rec.id),
                        detail: Some(rec.kind.as_str().to_string()),
                    });
                    mem_count += 1;
                }
            }
        }

        Ok(out)
    })
    .await?;
    Ok(Json(items).into_response())
}

async fn session_commands(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    principal: Principal,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/commands");
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let store = s.store.clone();
    let harness = s.harness.clone();
    let blirp_home = s.paths.home().to_path_buf();
    let commands: Vec<CustomCommandItem> = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        let mut cmds = blirp_agent::skills::discover_custom_commands_in(&cwd, Some(&blirp_home));
        let provider_id = session.provider_id.as_deref().unwrap_or(&session.agent);
        let mut seen: std::collections::HashSet<String> = cmds
            .iter()
            .map(|c| c.name.trim().trim_start_matches('/').to_ascii_lowercase())
            .collect();
        for cmd in harness.runtime_commands_for_session(provider_id, &cwd) {
            let key = cmd.name.trim().trim_start_matches('/').to_ascii_lowercase();
            if !key.is_empty() && seen.insert(key) {
                cmds.push(cmd);
            }
        }
        Ok(cmds)
    })
    .await?;
    Ok(Json(commands).into_response())
}

async fn session_hooks(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    principal: Principal,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/hooks");
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let store = s.store.clone();
    let blirp_home = s.paths.home().to_path_buf();
    let cfg = s.config();
    let overview: SessionHooksOverview = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        Ok(blirp_agent::hooks::collect_hooks_overview(
            &cwd,
            &blirp_home,
            &cfg,
        ))
    })
    .await?;
    Ok(Json(overview).into_response())
}

async fn save_session_hooks(
    State(s): State<SharedState>,
    _: Control,
    ApiPath(id): ApiPath<String>,
    principal: Principal,
    ApiJson(body): ApiJson<SaveHooksRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/hooks");
        let raw = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("encoding hooks payload", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::PUT,
            &path,
            Some(raw),
        )
        .await;
    }
    if !matches!(body.scope.as_str(), "project" | "global") {
        return Err(ApiError::bad_request(
            "scope must be \"project\" or \"global\"",
        ));
    }
    for h in &body.hooks {
        if h.command.trim().is_empty() {
            return Err(ApiError::bad_request("hook command cannot be empty"));
        }
        if h.timeout_secs == 0 || h.timeout_secs > 300 {
            return Err(ApiError::bad_request(
                "hook timeout_secs must be between 1 and 300",
            ));
        }
    }
    let store = s.store.clone();
    let blirp_home = s.paths.home().to_path_buf();
    let cfg = s.config();
    let overview: SessionHooksOverview = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        let target_path = if body.scope == "project" {
            blirp_agent::hooks::project_hooks_path(&cwd)
        } else {
            blirp_agent::hooks::global_hooks_path(&blirp_home)
        };
        blirp_agent::hooks::save_hooks_file(&target_path, &body.hooks)
            .map_err(|e| ApiError::internal("writing hooks.json", e))?;
        Ok(blirp_agent::hooks::collect_hooks_overview(
            &cwd,
            &blirp_home,
            &cfg,
        ))
    })
    .await?;
    Ok(Json(overview).into_response())
}

async fn session_mcp(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    principal: Principal,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/mcp");
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let store = s.store.clone();
    let cwd = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        Ok(PathBuf::from(&session.cwd))
    })
    .await?;
    let overview = s.harness.session_mcp_overview(&cwd).await;
    Ok(Json(overview).into_response())
}

async fn session_mcp_reconnect(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/mcp/reconnect");
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            None,
        )
        .await;
    }
    let store = s.store.clone();
    let cwd = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        Ok(PathBuf::from(&session.cwd))
    })
    .await?;
    let overview = s.harness.reconnect_session_mcp(&cwd).await;
    Ok(Json(overview).into_response())
}

#[derive(Serialize, Deserialize)]
struct ResolveApprovalBody {
    decision: ApprovalDecision,
    #[serde(default)]
    message: Option<String>,
}

async fn resolve_session_approval(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath((id, request_id)): ApiPath<(String, String)>,
    ApiJson(body): ApiJson<ResolveApprovalBody>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/approvals/{request_id}");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing approval resolution", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }
    s.harness
        .resolve_approval_by_session(&id, &request_id, body.decision, body.message)
        .map_err(agent_err)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn usage_summary(
    State(s): State<SharedState>,
    ApiQuery(q): ApiQuery<ProvidersQuery>,
) -> ApiResult<Json<UsageSummary>> {
    let force_refresh = q.refresh.as_deref().is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    });
    let store = s.store.clone();
    let ((today_usd, week_usd, total_usd, sessions_today), providers) = blocking(move || {
        let now = blirp_core::now_ms();
        Ok((
            store.spend_summary(now)?,
            store.provider_usage_summary(now)?,
        ))
    })
    .await?;
    let quotas = s.harness.usage_quotas_with_refresh(force_refresh).await;
    let openrouter_remaining_usd = quotas
        .iter()
        .find(|q| q.provider_id == "openrouter")
        .and_then(|q| q.balance_usd);
    Ok(Json(UsageSummary {
        today_usd,
        week_usd,
        total_usd,
        sessions_today,
        openrouter_remaining_usd,
        providers,
        quotas,
    }))
}

async fn attention_list(State(s): State<SharedState>) -> ApiResult<Json<Vec<AttentionItem>>> {
    let mgr = s.harness.clone();
    let store = s.store.clone();
    let items = blocking(move || {
        let mut items = mgr.attention_items();
        let mut seen: HashSet<String> = items.iter().map(|i| i.session_id.clone()).collect();
        let waiting = store.list_sessions(&SessionFilter {
            status: Some(SessionStatus::Waiting),
            limit: 100,
            ..Default::default()
        })?;
        for sess in waiting.items {
            if !seen.insert(sess.id.clone()) {
                continue;
            }
            items.push(AttentionItem {
                session_id: sess.id,
                project_id: sess.project_id,
                machine_id: sess.machine_id,
                title: sess.title.unwrap_or_else(|| sess.agent.clone()),
                status: sess.status,
                pending_approvals: Vec::new(),
                updated_at: sess.last_activity_at,
            });
        }
        items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(items)
    })
    .await?;
    Ok(Json(items))
}

#[derive(Deserialize)]
struct StreamQuery {
    after_seq: Option<i64>,
    #[allow(dead_code)]
    ticket: Option<String>,
}

async fn session_ws(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<StreamQuery>,
    principal: Principal,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let control = principal.control;
    let shutdown = crate::sync::connection_shutdown(&s, &principal);
    let ws = ws.max_message_size(4 * 1024 * 1024);

    let live = if let Some(live) = s.harness.get_live(&id) {
        live
    } else {
        if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
            let remote =
                crate::sync::connect_harness(&s, &machine, &id, q.after_seq, &principal).await?;
            return Ok(ws.on_upgrade(move |socket| {
                crate::sync::relay_terminal(socket, remote, control, shutdown)
            }));
        }
        let store = s.store.clone();
        let sid = id.clone();
        let stored = blocking(move || store.get_session(&sid).map_err(ApiError::from)).await?;
        let Some(sess) = stored else {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "harness_session_not_found",
                "session has no live harness",
            ));
        };
        if sess.engine_kind == EngineKind::Pty {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "harness_session_not_found",
                "session has no live harness",
            ));
        }
        if !sess.status.is_live() {
            // Serve a read-only historical snapshot + Exit without resurrecting
            // an ended session or spawning a worker.
            let mgr = s.harness.clone();
            let sid = id.clone();
            let (snap, status) =
                blocking(move || mgr.historical_snapshot(&sid).map_err(agent_err)).await?;
            return Ok(ws.on_upgrade(move |mut socket| async move {
                let _ = send_msg(&mut socket, &snap).await;
                if !control {
                    let _ = send_msg(&mut socket, &HarnessServerMessage::Readonly).await;
                }
                let _ = send_msg(&mut socket, &HarnessServerMessage::Exit { status }).await;
                super::close_ws(&mut socket, Some(super::WS_DONE)).await;
            }));
        }
        let mgr = s.harness.clone();
        let sid = id.clone();
        blocking(move || match mgr.ensure_live_session(&sid) {
            Ok(live) => Ok(live),
            Err(AgentError::SessionNotFound(_) | AgentError::Invalid(_)) => Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "harness_session_not_found",
                "session has no live harness",
            )),
            Err(e) => Err(agent_err(e)),
        })
        .await?
    };

    // Subscribe before upgrading/snapshotting so zero events are missed between
    // the initial snapshot/replay and the live broadcast stream.
    let rx = live.subscribe();
    let after_seq = q.after_seq;
    Ok(ws.on_upgrade(move |socket| {
        run_harness_ws(s, id, live, rx, socket, shutdown, control, after_seq)
    }))
}

fn encode_msg(msg: &HarnessServerMessage) -> Option<Message> {
    match serde_json::to_string(msg) {
        Ok(text) => Some(Message::Text(text.into())),
        Err(e) => {
            tracing::error!(error = %e, "serializing harness WS message failed");
            None
        }
    }
}

async fn send_msg(socket: &mut WebSocket, msg: &HarnessServerMessage) -> bool {
    match encode_msg(msg) {
        Some(frame) => socket.send(frame).await.is_ok(),
        None => true,
    }
}

async fn build_snapshot(
    s: &SharedState,
    live: &Arc<LiveHarnessSession>,
) -> Result<(HarnessServerMessage, i64), AgentError> {
    let store = s.store.clone();
    let live = live.clone();
    let snap = tokio::task::spawn_blocking(move || live.snapshot(&store))
        .await
        .map_err(|e| AgentError::Invalid(format!("snapshot task failed: {e}")))??;
    let last_seq = match &snap {
        HarnessServerMessage::Snapshot { last_seq, .. } => *last_seq,
        _ => 0,
    };
    Ok((snap, last_seq))
}

enum WsEnd {
    Client,
    Exited,
    Shutdown,
}

async fn wait_closed(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn fetch_session_status(s: &SharedState, id: &str) -> SessionStatus {
    let store = s.store.clone();
    let sid = id.to_string();
    tokio::task::spawn_blocking(move || {
        store
            .get_session(&sid)
            .ok()
            .flatten()
            .map_or(SessionStatus::Completed, |sess| sess.status)
    })
    .await
    .unwrap_or(SessionStatus::Completed)
}

enum DrainOutcome {
    Ok,
    Lagged,
    Disconnected,
}

async fn drain_buffered_events(
    rx: &mut tokio::sync::broadcast::Receiver<SequencedHarnessEvent>,
    socket: &mut WebSocket,
    last_sent_seq: &mut i64,
) -> DrainOutcome {
    let mut lagged = false;
    loop {
        match rx.try_recv() {
            Ok(entry) => {
                if entry.seq <= *last_sent_seq {
                    continue;
                }
                *last_sent_seq = entry.seq;
                if !send_msg(socket, &HarnessServerMessage::Event { entry }).await {
                    return DrainOutcome::Disconnected;
                }
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                lagged = true;
            }
            Err(
                tokio::sync::broadcast::error::TryRecvError::Empty
                | tokio::sync::broadcast::error::TryRecvError::Closed,
            ) => {
                return if lagged {
                    DrainOutcome::Lagged
                } else {
                    DrainOutcome::Ok
                };
            }
        }
    }
}

async fn drain_or_resync_before_exit(
    s: &SharedState,
    id: &str,
    live: &Arc<LiveHarnessSession>,
    rx: &mut tokio::sync::broadcast::Receiver<SequencedHarnessEvent>,
    socket: &mut WebSocket,
    last_sent_seq: &mut i64,
) -> bool {
    match drain_buffered_events(rx, socket, last_sent_seq).await {
        DrainOutcome::Ok => true,
        DrainOutcome::Disconnected => false,
        DrainOutcome::Lagged => {
            if !send_msg(socket, &HarnessServerMessage::LagReset).await {
                return false;
            }
            match build_snapshot(s, live).await {
                Ok((snap, snap_seq)) => {
                    *last_sent_seq = snap_seq;
                    send_msg(socket, &snap).await
                }
                Err(e) => {
                    let _ = send_error(socket, id, &e).await;
                    false
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_harness_ws(
    s: SharedState,
    id: String,
    live: Arc<LiveHarnessSession>,
    mut rx: tokio::sync::broadcast::Receiver<SequencedHarnessEvent>,
    mut socket: WebSocket,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    control: bool,
    after_seq: Option<i64>,
) {
    let mut closed_rx = live.subscribe_closed();
    let mut last_sent_seq: i64 = 0;

    let init_ok = if let Some(seq) = after_seq.filter(|&seq| seq > 0) {
        let replay = live.replay_since(seq);
        match replay {
            HarnessServerMessage::LagReset => {
                if !send_msg(&mut socket, &HarnessServerMessage::LagReset).await {
                    false
                } else {
                    match build_snapshot(&s, &live).await {
                        Ok((snap, snap_seq)) => {
                            last_sent_seq = snap_seq;
                            send_msg(&mut socket, &snap).await
                        }
                        Err(e) => {
                            let _ = send_error(&mut socket, &id, &e).await;
                            false
                        }
                    }
                }
            }
            HarnessServerMessage::Replay {
                ref events,
                last_seq,
            } => {
                last_sent_seq = last_seq.max(events.last().map_or(seq, |e| e.seq));
                send_msg(&mut socket, &replay).await
            }
            other => send_msg(&mut socket, &other).await,
        }
    } else {
        match build_snapshot(&s, &live).await {
            Ok((snap, snap_seq)) => {
                last_sent_seq = snap_seq;
                send_msg(&mut socket, &snap).await
            }
            Err(e) => {
                let _ = send_error(&mut socket, &id, &e).await;
                false
            }
        }
    };

    if !init_ok {
        super::close_ws(&mut socket, None).await;
        return;
    }

    if !control && !send_msg(&mut socket, &HarnessServerMessage::Readonly).await {
        super::close_ws(&mut socket, None).await;
        return;
    }

    if *closed_rx.borrow() {
        if drain_or_resync_before_exit(&s, &id, &live, &mut rx, &mut socket, &mut last_sent_seq)
            .await
        {
            let status = fetch_session_status(&s, &id).await;
            let _ = send_msg(&mut socket, &HarnessServerMessage::Exit { status }).await;
            super::close_ws(&mut socket, Some(super::WS_DONE)).await;
        } else {
            super::close_ws(&mut socket, None).await;
        }
        return;
    }

    let end = loop {
        tokio::select! {
            ev = rx.recv() => {
                match ev {
                    Ok(entry) => {
                        if entry.seq <= last_sent_seq {
                            continue;
                        }
                        last_sent_seq = entry.seq;
                        if !send_msg(&mut socket, &HarnessServerMessage::Event { entry }).await {
                            break WsEnd::Client;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        if !send_msg(&mut socket, &HarnessServerMessage::LagReset).await {
                            break WsEnd::Client;
                        }
                        match build_snapshot(&s, &live).await {
                            Ok((snap, snap_seq)) => {
                                last_sent_seq = snap_seq;
                                if !send_msg(&mut socket, &snap).await {
                                    break WsEnd::Client;
                                }
                            }
                            Err(e) => {
                                let _ = send_error(&mut socket, &id, &e).await;
                                break WsEnd::Client;
                            }
                        }
                    }
                    Err(RecvError::Closed) => {
                        let status = fetch_session_status(&s, &id).await;
                        let _ = send_msg(&mut socket, &HarnessServerMessage::Exit { status }).await;
                        break WsEnd::Exited;
                    }
                }
            }
            _ = wait_closed(&mut closed_rx) => {
                if !drain_or_resync_before_exit(&s, &id, &live, &mut rx, &mut socket, &mut last_sent_seq).await {
                    break WsEnd::Client;
                }
                let status = fetch_session_status(&s, &id).await;
                let _ = send_msg(&mut socket, &HarnessServerMessage::Exit { status }).await;
                break WsEnd::Exited;
            }
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(_))) if !control => {}
                Some(Ok(Message::Text(text))) => {
                    match serde_json::from_str::<HarnessClientMessage>(&text) {
                        Ok(client_msg) => {
                            if let Err(e) = s.harness.handle_client_message(&id, client_msg).await
                                && !send_error(&mut socket, &id, &e).await
                            {
                                break WsEnd::Client;
                            }
                        }
                        Err(e) => {
                            let err_msg = HarnessServerMessage::Event {
                                entry: SequencedHarnessEvent {
                                    session_id: id.clone(),
                                    seq: 0,
                                    ts: blirp_core::now_ms(),
                                    event: HarnessEvent::Error {
                                        code: "invalid_message".into(),
                                        message: format!("malformed client message: {e}"),
                                        retryable: false,
                                    },
                                },
                            };
                            if !send_msg(&mut socket, &err_msg).await {
                                break WsEnd::Client;
                            }
                        }
                    }
                }
                Some(Ok(Message::Binary(_) | Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break WsEnd::Client,
            },
            _ = shutdown.changed() => break WsEnd::Shutdown,
        }
    };

    match end {
        WsEnd::Client => super::close_ws(&mut socket, None).await,
        WsEnd::Exited => super::close_ws(&mut socket, Some(super::WS_DONE)).await,
        WsEnd::Shutdown => super::close_ws(&mut socket, Some(super::WS_GOING_AWAY)).await,
    }
}

async fn send_error(socket: &mut WebSocket, session_id: &str, err: &AgentError) -> bool {
    let msg = HarnessServerMessage::Event {
        entry: SequencedHarnessEvent {
            session_id: session_id.to_string(),
            seq: 0,
            ts: blirp_core::now_ms(),
            event: HarnessEvent::Error {
                code: agent_err_code(err).into(),
                message: err.to_string(),
                retryable: false,
            },
        },
    };
    send_msg(socket, &msg).await
}

// ---------------------------------------------------------------- session files

#[derive(Deserialize)]
struct SessionFileQuery {
    #[serde(default)]
    path: Option<String>,
}

fn rel_slash_string(p: &Path) -> String {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn strip_prefix_ci(target: &Path, base: &Path) -> Option<PathBuf> {
    if let Ok(rel) = target.strip_prefix(base) {
        return Some(rel.to_path_buf());
    }
    if cfg!(windows)
        && blirp_core::paths::path_key(target).starts_with(blirp_core::paths::path_key(base))
    {
        let base_len = base.components().count();
        let rel: PathBuf = target.components().skip(base_len).collect();
        return Some(rel);
    }
    None
}

fn resolve_lexical_deepest(path: &Path) -> PathBuf {
    let mut lexical = PathBuf::new();
    for c in dunce::simplified(path).components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = lexical.pop();
            }
            other => lexical.push(other),
        }
    }
    for ancestor in lexical.ancestors() {
        if let Ok(canon) = dunce::canonicalize(ancestor) {
            return match lexical.strip_prefix(ancestor) {
                Ok(rest) if !rest.as_os_str().is_empty() => canon.join(rest),
                _ => canon,
            };
        }
    }
    lexical
}

fn check_session_confinement(
    target: &Path,
    allowed_roots: &[PathBuf],
    data_canon: &Path,
    allowed_data_subdirs: &[PathBuf],
) -> ApiResult<()> {
    let target_key = blirp_core::paths::path_key(target);
    let data_key = blirp_core::paths::path_key(data_canon);
    let in_allowed_data_subdir = allowed_data_subdirs
        .iter()
        .any(|sub| target_key.starts_with(blirp_core::paths::path_key(sub)));
    if target_key.starts_with(&data_key) && !in_allowed_data_subdir {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "path_in_data_dir",
            "blirp's own data folder is not served",
        ));
    }
    let in_allowed_root = allowed_roots
        .iter()
        .any(|root| target_key.starts_with(blirp_core::paths::path_key(root)));
    if !in_allowed_root {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "path_outside_root",
            "path resolves outside the session or project roots",
        ));
    }
    Ok(())
}

/// Who is asking [`resolve_session_path`] for a path, which decides how far
/// it may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionPathScope {
    /// Remote/portal/sync caller: strictly confined to session/project roots and allowed data subdirs.
    Confined,
    /// Local admin reading/saving files via HTTP API: any local disk path except blirp secret files.
    LocalAdminReadWrite,
    /// Local admin opening in OS file manager / editor / default app: any local disk path.
    LocalAdminOpen,
}

/// Whether `target` is one of blirp's own secrets inside its data folder
/// (`runtime.json`, `identity.key`, `secrets/`, `tls/`), which are never
/// served or written, not even to a local admin.
pub(crate) fn is_blirp_secret_path(target: &Path, data_canon: &Path) -> bool {
    let target_key = blirp_core::paths::path_key(target);
    if !target_key.starts_with(blirp_core::paths::path_key(data_canon)) {
        return false;
    }
    ["runtime.json", "identity.key", "secrets", "tls"]
        .iter()
        .any(|name| target_key.starts_with(blirp_core::paths::path_key(&data_canon.join(name))))
}

/// `~` or `~/...` (`~\...`) under the user's home directory; `None` for any
/// other spelling.
pub(crate) fn expand_tilde(raw: &str) -> Option<PathBuf> {
    if raw == "~" {
        blirp_core::paths::user_home()
    } else if raw.starts_with("~/") || raw.starts_with("~\\") {
        Some(blirp_core::paths::user_home()?.join(&raw[2..]))
    } else {
        None
    }
}

fn not_local_disk() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "path_outside_root",
        "path must be a local disk path",
    )
}

fn secret_path_error() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "path_in_data_dir",
        "blirp's secret files are not served",
    )
}

/// Resolve a session-scoped file or directory path.
///
/// - When `raw_path` is `None` or empty, opens `session.cwd`.
/// - Relative paths are resolved under `session.cwd`; local admins may also
///   spell paths under their home directory as `~/...`.
/// - Absolute paths must be local disk paths (never UNC shares or devices),
///   also after following symlinks.
/// - [`SessionPathScope::Confined`]: the canonical target must stay inside
///   `session.cwd`, a local root of `session.project_id` on this machine,
///   the project workspace dir, or this session's uploads dir, and must
///   never enter `data_dir` outside this session's own uploads dir, this
///   non-chat project's workspace dir, or this session's own worktree under
///   `worktrees/`.
/// - [`SessionPathScope::LocalAdminReadWrite`]: any local path except
///   blirp's secret files ([`is_blirp_secret_path`]).
/// - [`SessionPathScope::LocalAdminOpen`]: any local path.
///
/// The second value is the path relative to `session.cwd` when inside it.
pub(crate) fn resolve_session_path(
    s: &SharedState,
    session: &Session,
    raw_path: Option<&str>,
    scope: SessionPathScope,
) -> ApiResult<(PathBuf, Option<String>)> {
    if let Some(raw) = raw_path
        && raw.contains('\0')
    {
        return Err(ApiError::bad_request("path contains a NUL byte"));
    }
    let trimmed = raw_path.map(str::trim).filter(|p| !p.is_empty());
    let cwd_path = PathBuf::from(&session.cwd);
    let candidate = match trimmed {
        None => cwd_path.clone(),
        Some(raw) => {
            let expanded = if scope == SessionPathScope::Confined {
                None
            } else {
                expand_tilde(raw)
            };
            let p = expanded.as_deref().unwrap_or_else(|| Path::new(raw));
            if p.is_absolute() {
                if !blirp_core::paths::is_local_absolute(p) {
                    return Err(not_local_disk());
                }
                p.to_path_buf()
            } else {
                #[cfg(windows)]
                if raw.starts_with("\\\\") || raw.starts_with("//") {
                    return Err(not_local_disk());
                }
                if p.components()
                    .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
                {
                    return Err(ApiError::new(
                        StatusCode::FORBIDDEN,
                        "path_outside_root",
                        "path resolves outside the session or project roots",
                    ));
                }
                cwd_path.join(p)
            }
        }
    };

    let data_canon =
        dunce::canonicalize(s.paths.home()).unwrap_or_else(|_| s.paths.home().to_path_buf());
    let canonical_cwd = dunce::canonicalize(&cwd_path).ok();

    let target = match scope {
        SessionPathScope::Confined => {
            let (allowed_roots, allowed_data_subdirs) =
                session_allowed_roots(s, session, &data_canon, canonical_cwd.as_deref())?;
            let target = match dunce::canonicalize(&candidate) {
                Ok(p) => p,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let probe = resolve_lexical_deepest(&candidate);
                    check_session_confinement(
                        &probe,
                        &allowed_roots,
                        &data_canon,
                        &allowed_data_subdirs,
                    )?;
                    return Err(ApiError::not_found("path"));
                }
                Err(e) => return Err(ApiError::bad_request(format!("cannot access path: {e}"))),
            };
            check_session_confinement(&target, &allowed_roots, &data_canon, &allowed_data_subdirs)?;
            target
        }
        SessionPathScope::LocalAdminReadWrite | SessionPathScope::LocalAdminOpen => {
            let target = match dunce::canonicalize(&candidate) {
                Ok(p) => p,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if scope == SessionPathScope::LocalAdminReadWrite
                        && is_blirp_secret_path(&resolve_lexical_deepest(&candidate), &data_canon)
                    {
                        return Err(secret_path_error());
                    }
                    return Err(ApiError::not_found("path"));
                }
                Err(e) => return Err(ApiError::bad_request(format!("cannot access path: {e}"))),
            };
            if scope == SessionPathScope::LocalAdminReadWrite
                && is_blirp_secret_path(&target, &data_canon)
            {
                return Err(secret_path_error());
            }
            // A symlink may lead to a network share.
            if !blirp_core::paths::is_local_absolute(&target) {
                return Err(not_local_disk());
            }
            target
        }
    };

    let rel_path = canonical_cwd
        .as_deref()
        .and_then(|cwd| strip_prefix_ci(&target, cwd))
        .map(|rel| rel_slash_string(&rel));

    Ok((target, rel_path))
}

/// Roots a confined caller may reach for `session`, and the parts of the
/// data folder among them.
fn session_allowed_roots(
    s: &SharedState,
    session: &Session,
    data_canon: &Path,
    canonical_cwd: Option<&Path>,
) -> ApiResult<(Vec<PathBuf>, Vec<PathBuf>)> {
    let worktrees_key = blirp_core::paths::path_key(&data_canon.join("worktrees"));
    let is_chat_project = s
        .store
        .get_project(&session.project_id)?
        .is_some_and(|p| p.chats);

    let mut allowed_roots: Vec<PathBuf> = Vec::new();
    let mut allowed_data_subdirs: Vec<PathBuf> = Vec::new();
    if let Some(c) = canonical_cwd {
        allowed_roots.push(c.to_path_buf());
        let cwd_key = blirp_core::paths::path_key(c);
        if cwd_key.starts_with(&worktrees_key) && cwd_key != worktrees_key {
            allowed_data_subdirs.push(c.to_path_buf());
        }
    }
    for root in s.store.local_roots(&session.project_id, &s.machine.id)? {
        if let Ok(c) = dunce::canonicalize(&root) {
            allowed_roots.push(c);
        }
    }
    if !is_chat_project
        && let Ok(ws) = s.paths.workspace_dir(&session.project_id)
        && let Ok(c) = dunce::canonicalize(&ws)
    {
        allowed_roots.push(c.clone());
        allowed_data_subdirs.push(c);
    }
    if let Ok(up) = s.paths.session_uploads_dir(&session.id)
        && let Ok(c) = dunce::canonicalize(&up)
    {
        allowed_roots.push(c.clone());
        allowed_data_subdirs.push(c);
    }
    Ok((allowed_roots, allowed_data_subdirs))
}

fn mtime_ms(m: &std::fs::Metadata) -> Option<i64> {
    m.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

fn read_session_file_inner(
    s: &SharedState,
    session: &Session,
    raw_path: Option<&str>,
    scope: SessionPathScope,
) -> ApiResult<SessionFileResponse> {
    let (target, rel_path) = resolve_session_path(s, session, raw_path, scope)?;
    if target.is_dir() {
        let read = std::fs::read_dir(&target)
            .map_err(|e| ApiError::bad_request(format!("cannot list directory: {e}")))?;
        let mut entries = Vec::new();
        for entry in read {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    tracing::debug!(error = %e, "skipping unreadable directory entry");
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = entry.metadata().ok();
            let kind = match entry.file_type() {
                Ok(t) if t.is_symlink() => FileKind::Symlink,
                Ok(t) if t.is_dir() => FileKind::Dir,
                Ok(t) if t.is_file() => FileKind::File,
                _ => FileKind::Other,
            };
            let entry_path = match rel_path.as_deref() {
                Some("") => name.clone(),
                Some(rel) => format!("{rel}/{name}"),
                None => entry.path().display().to_string(),
            };
            entries.push(FileEntry {
                path: entry_path,
                name,
                kind,
                size: meta
                    .as_ref()
                    .map_or(0, |m| i64::try_from(m.len()).unwrap_or(i64::MAX)),
                modified_at: meta.as_ref().and_then(mtime_ms),
            });
        }
        entries.sort_by(|a, b| {
            (a.kind != FileKind::Dir)
                .cmp(&(b.kind != FileKind::Dir))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        return Ok(SessionFileResponse {
            kind: FileKind::Dir,
            path: target.display().to_string(),
            rel_path,
            size: 0,
            content: None,
            entries,
        });
    }

    let (content, size) = super::files::read_text(&target)?;
    Ok(SessionFileResponse {
        kind: FileKind::File,
        path: target.display().to_string(),
        rel_path,
        size,
        content: Some(content),
        entries: Vec::new(),
    })
}

fn write_file_atomic(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target has no parent directory",
        )
    })?;
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp = parent.join(format!(".{name}.blirp-tmp-{}", blirp_core::new_id()));
    #[cfg(unix)]
    let existing_mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(target)
            .ok()
            .map(|m| m.permissions().mode())
    };
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    if let Some(mode) = existing_mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode));
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        #[cfg(windows)]
        if let Ok(mut perms) = std::fs::metadata(&tmp).map(|m| m.permissions())
            && perms.readonly()
        {
            // Windows-only: clears FILE_ATTRIBUTE_READONLY so remove_file can unlink tmp.
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&tmp, perms);
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn save_session_file_inner(
    s: &SharedState,
    session: &Session,
    body: &SaveSessionFileRequest,
    scope: SessionPathScope,
) -> ApiResult<SessionFileResponse> {
    if body.path.trim().is_empty() {
        return Err(ApiError::bad_request("path is required"));
    }
    if body.content.len() as u64 > super::files::MAX_FILE_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file_too_large",
            "file is larger than 1 MiB",
        ));
    }
    if body.content.as_bytes().contains(&0) {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "binary_file",
            "file content cannot contain NUL bytes",
        ));
    }
    let (target, rel_path) = resolve_session_path(s, session, Some(&body.path), scope)?;
    let meta = std::fs::metadata(&target)
        .map_err(|e| ApiError::bad_request(format!("cannot stat file: {e}")))?;
    if !meta.is_file() {
        return Err(ApiError::bad_request("path is not a regular file"));
    }
    write_file_atomic(&target, body.content.as_bytes())
        .map_err(|e| ApiError::internal("writing file", e))?;
    let size = i64::try_from(body.content.len()).unwrap_or(i64::MAX);
    Ok(SessionFileResponse {
        kind: FileKind::File,
        path: target.display().to_string(),
        rel_path,
        size,
        content: None,
        entries: Vec::new(),
    })
}

async fn get_session_file(
    State(s): State<SharedState>,
    FilesAccess(principal): FilesAccess,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<SessionFileQuery>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let mut path = format!("/api/sessions/{id}/file");
        if let Some(ref p) = q.path
            && let Ok(mut url) = reqwest::Url::parse(&format!("http://blirp.local{path}"))
        {
            url.query_pairs_mut().append_pair("path", p);
            if let Some(qs) = url.query() {
                path = format!("{path}?{qs}");
            }
        }
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::GET,
            &path,
            None,
        )
        .await;
    }
    let st = s.clone();
    let raw_path = q.path;
    let scope = if principal.admin {
        SessionPathScope::LocalAdminReadWrite
    } else {
        SessionPathScope::Confined
    };
    let resp = blocking(move || {
        let session = st
            .store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        read_session_file_inner(&st, &session, raw_path.as_deref(), scope)
    })
    .await?;
    Ok(Json(resp).into_response())
}

async fn save_session_file(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<SaveSessionFileRequest>,
) -> ApiResult<Response> {
    if let Some(machine) = super::sessions::remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/file");
        let payload = serde_json::to_vec(&body)
            .map_err(|e| ApiError::internal("serializing save file request", e))?;
        return crate::sync::forward(
            &s,
            &machine,
            &principal,
            axum::http::Method::PUT,
            &path,
            Some(payload),
        )
        .await;
    }
    let st = s.clone();
    let scope = if principal.admin {
        SessionPathScope::LocalAdminReadWrite
    } else {
        SessionPathScope::Confined
    };
    let resp = blocking(move || {
        let session = st
            .store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        save_session_file_inner(&st, &session, &body, scope)
    })
    .await?;
    Ok(Json(resp).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use blirp_core::config::Config;
    use blirp_core::model::{Machine, MachineRole, SessionOrigin};
    use blirp_core::paths::Paths;
    use blirp_core::store::Store;

    fn test_state_and_session() -> (tempfile::TempDir, SharedState, Session, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join(".blirp");
        let cwd = dir.path().join("proj");
        let extra_root = dir.path().join("proj-extra");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::create_dir_all(&extra_root).unwrap();
        std::fs::write(data_dir.join("runtime.json"), r#"{"token":"secret"}"#).unwrap();
        std::fs::write(cwd.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(cwd.join("README.md"), "# Hello\n").unwrap();
        std::fs::write(extra_root.join("extra.txt"), "from extra root").unwrap();
        std::fs::write(dir.path().join("outside.txt"), "top secret").unwrap();

        let paths = Paths::at(&data_dir);
        let store = Arc::new(Store::open(&paths.db_file()).unwrap());
        let machine = Machine {
            id: "m1".into(),
            name: "test-machine".into(),
            os: "test".into(),
            role: MachineRole::Standalone,
            last_seen: 0,
            revoked: false,
        };
        store.upsert_machine(&machine).unwrap();
        let project = store
            .register_project("m1", &extra_root, Some("proj"))
            .unwrap();
        let session = Session {
            id: "sess1".into(),
            project_id: project.id,
            machine_id: "m1".into(),
            agent: "claude".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: cwd.display().to_string(),
            title: None,
            status: SessionStatus::Idle,
            branch: None,
            worktree: None,
            transcript_path: None,
            started_at: 0,
            ended_at: None,
            last_activity_at: 0,
            exit_code: None,
            summary: None,
            distilled_through_seq: blirp_core::model::NOT_DISTILLED,
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: 0.0,
            parent_session_id: None,
            stopped_by_user: false,
            title_updated_at: 0,
            project_updated_at: 0,
            compacted_at: None,
            context_near_full_at: None,
            engine_kind: EngineKind::Native,
            provider_id: None,
            model_id: None,
            effort: None,
            permission_mode: None,
            context_used: 0,
            context_limit: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            spawned_by_tool_call_id: None,
            agent_type: None,
            code_mode: false,
        };
        store.insert_session(&session).unwrap();

        let (_tx, rx) = tokio::sync::watch::channel(false);
        let state = Arc::new(AppState::new(
            paths,
            store,
            Config::default(),
            machine,
            "tok".into(),
            47770,
            rx,
        ));
        (dir, state, session, cwd, extra_root)
    }

    #[test]
    fn resolve_session_path_enforces_confinement_and_data_dir_rules() {
        let (dir, state, session, cwd, extra_root) = test_state_and_session();

        // Empty/omitted resolves to session.cwd
        let (p_none, rel_none) =
            resolve_session_path(&state, &session, None, SessionPathScope::Confined).unwrap();
        assert_eq!(p_none, dunce::canonicalize(&cwd).unwrap());
        assert_eq!(rel_none.as_deref(), Some(""));

        // Relative file under cwd
        let (p_rel, rel) = resolve_session_path(
            &state,
            &session,
            Some("src/main.rs"),
            SessionPathScope::Confined,
        )
        .unwrap();
        assert_eq!(p_rel, dunce::canonicalize(cwd.join("src/main.rs")).unwrap());
        assert_eq!(rel.as_deref(), Some("src/main.rs"));

        // Local-absolute file under another project root on this machine
        let extra_file = extra_root.join("extra.txt");
        let (p_extra, rel_extra) = resolve_session_path(
            &state,
            &session,
            Some(&extra_file.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap();
        assert_eq!(p_extra, dunce::canonicalize(&extra_file).unwrap());
        assert_eq!(rel_extra, None);

        // `..` escape is blocked
        let err = resolve_session_path(
            &state,
            &session,
            Some("../outside.txt"),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_outside_root");

        // Outside absolute path is blocked
        let outside = dir.path().join("outside.txt");
        let err = resolve_session_path(
            &state,
            &session,
            Some(&outside.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_outside_root");

        // ~/.blirp/runtime.json is blocked with path_in_data_dir
        let runtime = dir.path().join(".blirp/runtime.json");
        let err = resolve_session_path(
            &state,
            &session,
            Some(&runtime.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_in_data_dir");

        // ~/.blirp/uploads/<session_id>/... is allowed
        let upload_dir = state.paths.session_uploads_dir(&session.id).unwrap();
        std::fs::create_dir_all(&upload_dir).unwrap();
        let uploaded = upload_dir.join("notes.txt");
        std::fs::write(&uploaded, "uploaded text").unwrap();
        let (p_up, rel_up) = resolve_session_path(
            &state,
            &session,
            Some(&uploaded.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap();
        assert_eq!(p_up, dunce::canonicalize(&uploaded).unwrap());
        assert_eq!(rel_up, None);

        // Another session's uploads dir is blocked with path_in_data_dir
        let other_upload_dir = state.paths.session_uploads_dir("other-sess").unwrap();
        std::fs::create_dir_all(&other_upload_dir).unwrap();
        let other_file = other_upload_dir.join("secret.txt");
        std::fs::write(&other_file, "nope").unwrap();
        let err = resolve_session_path(
            &state,
            &session,
            Some(&other_file.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_in_data_dir");
    }

    #[test]
    fn local_admin_path_access_allows_outside_files_and_blocks_secrets_and_unc() {
        let (dir, state, session, _cwd, _extra_root) = test_state_and_session();
        let rw = SessionPathScope::LocalAdminReadWrite;
        let open = SessionPathScope::LocalAdminOpen;

        // Outside every root: readable by a local admin, with no rel_path.
        let outside = dir.path().join("outside.txt");
        let outside_str = outside.display().to_string();
        let (p, rel) = resolve_session_path(&state, &session, Some(&outside_str), rw).unwrap();
        assert_eq!(p, dunce::canonicalize(&outside).unwrap());
        assert_eq!(rel, None);
        let file = read_session_file_inner(&state, &session, Some(&outside_str), rw).unwrap();
        assert_eq!(file.content.as_deref(), Some("top secret"));
        assert_eq!(file.rel_path, None);

        // Relative paths inside cwd still report rel_path.
        let (_, rel) = resolve_session_path(&state, &session, Some("src/main.rs"), rw).unwrap();
        assert_eq!(rel.as_deref(), Some("src/main.rs"));

        // `~/...` expands to the user's home directory.
        let home = blirp_core::paths::user_home().unwrap();
        let home_tmp = tempfile::tempdir_in(&home).unwrap();
        let home_file = home_tmp.path().join("tilde.txt");
        std::fs::write(&home_file, "from home").unwrap();
        let tmp_name = home_tmp.path().file_name().unwrap().to_string_lossy();
        for sep in ["/", "\\"] {
            let tilde = format!("~{sep}{tmp_name}{sep}tilde.txt");
            if sep == "\\" && !cfg!(windows) {
                continue;
            }
            let (p, _) = resolve_session_path(&state, &session, Some(&tilde), rw).unwrap();
            assert_eq!(p, dunce::canonicalize(&home_file).unwrap());
        }
        // A confined caller never expands `~`.
        let err = resolve_session_path(
            &state,
            &session,
            Some(&format!("~/{tmp_name}/tilde.txt")),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);

        // blirp's secret files stay off limits, existing or not.
        let data_dir = dir.path().join(".blirp");
        std::fs::write(data_dir.join("identity.key"), "key").unwrap();
        std::fs::create_dir_all(data_dir.join("secrets")).unwrap();
        std::fs::write(data_dir.join("secrets/provider.json"), "{}").unwrap();
        std::fs::create_dir_all(data_dir.join("tls")).unwrap();
        std::fs::write(data_dir.join("tls/cert.pem"), "pem").unwrap();
        for secret in [
            data_dir.join("runtime.json"),
            data_dir.join("identity.key"),
            data_dir.join("secrets"),
            data_dir.join("secrets/provider.json"),
            data_dir.join("secrets/missing.json"),
            data_dir.join("tls/cert.pem"),
        ] {
            let err =
                resolve_session_path(&state, &session, Some(&secret.display().to_string()), rw)
                    .unwrap_err();
            assert_eq!(err.status, StatusCode::FORBIDDEN, "{}", secret.display());
            assert_eq!(err.code, "path_in_data_dir");
        }
        let err = save_session_file_inner(
            &state,
            &session,
            &SaveSessionFileRequest {
                path: data_dir.join("runtime.json").display().to_string(),
                content: "hacked".into(),
            },
            rw,
        )
        .unwrap_err();
        assert_eq!(err.code, "path_in_data_dir");
        assert_eq!(
            std::fs::read_to_string(data_dir.join("runtime.json")).unwrap(),
            r#"{"token":"secret"}"#
        );
        // Other files of the data folder are fine for a local admin.
        std::fs::write(data_dir.join("notes.txt"), "plain").unwrap();
        resolve_session_path(
            &state,
            &session,
            Some(&data_dir.join("notes.txt").display().to_string()),
            rw,
        )
        .unwrap();

        // Saving outside the roots works for a local admin.
        save_session_file_inner(
            &state,
            &session,
            &SaveSessionFileRequest {
                path: outside_str.clone(),
                content: "edited".into(),
            },
            rw,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "edited");

        // Missing outside file -> 404.
        let missing = dir.path().join("missing.txt").display().to_string();
        let err = resolve_session_path(&state, &session, Some(&missing), rw).unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
        let err = resolve_session_path(&state, &session, Some(&missing), open).unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);

        // Opening: outside files are fine.
        let (p, _) = resolve_session_path(&state, &session, Some(&outside_str), open).unwrap();
        assert_eq!(p, dunce::canonicalize(&outside).unwrap());

        // NUL bytes are refused everywhere.
        for scope in [SessionPathScope::Confined, rw, open] {
            let err = resolve_session_path(&state, &session, Some("a\0b"), scope).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST);
        }

        // Network shares and devices are refused in every scope.
        #[cfg(windows)]
        for unc in [
            r"\\server\share\file.txt",
            "//server/share/file.txt",
            r"\\.\pipe\blirp",
            r"\\?\UNC\server\share\file.txt",
        ] {
            for scope in [SessionPathScope::Confined, rw, open] {
                let err = resolve_session_path(&state, &session, Some(unc), scope).unwrap_err();
                assert_eq!(err.status, StatusCode::FORBIDDEN, "{unc} {scope:?}");
                assert_eq!(err.code, "path_outside_root", "{unc} {scope:?}");
            }
        }
    }

    #[test]
    fn data_dir_confinement_scopes_exemptions_when_cwd_is_home_ancestor() {
        let (dir, state, mut session, _cwd, _extra_root) = test_state_and_session();
        // Simulate a session whose cwd is $HOME (an ancestor of ~/.blirp).
        session.cwd = dir.path().display().to_string();

        // Own session uploads dir -> allowed
        let own_upload_dir = state.paths.session_uploads_dir(&session.id).unwrap();
        std::fs::create_dir_all(&own_upload_dir).unwrap();
        let own_upload = own_upload_dir.join("ok.txt");
        std::fs::write(&own_upload, "mine").unwrap();
        let (resolved, _) = resolve_session_path(
            &state,
            &session,
            Some(&own_upload.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap();
        assert_eq!(resolved, dunce::canonicalize(&own_upload).unwrap());

        // Another session's uploads dir -> rejected with 403 path_in_data_dir
        let other_upload_dir = state.paths.session_uploads_dir("other-session-id").unwrap();
        std::fs::create_dir_all(&other_upload_dir).unwrap();
        let other_upload = other_upload_dir.join("secret.txt");
        std::fs::write(&other_upload, "not mine").unwrap();
        let err = resolve_session_path(
            &state,
            &session,
            Some(&other_upload.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_in_data_dir");

        // Another project's workspace dir -> rejected with 403 path_in_data_dir
        let other_ws_dir = state.paths.workspace_dir("other-project-id").unwrap();
        std::fs::create_dir_all(&other_ws_dir).unwrap();
        let other_ws = other_ws_dir.join("secret.txt");
        std::fs::write(&other_ws, "other project").unwrap();
        let err = resolve_session_path(
            &state,
            &session,
            Some(&other_ws.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_in_data_dir");

        // Own project's workspace dir (non-chat project) -> allowed
        let own_ws_dir = state.paths.workspace_dir(&session.project_id).unwrap();
        std::fs::create_dir_all(&own_ws_dir).unwrap();
        let own_ws = own_ws_dir.join("ok.txt");
        std::fs::write(&own_ws, "own project").unwrap();
        let (resolved, _) = resolve_session_path(
            &state,
            &session,
            Some(&own_ws.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap();
        assert_eq!(resolved, dunce::canonicalize(&own_ws).unwrap());

        // Another session's worktree -> rejected with 403 path_in_data_dir
        let other_wt_dir = state.paths.worktrees_dir().join("other-wt");
        std::fs::create_dir_all(&other_wt_dir).unwrap();
        let other_wt = other_wt_dir.join("secret.txt");
        std::fs::write(&other_wt, "other wt").unwrap();
        let err = resolve_session_path(
            &state,
            &session,
            Some(&other_wt.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_in_data_dir");

        // Session whose cwd IS its own worktree -> own worktree allowed, other worktree blocked
        let own_wt_dir = state.paths.worktrees_dir().join("own-wt");
        std::fs::create_dir_all(&own_wt_dir).unwrap();
        let own_wt_file = own_wt_dir.join("ok.txt");
        std::fs::write(&own_wt_file, "own wt").unwrap();
        session.cwd = own_wt_dir.display().to_string();
        let (resolved, _) = resolve_session_path(
            &state,
            &session,
            Some(&own_wt_file.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap();
        assert_eq!(resolved, dunce::canonicalize(&own_wt_file).unwrap());
        let err = resolve_session_path(
            &state,
            &session,
            Some(&other_wt.display().to_string()),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_in_data_dir");
    }

    #[test]
    fn session_file_read_save_roundtrip_and_rejections() {
        let (dir, state, session, cwd, _extra_root) = test_state_and_session();

        // Directory listing sorts dirs first
        let listing =
            read_session_file_inner(&state, &session, None, SessionPathScope::Confined).unwrap();
        assert_eq!(listing.kind, FileKind::Dir);
        assert_eq!(listing.content, None);
        assert_eq!(listing.entries.len(), 2);
        assert_eq!(listing.entries[0].name, "src");
        assert_eq!(listing.entries[0].kind, FileKind::Dir);
        assert_eq!(listing.entries[0].path, "src");
        assert_eq!(listing.entries[1].name, "README.md");
        assert_eq!(listing.entries[1].kind, FileKind::File);

        // File read + save roundtrip
        let file = read_session_file_inner(
            &state,
            &session,
            Some("src/main.rs"),
            SessionPathScope::Confined,
        )
        .unwrap();
        assert_eq!(file.kind, FileKind::File);
        assert_eq!(file.rel_path.as_deref(), Some("src/main.rs"));
        assert_eq!(file.content.as_deref(), Some("fn main() {}\n"));

        let saved = save_session_file_inner(
            &state,
            &session,
            &SaveSessionFileRequest {
                path: "src/main.rs".into(),
                content: "fn main() { println!(\"hi\"); }\n".into(),
            },
            SessionPathScope::Confined,
        )
        .unwrap();
        assert_eq!(saved.kind, FileKind::File);
        assert_eq!(saved.content, None);
        assert_eq!(saved.size, "fn main() { println!(\"hi\"); }\n".len() as i64);

        let reread = read_session_file_inner(
            &state,
            &session,
            Some("src/main.rs"),
            SessionPathScope::Confined,
        )
        .unwrap();
        assert_eq!(
            reread.content.as_deref(),
            Some("fn main() { println!(\"hi\"); }\n")
        );

        // Reject binary file on read
        let bin = cwd.join("data.bin");
        std::fs::write(&bin, [0u8, 1, 2, 3]).unwrap();
        let err = read_session_file_inner(
            &state,
            &session,
            Some("data.bin"),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(err.code, "binary_file");

        // Reject oversized file on read
        let big = cwd.join("big.txt");
        std::fs::write(
            &big,
            vec![b'a'; super::super::files::MAX_FILE_BYTES as usize + 1],
        )
        .unwrap();
        let err = read_session_file_inner(
            &state,
            &session,
            Some("big.txt"),
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(err.code, "file_too_large");

        // Reject NUL bytes on save
        let err = save_session_file_inner(
            &state,
            &session,
            &SaveSessionFileRequest {
                path: "src/main.rs".into(),
                content: "bad\0content".into(),
            },
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(err.code, "binary_file");

        // Reject oversized content on save
        let err = save_session_file_inner(
            &state,
            &session,
            &SaveSessionFileRequest {
                path: "src/main.rs".into(),
                content: "a".repeat(super::super::files::MAX_FILE_BYTES as usize + 1),
            },
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(err.code, "file_too_large");

        // Reject outside-root writes
        let outside = dir.path().join("outside.txt");
        let err = save_session_file_inner(
            &state,
            &session,
            &SaveSessionFileRequest {
                path: outside.display().to_string(),
                content: "hacked".into(),
            },
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_outside_root");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "top secret");

        // Reject writing to a directory
        let err = save_session_file_inner(
            &state,
            &session,
            &SaveSessionFileRequest {
                path: "src".into(),
                content: "nope".into(),
            },
            SessionPathScope::Confined,
        )
        .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn sanitize_suggestion_cleans_and_filters() {
        assert_eq!(
            sanitize_suggestion("  \"Run the test suite\"\nExtra line  "),
            Some("Run the test suite".into())
        );
        assert_eq!(
            sanitize_suggestion("- `Yes,   commit   these changes`"),
            Some("Yes, commit these changes".into())
        );
        assert_eq!(
            sanitize_suggestion("User: Switch to option B and add tests"),
            Some("Switch to option B and add tests".into())
        );
        assert_eq!(
            sanitize_suggestion("reply: \"Use the streaming parser\""),
            Some("Use the streaming parser".into())
        );
        assert_eq!(sanitize_suggestion("NONE"), None);
        assert_eq!(sanitize_suggestion("  none. "), None);
        assert_eq!(sanitize_suggestion("n/a"), None);
        assert_eq!(sanitize_suggestion("null"), None);
        assert_eq!(sanitize_suggestion("   "), None);
        assert_eq!(sanitize_suggestion("a"), None);
        assert_eq!(sanitize_suggestion(&"x".repeat(161)), None);
        assert_eq!(sanitize_suggestion(&"x".repeat(160)), Some("x".repeat(160)));
    }

    #[test]
    fn resolve_suggest_backend_uses_selected_session_model() {
        let (_dir, state, mut session, _cwd, _extra_root) = test_state_and_session();
        let mut config = Config::default();

        // CLI runtime session uses selected provider + model.
        session.engine_kind = EngineKind::Runtime;
        session.provider_id = Some("antigravity".into());
        session.model_id = Some("gemini-4-neon".into());
        assert_eq!(
            resolve_suggest_backend(&state.paths, &config, &session),
            Some(SuggestBackend::Runtime {
                provider_id: "antigravity".into(),
                model_id: Some("gemini-4-neon".into()),
            })
        );

        // Native API session uses selected provider + model when credentials exist.
        store_provider_secret(
            &state.paths,
            "deepseek",
            &ProviderSecretPayload {
                api_key: Some("sk-test-deepseek".into()),
                ..Default::default()
            },
        )
        .unwrap();
        session.engine_kind = EngineKind::Native;
        session.provider_id = Some("deepseek".into());
        session.model_id = Some("deepseek-reasoner".into());
        assert_eq!(
            resolve_suggest_backend(&state.paths, &config, &session),
            Some(SuggestBackend::Native {
                provider_id: "deepseek".into(),
                model_id: "deepseek-reasoner".into(),
                secret: Some("sk-test-deepseek".into()),
            })
        );

        // Disabled provider returns None.
        config.providers.insert(
            "deepseek".into(),
            blirp_core::config::ProviderConfig {
                enabled: false,
                ..Default::default()
            },
        );
        assert_eq!(
            resolve_suggest_backend(&state.paths, &config, &session),
            None
        );
    }

    #[test]
    fn build_suggest_user_prompt_includes_tail_and_files() {
        let long_user = format!("{}USER_TAIL_MARKER", "u".repeat(600));
        let long_assistant = format!("{}ASSISTANT_TAIL_MARKER", "a".repeat(2600));
        let files = vec![
            "crates/blirp/src/api/harness.rs".into(),
            "crates/blirp/src/main.rs".into(),
            "src/a.ts".into(),
            "src/b.ts".into(),
            "src/c.ts".into(),
            "src/d_should_not_appear.ts".into(),
        ];

        let prompt = build_suggest_user_prompt(&long_user, &long_assistant, &files, true);
        assert!(prompt.contains("USER_TAIL_MARKER"));
        assert!(prompt.contains("ASSISTANT_TAIL_MARKER"));
        assert!(prompt.contains("crates/blirp/src/api/harness.rs"));
        assert!(prompt.contains("src/c.ts"));
        assert!(!prompt.contains("src/d_should_not_appear.ts"));
        assert!(prompt.contains("recent_errors=true"));
        // Verify truncation happened (not the full 2600 + 600 chars).
        assert!(prompt.chars().count() < 3200);
    }
}
