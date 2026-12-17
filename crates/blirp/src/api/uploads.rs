//! `POST /api/sessions/:id/uploads`: a file pasted or dropped into a
//! terminal, saved on the machine that runs the session (§6).

use super::{ApiError, ApiPath, ApiQuery, ApiResult, Control, Principal, blocking};
use crate::state::SharedState;
use crate::uploads::MAX_BYTES;
use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use blirp_core::model::UploadedFile;
use futures_util::StreamExt as _;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/sessions/{id}/uploads", post(upload))
        .route("/api/sessions/{id}/media", get(media))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MediaQuery {
    path: String,
}

const MAX_MEDIA_BYTES: u64 = 50 << 20; // 50 MiB for video/image previews

fn media_content_type(path: &Path) -> Option<(&'static str, bool)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(("image/png", false)),
        "jpg" | "jpeg" => Some(("image/jpeg", false)),
        "gif" => Some(("image/gif", false)),
        "webp" => Some(("image/webp", false)),
        "avif" => Some(("image/avif", false)),
        "bmp" => Some(("image/bmp", false)),
        "ico" => Some(("image/x-icon", false)),
        "svg" => Some(("image/svg+xml", true)),
        "mp4" | "m4v" => Some(("video/mp4", false)),
        "webm" => Some(("video/webm", false)),
        "mov" => Some(("video/quicktime", false)),
        "ogv" => Some(("video/ogg", false)),
        "mp3" => Some(("audio/mpeg", false)),
        "wav" => Some(("audio/wav", false)),
        "ogg" | "oga" => Some(("audio/ogg", false)),
        "m4a" => Some(("audio/mp4", false)),
        "pdf" => Some(("application/pdf", false)),
        _ => None,
    }
}

/// The canonical on-disk path a `/media` request was served from, sent to
/// the local user only (percent-encoded UTF-8, see [`percent_encode_path`]).
const RESOLVED_PATH_HEADER: header::HeaderName =
    header::HeaderName::from_static("x-blirp-resolved-path");

/// 403 `path_outside_root` for UNC / network paths, which are never served.
fn non_local_path() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "path_outside_root",
        "path must be a local disk path",
    )
}

/// Percent-encode `s` as UTF-8 so it is a valid HTTP header value that
/// `decodeURIComponent` restores: unreserved characters and the path
/// separators `/`, `\` and `:` stay as they are; everything else
/// (including `%`, spaces, controls and non-ASCII bytes) becomes `%XX`.
fn percent_encode_path(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/\\:".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn etag_matches(req_headers: &HeaderMap, etag: &str) -> bool {
    for raw in req_headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
    {
        let trimmed = raw.trim();
        if trimmed == "*" {
            return true;
        }
        if trimmed.split(',').any(|candidate| {
            let c = candidate.trim();
            let c = c.strip_prefix("W/").unwrap_or(c);
            c == etag
        }) {
            return true;
        }
    }
    false
}

/// `GET /api/sessions/:id/media?path=...`: serve an image, video, audio, or PDF
/// belonging to the session's upload directory or working directory.
async fn media(
    State(s): State<SharedState>,
    principal: Principal,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<MediaQuery>,
    req_headers: HeaderMap,
) -> ApiResult<Response> {
    let raw = q.path.trim();
    if raw.is_empty() || raw.contains('\0') {
        return Err(ApiError::bad_request("media path is required"));
    }
    if let Some(m) = super::sessions::remote_machine(&s, &id).await? {
        let mut url = reqwest::Url::parse("http://blirp.remote/")
            .map_err(|e| ApiError::internal("building media path", e))?;
        url.path_segments_mut()
            .map_err(|()| ApiError::internal("building media path", "cannot be a base"))?
            .extend(["api", "sessions", id.as_str(), "media"]);
        url.query_pairs_mut().append_pair("path", raw);
        let path = format!("{}?{}", url.path(), url.query().unwrap_or_default());
        let extra_headers: Vec<(header::HeaderName, HeaderValue)> = req_headers
            .get_all(header::IF_NONE_MATCH)
            .iter()
            .map(|v| (header::IF_NONE_MATCH, v.clone()))
            .collect();
        return crate::sync::forward_body_with_headers(
            &s,
            &m,
            &principal,
            Method::GET,
            &path,
            &extra_headers,
            None,
        )
        .await;
    }

    let store = s.store.clone();
    let paths = s.paths.clone();
    let machine_id = s.machine.id.clone();
    let sid = id.clone();
    let raw_owned = raw.to_string();
    let is_local_admin = principal.admin;
    let (bytes, content_type, is_svg, etag, resolved) = blocking(move || {
        let sess = store
            .get_session(&sid)?
            .ok_or_else(|| ApiError::not_found("session"))?;

        let expanded = if is_local_admin {
            super::harness::expand_tilde(&raw_owned)
        } else {
            None
        };
        let raw_path = expanded.as_deref().unwrap_or_else(|| Path::new(&raw_owned));
        if raw_path.is_absolute() && !blirp_core::paths::is_local_absolute(raw_path) {
            return Err(non_local_path());
        }
        if cfg!(windows) && (raw_owned.starts_with("\\\\") || raw_owned.starts_with("//")) {
            return Err(non_local_path());
        }

        let cwd_root = dunce::canonicalize(Path::new(&sess.cwd)).ok();
        let upload_root = paths
            .session_uploads_dir(&sid)
            .ok()
            .and_then(|d| dunce::canonicalize(d).ok());

        let mut candidates: Vec<PathBuf> = Vec::new();
        if raw_path.is_absolute() {
            candidates.push(raw_path.to_path_buf());
        } else {
            if let Some(ref up) = upload_root {
                candidates.push(up.join(raw_path));
            }
            if let Some(ref cwd) = cwd_root {
                candidates.push(cwd.join(raw_path));
            }
        }

        let resolved = candidates
            .into_iter()
            .find_map(|cand| dunce::canonicalize(cand).ok())
            .ok_or_else(|| ApiError::not_found("media file"))?;
        // A symlink may lead to a network share.
        if !blirp_core::paths::is_local_absolute(&resolved) {
            return Err(non_local_path());
        }

        let data_canon =
            dunce::canonicalize(paths.home()).unwrap_or_else(|_| paths.home().to_path_buf());
        if is_local_admin {
            // The local user may preview any media file on this disk (agents
            // write screenshots and recordings outside the project), except
            // blirp's own secrets.
            if super::harness::is_blirp_secret_path(&resolved, &data_canon) {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "path_in_data_dir",
                    "blirp's secret files are not served",
                ));
            }
        } else {
            check_media_confinement(
                &store,
                &paths,
                &sess,
                &machine_id,
                &resolved,
                &data_canon,
                upload_root.as_deref(),
                cwd_root.as_deref(),
            )?;
        }

        let (ctype, is_svg) = media_content_type(&resolved).ok_or_else(|| {
            ApiError::bad_request("unsupported media type (only image, video, audio, or PDF)")
        })?;
        let meta = std::fs::metadata(&resolved)
            .map_err(|e| ApiError::bad_request(format!("cannot stat media file: {e}")))?;
        if !meta.is_file() {
            return Err(ApiError::not_found("media file"));
        }
        if meta.len() > MAX_MEDIA_BYTES {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "file_too_large",
                "media file exceeds 50 MB preview limit",
            ));
        }
        let bytes =
            std::fs::read(&resolved).map_err(|e| ApiError::internal("reading media file", e))?;
        let hex_digest = hex::encode(Sha256::digest(&bytes));
        let etag = format!("\"{}\"", &hex_digest[..32]);
        Ok((bytes, ctype, is_svg, etag, resolved))
    })
    .await?;
    // Only the local user learns host paths; portal devices never do.
    let resolved_val = if principal.admin {
        Some(
            HeaderValue::from_str(&percent_encode_path(&resolved.to_string_lossy()))
                .map_err(|e| ApiError::internal("building resolved-path header", e))?,
        )
    } else {
        None
    };

    let etag_val =
        HeaderValue::from_str(&etag).map_err(|e| ApiError::internal("building ETag header", e))?;
    if etag_matches(&req_headers, &etag) {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NOT_MODIFIED;
        let hdrs = resp.headers_mut();
        hdrs.insert(header::ETAG, etag_val);
        hdrs.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        hdrs.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        if is_svg {
            hdrs.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("sandbox"),
            );
        }
        if let Some(v) = resolved_val {
            hdrs.insert(RESOLVED_PATH_HEADER, v);
        }
        return Ok(resp);
    }

    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    let hdrs = resp.headers_mut();
    hdrs.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    hdrs.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    hdrs.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("inline"),
    );
    hdrs.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    hdrs.insert(header::ETAG, etag_val);
    if is_svg {
        hdrs.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox"),
        );
    }
    if let Some(v) = resolved_val {
        hdrs.insert(RESOLVED_PATH_HEADER, v);
    }
    Ok(resp)
}

/// Confinement for callers that are not the local admin (portal devices,
/// relayed requests): the file must be inside the session's upload dir,
/// working directory, a local root of its project, or its non-chat project
/// workspace, and never elsewhere in blirp's data folder.
#[allow(clippy::too_many_arguments)]
fn check_media_confinement(
    store: &blirp_core::store::Store,
    paths: &blirp_core::paths::Paths,
    sess: &blirp_core::model::Session,
    machine_id: &str,
    resolved: &Path,
    data_canon: &Path,
    upload_root: Option<&Path>,
    cwd_root: Option<&Path>,
) -> ApiResult<()> {
    use blirp_core::paths::path_key;
    let is_chat_project = store
        .get_project(&sess.project_id)?
        .is_some_and(|p| p.chats);
    let mut roots: Vec<PathBuf> = upload_root
        .into_iter()
        .chain(cwd_root)
        .map(Path::to_path_buf)
        .collect();
    for root in store.local_roots(&sess.project_id, machine_id)? {
        if let Ok(c) = dunce::canonicalize(&root) {
            roots.push(c);
        }
    }
    let mut data_subdirs: Vec<PathBuf> = upload_root.into_iter().map(Path::to_path_buf).collect();
    if !is_chat_project
        && let Ok(ws) = paths.workspace_dir(&sess.project_id)
        && let Ok(c) = dunce::canonicalize(&ws)
    {
        roots.push(c.clone());
        data_subdirs.push(c);
    }
    let worktrees_key = path_key(&data_canon.join("worktrees"));
    if let Some(cwd) = cwd_root {
        let cwd_key = path_key(cwd);
        if cwd_key.starts_with(&worktrees_key) && cwd_key != worktrees_key {
            data_subdirs.push(cwd.to_path_buf());
        }
    }

    let key = path_key(resolved);
    if key.starts_with(path_key(data_canon))
        && !data_subdirs.iter().any(|d| key.starts_with(path_key(d)))
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "path_in_data_dir",
            "blirp's own data folder is not served",
        ));
    }
    if !roots.iter().any(|r| key.starts_with(path_key(r))) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "path_outside_session",
            "media file is outside the session folder and upload directory",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadQuery {
    /// The client's file name; only a sanitized last component is used.
    name: Option<String>,
}

fn too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "file_too_large",
        format!(
            "files larger than {} MB cannot be uploaded",
            MAX_BYTES >> 20
        ),
    )
}

/// How much more of a refused upload is read and thrown away before the
/// 413 goes out. A client busy sending does not read the answer yet, and a
/// server that closes the connection with the body unread makes the TCP
/// stack reset it, so the client sees ECONNRESET instead of the 413. Past
/// this bound (or [`DRAIN_TIME`]) the connection is closed regardless.
const DRAIN_MAX: u64 = 4 * MAX_BYTES as u64;
const DRAIN_TIME: std::time::Duration = std::time::Duration::from_secs(30);

/// Read and discard the rest of a refused body, within the bounds above.
async fn drain(stream: &mut axum::body::BodyDataStream, mut read: u64) {
    let _ = tokio::time::timeout(DRAIN_TIME, async {
        while let Some(Ok(chunk)) = stream.next().await {
            read += chunk.len() as u64;
            if read > MAX_BYTES as u64 + DRAIN_MAX {
                break;
            }
        }
    })
    .await;
}

fn declared_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
}

/// Throw away the body of a request refused before reading it, so the
/// client receives the answer (see [`DRAIN_MAX`]). A body the drain would
/// give up on anyway is not read at all.
async fn discard(headers: &HeaderMap, body: Body) {
    if declared_length(headers).is_none_or(|n| n <= MAX_BYTES as u64 + DRAIN_MAX) {
        drain(&mut body.into_data_stream(), 0).await;
    }
}

/// The raw body, refused past `MAX_BYTES` (by `Content-Length` before
/// keeping anything, else while reading).
async fn read_body(headers: &HeaderMap, body: Body) -> ApiResult<Bytes> {
    let declared = declared_length(headers);
    if declared.is_some_and(|n| n > MAX_BYTES as u64) {
        discard(headers, body).await;
        return Err(too_large());
    }
    let mut stream = body.into_data_stream();
    // A declared length is only a hint: never reserve more than 1 MiB up front.
    let mut buf = Vec::with_capacity(declared.map_or(0, |n| n.min(1 << 20) as usize));
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| ApiError::bad_request(format!("reading the upload failed: {e}")))?;
        if buf.len() + chunk.len() > MAX_BYTES {
            drain(&mut stream, (buf.len() + chunk.len()) as u64).await;
            return Err(too_large());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(buf))
}

/// Same right as typing into the terminal (`Control`); a session on
/// another machine is forwarded to it through the hub, like its terminal.
async fn upload(
    State(s): State<SharedState>,
    Control(principal): Control,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let name = crate::uploads::sanitize_name(q.name.as_deref().unwrap_or_default());
    let remote = match super::sessions::remote_machine(&s, &id).await {
        Ok(m) => m,
        Err(e) => {
            discard(&headers, body).await;
            return Err(e);
        }
    };
    if let Some(m) = remote {
        let bytes = read_body(&headers, body).await?;
        let mut url = reqwest::Url::parse("http://blirp.remote/")
            .map_err(|e| ApiError::internal("building the upload path", e))?;
        url.path_segments_mut()
            .map_err(|()| ApiError::internal("building the upload path", "cannot be a base"))?
            .extend(["api", "sessions", id.as_str(), "uploads"]);
        url.query_pairs_mut().append_pair("name", &name);
        let path = format!("{}?{}", url.path(), url.query().unwrap_or_default());
        return crate::sync::forward_body(
            &s,
            &m,
            &principal,
            Method::POST,
            &path,
            Some(("application/octet-stream", bytes)),
        )
        .await;
    }
    let not_running = || {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "terminal_not_found",
            "the session is not running",
        )
    };
    let is_live = |s: &SharedState, id: &str| {
        s.terminals.get(id).is_some() || s.harness.get_live(id).is_some()
    };
    if !is_live(&s, &id) {
        discard(&headers, body).await;
        return Err(not_running());
    }
    let bytes = read_body(&headers, body).await?;
    // Reading a large body takes a while; the session may have ended since.
    if !is_live(&s, &id) {
        return Err(not_running());
    }
    let paths = s.paths.clone();
    let saved = blocking(move || {
        let path = crate::uploads::save(&paths, &id, &name, &bytes, blirp_core::now_ms()).map_err(
            |e| match e.downcast_ref::<crate::uploads::QuotaExceeded>() {
                Some(q) => ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "upload_quota_exceeded",
                    q.to_string(),
                ),
                None => ApiError::internal("saving the upload", format!("{e:#}")),
            },
        )?;
        let path = path.to_string_lossy().into_owned();
        Ok(UploadedFile {
            quoted: crate::uploads::quote_path(&path, cfg!(windows)),
            path,
            size: bytes.len() as u64,
        })
    })
    .await?;
    Ok((StatusCode::CREATED, Json(saved)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use blirp_core::config::Config;
    use blirp_core::model::{
        EngineKind, Machine, MachineRole, Session, SessionOrigin, SessionStatus,
    };
    use blirp_core::paths::Paths;
    use blirp_core::store::Store;
    use std::sync::Arc;

    fn test_state_and_session() -> (tempfile::TempDir, SharedState, Session, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join(".blirp");
        let cwd = dir.path().join("proj");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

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
        let project = store.register_project("m1", &cwd, Some("proj")).unwrap();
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
        (dir, state, session, cwd)
    }

    #[tokio::test]
    async fn media_etag_revalidation_and_overwrite_returns_fresh_bytes() {
        let (_dir, state, session, cwd) = test_state_and_session();
        let img_path = cwd.join("preview.png");
        let bytes_v1 = b"\x89PNG\r\n\x1a\nAAAA1111";
        std::fs::write(&img_path, bytes_v1).unwrap();

        // 1. Initial GET returns 200 OK with Cache-Control: no-cache and strong ETag.
        let resp1 = media(
            State(state.clone()),
            Principal::local(),
            ApiPath(session.id.clone()),
            ApiQuery(MediaQuery {
                path: "preview.png".into(),
            }),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        // The local user is told the canonical path it was served from.
        let expected_resolved =
            percent_encode_path(&dunce::canonicalize(&img_path).unwrap().to_string_lossy());
        assert_eq!(
            resp1.headers().get(RESOLVED_PATH_HEADER).unwrap(),
            expected_resolved.as_str()
        );
        assert_eq!(
            resp1.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        assert_eq!(
            resp1.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        let etag1 = resp1
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(etag1.starts_with('"') && etag1.ends_with('"') && etag1.len() == 34);
        let body1 = axum::body::to_bytes(resp1.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body1[..], bytes_v1);

        // 2. Revalidation with matching If-None-Match returns 304 Not Modified with empty body.
        let mut req_headers = HeaderMap::new();
        req_headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&etag1).unwrap(),
        );
        let resp2 = media(
            State(state.clone()),
            Principal::local(),
            ApiPath(session.id.clone()),
            ApiQuery(MediaQuery {
                path: "preview.png".into(),
            }),
            req_headers,
        )
        .await
        .unwrap();
        assert_eq!(resp2.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(resp2.headers().get(header::ETAG).unwrap(), etag1.as_str());
        assert_eq!(
            resp2.headers().get(RESOLVED_PATH_HEADER).unwrap(),
            expected_resolved.as_str()
        );
        assert_eq!(
            resp2.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        assert_eq!(
            resp2.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        let body2 = axum::body::to_bytes(resp2.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(body2.is_empty());

        // 3. Weak ETag prefix and comma-separated list also match and return 304.
        let mut weak_headers = HeaderMap::new();
        weak_headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&format!("\"other\", W/{etag1}")).unwrap(),
        );
        let resp3 = media(
            State(state.clone()),
            Principal::local(),
            ApiPath(session.id.clone()),
            ApiQuery(MediaQuery {
                path: "preview.png".into(),
            }),
            weak_headers,
        )
        .await
        .unwrap();
        assert_eq!(resp3.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(resp3.headers().get(header::ETAG).unwrap(), etag1.as_str());
        assert_eq!(
            resp3.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );

        // 4. Overwrite with same-length different bytes -> If-None-Match: <old-etag> returns 200 with new bytes and new ETag.
        let bytes_v2 = b"\x89PNG\r\n\x1a\nBBBB2222";
        assert_eq!(bytes_v1.len(), bytes_v2.len());
        std::fs::write(&img_path, bytes_v2).unwrap();

        let mut stale_headers = HeaderMap::new();
        stale_headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&etag1).unwrap(),
        );
        let resp4 = media(
            State(state.clone()),
            Principal::local(),
            ApiPath(session.id.clone()),
            ApiQuery(MediaQuery {
                path: "preview.png".into(),
            }),
            stale_headers,
        )
        .await
        .unwrap();
        assert_eq!(resp4.status(), StatusCode::OK);
        assert_eq!(
            resp4.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        let etag2 = resp4
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_ne!(etag1, etag2);
        let body4 = axum::body::to_bytes(resp4.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body4[..], bytes_v2);

        // 5. Multiple If-None-Match header lines are all checked.
        let mut multi_headers = HeaderMap::new();
        multi_headers.append(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"does-not-match\""),
        );
        multi_headers.append(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&etag2).unwrap(),
        );
        let resp5 = media(
            State(state.clone()),
            Principal::local(),
            ApiPath(session.id.clone()),
            ApiQuery(MediaQuery {
                path: "preview.png".into(),
            }),
            multi_headers,
        )
        .await
        .unwrap();
        assert_eq!(resp5.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(resp5.headers().get(header::ETAG).unwrap(), etag2.as_str());

        // 6. SVG 304 Not Modified also sets Content-Security-Policy: sandbox.
        let svg_path = cwd.join("icon.svg");
        std::fs::write(
            &svg_path,
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
        )
        .unwrap();
        let svg_resp1 = media(
            State(state.clone()),
            Principal::local(),
            ApiPath(session.id.clone()),
            ApiQuery(MediaQuery {
                path: "icon.svg".into(),
            }),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(svg_resp1.status(), StatusCode::OK);
        assert_eq!(
            svg_resp1
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap(),
            "sandbox"
        );
        let svg_etag = svg_resp1
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let mut svg_headers = HeaderMap::new();
        svg_headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&svg_etag).unwrap(),
        );
        let svg_resp2 = media(
            State(state.clone()),
            Principal::local(),
            ApiPath(session.id.clone()),
            ApiQuery(MediaQuery {
                path: "icon.svg".into(),
            }),
            svg_headers,
        )
        .await
        .unwrap();
        assert_eq!(svg_resp2.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            svg_resp2
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap(),
            "sandbox"
        );
    }

    #[test]
    fn resolved_path_is_percent_encoded_utf8() {
        assert_eq!(
            percent_encode_path(r"C:\Users\me\été shot%.png"),
            r"C:\Users\me\%C3%A9t%C3%A9%20shot%25.png"
        );
        assert_eq!(percent_encode_path("/tmp/a\nb"), "/tmp/a%0Ab");
    }

    async fn fetch(
        state: &SharedState,
        principal: Principal,
        sid: &str,
        path: &str,
    ) -> ApiResult<Response> {
        media(
            State(state.clone()),
            principal,
            ApiPath(sid.to_string()),
            ApiQuery(MediaQuery { path: path.into() }),
            HeaderMap::new(),
        )
        .await
    }

    #[tokio::test]
    async fn media_local_admin_allows_outside_root_and_blocks_secrets_while_remote_stays_confined()
    {
        let (dir, state, session, cwd) = test_state_and_session();
        let png = b"\x89PNG\r\n\x1a\nOUTSIDE";
        let brain = dir.path().join(".gemini/antigravity-cli/brain/abc");
        std::fs::create_dir_all(&brain).unwrap();
        let outside_png = brain.join("shot.png");
        std::fs::write(&outside_png, png).unwrap();
        let outside = outside_png.display().to_string();

        // Local admin: any local media file.
        let resp = fetch(&state, Principal::local(), &session.id, &outside)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], png);

        // ...but never blirp's secrets.
        let data_dir = dir.path().join(".blirp");
        std::fs::create_dir_all(data_dir.join("secrets")).unwrap();
        std::fs::write(data_dir.join("secrets/leak.png"), png).unwrap();
        std::fs::write(data_dir.join("runtime.json"), "{}").unwrap();
        for secret in [
            data_dir.join("secrets/leak.png"),
            data_dir.join("runtime.json"),
        ] {
            let err = fetch(
                &state,
                Principal::local(),
                &session.id,
                &secret.display().to_string(),
            )
            .await
            .unwrap_err();
            assert_eq!(err.status, StatusCode::FORBIDDEN, "{}", secret.display());
            assert_eq!(err.code, "path_in_data_dir");
        }

        // A remote (non-admin) caller stays confined to the session.
        let remote = Principal {
            control: true,
            admin: false,
            files: true,
            device: Some("dev1".into()),
            label: "portal".into(),
        };
        let err = fetch(&state, remote.clone(), &session.id, &outside)
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_outside_session");
        let err = fetch(
            &state,
            remote.clone(),
            &session.id,
            &data_dir.join("secrets/leak.png").display().to_string(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.code, "path_in_data_dir");
        // Other data-folder files are blocked for remote callers too.
        std::fs::write(data_dir.join("other.png"), png).unwrap();
        let err = fetch(
            &state,
            remote.clone(),
            &session.id,
            &data_dir.join("other.png").display().to_string(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "path_in_data_dir");
        // `~` is not expanded for remote callers.
        let err = fetch(&state, remote.clone(), &session.id, "~/x.png")
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
        // Inside the session folder still works.
        std::fs::write(cwd.join("inside.png"), png).unwrap();
        let resp = fetch(&state, remote.clone(), &session.id, "inside.png")
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // Host paths are never disclosed to remote callers, on 200 or 304.
        assert!(resp.headers().get(RESOLVED_PATH_HEADER).is_none());
        let etag = resp.headers().get(header::ETAG).unwrap().clone();
        let mut inm = HeaderMap::new();
        inm.insert(header::IF_NONE_MATCH, etag);
        let resp = media(
            State(state.clone()),
            remote,
            ApiPath(session.id.clone()),
            ApiQuery(MediaQuery {
                path: "inside.png".into(),
            }),
            inm,
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert!(resp.headers().get(RESOLVED_PATH_HEADER).is_none());

        #[cfg(windows)]
        for unc in [r"\\server\share\a.png", "//server/share/a.png"] {
            for p in [
                Principal::local(),
                Principal {
                    admin: false,
                    ..Principal::local()
                },
            ] {
                let err = fetch(&state, p, &session.id, unc).await.unwrap_err();
                assert_eq!(err.status, StatusCode::FORBIDDEN, "{unc}");
                assert_eq!(err.code, "path_outside_root", "{unc}");
            }
        }
    }
}
