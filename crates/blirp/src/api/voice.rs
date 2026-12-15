//! Allowlisted same-origin proxy & disk cache for local offline Whisper/ONNX
//! voice dictation models and ONNX Runtime Web WASM binaries.

use super::{Admin, ApiError, ApiPath, ApiResult, blocking};
use crate::state::SharedState;
use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::StreamExt as _;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_VOICE_MODEL_BYTES: u64 = 250 * 1024 * 1024; // 250 MiB

const ALLOWED_WHISPER_REPOS: &[&str] = &[
    "whisper-tiny.en",
    "whisper-tiny",
    "whisper-base.en",
    "whisper-base",
];

#[derive(Debug, Serialize)]
pub struct VoiceCacheInfo {
    pub files: usize,
    pub bytes: u64,
    pub models: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct VoiceCacheCleared {
    pub cleared: bool,
}

pub fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/voice/models/{*path}", get(get_voice_model))
        .route(
            "/api/voice/cache",
            get(voice_cache_info).delete(clear_voice_cache),
        )
}

fn content_type_for(filename: &str) -> &'static str {
    if filename.ends_with(".wasm") {
        "application/wasm"
    } else if filename.ends_with(".mjs") || filename.ends_with(".js") {
        "application/javascript; charset=utf-8"
    } else if filename.ends_with(".json") {
        "application/json; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

/// Validates `^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?$`.
fn is_valid_ort_version(ver: &str) -> bool {
    let (core, pre) = match ver.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (ver, None),
    };
    let mut core_parts = core.split('.');
    let Some(major) = core_parts.next() else {
        return false;
    };
    let Some(minor) = core_parts.next() else {
        return false;
    };
    let Some(patch) = core_parts.next() else {
        return false;
    };
    if core_parts.next().is_some() {
        return false;
    }
    let digits_only = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !(digits_only(major) && digits_only(minor) && digits_only(patch)) {
        return false;
    }
    if let Some(p) = pre
        && (p.is_empty()
            || !p
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'))
    {
        return false;
    }
    true
}

/// Resolve an incoming `/api/voice/models/{*path}` request path against the
/// strict allowlist of Whisper ONNX Hugging Face repositories and pinned
/// `onnxruntime-web` WASM assets.
pub(crate) fn resolve_voice_upstream(
    req_path: &str,
) -> Result<(String, PathBuf, &'static str), ApiError> {
    if req_path.contains('\0')
        || req_path.contains('\\')
        || !req_path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'@' | b'-'))
    {
        return Err(ApiError::bad_request("disallowed voice model path"));
    }

    let trimmed = req_path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("disallowed voice model path"));
    }

    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts
        .iter()
        .any(|seg| seg.is_empty() || *seg == "." || *seg == "..")
    {
        return Err(ApiError::bad_request("disallowed voice model path"));
    }

    match parts.as_slice() {
        ["onnx-community", repo, "resolve", "main", rest @ ..]
            if ALLOWED_WHISPER_REPOS.contains(repo) && !rest.is_empty() =>
        {
            let rest_joined = rest.join("/");
            let upstream_url =
                format!("https://huggingface.co/onnx-community/{repo}/resolve/main/{rest_joined}");
            let mut rel_path = PathBuf::from("onnx-community").join(repo);
            for seg in rest {
                rel_path.push(seg);
            }
            let content_type = content_type_for(rest[rest.len() - 1]);
            Ok((upstream_url, rel_path, content_type))
        }
        ["ort", ver, file]
            if is_valid_ort_version(ver)
                && file.starts_with("ort-wasm")
                && (file.ends_with(".wasm") || file.ends_with(".mjs") || file.ends_with(".js"))
                && !file.contains('/')
                && !file.contains("..") =>
        {
            let upstream_url =
                format!("https://cdn.jsdelivr.net/npm/onnxruntime-web@{ver}/dist/{file}");
            let rel_path = PathBuf::from("ort").join(ver).join(file);
            let content_type = content_type_for(file);
            Ok((upstream_url, rel_path, content_type))
        }
        _ => Err(ApiError::bad_request("disallowed voice model path")),
    }
}

fn voice_bytes_response(bytes: Vec<u8>, content_type: &'static str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    (StatusCode::OK, headers, bytes).into_response()
}

async fn get_voice_model(
    State(s): State<SharedState>,
    ApiPath(path): ApiPath<String>,
) -> ApiResult<Response> {
    let (upstream_url, rel_path, content_type) = resolve_voice_upstream(&path)?;
    let cache_file = s.paths.cache_dir().join("voice_models").join(&rel_path);

    let read_path = cache_file.clone();
    let cached = blocking(move || match std::fs::read(&read_path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ApiError::internal("reading cached voice model", e)),
    })
    .await?;
    if let Some(bytes) = cached {
        return Ok(voice_bytes_response(bytes, content_type));
    }

    crate::install_crypto_provider();
    let client = reqwest::Client::builder()
        .user_agent(concat!("blirp/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| ApiError::internal("building HTTP client for voice model", e))?;

    let resp = client.get(&upstream_url).send().await.map_err(|e| {
        tracing::warn!(url = %upstream_url, error = %e, "voice model download failed");
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            format!("failed to download voice model: {e}"),
        )
    })?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(ApiError::not_found("voice model file"));
    }
    if !resp.status().is_success() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            format!("upstream returned HTTP {}", resp.status().as_u16()),
        ));
    }

    if let Some(len) = resp.content_length()
        && len > MAX_VOICE_MODEL_BYTES
    {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "voice model file exceeds 250 MiB limit",
        ));
    }

    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            tracing::warn!(url = %upstream_url, error = %e, "reading voice model stream failed");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                format!("failed reading voice model stream: {e}"),
            )
        })?;
        if (buf.len() as u64).saturating_add(chunk.len() as u64) > MAX_VOICE_MODEL_BYTES {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "voice model file exceeds 250 MiB limit",
            ));
        }
        buf.extend_from_slice(&chunk);
    }

    let write_path = cache_file;
    let data_to_write = buf.clone();
    blocking(move || {
        if let Some(parent) = write_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ApiError::internal("creating voice cache dir", e))?;
        }
        let tmp_name = format!(
            ".{}.{}.tmp",
            write_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("voice"),
            uuid::Uuid::new_v4()
        );
        let tmp_path = write_path.with_file_name(tmp_name);
        std::fs::write(&tmp_path, &data_to_write)
            .map_err(|e| ApiError::internal("writing voice model temp file", e))?;
        if let Err(e) = std::fs::rename(&tmp_path, &write_path) {
            let _ = std::fs::remove_file(&tmp_path);
            if !write_path.exists() {
                return Err(ApiError::internal("renaming voice model cache file", e));
            }
        }
        Ok(())
    })
    .await?;

    Ok(voice_bytes_response(buf, content_type))
}

fn walk_cache_dir(dir: &Path, files: &mut usize, bytes: &mut u64) -> Result<(), std::io::Error> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            walk_cache_dir(&path, files, bytes)?;
        } else if meta.is_file() {
            let is_tmp = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.') && n.ends_with(".tmp"));
            if !is_tmp {
                *files += 1;
                *bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    Ok(())
}

fn dir_has_cached_file(dir: &Path) -> bool {
    let mut files = 0usize;
    let mut bytes = 0u64;
    walk_cache_dir(dir, &mut files, &mut bytes).is_ok() && files > 0
}

async fn voice_cache_info(State(s): State<SharedState>) -> ApiResult<Json<VoiceCacheInfo>> {
    let root = s.paths.cache_dir().join("voice_models");
    let info = blocking(move || {
        let mut files = 0usize;
        let mut bytes = 0u64;
        walk_cache_dir(&root, &mut files, &mut bytes)
            .map_err(|e| ApiError::internal("scanning voice model cache", e))?;

        let mut models = Vec::new();
        let hf_root = root.join("onnx-community");
        if let Ok(entries) = std::fs::read_dir(&hf_root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir()
                    && let Some(name) = entry.file_name().to_str()
                    && dir_has_cached_file(&path)
                {
                    models.push(format!("onnx-community/{name}"));
                }
            }
        }
        models.sort();
        Ok(VoiceCacheInfo {
            files,
            bytes,
            models,
        })
    })
    .await?;
    Ok(Json(info))
}

async fn clear_voice_cache(
    State(s): State<SharedState>,
    _: Admin,
) -> ApiResult<Json<VoiceCacheCleared>> {
    let root = s.paths.cache_dir().join("voice_models");
    blocking(move || match std::fs::remove_dir_all(&root) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(ApiError::internal("clearing voice model cache", e)),
    })
    .await?;
    Ok(Json(VoiceCacheCleared { cleared: true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_valid_whisper_paths() {
        let Ok((url, rel, ct)) =
            resolve_voice_upstream("onnx-community/whisper-tiny.en/resolve/main/config.json")
        else {
            panic!("expected valid whisper config.json path");
        };
        assert_eq!(
            url,
            "https://huggingface.co/onnx-community/whisper-tiny.en/resolve/main/config.json"
        );
        assert_eq!(
            rel,
            PathBuf::from("onnx-community")
                .join("whisper-tiny.en")
                .join("config.json")
        );
        assert_eq!(ct, "application/json; charset=utf-8");

        let Ok((url, rel, ct)) = resolve_voice_upstream(
            "/onnx-community/whisper-base/resolve/main/onnx/encoder_model_quantized.onnx",
        ) else {
            panic!("expected valid whisper onnx path");
        };
        assert_eq!(
            url,
            "https://huggingface.co/onnx-community/whisper-base/resolve/main/onnx/encoder_model_quantized.onnx"
        );
        assert_eq!(
            rel,
            PathBuf::from("onnx-community")
                .join("whisper-base")
                .join("onnx")
                .join("encoder_model_quantized.onnx")
        );
        assert_eq!(ct, "application/octet-stream");

        for repo in ALLOWED_WHISPER_REPOS {
            let p = format!("onnx-community/{repo}/resolve/main/tokenizer.json");
            assert!(resolve_voice_upstream(&p).is_ok(), "repo {repo} allowed");
        }
    }

    #[test]
    fn resolves_valid_ort_paths() {
        let Ok((url, rel, ct)) = resolve_voice_upstream("ort/1.20.1/ort-wasm-simd-threaded.wasm")
        else {
            panic!("expected valid ort wasm path");
        };
        assert_eq!(
            url,
            "https://cdn.jsdelivr.net/npm/onnxruntime-web@1.20.1/dist/ort-wasm-simd-threaded.wasm"
        );
        assert_eq!(
            rel,
            PathBuf::from("ort")
                .join("1.20.1")
                .join("ort-wasm-simd-threaded.wasm")
        );
        assert_eq!(ct, "application/wasm");

        let Ok((url, rel, ct)) =
            resolve_voice_upstream("ort/1.21.0-dev.20250101/ort-wasm-simd-threaded.jsep.mjs")
        else {
            panic!("expected valid prerelease ort mjs path");
        };
        assert_eq!(
            url,
            "https://cdn.jsdelivr.net/npm/onnxruntime-web@1.21.0-dev.20250101/dist/ort-wasm-simd-threaded.jsep.mjs"
        );
        assert_eq!(
            rel,
            PathBuf::from("ort")
                .join("1.21.0-dev.20250101")
                .join("ort-wasm-simd-threaded.jsep.mjs")
        );
        assert_eq!(ct, "application/javascript; charset=utf-8");

        let Ok((_, _, ct)) = resolve_voice_upstream("ort/1.20.1/ort-wasm.js") else {
            panic!("expected valid ort js path");
        };
        assert_eq!(ct, "application/javascript; charset=utf-8");
    }

    #[test]
    fn rejects_traversal_unknown_repos_and_disallowed_paths() {
        let bad_paths = [
            "",
            "/",
            "onnx-community/whisper-tiny.en/resolve/main/../../etc/passwd",
            "onnx-community/whisper-tiny.en/resolve/main/./config.json",
            "onnx-community/whisper-tiny.en/resolve/main//config.json",
            "onnx-community/whisper-tiny.en/resolve/main/onnx\\encoder.onnx",
            "onnx-community/whisper-tiny.en/resolve/main/config.json\0.txt",
            "onnx-community/whisper-tiny.en/resolve/main",
            "onnx-community/whisper-tiny.en/resolve/other/config.json",
            "onnx-community/whisper-large-v3/resolve/main/config.json",
            "openai/whisper-tiny/resolve/main/config.json",
            "https://evil.example/model.onnx",
            "ort/latest/ort-wasm.wasm",
            "ort/1.20/ort-wasm.wasm",
            "ort/1.20.1-/ort-wasm.wasm",
            "ort/1.20.1/index.js",
            "ort/1.20.1/ort-wasm.html",
            "ort/1.20.1/ort-wasm.json",
            "ort/1.20.1/ort-wasm..js",
            "ort/1.20.1/../ort-wasm.wasm",
            "ort/1.20.1/sub/ort-wasm.wasm",
            "ort/1.20.1/ort-wasm.wasm?foo=bar",
            "ort/1.20.1/ort-wasm.wasm#frag",
        ];
        for bad in bad_paths {
            let res = resolve_voice_upstream(bad);
            assert!(res.is_err(), "expected rejection for {bad:?}");
        }
    }
}
