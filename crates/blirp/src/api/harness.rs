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
//! - `POST /api/sessions/{id}/approvals/{request_id}`
//! - `GET /api/usage`
//! - `GET /api/attention`
//! - `GET /api/sessions/{id}/ws`

use super::{Admin, ApiError, ApiJson, ApiPath, ApiQuery, ApiResult, Control, Principal, blocking};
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
    GitCommitRequest, GitCommitResponse, GitCreatePrRequest, GitStageRequest, HarnessClientMessage,
    HarnessEvent, HarnessServerMessage, MentionItem, OAuthStartResponse, ProviderAuthSource,
    ProviderInfo, ProviderKind, ProvidersOverview, RecordStatus, RevertCheckpointRequest,
    RewindRequest, SaveHooksRequest, SequencedHarnessEvent, SessionHooksOverview, SessionStatus,
    SetProviderSecret, UsageSummary,
};
use blirp_core::secrets::{
    ProviderSecretPayload, SecretError, clear_provider_secret, read_provider_secret,
    resolve_provider_secret, store_provider_secret,
};
use blirp_core::store::{RecordFilter, SessionFilter};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
        .route("/api/sessions/{id}/git/stage", post(session_git_stage))
        .route("/api/sessions/{id}/git/commit", post(session_git_commit))
        .route(
            "/api/sessions/{id}/git/pr",
            get(session_git_pr).post(session_git_create_pr),
        )
        .route("/api/sessions/{id}/mentions", get(session_mentions))
        .route("/api/sessions/{id}/commands", get(session_commands))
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
        display_name: id,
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
        display_name: id,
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
    let blirp_home = s.paths.home().to_path_buf();
    let commands: Vec<CustomCommandItem> = blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let cwd = PathBuf::from(&session.cwd);
        Ok(blirp_agent::skills::discover_custom_commands_in(
            &cwd,
            Some(&blirp_home),
        ))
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

async fn usage_summary(State(s): State<SharedState>) -> ApiResult<Json<UsageSummary>> {
    let store = s.store.clone();
    let ((today_usd, week_usd, total_usd, sessions_today), providers) = blocking(move || {
        let now = blirp_core::now_ms();
        Ok((
            store.spend_summary(now)?,
            store.provider_usage_summary(now)?,
        ))
    })
    .await?;
    let quotas = s.harness.usage_quotas().await;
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
                            let _ = send_error(&mut socket, &e).await;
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
                let _ = send_error(&mut socket, &e).await;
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
                                let _ = send_error(&mut socket, &e).await;
                                break WsEnd::Client;
                            }
                        }
                    }
                    Err(RecvError::Closed) => {
                        let store = s.store.clone();
                        let sid = id.clone();
                        let status = tokio::task::spawn_blocking(move || {
                            store
                                .get_session(&sid)
                                .ok()
                                .flatten()
                                .map_or(SessionStatus::Completed, |sess| sess.status)
                        })
                        .await
                        .unwrap_or(SessionStatus::Completed);
                        let _ = send_msg(&mut socket, &HarnessServerMessage::Exit { status }).await;
                        break WsEnd::Exited;
                    }
                }
            }
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(_))) if !control => {}
                Some(Ok(Message::Text(text))) => {
                    match serde_json::from_str::<HarnessClientMessage>(&text) {
                        Ok(client_msg) => {
                            if let Err(e) = s.harness.handle_client_message(&id, client_msg).await
                                && !send_error(&mut socket, &e).await
                            {
                                break WsEnd::Client;
                            }
                        }
                        Err(e) => {
                            let err_msg = HarnessServerMessage::Event {
                                entry: SequencedHarnessEvent {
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

async fn send_error(socket: &mut WebSocket, err: &AgentError) -> bool {
    let msg = HarnessServerMessage::Event {
        entry: SequencedHarnessEvent {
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
