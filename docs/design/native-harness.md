# Native agent harness, multi-provider SDK, and CLI-DNA UI: design

Status: proposed (research & architecture plan, 2026-12-02). Scope: evolve `blirp` from a PTY terminal wrapper for external CLIs into a first-class, local-first native agent harness (`crates/blirp-agent`) supporting direct API providers, headless subscription runtimes (zero PTY), mid-session model switching, and a modernized Svelte 5 desktop UI that preserves dense CLI telemetry and live code movement.

This document separates verified protocol/codebase facts from architectural decisions. No production code is modified by this plan.

---

## 0. Baseline & Decided Constraints

### Existing `blirp` foundation (v0.4.1)

- **Single-binary Rust daemon + embedded SPA** (`Cargo.toml`, `docs/ARCHITECTURE.md` §1-§4): workspace members `crates/blirp-core`, `crates/blirp-sync`, `crates/blirp`, `app/src-tauri`. Rust edition 2024, MSRV 1.91 (pinned 1.94.0), `unsafe_code = "deny"`, `unused_must_use = "deny"`. Svelte 5 (`5.57.1`) + TypeScript + Vite SPA in `web/` embedded via `rust-embed` (`crates/blirp/src/static_files.rs`), wrapped by a thin Tauri 2 shell (`app/src-tauri`).
- **Reusable crates already in `Cargo.toml`**: `tokio` (full), `axum` 0.8 (`ws`), `reqwest` 0.13 (`json`), `rusqlite` 0.40 (`bundled`, WAL + FTS5, migrations `V1..V20` in `crates/blirp-core/src/store/migrations.rs`), `rmcp` 3.4 (currently server features only), `ignore` 0.4.33, `portable-pty` 0.9, `notify-debouncer-full` 0.7, `iroh` 1.2 (`SYNC_VERSIONS = &[3]`), `ts-rs` 12 (`cargo test -p blirp-core export_bindings` -> `web/src/lib/api/types.gen.ts`).
- **Reusable internal modules**:
  - `crates/blirp-core/src/model.rs`: `Session` (already tracks `tokens_in`, `tokens_out`, `cost_usd`, `parent_session_id`, `compacted_at`, `context_near_full_at`, `branch`, `worktree`), `Event` (`EventKind`: `user`, `assistant`, `tool_call`, `tool_result`, `system`, `file_edit`, `summary`), `ServerEvent`, `TerminalServerMessage` / `TerminalClientMessage`.
  - `crates/blirp-core/src/claude_token.rs`: atomic `0700`/`0600` secret file storage under `BLIRP_HOME/secrets/` (never enters `blirp.db`, never logged, never synced).
  - `crates/blirp-core/src/config.rs`: `Config` with `#[serde(default, deny_unknown_fields)]` and comment-preserving `toml_edit` writes.
  - `crates/blirp-core/src/redact.rs`, `proc_tree.rs`, `git.rs`.
  - `crates/blirp/src/ingest/pricing.rs`: per-million-token pricing table (`input`, `output`, `cache_read`, `cache_write`).
  - `crates/blirp/src/memory/`: `render.rs`, `handoff.rs`, `distill.rs`.
  - `web/src/lib/components/SessionPane.svelte`: single 53-line pane dispatcher shared by `SessionsView.svelte` (single + up to 4-pane split view), cloud sessions, and the LAN web portal.

### Approved architectural decisions

1. **Hybrid execution engine**: `blirp` runs its own native agent loop for direct HTTP/SSE APIs and official OAuth providers, **plus** headless structured protocol adapters (ACP, Claude Code `stream-json`, Codex `app-server`, OpenCode HTTP+SSE, zero PTY) for consumer subscriptions that forbid raw third-party API calls.
2. **Pure Rust harness crate (`crates/blirp-agent`)**: embedded in the `blirp` daemon binary. Preserves single-binary deployment, zero Node/Bun runtime bundling, direct SQLite/memory/redaction/sync integration, and `unsafe_code = "deny"`.
3. **Native harness default, PTY/CLI secondary**: native harness sessions become the default primary experience; raw shell terminals and legacy external CLI PTY sessions remain available as a secondary mode during transition.
4. **All existing `blirp` superpowers preserved**: automatic project memory, local-first SQLite + `iroh` hub sync, cloud sessions, git worktrees, split/grid views, and the LAN web portal.

---

## 1. Provider, Subscription & Protocol Feasibility Matrix

### Verified external protocol & policy facts (as of Dec 2026)

1. **Anthropic Claude Pro/Max/Ultra subscription OAuth restriction (enforced Apr 4, 2026)**:
   - Anthropic updated its Consumer Terms of Service (Feb 2026) and enforced a hard technical cutoff on April 4, 2026 blocking consumer subscription OAuth credentials from third-party harnesses (including OpenCode, which removed bundled Anthropic subscription OAuth plugins around v1.3.0). Spoofing Claude Code headers with scraped OAuth tokens violates ToS and risks account suspension.
   - **Sanctioned subscription path**: invoking the user's installed official `claude` CLI in headless bidirectional streaming mode (`claude -p --input-format stream-json --output-format stream-json --verbose`), or via an ACP adapter (`claude-agent-acp`), which streams NDJSON events and supports interactive `control_request` permission round-trips over stdin/stdout with zero PTY.
   - **Direct API path**: Anthropic Messages API with `ANTHROPIC_API_KEY` supports adaptive thinking (`thinking: { "type": "adaptive" }`), explicit `effort` (`low`/`medium`/`high`/`xhigh`), prompt caching (`cache_control: { "type": "ephemeral" }`), and full tool streaming.
2. **OpenAI ChatGPT Plus/Pro (Codex) vs. OpenAI API**:
   - **Sanctioned subscription path**: `codex app-server` is a long-lived, stateful JSON-RPC 2.0 server bundled directly in the Codex CLI (default transport `stdio` JSONL, also WS/Unix socket). Supports `initialize` -> `initialized`, `thread/start`, `turn/start`, `thread/fork`, streaming deltas, and bidirectional server-to-client approval requests using the user's local Codex/ChatGPT auth. (`codex exec --json` is one-shot non-interactive only.)
   - **Direct API path**: OpenAI Responses API supports `reasoning.effort` and stateless multi-turn continuity via `store: false` paired with `include: ["reasoning.encrypted_content"]`, returning opaque encrypted reasoning blobs that clients persist locally and echo back on subsequent turns.
3. **DeepSeek API**:
   - OpenAI-compatible HTTP/SSE endpoint with automatic prefix/context caching (MLA).
   - **Critical multi-turn rule**: in thinking/reasoning mode (R1 / V4 Pro), every assistant message containing tool calls **must** send its prior `reasoning_content` verbatim back to the API within the same turn's tool loop; stripping or emptying `reasoning_content` triggers HTTP 400 (`The reasoning_content in the thinking mode must be passed back to the API`).
4. **OpenRouter**:
   - Unified OpenAI-compatible gateway across dozens of upstream providers (`https://openrouter.ai/api/v1`), live model/pricing/context metadata via `/api/v1/models`, edge response caching (`X-OpenRouter-Cache: true`), and native **OAuth PKCE** (`https://openrouter.ai/auth?callback_url=...&code_challenge=...&code_challenge_method=S256`) so desktop users can connect their OpenRouter account in one browser click without manually copying master keys.
5. **OpenCode (`anomalyco`)**:
   - Exposes two headless interfaces: `opencode serve` (OpenAPI 3.1 REST + `/event` SSE server on loopback, optional HTTP Basic Auth) and `opencode acp` (Agent Client Protocol JSON-RPC 2.0 over stdio). Gives instant access to a user's configured OpenCode providers/subscriptions (Zen/Go, enterprise gateways, 75+ providers).
6. **Agent Client Protocol (ACP) ecosystem**:
   - Open JSON-RPC 2.0 standard (originated by Zed Aug 2025, co-developed with JetBrains) for editor/client <-> coding agent communication over `stdio` or HTTP/WS (`initialize`, `session/new`, `session/prompt`, file diffs, execution plans, interactive permissions, MCP server passthrough).
   - **Native ACP support in 2026**: `copilot --acp` (GitHub Copilot CLI subscription + BYOK), `gemini --acp` (Gemini CLI subscription), `opencode acp`, plus ACP adapters for Claude Code, Codex, Goose, Cline, and JetBrains Junie via the ACP Registry.
7. **`models.dev` open model catalog**:
   - Maintained by Anomaly/OpenCode (`github.com/anomalyco/models.dev`), publishes canonical JSON (`https://models.dev/api.json`, `models.json`, `catalog.json`) with context limits, input/output/cache pricing, tool support, reasoning/effort capabilities, and modalities.

### Feasibility & integration matrix

| Provider / Subscription | Engine Path | Auth Mechanism | Prompt Cache | Effort / Thinking | Mid-Session Switch | Priority |
|---|---|---|---|---|---|---|
| **Anthropic API** | `NativeEngine` (HTTP/SSE) | API key (local secret / env) | Explicit `ephemeral` breakpoints | Adaptive + `effort` | Seamless (native IR) | P1 (MVP) |
| **OpenAI API** | `NativeEngine` (Responses API) | API key (local secret / env) | Automatic prefix cache | `reasoning.effort` + `encrypted_content` | Seamless (native IR) | P1 (MVP) |
| **DeepSeek API** | `NativeEngine` (OpenAI-compat + `reasoning_content`) | API key (local secret / env) | Automatic MLA prefix cache | Thinking mode (`reasoning_content`) | Seamless (native IR) | P1 (MVP) |
| **OpenRouter** | `NativeEngine` (OpenAI-compat + OR extensions) | OAuth PKCE or API key | Provider passthrough + `X-OpenRouter-Cache` | Unified `reasoning` param | Seamless (native IR) | P1 (MVP) |
| **Google Gemini API** | `NativeEngine` (`streamGenerateContent`) | API key (local secret / env) | Implicit / explicit context cache | `thinkingConfig` | Seamless (native IR) | P2 |
| **Ollama / Local / Custom OpenAI-compat** | `NativeEngine` (OpenAI-compat) | Optional bearer / none | KV cache (server-side) | Model-dependent | Seamless (native IR) | P1 (MVP) |
| **Claude Pro / Max / Ultra** | `RuntimeEngine` (`ClaudeStreamAdapter`) | Official `claude` CLI auth (+ `CLAUDE_CODE_OAUTH_TOKEN` on headless hubs) | Native Claude Code caching | `--effort` / session control | Handoff bridge across engines; instant model switch within Claude | P2 |
| **ChatGPT Plus / Pro (Codex)** | `RuntimeEngine` (`CodexAppServerAdapter`) | Official `codex` CLI ChatGPT login | Native Codex caching | `reasoning.effort` in `turn/start` | Handoff bridge across engines; instant model switch within Codex | P2 |
| **OpenCode (Zen / Go / 75+)** | `RuntimeEngine` (`AcpAdapter` via `opencode acp`, or `OpenCodeHttpAdapter`) | User's `opencode` config | Provider-native | Model-dependent | Handoff bridge across engines; instant switch inside OpenCode | P2 |
| **GitHub Copilot Subscription** | `RuntimeEngine` (`AcpAdapter` via `copilot --acp`) | Official Copilot CLI GitHub login | Provider-native | Model-dependent | Handoff bridge | P2 |
| **Gemini CLI Subscription** | `RuntimeEngine` (`AcpAdapter` via `gemini --acp`) | Official Gemini CLI Google login | Provider-native | Model-dependent | Handoff bridge | P2 |
| **Any ACP Agent** | `RuntimeEngine` (`AcpAdapter`) | Agent's own auth | Agent-native | Agent-native | Handoff bridge | P2 |

### Mid-session model & provider switching semantics

Judgment: treat switching as a first-class operation in the composer (`/model` or clicking the footer model pill) with two well-defined mechanics:

1. **Case A: Native Provider <-> Native Provider (e.g. DeepSeek -> Anthropic Opus -> OpenRouter -> Ollama)**
   - The session keeps a single **Canonical Conversation IR** (`harness_turns` table).
   - **Thinking/reasoning translation**: every `ContentPart::Thinking` stores `{ text, signature?, encrypted_blob?, origin_provider }`.
     - Same-provider turns replay `signature` (Anthropic), `encrypted_blob` (OpenAI Responses), or `reasoning_content` (DeepSeek) verbatim.
     - Cross-provider turns drop opaque provider-signed blobs (preventing HTTP 400 validation failures) and either omit thinking or fold a plain summary when switching mid-task; within a single tool-call cycle, model switching is deferred until the current turn finishes (never mid-tool-loop on DeepSeek/Anthropic).
   - **Tool-call ID normalization**: provider adapters deterministically map canonical UUID/short IDs to provider constraints (e.g. Anthropic requires `^[a-zA-Z0-9_-]{1,64}$`; OpenAI Responses uses `call_...`) via a reversible per-turn map.
   - **Prompt cache transparency**: switching providers invalidates upstream prefix caches. The UI inserts a compact divider (`Switched model: deepseek-reasoner -> claude-opus-4-6 (prefix cache resets)`) and immediately updates the footer context-window denominator (`context_limit`) and pricing formula.

2. **Case B: Native <-> Headless Subscription Runtime, or Runtime A <-> Runtime B (e.g. Claude Ultra -> Codex -> DeepSeek API)**
   - Headless runtimes own their internal wire transcript and cannot ingest arbitrary raw messages from another provider.
   - **Seamless Handoff Bridge**: when the user switches across engine boundaries inside a session, `blirp` builds a compact, deterministic handoff block (reusing `crates/blirp/src/memory/handoff.rs`: project memory brief + recent user/assistant turns + active git diff summary + open todo board) and starts/attaches the target runtime segment inside the **same visible `blirp` session timeline** (recording a `segment` boundary in `harness_turns` and a `system` event divider in `events`).
   - Result: from the user's perspective, switching from Claude Ultra to Codex or DeepSeek feels instantaneous inside one continuous conversation, with zero manual copy-pasting.

### Unified model catalog & capabilities discovery

- **Layer 1 (Embedded offline baseline)**: embed a curated JSON snapshot of `models.dev` data at compile time in `crates/blirp-agent/assets/models.snapshot.json` (replacing/extending the static table in `crates/blirp/src/ingest/pricing.rs`). Zero network calls required to run offline.
- **Layer 2 (Optional background refresh)**: when `[providers] refresh_catalog = true` (default matches `update.check`), fetch `https://models.dev/api.json` at most once per 24h into `BLIRP_HOME/cache/models.json` with ETag caching.
- **Layer 3 (Live provider probes)**:
  - OpenRouter: `GET /api/v1/models` (live pricing + context windows + supported parameters).
  - Ollama / local OpenAI-compatible: `GET /api/tags` + `/api/show` or `GET /v1/models`.
  - Headless runtimes: query available models via protocol handshake (`codex app-server` model list, ACP `session/new` capabilities, `opencode` `/config/providers`).
- Every resolved `ModelSpec` carries: `{ provider_id, model_id, display_name, engine_kind, context_limit, max_output_tokens, pricing: Price, supports_tools, supports_vision, supports_cache, effort_levels: Vec<EffortLevel> }`.

---

## 2. Native Rust Harness & SDK Architecture (`crates/blirp-agent`)

### Workspace & crate boundaries

```
blirp/
  crates/
    blirp-core/      # extended: Session engine/model/context fields, HarnessServerMessage /
                     # HarnessClientMessage DTOs (ts-rs), generalized secrets.rs, V21 migration
    blirp-agent/     # NEW pure-Rust harness & SDK crate (zero unsafe_code, zero UI deps)
      src/
        lib.rs       # HarnessManager (owns live sessions, broadcast channels, concurrency)
        ir.rs        # CanonicalMessage, ContentPart, ToolDef, UsageDelta, HarnessEvent
        catalog.rs   # ModelCatalog (embedded models.dev + cache + live probes + pricing)
        engine/
          mod.rs     # SessionEngine trait + SwitchCoordinator (handoff bridge)
          native.rs  # NativeEngine: ReAct loop, parallel tools, compaction, retries, steering
          runtime.rs # RuntimeEngine: wraps headless structured runtimes into SessionEngine
        providers/
          mod.rs     # ProviderAdapter trait + SSE line/frame parser
          anthropic.rs
          openai_responses.rs
          openai_compat.rs  # DeepSeek, OpenRouter, Ollama, Groq, xAI, custom endpoints
          gemini.rs
          oauth.rs   # OpenRouter PKCE local callback helper
        runtimes/
          mod.rs     # RuntimeAdapter trait + subprocess lifecycle (proc_tree kill)
          acp.rs     # Universal ACP JSON-RPC 2.0 client (Copilot, Gemini CLI, OpenCode, etc.)
          claude.rs  # Claude Code bidirectional stream-json + control_request
          codex.rs   # Codex app-server JSON-RPC 2.0 client
          opencode.rs# Optional direct `opencode serve` HTTP+SSE client (fallback/richer metadata)
        tools/
          mod.rs     # Tool trait, ToolRegistry, parallel/serial scheduler
          fs.rs      # read_file, edit_file (similar diff + checkpoint), write_file
          search.rs  # glob, grep (via `ignore` crate)
          shell.rs   # bash/pwsh runner (streaming stdout/stderr + proc_tree kill + timeout)
          memory.rs  # in-process blirp memory tools (mem_search, mem_record, mem_brief, ...)
          board.rs   # todo/plan checklist tool (feeds UI Board drawer)
          subagent.rs# spawn_agent / wait_agent (linked child sessions)
          mcp.rs     # rmcp client manager (stdio + Streamable HTTP MCP servers)
        policy.rs    # PermissionMode (ask/auto_edit/plan/bypass), rule matcher, ApprovalGate
        compact.rs   # Context window estimator + /compact & auto-compaction
    blirp-sync/      # unchanged ALPNs; relays new /api/sessions/:id/stream WS via existing proxy
    blirp/           # daemon wires HarnessManager into AppState, new api/harness.rs routes,
                     # integrates native summarizer into memory/distill.rs
```

### Dependency budget (justified against existing `Cargo.toml`)

| Crate | Status | Why needed |
|---|---|---|
| `reqwest` `0.13` | Existing (add `stream` feature) | Streaming SSE responses from HTTP providers |
| `rmcp` `3.4` | Existing (add `client`, `transport-child-process`, `transport-streamable-http-client-reqwest`) | Native MCP client for user/project MCP servers |
| `ignore`, `portable-pty`, `rusqlite`, `axum`, `tokio`, `ts-rs`, `regex` | Existing | Search tools, shell execution, storage, WS, codegen |
| `similar` `2` (Apache-2.0) | **New** (pure Rust, zero unsafe) | Exact Myers/Patience unified + inline word diffs for `edit_file` live rendering and Review drawer |
| `tokio-stream` `0.1` | **New** (or use `futures-util` already in tree) | Prefer existing `futures-util::StreamExt`; zero new crate needed for SSE (80-line pure-Rust `SseDecoder` over `bytes_stream()` avoids extra deps and gives exact retry/framing control) |
| `keyring` (optional feature) | Deferred to Phase 4+ | `BLIRP_HOME/secrets/` atomic `0600` files (matching `claude_token.rs`) work reliably on headless Linux/SSH/launchd hubs where OS keychains lock out background daemons; optional OS keychain wrapper can be added later |

### Core Rust trait & event sketches

```rust
/// Normalized live stream emitted by BOTH NativeEngine and RuntimeEngine.
/// Persisted in summary form to `events` (redacted, replicated) and streamed live over WS.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessEvent {
    TurnStarted { turn_id: String, provider_id: String, model_id: String, effort: EffortLevel },
    ThinkingDelta { turn_id: String, text: String },
    ThinkingDone { turn_id: String, duration_ms: u64 },
    TextDelta { turn_id: String, text: String },
    ToolCallStarted {
        turn_id: String,
        call_id: String,
        name: String,
        category: ToolCategory, // Read | Edit | Shell | Search | Mcp | Agent | Plan
        input_preview: JsonValue,
    },
    ToolOutputDelta { turn_id: String, call_id: String, stream: OutputStream, chunk: String },
    FileDiff {
        turn_id: String,
        call_id: String,
        path: String,
        hunks: Vec<DiffHunk>,
        checkpoint_id: String, // enables 1-click revert
        lines_added: u32,
        lines_removed: u32,
    },
    ToolCallFinished {
        turn_id: String,
        call_id: String,
        ok: bool,
        duration_ms: u64,
        summary: String,
    },
    ApprovalRequested {
        request_id: String,
        call_id: String,
        tool: String,
        summary: String,
        command_or_path: Option<String>,
        risk: RiskLevel,
    },
    ApprovalResolved { request_id: String, decision: ApprovalDecision },
    UsageUpdated {
        turn_id: String,
        tokens_in: i64,
        tokens_out: i64,
        cache_read: i64,
        cache_write: i64,
        context_used: i64,
        context_limit: i64,
        cost_usd: f64,
    },
    BoardUpdated { items: Vec<BoardItem> },
    SubagentSpawned { child_session_id: String, role: String, status: SessionStatus },
    ModelSwitched { from_model: String, to_provider: String, to_model: String, mode: SwitchMode },
    Compacted { before_tokens: i64, after_tokens: i64, summary_preview: String },
    TurnFinished { turn_id: String, stop_reason: StopReason, duration_ms: u64 },
    Error { code: String, message: String, retryable: bool },
}
```

```rust
#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn id(&self) -> &str;
    async fn list_models(&self, cred: &ProviderSecret) -> Result<Vec<ModelSpec>, AgentError>;
    async fn stream_completion(
        &self,
        req: CompletionRequest,
        cred: &ProviderSecret,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderDelta, AgentError>>, AgentError>;
}

#[async_trait]
pub trait RuntimeAdapter: Send + Sync {
    fn id(&self) -> &str; // "claude_code" | "codex" | "opencode" | "acp:<name>"
    async fn probe(&self) -> RuntimeStatus;
    async fn start_session(&self, cfg: RuntimeSessionConfig) -> Result<Box<dyn RuntimeHandle>, AgentError>;
}
```

### Native agent loop (`engine/native.rs`)

1. **Prompt assembly (prompt-cache-friendly ordering)**:
   - Block 0 (static, cached): `blirp` core system prompt + tool definitions (sorted deterministically by tool name).
   - Block 1 (stable per session, cached): `# blirp memory: <project>` (brief, open threads, recent decisions, gotchas from `memory/render.rs`) + project instruction files (`AGENTS.md` / `CLAUDE.md` if present).
   - Block 2 (append-only): canonical conversation turns (`user`, `assistant`, `tool_result`). Anthropic breakpoints placed after Block 1 and on the penultimate turn.
2. **Streaming & tool scheduling**:
   - Stream text and thinking deltas immediately to WS subscribers (coalesced at ~16 ms frames to avoid UI flood on 200+ tok/s models).
   - When the model emits multiple tool calls in one step: partition into **parallelizable read-only** (`read_file`, `glob`, `grep`, `mem_search`, `mem_brief`, read-only MCP) executed concurrently via `JoinSet` (bounded to 8), followed sequentially by **mutating** tools (`edit_file`, `write_file`, `bash`, mutating MCP) in model order so edits and shell commands never race.
3. **Cancellation & mid-turn steering**:
   - Every active turn holds a `tokio_util::sync::CancellationToken`.
   - User input submitted while `status == Working` supports two modes: **Queue** (default Enter: runs immediately after current turn finishes) or **Steer/Interrupt** (`Ctrl+Enter` or Escape + send: cancels active LLM/tool call cleanly, records partial progress, injects new user message).
4. **Context window tracking & compaction (`compact.rs`)**:
   - Authoritative context usage comes from the provider's latest `usage` (`input + cache_read + cache_write + output`), with a fast local heuristic (`bytes / 4` fallback during streaming before the final usage frame arrives).
   - Crossing 75%: footer bar turns amber. Crossing 90%: sets `sessions.context_near_full_at` (reusing existing `CompactionHint.svelte`!) and turns red with a 1-click `/compact` action.
   - Auto-compaction (optional, on at 92% by default) or manual `/compact [focus]`: summarizes older turns via the session's fast/active model (preserving pinned files, active diffs, and `Board` items), stores a `summary` event, updates `sessions.compacted_at`, and keeps recent turns verbatim.
5. **Retry & resilience**:
   - Exponential backoff + jitter (max 3 attempts) on HTTP 429 / 502 / 503 / 529 / transient stream drops, honoring `Retry-After` headers and emitting `Error { retryable: true }` telemetry in the HUD so the user sees live retry countdowns instead of a frozen screen.
6. **Subagents (`tools/subagent.rs`)**:
   - `spawn_agent(prompt, role, model?, isolated_worktree?)` creates a real child `Session` row with `parent_session_id = parent.id`, inheriting the parent's `project_id` and permission ceiling (a subagent can never exceed its parent's permission mode).
   - Runs concurrently up to `[harness] max_subagents = 4`; parent can await results or continue working; UI displays live count in `<- for agents` and lets the user inspect or cancel any child stream.

### Built-in tools & MCP client (`tools/`)

- **Filesystem (`fs.rs`)**:
  - `read_file`: line offsets + limits, binary/size guard, image base64 passthrough for vision models.
  - `edit_file`: exact search/replace (with ambiguity check) + atomic temp-file write (same pattern as `blirp-core::files::write`). Snapshots pre-edit file hash/bytes into `harness_checkpoints` before writing, computes unified + inline diffs via `similar`, emits `FileDiff` live.
  - `write_file`: atomic create/overwrite with checkpoint + `FileDiff`.
  - Path guard: resolves symlinks; writes outside session `cwd` / worktree always escalate to `ApprovalRequested` (even in `auto_edit` mode).
- **Search (`search.rs`)**: `glob` and `grep` built directly on `ignore::WalkBuilder` + `regex` (already in workspace), respecting `.gitignore` and capping results to prevent context blowup.
- **Shell (`shell.rs`)**:
  - Executes via `pwsh`/`cmd` on Windows and `$SHELL`/`sh` on Unix, with optional `portable-pty` allocation when ANSI/TTY output is needed.
  - Streams stdout/stderr chunks live (`ToolOutputDelta`), enforces default 120s timeout (configurable per call), and kills the entire process tree on cancel/timeout via `crates/blirp-core/src/proc_tree.rs` (Windows Job Object / Unix process group + session).
- **In-process memory tools (`memory.rs`)**: `mem_search`, `mem_session`, `mem_record`, `mem_brief`, `mem_wiki` call `Store` directly inside the daemon (zero stdio MCP overhead on native turns). Headless runtimes continue receiving `blirp mcp` / `/mcp` via launch config.
- **Native MCP client (`mcp.rs`)**:
  - Powered by `rmcp` client (`stdio` via `TokioChildProcess` + Streamable HTTP via `reqwest`).
  - Reads user/project MCP server definitions from `config.toml` `[[mcp.servers]]` and optional `.mcp.json` in the project root (requiring explicit trust approval before first launch, never auto-running untrusted repo `.mcp.json` commands).
  - Namespaces discovered tools as `mcp__<server>__<tool>` and surfaces server health in `/mcp` and the `Details` drawer.

### Permission & secret safety model (`policy.rs`, `blirp-core::secrets`)

- **4 permission modes** (cycled live via `Shift+Tab`, persisted per session):

| Mode | Read / Search / Memory | Edit / Write inside `cwd` | Shell / Out-of-root / Mutating MCP | Visual Badge |
|---|---|---|---|---|
| `ask` (default) | Auto-allow | Prompt user | Prompt user | Neutral |
| `auto_edit` | Auto-allow | Auto-allow | Prompt user | Accent blue/amber |
| `plan` | Auto-allow | Denied (read-only) | Denied (read-only) | Cyan/purple |
| `bypass` | Auto-allow | Auto-allow | Auto-allow (still blocks `.git/config` / `BLIRP_HOME` writes) | Pink/red `>> bypass permissions on` |

- **Allowlist rules**: users can approve `Allow once`, `Allow for session`, or `Allow for project` (persisted as glob patterns like `shell:cargo test *`, `mcp:github:*` in local `settings`, never blindly synced across machines with different security boundaries).
- **Local-only secret store (`crates/blirp-core/src/secrets.rs`)**:
  - Generalizes `claude_token.rs`: stores API keys and OAuth tokens under `BLIRP_HOME/secrets/providers/<provider_id>.json` (`0700` dir, `0600` atomic temp+rename files on Unix; user profile ACL on Windows).
  - **Hard invariants**: secrets never enter `blirp.db`, never appear in `outbox`/`hub_log`, never appear in daemon logs, never return over HTTP API (API returns `{ configured: bool, source: "secret" | "env" | "oauth" | "cli", hint: "sk-...4f9a" }` only).
  - `crates/blirp-core/src/redact.rs` automatically registers active secret values (or known key prefixes) so accidental tool/shell output is redacted before persisting to `events`.

### Integration with existing `blirp` subsystems

1. **SQLite schema & migrations (`crates/blirp-core/src/store/migrations.rs`, V21)**:
   - Additive columns on `sessions` (all nullable / defaulted):
     - `engine_kind TEXT NOT NULL DEFAULT 'pty' CHECK(engine_kind IN ('pty','native','runtime'))`
     - `provider_id TEXT NULL`, `model_id TEXT NULL`, `effort TEXT NULL`, `permission_mode TEXT NULL`
     - `context_used INTEGER NOT NULL DEFAULT 0`, `context_limit INTEGER NOT NULL DEFAULT 0`
     - `cache_read_tokens INTEGER NOT NULL DEFAULT 0`, `cache_write_tokens INTEGER NOT NULL DEFAULT 0`
   - New **local-only** (non-replicated) tables:
     - `harness_turns(session_id TEXT, turn_seq INTEGER, segment_id TEXT, engine_kind TEXT, provider_id TEXT, model_id TEXT, role TEXT, canonical_json TEXT, created_at INTEGER, PRIMARY KEY(session_id, turn_seq))`: exact provider-replayable IR (including encrypted reasoning blobs and tool-call signatures).
     - `harness_checkpoints(id TEXT PRIMARY KEY, session_id TEXT, turn_seq INTEGER, path TEXT, pre_hash TEXT NULL, pre_blob BLOB NULL, post_hash TEXT NULL, created_at INTEGER)`: enables instant per-edit or per-turn file revert from the `Review` drawer.
     - `harness_board(session_id TEXT PRIMARY KEY, items_json TEXT, updated_at INTEGER)`: current task checklist for the `Board` drawer.
   - **Replicated `events` table**: `NativeEngine` and `RuntimeEngine` write clean, redacted `Event` rows directly on turn milestones (`user`, `assistant`, `tool_call`, `tool_result`, `file_edit`, `summary`, `system`) through `Store::apply(Change)`. Zero transcript-file tailing or scraping needed for harness sessions; FTS5 search (`events_fts`), memory distillation, and session detail views work immediately.
2. **`blirp-sync` compatibility**:
   - All new `Session` fields carry `#[serde(default)]` in `model.rs`. Existing v0.4.x nodes deserialize `Session` with `#[serde(default)]` safely only if unknown fields are tolerated; verify `Session` does **not** use `deny_unknown_fields` (confirmed: `Session` in `model.rs:250` does not set `deny_unknown_fields`). However, to ensure hub/nodes replicate the new `engine_kind`/`model_id`/`context_*` columns cleanly without silent loss on mixed versions, bump `SYNC_VERSIONS` from `&[3]` to `&[4]` (matching `blirp`'s established v0.2.1 policy where `UpdateNeeded` tells the user which machine to update).
   - **Cloud sessions**: running a native or runtime harness session on the hub works identically to cloud PTY sessions because `blirp/proxy/1` already proxies HTTP and WebSocket routes (`/api/sessions/:id/stream`) between node and hub!
   - **API keys on cloud sessions**: the hub uses its own local `~/.blirp/secrets/` (consistent with `claude_token.rs`); keys are never transmitted from laptop to hub unless the user explicitly configures the hub.
3. **Memory engine (`crates/blirp/src/memory/`)**:
   - **Injection**: `NativeEngine` injects `render::render_memory(...)` directly into Block 1 of the system prompt. `RuntimeEngine` passes memory via each runtime's native mechanism (Claude `--append-system-prompt`, Codex `developer_instructions`, ACP initial system/context block).
   - **Distillation (`distill.rs`)**: add `Summarizer::Native` (using a configured fast/cheap provider+model, e.g. DeepSeek, Haiku, Gemini Flash, OpenRouter, or Ollama) alongside existing `Auto | Claude | Codex | Ollama | None`. When `Summarizer::Auto` runs and no CLI summarizer is preferred, it can automatically use the user's configured default fast native provider.
4. **Configuration (`crates/blirp-core/src/config.rs`)**:
   - Add optional `[harness]`, `[providers]`, and `[mcp]` sections to `Config` (all `#[serde(default, deny_unknown_fields)]` so existing `config.toml` files load unchanged):
     ```toml
     [harness]
     default_provider = "anthropic"
     default_model = "claude-sonnet-4-6"
     default_effort = "high"
     default_permission_mode = "ask"
     auto_compact_threshold = 0.90
     max_subagents = 4
     verbose_stream = true

     [providers.deepseek]
     enabled = true
     base_url = "https://api.deepseek.com"

     [providers.openrouter]
     enabled = true

     [providers.ollama]
     enabled = true
     base_url = "http://127.0.0.1:11434"

     [[mcp.servers]]
     name = "github"
     transport = "stdio"
     command = "npx"
     args = ["-y", "@modelcontextprotocol/server-github"]
     ```

---

## 3. Modernized CLI-DNA Desktop UI Blueprint (`web/` Svelte 5)

### Design philosophy: Desktop craft + CLI transparency

Combine the calm, spatial clarity of modern desktop AI apps (Antigravity, Codex Desktop, Claude Code Desktop) with the high-density, zero-magic operational visibility of the Claude Code terminal layout:
- **Never hide what the agent is doing**: show code diffs streaming live as edits happen, live shell output as commands run, exact tool inputs/outputs, exact context window consumption, live cost, elapsed time, active effort, and permission posture at all times.
- **Keyboard-first without being keyboard-only**: every CLI shortcut (`Shift+Tab`, `/effort`, `/model`, `/compact`, `<-` for agents, `Ctrl+K` command palette, `y/a/n` approvals) works natively AND has a clean, clickable desktop affordance.
- **Consistent with `blirp`'s existing Svelte 5 design system**: reuse `app.css` theme tokens, `@lucide/svelte` icons, `SessionSidebar.svelte`, `TopBar.svelte`, `CommandPalette.svelte`, `MemoryPanel.svelte`, and `AppState` (`web/src/lib/app.svelte.ts`).

### Workspace wireframe (desktop single-pane view)

```text
+---------------------------------------------------------------------------------------------------+
| [blirp]  Projects / blirp / Sessions / Fix WS reconnect       [Split] [Grid] [Terminal] [Settings]|
+---------------------+-------------------------------------------------------+---------------------+
| SESSIONS       [+]  | • full   $0.14   18s   git:main (worktree)   [Review] [Audit] [Board] [Details -]
| > blirp (2 live)    +-------------------------------------------------------+---------------------+
|   * Fix WS re...    |                                                       | DRAWER (collapsible)|
|     Sonnet · 24%    |  > Fix the reconnect race in terminal.rs and add test | [Review | Audit |   |
|   o Add pricing...  |                                                       |  Board  | Details]  |
| > other-app         |  v Thought for 2.4s (click to expand)                 |                     |
|                     |                                                       | Changed files (2)   |
| Chats               |  [Read] crates/blirp/src/api/terminal.rs (1..140)     | M api/terminal.rs   |
|   Quick regex...    |  [Grep] "snapshot" -> 4 matches in 2 files            |   +14 -6  [Revert]  |
|                     |                                                       | M tests/daemon.rs   |
|                     |  I found the race: the exit frame can interleave...   |   +28 -0  [Revert]  |
|                     |                                                       |                     |
|                     |  +--[ Edit: crates/blirp/src/api/terminal.rs ]--+     | ------------------- |
|                     |  |  84   let Some(term) = state.pty.get(&id)    |     | Or Board tab:       |
|                     |  | -85   else { return Err(not_found()); };     |     | [x] Trace race      |
|                     |  | +85   else { return send_stored_exit(id); }; |     | [>] Patch handler   |
|                     |  |                           [Open] [Revert]    |     | [ ] Run cargo test  |
|                     |  +----------------------------------------------+     |                     |
|                     |                                                       | Subagents (1 live)  |
|                     |  +--[ Shell: cargo test -p blirp daemon ]-------+     | * test-runner (12s) |
|                     |  | running 14 tests                             |     |   running tests...  |
|                     |  | test terminal_exit_race ... ok               |     |                     |
|                     |  | [exit 0 · 4.2s]                     [Stop]   |     |                     |
|                     |  +----------------------------------------------+     |                     |
|                     |                                                       |                     |
|                     |  +--------------------------------------------------+ |                     |
|                     |  | [Approval] Shell: git push origin blirp/fix-ws   | |                     |
|                     |  | [Allow once (y)] [Allow session (a)] [Deny (n)]  | |                     |
|                     |  +--------------------------------------------------+ |                     |
|                     +-------------------------------------------------------+                     |
|                     | ----------------------------------------------------- |                     |
|                     | > Try "fix typecheck errors" or type / for commands   |                     |
|                     |   [@files] [Attach]                      [Queue/Send] |                     |
|                     | ----------------------------------------------------- |                     |
|                     | ◆ Opus 4.6 (Claude) | [▓▓▓▓▓░░░░░░░░░░] 24% | 240k/1.0M       • high · /effort
|                     | >> bypass permissions on (shift+tab to cycle) · <- for agents (1)           |
+---------------------+-------------------------------------------------------+---------------------+
```

### Component breakdown (`web/src/lib/harness/` & `web/src/lib/components/`)

1. **`SessionPane.svelte` dispatcher**:
   - Checks `session.engine_kind`:
     - `'native' | 'runtime'` -> mounts `<HarnessPane {session} {autofocus} />`.
     - `'pty'` -> existing `<Terminal />` (live) or `<SessionDetail />` (ended).
   - Zero disruption to Split View (up to 4 panes), Grid View, or existing PTY sessions.
2. **Top CLI Status Strip (`HarnessHeader.svelte`)**:
   - Left cluster: status dot + permission/verbosity profile (`• full` / `• compact`), live session cost (`$0.00`), live turn elapsed timer (`0s`, ticks at 100ms while streaming), branch/worktree badge, and active engine badge (`Native` vs `Claude Sub` vs `Codex Sub` vs `ACP`).
   - Right cluster (directly inspired by screenshot): 4 toggleable drawer pills + collapse toggle `[-]`:
     - **`Review`**: live aggregated diff of all files modified in this session (or git worktree), side-by-side / unified toggle, per-file and per-hunk `Revert` (via `harness_checkpoints`), and commit/PR shortcut.
     - **`Audit`**: chronological structured log of every tool call, permission decision, secret redaction trigger, MCP call, and provider HTTP retry/error.
     - **`Board`**: live agent task checklist (`harness_board`) + subagent cards with live status, token usage, and one-click focus.
     - **`Details`**: reuses existing `MemoryPanel.svelte` (injected `# blirp memory` block, brief, records) plus context token breakdown (system / memory / tools / conversation / cache hit ratio) and active MCP servers.
3. **Verbose Live Execution Stream (`HarnessStream.svelte`)**:
   - **Live "code moving" experience**:
     - `Edit` and `Write` tool cards render unified diffs with word-level highlight immediately as the tool completes (and stream partial patch preview for large edits), with file path links, line counts (`+14 -6`), and a `[Revert]` button.
     - `Shell` tool cards stream stdout/stderr in real time in a monospace viewport (converting ANSI SGR color codes cleanly without spinning up a full `xterm.js` instance per command!), auto-scrolling with a `Follow` lock and collapsing to the last 8 lines once finished (expandable on click).
     - `Read` / `Glob` / `Grep` / `Memory` calls group into tight, high-signal monospace strips (e.g., `Read 3 files · Grep "snapshot" (4)` in compact mode, or one crisp line per call in `full` verbose mode) so the developer sees every step without huge card padding.
     - `Thinking` blocks stream live with a subtle monospace/dimmed treatment and elapsed timer (`Thought for 2.4s`), defaulting to collapsible after completion (user toggleable in Settings > Appearance).
   - **Inline Approval Banner**: pins at the bottom of the stream (never hidden in a blocking modal that obscures the diff!) with keyboard shortcuts `y` (allow once), `a` (allow session), `n` (deny), or typing feedback to redirect the agent.
   - **Subagent Stack Navigation (`<- for agents`)**: pressing `Alt+Left` / clicking `<- for agents` opens a lightweight agent breadcrumb/strip to switch the stream pane into any live/completed child subagent and back to parent (`Esc` or breadcrumb click).
4. **CLI-DNA Prompt Composer & Footer HUD (`HarnessComposer.svelte`)**:
   - Framed by clean top/bottom hairlines (`1px solid var(--border)`), monospace `>` prompt prefix, auto-growing textarea.
   - **Slash commands** (instant local popup menu + fuzzy filter):
     - `/model [query]` -> opens model & provider switcher grouped by Direct APIs vs. Subscriptions (shows context size, cost, cache support, auth status).
     - `/effort [low|medium|high|xhigh]` -> updates reasoning effort for next turn.
     - `/compact [focus]` -> triggers manual context compaction.
     - `/mode [ask|auto_edit|plan|bypass]` -> switches permission mode (same as `Shift+Tab`).
     - `/review`, `/audit`, `/board`, `/details` -> toggles right drawer tabs.
     - `/memory` -> opens project memory / lets user save a record.
     - `/mcp` -> lists connected MCP servers and tools.
     - `/terminal` -> toggles an inline auxiliary shell PTY drawer (reusing `Terminal.svelte`) in the session's `cwd`/worktree.
     - `/fork` -> forks session (into same or different model/provider).
     - `/clear` -> starts a clean turn segment while preserving project memory.
   - **`@` Mentions & Attachments**: `@` fuzzy-searches project files (using existing files index) and memory records; drag-and-drop / paste images and files uploads via existing `POST /api/sessions/:id/uploads`.
   - **Message Queueing**: while `status == Working`, pressing Enter queues the prompt visibly right above the composer (`Queued (1) · [Steer now] [Remove]`); `Ctrl+Enter` interrupts and steers immediately.
   - **Footer Telemetry Bar** (directly below composer hairline):
     - Line 1: `◆ <Model Name>` (clickable model picker, subtle provider tag) `|` segmented 20-block context progress bar `[▓▓▓▓▓░░░░░░░░░░] 24% | 240k / 1.0M` (hover popover shows `input / output / cache read / cache write` + `% cached`; amber >= 75%, red >= 90%); right-aligned: `• <effort> · /effort`.
     - Line 2: permission indicator (`>> bypass permissions on (shift+tab to cycle)` in accent pink/red when bypassed; subtle muted badge for `ask` / `auto-edit` / `plan`) `· <- for agents` (with live badge count when subagents exist).
5. **Responsive & multi-view behavior**:
   - **Split View (`SessionsView.svelte`, 2-4 panes)**: right drawer auto-closes on narrow panes (opens as overlay sheet on click); footer HUD compacts to single line (`◆ Opus · 24% · high · bypass`).
   - **Grid View (`GridView.svelte`)**: live harness tiles show project + title, active model, animated last-action line (`Editing terminal.rs...` / `Waiting for approval`), and mini context bar; clicking focuses or opens approval inline.
   - **Phone / LAN Portal**: drawers render as bottom sheets; composer sticks cleanly above mobile keyboard; `Shift+Tab` mode and `/effort` remain tap-accessible pills.
6. **Coexistence in `NewSessionDialog.svelte` & Settings**:
   - `NewSessionDialog.svelte` defaults to **Native Harness**: Project/Folder + Model/Provider selector (remembers last used) + Effort + Permission Mode + Worktree + Memory toggle + optional first prompt.
   - Secondary segmented tab **`Terminal / CLI`** preserves the exact existing launcher (`Shell`, `claude`, `codex`, `opencode`, custom PTY commands) untouched.
   - New **Settings > Providers** tab (`web/src/screens/settings/Providers.svelte`):
     - Direct API Providers: status badge, paste API key (stored via `PUT /api/providers/:id/secret`, never echoed back), OpenRouter "Connect with OAuth" PKCE button, custom base URL, test connection button.
     - Subscription Runtimes: auto-detected installed runtimes (`claude`, `codex`, `opencode`, `copilot`, `gemini`, custom ACP binaries) with version + auth status + enable toggle.
     - MCP Servers: list/add/toggle `stdio` and Streamable HTTP servers with live tool counts.

### Axum HTTP & WebSocket streaming protocol (`crates/blirp/src/api/harness.rs`)

All message structs live in `crates/blirp-core/src/model.rs` and auto-export to `web/src/lib/api/types.gen.ts` via `cargo test -p blirp-core export_bindings`.

- **REST routes** (protected by existing `require_auth`, `Principal` checks, `check_origin`, `check_local_host`; automatically relayed by `blirp/proxy/1` for cloud sessions):
  - `GET /api/providers` -> list providers, runtimes, auth status (never secrets), and resolved `ModelSpec` catalog.
  - `PUT /api/providers/{id}/secret` / `DELETE /api/providers/{id}/secret` -> write/clear local secret (`Admin`, local listener only).
  - `POST /api/providers/openrouter/oauth/start` -> starts loopback PKCE callback flow (`Local` only).
  - `POST /api/sessions` -> extended `LaunchSession` accepts `engine_kind?: "native" | "runtime" | "pty"`, `provider_id?`, `model_id?`, `effort?`, `permission_mode?`.
  - `POST /api/sessions/{id}/revert` -> restores a `harness_checkpoints` entry (`Control`).
  - `GET /api/sessions/{id}/diff` -> live session diff summary (`Review` drawer).
- **WebSocket route**: `GET /api/sessions/{id}/stream` (uses existing `/api/ws-ticket` single-use ticket on `Local`, device cookie on `Portal`, relayed over `iroh` on `Proxy`).
  - **Reconnect / Replay contract** (mirrors PTY snapshot reliability without terminal scraping):
    - Client optionally passes `?after_seq=N`.
    - Server sends `HarnessServerMessage::Snapshot { session, board, pending_approvals, events, last_seq, active_turn_buffer }` on connect (or incremental `Replay` when `after_seq` is still inside the in-memory ring buffer, capped at 4,096 frames / 8 MiB).
    - Server then streams sequenced `HarnessServerMessage::Event { seq, event: HarnessEvent }` frames in real time.
    - If a client lags past the broadcast channel buffer, server sends `LagReset` followed by a fresh `Snapshot` (never silently drops diffs or approvals).
    - If the client lacks control rights (`Portal` without control permission), server sends `Readonly` and ignores mutating client frames.
  - **Client -> Server (`HarnessClientMessage`)**:
    - `SendPrompt { text, attachments, mode: "queue" | "steer" }`
    - `CancelTurn`
    - `Approve { request_id, decision: "allow_once" | "allow_session" | "allow_project" | "deny", message? }`
    - `SwitchModel { provider_id, model_id }`
    - `SetEffort { effort }`
    - `SetPermissionMode { mode }`
    - `Compact { focus? }`

---

## 4. Phased Implementation Roadmap, Risks & Verification

### Phased delivery plan

#### Phase 0: Core schema, secrets, catalog & crate scaffold
- **Scope**:
  - Add `crates/blirp-agent` to `Cargo.toml` workspace members.
  - Add `crates/blirp-core/src/secrets.rs` (generalizing `claude_token.rs` with backward compatibility for `secrets/claude_oauth_token`).
  - Add SQLite migration `V21` (`sessions` additive columns + local-only `harness_turns`, `harness_checkpoints`, `harness_board`) and `Config` `[harness]` / `[providers]` / `[mcp]` sections.
  - Implement `crates/blirp-agent/src/catalog.rs` with embedded `models.dev` snapshot + `pricing.rs` bridge.
  - Define `HarnessEvent`, `HarnessServerMessage`, `HarnessClientMessage`, `ModelSpec`, `ProviderInfo` in `blirp-core/src/model.rs` and regenerate `types.gen.ts`.
- **Exit criteria**: `cargo test --workspace` + `export_bindings` green; existing PTY sessions and `config.toml` files unaffected.

#### Phase 1: MVP native harness + direct API providers + core CLI-DNA UI
- **Scope**:
  - Implement pure-Rust SSE parser + 4 native HTTP `ProviderAdapter`s: **Anthropic Messages API**, **OpenAI Responses API**, **DeepSeek API** (with `reasoning_content` preservation), **OpenRouter** (API key + PKCE OAuth) + **Ollama / OpenAI-compatible**.
  - Implement `NativeEngine` ReAct loop (`engine/native.rs`) with streaming deltas, cancellation, retries, and context usage accounting.
  - Implement core built-in tools (`read_file`, `edit_file` with `similar` diffs + checkpoints, `write_file`, `glob`, `grep`, `shell` with streaming output + `proc_tree` kill, `board`, in-process `memory` tools) and `policy.rs` (`ask`/`auto_edit`/`plan`/`bypass`).
  - Wire `GET /api/sessions/{id}/stream`, `GET/PUT /api/providers`, and `POST /api/sessions/{id}/revert` into `crates/blirp/src/api/harness.rs`.
  - Build Svelte 5 `HarnessPane`, `HarnessHeader`, `HarnessStream` (streaming markdown, collapsible thinking, live inline diffs, streaming shell output, inline approval bar), `HarnessComposer` (slash commands, `@` mentions, segmented context bar, `/effort`, `Shift+Tab` mode cycle), and `Settings > Providers`.
  - Wire `SessionPane.svelte` and `NewSessionDialog.svelte` (Native Harness default, Terminal/CLI secondary tab).
- **Exit criteria**: Start a native session on Anthropic, DeepSeek, OpenRouter, or Ollama; watch live edits + shell output stream in real time; approve/deny a tool call; revert an edit; switch models mid-session between DeepSeek and Anthropic; reload the app mid-stream and recover full state without loss.

#### Phase 2: Headless subscription runtimes & unified switching
- **Scope**:
  - Implement `RuntimeEngine` + 3 core headless adapters (zero PTY):
    1. `AcpAdapter` (`runtimes/acp.rs`): universal JSON-RPC 2.0 ACP client unlocking `opencode acp`, `copilot --acp`, `gemini --acp`, and any ACP registry agent.
    2. `ClaudeStreamAdapter` (`runtimes/claude.rs`): bidirectional `claude -p --input-format stream-json --output-format stream-json --verbose` with `control_request` permission bridge and `--resume` support (full Claude Pro/Max/Ultra compliance).
    3. `CodexAppServerAdapter` (`runtimes/codex.rs`): long-lived `codex app-server` JSON-RPC 2.0 client with interactive approvals and `thread/fork` (full ChatGPT Plus/Pro compliance).
  - Add Google Gemini direct API adapter (`providers/gemini.rs`).
  - Implement `SwitchCoordinator` handoff bridge for seamless Native <-> Subscription Runtime switching inside one session timeline.
  - Add right-drawer tabs (`Review`, `Audit`, `Board`, `Details`) and inline auxiliary shell PTY drawer (`/terminal`).
- **Exit criteria**: Run Claude Ultra, Codex, and OpenCode sessions entirely inside `HarnessPane` with zero `xterm.js` PTY; approve tool calls via the same inline UI; switch mid-session from Claude Ultra to DeepSeek API via automatic handoff bridge.

#### Phase 3: Native MCP client, subagents, compaction & memory distiller
- **Scope**:
  - Enable `rmcp` client features (`stdio` + Streamable HTTP) in `tools/mcp.rs` with explicit `.mcp.json` trust gate and `/mcp` UI inspector.
  - Implement `tools/subagent.rs` (`spawn_agent` -> linked child `sessions` with `parent_session_id`), live `<- for agents` navigation switcher, and `Board` subagent lanes.
  - Implement `/compact` + automatic context compaction (`compact.rs`) wired to `sessions.compacted_at` and `context_near_full_at`.
  - Add `Summarizer::Native` to `crates/blirp/src/memory/distill.rs` so automatic project memory works with zero external CLIs installed.
- **Exit criteria**: Native session calls an external MCP server, spawns a subagent viewable via `<- for agents`, compacts context cleanly at 90%, and distills session memory using a configured native API provider.

#### Phase 4: Sync, cloud sessions, Grid/Split polish & portal parity
- **Scope**:
  - Bump `blirp-sync` `SYNC_VERSIONS = &[4]` to replicate new `Session` metadata cleanly across hub/nodes.
  - Verify cloud native/runtime sessions running on the hub over `iroh` `blirp/proxy/1` (including WS `/api/sessions/:id/stream` reconnect and remote approval round-trips).
  - Upgrade `GridView.svelte` tiles to render live compact harness activity + inline approval indicators; polish narrow Split View and phone-width LAN portal bottom sheets.
  - Update `docs/ARCHITECTURE.md`, `docs/agents.md`, `docs/configuration.md`, `docs/api.md`, `docs/security.md`.
- **Exit criteria**: Start a native harness session on a paired hub machine from a laptop, close the laptop lid, reopen, reattach to the live stream cleanly, and review diffs from a phone over the LAN portal.

### Key risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| **Subscription ToS / protocol drift** (e.g. Anthropic OAuth crackdown, CLI flag changes) | Broken subscription adapters or user account risk | Never scrape/spoof consumer OAuth tokens. Route subscriptions strictly through official headless protocols (`claude` stream-json, `codex app-server`, ACP). Version-probe each runtime on startup and fail with actionable upgrade guidance. |
| **Prompt-cache invalidation on mid-session model switch or system-prompt churn** | Unexpected token costs & latency spikes | Keep Block 0 + Block 1 strictly deterministic; warn inline on cross-provider switches; track `cache_read` vs `input` visibly in the footer HUD tooltip. |
| **Provider reasoning-block incompatibilities** (DeepSeek 400 on missing `reasoning_content`, OpenAI `encrypted_content`, Anthropic `signature`) | Hard turn failures during tool loops or switches | Tag every `Thinking` part with `origin_provider` in `harness_turns`; forbid mid-tool-loop model switches; replay opaque blobs only to their origin provider. |
| **Streaming backpressure & huge diffs/shell output** | WebView/browser jank or WS disconnect | Coalesce text deltas (~16 ms), cap per-tool streamed stdout in live preview (e.g. 256 KiB head+tail with "view full output" fetch), bound WS replay buffer with clean `LagReset + Snapshot`. |
| **Windows shell, quoting, path, and process-tree edge cases** | Zombie child processes or mangled paths on Windows | Reuse `blirp-core::proc_tree` (Windows Job Object with `KILL_ON_JOB_CLOSE`), `dunce::canonicalize`, and existing `agents.rs` Windows shim unwrapping for stdio MCP/ACP subprocesses. |
| **Untrusted repo `.mcp.json` or prompt-injected tool calls** | Arbitrary local code execution | Never auto-start project `.mcp.json` servers without explicit per-project trust approval; enforce path containment outside `cwd`; never let `bypass` silently write to `BLIRP_HOME` or `.git/config`. |
| **Binary size & Rust compile time growth** | Slower CI and heavier single binary | Reuse existing workspace crates (`reqwest`, `rmcp`, `ignore`, `tokio`); add only `similar` as a new runtime dep; isolate all harness code in `crates/blirp-agent` for parallel Cargo compilation. |

### Verification gates (every phase)

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test -p blirp-core export_bindings
pnpm -C web check && pnpm -C web test && pnpm -C web build
cargo build -p blirp && pnpm -C web e2e
```

Phase-specific test suites to add alongside each milestone:
- **Mock SSE provider harness** (`crates/blirp-agent/tests/`): deterministic tests for Anthropic, OpenAI Responses (`encrypted_content`), DeepSeek (`reasoning_content` tool loop), OpenRouter, retry/429 backoff, cancellation/steering, and cross-provider switching.
- **Mock stdio JSON-RPC harness**: deterministic tests for `AcpAdapter`, `ClaudeStreamAdapter` (`control_request` approvals), and `CodexAppServerAdapter` (`thread/start`, `turn/start`, approvals).
- **Tool & policy security tests**: path-traversal rejection, symlink escape rejection, `plan` mode write denial, checkpoint/revert round-trip, Windows/Unix process-tree kill on timeout, secret redaction before `events` persistence.
- **Playwright E2E (`web/e2e/`)**: native session launch against mock provider, live diff render + revert, `Shift+Tab` permission cycle, `/model` + `/effort` switch, WS disconnect/reconnect recovery, split view + secondary PTY terminal tab coexistence.
