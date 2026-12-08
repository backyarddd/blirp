<div align="center">

# blirp

**A local-first, multi-model coding-agent harness with universal cross-model subagents, automatic project memory, and encrypted multi-PC sync.**

[![CI](https://github.com/backyarddd/blirp/actions/workflows/ci.yml/badge.svg)](https://github.com/backyarddd/blirp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/backyarddd/blirp?display_name=tag)](https://github.com/backyarddd/blirp/releases/latest)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![Platforms: macOS, Linux, Windows](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg)

[Install](#install) · [Quick start](#quick-start) · [Core capabilities](#core-capabilities) · [Screenshots](#screenshots) · [Providers & runtimes](#supported-providers--runtimes) · [Docs](docs/README.md)

</div>

![blirp 0.6.0 workspace: structured reasoning, inline cross-model subagent cards, Review-to-Ship diff drawer with Cross-Model Review, and live project memory](docs/images/harness.png)

**blirp** is a free, open-source single-binary Rust daemon, desktop app (Tauri), and LAN mobile portal built as **its own coding-agent harness**. Instead of wrapping CLIs in raw terminal windows or locking you into one vendor, blirp puts direct API models and headless subscription/ACP CLIs (Claude Code, Codex, Antigravity, OpenCode, Copilot, Gemini CLI, Ollama, and custom providers) behind one unified event stream, live mid-session model switching, universal cross-model subagents, automatic redacted project memory, and end-to-end encrypted multi-machine sync.

> **Status:** pre-1.0 (`0.6.x`). Sync protocol is v5 (pair machines on the same minor version).

---

## Why blirp?

Most AI coding workflows force painful trade-offs: pick one vendor's model, juggle half a dozen disconnected terminals, lose project context every time you open a fresh session, and re-configure rules, MCP servers, and hooks per tool.

blirp fixes that from the ground up:

- **One harness, every backend.** Mix your existing CLI subscriptions (`claude`, `codex`, `agy`, `opencode`, `copilot`, `gemini`) with direct API keys (Anthropic, OpenAI, DeepSeek, OpenRouter OAuth, Gemini, Ollama, custom OpenAI-compatible, custom ACP) in the same workspace — and switch models mid-session without losing context.
- **Universal cross-model subagents.** Any session on any connected backend can spawn real, inspectable child subagents on *any other* connected model or provider (e.g., an Antigravity or Claude session dispatching Gemini, Claude, GPT, and DeepSeek subagents in parallel).
- **Own your config once.** Define skills, slash commands, instructions (`AGENTS.md`), rules, MCP servers (`.blirp/mcp.json`), and lifecycle hooks once in `.blirp/` and `~/.blirp/` — blirp projects them consistently into every engine.
- **Automatic memory that survives across agents.** Every session is redacted for secrets, distilled into a versioned project brief plus typed records and wiki pages, and injected automatically into the next session.
- **Zero accounts, zero cloud relay.** All state lives locally in `~/.blirp` (API keys stay local and never sync). Pair your desktop, laptop, and home server or VPS directly over encrypted QUIC (`iroh`).

---

## Core capabilities

### 1. Universal cross-model subagents & Agents drawer
- **Works from every connected runtime and API provider.** Native API sessions call `spawn_agent` directly; external CLI/ACP runtimes (`claude_code`, `codex`, `antigravity`, `opencode`, `copilot`, `gemini_cli`, and custom ACP runtimes) automatically receive an ephemeral per-turn loopback MCP bridge exposing the same unified `spawn_agent` tool with a live catalog of all connected providers and models.
- **Real persisted child sessions.** Every subagent runs as a real child session (with nested depth cap, permission ceiling clamping, optional isolated git worktree, and `run_in_background` auto-reporting) and rolls token/cost usage back up to the parent.
- **Inspect, steer, and open.** Track all child subagents in the **Agents** header badge, the right-side **Agents** drawer (with status, model pills, and durations), the sidebar tree, and inline clickable `SubagentBlock` cards. Click any subagent to open its full transcript, send live follow-ups/steers, or stop it without interrupting the parent.

### 2. Unified steering, context, compaction & quotas
- **Non-destructive in-turn steering & daemon prompt queue.** Queue multiple follow-ups, reorder/edit/remove queued prompts, or steer a busy turn mid-flight (`Ctrl+Enter`) across Native, Claude Code, Codex, and ACP without killing the process tree or subagents.
- **Context & compaction everywhere.** Real-time context occupancy and prompt-cache meter, task-board reminders, microcompaction, `/compact` on every engine, and lossless handoffs when switching engines or resuming after a restart.
- **Live CLI & API quotas.** Built-in quota tracking for Antigravity (`agy`), Codex, Claude Code, and OpenRouter, surfaced in the header usage pill, `/cost` popup, and Settings.

### 3. Review, edit, rewind & ship
- **Review-to-Ship drawer.** Unified and split syntax-highlighted diffs (`highlight.js`), clickable inline line review comments routed back to the agent, per-file stage/unstage, commit, push, GitHub PR status/creation via `gh`, and 1-click **Cross-Model Review**.
- **In-app file editor & interactive popups.** Click any file link in chat or diffs to edit it in the **Files** drawer tab (`GET/PUT /api/sessions/{id}/file`); answer structured agent prompts cleanly via `QuestionPopup` (`ask_user`).
- **Atomic `/rewind` & background shells.** Rewind code + chat, code only, or fork from any turn; monitor live background shells from a composer strip, `ShellsPopup`, and `/shells` (with kill support for native shells).

### 4. Automation, hooks, MCP & multi-session layouts
- **12 lifecycle hooks & `/loop`.** Configure Claude/Codex-style hooks (`PreToolUse`, `PostEdit`, `PostToolUse`, `SubagentStart`, `SubagentStop`, `PreCompact`, `Stop`, etc.) in `HooksPopup`, `config.toml`, or `hooks.json`, and run recurring prompt loops via `/loop`.
- **Slash commands, `@`-mentions & `Ctrl+K`.** Dedicated popups for `/model`, `/effort`, `/mode` (`ask`, `auto_edit`, `plan`, `bypass`), `/mcp` (search tools, reconnect, manage project trust), `/hooks`, `/shells`, `/skills`, `/status`, `/cost`, `/rewind`, `/compact`, `/review`, `/board`, `/audit`, `/memory`, `/terminal`, plus inline `[Image #N]` attachments and push-to-talk dictation.
- **Flexible workspace layouts.** Single pane, up to 4-pane **Split View** (including 2-model side-by-side bakeoff), interactive **Grid View** (full live harness streams inside tiles), resizable sidebar/drawer/memory panels, per-session drafts, and a global **Attention Inbox** (`Alt+N`) across all projects and machines.
- **Headless CLI & IDE interop.** Run single-shot tasks with `blirp run`, expose blirp to Zed/JetBrains/Neovim via `blirp acp`, or still open real PTY terminal sessions (ConPTY on Windows) whenever you want a raw shell.

---

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/images/agents.png" alt="Agents drawer showing cross-model subagents with model pills alongside inline SubagentBlock cards"></td>
    <td width="50%"><img src="docs/images/providers.png" alt="Settings, Providers and Models: usage and quota dashboard, default harness, auto-detected CLIs, and direct API providers"></td>
  </tr>
  <tr>
    <td align="center"><sub><b>Cross-model subagents &amp; Agents drawer.</b> Spawn and inspect subagents across models with model pills and full child transcripts.</sub></td>
    <td align="center"><sub><b>Providers, quotas &amp; usage.</b> Auto-detected CLI subscriptions, direct API keys, OAuth, and live spend/quota tracking.</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/new-session.png" alt="New Session dialog with Native Harness and Terminal/CLI tabs, provider and model pickers, 2-model bakeoff, effort and permissions, and worktree toggle"></td>
    <td width="50%"><img src="docs/images/memory.png" alt="Project Memory tab showing the versioned brief and typed records filtered by decisions, open threads, and gotchas"></td>
  </tr>
  <tr>
    <td align="center"><sub><b>New session.</b> Pick any provider and model, launch a 2-model bakeoff, or isolate in a git worktree.</sub></td>
    <td align="center"><sub><b>Project memory.</b> Versioned brief, decisions, open threads, and gotchas automatically injected into new sessions.</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/workspace.png" alt="Live terminal workspace with project memory panel showing injected brief and open threads"></td>
    <td width="50%"><img src="docs/images/sync.png" alt="Settings, Machines and Sync: hub role, pairing code, invite link, and QR code"></td>
  </tr>
  <tr>
    <td align="center"><sub><b>Terminal &amp; memory panel.</b> Real PTY tabs alongside live injected project memory.</sub></td>
    <td align="center"><sub><b>Encrypted hub pairing.</b> Pair PCs over QUIC (<code>iroh</code>) via code, join link, or QR — no cloud accounts.</sub></td>
  </tr>
  <tr>
    <td colspan="2" align="center"><img src="docs/images/mobile.png" width="280" alt="Phone-width project page served over the LAN web portal"></td>
  </tr>
  <tr>
    <td colspan="2" align="center"><sub><b>LAN mobile portal.</b> Review diffs, approve tools, and start sessions from your phone over HTTPS.</sub></td>
  </tr>
</table>

---

## Install

**macOS / Linux** (`x86_64` or `arm64`):

```sh
curl -fsSL https://raw.githubusercontent.com/backyarddd/blirp/main/install.sh | sh
```

**Windows 10 1809+ / 11** (PowerShell):

```powershell
irm https://raw.githubusercontent.com/backyarddd/blirp/main/install.ps1 | iex
```

Both installers verify every download against `SHA256SUMS.txt` and its minisign signature, and install the `blirp` CLI plus desktop app without admin rights (`BLIRP_NO_PREREQS=1` skips prerequisite checks).

- Update anytime: `blirp update` (or test local builds safely with `blirp update --from-local <path>` and `blirp update --rollback`)
- Remove cleanly: `blirp uninstall`
- Flags (`--no-app`, `--hub`, `--service`, `--version X`) and manual archives: [docs/install.md](docs/install.md)

---

## Quick start

1. **Run `blirp`.** Starts the local daemon and opens the desktop app (or signed-in browser UI).
2. **Connect providers or CLIs.** Open **Settings > Providers & Models** — installed CLIs (`claude`, `codex`, `agy`, `opencode`, `copilot`, `gemini`) are auto-detected, OpenRouter connects via 1-click OAuth, and API keys or local Ollama endpoints take seconds.
3. **Start a session (`Ctrl+T` / `Cmd+T`).** Pick a project, choose any provider and model, and prompt.
4. **Orchestrate & ship.** Spawn cross-model subagents into the **Agents** drawer, review diffs and click lines to comment in **Review**, edit files in **Files**, rewind any turn with `/rewind`, or stage, commit, push, and open a PR.

Closing the desktop window leaves the daemon and all sessions running; click the tray icon to bring it back.

```sh
blirp status                         # daemon status, port, version
blirp run "Fix failing auth tests"   # headless single-shot harness run (--json for CI)
blirp acp                            # expose blirp as an ACP v1 stdio server for Zed/IDEs
blirp sessions                       # list recent sessions
blirp mem search "pagination"        # search project memory from the CLI
blirp doctor                         # inspect config, database, git, agents, ingest
blirp service install                # start the daemon automatically at login
```

Full walkthrough: [docs/getting-started.md](docs/getting-started.md).

---

## How memory works

```
1  ingest    capture native/runtime harness turns + external CLI transcripts
2  redact    strip keys, tokens, JWTs, private keys, connection strings, and .env secrets
3  distill   idle 5 min or ended -> summarizer -> title, summary, decisions,
             open threads, gotchas, and a new version of the project brief
4  inject    new sessions receive: brief, open threads, recent decisions,
             gotchas, and recent sessions (size-capped, prompt-cache-ordered)
5  recall    on demand via native mem_* tools, MCP (`blirp mcp`), `blirp mem`, or UI search
```

- **Your edits win:** the distiller never overwrites a record you edited, and review mode proposes brief edits as diffable suggestions.
- **Flexible summarizer:** choose `auto`, `native` (with optional `distill_provider`/`distill_model`), `claude`, `codex`, `ollama`, or `none`, with a configurable daily budget.

Details: [docs/memory.md](docs/memory.md).

---

## Hub, sync & cloud sessions

Enable the hub role on an always-on machine (Mac mini, home server, or Linux VPS via `install.sh --hub`) with `blirp hub enable` or **Settings > Machines & Sync**, then pair other machines using an 8-character code, join link (`blirp://join/...`), or QR code.

- **Encrypted QUIC mesh (`iroh`).** Projects, sessions, diffs, files, briefs, records, and wiki pages replicate peer-to-peer with NAT traversal and no port forwarding.
- **Remote & cloud sessions.** Launch sessions on any paired PC or your hub (with automatic sleep prevention) and stream live diffs, approvals, subagents, and terminals remotely.
- **LAN HTTPS portal & webhooks.** Review and approve from phones/tablets with per-device permissions (`control`, `files`, `admin`), plus optional Slack/Discord/webhook notifications.

Guides: [sync and hub](docs/sync-and-hub.md) · [VPS hub](docs/vps.md) · [cloud sessions](docs/cloud-sessions.md) · [web portal](docs/portal.md).

---

## Supported providers & runtimes

### Direct API providers (Native engine)

| Provider | Transport | Highlights |
|---|---|---|
| Anthropic (`anthropic`) | Direct HTTP/SSE | Prompt caching, extended thinking, vision |
| OpenAI (`openai`) | Direct Responses API | Reasoning effort, prompt caching, vision |
| DeepSeek (`deepseek`) | Direct HTTP/SSE | Preserves `reasoning_content` across tool loops |
| OpenRouter (`openrouter`) | Direct HTTP/SSE + OAuth PKCE | 1-click browser login, live catalog, credit & usage stats |
| Google Gemini (`gemini`) | Direct HTTP/SSE | Thinking, vision |
| Ollama (`ollama`) | Direct HTTP/SSE | Local models auto-discovered via `/api/tags` |
| Custom OpenAI-compatible | Direct HTTP/SSE | Any `[providers.<id>]` with `base_url` |

### Headless subscription & ACP runtimes

| Runtime | Protocol | Highlights |
|---|---|---|
| Claude Code (`claude_code`) | Headless `stream-json` | Uses your existing `claude` CLI login, live subagents, hooks, MCP & cross-model `spawn_agent` |
| Codex (`codex`) | Headless `codex app-server` | Uses your existing ChatGPT CLI login, in-turn steering, quotas & cross-model `spawn_agent` |
| Antigravity (`antigravity`) | Headless `agy acp --stdio` (ACP v1) | Auto-detected, collapsed effort levels, ACP diffs, quotas & cross-model `spawn_agent` |
| OpenCode (`opencode`) | Headless ACP v1 stdio | Auto-detected, live model catalog & cross-model `spawn_agent` |
| Copilot (`copilot`), Gemini CLI (`gemini_cli`), Custom ACP | Headless ACP v1 stdio | Auto-detected or any `[providers.<id>]` with `command`, all with cross-model `spawn_agent` |

### Terminal / CLI agents (PTY mode)

Still need a raw terminal? blirp supports `claude`, `codex`, `agy`, `opencode`, `gemini`, `cursor-agent`, `amp`, `pi`, `aider`, `dsh`, `shell`, and any `[[agents.custom]]` command with automatic memory injection and transcript ingest. See [docs/agents.md](docs/agents.md).

---

## Security & privacy

- **Local-first storage:** everything lives in `~/.blirp` (`%USERPROFILE%\.blirp` on Windows) — one SQLite database, config, local-only secrets (`0600` under `~/.blirp/secrets`, never synced), keys, and logs.
- **Redaction before persistence:** API keys, cloud tokens, private keys, JWTs, connection strings, and `.env` secrets are redacted before storing, syncing, distilling, or sending webhooks.
- **Hard policy boundaries:** non-bypassable guards protect `.git/config`, `.git/hooks`, and `BLIRP_HOME` even in `bypass` mode. Built-in `web_fetch` and webhooks enforce DNS-pinned SSRF protection.
- **Loopback-only local API & MCP bridge:** local HTTP/WS API and per-turn `BlirpMcpServer` bind `127.0.0.1` only with random per-session/per-turn secrets. Sync is end-to-end encrypted (`iroh`); the LAN portal is off by default.

Threat model: [docs/security.md](docs/security.md) · Report vulnerabilities privately: [SECURITY.md](SECURITY.md).

---

## Documentation

| | |
|---|---|
| **Start** | [Getting started](docs/getting-started.md) · [Install](docs/install.md) · [FAQ](docs/faq.md) |
| **Use** | [Native harness design](docs/design/native-harness.md) · [Projects and sessions](docs/projects-and-sessions.md) · [Memory](docs/memory.md) · [Agents](docs/agents.md) · [Agent skills](docs/skills.md) |
| **Machines** | [Sync and hub](docs/sync-and-hub.md) · [Hub on a VPS](docs/vps.md) · [Cloud sessions](docs/cloud-sessions.md) · [Web portal](docs/portal.md) |
| **Reference** | [Configuration](docs/configuration.md) · [CLI](docs/cli.md) · [HTTP API](docs/api.md) · [Security](docs/security.md) · [Troubleshooting](docs/troubleshooting.md) |
| **Develop** | [Development](docs/development.md) · [Architecture](docs/ARCHITECTURE.md) · [Contributing](CONTRIBUTING.md) |

---

## Building from source

Requirements: Rust 1.91+ (CI pins 1.94.0), Node.js 22, pnpm 12 (plus [Tauri 2 prerequisites](https://v2.tauri.app/start/prerequisites/) for the desktop app).

```sh
pnpm -C web install && pnpm -C web build     # builds web/dist (embedded into release binary)
cargo build --release -p blirp               # produces target/release/blirp
```

Tests, desktop builds, regenerating screenshots (`pnpm -C web screenshots`), and release steps: [docs/development.md](docs/development.md).

---

## License

[Apache-2.0](LICENSE)
