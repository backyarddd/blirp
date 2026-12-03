//! OpenRouter OAuth PKCE (S256) flow store and key exchange.

use blirp_core::model::OAuthStartResponse;
use blirp_core::paths::Paths;
use blirp_core::secrets::{ProviderSecretPayload, store_provider_secret};
use data_encoding::BASE64URL_NOPAD;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const OPENROUTER_AUTH_URL: &str = "https://openrouter.ai/auth";
const OPENROUTER_KEYS_URL: &str = "https://openrouter.ai/api/v1/auth/keys";
const FLOW_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("failed to generate random PKCE bytes: {0}")]
    Random(String),
    #[error("unknown or expired OAuth state")]
    InvalidState,
    #[error("OpenRouter OAuth exchange failed: {0}")]
    Exchange(String),
    #[error("failed to store provider secret: {0}")]
    Secret(#[from] blirp_core::secrets::SecretError),
}

#[derive(Debug, Clone)]
struct PendingFlow {
    code_verifier: String,
    created_at: Instant,
}

/// Derive the RFC 7636 PKCE S256 `code_challenge` from `code_verifier`:
/// `BASE64URL-NOPAD(SHA256(ASCII(code_verifier)))`.
pub fn pkce_s256_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    BASE64URL_NOPAD.encode(digest.as_slice())
}

/// Percent-encode a query parameter value (RFC 3986 unreserved characters kept).
fn encode_query_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// In-memory store for pending OpenRouter OAuth PKCE login flows.
#[derive(Debug, Default)]
pub struct OAuthFlowStore {
    flows: Mutex<HashMap<String, PendingFlow>>,
}

impl OAuthFlowStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a new OpenRouter OAuth PKCE flow for `callback_url`, returning the
    /// browser `authorize_url` and CSRF `state`.
    pub fn start_openrouter(&self, callback_url: &str) -> Result<OAuthStartResponse, OAuthError> {
        let verifier =
            blirp_core::random_hex::<32>().map_err(|e| OAuthError::Random(e.to_string()))?;
        let state =
            blirp_core::random_hex::<16>().map_err(|e| OAuthError::Random(e.to_string()))?;
        let challenge = pkce_s256_challenge(&verifier);

        let callback_with_state = if callback_url.contains('?') {
            format!("{callback_url}&state={state}")
        } else {
            format!("{callback_url}?state={state}")
        };

        let authorize_url = format!(
            "{OPENROUTER_AUTH_URL}?callback_url={}&code_challenge={}&code_challenge_method=S256",
            encode_query_component(&callback_with_state),
            encode_query_component(&challenge),
        );

        let mut guard = self.flows.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        guard.retain(|_, flow| now.duration_since(flow.created_at) < FLOW_TTL);
        guard.insert(
            state.clone(),
            PendingFlow {
                code_verifier: verifier,
                created_at: now,
            },
        );

        Ok(OAuthStartResponse {
            authorize_url,
            state,
        })
    }

    /// Complete the OpenRouter PKCE flow by exchanging `code` with OpenRouter's
    /// `/api/v1/auth/keys` endpoint and saving the resulting key locally.
    pub async fn complete_openrouter(
        &self,
        client: &reqwest::Client,
        paths: &Paths,
        state: &str,
        code: &str,
    ) -> Result<(), OAuthError> {
        self.complete_openrouter_at(client, paths, OPENROUTER_KEYS_URL, state, code)
            .await
    }

    /// Testable variant allowing an explicit token exchange endpoint URL.
    pub async fn complete_openrouter_at(
        &self,
        client: &reqwest::Client,
        paths: &Paths,
        exchange_url: &str,
        state: &str,
        code: &str,
    ) -> Result<(), OAuthError> {
        let pending = {
            let mut guard = self.flows.lock().unwrap_or_else(PoisonError::into_inner);
            guard.remove(state)
        };
        let Some(flow) = pending else {
            return Err(OAuthError::InvalidState);
        };
        if Instant::now().duration_since(flow.created_at) >= FLOW_TTL {
            return Err(OAuthError::InvalidState);
        }

        let body = serde_json::json!({
            "code": code,
            "code_verifier": flow.code_verifier,
            "code_challenge_method": "S256",
        });

        let resp = client
            .post(exchange_url)
            .timeout(Duration::from_secs(20))
            .json(&body)
            .send()
            .await
            .map_err(|e| OAuthError::Exchange(e.to_string()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(OAuthError::Exchange(format!("HTTP {status}: {text}")));
        }

        #[derive(Deserialize)]
        struct ExchangeResp {
            key: String,
        }
        let parsed: ExchangeResp = resp
            .json()
            .await
            .map_err(|e| OAuthError::Exchange(format!("invalid response JSON: {e}")))?;

        let payload = ProviderSecretPayload {
            oauth_token: Some(parsed.key),
            ..Default::default()
        };
        store_provider_secret(paths, "openrouter", &payload)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc_7636_vector() {
        // RFC 7636 Appendix B test vector:
        // verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
        // challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        let challenge = pkce_s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn start_openrouter_builds_authorize_url_and_tracks_state() {
        let store = OAuthFlowStore::new();
        let res = store
            .start_openrouter("http://127.0.0.1:47770/api/providers/openrouter/oauth/callback")
            .unwrap();
        assert!(res.authorize_url.starts_with("https://openrouter.ai/auth?"));
        assert!(res.authorize_url.contains("code_challenge_method=S256"));
        assert!(res.authorize_url.contains("code_challenge="));
        assert!(!res.state.is_empty());
    }
}
