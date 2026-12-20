# Changelog

All notable changes to blirp are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and blirp adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Before 1.0, data
formats can still change between minor versions.

The release workflow publishes the section of a version as its release notes,
so every tag needs one.

## [Unreleased]

## [0.7.5] - 2026-12-20

### Fixed

- **Bypass-mode policy guards and immutable approval UI**: narrowed `PolicyEngine`'s hard shell guard in `Bypass` mode so read-only commands inspecting `.git/config` or non-secret `BLIRP_HOME` paths (such as `logs/` or read-only DB queries) no longer trigger false `HIGH RISK` prompts, while keeping `.git/hooks`, `BLIRP_HOME` secrets (`runtime.json`, `identity.key`, `secrets/`, `tls/`), `..` traversals, directory-change escapes, recursive root scans, and mutating commands guarded; propagated hard-guard risk/reasons across CLI runtimes, stopped writing dead `harness_allowlist` entries for immutable guards, and hid non-functional `Allow session` / `Allow project` buttons (and the `a` shortcut) on immutable hard-guard cards in `HarnessStream`.
- **Subagent provider routing, ACP 3-minute MCP timeouts, and Codex phantom children**: accepted `provider` alongside `provider_id` in `spawn_agent` so cross-provider calls no longer silently fall back to the parent provider; auto-promoted long-running foreground ACP `spawn_agent` calls to background at 150 s with an atomic CAS handoff before Antigravity's 180 s MCP deadline so children aren't stranded in `detached`; filtered non-spawn Codex collab control calls (`wait`, `close_agent`, `send_input`, etc.) out of child-session creation while preserving `collab_call_by_thread` routing; and disabled `code_mode` for `claude_code` sessions in `Plan` mode so Claude reviewers aren't instructed to call a plan-blocked `mcp__blirp__code_exec`.
- **Usage accounting, telemetry hygiene, and secret redaction**: redacted secrets in `ToolOutputDelta`, `ToolCallFinished`, and `ToolCallStarted` inside `emit_locked` before persistence or broadcast; upserted duplicate `ToolCallStarted` frames by `(turn_id, call_id)` in place to eliminate Claude Code's 2:1 start-event inflation in SQLite; emitted `TurnStarted` and monotonic usage with `catalog.rs` cost fallback for external subagent children; guarded `backfill_session_tree` against zeroing parent `tokens_in` on mismatched child repairs; clamped `context_used` against `context_limit`; suppressed duplicate `runtime_protocol_error` events after runtime-emitted errors; normalized raw ACP shell command titles to `Shell`; and included `cache_read_tokens` + `cache_write_tokens` in `StatusPopup` provider and session token totals.
- **Code Mode sandbox ergonomics and daemon log noise**: sanitized ANSI/control characters in `$().json()`, mapped blocked dynamic `import()` to an actionable sandbox hint, improved directory-read errors in `read_file`, added `WARN` logging for `code_exec` and runtime turn failures, deduplicated repeated file-sync mass-delete hold and P2P hub disconnect warnings, and slowed `SyncError::ReleaseMismatch` retries to 5 minutes (resetting to normal backoff after upgrade).

## [0.7.4] - 2026-12-17

### Added

- **Inline media previews and OS default-app opener in Files**: `FileEditorTab` now previews local images (clickable to open the lightbox), video, audio, and PDFs (with `frame-src 'self' blob:` in the daemon CSP) inline instead of failing with a binary-file error, shows a clean card for non-text/large files, adds `OpenTarget::System` ("Open" with the OS default application while refusing executable, script, shortcut, `PATHEXT`, and extensionless files with `422 unsafe_file_type`), and renders clickable directory breadcrumbs for external and `~/` paths.

### Fixed

- **Local file, media, and folder access outside project roots**: allowed local admin clients (`principal.admin == true`) to view, edit, preview, open, and reveal any local disk file or folder (such as Antigravity brain artifacts, Claude plans, and `~/` paths) while keeping UNC/network paths (`403 path_outside_root`) and blirp secret files (`runtime.json`, `identity.key`, `secrets/`, `tls/`) blocked and preserving strict project-root confinement for remote/portal/sync callers; `GET /api/sessions/{id}/media` also returns `X-Blirp-Resolved-Path` for local admins so copy/open/reveal use the exact resolved file.
- **Windows Explorer reveal, slash normalization, and foreground window focus**: replaced raw `explorer.exe` launches with Win32 `SHOpenFolderAndSelectItems` (file reveal) and `ShellExecuteExW` under STA COM (folder and default-app open) using normalized backslash paths without `\\?\` prefixes, added a Windows focus watcher that brings new or reused Windows 11 tabbed Explorer and launched app windows to the front, and added a daemon-origin-verified `allow_foreground` Tauri desktop command (`AllowSetForegroundWindow(ASFW_ANY)`) so opened folders and editors appear on top instead of hiding behind the browser or app.

## [0.7.3] - 2026-12-16

### Changed

- **Composer Code Mode pill**: shortened the Code Mode toggle label from `Code on` to `Code`, relying on its red active highlight to indicate on/off state.

### Fixed

- **Fresh media previews on overwritten files**: switched `GET /api/sessions/{id}/media` from `Cache-Control: private, max-age=300` to `Cache-Control: no-cache` with SHA-256 `ETag` / `If-None-Match` (`304 Not Modified`) revalidation (including header pass-through on remote session proxies), and replaced the web client's eternal `blobCache` with an ETag-revalidating cache that queues mid-flight overwrites, safely retires replaced blob URLs, revalidates on file/tool/turn activity, and revalidates before opening the media lightbox.
- **Auto-refreshing file and code viewers**: added silent background refresh to both the session Files drawer (`FileEditorTab`) and the Project Files viewer (`Files.svelte`) on stream activity ticks, tab activation, window focus/visibility, and periodic visible polls without loading flicker or clobbering unsaved edits (showing a non-destructive `File changed on disk` reload banner when dirty, guarding against save races, and surfacing deleted files).
- **Empty-session model switches**: added `SwitchMode::Initial` so switching providers/models before any conversation turn (ignoring worktree setup `System` events) updates the session in place without generating a handoff summary or inserting a `handoff bridge` divider over the welcome screen, while preserving pre-existing fork handoffs and keeping mid-conversation cross-runtime handoffs intact.

## [0.7.2] - 2026-12-16

### Fixed

- **Duplicate Codex sessions in Chats & harness dedup**: stopped external Codex transcript ingest from re-ingesting blirp's own `codex app-server` rollouts (`session_meta.payload.originator == "blirp"` across main turns, subagents, prompt suggestions, and compactions), persisted `cwd`/`branch`/`git_remote` across incremental Codex ingest cursors so header-only or `BLIRP_HOME`-excluded first passes never fall back to `$HOME` (`Chats`), broadened `session_by_agent_id` and `unlinked_blirp_sessions` to match `provider_id` alongside `agent` (covering subagents and switched-provider sessions), and added a one-shot cleanup (`ingest.cleanup.blirp_codex_v1`) to remove existing duplicate external Codex rows and their distiller-only records.
- **Codex Code Mode reliability across all permission modes**: configured loopback `blirp` / `blirp_harness*` MCP tools (`code_exec`, `spawn_agent`, `ask_user`) with `approval_mode = "approve"` in Codex so `Plan` mode (`approvalPolicy = "never"`) no longer rejects `mcp__blirp__code_exec` calls (while blirp enforces its own inner `PolicyEngine` + `ApprovalGate`), added explicit Codex `tools.mcp__<server>__code_exec` invocation guidance gated on `code_mode_active` so Codex stops colliding with its built-in `functions.exec` isolate, and wired `code_mode_delta_prompt` into resumed Codex threads.

## [0.7.1] - 2026-12-15

### Added

- **Free offline local Whisper voice dictation**: replaced broken Web Speech-only dictation with a local `@huggingface/transformers` ONNX Whisper Web Worker (`whisper-tiny.en`, `whisper-tiny`, `whisper-base.en`, `whisper-base`) backed by a strictly allowlisted same-origin daemon cache proxy (`GET /api/voice/models/{*path}`, `GET/DELETE /api/voice/cache`) that caches models and ONNX Runtime Web WASM once in `BLIRP_HOME/cache/voice_models/` under strict `connect-src 'self'` CSP, with live recording timer, download/transcribing badges, macOS mic plist usage description, and actionable Web Speech fallback error reporting.
- **Full Settings overhaul & visual customization**: reorganized Settings into **General & Behavior**, **Providers & Models**, **Rules, Hooks & Presets**, **MCP Servers**, **CLI Hooks & Terminal**, **Memory**, **Machines & Sync**, **Appearance**, **Advanced**, and **About**; exposed previously hidden `config.toml` knobs (`keep_awake`, `distill_provider`/`distill_model`, lifecycle shell hooks CRUD, session presets CRUD, trusted MCP/worktree project revocation, custom CLI agents CRUD, file sync quotas/bandwidth limits, daemon port, and a validated Admin-only raw `config.toml` editor via `GET/PUT /api/settings/raw`), plus rich visual preferences (Default/OLED/Midnight/Graphite/Warm Paper surfaces, 7 accent colors, UI density, font scale & families, chat width & alignment, Grid View centering toggle, reduced motion, Enter vs Ctrl/Cmd+Enter send, timestamps, thinking expansion, and diff auto-collapse threshold).
- **Code Mode VM hardening & developer ergonomics**: exposed safe standard JS/Node globals (`Buffer`, `btoa`, `atob`, `TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, `structuredClone`, Web Crypto, `performance`, `AbortController`, pure `path`, minimal frozen `process.cwd()`/`platform`, and allowlisted `require()` with actionable hints for blocked modules), isolated the Node worker with `env_clear()` and `--disallow-code-generation-from-strings`, added `.env(obj)` and `.timeout(ms)` on `$` shell tasks, raised default `timeout_ms` to 90s with in-flight op timeout reporting, handled regex literals in `splitTopLevelStatements`, and improved directory-read and `file().json()` errors.

### Fixed

- **Bypass mode popups in workspaces & worktrees**: exempted `BLIRP_HOME/workspaces` and `BLIRP_HOME/worktrees` from `PolicyEngine`'s hard `BLIRP_HOME` write guard (file paths and quote-aware shell command checks, including symlinked homes), while keeping `blirp.db`, `config.toml`, `runtime.json`, traversal paths, and `.git/config|hooks` strictly protected.
- **Chat ghost-text reply suggestions**: `POST /api/sessions/{id}/suggest-prompt` now analyzes the assistant's latest message using the session's currently selected provider and model (both native API providers and isolated read-only ephemeral CLI/ACP runtime turns) and drops hardcoded canned heuristic fallbacks (`"Yes, run the tests"`).
- **Grid View bottom tile alignment**: centered chat stream and composer content inside wide spanning Grid View tiles instead of anchoring them to one side.
- **Usage & cost tracking across all providers**: estimated missing `cost_usd` for CLI runtimes that don't report cost (Antigravity, Codex runtime, Gemini CLI, Copilot, OpenCode ACP) and fallback native models using unified 2026 model-family pricing; switched runtime persistence to incremental deltas so mid-turn subagent rollups are never overwritten; subtracted `cachedInputTokens` from Codex runtime `tokens_in`; attributed cross-provider harness subagents to their own provider rows in `provider_usage_summary` without double-counting; added a one-time startup backfill for historical `$0.00` harness rows; updated PTY ingest pricing (`gpt-6`, `gemini-4`, `gemini-3/4-flash`, `claude-fable`) and fixed Claude PTY JSONL streaming `output_tokens` delta accumulation.

## [0.7.0] - 2026-12-10

### Added

- **Worktree lifecycle recipes, persistent `BLIRP_PORT*` injection & base-branch picker**: support `.blirp/worktree.toml` (with read-only `.conductor/settings.toml` / `conductor.json` fallbacks) for `copy_files`, confined `symlink_dirs` (auto-added to worktree `info/exclude`), multi-port allocation (`ports = 1..=8` persisted per session across setup, launch, run scripts, resume, and archive), and trust-gated `setup` / `archive` / `run.*` scripts (`trusted_worktree_projects` with exact-path matching and command preview before trusting). Injects `BLIRP_PORT`, `BLIRP_PORT_0..N-1`, `BLIRP_WORKSPACE_PATH`, `BLIRP_ROOT_PATH`, and `BLIRP_SESSION_ID` into both PTY and harness sessions (native shell, `code_exec`, and CLI runtimes), adds `base_branch` selection in New Session, and adds Archive and Run script actions to Worktrees.
- **Persistent daemon scheduled automations & HMAC-SHA256 inbound webhook**: SQLite schema V24 (`automations` and `automation_runs`), zero-dependency 5-field UTC cron and `every <N><m|h|d>` scheduler in the daemon with missed-tick coalescing and overlap guarding, bounded permission modes (`auto_edit` / `plan` only), constant-time HMAC-SHA256 webhook verification (`X-Blirp-Signature-256`) on Local and Portal listeners (never Sync Proxy) with atomic secret rotation and prompt-injection-safe JSON payload wrapping, plus a new project **Automations** tab.
- **Agent-facing CLI & opt-in MCP control plane**: added `blirp sessions new|prompt|read|wait|approve`, `blirp events --follow`, `POST /api/sessions/{id}/prompt`, `?tail=N` event reading, and opt-in `blirp mcp --control` (off by default, blocked inside spawned sessions via `BLIRP_SESSION_ID`, never exposes `session_approve` over MCP), documented in `docs/cli.md`.
- **In-app Git merge/rebase conflict flow, PR CI/watch loop & GitHub Issues intake**: added local merge/squash/ff-only and rebase with backup refs (`refs/blirp/backup/<ts>`) and conflict-to-agent dispatch, per-check CI status & redacted failed logs, trusted-author PR review comment dispatch, loop-guarded **Watch PR** auto-wake, and project **Issues** list with one-click session launch prefill.
- **PTY OSC 7501 status & OSC 9/99/777 notifications**: terminal sessions now honor explicit OSC 7501 agent status tokens and OSC 9 / 99 / 777 desktop attention notifications (filtering ConEmu numeric `9;<n>` sequences cleanly) without racing process exit or hooks.
- **Mobile PWA & guided Tailscale remote setup**: added `manifest.webmanifest`, bounded static-asset service worker (`sw.js`), stable icon, `GET /api/portal/tailscale` probe, Tailscale login QR origin toggle in Settings -> Portal, and loopback proxy rate-limit key handling.
- **Composer ghost-text reply suggestions**: suggests a concise likely next user reply as dim ghost text in the empty harness composer after a turn finishes (`Tab` or `ArrowRight` to accept, `Esc` to dismiss), powered by a fast redacted session/distill LLM tier with a zero-latency heuristic fallback and a Settings -> Providers toggle (`prompt_suggestions`).

### Changed

- **Agents drawer organization**: pinned working subagents to the top under a dedicated **Working** section with a spinning yellow ring and distinct amber-accented styling, separated from subdued newest-first **Previous** agents, with cards collapsed by default and capped tail rendering when expanded.

### Fixed

- **Client rendering & WebSocket performance**: collapsed large inline `file_diff` cards with cached highlighting, batched harness WebSocket frames via `requestAnimationFrame`, skipped redundant `stream.items` reassignments on usage/subagent-only ticks, coalesced rapid `session_updated` progress events, replaced per-card subagent timers with one shared 1-second clock, throttled `Markdown` re-parses during active streaming, added `content-visibility: auto` on older stream entries (with scroll-restore protection), collapsed large Review tab diffs by default, and throttled parent subagent progress persistence in SQLite.
- **Composer status spacing**: fixed missing space in the running agents counter (`"4 agents running"`).

## [0.6.7] - 2026-12-10

### Added

- **Universal interactive `QuestionPopup` across all models and providers**: exposed `ask_user` through `blirp`'s per-turn loopback MCP server (`BlirpMcpServer`) for Codex, Antigravity, OpenCode, and all other ACP/CLI runtimes (alongside native `ask_user` in `NativeEngine` and `AskUserQuestion` in Claude Code), flipped `supports_ask_user: true` for all runtimes, added drop-safe approval cleanup (`PendingAskGuard`) + pre-cancel guard + `deny_rules` enforcement (`tool:ask_user`, `tool:AskUserQuestion`, `mcp:*`, `mcp:blirp__ask_user`), and added concise runtime system prompt guidance to prefer structured question pickers over plain-text option lists.
- **Subagent Code Mode inheritance**: `spawn_agent` child sessions (Native and Runtime, depth 1 and depth 2) now inherit their parent session's `code_mode` toggle (`on` or `off`), each running in its own isolated `CodeModeRuntime` that enforces `allowed_tools` (including filtered `searchTools()` / `describeTool()` catalogs) and `deny_rules` (`tool:code_exec`, `mcp:blirp__code_exec`, `mcp:*`), exposes `code_exec` without `spawn_agent` at depth 2, and tears down its Node worker on completion and abort/drop.

### Changed

- **Wider, left-anchored harness chat layout & single-line composer**: widened the shared harness content column (`HarnessStream`, `approvals-dock`, `PlanDock`, `HarnessComposer`) from `880px` centered to `1120px` anchored `28px` from the left sessions sidebar so wide displays eliminate dead left-gutter space, keep right-side room open for drawers without shifting chat on 440px drawer toggles, and keep the busy composer toolbar on one line (tuning `@container composer` breakpoints to `960px` / `900px` so even 680px wide Review/Files drawers stay single-line).

### Fixed

- **Interactive question detection for real assistant formats**: `HarnessStream` now extracts structured questions directly from unanswered `ask_question` / `ask_user` tool calls in the latest turn before falling back to markdown parsing, and `questions.ts` now parses Promptly-style `- A (recommended): ...` / `- B: ...` lists, `1A:`/`1B:` prefixes, Antigravity `- [1] ...` bracketed numbered options, long explicit `- **Option 1**: ...` bullets up to 500 chars with relative-indent checks, and paired bold+qualifier labels while rejecting sibling bullets ending in `?`, markdown link definitions (`[1]: https://...`), and nested sub-bullets.

## [0.6.6] - 2026-12-09

### Fixed

- **Eliminated subagent card flashing and WebSocket reconnect storms**: extracted memoized `$derived` IDs in `SubagentBlock`, `SubagentMiniSession`, `HarnessDrawer`, `HarnessComposer`, `McpPopup`, `HooksPopup`, and `CommandsPopup` so per-tool/token `subagent_spawned` and `session_updated` ticks no longer dispose and recreate child WebSockets (~60ms `.sub-body` height jumps), collapse open Agents drawer cards, wipe in-progress Review comments/staged state, or cancel/refetch composer commands and mentions.
- **Composer toolbar overflow**: fixed `.prompt-frame` / `.composer-bar` wrapping and shrinking on narrow widths when multiple subagents are running so action pills no longer spill past the right border.
- **Eliminated Windows console window flashes**: removed `DETACHED_PROCESS` alongside `CREATE_NO_WINDOW` in daemon `CreateProcessW` launches and injected `AGY_CLI_DISABLE_AUTO_UPDATE=true` + `DISABLE_AUTOUPDATER=1` on headless CLI spawns and probes to stop background updater console windows from popping up.
- **Code Mode worker recovery & ACP auto-compaction re-announcement**: added synchronous worker teardown on dropped/timed-out MCP `code_exec` calls (`ActiveEvalGuard`, strict `eval_id` matching, `timed_out` worker reset, `CancelOnDrop`, 150s cap), wired background shell registration and `/shells` tracking into CLI-runtime `code_exec`, and detected large external context drops on ACP turns so Code Mode instructions re-announce cleanly after internal compaction.
- **Codex MCP timeout, Windows stdio MCP servers, and WS exit lag recovery**: increased Codex's `blirp` MCP `tool_timeout_sec` to 3600s so foreground `spawn_agent` and `code_exec` calls aren't killed at 60s; wrapped Windows stdio MCP servers with `wrap_for_platform` + `current_dir` + `ProcessTree` teardown and cached broken project `.mcp.json` server errors until config changes; marked failed Antigravity subagent transcript discovery as `Failed` instead of `Completed`; and resynced lagged harness WebSocket frames via `LagReset` + `Snapshot` before sending `Exit`.
- **Harness stream & store state reliability**: preserved authoritative `idle`/`waiting` status across snapshot replays, treated `'waiting'` subagents as active across cards/headers/drawers/counts, preserved cached subagent sessions and newer WS rows across `app.refreshSessions()`, refreshed Review diffs on repeat edits to the same file with a request-generation guard, clamped `clearedBeforeIndex` on shorter snapshots, reconciled rapid double-sends on `queue_updated`, and hydrated inline subagent items for `subagent_ids` without matching events.

## [0.6.5] - 2026-12-09

### Added

- **Sticky plan / checklist dock above the chat composer (`PlanDock.svelte`)**: pins the agent's active task checklist directly above `HarnessComposer` so plans stay visible while scrolling. Reads live `stream.board` updates (`update_steps`, `TodoWrite`, `update_plan`, `update_board`), falls back to the latest plan tool call (including `update_plan` / `plan` arrays and `write_todos` / `task_list`), and falls back to markdown checkbox task lists (`- [ ]` / `- [x]`) in the latest turn, with a progress bar, active-step preview, auto-collapse on completion, and hide-until-updated toggle.

### Changed

- **Expanded interactive question menus (`QuestionPopup.svelte`, `questions.ts`)**: `extractAssistantQuestions()` now detects numbered option lists (`1. / 2.`) and bulleted option lists (`- **Option 1**: ...`, `- **Fast** - ...`) under questions ending in `?` (while ignoring markdown `- [ ]` task checklists), keeps menus visible when trailing tool/plan cards follow the assistant's reply in the same turn, and adds quick `1`-`9` / `A`-`Z` + `Enter` keyboard selection.

### Fixed

- **Standalone Chat mode session launch**: launching a session in Chat mode (`project_id = chats-<machine_id>`, no `cwd`) no longer fails with `project has no folder on this machine; pass cwd`. Standalone chats now resolve to this machine's Chats bucket, start in the user's home directory without creating a worktree, and allow launching inline `/terminal` auxiliary shells in the same Chats session.

## [0.6.4] - 2026-12-09

### Fixed

- **Antigravity `invoke_subagent` live transcript discovery**: `agy acp --stdio` omits `content` and `rawOutput` from `invoke_subagent` `tool_call_update` completion frames, causing subagents to still complete in ~35ms (`0:00`, `0` tokens). Added `ExternalSubagentTranscriptSource::ParentDiscovery` to watch the parent Antigravity session's `transcript.jsonl` (filtering strictly to `GENERIC` subagent creation envelopes, scanning the 2 MiB tail window on long turns, matching child prompt prefixes with 3-state `Match`/`Mismatch`/`Unreadable` claiming so parallel subagents never swap or double-claim, and hardening `session_id` path sanitization against Windows drive prefixes). Antigravity `invoke_subagent` children now stay `Working` while tailing their real transcript, reporting accurate duration, tool uses, token usage, and final summaries.
- **ACP structured `rawOutput` extraction**: serialized non-empty structured JSON `rawOutput` objects while preserving empty `stdout`/`output`/`text` -> `stderr`/`None` behavior for shell and workspace tools.

## [0.6.3] - 2026-12-09

### Added

- **Automatic background subagent delivery & unified harness inbox**: separated background subagent completions (`PromptSource::Subagent` / `SteerKind::SystemNotice`) from the user's editable `Queued (N)` composer bar. Background subagent reports auto-start turns when idle, auto-inject mid-turn on `Native`, `claude_code`, and `codex`, and coalesce/deliver cleanly at safe tool boundaries on ACP (`antigravity`) with `<task-notification>` framing and collapsible `.subagent-notice` stream cards.
- **Live Antigravity subagent transcript tailing & Claude Code parity across engines**: Antigravity `invoke_subagent` children now stay `Working` while tailing their `transcript.jsonl` across turns (streaming live tool calls, thinking, token usage, elapsed timers, and final report summaries instead of marking completed in `0:00` at launch). Codex child threads now emit real tool/thinking/usage events and totals, Native/Blirp-MCP subagents emit live progress updates, Antigravity `update_steps` syncs to `BoardUpdated`, and Plan tool calls render as clean collapsible inline `.plan-card` checklists.
- **Usage limit hover popover & anchored context popover**: added a matching hover card directly above the usage limit pill (showing provider name, plan/status badge, per-window bars + reset countdowns, spend/balance, and Refresh / Usage & Limits actions) and anchored the context window popover directly above the context bubble with narrow-pane and ended-bar overflow protection.

### Changed

- **Non-destructive ACP steering**: steering on ACP now waits for active tools, shells, background tasks, and running subagents (including attached `invoke_subagent` transcripts) instead of firing `session/cancel`, draining buffered steers seamlessly via a fresh `session/prompt` on the same live ACP process.
- **Title Case effort & permission labels**: formatted effort levels (`Low`, `Medium`, `High`, `Extra High`) and Shift+Tab permission modes (`Ask`, `Auto Edit`, `Plan`, `Bypass`; `Ask Permissions`, `Auto-Edit On`, `Plan Mode`, `Bypass Permissions`) consistently across composer pills, tooltips, drawers, dialogs, settings, and audit logs.

### Fixed

- **Eliminated Windows/Unix orphaned Node.js MCP process leaks**: added `blirp_core::process::run_isolated` (kill-on-close `ProcessTree` + tree termination on exit) for all 8 CLI quota/model/version probes (`agy usage --json`, `agy models`, `claude`, `codex`, `opencode`), updated `RuntimeChild::shutdown_gracefully` and `Drop` to always clean up lingering grandchildren even after clean exit, and attached `ProcessTree` cleanup to Code Mode `WorkerProcess`.
- **Code Mode reliability on ACP, Codex, and Windows**: propagated mid-session Code Mode toggles to resumed ACP turns via `code_mode_delta_prompt`; fixed Antigravity `"MCP Tool code_exec"` / nested `Arguments` detection and `.code-exec-card` rendering; switched Code Mode `$` inner shell execution to async `pwsh`/`powershell` with Windows-safe quoting and cancel cleanup; emitted Codex MCP `ToolOutputDelta` on successful calls; scoped CLI runtime `code_exec` policy carve-out strictly to active blirp `code_exec`; synced project MCP and wired `subagent_spawner` into runtime `code_exec`; reset Code Mode worker state on compact and rewind.
- **Steer, approval, timer & UI polish**: fixed duplicate `UserMessage`/`StoredTurn` persistence on requeued steers, preserved in-flight steers across `claude_code`/`codex`/`acp` turn-end and error paths, scoped `ApprovalGate::cancel_for_session` so parent turn cancel preserves background subagent approvals, fixed `Waiting`/`Idle` transitions and Agents tab `0:00` timer latching, and fixed `Agents` header count spacing and baseline alignment in `HarnessDrawer`.

## [0.6.2] - 2026-12-08

### Added

- **Togglable Code Mode (`code_exec` persistent JS REPL)**: added a sandboxed per-session JavaScript REPL worker (`node:vm` with zero direct `fs`/`child_process`/`process`/`require` access) across both `NativeEngine` and external CLI/ACP runtimes (exposed via `BlirpMcpServer`), routing all workspace, shell, and `tools.*` operations through blirp's real `PolicyEngine`, `ApprovalGate`, lifecycle hooks, and rewind checkpoints. Persisted per session in SQLite (migration `V23`), togglable live via the composer `Code` pill or `/codemode [on|off]` (`/cm`), and configurable as a default under Settings > Providers (`harness.code_mode`).
- **Inline Code Mode script viewer**: added dedicated `code_exec` cards in the harness stream displaying the script description, line count, inner-op summary, status/duration badge, one-click copy button, expandable JavaScript syntax highlighting, and collapsible output/logs.
- **Subagents drawer mini-session bubbles**: replaced single-line rows in the Agents drawer tab with expandable `SubagentMiniSession` bubble cards showing each subagent as its own live or historical mini-session with orchestrator task/follow-up messages, expandable tool work (including Code Mode script previews), file diff chips, assistant Markdown replies, live timers/token counts, Stop button, "Open full view" action, and inline follow-up messaging.

### Changed

- **Sync protocol upgraded to v6** (`SYNC_VERSIONS = &[6]`): added `sessions.code_mode` to the replicated schema; paired machines must update to 0.6.2 for replication and remote harness tunneling.

### Fixed

- **Smooth left & right panel resizing**: removed per-pixel forced reflows and reactive `$state` churn when dragging the left sidebar, right memory panel, and right harness drawer handles by caching bounds on `pointerdown`, batching CSS custom property updates with `requestAnimationFrame`, disabling child pointer events during drag, and committing state/`localStorage` once on `pointerup`.

### Notes

- Update every paired machine to 0.6.2 for sync protocol v6.

## [0.6.1] - 2026-12-08

### Added

- **Universal cross-model `spawn_agent` MCP bridge & Agents drawer model pills**: added an ephemeral per-turn loopback Streamable HTTP MCP server (`BlirpMcpServer`) that projects blirp's unified `spawn_agent` into every connected runtime (`codex`, `claude_code`, `antigravity`, `opencode`, `copilot`, `gemini_cli`, and custom ACP runtimes), with dynamic connected-provider discovery (built-in native APIs, local Ollama `/api/tags`, OpenRouter, subscription/ACP CLIs, and custom providers), depth-2 omission, clean stream dedupe, and compact model pills on every row in the Agents drawer.
- **Unified runtime tools, policy, capabilities & background shells UI**: normalized ACP tool names and PascalCase inputs to canonical form, emitted ACP `FileDiff` events, unified subagent routing and `PolicyEngine` across all runtimes, exposed `EngineCapabilities` to the UI, and added live `BackgroundShell` tracking in a composer strip, `ShellsPopup`, and `/shells` with native shell kill support.
- **Real child subagents, inline mini-session cards & background subagents**: promoted subagents to real persisted child sessions with inline `SubagentBlock` mini-session cards, live follow-up/steer messaging, `run_in_background` auto-reporting, usage roll-up, and a dedicated child session header with back-to-parent navigation.
- **Unified context layer, `/loop` scheduler & full lifecycle hooks**: added daemon-side `/loop` recurring prompt scheduler, 12 Claude/Codex-style lifecycle hooks (`HooksPopup`, `GET/PUT /api/sessions/{id}/hooks`), steer framing, task-board reminders, microcompaction, `/compact` on all engines, and lossless handoffs across every engine.
- **Session file editor, clickable file links & interactive question popups**: added `GET/PUT /api/sessions/{id}/file`, `FileEditorTab` for editing files clicked from chat or diffs, and `QuestionPopup` for structured `ask_user` prompts.
- **Redesigned harness workspace, Agents & Files drawers, Ctrl+K palette & local dev updater**: introduced a 42px single-row header, right-side Agents & Files drawer tabs, resizable sidebar/memory/drawer panels, single-line composer with rich context popover and rewind-to-composer, Ctrl+K command palette, per-session drafts, `blirp update --from-local` with SHA-256 backup/rollback (`--rollback`), and detached `scripts/local-stage.{ps1,sh}` staging/sandbox scripts.

### Changed

- **Sync protocol upgraded to v5** (`SYNC_VERSIONS = &[5]`): paired machines must update to 0.6.1 for replication and remote harness tunneling.
- **Collapsed Antigravity effort variants**: `agy models` (`agy_models_v3.json`) collapses effort-suffixed variants into one base model with `effort_levels`, while ACP resolves model + effort to the wire ID and legacy suffixed IDs continue to map cleanly.

### Fixed

- **Provider detection, shell-task filtering & runtime stability**: added a 10 s `--version` probe with a 10-min success cache (treating slow ACP CLI timeouts as installed), filtered Claude background shell tasks out of the Agents tab, fixed ACP tool classification (no longer misclassifying unknown tools as Shell), deduped Claude sessions, fixed Codex MCP `isError` / server qualification and quota/compact edge cases, reconnected session streams cleanly on resume with lag-reset replay recovery, added atomic `[Image #N]` token deletion, and expanded chat syntax highlighting.
- **Security**: upgraded `serde_json` to `1.0.157` (`RUSTSEC-2026-0649`, `RUSTSEC-2026-0650`).

### Notes

- Update every paired machine to 0.6.1 for sync protocol v5.

## [0.5.6] - 2026-12-05

### Added

- **Live interactive subagent peering & controls**: native `spawn_subagent` children now register as managed live sessions forwarding all thinking, text, tool calls, diffs, and usage in real time; `SubagentInspector` embeds a live child `HarnessStreamStore` stream with token/cost stats and an authorized `Stop subagent` (`CancelSubagent`) control; Claude Code (`parent_tool_use_id` and `system` task progress), Codex (child thread tool/text/thinking updates), and ACP (child session and tool progress) stream live `SubagentEvent` timelines; inline subagent cards and Board drawer rows add `Open in split`, and Agents bar chips show live activity snippets.
- **Always-visible CLI usage limits & Antigravity quota probing**: added `agy usage --json` parsing and probing (`probe_agy_rate_limits`), parallelized Antigravity, Codex (8s timeout), and OpenRouter probes with a 15s negative cache, added atomic disk-cache persistence (`cache/quotas.json`) to `QuotaTracker`, and added live `QuotaUpdated` WebSocket broadcasts. Surfaced limits directly on every session via a clickable Header Quota Pill, compact-mode Composer pill, >=85%/rejected rate-limit warning banner, Details drawer quotas, and an active-highlighted non-hiding `StatusPopup` with Antigravity model-family scoping (`Gemini` vs `Claude/GPT`).
- **Non-destructive in-turn runtime steering & full queue controls**: added `RuntimeSteerQueue` so steering a busy Claude Code (live `stream-json` stdin), Codex (`turn/steer` with same-process `turn/interrupt` + `turn/start` fallback), or ACP (`session/cancel` + new `session/prompt` on the same live session) session steers the main chat without restarting the engine or killing subagents, while persisting steered prompts to SQLite and preserving external session/thread IDs on cancel. Upgraded `HarnessComposer` with a dedicated clickable `Steer` button and a multi-item queue list with per-item `Steer`, `Edit`, and `Remove`.

### Fixed

- **Model context window detection (Gemini 4 Neon 1M & dynamic models)**: added `gemini-4-neon` and `gemini-4-hydrogen` builtins plus `infer_context_limit` / `infer_max_output_tokens` across Antigravity (`agy models`), OpenCode, ACP, Claude 5, Native engine, session launch, and `switch_model` (with `*_v2.json` model cache keys to bypass stale 200k caches).
- **Context bar fluctuations (jumping to 100% and back)**: stopped ACP `parse_acp_prompt_response` and `usage_update` from overwriting per-step context occupancy with turn-cumulative `totalTokens`, forwarded server-advertised `session/new` context limits, fixed Codex `parse_codex_usage` to read `last` without double-counting `cachedInputTokens`, isolated child subagent usage across Claude/Codex/ACP, and synced `contextLimit` on `model_switched` with catalog fallbacks in `StatusPopup` and `HarnessDrawer`.
- **Subagent persistence, hierarchy & cleanup**: updated `IS_CHILD`, `DeleteSession`, `move_session`, `distill_candidates`, `distill::skip_reason`, and frontend `isSubagent` to recognize `subagent:*` and `review:*` children while keeping `continue_from`/fork sessions top-level; hydrated `subagent_ids` from SQLite across reloads/restarts; added `ManagedChildGuard` abort finalization so cancelled subagents never stick in `Working`; and linked Claude/Gemini disk subagent transcripts to `claude_code`/`gemini_cli` harness parents.

## [0.5.5] - 2026-12-04

### Added

- **Dedicated `/mcp` popup & session MCP APIs**: added `GET /api/sessions/{id}/mcp` and `POST /api/sessions/{id}/mcp/reconnect` (with remote forwarding, scoped reconnect that preserves other projects' live servers, and zero env-secret exposure) and an anchored `/mcp` popup to search servers and tools, expand tool descriptions, reconnect, toggle project `.blirp/mcp.json`/`.mcp.json` trust, and add/toggle/remove global MCP servers without falling back to Details.
- **Complete essential slash commands & anchored popups**: extracted a tested slash-command registry (`commands.ts`) with exact-match ranking and added dedicated popups for `/status`, `/cost` (`/usage`, `/context`), `/rewind` (per-turn Code+Chat / Code / Chat / Fork picker), `/skills` (`/commands`), and `/help`, alongside `/effort`, `/mode` (`/permissions`), `/plan`, `/compact`, `/verbose`, `/review` (`/diff`), `/audit`, `/board`, `/details`, `/memory`, `/agents`, `/terminal`, `/fork`, `/new`, `/rename`, `/export`, `/cancel`, `/stop`, and `/clear`.
- **Connected CLI usage & rate-limit tracking**: added `QuotaTracker`, SQLite usage persistence for runtime sessions (Claude Code, Codex, and ACP runtimes including `agy`, OpenCode, Copilot, and Gemini CLI), Claude `rate_limit_event` stdout parsing, serialized cached Codex `account/rateLimits/read` + `account/rateLimits/updated` tracking, full OpenRouter `/auth/key` details, per-provider breakdown (`providers`) and rate-limit windows (`quotas`) on `GET /api/usage`, and usage/quota dashboards in Settings -> Providers and the `/cost` popup (also clickable from the header cost pill).
- **Syntax highlighting**: added `highlight.js/lib/core` (~27 languages with size caps, safe HTML escaping, and light/dark CSS tokens) across Markdown fenced code blocks (with language header and XSS-safe Copy button), tool inputs/outputs, inline & Review drawer diffs (unified and split), the project Files viewer, and Git diffs.
- **Subagent Inspector & lifecycle upgrades**: added a dedicated `SubagentInspector` modal accessible from the Agents bar, inline subagent cards, and Board drawer showing prompt, model, status, duration, output, and Jump/Open/Split actions; fixed Claude live `Agent`/`Task` input enrichment, Codex `collabAgentToolCall` tracking, native `spawn_subagent` output streaming, accurate `Failed`/`Detached` status propagation, duplicate subagent cards, stuck-working subagents on turn finish/exit, rewind pruning, and `background_tasks` terminal status names.

### Fixed

- **Split View & Grid View stability**: ended PTY sessions in Split View now keep their exit banner across pane switches and entering/leaving split mode; opening a non-pane session while split no longer flashes single view or remounts surviving panes; Grid View harness tiles now stay bounded and scroll internally instead of inflating rows, exclude subagent/archived sessions, and clear drag-over highlights cleanly.
- **Compact & Split Harness UX**: fixed compact permission-pill text overflow, compact textarea auto-grow bounds, duplicate file uploads and stuck drop overlays when dropping files on the composer, split-pane `y`/`a`/`n` approval shortcut collisions, autofocus stealing on clicks, split drawer width overlays, and split-pane deletion/notification handling.
- **Security**: upgraded `dompurify` to `3.5.1` (`GHSA-hrxw-jjj6-2g2j`).

## [0.5.3] - 2026-12-03

### Added

- **Interactive Grid View for live harness sessions**: live Native and headless-runtime tiles in Grid View now render full scrollable execution streams with their own compact chat composer, model/effort/permission controls, queue strip, and full-pane overlay inspector drawer instead of static summary cards, while sharing a single provider overview fetch across tiles and keeping drag-to-reorder, context menus, maximize, and PTY terminal tiles intact.

### Fixed

- **Server-side queued prompt removal and steering**: added `remove_queued_prompt` and `steer_queued_prompt` WebSocket client messages and authoritative `queue_updated` daemon events (emitted atomically under the session state lock) so removing or steering a queued prompt mutates the daemon queue directly without re-sending duplicate `send_prompt` turns. Runtime steering promotes the prompt to the front of the queue and cancels the active turn; Native mid-turn steering preserves image/file attachments and continues the ReAct loop when a turn ends without tool calls so steered prompts are never stranded.
- **Stable stream scroll pinning on send and resize**: sending a prompt now re-pins and scrolls the execution stream to the latest message; `HarnessStream` observes both the viewport and inner stream container with `ResizeObserver`, disables browser `overflow-anchor` jumps, and preserves bottom pinning across composer, queue strip, attachment thumbnail, markdown, and thinking-block height changes without fighting manual upward scrolling.

## [0.5.2] - 2026-12-03

### Added

- **Dedicated blirp harness configuration across all engines**: skills, custom slash commands, and global instructions now resolve exclusively from blirp's own directories (`.blirp/skills`, `~/.blirp/skills`, `.blirp/commands`, `~/.blirp/commands`, and `~/.blirp/AGENTS.md`) while scanning repository `AGENTS.md`, `CLAUDE.md`, and `.blirp/AGENTS.md` first. Trusted project MCP configs check `.blirp/mcp.json` before `.mcp.json`, and the unified blirp context + MCP set is projected into Native, Claude Code (`--setting-sources ""`, `--strict-mcp-config`, `--disable-slash-commands`, `--mcp-config`), Codex (`-c project_doc_max_bytes=0`, `-c mcp_servers=...`), and ACP (`mcpServers`) runtimes, ignoring `~/.claude`, `~/.codex`, and `~/.agents`.
- **Inline `[Image #N]` tokens + desktop attachment previews**: pasting, dropping, or attaching images inserts inline `[Image #N]` references at the caret alongside `#N`-labeled desktop thumbnail cards, renumbers automatically on removal, renders clickable inline pills in sent user messages, and forwards image attachments safely (confined to `cwd` and the session uploads folder) to Native, ACP, Claude Code, and Codex runtimes.
- **Runtime subagent visibility**: subagents spawned inside external runtimes (`invoke_subagent`, `Task`, `Agent`, etc.) now appear in the Agents bar, composer badge (with active indicator), and Board drawer, and clicking a tool-backed subagent scrolls to and expands its tool card in the stream.

### Fixed

- **Sent user messages disappearing in live streams**: suppressed historical ACP `session/load` replay updates so prior turns are no longer duplicated or flooding the ring buffer; coalesced streaming deltas in `LiveHarnessSession` snapshots (preserving exact raw replay frames and bumping broadcast capacity); and added optimistic pending user messages with sequence- and attachment-aware reconciliation.
- **Thinking timers and collapse toggle**: ACP, Claude Code, and Codex runtimes now emit `ThinkingDone` when thinking finishes; the stream store auto-finalizes open thinking blocks on subsequent output/tools/turn completion/ended snapshots and preserves start timestamps across coalescing so only an active thinking block ticks; and clicking the thinking chevron now collapses and expands both live and completed thinking blocks.
- **Slash-command & `@`-mention popup overlap**: constrained flex truncation on command names, source badges, and descriptions so long labels or file paths ellipsize cleanly without overlapping.
- **Rewind attachment alignment**: `reconstruct_events_from_turns` now paginates session events and matches user attachments by `turn_seq` instead of positional indexing.

## [0.5.1] - 2026-12-03

### Added

- **Live model catalog & CLI discovery**: `blirp-agent` now fetches and caches up-to-date models from `models.dev` (24 h disk cache), OpenRouter `/api/v1/models` (6 h cache), `~/.codex/models_cache.json`, `agy models`, and `opencode models` (15 m cache), with refreshed late-2026 offline fallbacks and `?refresh=1` support across `/api/providers` and `/api/machines/{id}/providers`.
- **Split Harness / Provider and Model selectors**: `New Session` (primary and 2-model Split View compare) now separates **Harness / Provider** and **Model** into dedicated dropdowns with custom model ID entry and a live **Refresh** button; mid-session `ModelPicker` adds provider filter pills.

### Changed

- **Desktop-native Harness workspace**: Native Harness sessions now render edge-to-edge on the workspace canvas with a centered `880px` reading column, modern welcome screen with quick-start prompts, elevated user prompt cards, and a floating composer card integrating Model, Effort, Permission, Agents, and a smooth linear context bar while preserving full tool, diff, and shell verboseness.
- **Reworked Settings experience**: Categorized icon sidebar, tabbed `Providers & Models` (`Models & Providers` + `Safety, Fallbacks & MCP`) with expandable API key rows and collapsed uninstalled CLIs, compact scannable `CLI Hooks & Terminal` rows, grouped `Memory` sections, and tightened `Appearance` and `About` layouts.

### Fixed

- Auto-detection no longer marks broken/stub CLI shims (such as Windows `copilot` when `--version` fails) as `[Ready]`.
- Guarded `ModelPicker` against opening in ended or read-only sessions, preserved the `Agents` toggle and context readout on ended sessions, and prevented narrow-viewport overflow in the Harness welcome header.
- Enforced bounded HTTP body reads and atomic unique-temp cache writes for remote model catalog refreshes, and respected `BLIRP_LOOPBACK_ONLY=0` overrides.

## [0.5.0] - 2026-12-03

### Added

- **Native Multi-Model Agent Harness** (`blirp-agent`): direct HTTP/SSE provider clients (Anthropic, OpenAI Responses, DeepSeek, OpenRouter with 1-click OAuth PKCE, Gemini, Ollama / custom OpenAI-compatible) alongside zero-PTY headless subscription and ACP runtimes (`codex`, `claude_code`, `antigravity` / `agy`, `opencode`, `copilot`, `gemini_cli`, and custom ACP binaries) with automatic local binary detection.
- **Mid-session switching & steering**: live `/model` (`Ctrl+M` / `Cmd+M`) switching across providers and engines via canonical IR and handoff bridges, `/effort`, `/mode` (`Shift+Tab`: `ask`, `auto_edit`, `plan`, `bypass`), prompt queueing, `Ctrl+Enter` mid-turn steering, real-time context & prompt-cache meter, and auto/manual `/compact`.
- **Interactive Review-to-Ship drawer & atomic `/rewind`**: Unified and Split diff views, inline line review comments routed back to the agent, per-file stage/unstage, commit, push, GitHub PR status/creation via `gh`, 1-click Cross-Model Review, and turn-level rewind (`Restore code + chat`, `Code only`, or `Fork from turn`).
- **Parallel worktree-isolated subagents, skills, hooks & tools**: concurrent subagents on any provider/model with parent permission ceiling and approval forwarding, native progressive-disclosure `SKILL.md` / custom slash command / hierarchical `AGENTS.md` discovery, `@`-mentions autocomplete, deterministic lifecycle hooks (`PreToolUse`, `PostEdit`, `PostToolUse`, `PreCompact`, `Stop`), glob allow/deny rules, provider failover chains, per-session USD spend caps, DNS-pinned SSRF-safe `web_fetch`, structured `ask_user`, project-scoped trusted `.mcp.json`, media attachments + lightbox, and push-to-talk voice dictation.
- **Global Attention Inbox & workspace upgrades**: cross-project/cross-machine Needs Attention popover in the top bar with inline approve/deny/`ask_user` replies and `Alt+N` next-waiting shortcut, session presets, 2-model Split View bakeoff, `.worktreeinclude` / `.blirp/worktree.toml` worktree bootstrap + `BLIRP_PORT`, dedicated `distill_provider`/`distill_model` overrides, spend/OpenRouter credit telemetry, and redacted SSRF-safe webhook notifications.
- **CLI & desktop integrations**: headless `blirp run` command, `blirp acp` ACP v1 stdio server for Zed/JetBrains/Neovim, Antigravity CLI (`agy`) built-in auto-detection, and `blirp://session/<id>`, `blirp://project/<id>`, and `blirp://new` deep links.

### Changed

- Refreshed the entire web & desktop UI with a high-contrast dark workspace aesthetic, rebuilt New Session and Machines & Sync flows, and replaced native `window.confirm()` dialogs with styled modal confirmations.
- Sync protocol upgraded to v4 and local SQLite schema upgraded to V21 (`harness_turns`, `harness_checkpoints`, `harness_board`, `harness_allowlist`); remote harness WebSockets, diffs, reverts, and media tunnel over `iroh`.
- The Detached status is now called Interrupted.

### Fixed

- Sidebar: sessions no longer jump around when their status changes or a new
  one starts. Running sessions are listed oldest started first, ended ones
  below by most recent activity.
- Sidebar: an open "⋯" menu closes when its session moves, so it can no longer
  act on a different session than the one it sits on.
- Sessions ended by a Windows shutdown, restart or logoff are no longer marked
  Failed; they are Interrupted and can be resumed. Existing ones are fixed on
  upgrade.
- Upgraded `rusqlite` to `0.41.1` (`libsqlite3-sys 0.39.1`) and refreshed Rust dependencies to resolve upstream security advisories.

### Notes

- Update every paired machine to 0.5.0 for sync protocol v4 remote harness tunneling.

## [0.4.1] - 2026-10-14

### Changed

- Grid: tiles keep their place when a session's status changes; drag a tile's
  grip (or focus it and use the arrow keys) to rearrange them, kept per
  browser. Tiles are laid out as close to square as the width allows (four
  as 2x2), and a short last row is stretched to fill the width.
- Grid: starting a session from the grid keeps the grid open and adds its tile.
- New session from a session: the first prompt now asks the agent to read the
  handoff and say where things were left off, then wait for you, instead of
  continuing the work on its own.

### Fixed

- Claude Code sessions stay Working while background subagents or workflows
  are still running, instead of showing Idle once the main turn ends.

## [0.4.0] - 2026-10-11

### Added

- Split view: open up to four sessions side by side on the Sessions screen
  ("Open in split view" in a session's menu). A sidebar click replaces the
  focused pane, a click in a pane focuses it, and the panes are kept per
  browser.
- New session: "Bypass permissions" for Claude Code (starts it with
  `--dangerously-skip-permissions`) and "Inject memory" (on by default,
  following Settings > Memory). Both stay with the session when it is
  resumed; a session started from a bypassed one keeps bypass.
- `POST /api/sessions` takes `bypass_permissions` (claude only) and
  `inject_memory`.

### Changed

- Sessions sidebar: a Recent view (default) hides ended sessions older than
  three days, with All and All + archived next to it; working sessions sort
  first, then waiting ones; project groups collapse and show how many
  sessions run; cards take two lines.
- Claude Code sessions blirp starts use Claude's classic renderer
  (`"tui": "default"` in the launch settings), so the terminal keeps its
  scrollback and the mouse wheel scrolls. `CLAUDE_CODE_NO_FLICKER=1` in the
  daemon's environment brings fullscreen back.

### Fixed

- Status, title and deletion of another machine's sessions (cloud sessions)
  now update the UI as they replicate; a stopped session no longer stays on
  Waiting until a reload.
- A Claude session that went on working after a permission prompt was
  answered no longer stays on Waiting (PostToolUse hook).
- "Start new session from this session" on a cloud session failed with
  "project has no folder on this machine; pass cwd". It now starts on the
  source session's machine.

### Notes

- Update every machine: the cloud fixes run on the hub. A launch that sets
  the new fields is refused by a machine still on 0.3.0.

## [0.3.0] - 2026-09-28

### Added

- Right-click menus for sessions and projects everywhere they are listed
  (sidebar cards and group headers, project Sessions rows, subagent links,
  grid tile headers, project cards, folder rows, Trash rows), with a "⋯"
  button on each for keyboard and touch, the ContextMenu key and Shift+F10,
  and F2 to rename. Terminal panes keep their own right-click.
- Session actions: rename (also inline on an ended session's title), move,
  pin, archive, stop, resume, stop and delete, delete, start new session
  from it, continue in another agent, open a shell in its folder, open its
  folder or editor, copy its id, resume command or folder path, remove its
  worktree. The command palette lists the open session's or project's
  actions.
- Project actions: add a folder, open a folder or editor, open a shell in
  it, copy path or id, pin, archive, merge, move to Chats, delete.
- Trash: deleting a project moves it to Projects > Trash, hidden with its
  sessions; Restore brings both back with the folders it had on this
  machine (folders on other machines do not come back).
- Pin and archive sessions and projects, per device: pinned items stay on
  top, archived ones leave the lists until Show archived.
- Selection mode in the Sessions sidebar and a project's Sessions tab: move,
  pin, archive or delete many sessions at once, with one notice naming what
  failed.
- Undo for rename, move, pin, archive, delete to the Trash and restore; an
  item changed again since (here or on another client) is left alone.
- API: `GET /api/projects?deleted=true`, `POST /api/projects/:id/restore`,
  `POST /api/projects/:id/folders`, `POST /api/projects/:id/open`;
  `AgentInfo.resume_command`.
- Memory records: Archive and Unarchive next to Resolve, a right-click and
  "⋯" menu (edit, pin, resolve, archive, move to another project, delete)
  and Select for resolving, archiving, moving or deleting many at once,
  with Undo. `PATCH /api/projects/:id/records/:rid` takes `project_id`.
- Wiki: deleted pages are listed under Deleted pages with Restore, and a
  page's slug can be changed while editing it (`GET .../wiki?deleted=true`,
  `POST .../wiki/:slug/restore`, `POST .../wiki/:slug/rename`).
- Export a session's transcript, or a project's brief and active records,
  as Markdown or JSON from their menus.
- CLI: `blirp projects list|trash|rename|delete|restore|merge` and `blirp
  sessions rename|move|delete|stop`, with `--json` and a confirmation
  (`--yes`) for delete, merge and stop; `blirp sessions --json`.
- Files tab: this machine's downloaded copies of the project's folders,
  with Detach (stops syncing) and Forget (blirp stops tracking it); neither
  deletes files (`GET/POST /api/projects/:id/files-sync/copies[/detach|/forget]`).
- Forget a revoked machine on the hub (Settings > Machines & Sync,
  `POST /api/machines/:id/forget`); paired machines drop it too.
- Worktrees page (Settings > Agents > Session worktrees): this machine's
  session worktrees with their changes, Prune, and Remove with the force
  dialog for uncommitted changes (`GET /api/worktrees`,
  `POST /api/worktrees/prune`).


- Terminal panes follow VS Code's integrated terminal: xterm.js 6.1 with the
  kitty keyboard protocol, so Claude Code and Codex get Shift+Enter (new
  line), Ctrl+Enter and other keys a classic terminal cannot tell apart; find
  in the terminal (Ctrl+F / Cmd+F); programs can set the clipboard (OSC 52)
  while their pane has focus, and print links (OSC 8), which show their target
  on hover and open on Ctrl+click (Cmd+click), as in VS Code; Settings > Appearance > Terminal sets font size,
  line height, letter spacing, cursor style and blinking, and Option as Meta
  on macOS.
- Sessions get `TERM_PROGRAM=blirp`, and on macOS and Linux a UTF-8 `LANG`
  when the daemon has none.

### Changed

- Deleting and merging projects now needs this machine's own app or CLI
  (admin), like opening folders; LAN portal devices no longer get them.
- Deleting a session, stopping it, removing a worktree or a folder and
  deleting a project confirm in a dialog that says what is and is not
  removed (deleting a session is permanent; the agent's own transcript file
  is never touched).
- The session toolbar keeps Stop/Resume, fork, the agent chip and the memory
  panel; its other actions moved into its "⋯" menu.
- Renaming a Chats bucket is refused (400).
- A project folder, a session's folder, a folder browsed on a machine and a
  clone's parent folder must be on a local disk: network paths (`\\server\share`)
  are refused before anything opens them. Creating a project in the home
  folder, a folder containing it or a filesystem root is refused, as adding
  such a folder already was.
- `blirp worktrees prune` asks the daemon to prune (`POST
  /api/worktrees/prune`); its output is unchanged.
- The Trash lists only projects a restore brings something back for, and
  sessions of a project in the Trash are no longer distilled.
- Paired machines apply a machine delete that comes from the hub.


- A focused terminal keeps every key except a short list of blirp shortcuts
  (docs/projects-and-sessions.md#terminal-keys). Ctrl+Shift+Left/Right select
  words in the shell again; switch sessions from a terminal with
  Ctrl+PageUp/PageDown. As in VS Code, Ctrl+Shift+C copies only with a
  selection (otherwise the program gets it), on Windows plain Ctrl+C copies
  selected text, and right click on Windows copies or pastes.

### Fixed

- Sessions of a deleted project no longer stay in the Sessions list under an
  "Unknown project" group whose link led nowhere.
- The first event of an ingested transcript (usually the first prompt) was
  missing from the session view, `blirp mem show` and the `mem_session` MCP
  tool: event pages started after seq 0.


- Switching sessions, reloading or opening a session in another window no
  longer resets the modes the program set: kitty keyboard flags, focus
  reporting and win32-input-mode (which ConPTY requests only once, at start),
  cursor style, scroll region, origin and wraparound modes, keypad mode and
  character sets now come back with the screen, and so does the shell screen
  behind a full-screen program.
- A terminal pane no longer stays at the size another pane gave the PTY (grid
  view, a first attach at 80x24) while the PTY takes the pane's size: the pane
  fits itself again after the snapshot.
- On Windows the pane wraps, reflows and resizes the way ConPTY repaints
  (xterm.js `windowsPty`, as VS Code sets it).
- Environment variables of the terminal the daemon was started from
  (`WT_SESSION`, VS Code's shell integration, `TMUX`, ...) no longer leak into
  sessions.

## [0.2.1] - 2026-09-27

Update the hub and every paired machine to 0.2.1: the sync protocol changed, and machines on different releases refuse to sync (Settings > Machines & Sync names the machine to update).

### Added

- Continue in / Start new session from this session summarizes the source
  session first when it has new prompts or replies since its last summary,
  so the handoff carries a current summary instead of one up to 5 minutes
  old (or none). The launch waits at most 90 s and the button reads
  "Summarizing session..." meanwhile; when the summary cannot be refreshed
  (summarizer off or paused, daily budget used up, failure, timeout, or a
  session of another machine, which that machine summarizes) the session
  starts anyway and the handoff says why. A second handoff from the same
  session while the first is prepared is refused instead of starting two.
- When the agent of a running session compacts its context (Claude Code,
  Codex, opencode, pi), the session page suggests starting a new session
  from it. Dismissible per session until the next compaction. Sessions
  carry the time of their latest compaction (`compacted_at`; database
  migration 16). Codex sessions also show it when a call uses 90% of the
  context window Codex reports (`context_near_full_at`; migration 18).
- Codex Desktop subagents are listed under their parent session, and a
  forked subagent no longer repeats its parent's conversation (the copy of
  the parent's history at the start of its rollout is skipped). A one-time
  repair after upgrading links the subagents already in blirp to their
  parents, removes the repeated conversation from forks on every synced
  machine, fixes their titles, and removes memory records only a fork's
  own summary produced.
- `blirp doctor`, `blirp hub status` and Settings > Machines & Sync say
  which machine to update when hub and node run releases that cannot sync
  (`update_needed` in `GET /api/sync/status`).
- The install scripts install missing prerequisites. `install.sh` on Linux
  installs `tar`, `gzip`, `curl` and, for the desktop app, FUSE 2 with
  apt-get, dnf, pacman or zypper (as root or through `sudo`, which never
  waits for a password without a terminal), printing the command first; a
  missing tool it cannot install stops the install with the command to
  run, a missing FUSE only warns (and is left alone without a display).
  `install.ps1` installs the WebView2 Runtime for the desktop app
  (Microsoft's signed Evergreen bootstrapper, per user; else winget). When neither minisign nor OpenSSL 3 is present, both
  fetch minisign 0.12 (pinned SHA-256) for the signature check instead of
  skipping it; Intel Macs use `brew install minisign` when Homebrew is
  there. Nothing happens when everything is present. Turn it off with
  `--no-prereqs`, `-NoPrereqs` or `BLIRP_NO_PREREQS=1`.

### Changed

- The sync protocol version now also versions what is replicated: hub and
  nodes that replicate different fields refuse each other until both run the
  same release, instead of silently dropping the fields one side does not
  know. Update the hub and every node from 0.2.0 together.

### Fixed

- Nodes that still ran 0.1.x while the hub already ran 0.2.0 showed the
  hub's Chats as a normal project ("Chats (<hub>)") and lost which project a
  merged project went into. Every machine re-sends its projects once after
  updating, which repairs them.
- Renaming or moving a session of another machine is no longer lost: a
  status update the running machine sent before the rename reached it no
  longer reverts it (title and project each keep their newest edit), and a
  change to a session or folder the hub has not received yet waits on the
  hub for that row instead of being dropped.
- A session launched on another machine can be opened, renamed, moved and
  deleted here right away instead of answering "not found" until it
  replicated; renames and moves of it go to that machine.
- The hub no longer keeps reporting a machine it refused for another
  release after that machine updated or was revoked.
- A long session started outside blirp is no longer distilled at every
  short pause (up to the whole daily budget): a session marked completed
  after two quiet minutes now waits `memory.distill_idle_secs` like an idle
  one, and a session is distilled again only when a new prompt or reply
  arrived since its last distill.
- Claude Code's session and weekly limits, API limit and overload errors
  are recognized: automatic distilling pauses and the budget unit is given
  back instead of the session failing.
- A distill reply with keys outside the output contract is accepted (the
  extra keys are ignored) instead of failing and costing a retry.
- A distill job waiting to start (a session that just ended) no longer
  holds up ready ones, summaries for handoffs run first, and the distill
  worker stops at daemon shutdown instead of working through its queue.
- Scripted agent runs (`claude -p`, the Claude Agent SDK, `codex exec`) no
  longer become sessions: bots and automation that call an agent in a loop
  created a session (and sometimes a project) per run, used up the distill
  budget and filled project memory. A scripted run resumed interactively
  still becomes a session, and sessions blirp launched are always kept.
  A run with a second prompt (an app you chat in over the Agent SDK) is a
  session too. On first start, sessions of such runs stored before are
  removed like a user delete, with the records the distiller made from them
  (pinned or edited ones stay) and projects that held nothing else.
  Subagents of kept sessions are kept.
- Background-task notifications and other lines Claude Code writes itself
  are no longer shown as your prompts and no longer make a session due for
  distilling again.
- Project file sync: an empty file no longer keeps its whole folder from
  uploading, and copies made elsewhere get empty files too.
- Project file sync: a project folder that is no longer on disk (deleted,
  moved, an unplugged drive or a share that went away) shows "Folder
  missing" instead of an error on every rescan. Nothing is watched,
  uploaded or recorded for it, the log names it once, and it syncs again
  when it is back. Bring changes here and Update from hub refuse it.
- Project file sync: a folder that comes back emptied (for example a
  project's workspace made again after it was deleted) never deletes
  files on the hub on its own, even a single one: it waits for Restore
  from hub or Delete on hub too. A workspace takes its files back from
  the hub by itself. This also holds for a folder emptied and made again
  while blirp was not running.
- Project file sync: a project deleted, or a folder removed, on another
  machine stops syncing on this one at once instead of after the next
  10 minute rescan.
- Project file sync on Windows: files that real-time protection was still
  scanning no longer fail to update with "Access is denied". A crash in the
  middle of such an update puts the old file back on the next scan instead
  of deleting it on the hub.
- Project file sync: a project without folders whose workspace was first
  opened from the Files tab uploads right away instead of after up to 10
  minutes.
- Project file sync: upload errors are logged when they start or change,
  not on every pass, and name the folder.
- The hub's storage quota no longer loses track of uploads that stop
  midway or run twice at once, and partial downloads left by stopped
  transfers are removed after a day.
- A refused terminal upload (too large, or a session that is not running)
  answers with its error instead of a reset connection.
- macOS: no warning is logged when a finished session's process group can
  no longer be signaled.
- CLI: `blirp sessions --project` and `blirp mem recent|search --project`
  fail for an unknown project, `--limit 0` is refused, project ids are
  encoded in requests, and `blirp devices list` shows a hint that fits the
  machine's role. `blirp worktrees` and the exit code of
  `blirp service status` are documented.

## [0.2.0] - 2026-09-27

Project files sync through the hub, projects without a folder, Chats for
sessions outside projects, a one-command VPS hub, agent skills, in-app
updates and working notifications.

### Added

- Project files on the hub ([docs/project-files.md](docs/project-files.md)):
  paired machines upload their project folders to the hub, uncommitted
  changes included, leaving out secrets, build output and ignored files
  (`.gitignore`, `.blirpignore`). Cloud sessions can start from a hub copy
  and other machines can download a copy (clone plus the uploaded files);
  edits sync back, concurrent edits are kept as conflict copies, and your own
  folders change only when you click Bring changes here. Per-project
  Default/On/Off, Preview, Pause, first-run grace period and banner,
  `[sync] project_files` and a `[files]` config section. Portal browser
  devices need the new Files permission for project files.
- Paste images and files into a terminal pane, or drop files onto it: they
  are saved on the machine running the session (also through the hub) and
  their paths typed into the terminal, so Claude Code and Codex attach
  pasted screenshots. `POST /api/sessions/:id/uploads` (terminal control,
  25 MB per file); uploads are removed with the session and after 7 days.
- Agent Skills for operating blirp: `blirp skills install|uninstall|list|refresh`
  puts `SKILL.md` skills (status and troubleshooting, linking machines,
  updating, memory, sessions) into `~/.claude/skills` and
  `~/.agents/skills` (Claude Code, Codex, Gemini CLI, opencode, Cursor,
  Amp, pi), or a project with `--project`. Skills you edited are never
  overwritten without `--force` nor removed; `blirp update` refreshes
  unedited ones, `blirp doctor` shows their state and `blirp uninstall`
  removes them.
- The version is easy to find: hover the blirp logo in the top bar, or look
  under the Settings sections.
- Update notice: when a newer release is out, the Settings button gets a dot
  and a banner offers **Update now** (script installs) or **How to update**
  (installers and packages), with the release notes. Dismissing it hides it
  until the next release. Settings > About has **Check now** and shows the
  last update's result.
- **Update now** runs `blirp update` in the background: the daemon restarts
  with the new version and the page reloads (a browser tab signs in again
  with `blirp open`). If anything fails, the old version keeps running and
  About shows why. The desktop app then offers **Restart app** to relaunch
  its own new version, a stale browser page **Reload**. New routes `POST /api/update/check` and
  `POST /api/update/apply` (admin; apply only on the machine's own
  listener).
- `blirp update` prints the version before and after and records each
  attempt in `logs/update.log`.
- Projects without a folder: **New project** takes just a name (and an
  optional brief). Their sessions start in a private per-machine blirp
  workspace (`~/.blirp/workspaces/<project id>`), where an agent's own
  project MCP file (such as `.mcp.json`) can go; memory syncs as for any
  project. A folder picked with **Start in another folder** joins the
  project. `POST /api/projects {name, brief?}`, `LaunchSession.add_folder`.
- Remove a folder from a project (the **x** next to it, or
  `POST /api/projects/:id/folders/remove`); the project stays, also with no
  folder left.
- Chats: sessions that are part of no project are listed under **Chats** in
  Sessions instead of as a project, are searchable and summarized, and share
  no memory. Sessions found in transcripts join a project only in an actual
  project folder (git, or a project file such as `package.json`,
  `Cargo.toml` or `.mcp.json`); a folder you pick in blirp still becomes one.
  Move a session into a project, a new project or back to Chats from its
  toolbar (`POST /api/sessions/:id/move`). Projects of plain folders that
  look like chats are offered once on the Projects page to move to Chats;
  nothing moves without your confirmation.
- Run the hub on a VPS: `install.sh --hub` installs the CLI and runs the new
  `blirp hub setup`, which installs the autostart service with systemd
  linger (so the hub survives logout and reboots), turns LAN discovery and
  (on Linux) keep-awake off, enables the hub and prints an invite and the next steps. It refuses to run
  as root, and without systemd (containers) it says so and starts the daemon
  directly. Guide: `docs/vps.md`.
- `blirp backup <file>` writes a consistent copy of the database while the
  daemon runs.
- `blirp doctor` shows the sync role, the autostart service, systemd linger
  (Linux) and whether a hub or node is reachable through a relay;
  `GET /api/sync/status` reports the relay (`relay_url`).

### Changed

- LAN portal browser devices no longer read project files by default: the
  project file browser, file contents, git diffs and project file sync need
  the new **Files** permission (Settings > Machines & Sync > Devices; off for
  existing and new devices), answering 403 `files_not_allowed` without it.
- `blirp service install` on Linux prints the `sudo loginctl enable-linger`
  hint only when linger is off, naming the user, and finds the user's
  systemd without `XDG_RUNTIME_DIR` (after `sudo -iu`) when linger is on.

- `memory.summarizer = "auto"` now uses your default agent for new sessions
  (`agents.default`) when that is Claude Code or Codex and it is installed
  and signed in; otherwise it falls back to `claude`, then Ollama, as
  before. Settings > Memory shows what Automatic uses right now and why
  (`GET /api/settings/summarizer`).
- The `claude` summarizer runs Sonnet instead of Haiku, for better summaries
  and briefs. Each run uses more of your Claude plan or API spend; the daily
  run limit (`memory.daily_distill_limit`, default 40) still caps it.

### Fixed

- The web UI header, sign-in screen and favicon show the same "b" logo as
  the desktop app icon instead of an older mark.
- Sessions found in transcripts no longer create a project for scratch
  folders: the temp folder, the Windows folder, hidden tool folders in the
  home directory (`~/.codex`, ...) and Codex desktop chat folders
  (`~/Documents/Codex/<date>/<chat>`). They are chats now, as are sessions
  in other folders that are no project. Projects created for them earlier are
  merged into Chats once, unless you renamed, used or edited them. The
  machine's Home project is merged into its Chats, unless you renamed it or
  wrote memory for it; then it stays a project.
- The Sessions list is ordered by most recent activity, with running
  sessions on top, instead of by start time, so a long session that is
  working now is not buried under newer finished ones. Another machine's
  running session stays on top only while that machine is online; while
  it is offline its chip reads "Offline". The hub now reports which
  machines are connected (`online` in `GET /api/machines`, also shown in
  Settings > Machines & Sync). `GET /api/sessions`
  (and `blirp sessions`) use the same order; cursors from 0.1.0 are
  rejected with 400.
- The Sessions sidebar no longer stops silently at the newest 200 sessions:
  **Load older sessions** pages through all of them, and the filter box
  searches every session through the daemon, not only the loaded ones.
- One busy project no longer pushes every other project out of the Sessions
  sidebar: each project group shows its 5 most recent sessions (plus any
  running or open one) with **Show N more**.
- On paired machines every session in the sidebar is labeled with the
  machine it runs on, this machine's included, and a machine picker filters
  the list, so a mixed list no longer reads as if only the other machine's
  sessions were shown.
- Transcripts of a folder that no longer exists no longer create a second
  project when the folder is spelled differently (case, separators, `\\?\`).
- Notifications work in the desktop app: it shows native notifications
  (Windows, macOS, Linux) and flashes its taskbar button, instead of relying
  on the webview's Web Notification API, which never reached the OS. On
  Windows the app registers itself as a notification sender, without which
  Windows dropped its notifications. In the browser, permission is asked
  from an explicit **Enable desktop notifications** button (and a one-time
  offer), with the reason shown when it is blocked. They are on by default,
  never fire for the session on screen or one you stopped, and come with
  in-app signals that need no permission: a toast, `(n) blirp` in the window
  title (and taskbar button) and, in a browser, a dot on the tab icon. Settings > Appearance > Notifications picks the
  events (needs input, finished, failed), an optional sound, and has
  **Send test notification**.
- A terminal pane opened just as its session ended shows that it exited
  instead of flashing "Reconnecting" and retrying: attaching to an ended
  session now sends its exit instead of a 404.

## [0.1.0] - 2026-09-26

First release: a desktop app and daemon that runs CLI coding agents in real
terminals, tracks every session and gives each new session memory of the work
done before it.

### Added

- Daemon (`blirp daemon`) supervising agent sessions in pseudo-terminals
  (ConPTY on Windows): sessions outlive the UI, reattach with the screen and
  10 000 lines of scrollback, and stop with their whole process tree.
- Agents: Claude Code, Codex, opencode, Gemini CLI, Cursor CLI, Amp, pi,
  Aider, DeepSeek Harness (`dsh`), a plain shell and custom commands; resume
  by id where the agent supports it.
- Projects are folders; git is optional. Git projects get branch, status and
  diff views and an optional worktree per session, removed on request
  (`blirp worktrees list|prune`).
- Session tracking with status from hooks and activity, tokens and cost, and
  ingest of the agents' own transcripts, so sessions started outside blirp
  (and their subagents) appear too.
- Automatic memory: redacted transcripts are distilled by a summarizer you
  choose (`claude`, `codex`, a local Ollama model, or none) into a project
  brief, records, wiki pages and suggestions, injected at session start
  through each agent's own mechanism. Memory is searchable in the UI, with
  `blirp mem` and through an MCP server (`blirp mcp`, `/mcp`).
- Opt-in global hooks and MCP entries for sessions started in your own
  terminal (`blirp hooks install|uninstall`), reversible and limited to
  blirp's own entries.
- Continue in / fork: start a session with any agent from a handoff pack of
  an earlier one.
- Web UI: terminal tabs and a grid of live sessions, memory, wiki,
  resources, files, git, search, settings and a command palette.
- Desktop app (Tauri) around the daemon UI, with a tray icon and `blirp://`
  links.
- Optional self-hosted hub: pair machines with an 8-character code
  (SPAKE2), replicate sessions and memory over QUIC (iroh), start cloud
  sessions on the hub and attach to them from any paired machine.
- LAN HTTPS portal on the hub for phones and other browsers, with QR login
  and per-device permissions.
- CLI: `status`, `stop`, `logs`, `open`, `sessions`, `doctor`, `service
  install|uninstall|status`, `pair`, `hub`, `devices`, `update` and
  `uninstall`.
- Installers: `install.sh` (macOS, Linux) and `install.ps1` (Windows) with
  SHA-256 and minisign verification, `blirp update` (signature-verified,
  all-or-nothing) and `blirp uninstall`; classic NSIS, MSI, DMG, deb, rpm
  and AppImage packages.

[Unreleased]: https://github.com/backyarddd/blirp/compare/v0.7.4...HEAD
[0.7.4]: https://github.com/backyarddd/blirp/compare/v0.7.3...v0.7.4
[0.7.3]: https://github.com/backyarddd/blirp/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/backyarddd/blirp/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/backyarddd/blirp/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/backyarddd/blirp/compare/v0.6.7...v0.7.0
[0.6.7]: https://github.com/backyarddd/blirp/compare/v0.6.6...v0.6.7
[0.6.6]: https://github.com/backyarddd/blirp/compare/v0.6.5...v0.6.6
[0.6.5]: https://github.com/backyarddd/blirp/compare/v0.6.4...v0.6.5
[0.6.4]: https://github.com/backyarddd/blirp/compare/v0.6.3...v0.6.4
[0.6.3]: https://github.com/backyarddd/blirp/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/backyarddd/blirp/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/backyarddd/blirp/compare/v0.5.6...v0.6.1
[0.5.6]: https://github.com/backyarddd/blirp/compare/v0.5.5...v0.5.6
[0.5.5]: https://github.com/backyarddd/blirp/compare/v0.5.3...v0.5.5
[0.5.3]: https://github.com/backyarddd/blirp/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/backyarddd/blirp/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/backyarddd/blirp/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/backyarddd/blirp/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/backyarddd/blirp/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/backyarddd/blirp/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/backyarddd/blirp/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/backyarddd/blirp/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/backyarddd/blirp/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/backyarddd/blirp/releases/tag/v0.1.0
