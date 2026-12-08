//! Native agent harness, multi-provider HTTP/SSE SDK, built-in tools, MCP
//! client, policy engine, context compaction, and headless subscription
//! runtime adapters (Codex app-server, Claude Code stream-json, ACP).

pub mod catalog;
pub mod code_mode;
pub mod compact;
pub mod context;
pub mod diff;
pub mod engine;
pub mod harness_rules;
pub mod hooks;
pub mod ir;
pub mod loops;
pub mod policy;
pub mod providers;
pub mod quota;
pub mod runtimes;
pub mod skills;
pub mod tools;

pub use engine::{
    AgentError, HarnessManager, LiveHarnessSession, StartHarnessResult, StartHarnessSession,
};
pub use providers::oauth::OAuthFlowStore;
