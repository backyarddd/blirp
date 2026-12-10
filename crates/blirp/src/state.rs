//! Shared daemon state.

use crate::memory::distill::Distiller;
use crate::memory::{IngestTrigger, NoopIngest};
use crate::pty::Registry;
use blirp_core::config::Config;
use blirp_core::model::{AgentInfo, Machine, ServerEvent};
use blirp_core::paths::Paths;
use blirp_core::store::Store;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Instant;
use tokio::sync::{Notify, broadcast, watch};

pub type SharedState = Arc<AppState>;

pub struct AppState {
    pub paths: Paths,
    pub store: Arc<Store>,
    config: RwLock<Config>,
    pub machine: Machine,
    pub token: String,
    pub port: u16,
    pub events: broadcast::Sender<ServerEvent>,
    pub terminals: Registry,
    /// Native and headless-runtime agent harness supervisor.
    pub harness: blirp_agent::HarnessManager,
    /// Flips to true when the daemon begins shutting down; long-lived
    /// handlers (WebSockets) exit on it so graceful shutdown can finish.
    pub shutdown: watch::Receiver<bool>,
    /// Notified by `POST /api/daemon/shutdown` (desktop tray "Quit"); the
    /// foreground daemon treats it like a termination signal.
    pub stop_requested: Notify,
    /// Detected agents, when, and the claude login token state they saw.
    pub agents_cache: Mutex<Option<(Instant, blirp_core::claude_token::Stamp, Vec<AgentInfo>)>>,
    /// Distill queue (§9); its worker starts with the daemon.
    pub distiller: Distiller,
    /// Handoffs being prepared, by source session (§9 Handoff pack).
    pub handoffs: crate::memory::handoff::Handoffs,
    ingest: RwLock<Arc<dyn IngestTrigger>>,
    /// Machine sync, remote proxy and LAN portal (§10, §13).
    pub sync: crate::sync::SyncState,
    /// Single-use WebSocket tickets of the loopback listener (§11).
    pub ws_tickets: crate::api::ticket::WsTickets,
    /// Sleep prevention while sessions run (`sessions.keep_awake`).
    pub keep_awake: crate::keep_awake::KeepAwake,
    /// `git clone` jobs started with `POST /api/machines/:id/clone`.
    pub clones: crate::clone::CloneJobs,
    /// Release checks and the Update now button (`/api/update*`).
    pub updates: crate::update::Updates,
    /// Project file sync through the hub.
    pub files: crate::files::FilesState,
}

impl AppState {
    pub fn new(
        paths: Paths,
        store: Arc<Store>,
        config: Config,
        machine: Machine,
        token: String,
        port: u16,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        crate::install_crypto_provider();
        let (events, _) = broadcast::channel(256);
        let harness = match blirp_agent::HarnessManager::new(
            paths.clone(),
            store.clone(),
            config.clone(),
            Some(events.clone()),
        ) {
            Ok(h) => h,
            Err(e) => panic!("failed to initialize HarnessManager: {e}"),
        };
        let paths_for_env = paths.clone();
        harness.set_session_env_provider(Arc::new(move |session| {
            crate::worktrees::worktree_env_for_session(&paths_for_env, session)
        }));
        Self {
            paths,
            store,
            config: RwLock::new(config),
            machine,
            token,
            port,
            events,
            terminals: Registry::default(),
            harness,
            shutdown,
            stop_requested: Notify::new(),
            agents_cache: Mutex::new(None),
            distiller: Distiller::default(),
            handoffs: Default::default(),
            ingest: RwLock::new(Arc::new(NoopIngest)),
            sync: crate::sync::SyncState::default(),
            ws_tickets: crate::api::ticket::WsTickets::default(),
            keep_awake: crate::keep_awake::KeepAwake::default(),
            clones: crate::clone::CloneJobs::default(),
            updates: crate::update::Updates::default(),
            files: crate::files::FilesState::default(),
        }
    }

    pub fn config(&self) -> Config {
        // A poisoned lock still holds a fully written Config (writes replace it whole).
        self.config
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_config(&self, c: Config) {
        self.harness.update_config(c.clone());
        *self.config.write().unwrap_or_else(PoisonError::into_inner) = c;
    }

    /// Install the ingest subsystem's handler for transcript hints from hooks.
    pub fn set_ingest_trigger(&self, t: Arc<dyn IngestTrigger>) {
        *self.ingest.write().unwrap_or_else(PoisonError::into_inner) = t;
    }

    pub fn ingest_trigger(&self) -> Arc<dyn IngestTrigger> {
        self.ingest
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Drop the cached `/api/agents` list (config or integration changed).
    pub fn invalidate_agents(&self) {
        *self
            .agents_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Broadcast to `/api/events/ws` subscribers (none connected is fine).
    pub fn emit(&self, e: ServerEvent) {
        let _ = self.events.send(e);
    }
}
