//! Scheduled automations CRUD, manual trigger, run history, and public HMAC webhook.

use super::{Admin, ApiError, ApiJson, ApiPath, ApiQuery, ApiResult, Control, blocking};
use crate::automations::{
    check_webhook_trigger_rate_limit, delete_webhook_secret, is_webhook_ip_rate_limited,
    next_run_after, read_webhook_secret, record_webhook_ip_failure, rotate_webhook_secret,
    trigger_automation, validate_automation_id, validate_permission_mode, verify_webhook_signature,
};
use crate::state::SharedState;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use blirp_core::model::{
    Automation, AutomationRun, CreateAutomation, PatchAutomation, PermissionMode,
    RotateWebhookSecretResponse, TriggerAutomationResponse,
};
use serde::Deserialize;
use std::net::SocketAddr;

const WEBHOOK_MAX_BODY: usize = 64 * 1024;
const SIGNATURE_HEADER: &str = "x-blirp-signature-256";
const MAX_AUTOMATION_NAME_LEN: usize = 200;
const MAX_AUTOMATION_PROMPT_LEN: usize = 32 * 1024;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/automations", get(list).post(create))
        .route(
            "/api/automations/{id}",
            get(detail).patch(patch).delete(remove),
        )
        .route("/api/automations/{id}/runs", get(runs))
        .route("/api/automations/{id}/run", post(run_now))
        .route("/api/automations/{id}/webhook-secret", post(rotate_secret))
}

/// Public HMAC-authenticated webhook receiver. Mounted OUTSIDE `require_auth`
/// on `Listener::Local` and `Listener::Portal` ONLY (never on `Listener::Proxy`).
pub fn public_webhook_routes() -> Router<SharedState> {
    Router::new()
        .route("/api/automations/{id}/webhook", post(webhook))
        .layer(DefaultBodyLimit::max(WEBHOOK_MAX_BODY))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    project: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunsQuery {
    limit: Option<i64>,
}

async fn list(
    State(state): State<SharedState>,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> ApiResult<Json<Vec<Automation>>> {
    let store = state.store.clone();
    let rows = blocking(move || Ok(store.list_automations(q.project.as_deref())?)).await?;
    Ok(Json(rows))
}

async fn detail(
    State(state): State<SharedState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<Automation>> {
    validate_automation_id(&id)?;
    let store = state.store.clone();
    let row = blocking(move || {
        store
            .get_automation(&id)?
            .ok_or_else(|| ApiError::not_found("automation"))
    })
    .await?;
    Ok(Json(row))
}

async fn create(
    State(state): State<SharedState>,
    _control: Control,
    ApiJson(req): ApiJson<CreateAutomation>,
) -> ApiResult<(StatusCode, Json<Automation>)> {
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("automation name cannot be empty"));
    }
    if name.len() > MAX_AUTOMATION_NAME_LEN {
        return Err(ApiError::bad_request(
            "automation name cannot exceed 200 bytes",
        ));
    }
    if req.prompt.len() > MAX_AUTOMATION_PROMPT_LEN {
        return Err(ApiError::bad_request(
            "automation prompt cannot exceed 32 KiB",
        ));
    }
    let prompt = req.prompt.trim().to_string();
    if prompt.is_empty() {
        return Err(ApiError::bad_request("automation prompt cannot be empty"));
    }
    let schedule = req.schedule.trim().to_string();
    let now = blirp_core::now_ms();
    let next = next_run_after(&schedule, now).map_err(ApiError::bad_request)?;
    let permission_mode =
        validate_permission_mode(req.permission_mode.unwrap_or(PermissionMode::AutoEdit))?;
    let enabled = req.enabled.unwrap_or(true);

    let automation = Automation {
        id: blirp_core::new_id(),
        project_id: req.project_id,
        name,
        prompt,
        schedule,
        provider_id: req.provider_id.filter(|s| !s.trim().is_empty()),
        model_id: req.model_id.filter(|s| !s.trim().is_empty()),
        permission_mode,
        worktree: req.worktree.unwrap_or(true),
        enabled,
        webhook_enabled: req.webhook_enabled.unwrap_or(false),
        last_run_at: None,
        next_run_at: enabled.then_some(next),
        created_at: now,
        updated_at: now,
    };

    let store = state.store.clone();
    let out = automation.clone();
    blocking(move || {
        if store.get_project(&automation.project_id)?.is_none() {
            return Err(ApiError::not_found("project"));
        }
        store.insert_automation(&automation)?;
        Ok(())
    })
    .await?;
    Ok((StatusCode::CREATED, Json(out)))
}

async fn patch(
    State(state): State<SharedState>,
    _control: Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(req): ApiJson<PatchAutomation>,
) -> ApiResult<Json<Automation>> {
    validate_automation_id(&id)?;
    let store = state.store.clone();
    let updated = blocking(move || {
        let mut auto = store
            .get_automation(&id)?
            .ok_or_else(|| ApiError::not_found("automation"))?;
        let mut schedule_or_enabled_changed = false;

        if let Some(name) = req.name {
            let trimmed = name.trim().to_string();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("automation name cannot be empty"));
            }
            if trimmed.len() > MAX_AUTOMATION_NAME_LEN {
                return Err(ApiError::bad_request(
                    "automation name cannot exceed 200 bytes",
                ));
            }
            auto.name = trimmed;
        }
        if let Some(prompt) = req.prompt {
            if prompt.len() > MAX_AUTOMATION_PROMPT_LEN {
                return Err(ApiError::bad_request(
                    "automation prompt cannot exceed 32 KiB",
                ));
            }
            let trimmed = prompt.trim().to_string();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("automation prompt cannot be empty"));
            }
            auto.prompt = trimmed;
        }
        if let Some(schedule) = req.schedule {
            let trimmed = schedule.trim().to_string();
            next_run_after(&trimmed, blirp_core::now_ms()).map_err(ApiError::bad_request)?;
            auto.schedule = trimmed;
            schedule_or_enabled_changed = true;
        }
        if let Some(provider_id) = req.provider_id {
            auto.provider_id = provider_id.filter(|s| !s.trim().is_empty());
        }
        if let Some(model_id) = req.model_id {
            auto.model_id = model_id.filter(|s| !s.trim().is_empty());
        }
        if let Some(mode) = req.permission_mode {
            auto.permission_mode = validate_permission_mode(mode)?;
        }
        if let Some(worktree) = req.worktree {
            auto.worktree = worktree;
        }
        if let Some(enabled) = req.enabled {
            if auto.enabled != enabled {
                schedule_or_enabled_changed = true;
            }
            auto.enabled = enabled;
        }
        if let Some(webhook_enabled) = req.webhook_enabled {
            auto.webhook_enabled = webhook_enabled;
        }

        let now = blirp_core::now_ms();
        if schedule_or_enabled_changed {
            auto.next_run_at = if auto.enabled {
                Some(next_run_after(&auto.schedule, now).map_err(ApiError::bad_request)?)
            } else {
                None
            };
        }
        auto.updated_at = now;
        store.update_automation(&auto)?;
        Ok(auto)
    })
    .await?;
    Ok(Json(updated))
}

async fn remove(
    State(state): State<SharedState>,
    _control: Control,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<StatusCode> {
    validate_automation_id(&id)?;
    let store = state.store.clone();
    let paths = state.paths.clone();
    let id_clone = id.clone();
    let deleted = blocking(move || {
        let ok = store.delete_automation(&id_clone)?;
        if ok {
            delete_webhook_secret(&paths, &id_clone);
        }
        Ok(ok)
    })
    .await?;
    if !deleted {
        return Err(ApiError::not_found("automation"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn runs(
    State(state): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<RunsQuery>,
) -> ApiResult<Json<Vec<AutomationRun>>> {
    validate_automation_id(&id)?;
    let limit = q.limit.unwrap_or(25).clamp(1, 100);
    let store = state.store.clone();
    let list = blocking(move || {
        if store.get_automation(&id)?.is_none() {
            return Err(ApiError::not_found("automation"));
        }
        // Reconcile any stale running entries before returning history.
        let _ = store.has_running_automation_run(&id)?;
        Ok(store.list_automation_runs(&id, limit)?)
    })
    .await?;
    Ok(Json(list))
}

async fn run_now(
    State(state): State<SharedState>,
    _control: Control,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<TriggerAutomationResponse>> {
    validate_automation_id(&id)?;
    let store = state.store.clone();
    let auto = blocking(move || {
        store
            .get_automation(&id)?
            .ok_or_else(|| ApiError::not_found("automation"))
    })
    .await?;
    let resp = trigger_automation(&state, &auto, "manual", None).await?;
    Ok(Json(resp))
}

async fn rotate_secret(
    State(state): State<SharedState>,
    _admin: Admin,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<RotateWebhookSecretResponse>> {
    validate_automation_id(&id)?;
    let store = state.store.clone();
    let paths = state.paths.clone();
    let id_clone = id.clone();
    let secret = blocking(move || {
        let mut auto = store
            .get_automation(&id_clone)?
            .ok_or_else(|| ApiError::not_found("automation"))?;
        let secret = rotate_webhook_secret(&paths, &id_clone)?;
        auto.webhook_enabled = true;
        auto.updated_at = blirp_core::now_ms();
        store.update_automation(&auto)?;
        Ok(secret)
    })
    .await?;

    Ok(Json(RotateWebhookSecretResponse {
        webhook_path: format!("/api/automations/{id}/webhook"),
        automation_id: id,
        secret,
    }))
}

async fn webhook(
    State(state): State<SharedState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ApiPath(id): ApiPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<TriggerAutomationResponse>)> {
    let ip = connect_info
        .map(|Extension(ConnectInfo(addr))| addr.ip().to_string())
        .unwrap_or_else(|| "local".to_string());

    if is_webhook_ip_rate_limited(&ip) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many webhook requests; try again shortly",
        ));
    }

    if validate_automation_id(&id).is_err() {
        record_webhook_ip_failure(&ip);
        return Err(ApiError::not_found("automation"));
    }

    let store = state.store.clone();
    let paths = state.paths.clone();
    let id_clone = id.clone();
    let loaded = blocking(move || {
        let Some(auto) = store.get_automation(&id_clone)? else {
            return Ok(None);
        };
        if !auto.enabled || !auto.webhook_enabled {
            return Ok(None);
        }
        let Some(secret) = read_webhook_secret(&paths, &id_clone)? else {
            return Ok(None);
        };
        Ok(Some((auto, secret)))
    })
    .await?;

    let Some((auto, secret)) = loaded else {
        record_webhook_ip_failure(&ip);
        return Err(ApiError::not_found("automation"));
    };

    let sig_header = headers
        .get(SIGNATURE_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !verify_webhook_signature(&secret, &body, sig_header) {
        record_webhook_ip_failure(&ip);
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_signature",
            "missing or invalid X-Blirp-Signature-256 header",
        ));
    }

    if !check_webhook_trigger_rate_limit(&id) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many webhook requests; try again shortly",
        ));
    }

    let payload = if body.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&body).into_owned())
    };
    let resp = trigger_automation(&state, &auto, "webhook", payload.as_deref()).await?;
    Ok((StatusCode::ACCEPTED, Json(resp)))
}
