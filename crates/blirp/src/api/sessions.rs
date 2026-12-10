//! Sessions: list, launch, detail, events, stop, resume, rename, move.

use super::{ApiError, ApiJson, ApiPath, ApiQuery, ApiResult, Control, blocking};
use crate::state::SharedState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use blirp_agent::AgentError;
use blirp_core::model::{
    ArchiveWorktreeRequest, EngineKind, EventsPage, HarnessClientMessage, LaunchSession,
    MoveSession, PatchSession, PromptQueueMode, PrunedWorktree, RemoveWorktree, ServerEvent,
    Session, SessionDetail, SessionStatus, SessionsPage, WorktreeInfo,
};
use blirp_core::store::SessionFilter;
use serde::Deserialize;

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/sessions", get(list).post(launch))
        .route(
            "/api/sessions/{id}",
            get(detail).patch(patch).delete(remove),
        )
        .route("/api/sessions/{id}/events", get(events))
        .route("/api/sessions/{id}/prompt", post(send_prompt))
        .route("/api/sessions/{id}/stop", post(stop))
        .route("/api/sessions/{id}/resume", post(resume))
        .route("/api/sessions/{id}/worktree/remove", post(remove_worktree))
        .route(
            "/api/sessions/{id}/worktree/archive",
            post(archive_worktree),
        )
        .route(
            "/api/sessions/{id}/worktree/run/{script}",
            post(run_worktree_script),
        )
        .route("/api/sessions/{id}/move", post(move_session))
        .route("/api/worktrees", get(worktrees))
        .route("/api/worktrees/prune", post(prune_worktrees))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    project: Option<String>,
    status: Option<SessionStatus>,
    agent: Option<String>,
    machine: Option<String>,
    q: Option<String>,
    /// Only the subagent children of this session.
    parent: Option<String>,
    /// Include subagent children in an unfiltered list (default false).
    include_children: Option<bool>,
    cursor: Option<String>,
    limit: Option<i64>,
}

async fn list(
    State(s): State<SharedState>,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> ApiResult<Json<SessionsPage>> {
    let store = s.store.clone();
    let (online, offline): (Vec<_>, Vec<_>) = s
        .sync
        .presence(&s.machine.id)
        .into_values()
        .partition(|p| p.online);
    let f = SessionFilter {
        project_id: q.project,
        status: q.status,
        agent: q.agent,
        machine_id: q.machine,
        q: q.q,
        hide_children: q.parent.is_none() && !q.include_children.unwrap_or(false),
        parent: q.parent,
        cursor: q.cursor,
        limit: q.limit.unwrap_or(50),
        local_machine: Some(s.machine.id.clone()),
        online: online.into_iter().map(|p| p.machine_id).collect(),
        offline: offline.into_iter().map(|p| p.machine_id).collect(),
    };
    Ok(Json(blocking(move || Ok(store.list_sessions(&f)?)).await?))
}

async fn launch(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiJson(mut body): ApiJson<LaunchSession>,
) -> ApiResult<Response> {
    // A launch can wait for a summary (up to 90 s with `continue_from`);
    // run it as its own task, so a client that goes away meanwhile (a
    // closed tab, a dropped forward) cannot stop it halfway.
    tokio::spawn(async move {
        if let Some(src) = body.continue_from.clone()
            && body.machine.is_none()
        {
            let source_machine = remote_machine(&s, &src).await?;
            let online = source_machine
                .as_ref()
                .and_then(|m| s.sync.presence(&s.machine.id).get(m).map(|p| p.online));
            body.machine = continuation_machine(&body, source_machine.as_deref(), online);
        }
        if let Some(m) = body.machine.clone()
            && m != s.machine.id
        {
            return launch_remote(&s, &m, &principal, &body).await;
        }
        let session = crate::sessions::launch(&s, body).await?;
        Ok(axum::response::IntoResponse::into_response((
            StatusCode::CREATED,
            Json(session),
        )))
    })
    .await
    .map_err(|e| ApiError::internal("launch task", e))?
}

/// Forward a launch to machine `m`. A handoff from a session of this
/// machine gets its summary refreshed here first (only this machine can
/// distill it) and pushed toward the target, which renders the pack.
async fn launch_remote(
    s: &SharedState,
    m: &str,
    principal: &crate::api::Principal,
    body: &LaunchSession,
) -> ApiResult<Response> {
    let _handoff = match &body.continue_from {
        Some(src) => crate::memory::handoff::before_forward(s, src).await?.0,
        None => None,
    };
    crate::sync::launch_remote(s, m, principal, body).await
}

/// The machine a `continue_from` launch without a folder or target goes to:
/// the source session's, so it starts where that session's folder is.
/// `None` keeps it here: a target is given, the source is local or unknown,
/// or its machine is known to be offline (a local folder of the project may
/// still work).
fn continuation_machine(
    body: &LaunchSession,
    source_machine: Option<&str>,
    online: Option<bool>,
) -> Option<String> {
    if body.continue_from.is_none()
        || body.machine.is_some()
        || body.cwd.is_some()
        || body.project_id.is_some()
        || online == Some(false)
    {
        return None;
    }
    source_machine.map(str::to_string)
}

/// The machine a session runs on when that is not this one.
pub(super) async fn remote_machine(s: &SharedState, id: &str) -> ApiResult<Option<String>> {
    if s.terminals.get(id).is_some() || s.harness.get_live(id).is_some() {
        return Ok(None);
    }
    crate::sync::remote_machine_of(s, id).await
}

async fn detail(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Json<SessionDetail>> {
    let store = s.store.clone();
    blocking(move || {
        let session = store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        let children_count = store.children_count(&id)?;
        Ok(SessionDetail {
            session,
            children_count,
        })
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsQuery {
    after: Option<i64>,
    limit: Option<i64>,
    tail: Option<i64>,
}

async fn events(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<EventsQuery>,
) -> ApiResult<Json<EventsPage>> {
    let store = s.store.clone();
    blocking(move || {
        store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?;
        if let Some(tail) = q.tail {
            let items = store.recent_events(&id, tail.clamp(1, 500))?;
            return Ok(EventsPage {
                items,
                next_after: None,
            });
        }
        let (items, next_after) =
            store.events_page(&id, q.after.unwrap_or(-1), q.limit.unwrap_or(200))?;
        Ok(EventsPage { items, next_after })
    })
    .await
    .map(Json)
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct SendPromptBody {
    prompt: String,
    #[serde(default)]
    attachments: Vec<String>,
}

fn format_pty_prompt(prompt: &str, bracketed_paste: bool) -> Result<Vec<u8>, ApiError> {
    // Strip ESC bytes so prompts cannot break out of bracketed paste (`\x1b[201~`)
    // or inject raw terminal escape sequences into the PTY.
    let sanitized = prompt.replace('\x1b', "");
    let is_multiline = sanitized.contains('\n') || sanitized.contains('\r');
    if is_multiline && !bracketed_paste {
        return Err(ApiError::bad_request(
            "multi-line prompts require bracketed paste mode on PTY sessions",
        ));
    }
    let mut bytes = Vec::with_capacity(sanitized.len() + 16);
    if bracketed_paste {
        bytes.extend_from_slice(b"\x1b[200~");
        bytes.extend_from_slice(sanitized.replace("\r\n", "\n").as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");
    } else {
        bytes.extend_from_slice(sanitized.as_bytes());
    }
    Ok(bytes)
}

async fn send_prompt(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<SendPromptBody>,
) -> ApiResult<Response> {
    if body.prompt.trim().is_empty() && body.attachments.is_empty() {
        return Err(ApiError::bad_request("prompt must not be empty"));
    }
    if let Some(m) = remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/prompt");
        let payload =
            serde_json::to_vec(&body).map_err(|e| ApiError::internal("encoding prompt", e))?;
        return crate::sync::forward(
            &s,
            &m,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }

    let store = s.store.clone();
    let sid = id.clone();
    let session = blocking(move || {
        store
            .get_session(&sid)?
            .ok_or_else(|| ApiError::not_found("session"))
    })
    .await?;

    if session.engine_kind != EngineKind::Pty {
        if !session.status.is_live() && session.status != SessionStatus::Detached {
            return Err(ApiError::conflict(
                "not_running",
                "session is not running; resume it first",
            ));
        }
        s.harness
            .handle_client_message(
                &id,
                HarnessClientMessage::SendPrompt {
                    text: body.prompt,
                    attachments: body.attachments,
                    mode: PromptQueueMode::Queue,
                },
            )
            .await
            .map_err(|e| match e {
                AgentError::SessionNotFound(_) => ApiError::not_found("session"),
                AgentError::Invalid(m) => ApiError::bad_request(m),
                AgentError::Store(se) => ApiError::from(se),
                other => ApiError::internal("sending prompt", other),
            })?;
        return Ok(axum::response::IntoResponse::into_response((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true })),
        )));
    }

    if !body.attachments.is_empty() {
        return Err(ApiError::bad_request(
            "attachments are not supported for PTY sessions",
        ));
    }
    let term_opt = s.terminals.get(&id);
    if session.status == SessionStatus::Waiting
        && !term_opt.as_ref().is_some_and(|t| t.is_notify_waiting())
    {
        return Err(ApiError::conflict(
            "awaiting_approval",
            "session is waiting for approval; resolve it in the UI or terminal",
        ));
    }
    if !session.status.is_live() {
        return Err(ApiError::conflict(
            "not_running",
            "session is not running; resume it first",
        ));
    }
    let Some(term) = term_opt else {
        return Err(ApiError::conflict(
            "not_running",
            "session terminal is not running; resume it first",
        ));
    };
    if session.status == SessionStatus::Waiting && term.is_notify_waiting() {
        term.disarm_notify_wait();
    }
    let bytes = format_pty_prompt(&body.prompt, term.bracketed_paste())?;
    term.write(bytes);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    term.write(b"\r".to_vec());
    Ok(axum::response::IntoResponse::into_response((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "accepted": true })),
    )))
}

async fn stop(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    Control(principal): Control,
) -> ApiResult<Response> {
    if let Some(m) = remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/stop");
        return crate::sync::forward(&s, &m, &principal, axum::http::Method::POST, &path, None)
            .await;
    }
    crate::sessions::stop(&s, &id)?;
    Ok(axum::response::IntoResponse::into_response(
        StatusCode::ACCEPTED,
    ))
}

async fn resume(
    State(s): State<SharedState>,
    ApiPath(id): ApiPath<String>,
    Control(principal): Control,
) -> ApiResult<Response> {
    if let Some(m) = remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}/resume");
        return crate::sync::forward(&s, &m, &principal, axum::http::Method::POST, &path, None)
            .await;
    }
    let session = crate::sessions::resume(&s, &id).await?;
    Ok(axum::response::IntoResponse::into_response(Json(session)))
}

/// `GET /api/worktrees`: this machine's session worktrees and their state
/// (`blirp worktrees list`).
async fn worktrees(State(s): State<SharedState>) -> ApiResult<Json<Vec<WorktreeInfo>>> {
    let (store, paths) = (s.store.clone(), s.paths.clone());
    let trusted = s.config().harness.trusted_worktree_projects;
    let list =
        blocking(move || Ok(crate::worktrees::list_with_trust(&store, &paths, &trusted)?)).await?;
    Ok(Json(list))
}

/// `POST /api/worktrees/prune`: remove the worktrees of ended sessions
/// without changes (`blirp worktrees prune`).
async fn prune_worktrees(
    State(s): State<SharedState>,
    _: Control,
) -> ApiResult<Json<Vec<PrunedWorktree>>> {
    let st = s.clone();
    let out = blocking(move || crate::worktrees::prune(&st)).await?;
    Ok(Json(out))
}

async fn remove_worktree(
    State(s): State<SharedState>,
    _: Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<RemoveWorktree>,
) -> ApiResult<Json<Session>> {
    let force = body.force.unwrap_or(false);
    let st = s.clone();
    let session = blocking(move || crate::sessions::remove_worktree(&st, &id, force)).await?;
    Ok(Json(session))
}

/// RFC 3986 path-segment percent encoder (keeps unreserved ASCII bytes).
fn percent_encode_path_segment(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

async fn archive_worktree(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let req: ArchiveWorktreeRequest = if body.is_empty() {
        ArchiveWorktreeRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("invalid JSON body: {e}")))?
    };
    if let Some(m) = remote_machine(&s, &id).await? {
        let encoded_id = percent_encode_path_segment(&id);
        let path = format!("/api/sessions/{encoded_id}/worktree/archive");
        let payload = serde_json::to_vec(&req)
            .map_err(|e| ApiError::internal("encoding archive request", e))?;
        return crate::sync::forward(
            &s,
            &m,
            &principal,
            axum::http::Method::POST,
            &path,
            Some(payload),
        )
        .await;
    }
    let resp = crate::worktrees::archive_worktree(&s, &id, req.force).await?;
    Ok(axum::response::IntoResponse::into_response(Json(resp)))
}

async fn run_worktree_script(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath((id, script)): ApiPath<(String, String)>,
) -> ApiResult<Response> {
    if let Some(m) = remote_machine(&s, &id).await? {
        let encoded_id = percent_encode_path_segment(&id);
        let encoded_script = percent_encode_path_segment(&script);
        let path = format!("/api/sessions/{encoded_id}/worktree/run/{encoded_script}");
        return crate::sync::forward(&s, &m, &principal, axum::http::Method::POST, &path, None)
            .await;
    }
    let out = crate::worktrees::run_worktree_script(&s, &id, &script).await?;
    Ok(axum::response::IntoResponse::into_response(Json(out)))
}

/// DELETE /api/sessions/:id: a session that is not running, with its
/// events and subagent sessions (replicated as a delete, §5).
async fn remove(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<Response> {
    // A session belongs to its machine (§10): only that machine deletes it.
    if let Some(m) = remote_machine(&s, &id).await? {
        let path = format!("/api/sessions/{id}");
        let resp =
            crate::sync::forward(&s, &m, &principal, axum::http::Method::DELETE, &path, None)
                .await?;
        if resp.status().is_success() {
            // Gone here now, not once the owner's delete replicates; the
            // tombstone keeps rows still in flight from bringing it back. A
            // local failure is not the caller's: the owner deleted it and
            // replication removes it here too.
            let (store, sid) = (s.store.clone(), id.clone());
            match blocking(move || {
                store.apply_remote(&blirp_core::store::Change::DeleteSession { id: sid })?;
                Ok(())
            })
            .await
            {
                Ok(()) => s.emit(ServerEvent::SessionDeleted { session_id: id }),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e.message, "removing the remotely deleted session failed");
                }
            }
        }
        return Ok(resp);
    }
    if s.terminals.get(&id).is_some() || s.harness.get_live(&id).is_some() {
        return Err(ApiError::conflict(
            "session_live",
            "the session is running; stop it first",
        ));
    }
    let (store, paths, sid) = (s.store.clone(), s.paths.clone(), id.clone());
    blocking(move || {
        store.delete_session(&sid).map_err(|e| match e {
            blirp_core::store::StoreError::Conflict(m) => ApiError::conflict("session_live", m),
            other => other.into(),
        })?;
        // Launch files (memory, handoff) of this machine's launch.
        let dir = paths
            .launch_dir(&sid)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        if let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(session = %sid, error = %e, "removing launch files failed");
        }
        crate::uploads::remove_session(&paths, &sid);
        Ok(())
    })
    .await?;
    s.emit(ServerEvent::SessionDeleted { session_id: id });
    Ok(axum::response::IntoResponse::into_response(
        StatusCode::NO_CONTENT,
    ))
}

/// A rename or move of a session launched from here on another machine goes
/// to that machine, and its answer updates the copy here. Its row may not
/// have reached the hub yet: the hub would reject the change made here (§10
/// ownership, no row to change yet), and this machine's own pending write
/// would then hold back its pulls of the owner's rows for that session.
/// Sessions that came through replication are changed here as before, also
/// while their machine is offline. None: not launched from here.
async fn forward_to_launch_machine(
    s: &SharedState,
    id: &str,
    principal: &super::Principal,
    method: axum::http::Method,
    path: &str,
    body: Vec<u8>,
    apply: impl FnOnce(&mut Session, Session) + Send + 'static,
) -> ApiResult<Option<(Response, Option<(Session, Session)>)>> {
    let Some(m) = s.sync.remote_of(id) else {
        return Ok(None);
    };
    let resp = crate::sync::forward(s, &m, principal, method, path, Some(body)).await?;
    if !resp.status().is_success() {
        return Ok(Some((resp, None)));
    }
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, 16 << 20)
        .await
        .map_err(|e| ApiError::internal("reading proxied response", e))?;
    let owner: Session = serde_json::from_slice(&bytes)
        .map_err(|e| ApiError::internal("remote machine answered an unexpected body", e))?;
    let (store, sid) = (s.store.clone(), id.to_string());
    let updated =
        blocking(move || Ok(store.update_remote_copy(&sid, |c| apply(c, owner))?)).await?;
    if let Some((_, after)) = &updated {
        s.emit(ServerEvent::SessionUpdated {
            session: after.clone(),
        });
    }
    let resp = Response::from_parts(parts, axum::body::Body::from(bytes));
    Ok(Some((resp, updated)))
}

async fn patch(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<PatchSession>,
) -> ApiResult<Response> {
    let title = body
        .title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if title.as_ref().is_some_and(|t| t.chars().count() > 300) {
        return Err(ApiError::bad_request(
            "title must be at most 300 characters",
        ));
    }
    let json = serde_json::to_vec(&PatchSession {
        title: title.clone(),
    })
    .map_err(|e| ApiError::internal("encoding the rename", e))?;
    let path = format!("/api/sessions/{id}");
    let forwarded = forward_to_launch_machine(
        &s,
        &id,
        &principal,
        axum::http::Method::PATCH,
        &path,
        json,
        |c, owner| {
            c.title = owner.title;
            c.title_updated_at = owner.title_updated_at;
        },
    )
    .await?;
    if let Some((resp, _)) = forwarded {
        return Ok(resp);
    }
    let store = s.store.clone();
    let session = blocking(move || Ok(store.modify_session(&id, |s| s.title = title)?)).await?;
    s.emit(ServerEvent::SessionUpdated {
        session: session.clone(),
    });
    Ok(axum::response::IntoResponse::into_response(Json(session)))
}

/// POST /api/sessions/:id/move: file a session (any machine's: another
/// machine may re-point a session's project, §10) in another project, or
/// in Chats with `project_id: null`.
async fn move_session(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiJson(body): ApiJson<MoveSession>,
) -> ApiResult<Response> {
    let json = serde_json::to_vec(&body).map_err(|e| ApiError::internal("encoding the move", e))?;
    let path = format!("/api/sessions/{id}/move");
    let forwarded = forward_to_launch_machine(
        &s,
        &id,
        &principal,
        axum::http::Method::POST,
        &path,
        json,
        |c, owner| {
            c.project_id = owner.project_id;
            c.project_updated_at = owner.project_updated_at;
        },
    )
    .await?;
    if let Some((resp, updated)) = forwarded {
        if let Some((before, after)) = updated {
            for project_id in [before.project_id, after.project_id] {
                s.emit(ServerEvent::ProjectUpdated { project_id });
            }
        }
        return Ok(resp);
    }
    let st = s.clone();
    let (session, from) = blocking(move || {
        let from = st
            .store
            .get_session(&id)?
            .ok_or_else(|| ApiError::not_found("session"))?
            .project_id;
        let session = st.store.move_session(
            &id,
            body.project_id.as_deref(),
            &st.machine.id,
            &st.machine.name,
        )?;
        Ok((session, from))
    })
    .await?;
    s.emit(ServerEvent::SessionUpdated {
        session: session.clone(),
    });
    for project_id in [from, session.project_id.clone()] {
        s.emit(ServerEvent::ProjectUpdated { project_id });
    }
    Ok(axum::response::IntoResponse::into_response(Json(session)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cont() -> LaunchSession {
        LaunchSession {
            continue_from: Some("s".into()),
            agent: "claude".into(),
            ..Default::default()
        }
    }

    #[test]
    fn continuation_machine_follows_the_source() {
        let hub = Some("hub".to_string());
        assert_eq!(continuation_machine(&cont(), Some("hub"), Some(true)), hub);
        assert_eq!(continuation_machine(&cont(), Some("hub"), None), hub);
        assert_eq!(
            continuation_machine(&cont(), Some("hub"), Some(false)),
            None
        );
        assert_eq!(continuation_machine(&cont(), None, None), None);

        let with_cwd = LaunchSession {
            cwd: Some("/x".into()),
            ..cont()
        };
        assert_eq!(
            continuation_machine(&with_cwd, Some("hub"), Some(true)),
            None
        );
        let with_project = LaunchSession {
            project_id: Some("p".into()),
            ..cont()
        };
        assert_eq!(
            continuation_machine(&with_project, Some("hub"), Some(true)),
            None
        );
        let with_machine = LaunchSession {
            machine: Some("pc".into()),
            ..cont()
        };
        assert_eq!(
            continuation_machine(&with_machine, Some("hub"), Some(true)),
            None
        );
        let plain = LaunchSession {
            continue_from: None,
            ..cont()
        };
        assert_eq!(continuation_machine(&plain, Some("hub"), Some(true)), None);
    }

    fn test_state_with_session(
        session_id: &str,
        engine_kind: EngineKind,
        status: SessionStatus,
    ) -> (tempfile::TempDir, SharedState) {
        use blirp_core::config::Config;
        use blirp_core::model::{Machine, MachineRole, SessionOrigin};
        use blirp_core::paths::Paths;
        use blirp_core::store::Store;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().join(".blirp"));
        paths.ensure_dirs().unwrap();
        let store = Arc::new(Store::open(&paths.db_file()).unwrap());
        let now = blirp_core::now_ms();
        let machine = Machine {
            id: "m1".into(),
            name: "test".into(),
            os: "linux".into(),
            role: MachineRole::Standalone,
            last_seen: now,
            revoked: false,
        };
        store.upsert_machine(&machine).unwrap();
        let project = store.create_project("Demo", None).unwrap();
        let session = Session {
            id: session_id.into(),
            project_id: project.id,
            machine_id: "m1".into(),
            agent: "claude".into(),
            agent_session_id: None,
            origin: SessionOrigin::Blirp,
            cwd: dir.path().display().to_string(),
            title: None,
            status,
            branch: None,
            worktree: None,
            transcript_path: None,
            started_at: now,
            ended_at: if status.is_live() { None } else { Some(now) },
            last_activity_at: now,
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
            engine_kind,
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
        let state = Arc::new(crate::state::AppState::new(
            paths,
            store,
            Config::default(),
            machine,
            "tok".into(),
            47770,
            rx,
        ));
        (dir, state)
    }

    #[tokio::test]
    async fn events_tail_returns_actual_latest_events_past_200() {
        use blirp_core::model::{Event, EventKind};

        let (_dir, state) =
            test_state_with_session("s-long", EngineKind::Native, SessionStatus::Idle);
        let now = blirp_core::now_ms();
        for seq in 1..=250 {
            state
                .store
                .insert_event(Event {
                    session_id: "s-long".into(),
                    seq,
                    ts: now + seq,
                    kind: EventKind::Assistant,
                    text: format!("msg {seq}"),
                    meta: None,
                })
                .unwrap();
        }

        let Json(page) = events(
            State(state.clone()),
            ApiPath("s-long".into()),
            ApiQuery(EventsQuery {
                after: None,
                limit: None,
                tail: Some(10),
            }),
        )
        .await
        .unwrap();
        let seqs: Vec<i64> = page.items.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (241..=250).collect::<Vec<_>>());
        assert_eq!(page.next_after, None);

        let Json(last_one) = events(
            State(state),
            ApiPath("s-long".into()),
            ApiQuery(EventsQuery {
                after: None,
                limit: None,
                tail: Some(1),
            }),
        )
        .await
        .unwrap();
        assert_eq!(last_one.items.len(), 1);
        assert_eq!(last_one.items[0].seq, 250);
    }

    #[tokio::test]
    async fn prompt_rejects_pty_waiting_with_409_and_pty_attachments_with_400() {
        let (_dir1, state_waiting) =
            test_state_with_session("s-pty-wait", EngineKind::Pty, SessionStatus::Waiting);
        let err = send_prompt(
            State(state_waiting),
            Control(crate::api::Principal::local()),
            ApiPath("s-pty-wait".into()),
            ApiJson(SendPromptBody {
                prompt: "y".into(),
                attachments: vec![],
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.code, "awaiting_approval");

        let (_dir2, state_idle) =
            test_state_with_session("s-pty-att", EngineKind::Pty, SessionStatus::Idle);
        let err = send_prompt(
            State(state_idle),
            Control(crate::api::Principal::local()),
            ApiPath("s-pty-att".into()),
            ApiJson(SendPromptBody {
                prompt: "hi".into(),
                attachments: vec!["/tmp/a.png".into()],
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);

        let (_dir3, state_done) =
            test_state_with_session("s-pty-done", EngineKind::Pty, SessionStatus::Completed);
        let err = send_prompt(
            State(state_done),
            Control(crate::api::Principal::local()),
            ApiPath("s-pty-done".into()),
            ApiJson(SendPromptBody {
                prompt: "hi".into(),
                attachments: vec![],
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.code, "not_running");
    }

    #[test]
    fn format_pty_prompt_enforces_bracketed_paste_and_strips_escapes() {
        assert_eq!(format_pty_prompt("hello", false).unwrap(), b"hello");
        assert_eq!(
            format_pty_prompt("hello", true).unwrap(),
            b"\x1b[200~hello\x1b[201~"
        );
        assert_eq!(
            format_pty_prompt("line1\nline2", true).unwrap(),
            b"\x1b[200~line1\nline2\x1b[201~"
        );
        assert_eq!(
            format_pty_prompt("line1\r\nline2", true).unwrap(),
            b"\x1b[200~line1\nline2\x1b[201~"
        );

        // Multi-line prompts on non-bracketed-paste PTYs must fail with 400 instead of
        // injecting literal `^[[200~` bytes.
        let err = format_pty_prompt("line1\nline2", false).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("bracketed paste"));

        let err_crlf = format_pty_prompt("line1\r\nline2", false).unwrap_err();
        assert_eq!(err_crlf.status, StatusCode::BAD_REQUEST);

        // Embedded ESC / bracketed-paste end sequences must be stripped so prompts
        // cannot break out of bracketed paste.
        let escaped = format_pty_prompt("safe\x1b[201~evil\x1b[200~end", true).unwrap();
        assert_eq!(escaped, b"\x1b[200~safe[201~evil[200~end\x1b[201~");
        let inner = &escaped[6..escaped.len() - 6];
        assert!(!inner.contains(&0x1b));
    }
}
