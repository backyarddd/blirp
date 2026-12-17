//! End-to-end integration tests for the native agent harness wired into the
//! `blirp` daemon: provider overview & local secret lifecycle, native session
//! launch + WebSocket `/api/sessions/{id}/ws` streaming + controls + SQLite
//! persistence, and OpenRouter OAuth PKCE start/callback validation.

// Test helpers panic on failure by design.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use axum::Router;
use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use blirp::daemon::{Daemon, DaemonOptions};
use blirp_core::config::{Config, McpServerConfig, McpTransport, ProviderConfig, Summarizer};
use blirp_core::model::{
    AttentionItem, CustomCommandItem, EffortLevel, EngineKind, EventsPage, GitCommitResponse,
    GitStatus, HarnessClientMessage, HarnessEvent, HarnessServerMessage, MentionItem,
    OAuthStartResponse, PermissionMode, ProjectMemory, PromptQueueMode, ProviderAuthSource,
    ProviderInfo, ProvidersOverview, RewindResponse, Session, SessionDetail, SessionMcpOverview,
    SessionStatus, SwitchMode, UploadedFile, UsageSummary, WsTicket,
};
use blirp_core::paths::Paths;
use blirp_core::store::{StoredCheckpoint, StoredTurn};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct TestDaemon {
    daemon: Daemon,
    http: reqwest::Client,
    base: String,
    token: String,
    home: tempfile::TempDir,
}

impl TestDaemon {
    async fn start_with_config(cfg: Option<Config>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::at(home.path());
        if let Some(c) = cfg {
            paths.ensure_dirs().unwrap();
            c.save(&paths.config_file()).unwrap();
        }
        let daemon = Daemon::start(DaemonOptions {
            paths,
            port: Some(0),
            ingest: None,
        })
        .await
        .unwrap();
        Self {
            base: format!("http://127.0.0.1:{}", daemon.port),
            token: daemon.token().to_string(),
            http: reqwest::Client::new(),
            daemon,
            home,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
}

/// Minimal OpenAI-compatible streaming SSE server for testing native harness turns.
async fn start_mock_sse_server() -> (u16, tokio::task::JoinHandle<()>) {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async move {
            let sse = concat!(
                "data: {\"id\":\"cmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello \"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"cmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"from native harness!\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"cmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":17}}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(sse))
                .unwrap()
        }),
    );

    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (port, task)
}

async fn next_harness_msg(ws: &mut Ws, timeout: Duration) -> HarnessServerMessage {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out waiting for harness WS message");
        match tokio::time::timeout(left, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                return serde_json::from_str(&text).unwrap();
            }
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            other => panic!("unexpected WS frame: {other:?}"),
        }
    }
}

#[tokio::test]
async fn providers_overview_and_secret_lifecycle() {
    let td = TestDaemon::start_with_config(None).await;

    let resp = td
        .http
        .get(td.url("/api/providers"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let overview: ProvidersOverview = resp.json().await.unwrap();
    let ids: Vec<&str> = overview.providers.iter().map(|p| p.id.as_str()).collect();
    for expected in [
        "anthropic",
        "openai",
        "deepseek",
        "openrouter",
        "gemini",
        "ollama",
        "codex",
        "claude_code",
        "opencode",
        "copilot",
        "gemini_cli",
    ] {
        assert!(
            ids.contains(&expected),
            "expected provider {expected:?} in {ids:?}"
        );
    }

    let refresh_resp = td
        .http
        .get(td.url("/api/providers?refresh=1"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(refresh_resp.status(), reqwest::StatusCode::OK);
    let refreshed: ProvidersOverview = refresh_resp.json().await.unwrap();
    assert!(!refreshed.providers.is_empty());

    // Store a DeepSeek API key locally.
    let secret_key = "sk-deepseek-test-1234567890abcd";
    let put_resp = td
        .http
        .put(td.url("/api/providers/deepseek/secret"))
        .bearer_auth(&td.token)
        .json(&json!({ "api_key": secret_key }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), reqwest::StatusCode::OK);
    let raw_body = put_resp.text().await.unwrap();
    assert!(
        !raw_body.contains(secret_key),
        "API response must never echo the full secret key"
    );
    let info: ProviderInfo = serde_json::from_str(&raw_body).unwrap();
    assert_eq!(info.id, "deepseek");
    assert!(info.configured);
    assert_eq!(info.auth_source, ProviderAuthSource::Secret);
    assert_eq!(info.auth_hint.as_deref(), Some("sk-d…abcd"));

    // Confirm secret is written to local secret file and NEVER to SQLite.
    let paths = Paths::at(td.home.path());
    assert!(paths.provider_secret_file("deepseek").unwrap().is_file());
    let db_bytes = std::fs::read(paths.db_file()).unwrap();
    let needle = secret_key.as_bytes();
    assert!(
        !db_bytes.windows(needle.len()).any(|w| w == needle),
        "provider secret must never enter SQLite"
    );

    // Clear the stored secret.
    let del_resp = td
        .http
        .delete(td.url("/api/providers/deepseek/secret"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);
    let after: ProviderInfo = del_resp.json().await.unwrap();
    assert_eq!(after.id, "deepseek");
    assert!(!paths.provider_secret_file("deepseek").unwrap().exists());
    assert_ne!(after.auth_source, ProviderAuthSource::Secret);

    td.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_session_ws_streaming_controls_and_persistence() {
    let (mock_port, mock_server) = start_mock_sse_server().await;

    let mut cfg = Config::default();
    cfg.providers.insert(
        "mock_openai".into(),
        ProviderConfig {
            enabled: true,
            base_url: Some(format!("http://127.0.0.1:{mock_port}/v1")),
            default_model: Some("mock-model-a".into()),
            command: None,
            args: Vec::new(),
        },
    );
    let td = TestDaemon::start_with_config(Some(cfg)).await;
    let workdir = tempfile::tempdir().unwrap();

    // Launch a native harness session.
    let launch_resp = td
        .http
        .post(td.url("/api/sessions"))
        .bearer_auth(&td.token)
        .json(&json!({
            "cwd": workdir.path().to_string_lossy(),
            "engine_kind": "native",
            "provider_id": "mock_openai",
            "model_id": "mock-model-a",
            "inject_memory": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(launch_resp.status(), reqwest::StatusCode::CREATED);
    let session: Session = launch_resp.json().await.unwrap();
    assert_eq!(session.engine_kind, EngineKind::Native);
    assert_eq!(session.provider_id.as_deref(), Some("mock_openai"));
    assert_eq!(session.model_id.as_deref(), Some("mock-model-a"));

    // Uploads work for live harness sessions too.
    let upload_resp = td
        .http
        .post(td.url(&format!(
            "/api/sessions/{}/uploads?name=note.txt",
            session.id
        )))
        .bearer_auth(&td.token)
        .body("attached file content")
        .send()
        .await
        .unwrap();
    assert_eq!(upload_resp.status(), reqwest::StatusCode::CREATED);

    // Mint a single-use WS ticket and connect to `/api/sessions/{id}/ws`.
    let ws_path = format!("/api/sessions/{}/ws", session.id);
    let ticket_resp = td
        .http
        .post(td.url("/api/ws-ticket"))
        .bearer_auth(&td.token)
        .json(&json!({ "path": ws_path }))
        .send()
        .await
        .unwrap();
    assert_eq!(ticket_resp.status(), reqwest::StatusCode::OK);
    let ticket: WsTicket = ticket_resp.json().await.unwrap();

    let ws_url = format!(
        "ws://127.0.0.1:{}{ws_path}?ticket={}",
        td.daemon.port, ticket.ticket
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

    // First frame must be Snapshot.
    let first = next_harness_msg(&mut ws, Duration::from_secs(10)).await;
    match first {
        HarnessServerMessage::Snapshot {
            session: snap_session,
            ..
        } => {
            assert_eq!(snap_session.id, session.id);
            assert_eq!(snap_session.engine_kind, EngineKind::Native);
        }
        other => panic!("expected Snapshot, got {other:?}"),
    }

    // Send a prompt and stream until TurnFinished.
    let send_prompt = HarnessClientMessage::SendPrompt {
        text: "Say hello".into(),
        attachments: Vec::new(),
        mode: PromptQueueMode::Queue,
    };
    ws.send(Message::Text(
        serde_json::to_string(&send_prompt).unwrap().into(),
    ))
    .await
    .unwrap();

    let mut combined_text = String::new();
    let mut saw_usage = false;
    let mut saw_finished = false;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !saw_finished && Instant::now() < deadline {
        let msg = next_harness_msg(&mut ws, Duration::from_secs(10)).await;
        if let HarnessServerMessage::Event { entry } = msg {
            match entry.event {
                HarnessEvent::TextDelta { text, .. } => combined_text.push_str(&text),
                HarnessEvent::UsageUpdated {
                    tokens_in,
                    tokens_out,
                    ..
                } => {
                    assert_eq!(tokens_in, 42);
                    assert_eq!(tokens_out, 17);
                    saw_usage = true;
                }
                HarnessEvent::TurnFinished { .. } => {
                    saw_finished = true;
                }
                HarnessEvent::Error { message, .. } => {
                    panic!("unexpected harness error: {message}");
                }
                _ => {}
            }
        }
    }
    assert!(saw_finished, "did not receive TurnFinished");
    assert!(saw_usage, "did not receive UsageUpdated");
    assert_eq!(combined_text, "Hello from native harness!");

    // Verify tokens and events persisted in SQLite.
    let detail: SessionDetail = td
        .http
        .get(td.url(&format!("/api/sessions/{}", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail.session.tokens_in, 42);
    assert_eq!(detail.session.tokens_out, 17);

    let events: EventsPage = td
        .http
        .get(td.url(&format!("/api/sessions/{}/events", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        events.items.iter().any(|e| e.text.contains("Say hello")),
        "expected persisted user event"
    );
    assert!(
        events
            .items
            .iter()
            .any(|e| e.text.contains("Hello from native harness!")),
        "expected persisted assistant event"
    );

    // Test SwitchModel, SetEffort, and SetPermissionMode over WS.
    for msg in [
        HarnessClientMessage::SwitchModel {
            provider_id: "mock_openai".into(),
            model_id: "mock-model-b".into(),
        },
        HarnessClientMessage::SetEffort {
            effort: EffortLevel::Low,
        },
        HarnessClientMessage::SetPermissionMode {
            mode: PermissionMode::AutoEdit,
        },
    ] {
        ws.send(Message::Text(serde_json::to_string(&msg).unwrap().into()))
            .await
            .unwrap();
    }

    let mut saw_switched = false;
    let mut saw_effort = false;
    let mut saw_perm = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(saw_switched && saw_effort && saw_perm) && Instant::now() < deadline {
        let msg = next_harness_msg(&mut ws, Duration::from_secs(5)).await;
        if let HarnessServerMessage::Event { entry } = msg {
            match entry.event {
                HarnessEvent::ModelSwitched {
                    to_provider,
                    to_model,
                    mode,
                    ..
                } => {
                    assert_eq!(to_provider, "mock_openai");
                    assert_eq!(to_model, "mock-model-b");
                    assert_eq!(mode, SwitchMode::NativeIr);
                    saw_switched = true;
                }
                HarnessEvent::EffortChanged { effort } => {
                    assert_eq!(effort, EffortLevel::Low);
                    saw_effort = true;
                }
                HarnessEvent::PermissionModeChanged { mode } => {
                    assert_eq!(mode, PermissionMode::AutoEdit);
                    saw_perm = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_switched && saw_effort && saw_perm);

    // Stop the session via HTTP API.
    let stop_resp = td
        .http
        .post(td.url(&format!("/api/sessions/{}/stop", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(stop_resp.status(), reqwest::StatusCode::ACCEPTED);

    let after_stop: SessionDetail = td
        .http
        .get(td.url(&format!("/api/sessions/{}", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_stop.session.status, SessionStatus::Completed);
    assert!(after_stop.session.stopped_by_user);
    assert_eq!(after_stop.session.model_id.as_deref(), Some("mock-model-b"));
    assert_eq!(after_stop.session.effort, Some(EffortLevel::Low));
    assert_eq!(
        after_stop.session.permission_mode,
        Some(PermissionMode::AutoEdit)
    );

    let _ = ws.close(None).await;

    // Viewing the stopped harness session over WS returns historical Snapshot + Exit
    // without resurrecting its status back to Idle.
    let hist_ticket: WsTicket = td
        .http
        .post(td.url("/api/ws-ticket"))
        .bearer_auth(&td.token)
        .json(&json!({ "path": ws_path }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hist_url = format!(
        "ws://127.0.0.1:{}{ws_path}?ticket={}",
        td.daemon.port, hist_ticket.ticket
    );
    let (mut hist_ws, _) = tokio_tungstenite::connect_async(&hist_url).await.unwrap();
    let hist_snap = next_harness_msg(&mut hist_ws, Duration::from_secs(5)).await;
    match hist_snap {
        HarnessServerMessage::Snapshot {
            session: s, events, ..
        } => {
            assert_eq!(s.status, SessionStatus::Completed);
            assert!(
                events.iter().any(|e| matches!(
                    &e.event,
                    HarnessEvent::TextDelta { text, .. } if text.contains("Hello from native harness!")
                )),
                "expected reconstructed assistant history in snapshot"
            );
        }
        other => panic!("expected historical Snapshot, got {other:?}"),
    }
    let hist_exit = next_harness_msg(&mut hist_ws, Duration::from_secs(5)).await;
    assert!(
        matches!(
            hist_exit,
            HarnessServerMessage::Exit {
                status: SessionStatus::Completed
            }
        ),
        "expected Exit(Completed), got {hist_exit:?}"
    );
    let _ = hist_ws.close(None).await;

    let still_stopped: SessionDetail = td
        .http
        .get(td.url(&format!("/api/sessions/{}", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(still_stopped.session.status, SessionStatus::Completed);

    mock_server.abort();
    td.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn openrouter_oauth_pkce_start_and_invalid_state_rejected() {
    let td = TestDaemon::start_with_config(None).await;

    let start_resp = td
        .http
        .post(td.url("/api/providers/openrouter/oauth/start"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), reqwest::StatusCode::OK);
    let started: OAuthStartResponse = start_resp.json().await.unwrap();
    assert!(
        started
            .authorize_url
            .starts_with("https://openrouter.ai/auth?")
    );
    assert!(started.authorize_url.contains("code_challenge_method=S256"));
    assert!(started.authorize_url.contains("code_challenge="));
    assert!(!started.state.is_empty());

    // Callback without Authorization header (as a browser redirect arrives)
    // must reach the handler and return 400 for an invalid CSRF state.
    let cb_resp = td
        .http
        .get(td.url("/api/providers/openrouter/oauth/callback?state=bogus-state&code=fake-code"))
        .send()
        .await
        .unwrap();
    assert_eq!(cb_resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let html = cb_resp.text().await.unwrap();
    assert!(html.contains("Invalid or expired OAuth state"));

    td.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn harness_media_serving_and_memory_distill_end_to_end() {
    // Mock OpenAI-compatible SSE server that answers a valid distill JSON object.
    let distill_json = json!({
        "title": "Harden token verification",
        "summary": "Replaced direct string equality with constant-time comparison and verified with tests.",
        "decisions": [{
            "title": "Use constant-time comparison for bearer tokens",
            "body": "Prevents timing side-channel leaks during authentication checks."
        }],
        "open_threads": [],
        "resolved_record_ids": [],
        "gotchas": [],
        "files": ["src_auth.ts"],
        "brief_md": "# Demo Project\n\nUses constant-time token checks in `src_auth.ts`."
    })
    .to_string();

    let sse_reply = format!(
        "data: {}\n\n\
         data: {}\n\n\
         data: [DONE]\n\n",
        json!({
            "choices": [{ "index": 0, "delta": { "content": distill_json } }]
        }),
        json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 120, "completion_tokens": 60 }
        }),
    );

    let mock_app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let body = sse_reply.clone();
            async move {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(body))
                    .unwrap()
            }
        }),
    );
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let mock_port = listener.local_addr().unwrap().port();
    let mock_server = tokio::spawn(async move {
        axum::serve(listener, mock_app).await.unwrap();
    });

    let mut cfg = Config::default();
    cfg.harness.default_provider = "mock_distill".into();
    cfg.harness.default_model = "mock-distill-1".into();
    cfg.memory.summarizer = Summarizer::Native;
    cfg.providers.insert(
        "mock_distill".into(),
        ProviderConfig {
            enabled: true,
            base_url: Some(format!("http://127.0.0.1:{mock_port}/v1")),
            default_model: Some("mock-distill-1".into()),
            ..Default::default()
        },
    );

    let td = TestDaemon::start_with_config(Some(cfg)).await;
    let parent_dir = tempfile::tempdir().unwrap();
    let work = parent_dir.path().join("project");
    std::fs::create_dir_all(&work).unwrap();
    // Write a workspace PNG, a non-media file, and an outside-workspace PNG.
    let png_bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    std::fs::write(work.join("diagram.png"), png_bytes).unwrap();
    std::fs::write(work.join("code.rs"), "fn main() {}").unwrap();
    std::fs::write(parent_dir.path().join("outside.png"), png_bytes).unwrap();

    // Machine providers endpoint works for self.
    let machine_id = td.daemon.state.machine.id.clone();
    let mp_resp = td
        .http
        .get(td.url(&format!("/api/machines/{machine_id}/providers")))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(mp_resp.status(), reqwest::StatusCode::OK);
    let mp: ProvidersOverview = mp_resp.json().await.unwrap();
    assert!(mp.providers.iter().any(|p| p.id == "mock_distill"));

    // Launch native harness session and run one turn so events exist to distill.
    let launch_resp = td
        .http
        .post(td.url("/api/sessions"))
        .bearer_auth(&td.token)
        .json(&json!({
            "agent": "mock_distill",
            "engine_kind": "native",
            "provider_id": "mock_distill",
            "model_id": "mock-distill-1",
            "cwd": work.display().to_string(),
            "prompt": "Harden token verification in src_auth.ts"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(launch_resp.status(), reqwest::StatusCode::CREATED);
    let session: Session = launch_resp.json().await.unwrap();

    // Upload a PNG attachment and verify GET /api/sessions/{id}/media serves both uploaded & workspace PNGs.
    let up_resp = td
        .http
        .post(td.url(&format!(
            "/api/sessions/{}/uploads?name=shot.png",
            session.id
        )))
        .bearer_auth(&td.token)
        .body(png_bytes.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(up_resp.status(), reqwest::StatusCode::CREATED);
    let uploaded: UploadedFile = up_resp.json().await.unwrap();

    let media_url = |p: &str| {
        reqwest::Url::parse_with_params(
            &td.url(&format!("/api/sessions/{}/media", session.id)),
            &[("path", p)],
        )
        .unwrap()
    };

    let media_up = td
        .http
        .get(media_url(&uploaded.path))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(media_up.status(), reqwest::StatusCode::OK);
    assert_eq!(
        media_up
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(media_up.bytes().await.unwrap().as_ref(), png_bytes);

    let media_ws = td
        .http
        .get(media_url("diagram.png"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(media_ws.status(), reqwest::StatusCode::OK);
    assert_eq!(media_ws.bytes().await.unwrap().as_ref(), png_bytes);

    // Reject non-media extension (.rs), allow local admin outside-cwd PNGs,
    // and still block blirp's own secret files.
    let bad_ext = td
        .http
        .get(media_url("code.rs"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ext.status(), reqwest::StatusCode::BAD_REQUEST);

    let outside = td
        .http
        .get(media_url("../outside.png"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(outside.status(), reqwest::StatusCode::OK);
    assert_eq!(outside.bytes().await.unwrap().as_ref(), png_bytes);

    let secrets_dir = td.daemon.state.paths.secrets_dir();
    std::fs::create_dir_all(&secrets_dir).unwrap();
    let secret_png = secrets_dir.join("leak.png");
    std::fs::write(&secret_png, png_bytes).unwrap();
    let secret_resp = td
        .http
        .get(media_url(&secret_png.display().to_string()))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(secret_resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Wait for the initial turn to finish writing events before distilling.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let evs: EventsPage = td
            .http
            .get(td.url(&format!("/api/sessions/{}/events", session.id)))
            .bearer_auth(&td.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if evs.items.len() >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for harness turn events"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Trigger manual distill via API and wait for summary + brief + decision record.
    let distill_resp = td
        .http
        .post(td.url(&format!("/api/sessions/{}/distill", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(distill_resp.status(), reqwest::StatusCode::ACCEPTED);

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut distilled = false;
    while Instant::now() < deadline {
        let detail: SessionDetail = td
            .http
            .get(td.url(&format!("/api/sessions/{}", session.id)))
            .bearer_auth(&td.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if detail
            .session
            .summary
            .as_ref()
            .and_then(|v| v.get("summary"))
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.contains("constant-time"))
        {
            distilled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        distilled,
        "native summarizer did not distill harness session"
    );

    let mem: ProjectMemory = td
        .http
        .get(td.url(&format!("/api/projects/{}/memory", session.project_id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        mem.brief
            .as_ref()
            .is_some_and(|b| b.body_md.contains("constant-time")),
        "expected distilled project brief"
    );
    assert!(
        mem.records
            .iter()
            .any(|r| r.title.contains("constant-time")),
        "expected distilled decision record"
    );

    mock_server.abort();
    td.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn harness_new_endpoints_end_to_end() {
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = repo_dir.path();

    let run_git = |args: &[&str]| {
        let out = blirp_core::process::command("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "init.defaultBranch=main",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_git(&["init"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join("README.md"), "# Test Repo\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-m", "initial commit"]);

    std::fs::create_dir_all(repo.join(".blirp/commands")).unwrap();
    std::fs::write(
        repo.join(".blirp/commands/audit.md"),
        "---\ndescription: Audit repo\n---\nAudit the repository for bugs.\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo.join(".blirp/skills/my-skill")).unwrap();
    std::fs::write(
        repo.join(".blirp/skills/my-skill/SKILL.md"),
        "---\nname: my-skill\ndescription: Helper skill\n---\nRun helper checks.\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo.join(".agents/skills/foreign-skill")).unwrap();
    std::fs::write(
        repo.join(".agents/skills/foreign-skill/SKILL.md"),
        "---\nname: foreign-skill\ndescription: Ignored non-blirp skill\n---\nIgnored.\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/hello.rs"), "pub fn hi() {}\n").unwrap();

    let mut cfg = Config::default();
    cfg.providers.insert(
        "mock_openai".into(),
        ProviderConfig {
            enabled: true,
            base_url: Some("http://127.0.0.1:9/v1".into()),
            default_model: Some("mock-model-a".into()),
            ..Default::default()
        },
    );
    let td = TestDaemon::start_with_config(Some(cfg)).await;

    let launch_resp = td
        .http
        .post(td.url("/api/sessions"))
        .bearer_auth(&td.token)
        .json(&json!({
            "cwd": repo.to_string_lossy(),
            "engine_kind": "native",
            "provider_id": "mock_openai",
            "model_id": "mock-model-a",
            "inject_memory": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(launch_resp.status(), reqwest::StatusCode::CREATED);
    let session: Session = launch_resp.json().await.unwrap();

    // Seed spend + waiting status to verify /api/usage and /api/attention.
    td.daemon
        .state
        .store
        .modify_session(&session.id, |s| {
            s.cost_usd = 1.25;
            s.status = SessionStatus::Waiting;
        })
        .unwrap();

    // Seed an active memory record for /mentions.
    let rec_resp = td
        .http
        .post(td.url(&format!("/api/projects/{}/records", session.project_id)))
        .bearer_auth(&td.token)
        .json(&json!({
            "kind": "decision",
            "title": "Prefer zero-copy parsing",
            "body": "Avoid intermediate allocations on hot paths."
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rec_resp.status(), reqwest::StatusCode::CREATED);

    // 1. GET /api/usage
    let usage_resp = td
        .http
        .get(td.url("/api/usage"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(usage_resp.status(), reqwest::StatusCode::OK);
    let usage: UsageSummary = usage_resp.json().await.unwrap();
    assert!(usage.today_usd >= 1.25);
    assert!(usage.week_usd >= 1.25);
    assert!(usage.total_usd >= 1.25);
    assert!(usage.sessions_today >= 1);

    // 2. GET /api/attention
    let attn_resp = td
        .http
        .get(td.url("/api/attention"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(attn_resp.status(), reqwest::StatusCode::OK);
    let attn: Vec<AttentionItem> = attn_resp.json().await.unwrap();
    assert!(
        attn.iter()
            .any(|i| i.session_id == session.id && i.status == SessionStatus::Waiting),
        "expected waiting session in /api/attention: {attn:?}"
    );

    // 3. GET /api/sessions/{id}/mentions
    let mentions_q_resp = td
        .http
        .get(td.url(&format!("/api/sessions/{}/mentions?q=hello", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(mentions_q_resp.status(), reqwest::StatusCode::OK);
    let mentions_q: Vec<MentionItem> = mentions_q_resp.json().await.unwrap();
    assert!(
        mentions_q
            .iter()
            .any(|m| m.kind == "file" && m.value == "src/hello.rs"),
        "expected src/hello.rs in mentions: {mentions_q:?}"
    );

    let mentions_all: Vec<MentionItem> = td
        .http
        .get(td.url(&format!("/api/sessions/{}/mentions", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        mentions_all
            .iter()
            .any(|m| m.kind == "skill" && m.label == "my-skill"),
        "expected skill mention: {mentions_all:?}"
    );
    assert!(
        !mentions_all
            .iter()
            .any(|m| m.kind == "skill" && m.label == "foreign-skill"),
        "non-blirp .agents/skills must be ignored: {mentions_all:?}"
    );
    assert!(
        mentions_all
            .iter()
            .any(|m| m.kind == "memory" && m.label.contains("zero-copy")),
        "expected memory mention: {mentions_all:?}"
    );

    // 4. GET /api/sessions/{id}/commands
    let cmds_resp = td
        .http
        .get(td.url(&format!("/api/sessions/{}/commands", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(cmds_resp.status(), reqwest::StatusCode::OK);
    let cmds: Vec<CustomCommandItem> = cmds_resp.json().await.unwrap();
    assert!(cmds.iter().any(|c| c.name == "/audit"), "cmds: {cmds:?}");
    assert!(cmds.iter().any(|c| c.name == "/my-skill"), "cmds: {cmds:?}");

    // 5. POST /api/sessions/{id}/git/stage + POST /api/sessions/{id}/git/commit
    let stage_resp = td
        .http
        .post(td.url(&format!("/api/sessions/{}/git/stage", session.id)))
        .bearer_auth(&td.token)
        .json(&json!({ "paths": ["src/hello.rs"], "unstage": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(stage_resp.status(), reqwest::StatusCode::OK);
    let git_status: GitStatus = stage_resp.json().await.unwrap();
    assert!(
        git_status
            .entries
            .iter()
            .any(|e| e.path == "src/hello.rs" && e.index == "A"),
        "expected src/hello.rs staged: {git_status:?}"
    );

    let commit_resp = td
        .http
        .post(td.url(&format!("/api/sessions/{}/git/commit", session.id)))
        .bearer_auth(&td.token)
        .json(&json!({ "message": "add hello", "paths": [], "push": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(commit_resp.status(), reqwest::StatusCode::OK);
    let committed: GitCommitResponse = commit_resp.json().await.unwrap();
    assert!(!committed.commit_sha.is_empty());
    assert!(!committed.pushed);

    // 6. POST /api/sessions/{id}/rewind
    for seq in 0..=1 {
        td.daemon
            .state
            .store
            .append_harness_turn(&StoredTurn {
                session_id: session.id.clone(),
                turn_seq: seq,
                segment_id: "seg-1".into(),
                engine_kind: "native".into(),
                provider_id: "mock_openai".into(),
                model_id: "mock-model-a".into(),
                role: if seq == 0 {
                    "user".into()
                } else {
                    "assistant".into()
                },
                canonical_json: json!({
                    "role": if seq == 0 { "user" } else { "assistant" },
                    "parts": [{ "type": "text", "text": format!("turn {seq}") }]
                })
                .to_string(),
                created_at: 1000 + seq,
            })
            .unwrap();
    }
    td.daemon
        .state
        .store
        .insert_harness_checkpoint(&StoredCheckpoint {
            id: "cp-rewind-1".into(),
            session_id: session.id.clone(),
            turn_seq: 1,
            path: "src/hello.rs".into(),
            pre_hash: Some("pre".into()),
            pre_blob: Some(b"pub fn original() {}\n".to_vec()),
            post_hash: Some("post".into()),
            created_at: 2000,
        })
        .unwrap();
    std::fs::write(repo.join("src/hello.rs"), "pub fn modified() {}\n").unwrap();

    let rewind_resp = td
        .http
        .post(td.url(&format!("/api/sessions/{}/rewind", session.id)))
        .bearer_auth(&td.token)
        .json(&json!({
            "target_turn_seq": 0,
            "restore_code": true,
            "restore_chat": true,
            "fork": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rewind_resp.status(), reqwest::StatusCode::OK);
    let rewound: RewindResponse = rewind_resp.json().await.unwrap();
    assert_eq!(rewound.session_id, session.id);
    assert_eq!(rewound.removed_turns, 1);
    assert!(rewound.restored_files.iter().any(|p| p == "src/hello.rs"));
    assert_eq!(
        std::fs::read_to_string(repo.join("src/hello.rs")).unwrap(),
        "pub fn original() {}\n"
    );

    td.daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_mcp_overview_and_reconnect_endpoints() {
    let workdir = tempfile::tempdir().unwrap();
    let work = workdir.path();
    std::fs::create_dir_all(work.join(".blirp")).unwrap();
    std::fs::write(
        work.join(".blirp/mcp.json"),
        r#"{
            "mcpServers": {
                "proj-mcp": {
                    "command": "blirp_nonexistent_project_mcp_bin_xyz",
                    "args": ["--stdio"],
                    "env": { "TOP_SECRET": "do-not-leak-me" }
                }
            }
        }"#,
    )
    .unwrap();

    let mut global_env = std::collections::BTreeMap::new();
    global_env.insert("GLOBAL_SECRET".to_string(), "never-expose".to_string());
    let mut cfg = Config::default();
    cfg.providers.insert(
        "mock_openai".into(),
        ProviderConfig {
            enabled: true,
            base_url: Some("http://127.0.0.1:9/v1".into()),
            default_model: Some("mock-model-a".into()),
            ..Default::default()
        },
    );
    cfg.mcp.servers.push(McpServerConfig {
        name: "global-mcp".into(),
        enabled: false,
        transport: McpTransport::StreamableHttp,
        command: None,
        args: Vec::new(),
        url: Some("https://mcp.example.invalid/global".into()),
        env: global_env,
    });

    let td = TestDaemon::start_with_config(Some(cfg)).await;

    // 1. Unknown session returns 404 on GET /api/sessions/{id}/mcp.
    let not_found = td
        .http
        .get(td.url("/api/sessions/does-not-exist/mcp"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(not_found.status(), reqwest::StatusCode::NOT_FOUND);

    // 2. Launch a session in workdir.
    let launch_resp = td
        .http
        .post(td.url("/api/sessions"))
        .bearer_auth(&td.token)
        .json(&json!({
            "cwd": work.to_string_lossy(),
            "engine_kind": "native",
            "provider_id": "mock_openai",
            "model_id": "mock-model-a",
            "inject_memory": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(launch_resp.status(), reqwest::StatusCode::CREATED);
    let session: Session = launch_resp.json().await.unwrap();

    // 3. Untrusted project: GET /api/sessions/{id}/mcp returns global + untrusted project server.
    let mcp_resp = td
        .http
        .get(td.url(&format!("/api/sessions/{}/mcp", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(mcp_resp.status(), reqwest::StatusCode::OK);
    let raw_mcp = mcp_resp.text().await.unwrap();
    assert!(!raw_mcp.contains("do-not-leak-me"));
    assert!(!raw_mcp.contains("never-expose"));
    let overview: SessionMcpOverview = serde_json::from_str(&raw_mcp).unwrap();
    assert!(!overview.project_trusted);
    assert_eq!(
        overview.project_config_path.as_deref(),
        Some(".blirp/mcp.json")
    );
    assert_eq!(overview.servers.len(), 2);

    let global_srv = overview
        .servers
        .iter()
        .find(|s| s.name == "global-mcp")
        .unwrap();
    assert_eq!(global_srv.source, "global");
    assert!(global_srv.trusted);
    assert_eq!(global_srv.target, "https://mcp.example.invalid/global");

    let proj_srv = overview
        .servers
        .iter()
        .find(|s| s.name == "proj-mcp")
        .unwrap();
    assert_eq!(proj_srv.source, ".blirp/mcp.json");
    assert!(!proj_srv.trusted);
    assert_eq!(
        proj_srv.target,
        "blirp_nonexistent_project_mcp_bin_xyz --stdio"
    );

    // 4. Trust the project via PATCH /api/settings and reconnect via POST /api/sessions/{id}/mcp/reconnect.
    let mut updated_cfg = td.daemon.state.config();
    updated_cfg
        .harness
        .trusted_mcp_projects
        .push(work.to_string_lossy().into_owned());
    let patch_resp = td
        .http
        .patch(td.url("/api/settings"))
        .bearer_auth(&td.token)
        .json(&json!({ "config": updated_cfg }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), reqwest::StatusCode::OK);

    let reconnect_resp = td
        .http
        .post(td.url(&format!("/api/sessions/{}/mcp/reconnect", session.id)))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(reconnect_resp.status(), reqwest::StatusCode::OK);
    let reconnected: SessionMcpOverview = reconnect_resp.json().await.unwrap();
    assert!(reconnected.project_trusted);
    let proj_after = reconnected
        .servers
        .iter()
        .find(|s| s.name == "proj-mcp")
        .unwrap();
    assert!(proj_after.trusted);
    assert!(!proj_after.connected);
    assert!(proj_after.error.is_some());

    // 5. GET /api/usage serializes expanded providers & quotas arrays cleanly.
    td.daemon
        .state
        .store
        .modify_session(&session.id, |s| {
            s.tokens_in = 1234;
            s.tokens_out = 567;
            s.cache_read_tokens = 200;
            s.cost_usd = 0.75;
        })
        .unwrap();

    let usage_resp = td
        .http
        .get(td.url("/api/usage"))
        .bearer_auth(&td.token)
        .send()
        .await
        .unwrap();
    assert_eq!(usage_resp.status(), reqwest::StatusCode::OK);
    let usage_val: serde_json::Value = usage_resp.json().await.unwrap();
    assert!(usage_val["providers"].is_array());
    assert!(usage_val["quotas"].is_array());
    let usage: UsageSummary = serde_json::from_value(usage_val).unwrap();
    let mock_provider = usage
        .providers
        .iter()
        .find(|p| p.provider_id == "mock_openai")
        .expect("expected mock_openai in UsageSummary.providers");
    assert_eq!(mock_provider.engine_kind, EngineKind::Native);
    assert_eq!(mock_provider.tokens_in, 1234);
    assert_eq!(mock_provider.tokens_out, 567);
    assert_eq!(mock_provider.cache_read_tokens, 200);
    assert!((mock_provider.total_usd - 0.75).abs() < 1e-9);

    td.daemon.shutdown().await.unwrap();
}
