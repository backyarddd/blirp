//! Local-only provider secrets (`BLIRP_HOME/secrets/providers/<id>.json`).
//!
//! Stores API keys and OAuth tokens on disk with 0700/0600 permissions (Unix)
//! or user-profile ACLs (Windows), using atomic temp-file + rename writes
//! mirroring `claude_token.rs`. Secrets never enter SQLite, never replicate
//! through `blirp-sync`, never appear in logs, and are never returned by the
//! HTTP API.

use crate::model::ProviderAuthSource;
use crate::paths::{Paths, PathsError, create_private_dir};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

const MAX_SECRET_LEN: usize = 8192;

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("invalid provider id {0:?}")]
    InvalidProvider(String),
    #[error("secret value is empty")]
    Empty,
    #[error("secret value is too long (at most {MAX_SECRET_LEN} characters)")]
    TooLong,
    #[error("secret value must not contain line breaks or control characters")]
    Malformed,
    #[error(transparent)]
    Paths(#[from] PathsError),
    #[error("invalid secret file {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("{action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

fn io(action: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> SecretError {
    let path = path.to_path_buf();
    move |source| SecretError::Io {
        action,
        path,
        source,
    }
}

/// Stored credential payload for one provider. Custom `Debug` always redacts
/// secret fields so credentials can never leak into tracing output.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSecretPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

impl std::fmt::Debug for ProviderSecretPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderSecretPayload")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field(
                "oauth_token",
                &self.oauth_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at", &self.expires_at)
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl ProviderSecretPayload {
    /// Active bearer/API secret, preferring `api_key` then `oauth_token`.
    pub fn primary_secret(&self) -> Option<&str> {
        self.api_key
            .as_deref()
            .or(self.oauth_token.as_deref())
            .filter(|s| !s.is_empty())
    }
}

/// Validate a single secret string before storing.
pub fn validate_secret(raw: &str) -> Result<String, SecretError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SecretError::Empty);
    }
    if trimmed.len() > MAX_SECRET_LEN {
        return Err(SecretError::TooLong);
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(SecretError::Malformed);
    }
    Ok(trimmed.to_string())
}

/// Masked display hint safe to show in the UI (never reveals the full secret).
pub fn masked_hint(raw: &str) -> String {
    let chars: Vec<char> = raw.trim().chars().collect();
    if chars.len() <= 8 {
        return "••••".into();
    }
    let prefix: String = chars.iter().take(4).collect();
    let suffix: String = chars.iter().rev().take(4).rev().collect();
    format!("{prefix}…{suffix}")
}

/// Standard environment variable checked for each built-in API provider.
pub fn env_var_for_provider(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        "deepseek" => Some("DEEPSEEK_API_KEY"),
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "gemini" => Some("GEMINI_API_KEY"),
        _ => None,
    }
}

/// Store a provider's credentials atomically with private permissions.
pub fn store_provider_secret(
    paths: &Paths,
    provider_id: &str,
    payload: &ProviderSecretPayload,
) -> Result<(), SecretError> {
    if !crate::is_safe_id(provider_id) {
        return Err(SecretError::InvalidProvider(provider_id.into()));
    }
    let mut clean = payload.clone();
    if let Some(ref k) = payload.api_key {
        clean.api_key = Some(validate_secret(k)?);
    }
    if let Some(ref t) = payload.oauth_token {
        clean.oauth_token = Some(validate_secret(t)?);
    }
    if let Some(ref r) = payload.refresh_token {
        clean.refresh_token = Some(validate_secret(r)?);
    }
    if clean.primary_secret().is_none() && clean.base_url.as_deref().unwrap_or("").trim().is_empty()
    {
        return Err(SecretError::Empty);
    }

    create_private_dir(&paths.secrets_dir())?;
    create_private_dir(&paths.provider_secrets_dir())?;
    let file = paths.provider_secret_file(provider_id)?;
    let bytes = serde_json::to_vec_pretty(&clean).map_err(|source| SecretError::Json {
        path: file.clone(),
        source,
    })?;

    let suffix = crate::random_hex::<8>().map_err(io("random name for", &file))?;
    let tmp = file.with_extension(format!("{suffix}.tmp"));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let written = opts
        .open(&tmp)
        .map_err(io("create", &tmp))
        .and_then(|mut f| {
            f.write_all(&bytes).map_err(io("write", &tmp))?;
            f.sync_all().map_err(io("sync", &tmp))
        });
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, &file).map_err(io("rename", &file)))
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Read stored provider credentials; `Ok(None)` when absent.
pub fn read_provider_secret(
    paths: &Paths,
    provider_id: &str,
) -> Result<Option<ProviderSecretPayload>, SecretError> {
    if !crate::is_safe_id(provider_id) {
        return Err(SecretError::InvalidProvider(provider_id.into()));
    }
    let file = paths.provider_secret_file(provider_id)?;
    let bytes = match std::fs::read(&file) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io("read", &file)(e)),
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    let parsed: ProviderSecretPayload = serde_json::from_slice(&bytes)
        .map_err(|source| SecretError::Json { path: file, source })?;
    Ok(Some(parsed))
}

/// Remove a provider's stored credential file and any leftover temp files.
pub fn clear_provider_secret(paths: &Paths, provider_id: &str) -> Result<bool, SecretError> {
    if !crate::is_safe_id(provider_id) {
        return Err(SecretError::InvalidProvider(provider_id.into()));
    }
    let dir = paths.provider_secrets_dir();
    let file = paths.provider_secret_file(provider_id)?;
    let prefix = format!("{provider_id}.");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with(&prefix) && s.ends_with(".tmp") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    match std::fs::remove_file(&file) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io("remove", &file)(e)),
    }
}

/// Resolve the active secret and its source for a provider (local stored file
/// takes precedence over environment variable, so UI updates override shell env).
pub fn resolve_provider_secret(
    paths: &Paths,
    provider_id: &str,
) -> (Option<String>, ProviderAuthSource, Option<String>) {
    if let Ok(Some(payload)) = read_provider_secret(paths, provider_id) {
        if let Some(key) = payload.api_key.as_deref().filter(|s| !s.is_empty()) {
            return (
                Some(key.to_string()),
                ProviderAuthSource::Secret,
                Some(masked_hint(key)),
            );
        }
        if let Some(tok) = payload.oauth_token.as_deref().filter(|s| !s.is_empty()) {
            return (
                Some(tok.to_string()),
                ProviderAuthSource::Oauth,
                Some(masked_hint(tok)),
            );
        }
    }
    if let Some(var) = env_var_for_provider(provider_id)
        && let Ok(val) = std::env::var(var)
    {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return (
                Some(trimmed.to_string()),
                ProviderAuthSource::Env,
                Some(masked_hint(trimmed)),
            );
        }
    }
    (None, ProviderAuthSource::None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_store_read_clear_and_mask() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let payload = ProviderSecretPayload {
            api_key: Some("sk-ant-api03-1234567890abcdef".into()),
            ..Default::default()
        };
        store_provider_secret(&paths, "anthropic", &payload).unwrap();
        let got = read_provider_secret(&paths, "anthropic").unwrap().unwrap();
        assert_eq!(
            got.api_key.as_deref(),
            Some("sk-ant-api03-1234567890abcdef")
        );
        assert!(!format!("{got:?}").contains("1234567890"));
        assert_eq!(masked_hint("sk-ant-api03-1234567890abcdef"), "sk-a…cdef");
        assert_eq!(masked_hint("short"), "••••");
        assert!(clear_provider_secret(&paths, "anthropic").unwrap());
        assert!(!clear_provider_secret(&paths, "anthropic").unwrap());
        assert!(read_provider_secret(&paths, "anthropic").unwrap().is_none());
    }

    #[test]
    fn rejects_bad_ids_and_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let bad = ProviderSecretPayload {
            api_key: Some("sk-has space".into()),
            ..Default::default()
        };
        assert!(matches!(
            store_provider_secret(&paths, "openai", &bad),
            Err(SecretError::Malformed)
        ));
        let ok = ProviderSecretPayload {
            api_key: Some("sk-valid-key-12345".into()),
            ..Default::default()
        };
        assert!(matches!(
            store_provider_secret(&paths, "../escape", &ok),
            Err(SecretError::InvalidProvider(_))
        ));
    }
}
