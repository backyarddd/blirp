//! Headless one-shot `blirp run` CLI subcommand backed by a local `HarnessManager`.

use anyhow::{Context as _, bail};
use blirp_agent::{HarnessManager, StartHarnessSession};
use blirp_core::config::Config;
use blirp_core::model::{
    ApprovalDecision, EngineKind, HarnessEvent, Machine, PermissionMode, PromptQueueMode, Session,
    SessionOrigin, SessionStatus, StopReason,
};
use blirp_core::paths::Paths;
use blirp_core::store::{MACHINE_ID_KEY, NonProjectDirs, Store};
use serde_json::json;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;

#[derive(clap::Args)]
pub struct RunArgs {
    /// Prompt to execute in a standalone harness session.
    pub prompt: String,
    /// Working directory for the session (defaults to the current directory).
    #[arg(long)]
    pub dir: Option<PathBuf>,
    /// Provider id (defaults to `harness.default_provider`).
    #[arg(long)]
    pub provider: Option<String>,
    /// Model id (defaults to `harness.default_model`).
    #[arg(long)]
    pub model: Option<String>,
    /// Permission mode (`plan`, `ask`, `auto_edit`, `bypass`).
    #[arg(long, default_value = "auto_edit")]
    pub mode: String,
    /// Emit a single JSON summary object instead of streaming text.
    #[arg(long)]
    pub json: bool,
}

pub(crate) fn resolve_machine_id(store: &Store, config: &Config) -> anyhow::Result<String> {
    let id = match store.get_setting(MACHINE_ID_KEY)? {
        Some(serde_json::Value::String(existing)) if !existing.trim().is_empty() => existing,
        _ => "local".to_string(),
    };
    let machine = Machine {
        id: id.clone(),
        name: config.machine.name.clone(),
        os: std::env::consts::OS.to_string(),
        role: config.sync.role,
        last_seen: blirp_core::now_ms(),
        revoked: false,
    };
    store.upsert_machine(&machine)?;
    Ok(id)
}

pub async fn run(paths: &Paths, args: RunArgs) -> anyhow::Result<ExitCode> {
    if args.prompt.trim().is_empty() {
        bail!("prompt must not be empty");
    }
    let permission_mode: PermissionMode = args.mode.parse().map_err(|_| {
        anyhow::anyhow!(
            "invalid permission mode `{}` (expected plan, ask, auto_edit, or bypass)",
            args.mode
        )
    })?;

    let cwd = match args.dir {
        Some(d) => dunce::canonicalize(&d)
            .with_context(|| format!("cannot access directory {}", d.display()))?,
        None => std::env::current_dir().context("determine current directory")?,
    };
    if !cwd.is_dir() {
        bail!("{} is not a directory", cwd.display());
    }

    paths.ensure_dirs()?;
    let config = Config::load_or_init(&paths.config_file())?;
    let store = Arc::new(
        Store::open(&paths.db_file())
            .with_context(|| format!("open database {}", paths.db_file().display()))?,
    );
    let machine_id = resolve_machine_id(&store, &config)?;

    let dirs = NonProjectDirs::launch().with_workspaces(&paths.workspaces_dir());
    let resolved = store.resolve_project_with(&machine_id, &config.machine.name, &cwd, &dirs)?;

    let provider_id = args
        .provider
        .unwrap_or_else(|| config.harness.default_provider.clone());
    let model_id = args
        .model
        .unwrap_or_else(|| config.harness.default_model.clone());
    let engine_kind = if blirp_agent::catalog::is_native_provider(&provider_id, &config) {
        EngineKind::Native
    } else {
        EngineKind::Runtime
    };
    let context_limit =
        blirp_agent::catalog::lookup_model(&provider_id, &model_id).map_or(0, |m| m.context_limit);

    let harness = HarnessManager::new(paths.clone(), store.clone(), config.clone(), None)
        .context("initialize harness manager")?;
    harness.sync_mcp().await;

    let now = blirp_core::now_ms();
    let session = Session {
        id: blirp_core::new_id(),
        project_id: resolved.project.id,
        machine_id,
        agent: provider_id.clone(),
        agent_session_id: None,
        origin: SessionOrigin::Blirp,
        cwd: cwd.display().to_string(),
        title: None,
        status: SessionStatus::Idle,
        branch: blirp_core::git::current_branch(&cwd),
        worktree: None,
        transcript_path: None,
        started_at: now,
        ended_at: None,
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
        provider_id: Some(provider_id.clone()),
        model_id: Some(model_id.clone()),
        effort: Some(config.harness.default_effort),
        permission_mode: Some(permission_mode),
        context_used: 0,
        context_limit,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        spawned_by_tool_call_id: None,
        agent_type: None,
        code_mode: config.harness.code_mode,
    };
    store.insert_session(&session)?;

    let inject_memory = config.memory.inject_enabled(&provider_id);
    let _ = harness
        .start_session(StartHarnessSession {
            session: session.clone(),
            cwd,
            initial_prompt: None,
            inject_memory,
            handoff_markdown: None,
            extra_env: Vec::new(),
        })
        .context("start harness session")?;

    let live = harness
        .get_live(&session.id)
        .context("started harness session missing")?;
    let mut rx = live.subscribe();
    live.enqueue_prompt(args.prompt, Vec::new(), PromptQueueMode::Queue);

    let mut collected = String::new();
    let mut stop_reason = StopReason::EndTurn;
    let mut saw_error: Option<String> = None;

    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Ok(entry) => match entry.event {
                    HarnessEvent::TextDelta { text, .. } => {
                        collected.push_str(&text);
                        if !args.json {
                            let mut out = std::io::stdout().lock();
                            let _ = out.write_all(text.as_bytes());
                            let _ = out.flush();
                        }
                    }
                    HarnessEvent::ApprovalRequested { approval } => {
                        eprintln!(
                            "denied tool `{}` ({}): non-interactive run; pass --mode bypass to allow mutating tools",
                            approval.tool, approval.summary
                        );
                        live.resolve_approval(
                            &approval.request_id,
                            ApprovalDecision::Deny,
                            Some(
                                "Non-interactive run: pass --mode bypass to allow mutating tools"
                                    .into(),
                            ),
                        );
                    }
                    HarnessEvent::Error { message, .. } => {
                        if !args.json {
                            eprintln!("error: {message}");
                        }
                        saw_error = Some(message);
                    }
                    HarnessEvent::TurnFinished { stop_reason: sr, .. } => {
                        stop_reason = sr;
                        break;
                    }
                    _ => {}
                },
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            },
            _ = tokio::signal::ctrl_c() => {
                live.cancel_turn();
                stop_reason = StopReason::Cancelled;
                break;
            }
        }
    }

    let _ = harness.stop_session(&session.id);
    harness.shutdown_all().await;

    let status = match stop_reason {
        StopReason::EndTurn | StopReason::MaxTokens if saw_error.is_none() => "completed",
        StopReason::Cancelled => "cancelled",
        _ => "failed",
    };

    if args.json {
        let payload = json!({
            "session_id": session.id,
            "provider": provider_id,
            "model": model_id,
            "text": collected,
            "status": status,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else if !collected.is_empty() && !collected.ends_with('\n') {
        println!();
    }

    if status == "completed" {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}
