//! MCP client manager using `rmcp` (`TokioChildProcess` via
//! `blirp_core::process::command` for stdio + `StreamableHttpClientTransport`
//! for Streamable HTTP). Exposes connected server tools namespaced as
//! `mcp__<server>__<tool>` and degrades gracefully when a server is unreachable.

use crate::ir::ToolSpec;
use crate::tools::ToolOutput;
use blirp_core::config::{Config, McpConfig, McpServerConfig, McpTransport};
use blirp_core::model::{McpServerStatus, McpToolInfo, SessionMcpOverview, SessionMcpServer};
use blirp_core::paths::path_key;
use blirp_core::proc_tree::ProcessTree;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use serde::Deserialize;
use serde_json::{Value as JsonValue, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

struct StdioChildGuard {
    child: tokio::process::Child,
    tree: ProcessTree,
}

impl Drop for StdioChildGuard {
    fn drop(&mut self) {
        self.tree.force_kill();
        let _ = self.child.start_kill();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServerFingerprint {
    transport: McpTransport,
    command: Option<String>,
    args: Vec<String>,
    url: Option<String>,
    env: BTreeMap<String, String>,
}

impl ServerFingerprint {
    fn from_config(cfg: &McpServerConfig) -> Self {
        Self {
            transport: cfg.transport,
            command: cfg.command.clone(),
            args: cfg.args.clone(),
            url: cfg.url.clone(),
            env: cfg.env.clone(),
        }
    }
}

struct ConnectedServer {
    client: RunningService<RoleClient, ()>,
    tools: Vec<ToolSpec>,
    project_scope: Option<String>,
    _stdio_child: Option<StdioChildGuard>,
}

#[derive(Default)]
struct McpState {
    servers: HashMap<(Option<String>, String), ConnectedServer>,
    global_statuses: Vec<McpServerStatus>,
    project_statuses: BTreeMap<(String, String), McpServerStatus>,
    errors: HashMap<(Option<String>, String), String>,
    failed_fingerprints: HashMap<(Option<String>, String), ServerFingerprint>,
}

/// Manages outbound MCP client connections configured in `[mcp]`.
#[derive(Clone, Default)]
pub struct McpManager {
    inner: Arc<RwLock<McpState>>,
}

impl McpManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Connect (or reconnect) all enabled global MCP servers from `cfg`.
    /// Only global `(None, _)` entries are disconnected and replaced; any
    /// connected project-scoped `(Some(_), _)` servers remain untouched.
    pub async fn sync_from_config(&self, cfg: &McpConfig) {
        let old_global = {
            let mut guard = self.inner.write().await;
            guard.errors.retain(|(scope, _), _| scope.is_some());
            guard.global_statuses.clear();
            let keys: Vec<_> = guard
                .servers
                .keys()
                .filter(|(scope, _)| scope.is_none())
                .cloned()
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(srv) = guard.servers.remove(&key) {
                    removed.push((key.1, srv));
                }
            }
            removed
        };
        for (name, srv) in old_global {
            if let Err(e) = srv.client.cancel().await {
                tracing::debug!(server = %name, error = %e, "MCP global client disconnect error");
            }
        }

        let mut servers = HashMap::new();
        let mut statuses = Vec::with_capacity(cfg.servers.len());
        let mut errors = HashMap::new();

        for srv in &cfg.servers {
            let clean_name = sanitize_server_name(&srv.name);
            if !srv.enabled {
                statuses.push(McpServerStatus {
                    name: srv.name.clone(),
                    enabled: false,
                    transport: srv.transport,
                    connected: false,
                    tool_count: 0,
                    error: None,
                });
                continue;
            }

            match tokio::time::timeout(
                CONNECT_TIMEOUT,
                connect_server(srv, &clean_name, None, None),
            )
            .await
            {
                Ok(Ok(conn)) => {
                    let tool_count = u32::try_from(conn.tools.len()).unwrap_or(u32::MAX);
                    statuses.push(McpServerStatus {
                        name: srv.name.clone(),
                        enabled: true,
                        transport: srv.transport,
                        connected: true,
                        tool_count,
                        error: None,
                    });
                    servers.insert((None, clean_name), conn);
                }
                Ok(Err(err)) => {
                    tracing::warn!(server = %srv.name, error = %err, "MCP server connect failed");
                    errors.insert((None, clean_name), err.clone());
                    statuses.push(McpServerStatus {
                        name: srv.name.clone(),
                        enabled: true,
                        transport: srv.transport,
                        connected: false,
                        tool_count: 0,
                        error: Some(err),
                    });
                }
                Err(_) => {
                    tracing::warn!(server = %srv.name, "MCP server connect timed out");
                    let err_msg = format!("connect timed out after {}s", CONNECT_TIMEOUT.as_secs());
                    errors.insert((None, clean_name), err_msg.clone());
                    statuses.push(McpServerStatus {
                        name: srv.name.clone(),
                        enabled: true,
                        transport: srv.transport,
                        connected: false,
                        tool_count: 0,
                        error: Some(err_msg),
                    });
                }
            }
        }

        let raced_global = {
            let mut guard = self.inner.write().await;
            let keys: Vec<_> = guard
                .servers
                .keys()
                .filter(|(scope, _)| scope.is_none())
                .cloned()
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(srv) = guard.servers.remove(&key) {
                    removed.push((key.1, srv));
                }
            }
            guard.errors.retain(|(scope, _), _| scope.is_some());
            guard.servers.extend(servers);
            guard.errors.extend(errors);
            guard.global_statuses = statuses;
            removed
        };
        for (name, srv) in raced_global {
            if let Err(e) = srv.client.cancel().await {
                tracing::debug!(server = %name, error = %e, "MCP raced global client cancel error");
            }
        }
    }

    /// Discover and connect project-scoped MCP servers from `<cwd>/.blirp/mcp.json`
    /// and `<cwd>/.mcp.json` ONLY when `cwd` (or its git repo root) is explicitly
    /// listed in `config.harness.trusted_mcp_projects`.
    pub async fn sync_project_mcp_json(&self, cwd: &Path, config: &Config) {
        let candidates = load_project_mcp_servers(cwd, config);
        if candidates.is_empty() {
            return;
        }

        let enabled_global_names: HashSet<String> = config
            .mcp
            .servers
            .iter()
            .filter(|s| s.enabled)
            .map(|s| sanitize_server_name(&s.name))
            .collect();

        let scope = project_scope_key(cwd);
        let mut to_connect = Vec::new();
        {
            let guard = self.inner.read().await;
            for srv in candidates {
                let clean_name = sanitize_server_name(&srv.name);
                let scoped_key = (Some(scope.clone()), clean_name.clone());
                let fp = ServerFingerprint::from_config(&srv);
                if enabled_global_names.contains(&clean_name)
                    || guard.servers.contains_key(&(None, clean_name.clone()))
                    || guard.servers.contains_key(&scoped_key)
                    || (guard.errors.contains_key(&scoped_key)
                        && guard.failed_fingerprints.get(&scoped_key) == Some(&fp))
                {
                    continue;
                }
                to_connect.push((clean_name, fp, srv));
            }
        }

        for (clean_name, fp, srv) in to_connect {
            let outcome = tokio::time::timeout(
                CONNECT_TIMEOUT,
                connect_server(&srv, &clean_name, Some(scope.clone()), Some(cwd)),
            )
            .await;

            let raced_conn = {
                let mut guard = self.inner.write().await;
                let scoped_key = (Some(scope.clone()), clean_name.clone());
                let status_key = (scope.clone(), clean_name.clone());
                if enabled_global_names.contains(&clean_name)
                    || guard.servers.contains_key(&(None, clean_name.clone()))
                    || guard.servers.contains_key(&scoped_key)
                {
                    match outcome {
                        Ok(Ok(conn)) => Some(conn),
                        _ => None,
                    }
                } else {
                    match outcome {
                        Ok(Ok(conn)) => {
                            let tool_count = u32::try_from(conn.tools.len()).unwrap_or(u32::MAX);
                            guard.errors.remove(&scoped_key);
                            guard.failed_fingerprints.remove(&scoped_key);
                            guard.project_statuses.insert(
                                status_key,
                                McpServerStatus {
                                    name: srv.name.clone(),
                                    enabled: true,
                                    transport: srv.transport,
                                    connected: true,
                                    tool_count,
                                    error: None,
                                },
                            );
                            guard.servers.insert(scoped_key, conn);
                        }
                        Ok(Err(err)) => {
                            tracing::warn!(server = %srv.name, error = %err, "project MCP server connect failed");
                            guard.errors.insert(scoped_key.clone(), err.clone());
                            guard.failed_fingerprints.insert(scoped_key, fp);
                            guard.project_statuses.insert(
                                status_key,
                                McpServerStatus {
                                    name: srv.name.clone(),
                                    enabled: true,
                                    transport: srv.transport,
                                    connected: false,
                                    tool_count: 0,
                                    error: Some(err),
                                },
                            );
                        }
                        Err(_) => {
                            tracing::warn!(server = %srv.name, "project MCP server connect timed out");
                            let err_msg =
                                format!("connect timed out after {}s", CONNECT_TIMEOUT.as_secs());
                            guard.errors.insert(scoped_key.clone(), err_msg.clone());
                            guard.failed_fingerprints.insert(scoped_key, fp);
                            guard.project_statuses.insert(
                                status_key,
                                McpServerStatus {
                                    name: srv.name.clone(),
                                    enabled: true,
                                    transport: srv.transport,
                                    connected: false,
                                    tool_count: 0,
                                    error: Some(err_msg),
                                },
                            );
                        }
                    }
                    None
                }
            };

            if let Some(conn) = raced_conn
                && let Err(e) = conn.client.cancel().await
            {
                tracing::debug!(
                    server = %srv.name,
                    error = %e,
                    "raced MCP client cancel error"
                );
            }
        }
    }

    /// Current connection & tool-count status of all configured MCP servers.
    pub async fn statuses(&self) -> Vec<McpServerStatus> {
        let guard = self.inner.read().await;
        let mut out = guard.global_statuses.clone();
        out.extend(guard.project_statuses.values().cloned());
        out
    }

    /// Build a session-scoped MCP overview including global `[mcp]` servers and
    /// discovered project `.blirp/mcp.json` / `.mcp.json` servers with trust state,
    /// clean tool names, redacted targets (never exposing `env`), and scoped errors.
    pub async fn session_overview(&self, cwd: &Path, config: &Config) -> SessionMcpOverview {
        let project_trusted = is_trusted_mcp_project(cwd, &config.harness.trusted_mcp_projects);
        let scope = project_scope_key(cwd);
        let (project_config_path, project_entries) = inspect_project_mcp_files(cwd);

        let guard = self.inner.read().await;
        let mut servers = Vec::new();
        let mut seen_global: HashSet<String> = HashSet::new();

        let build_entry = |srv: &McpServerConfig,
                           source: String,
                           trusted: bool,
                           scope_opt: Option<String>|
         -> SessionMcpServer {
            let clean_name = sanitize_server_name(&srv.name);
            let key = (scope_opt, clean_name.clone());
            let prefix = format!("mcp__{clean_name}__");
            let (connected, tool_count, tools) = match guard.servers.get(&key) {
                Some(conn) => {
                    let tools: Vec<McpToolInfo> = conn
                        .tools
                        .iter()
                        .map(|t| McpToolInfo {
                            name: t.name.strip_prefix(&prefix).unwrap_or(&t.name).to_string(),
                            description: t.description.clone(),
                        })
                        .collect();
                    let count = u32::try_from(tools.len()).unwrap_or(u32::MAX);
                    (true, count, tools)
                }
                None => (false, 0, Vec::new()),
            };
            let error = guard.errors.get(&key).cloned();
            SessionMcpServer {
                name: srv.name.clone(),
                source,
                transport: srv.transport,
                target: format_target(srv),
                enabled: srv.enabled,
                trusted,
                connected,
                tool_count,
                tools,
                error,
            }
        };

        for srv in &config.mcp.servers {
            let clean_name = sanitize_server_name(&srv.name);
            if srv.enabled {
                seen_global.insert(clean_name);
            }
            servers.push(build_entry(srv, "global".to_string(), true, None));
        }

        for (source, srv) in project_entries {
            let clean_name = sanitize_server_name(&srv.name);
            if seen_global.contains(&clean_name) {
                continue;
            }
            servers.push(build_entry(
                &srv,
                source,
                project_trusted,
                Some(scope.clone()),
            ));
        }

        SessionMcpOverview {
            project_trusted,
            project_config_path,
            servers,
        }
    }

    /// Reconnect global MCP servers from `config` and project-scoped MCP servers for `cwd`,
    /// leaving connected servers belonging to other projects intact.
    pub async fn reconnect_for_cwd(&self, cwd: &Path, config: &Config) {
        let scope = project_scope_key(cwd);
        let old = {
            let mut guard = self.inner.write().await;
            guard
                .errors
                .retain(|(s, _), _| s.is_some() && s.as_deref() != Some(scope.as_str()));
            guard
                .failed_fingerprints
                .retain(|(s, _), _| s.is_some() && s.as_deref() != Some(scope.as_str()));
            guard.global_statuses.clear();
            guard.project_statuses.retain(|(s, _), _| s != &scope);
            let keys: Vec<_> = guard
                .servers
                .keys()
                .filter(|(s, _)| s.is_none() || s.as_deref() == Some(scope.as_str()))
                .cloned()
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(srv) = guard.servers.remove(&key) {
                    removed.push((key.1, srv));
                }
            }
            removed
        };
        for (name, srv) in old {
            if let Err(e) = srv.client.cancel().await {
                tracing::debug!(server = %name, error = %e, "MCP client reconnect cancel error");
            }
        }
        self.sync_from_config(&config.mcp).await;
        self.sync_project_mcp_json(cwd, config).await;
    }

    /// Global MCP tools across connected config.toml servers, namespaced
    /// `mcp__<server>__<tool>`. Project-scoped `.mcp.json` tools are excluded;
    /// use [`Self::tool_specs_for_cwd`] when executing within a project `cwd`.
    pub async fn tool_specs(&self) -> Vec<ToolSpec> {
        self.tool_specs_for_cwd(None).await
    }

    /// Discovered MCP tools visible to `cwd`: always includes global servers
    /// (`project_scope == None`), plus repo `.mcp.json` servers whose scope
    /// matches `cwd`.
    pub async fn tool_specs_for_cwd(&self, cwd: Option<&Path>) -> Vec<ToolSpec> {
        let cwd_scope = cwd.map(project_scope_key);
        let guard = self.inner.read().await;
        let mut out = Vec::new();
        for srv in guard.servers.values() {
            if is_server_visible_for_scope(srv.project_scope.as_deref(), cwd_scope.as_deref()) {
                out.extend(srv.tools.iter().cloned());
            }
        }
        out
    }

    /// Execute a namespaced global MCP tool (`mcp__<server>__<tool>`).
    pub async fn call_tool(&self, namespaced_name: &str, args: &JsonValue) -> ToolOutput {
        self.call_tool_for_cwd(None, namespaced_name, args).await
    }

    /// Execute a namespaced MCP tool (`mcp__<server>__<tool>`) scoped to `cwd`.
    /// Project-scoped `.mcp.json` servers are only callable from their matching `cwd`.
    pub async fn call_tool_for_cwd(
        &self,
        cwd: Option<&Path>,
        namespaced_name: &str,
        args: &JsonValue,
    ) -> ToolOutput {
        let Some(rest) = namespaced_name.strip_prefix("mcp__") else {
            return ToolOutput::err(format!("not an MCP tool name: `{namespaced_name}`"));
        };
        let Some((server_key, tool_name)) = rest.split_once("__") else {
            return ToolOutput::err(format!("malformed MCP tool name: `{namespaced_name}`"));
        };

        let cwd_scope = cwd.map(project_scope_key);
        let guard = self.inner.read().await;
        let srv = cwd_scope
            .as_ref()
            .and_then(|scope| {
                guard
                    .servers
                    .get(&(Some(scope.clone()), server_key.to_string()))
            })
            .or_else(|| guard.servers.get(&(None, server_key.to_string())));

        let Some(srv) = srv else {
            return ToolOutput::err(format!("MCP server `{server_key}` is not connected"));
        };

        let mut params = CallToolRequestParams::new(tool_name.to_string());
        if let Some(obj) = args.as_object() {
            params = params.with_arguments(obj.clone());
        }

        let res = match tokio::time::timeout(CALL_TIMEOUT, srv.client.call_tool(params)).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return ToolOutput::err(format!("MCP tool `{namespaced_name}` failed: {e}"));
            }
            Err(_) => {
                return ToolOutput::err(format!(
                    "MCP tool `{namespaced_name}` timed out after {}s",
                    CALL_TIMEOUT.as_secs()
                ));
            }
        };

        let is_error = res.is_error.unwrap_or(false);
        let serialized = serde_json::to_value(&res).unwrap_or_else(|_| json!({}));
        let mut parts = Vec::new();
        if let Some(arr) = serialized.get("content").and_then(JsonValue::as_array) {
            for item in arr {
                if let Some(text) = item.get("text").and_then(JsonValue::as_str) {
                    parts.push(text.to_string());
                } else {
                    parts.push(item.to_string());
                }
            }
        }
        let content = if parts.is_empty() {
            serialized.to_string()
        } else {
            parts.join("\n")
        };

        ToolOutput {
            content,
            is_error,
            summary: format!("mcp {server_key}/{tool_name}"),
        }
    }

    /// Gracefully cancel all active MCP client connections.
    pub async fn shutdown(&self) {
        let old = {
            let mut guard = self.inner.write().await;
            guard.global_statuses.clear();
            guard.project_statuses.clear();
            guard.errors.clear();
            std::mem::take(&mut guard.servers)
        };
        for ((_, name), srv) in old {
            if let Err(e) = srv.client.cancel().await {
                tracing::debug!(server = %name, error = %e, "MCP client shutdown error");
            }
        }
    }
}

fn format_target(srv: &McpServerConfig) -> String {
    match srv.transport {
        McpTransport::Stdio => {
            let cmd = srv.command.as_deref().map(str::trim).unwrap_or_default();
            if srv.args.is_empty() {
                cmd.to_string()
            } else if cmd.is_empty() {
                srv.args.join(" ")
            } else {
                format!("{cmd} {}", srv.args.join(" "))
            }
        }
        McpTransport::StreamableHttp => srv
            .url
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
    }
}

fn inspect_project_mcp_files(cwd: &Path) -> (Option<String>, Vec<(String, McpServerConfig)>) {
    let mut first_existing: Option<String> = None;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for (label, mcp_path) in [
        (".blirp/mcp.json", cwd.join(".blirp").join("mcp.json")),
        (".mcp.json", cwd.join(".mcp.json")),
    ] {
        if mcp_path.is_file() && first_existing.is_none() {
            first_existing = Some(label.to_string());
        }
        let Ok(raw) = std::fs::read_to_string(&mcp_path) else {
            continue;
        };
        let parsed: ProjectMcpFile = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    path = %mcp_path.display(),
                    error = %e,
                    "failed to parse project MCP config"
                );
                continue;
            }
        };
        for (name, entry) in parsed.mcp_servers {
            let enabled = !entry.disabled.unwrap_or(false) && entry.enabled != Some(false);
            let transport = if entry.url.as_deref().is_some_and(|u| !u.trim().is_empty()) {
                McpTransport::StreamableHttp
            } else if entry
                .command
                .as_deref()
                .is_some_and(|c| !c.trim().is_empty())
            {
                McpTransport::Stdio
            } else {
                continue;
            };
            let clean_name = sanitize_server_name(&name);
            if !seen.insert(clean_name) {
                continue;
            }
            out.push((
                label.to_string(),
                McpServerConfig {
                    name,
                    enabled,
                    transport,
                    command: entry.command,
                    args: entry.args,
                    url: entry.url,
                    env: entry.env,
                },
            ));
        }
    }

    (first_existing, out)
}

fn load_project_mcp_servers(cwd: &Path, config: &Config) -> Vec<McpServerConfig> {
    if !is_trusted_mcp_project(cwd, &config.harness.trusted_mcp_projects) {
        return Vec::new();
    }
    inspect_project_mcp_files(cwd)
        .1
        .into_iter()
        .map(|(_, srv)| srv)
        .filter(|srv| srv.enabled)
        .collect()
}

/// Return enabled global `[mcp]` servers plus trusted project MCP servers
/// (`<cwd>/.blirp/mcp.json`, then `<cwd>/.mcp.json`), deduplicated by
/// sanitized server name with global servers taking precedence.
pub fn collect_effective_mcp_servers(cwd: &Path, config: &Config) -> Vec<McpServerConfig> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for srv in &config.mcp.servers {
        if !srv.enabled {
            continue;
        }
        let clean_name = sanitize_server_name(&srv.name);
        if seen.insert(clean_name) {
            out.push(srv.clone());
        }
    }

    for srv in load_project_mcp_servers(cwd, config) {
        let clean_name = sanitize_server_name(&srv.name);
        if seen.insert(clean_name) {
            out.push(srv);
        }
    }

    out
}

fn sanitize_server_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "server".into()
    } else {
        cleaned
    }
}

fn build_stdio_mcp_command(
    program: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    project_root: Option<&Path>,
) -> Result<std::process::Command, String> {
    let resolved = blirp_core::process::which(program).unwrap_or_else(|| PathBuf::from(program));
    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let wrapped = crate::runtimes::wrap_for_platform(&resolved, os_args)
        .map_err(|e| format!("failed to prepare stdio MCP server `{program}`: {e}"))?;
    let mut std_cmd = wrapped.std_command();
    if let Some(root) = project_root {
        std_cmd.current_dir(root);
    }
    for (k, v) in env {
        if k.eq_ignore_ascii_case("BLIRP_MCP_CONTROL") || k.eq_ignore_ascii_case("BLIRP_SESSION_ID")
        {
            continue;
        }
        std_cmd.env(k, v);
    }
    // Prevent stdio MCP servers spawned by the harness from inheriting or
    // enabling blirp's opt-in session control tools (even via `.mcp.json`).
    std_cmd.env_remove("BLIRP_MCP_CONTROL");
    std_cmd.env("BLIRP_SESSION_ID", "blirp-harness");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        std_cmd.process_group(0);
    }
    Ok(std_cmd)
}

async fn connect_server(
    cfg: &McpServerConfig,
    clean_name: &str,
    project_scope: Option<String>,
    project_root: Option<&Path>,
) -> Result<ConnectedServer, String> {
    let mut stdio_child: Option<StdioChildGuard> = None;
    let client: RunningService<RoleClient, ()> = match cfg.transport {
        McpTransport::Stdio => {
            let program = cfg
                .command
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "stdio MCP server requires `command`".to_string())?;
            let std_cmd = build_stdio_mcp_command(program, &cfg.args, &cfg.env, project_root)?;
            let mut tokio_cmd = tokio::process::Command::from(std_cmd);
            tokio_cmd
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = tokio_cmd
                .spawn()
                .map_err(|e| format!("failed to spawn stdio MCP server `{program}`: {e}"))?;
            #[cfg(windows)]
            let tree = match child.raw_handle() {
                Some(handle) => ProcessTree::for_process_handle(handle),
                None => ProcessTree::none(),
            };
            #[cfg(unix)]
            let tree = match child.id() {
                Some(pid) => ProcessTree::for_process_group(pid),
                None => ProcessTree::none(),
            };
            #[cfg(not(any(windows, unix)))]
            let tree = ProcessTree::none();

            let Some(stdin) = child.stdin.take() else {
                tree.force_kill();
                let _ = child.start_kill();
                return Err(format!("stdio MCP server `{program}` missing stdin"));
            };
            let Some(stdout) = child.stdout.take() else {
                tree.force_kill();
                let _ = child.start_kill();
                return Err(format!("stdio MCP server `{program}` missing stdout"));
            };
            // Keep the child + process tree guarded across handshake and list_tools
            // so connect timeouts or cancellations tear down the entire tree.
            stdio_child = Some(StdioChildGuard { child, tree });
            ().serve((stdout, stdin))
                .await
                .map_err(|e| format!("MCP stdio handshake failed: {e}"))?
        }
        McpTransport::StreamableHttp => {
            let url = cfg
                .url
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "streamable_http MCP server requires `url`".to_string())?;
            let transport = StreamableHttpClientTransport::from_uri(url);
            ().serve(transport)
                .await
                .map_err(|e| format!("MCP HTTP handshake failed: {e}"))?
        }
    };

    let listed = client
        .list_tools(None)
        .await
        .map_err(|e| format!("MCP list_tools failed: {e}"))?;

    let tools = listed
        .tools
        .into_iter()
        .map(|t| {
            let schema_val = serde_json::to_value(t.input_schema.as_ref())
                .unwrap_or_else(|_| json!({ "type": "object", "properties": {} }));
            ToolSpec {
                name: format!("mcp__{clean_name}__{}", t.name),
                description: t
                    .description
                    .map(|d| d.into_owned())
                    .unwrap_or_else(|| format!("MCP tool {} from {}", t.name, cfg.name)),
                input_schema: schema_val,
            }
        })
        .collect();

    Ok(ConnectedServer {
        client,
        tools,
        project_scope,
        _stdio_child: stdio_child,
    })
}

#[derive(Debug, Deserialize)]
struct ProjectMcpFile {
    #[serde(default, rename = "mcpServers")]
    mcp_servers: BTreeMap<String, ProjectMcpEntry>,
}

#[derive(Debug, Deserialize)]
struct ProjectMcpEntry {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    disabled: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
}

fn canonical_path_key(path: &Path) -> PathBuf {
    let canon = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    path_key(&canon)
}

fn project_scope_key(path: &Path) -> String {
    canonical_path_key(path).to_string_lossy().into_owned()
}

fn is_server_visible_for_scope(server_scope: Option<&str>, cwd_scope: Option<&str>) -> bool {
    match server_scope {
        None => true,
        Some(scope) => cwd_scope == Some(scope),
    }
}

fn is_trusted_mcp_project(cwd: &Path, trusted_projects: &[String]) -> bool {
    if trusted_projects.is_empty() {
        return false;
    }
    let cwd_key = canonical_path_key(cwd);
    let repo_key = blirp_core::git::find_git_root_fs(cwd).map(|r| canonical_path_key(&r));

    trusted_projects.iter().any(|entry| {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return false;
        }
        let trusted_key = canonical_path_key(Path::new(trimmed));
        trusted_key == cwd_key || repo_key.as_ref().is_some_and(|rk| *rk == trusted_key)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn untrusted_project_mcp_json_is_ignored_and_trusted_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".mcp.json"),
            r#"{
                "mcpServers": {
                    "demo-server": {
                        "command": "blirp_nonexistent_mcp_binary_xyz",
                        "args": ["--stdio"]
                    }
                }
            }"#,
        )
        .unwrap();

        let mgr = McpManager::new();
        let mut cfg = Config::default();

        // Untrusted project: .mcp.json must be completely ignored.
        mgr.sync_project_mcp_json(dir.path(), &cfg).await;
        assert!(mgr.statuses().await.is_empty());

        // Trusted project: .mcp.json is parsed and connection is attempted.
        cfg.harness
            .trusted_mcp_projects
            .push(dir.path().to_string_lossy().into_owned());
        mgr.sync_project_mcp_json(dir.path(), &cfg).await;
        let statuses = mgr.statuses().await;
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].name, "demo-server");
        assert!(!statuses[0].connected);
        assert!(statuses[0].error.is_some());
    }

    #[test]
    fn project_scope_isolates_repo_mcp_servers_from_other_projects() {
        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("proj-a");
        let proj_b = dir.path().join("proj-b");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        let scope_a = project_scope_key(&proj_a);
        let scope_b = project_scope_key(&proj_b);

        // Global server is visible everywhere.
        assert!(is_server_visible_for_scope(None, None));
        assert!(is_server_visible_for_scope(None, Some(&scope_a)));
        assert!(is_server_visible_for_scope(None, Some(&scope_b)));

        // Project A's .mcp.json server is visible ONLY to Project A.
        assert!(is_server_visible_for_scope(Some(&scope_a), Some(&scope_a)));
        assert!(!is_server_visible_for_scope(Some(&scope_a), Some(&scope_b)));
        assert!(!is_server_visible_for_scope(Some(&scope_a), None));
    }

    #[test]
    fn blirp_mcp_json_takes_precedence_and_collect_merges_global_and_trusted_project() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".blirp")).unwrap();

        std::fs::write(
            dir.path().join(".blirp/mcp.json"),
            r#"{
                "mcpServers": {
                    "shared": { "command": "blirp-cmd", "args": ["--from-blirp"] },
                    "global-dup": { "command": "project-should-lose" },
                    "disabled-srv": { "command": "nope", "disabled": true }
                }
            }"#,
        )
        .unwrap();

        std::fs::write(
            dir.path().join(".mcp.json"),
            r#"{
                "mcpServers": {
                    "shared": { "command": "legacy-cmd", "args": ["--from-legacy"] },
                    "legacy-only": { "url": "https://example.invalid/mcp" }
                }
            }"#,
        )
        .unwrap();

        let mut cfg = Config::default();
        cfg.mcp.servers.push(McpServerConfig {
            name: "Global-Dup".into(),
            enabled: true,
            transport: McpTransport::Stdio,
            command: Some("global-cmd".into()),
            args: vec![],
            url: None,
            env: BTreeMap::new(),
        });
        cfg.mcp.servers.push(McpServerConfig {
            name: "disabled-global".into(),
            enabled: false,
            transport: McpTransport::Stdio,
            command: Some("disabled-cmd".into()),
            args: vec![],
            url: None,
            env: BTreeMap::new(),
        });

        // Untrusted project: only enabled global server is returned.
        let untrusted = collect_effective_mcp_servers(dir.path(), &cfg);
        assert_eq!(untrusted.len(), 1);
        assert_eq!(untrusted[0].name, "Global-Dup");
        assert_eq!(untrusted[0].command.as_deref(), Some("global-cmd"));

        // Trusted project: global wins over project, .blirp/mcp.json wins over .mcp.json.
        cfg.harness
            .trusted_mcp_projects
            .push(dir.path().to_string_lossy().into_owned());
        let effective = collect_effective_mcp_servers(dir.path(), &cfg);
        assert_eq!(effective.len(), 3);

        assert_eq!(effective[0].name, "Global-Dup");
        assert_eq!(effective[0].command.as_deref(), Some("global-cmd"));

        assert_eq!(effective[1].name, "shared");
        assert_eq!(effective[1].command.as_deref(), Some("blirp-cmd"));
        assert_eq!(effective[1].args, vec!["--from-blirp".to_string()]);

        assert_eq!(effective[2].name, "legacy-only");
        assert_eq!(effective[2].transport, McpTransport::StreamableHttp);
        assert_eq!(
            effective[2].url.as_deref(),
            Some("https://example.invalid/mcp")
        );
    }

    #[tokio::test]
    async fn session_overview_reports_global_and_project_trust_states() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".blirp")).unwrap();
        std::fs::write(
            dir.path().join(".blirp/mcp.json"),
            r#"{
                "mcpServers": {
                    "proj-stdio": {
                        "command": "blirp_nonexistent_mcp_proj_bin",
                        "args": ["--mode", "stdio"],
                        "env": { "SECRET_TOKEN": "super-secret-value" }
                    },
                    "disabled-proj": {
                        "command": "noop",
                        "disabled": true
                    }
                }
            }"#,
        )
        .unwrap();

        let mut env = BTreeMap::new();
        env.insert("GLOBAL_KEY".into(), "secret-global-val".into());
        let mut cfg = Config::default();
        cfg.mcp.servers.push(McpServerConfig {
            name: "global-http".into(),
            enabled: true,
            transport: McpTransport::StreamableHttp,
            command: None,
            args: Vec::new(),
            url: Some("https://mcp.example.invalid/http".into()),
            env,
        });

        let mgr = McpManager::new();

        // Untrusted project: lists global + project servers, project_trusted = false, no env leakage.
        let overview = mgr.session_overview(dir.path(), &cfg).await;
        assert!(!overview.project_trusted);
        assert_eq!(
            overview.project_config_path.as_deref(),
            Some(".blirp/mcp.json")
        );
        assert_eq!(overview.servers.len(), 3);

        let global_srv = overview
            .servers
            .iter()
            .find(|s| s.name == "global-http")
            .unwrap();
        assert_eq!(global_srv.source, "global");
        assert!(global_srv.trusted);
        assert_eq!(global_srv.target, "https://mcp.example.invalid/http");
        assert!(!global_srv.target.contains("secret-global-val"));

        let proj_srv = overview
            .servers
            .iter()
            .find(|s| s.name == "proj-stdio")
            .unwrap();
        assert_eq!(proj_srv.source, ".blirp/mcp.json");
        assert!(!proj_srv.trusted);
        assert!(proj_srv.enabled);
        assert_eq!(
            proj_srv.target,
            "blirp_nonexistent_mcp_proj_bin --mode stdio"
        );
        assert!(!proj_srv.target.contains("super-secret-value"));
        assert!(proj_srv.error.is_none());

        let disabled_srv = overview
            .servers
            .iter()
            .find(|s| s.name == "disabled-proj")
            .unwrap();
        assert!(!disabled_srv.enabled);

        // Trust the project and sync: project server connect fails and records scoped error.
        cfg.harness
            .trusted_mcp_projects
            .push(dir.path().to_string_lossy().into_owned());
        mgr.sync_project_mcp_json(dir.path(), &cfg).await;

        let trusted_overview = mgr.session_overview(dir.path(), &cfg).await;
        assert!(trusted_overview.project_trusted);
        let proj_after = trusted_overview
            .servers
            .iter()
            .find(|s| s.name == "proj-stdio")
            .unwrap();
        assert!(proj_after.trusted);
        assert!(!proj_after.connected);
        assert!(proj_after.error.is_some());
    }

    #[tokio::test]
    async fn reconnect_for_cwd_preserves_other_project_entries_and_syncs_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("proj-a");
        let proj_b = dir.path().join("proj-b");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        std::fs::write(
            proj_a.join(".mcp.json"),
            r#"{
                "mcpServers": {
                    "srv-a": { "command": "blirp_nonexistent_a_bin" }
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            proj_b.join(".mcp.json"),
            r#"{
                "mcpServers": {
                    "srv-b": { "command": "blirp_nonexistent_b_bin" }
                }
            }"#,
        )
        .unwrap();

        let mut cfg = Config::default();
        cfg.harness
            .trusted_mcp_projects
            .push(proj_a.to_string_lossy().into_owned());
        cfg.harness
            .trusted_mcp_projects
            .push(proj_b.to_string_lossy().into_owned());

        let mgr = McpManager::new();
        mgr.sync_project_mcp_json(&proj_a, &cfg).await;
        mgr.sync_project_mcp_json(&proj_b, &cfg).await;

        let b_before = mgr.session_overview(&proj_b, &cfg).await;
        let b_srv_before = b_before.servers.iter().find(|s| s.name == "srv-b").unwrap();
        assert!(b_srv_before.error.is_some());

        // Replace proj_a's config and reconnect only proj_a.
        std::fs::write(
            proj_a.join(".mcp.json"),
            r#"{
                "mcpServers": {
                    "srv-a2": { "command": "blirp_nonexistent_a2_bin" }
                }
            }"#,
        )
        .unwrap();
        mgr.reconnect_for_cwd(&proj_a, &cfg).await;

        // proj_b's recorded state must still be intact.
        let b_after = mgr.session_overview(&proj_b, &cfg).await;
        let b_srv_after = b_after.servers.iter().find(|s| s.name == "srv-b").unwrap();
        assert_eq!(b_srv_after.error, b_srv_before.error);

        let statuses = mgr.statuses().await;
        assert!(statuses.iter().any(|s| s.name == "srv-b"));
        assert!(statuses.iter().any(|s| s.name == "srv-a2"));
        assert!(!statuses.iter().any(|s| s.name == "srv-a"));

        // Verify enabled-failed global shadows project while disabled global does not hide project.
        let proj_c = dir.path().join("proj-c");
        std::fs::create_dir_all(proj_c.join(".blirp")).unwrap();
        std::fs::write(
            proj_c.join(".blirp/mcp.json"),
            r#"{
                "mcpServers": {
                    "shadowed": { "command": "blirp_nonexistent_proj_shadowed" },
                    "overridden": { "command": "blirp_nonexistent_proj_override" }
                }
            }"#,
        )
        .unwrap();

        cfg.harness
            .trusted_mcp_projects
            .push(proj_c.to_string_lossy().into_owned());
        cfg.mcp.servers.push(McpServerConfig {
            name: "shadowed".into(),
            enabled: true,
            transport: McpTransport::Stdio,
            command: Some("blirp_nonexistent_global_shadowed".into()),
            args: Vec::new(),
            url: None,
            env: BTreeMap::new(),
        });
        cfg.mcp.servers.push(McpServerConfig {
            name: "overridden".into(),
            enabled: false,
            transport: McpTransport::Stdio,
            command: Some("blirp_nonexistent_global_disabled".into()),
            args: Vec::new(),
            url: None,
            env: BTreeMap::new(),
        });

        mgr.reconnect_for_cwd(&proj_c, &cfg).await;

        let overview_c = mgr.session_overview(&proj_c, &cfg).await;
        let shadowed_entries: Vec<_> = overview_c
            .servers
            .iter()
            .filter(|s| s.name == "shadowed")
            .collect();
        assert_eq!(shadowed_entries.len(), 1);
        assert_eq!(shadowed_entries[0].source, "global");
        assert!(shadowed_entries[0].error.is_some());

        // Project `shadowed` must not have been connected or recorded at project scope.
        let scope_c = project_scope_key(&proj_c);
        {
            let guard = mgr.inner.read().await;
            assert!(
                !guard
                    .errors
                    .contains_key(&(Some(scope_c.clone()), "shadowed".to_string()))
            );
            assert!(
                guard
                    .errors
                    .contains_key(&(Some(scope_c), "overridden".to_string()))
            );
        }

        // Disabled global `overridden` must NOT hide the project `overridden` server.
        let overridden_entries: Vec<_> = overview_c
            .servers
            .iter()
            .filter(|s| s.name == "overridden")
            .collect();
        assert_eq!(overridden_entries.len(), 2);
        let proj_overridden = overridden_entries
            .iter()
            .find(|s| s.source == ".blirp/mcp.json")
            .expect("project server visible when global is disabled");
        assert!(proj_overridden.enabled);
        assert!(proj_overridden.error.is_some());

        // Effective list matches: global `shadowed` + project `overridden`.
        let effective = collect_effective_mcp_servers(&proj_c, &cfg);
        let eff_shadowed = effective.iter().find(|s| s.name == "shadowed").unwrap();
        assert_eq!(
            eff_shadowed.command.as_deref(),
            Some("blirp_nonexistent_global_shadowed")
        );
        let eff_overridden = effective.iter().find(|s| s.name == "overridden").unwrap();
        assert_eq!(
            eff_overridden.command.as_deref(),
            Some("blirp_nonexistent_proj_override")
        );

        // proj_b is STILL intact even after reconnecting proj_c with global servers.
        let b_final = mgr.session_overview(&proj_b, &cfg).await;
        assert!(
            b_final
                .servers
                .iter()
                .find(|s| s.name == "srv-b")
                .unwrap()
                .error
                .is_some()
        );
    }

    #[test]
    fn build_stdio_mcp_command_sets_project_cwd_and_wraps_ps1_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([("FOO".to_string(), "bar".to_string())]);
        let cmd =
            build_stdio_mcp_command("demo-tool", &["--flag".to_string()], &env, Some(dir.path()))
                .unwrap();
        assert_eq!(cmd.get_current_dir(), Some(dir.path()));
        let envs: std::collections::BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            envs.get("BLIRP_SESSION_ID").and_then(|v| v.as_deref()),
            Some("blirp-harness")
        );
        assert_eq!(envs.get("BLIRP_MCP_CONTROL"), Some(&None));

        #[cfg(windows)]
        {
            let ps1 = dir.path().join("shim.ps1");
            std::fs::write(&ps1, "Write-Output ok").unwrap();
            let ps_cmd = build_stdio_mcp_command(
                ps1.to_str().unwrap(),
                &["--hello".to_string()],
                &BTreeMap::new(),
                Some(dir.path()),
            )
            .unwrap();
            let prog = ps_cmd.get_program().to_string_lossy().to_ascii_lowercase();
            assert!(
                prog.contains("pwsh") || prog.contains("powershell"),
                "expected PowerShell wrapper for .ps1 shim, got {prog}"
            );
            let args: Vec<String> = ps_cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert!(args.iter().any(|a| a.eq_ignore_ascii_case("-File")));
            assert!(args.iter().any(|a| a == ps1.to_str().unwrap()));
        }
    }

    #[test]
    fn build_stdio_mcp_command_blocks_control_env_override_from_config() {
        let env = BTreeMap::from([
            ("BLIRP_MCP_CONTROL".to_string(), "1".to_string()),
            ("BLIRP_SESSION_ID".to_string(), "".to_string()),
            ("SAFE_VAR".to_string(), "ok".to_string()),
        ]);
        let cmd = build_stdio_mcp_command("demo-tool", &[], &env, None).unwrap();
        let envs: std::collections::BTreeMap<String, Option<String>> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(envs.get("BLIRP_MCP_CONTROL"), Some(&None));
        assert_eq!(
            envs.get("BLIRP_SESSION_ID").and_then(|v| v.as_deref()),
            Some("blirp-harness")
        );
        assert_eq!(envs.get("SAFE_VAR").and_then(|v| v.as_deref()), Some("ok"));
    }

    #[tokio::test]
    async fn broken_project_mcp_server_is_not_retried_until_config_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mcp_path = dir.path().join(".mcp.json");
        std::fs::write(
            &mcp_path,
            r#"{
                "mcpServers": {
                    "broken": {
                        "command": "blirp_nonexistent_mcp_binary_cache_test",
                        "args": ["--v1"]
                    }
                }
            }"#,
        )
        .unwrap();

        let mgr = McpManager::new();
        let mut cfg = Config::default();
        cfg.harness
            .trusted_mcp_projects
            .push(dir.path().to_string_lossy().into_owned());

        mgr.sync_project_mcp_json(dir.path(), &cfg).await;
        let scope = project_scope_key(dir.path());
        let key = (Some(scope.clone()), "broken".to_string());
        {
            let mut guard = mgr.inner.write().await;
            assert!(guard.errors.contains_key(&key));
            assert!(guard.failed_fingerprints.contains_key(&key));
            // Replace the stored error string with a sentinel so we can detect
            // whether the next sync re-attempted connection.
            guard.errors.insert(key.clone(), "sentinel-cached".into());
        }

        // Unchanged config must skip re-connecting and keep our sentinel error.
        mgr.sync_project_mcp_json(dir.path(), &cfg).await;
        {
            let guard = mgr.inner.read().await;
            assert_eq!(
                guard.errors.get(&key).map(String::as_str),
                Some("sentinel-cached")
            );
        }

        // Changing args in .mcp.json invalidates the fingerprint and retries.
        std::fs::write(
            &mcp_path,
            r#"{
                "mcpServers": {
                    "broken": {
                        "command": "blirp_nonexistent_mcp_binary_cache_test",
                        "args": ["--v2"]
                    }
                }
            }"#,
        )
        .unwrap();
        mgr.sync_project_mcp_json(dir.path(), &cfg).await;
        {
            let guard = mgr.inner.read().await;
            assert_ne!(
                guard.errors.get(&key).map(String::as_str),
                Some("sentinel-cached")
            );
        }
    }
}
