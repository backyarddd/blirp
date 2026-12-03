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

/// `GET /api/sessions/:id/media?path=...`: serve an image, video, audio, or PDF
/// belonging to the session's upload directory or working directory.
async fn media(
    State(s): State<SharedState>,
    principal: Principal,
    ApiPath(id): ApiPath<String>,
    ApiQuery(q): ApiQuery<MediaQuery>,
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
        return crate::sync::forward(&s, &m, &principal, Method::GET, &path, None).await;
    }

    let store = s.store.clone();
    let paths = s.paths.clone();
    let sid = id.clone();
    let raw_owned = raw.to_string();
    let (bytes, content_type, is_svg) = blocking(move || {
        let sess = store
            .get_session(&sid)?
            .ok_or_else(|| ApiError::not_found("session"))?;

        let raw_path = Path::new(&raw_owned);
        if raw_path.is_absolute() && !blirp_core::paths::is_local_absolute(raw_path) {
            return Err(ApiError::bad_request("non-local path rejected"));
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

        let allowed = [&upload_root, &cwd_root].into_iter().any(|root| {
            root.as_ref().is_some_and(|r| {
                blirp_core::paths::path_key(&resolved).starts_with(blirp_core::paths::path_key(r))
            })
        });
        if !allowed {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "path_outside_session",
                "media file is outside the session folder and upload directory",
            ));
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
        Ok((bytes, ctype, is_svg))
    })
    .await?;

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
    hdrs.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    if is_svg {
        hdrs.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox"),
        );
    }
    Ok(resp)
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
