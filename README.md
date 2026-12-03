<div align="center">

# blirp

**A local-first, multi-model AI coding harness and terminal workspace with automatic cross-agent project memory and encrypted multi-PC sync.**

[![CI](https://github.com/backyarddd/blirp/actions/workflows/ci.yml/badge.svg)](https://github.com/backyarddd/blirp/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
![Platforms: macOS, Linux, Windows](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg)

[Install](#install) · [Quick start](#quick-start) · [Native harness](#native-agent-harness) · [How memory works](#how-memory-works) · [Supported agents & providers](#supported-agents--providers) · [Docs](docs/README.md)

</div>

![blirp Native Harness workspace: structured reasoning, tool diffs, ANSI shell verification, and the Review-to-Ship drawer with inline comments, staging, commit, push, PR, and cross-model review](docs/images/harness.png)

blirp is a free, open-source single-binary Rust daemon, desktop app, and LAN mobile portal for coding agents. Run models directly through blirp's **Native Agent Harness** (direct APIs, headless Codex / Claude Code / Antigravity / ACP runtimes), or run unmodified CLI agents in real terminal tabs. Every session gets automatic, redacted, cross-agent project memory and replicates end-to-end encrypted across your own machines.

> **Status:** pre-1.0 (0.x). Data formats can still change between minor versions.

## Why

Coding agents forget everything between sessions, lock you into one vendor's model or cloud relay, and scatter approvals and diffs across half a dozen terminal windows.

blirp brings them into one fast local workspace:
- Switch models or providers mid-session without losing context.
- Review diffs line-by-line, comment directly back to the agent, rewind any turn atomically, or run a 1-click cross-model review before committing and opening a PR.
- Keep a versioned project brief, decisions, open threads, gotchas, and wiki automatically distilled from both native harness turns and external CLI transcripts.
- Pair your desktop, laptop, and home server or VPS directly over encrypted QUIC (`iroh`) with no vendor account and no cloud proxy.

## Native Agent Harness

- **Multi-provider & zero-PTY runtimes.** Talk directly to Anthropic, OpenAI Responses, DeepSeek, OpenRouter (with 1-click OAuth PKCE), Gemini, and Ollama/OpenAI-compatible endpoints, or drive installed subscription/ACP CLIs headlessly (`codex`, `claude`, `agy` Antigravity CLI, `opencode`, `copilot`, `gemini`, or custom ACP binaries) with automatic binary detection.
- **Mid-session switching & steering.** Switch models/providers live with `/model` (`Ctrl+M` / `Cmd+M`), cycle reasoning effort (`/effort`) and permission modes (`Shift+Tab`: `ask`, `auto_edit`, `plan`, `bypass`), queue prompts or steer mid-turn (`Ctrl+Enter`), and inspect real-time context utilization and prompt-cache hits with automatic or manual `/compact`.
- **Review-to-Ship drawer & atomic `/rewind`.** Toggle unified or split diffs, click any diff line to queue inline review comments back to the agent, stage/unstage files, commit, push, check/create GitHub PRs via `gh`, run a 1-click **Cross-Model Review** pass, or rewind code and conversation back to any turn (or fork from it).
- **Parallel subagents, skills, hooks & tools.** Spawn parallel worktree-isolated subagents on any provider/model under a strict parent permission ceiling; auto-discover `SKILL.md` skills, custom slash commands, and hierarchical `AGENTS.md`/`CLAUDE.md`; trigger `@`-mentions for files/skills/memory; configure deterministic lifecycle hooks (`PreToolUse`, `PostEdit`, `PostToolUse`, `PreCompact`, `Stop`), glob allow/deny rules, provider failover chains, per-session USD spend caps, SSRF-safe `web_fetch`, structured `ask_user`, MCP servers (global + trusted repo `.mcp.json`), image/video attachments + lightbox, and push-to-talk voice dictation.
- **Global Attention Inbox & multi-session layouts.** Single pane, up to 4-pane Split View (including 2-model side-by-side bakeoff), draggable Grid View, and a top-bar **Attention Inbox** (`Alt+N` jumps to the next waiting session) with inline approve/deny and `ask_user` replies across every project and machine.

## Terminal Sessions, Memory & Multi-PC Sync

**Real terminals & worktrees**
- **Real terminals.** Run unmodified CLI agents in a pseudo-terminal (ConPTY on Windows) rendered with xterm.js and kitty keyboard protocol, or open an inline `/terminal` shell inside any harness session.
- **Worktree bootstrap.** Launch any session in an isolated git worktree (`blirp/<name>`), with optional `.worktreeinclude` / `.blirp/worktree.toml` file copying (e.g. `.env.local`) and auto-allocated `BLIRP_PORT`.
- **Headless CLI & editor interop.** Run single-shot tasks in scripts/CI with `blirp run`, or connect Zed, JetBrains, and Neovim to blirp's native harness and synced memory via `blirp acp`.

**Automatic project memory**
- **Automatic & redacted.** Both native harness turns and external CLI transcripts are redacted for secrets, then summarized by the summarizer you choose: `auto`, `native` (with optional dedicated `distill_provider`/`distill_model`), `claude`, `codex`, `ollama`, or `none`.
- **Visible, editable & searchable.** Versioned briefs with revert, typed records (`decision`, `plan`, `note`, `open_thread`, `gotcha`), project wiki, FTS5 search, `blirp mem`, in-process memory tools, and an inbound MCP server (`blirp mcp`).

**Multi-PC mesh & mobile portal**
- **Self-hosted encrypted hub.** Pair machines with an 8-character code, join link (`blirp://join/...`), or QR code. Projects, sessions, files, and memory replicate end-to-end encrypted over QUIC (`iroh`).
- **Remote & cloud sessions.** Start native harness or terminal sessions on any paired PC or always-on hub (with sleep prevention while active) and stream diffs, approvals, and terminals remotely.
- **LAN web portal & webhooks.** Serve the same UI over HTTPS on your LAN (or behind `tailscale serve`) for phones and tablets with per-device permissions (`control`, `files`, `admin`), plus optional Slack/Discord/webhook notifications on `waiting`, `completed`, and `failed` transitions.

**No accounts, no telemetry, no blirp servers.** All state stays in `~/.blirp` (`%USERPROFILE%\.blirp` on Windows). API keys and OAuth tokens stay strictly local (`0600` files under `~/.blirp/secrets`, never synced).

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/images/workspace.png" alt="Live terminal workspace with project memory panel showing injected brief and open threads"></td>
    <td width="50%"><img src="docs/images/providers.png" alt="Settings, Providers and Models: default harness model, safety/fallback/webhook guardrails, direct API providers, and auto-detected CLIs"></td>
  </tr>
  <tr>
    <td align="center"><sub><b>Terminal workspace &amp; memory.</b> Real PTY tabs alongside injected project memory.</sub></td>
    <td align="center"><sub><b>Providers, safety &amp; auto-detected CLIs.</b> API keys, OAuth, failover chains, and local runtimes.</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/new-session.png" alt="New Session dialog with Native Harness and Terminal/CLI tabs, model selector, Compare 2 models bakeoff, effort and permission controls, and worktree toggle"></td>
    <td width="50%"><img src="docs/images/memory.png" alt="Project Memory tab showing the versioned brief and typed records filtered by decisions, open threads and gotchas"></td>
  </tr>
  <tr>
    <td align="center"><sub><b>New session.</b> Native Harness or Terminal/CLI, presets, 2-model bakeoff, or isolated worktree.</sub></td>
    <td align="center"><sub><b>Project memory.</b> Versioned brief and records injected into every new session.</sub></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/sync.png" alt="Settings, Machines and Sync: hub role, pairing code, invite link, and QR code"></td>
    <td width="50%" align="center"><img src="docs/images/mobile.png" width="260" alt="Phone-width project page served over the LAN web portal"></td>
  </tr>
  <tr>
    <td align="center"><sub><b>Hub pairing.</b> Encrypted QUIC mesh via pairing code, invite link, or QR.</sub></td>
    <td align="center"><sub><b>Phone width.</b> Same UI served by a hub's LAN portal for mobile review and approvals.</sub></td>
  </tr>
</table>

## Install

macOS / Linux (x86_64 or arm64):

```sh
curl -fsSL https://raw.githubusercontent.com/backyarddd/blirp/main/install.sh | sh
```

Windows 10 1809+ / 11, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/backyarddd/blirp/main/install.ps1 | iex
```

This installs the `blirp` CLI and desktop app after verifying every download against `SHA256SUMS.txt` and its signature, plus any missing prerequisite (`BLIRP_NO_PREREQS=1` disables prerequisite checks). blirp itself needs no admin rights. Update with `blirp update`, remove with `blirp uninstall`.

Options (`--no-app`, `--service`, `--version X`), manual downloads, and platform details: [docs/install.md](docs/install.md). To build from source, see [Building from source](#building-from-source).

## Quick start

1. **Run `blirp`.** Starts the daemon and opens the desktop app (or browser UI, already signed in).
2. **Connect a provider or use installed CLIs.** Open **Settings > Providers & Models** to auto-detect local CLIs (`codex`, `claude`, `agy`, `opencode`, `copilot`, `gemini`), connect OpenRouter in one click, or paste an API key.
3. **Start a session.** Press `Ctrl+T` (`Cmd+T` on macOS), choose **Native Harness** or **Terminal / CLI**, pick a project, and go.
4. **Review & ship.** Open **Review** to inspect diffs, click lines to queue review feedback back to the agent, run a **Cross-Model Review**, rewind to any turn, or stage, commit, push, and create a PR.
5. **Optional:** `blirp hooks install` gives sessions started in your own terminal the same automatic memory; `blirp skills install` installs blirp's skills into external agents ([Agent skills](docs/skills.md)).

Closing the window keeps the daemon and every session running; the tray icon brings it back.

```sh
blirp status                         # daemon status, port, version
blirp run "Fix failing auth tests"   # headless single-shot harness run (--json for CI)
blirp acp                            # start blirp as an ACP v1 stdio server for Zed/IDEs
blirp sessions                       # list recent sessions
blirp mem search "pagination"        # search project memory from the CLI
blirp doctor                         # inspect config, database, git, agents, ingest
blirp service install                # start the daemon at login
```

Full walkthrough: [docs/getting-started.md](docs/getting-started.md).

## How memory works

```
 1  ingest    capture native harness turns + tail external agent transcripts (~/.claude, ~/.codex, opencode.db, ...)
 2  redact    secrets become [REDACTED:<kind>] before anything is stored, synced, or sent to webhooks
 3  distill   idle 5 min or ended -> summarizer -> title, summary, decisions,
              open threads, gotchas, and a new version of the project brief
 4  inject    next session starts with: brief, open threads, recent decisions,
              gotchas, recent sessions (size-capped, prompt-cache-ordered)
 5  recall    on demand: native mem_* tools, MCP server (`blirp mcp`), `blirp mem`, UI search
```

- Your edits win: the distiller never overwrites a record you edited, and in review mode proposes brief changes as suggestions.
- Distilling has a daily budget (40 runs by default), supports dedicated `distill_provider`/`distill_model` overrides, and can be turned off entirely.

Details, summarizer options, and settings: [docs/memory.md](docs/memory.md).

## Hub and cloud sessions

Run blirp on an always-on machine (for example a Mac mini, home server, or Linux VPS), enable the hub role with `blirp hub enable` or **Settings > Machines & Sync**, and pair your other PCs with `blirp pair <invite> <code>` (or `blirp pair <code>` on the same LAN).

- Projects, sessions, transcripts, briefs, records, wiki pages, and resources replicate through the hub.
- Start native harness or terminal sessions on any paired PC and inspect diffs, approve tools, or attach remotely.
- **Cloud sessions:** choose **Run on > Cloud** to run sessions on the hub with automatic sleep prevention.
- Connections use QUIC (`iroh`) with NAT traversal; no port forwarding required.

No always-on machine? [Run the hub on a VPS](docs/vps.md): `install.sh --hub` sets up a small Linux server in one command.

Guides: [sync and hub](docs/sync-and-hub.md), [cloud sessions](docs/cloud-sessions.md), [web portal](docs/portal.md).

## Supported agents & providers

### Native Harness providers & headless runtimes

| Provider / Runtime | Transport | Notes |
|---|---|---|
| Anthropic (`anthropic`) | Direct HTTP/SSE | Prompt caching, extended thinking, vision |
| OpenAI (`openai`) | Direct Responses API | Reasoning effort, prompt caching, vision |
| DeepSeek (`deepseek`) | Direct HTTP/SSE | Preserves `reasoning_content` across tool loops |
| OpenRouter (`openrouter`) | Direct HTTP/SSE + OAuth PKCE | 1-click browser login, live model catalog & credit balance |
| Gemini (`gemini`) | Direct HTTP/SSE | Thinking, vision |
| Ollama / OpenAI-compatible (`ollama`) | Direct HTTP/SSE | Local models or custom `base_url` |
| Codex (`codex`) | Headless `codex app-server` (JSON-RPC) | Auto-detected; uses your existing ChatGPT CLI login |
| Claude Code (`claude_code`) | Headless `stream-json` | Auto-detected; uses your existing Claude CLI login or setup token |
| Antigravity CLI (`antigravity`) | Headless `agy acp --stdio` (ACP v1) | Auto-detected (`PATH`, `%LOCALAPPDATA%\agy\bin`, `~/.agy/bin`) |
| OpenCode (`opencode`), Copilot (`copilot`), Gemini CLI (`gemini_cli`), custom ACP | Headless ACP v1 stdio | Auto-detected or configured via `[providers.<id>]` |

### Terminal / CLI agents

| Agent | Memory at launch | MCP tools | Resume | Status |
|---|---|---|---|---|
| Claude Code (`claude`) | SessionStart hook | yes | `--resume` | Verified 2.1.283 |
| Codex (`codex`) | `developer_instructions` | yes | `codex resume` | Verified 0.153.2 |
| Antigravity CLI (`agy`) | `BLIRP_MEMORY_FILE` + ACP native | yes (ACP/MCP) | `--resume` | Verified 1.5.22 |
| opencode (`opencode`) | `instructions` entry | yes | `--session` | Verified 1.18.25 |
| Gemini CLI (`gemini`) | SessionStart hook | yes | `--resume` | Docs |
| Cursor CLI (`cursor-agent`) | global hooks | global hooks | `--resume` | Partial (transcript ingest) |
| Amp (`amp`) | per-launch settings copy | yes | `threads continue` | Docs |
| pi (`pi`) | `--append-system-prompt` | via `blirp mem` | relaunches fresh | Docs |
| Aider (`aider`) | `--read <memory file>` | no | relaunches fresh | Docs |
| DeepSeek Harness (`dsh`) | `BLIRP_MEMORY_FILE` | no | relaunches fresh | Partial (transcript ingest) |
| Shell, or any command via `[[agents.custom]]` | `BLIRP_MEMORY_FILE` | no | relaunches fresh | n/a |

Transcript locations, hooks, and per-agent details: [docs/agents.md](docs/agents.md).

## Security and privacy

- All state stays in `~/.blirp` (`%USERPROFILE%\.blirp` on Windows): one SQLite database plus config, local-only secrets (`0600`), keys, and logs.
- Transcript text is redacted (cloud keys, tokens, private keys, JWTs, connection strings, `.env` lines) before it is stored, synced, summarized, or sent to notifications.
- Hard non-bypassable policy guards protect `.git/config`, `.git/hooks`, and `BLIRP_HOME`, even in `bypass` mode. Built-in `web_fetch` and webhook alerts enforce DNS-pinned SSRF protection against private, loopback, and link-local addresses.
- The local API listens on `127.0.0.1` only. Sync uses encrypted QUIC (`iroh`); the LAN portal is off by default and exists only on a hub.

Threat model and details: [docs/security.md](docs/security.md). Report vulnerabilities privately: [SECURITY.md](SECURITY.md).

## Documentation

| | |
|---|---|
| **Start** | [Getting started](docs/getting-started.md) · [Install](docs/install.md) · [FAQ](docs/faq.md) |
| **Use** | [Native harness design](docs/design/native-harness.md) · [Projects and sessions](docs/projects-and-sessions.md) · [Memory](docs/memory.md) · [Agents](docs/agents.md) · [Agent skills](docs/skills.md) |
| **Machines** | [Sync and hub](docs/sync-and-hub.md) · [Hub on a VPS](docs/vps.md) · [Cloud sessions](docs/cloud-sessions.md) · [Web portal](docs/portal.md) |
| **Reference** | [Configuration](docs/configuration.md) · [CLI](docs/cli.md) · [HTTP API](docs/api.md) · [Security](docs/security.md) · [Troubleshooting](docs/troubleshooting.md) |
| **Develop** | [Development](docs/development.md) · [Architecture](docs/ARCHITECTURE.md) · [Contributing](CONTRIBUTING.md) |

## Building from source

Requirements: Rust 1.91+ (CI pins 1.94.0), Node.js 22, pnpm 12. For the desktop app also the [Tauri 2 prerequisites](https://v2.tauri.app/start/prerequisites/).

```sh
pnpm -C web install && pnpm -C web build     # the UI, embedded into the binary
cargo build --release -p blirp               # target/release/blirp
```

A source build is not touched by `blirp update` or `blirp uninstall`. Tests, the desktop app, regenerating screenshots (`pnpm -C web screenshots`), and the release process: [docs/development.md](docs/development.md).

## License

[Apache-2.0](LICENSE)
