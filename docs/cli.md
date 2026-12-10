# CLI reference

`blirp` is one binary: daemon, CLI, hook handler and MCP server. Every command honors `BLIRP_HOME`. Commands that talk to the daemon read `~/.blirp/runtime.json` for its port and token and fail with "blirp daemon is not running; start it with `blirp daemon --detach`" when it is down. Errors are printed as `error: <message>` with exit code 1.

```
blirp [-h|--help] [-V|--version] [<command>]
```

Without a command, `blirp` does what [`blirp app`](#blirp-app) does.

| Command | Needs daemon | Purpose |
|---|---|---|
| [`app`](#blirp-app) (or no command) | starts it | start the daemon, open the desktop app or the browser UI |
| [`daemon`](#blirp-daemon) | - | run the daemon |
| [`start`](#blirp-start) | starts it | start the daemon (through the autostart service when installed) |
| [`status`](#blirp-status) | - | is the daemon running |
| [`open`](#blirp-open) | yes | open the UI in the browser, logged in |
| [`sessions`](#blirp-sessions) | yes | list, create, prompt, read, wait, approve, rename, move, delete or stop sessions |
| [`events`](#blirp-events) | yes | stream transcript events across sessions and subagents |
| [`run`](#blirp-run) | no | run a headless one-shot agent harness prompt in a directory |
| [`projects`](#blirp-projects) | yes | list, rename, delete (to the Trash), restore or merge projects |
| [`stop`](#blirp-stop) | - | stop the daemon |
| [`logs`](#blirp-logs) | no | show the daemon log |
| [`doctor`](#blirp-doctor) | no | check the installation |
| [`mem`](#blirp-mem) | no | search and show project memory |
| [`hooks`](#blirp-hooks) | no | install/remove global agent hooks and MCP |
| [`skills`](#blirp-skills) | no | install/remove blirp's Agent Skills for agents |
| [`agents`](#blirp-agents) | no | store or remove the Claude login token for a headless hub |
| [`pair`](#blirp-pair) | yes | pair this machine with a hub |
| [`hub`](#blirp-hub) | yes (`setup` starts it) | hub role, invites, sync status, server setup |
| [`devices`](#blirp-devices) | yes | paired machines and browser devices |
| [`backup`](#blirp-backup) | no | consistent copy of the database |
| [`service`](#blirp-service) | no | autostart at login |
| [`worktrees`](#blirp-worktrees) | `prune` only | git worktrees blirp created for sessions |
| [`update`](#blirp-update) | no | update blirp and the desktop app |
| [`uninstall`](#blirp-uninstall) | no | remove blirp (and with `--purge` its data) |
| [`hook`](#blirp-hook), [`mcp`](#blirp-mcp) | - | entry points spawned by agents |

## blirp app

```
blirp
blirp app
```

Starts the daemon in the background if it is not running (like `blirp start`), then opens the desktop app when it is installed (macOS `~/Applications/blirp.app` or `/Applications/blirp.app`, Linux `~/.local/share/blirp/blirp.AppImage` or `blirp-desktop` next to `blirp`, Windows `blirp-desktop.exe` next to `blirp.exe`), else the UI in your default browser, logged in. In an SSH session (`SSH_CONNECTION` / `SSH_TTY`), or on Linux without `DISPLAY` / `WAYLAND_DISPLAY`, it opens nothing: it prints the daemon URL, a login link to use through an SSH port forward, and the hub / LAN portal alternative ([portal.md](portal.md)).

## blirp daemon

```
blirp daemon [--detach] [--port <PORT>]
```

Runs the daemon in the foreground: local API and UI on `127.0.0.1`, terminals, transcript ingest, memory jobs, sync and (hub) the LAN portal. Logs go to stderr and `~/.blirp/logs/blirpd.<date>.log`. Stops on Ctrl+C / SIGTERM (or `POST /api/daemon/shutdown`); running sessions end and become Interrupted. Only one daemon runs per `BLIRP_HOME`; a second one prints "another blirp daemon is already running" and exits 0 when that daemon answers (so launchd or systemd stop restarting it), 1 while it is still starting.

- `--detach`: start the daemon in the background (new session / no console window) and return once it answers health checks (up to 20 s). If a daemon is already running, prints its pid and port and exits 0.
- `--port <PORT>`: listen on this port instead of `daemon.port`; `0` picks a free port.

## blirp start

Starts the daemon in the background unless it is running, and returns once it answers. When an autostart service is installed for this data directory (macOS LaunchAgent, Linux `systemd --user` unit; see `blirp service`) it starts the daemon through it (`launchctl kickstart`, `systemctl --user start`), so the service keeps supervising it; otherwise it runs `blirp daemon --detach`. A service whose binary no longer exists is skipped, and when the service does not bring the daemon up within 20 s it is started directly (with a warning). The install scripts use it after an upgrade, and the desktop app when it finds no daemon.

## blirp status

Prints version, pid, URL, machine name and id, sync role and data directory. Exit code 1 when the daemon is not running.

## blirp open

Opens `http://127.0.0.1:<port>/#token=...` in the default browser. The UI stores the token for its origin, removes it from the address bar and shows the workspace. The fragment is never sent to the daemon or any other server.

## blirp sessions

```
blirp sessions [--project <PROJECT_ID>] [--limit <N>] [--json]
blirp sessions new     [--project <ID>] [--cwd <DIR>] [--agent <AGENT>] [--provider <ID>] [--model <ID>] [--mode <MODE>] [--prompt <TEXT>] [--worktree] [--machine <ID>] [--json]
blirp sessions prompt  <ID> <TEXT> [--wait] [--until idle|waiting|ended] [--timeout <SECS>] [--json]
blirp sessions read    <ID> [--last <N>] [--after <SEQ>] [--json]
blirp sessions wait    <ID> [--until idle|waiting|ended] [--timeout <SECS>] [--after-seq <N>] [--json]
blirp sessions approve <ID> --request-id <RID> --decision allow|deny|allow_once|allow_session|allow_project [--message <TEXT>]
blirp sessions rename  <ID> <TITLE> [--json]
blirp sessions move    <ID> (--project <PROJECT_ID> | --chats) [--json]
blirp sessions delete  <ID> [--yes]
blirp sessions stop    <ID> [--yes]
```

Without an action: recent sessions (default 20), running ones first, then by most recent activity: id, status, agent, title or folder. `--limit` must be at least 1 (`0` is an invalid argument, exit code 2). An unknown `--project` id is an error ("project not found", exit code 1), not an empty list. `--json` prints the API's page (`{items, next_cursor}`).

- `new`: launches a new session via `POST /api/sessions`. When both `--project` and `--cwd` are omitted, `cwd` defaults to the current working directory.
- `prompt`: sends `TEXT` to a live harness or PTY session via `POST /api/sessions/<ID>/prompt`. On PTY sessions, waiting-for-approval sessions return `409 awaiting_approval` and non-empty attachments return `400`. With `--wait`, snapshots the latest event `seq` via `?tail=1` before sending the prompt, then waits until `latest_seq > baseline_seq` and the session reaches `--until` (`idle`, `waiting`, or `ended`, or genuinely ended with `ended_at` set), exiting `124` on timeout (default 300 s).
- `read`: prints the newest transcript events of a session using `GET /api/sessions/<ID>/events?tail=<N>`. Default `--last` is `50` (range `1..=500`); pass `--after <SEQ>` to read forward from a sequence number instead.
- `wait`: polls until the session reaches `--until` (`idle`, `waiting`, or `ended`). With `--after-seq <N>`, requires `latest_seq > N` before matching (unless the session has genuinely ended). Exits `124` on timeout (default 300 s).
- `approve`: resolves a pending tool approval request on a harness session via `POST /api/sessions/<ID>/approvals/<RID>`. CLI-only (never exposed over MCP).
- `rename`: sets the title; an empty `TITLE` (`""`) goes back to the default title.
- `move`: into another project, or into Chats with `--chats` (one of the two is required, else exit code 2). Its subagent sessions and the memory records it produced move along.
- `delete`: an ended session, for good on every synced machine, with its subagent sessions (a running one is refused: stop it first). The agent's own transcript file is not touched.
- `stop`: ends the agent process and everything it started; the session can be resumed later. Prints `Stopping <id>` once the daemon started the stop.
- `delete` and `stop` ask for confirmation; `--yes` skips it. Without a terminal (a script, a pipe) they fail unless `--yes` is given. Declining changes nothing and exits 1.
- `--json` prints the API response JSON.

Sessions of another machine are forwarded to that machine, like in the UI.

## blirp events

```
blirp events [--follow] [--session <ID>] [--json]
```

Streams transcript events across all sessions (paginating `GET /api/sessions?include_children=true&limit=100` so subagents are included), or a single session with `--session <ID>`.

- `--follow` (`-f`): seeds per-session cursors at `?tail=1` on startup so only new events are printed without replaying old history, picks up newly started sessions, and backs off/retries on transient HTTP errors until Ctrl+C.
- `--json`: emits one JSON event object per line (NDJSON).

## blirp run

```
blirp run <PROMPT> [--dir <DIR>] [--provider <ID>] [--model <ID>] [--mode plan|ask|auto_edit|bypass] [--json]
```

Runs a standalone headless one-shot agent harness prompt directly in a directory without requiring the daemon.

- `--dir <DIR>`: working directory for the session (defaults to the current directory).
- `--provider <ID>`: provider id (defaults to `harness.default_provider` in `config.toml`).
- `--model <ID>`: model id (defaults to `harness.default_model` in `config.toml`).
- `--mode <MODE>`: permission mode (`plan`, `ask`, `auto_edit`, or `bypass`; default `auto_edit`). Because `blirp run` is non-interactive, any tool approval request is denied automatically with a hint to pass `--mode bypass`.
- `--json`: emits a single JSON summary object (`{session_id, provider, model, text, status}`) instead of streaming text deltas.

Exits `0` on `completed`, `1` on `failed` or `cancelled` (Ctrl+C cancels the turn).

## blirp projects

```
blirp projects list  [--json]
blirp projects trash [--json]
blirp projects rename  <ID> <NAME> [--json]
blirp projects delete  <ID> [--yes]
blirp projects restore <ID> [--json]
blirp projects merge   <ID> --into <ID> [--yes] [--json]
```

- `list`: live projects, most recently active first: id, session count, last activity, name and this machine's folder (or blirp workspace). `trash`: projects in the Trash, most recently deleted first.
- `rename`: Chats keeps its name (refused).
- `delete`: moves the project to the Trash ([projects-and-sessions.md](projects-and-sessions.md#trash)): hidden with its sessions, its folders unregistered on every synced machine. Files on disk are not touched.
- `restore`: brings it back with its sessions and the folders it had on this machine when it was deleted here, and prints them.
- `merge`: moves the project's folders, sessions, records, wiki pages, resources and suggestions into `--into`, then deletes it. Cannot be undone.
- `delete` and `merge` ask for confirmation like `blirp sessions delete` (`--yes`; required without a terminal; declining exits 1).
- `--json` prints the API's project summaries (`list`, `trash`) or the updated one.

An unknown or deleted project id fails with "project not found" (exit code 1).

## blirp stop

Stops the daemon gracefully (`POST /api/daemon/shutdown`; running sessions end as Interrupted). If it still runs after 15 seconds, or does not answer, its process is killed. On Linux with a `systemd --user` unit installed for this data directory it runs `systemctl --user stop blirp` first, which also cancels a restart systemd has pending, so the stop sticks. Prints "not running" and exits 0 when no daemon runs.

## blirp logs

```
blirp logs
```

Shows the daemon log (`~/.blirp/logs/blirpd.<date>.log`). Run `blirp logs --help` for the options of your version.

## blirp doctor

Checks, one line each, `[ ok ]` or `[FAIL]`: data directory writable, `config.toml` valid, database opens and passes `quick_check` (schema version shown), daemon reachable, `git` on PATH. Then the sync role and the autostart service (and on Linux whether systemd linger is on; on a hub without autostart or linger these are `[warn]` lines, which do not fail the check), for a hub or node whether the sync endpoint reaches a relay (`[ ok ]` with its URL, `[warn]` without one), then `[info]` lines: LAN discovery (on or off, the running daemon's latest mDNS send failure when it logged one in the last 11 minutes, and on macOS a hint about the Local Network permission), detected agents with versions, how claude logs in (`claude auth`: a login token from the environment, a stored token or the keychain / credentials file, and whether `claude auth status` reports it logged in; asked from the running daemon, else from this shell), per transcript adapter the store it found, the number of sources and the time of the last ingest, and the state of blirp's skills in both skill folders. Exit code 1 if any check failed. Works without the daemon; run it in the same environment the daemon runs in (PATH matters for agent detection).

## blirp mem

Reads the database directly in read-only mode, so it works while the daemon is stopped (after the daemon ran once). Without `--project`, the project is the one containing the current directory; outside any project the command fails and asks for `--project <id>`. An unknown or deleted `--project` id fails with "project not found". Every `--limit` must be at least 1 (`0` is an invalid argument, exit code 2).

```
blirp mem search [--project <ID> | --all] [--kind record|event] [--limit <N>] [--json] <QUERY>...
blirp mem brief  [--project <ID>] [--json]
blirp mem recent [--project <ID>] [--limit <N>] [--json]
blirp mem show   [--limit <N>] [--json] <SESSION_ID>
```

- `search`: full-text search (porter stemming) over records and transcript events. `--all` searches every project; `--kind` restricts to records or transcript events; `--limit` default 20 (max 200). Prints date, the record or session/seq, and a snippet.
- `brief`: the project brief and all active records (kind, title, pinned, body).
- `recent`: recent sessions of the project with summaries; `--limit` default 10.
- `show`: one session's header, summary (or last distill error) and its transcript events from the first one; `--limit` default 200 events (max 1000).
- `--json`: machine-readable output (`search`: `{"hits": [...]}`; `brief`: `{project, brief, records}`; `show`: `{session, events}`; `recent`: array of sessions).

## blirp hooks

```
blirp hooks install   [--agent <AGENT>]
blirp hooks uninstall [--agent <AGENT>]
blirp hooks status    [--agent <AGENT>]
```

Global integration for sessions started outside blirp. Supported agents: `claude`, `codex`, `gemini`, `cursor`, `opencode`. Without `--agent`, `install` handles every supported agent found on PATH, `uninstall` and `status` all supported agents. Prints one line per agent: `hooks <installed|not_installed|unsupported>  mcp <...>`, plus a note after install (Codex: run `/hooks` once to trust them). Exit code 1 if any agent failed (e.g. a config file with comments). Entries run the absolute path of this binary; from an AppImage mount they run the installed CLI instead (as for `blirp service install`). Does not need the daemon. Exactly what changes: [memory.md](memory.md#global-hooks).

## blirp skills

```
blirp skills install   [--agent <AGENT>] [--project <DIR>] [--force]
blirp skills uninstall [--agent <AGENT>] [--project <DIR>]
blirp skills list      [--agent <AGENT>] [--project <DIR>]
blirp skills refresh
```

blirp's [Agent Skills](skills.md) (`SKILL.md` files that teach agents to run blirp) in `~/.claude/skills` (`--agent claude`: `$CLAUDE_CONFIG_DIR/skills` when set; `--agent amp`: always `~/.claude/skills`) and `~/.agents/skills` (`--agent codex`, `gemini`, `opencode`, `cursor` or `pi`). Without `--agent`, `install` handles the folders of the supported agents found on PATH, `uninstall` and `list` both folders. `--project <DIR>` (must exist) uses `<DIR>/.claude/skills` and `<DIR>/.agents/skills` instead. One line per skill: folder, skill, result (`install`: `installed`, `updated`, `unchanged`, `skipped`, `replaced`; `uninstall`: `removed`, `kept_modified`; `list`: `installed`, `outdated`, `modified`, `not_ours`, `not_installed`) and path. `install` never overwrites a skill that was edited or not written by blirp unless `--force` (the old `SKILL.md` is copied to `SKILL.md.blirp-backup`, or `.1`, `.2`, ... when that holds other content), and exits 1 when it skipped one. `uninstall` removes only unedited skills blirp wrote. `refresh` rewrites only `outdated` skills (blirp's, unedited, another version's text) in the home folders and prints each; `blirp update` runs it with the new binary. Does not need the daemon.

## blirp agents

```
blirp agents set-token claude
blirp agents clear-token claude
```

`set-token` reads a token printed by `claude setup-token` from stdin (hidden when you type or paste it into a terminal; piped input works too, e.g. `blirp agents set-token claude < token.txt`), trims surrounding whitespace, and stores it in `~/.blirp/secrets/claude_oauth_token` (`0600`, folder `0700` on macOS and Linux). A token with spaces or line breaks inside is refused. Terminals that are not a console (Git Bash / mintty on Windows) cannot hide input; there, pipe the token in. Ctrl+C at the prompt turns echo back on. The daemon passes it to claude sessions and the claude summarizer as `CLAUDE_CODE_OAUTH_TOKEN`, read each time it starts one, so no restart is needed. `clear-token` removes it. Does not need the daemon. Why and when: [agents.md](agents.md#headless-login-for-a-hub).

## blirp pair

```
blirp pair <INVITE> <CODE>
blirp pair <CODE>
blirp pair 'blirp://join/<invite>#<code>'
```

Pairs this standalone machine with a hub ([sync-and-hub.md](sync-and-hub.md#pair-machines)). With only a code, the hub is found on the local network (one hub, one open invite); that lookup gives up after 5 seconds with `no_hub_found`, so pass the full invite when mDNS is blocked. Once the hub is known, pairing waits up to 2 minutes for it. On success the machine becomes a `node` and prints its sync status.

## blirp hub

```
blirp hub enable    # become the hub; prints status and a first invite
blirp hub invite    # another invite + code (10 minutes, single use)
blirp hub status    # role, machine id, hub, connected, pending changes, portal URL + fingerprint, which machine to update when sync is refused
blirp hub disable   # back to standalone; paired machines stay known
blirp hub setup [--lan]   # set up this machine as an always-on hub (servers, VPS)
```

`enable` fails on a paired node (`paired_node`); `invite` fails unless this machine is the hub (`not_hub`). `status` works in every role.

`setup` prepares an always-on hub and is safe to repeat ([vps.md](vps.md#what-blirp-hub-setup-does)): it refuses to run as root or on a paired node (before changing anything); on Linux turns on systemd linger when polkit allows it without a password (else prints `sudo loginctl enable-linger <user>`); installs the autostart service (`blirp service install`) and hands a directly started daemon over to it (stop, then start through the service), or where systemd or the user's systemd is not reachable (containers, `su`) says so and skips it; starts the daemon; sets `sync.lan_discovery = false` and on Linux `sessions.keep_awake = false` (`--lan`: discovery `true`, keep-awake unchanged); enables the hub and prints its status, an invite and the next steps. `install.sh --hub` runs it.

## blirp backup

```
blirp backup <FILE>
```

Writes a consistent, compacted copy of `blirp.db` to `FILE` with SQLite `VACUUM INTO`, also while the daemon runs (it reads one snapshot and does not block the daemon). `FILE` must not exist; it is created with mode `0600` on macOS and Linux. `identity.key` and `config.toml` are not included; keep copies of them too ([vps.md](vps.md#backups)). Does not need the daemon.

## blirp devices

```
blirp devices list
blirp devices revoke <ID>
```

On the hub: paired machines and browser devices with id, kind, state, terminal control and name. `revoke` cuts the device off immediately (connections close, reconnects refused). The hub keeps the device list: on a paired node `list` shows none and says to run it on the hub.

## blirp service

```
blirp service install     # autostart at login, and start now
blirp service status      # installed? daemon running?
blirp service uninstall   # remove the autostart entry; a running daemon keeps running
```

`status` exits 1 when autostart is not installed (like `blirp status` without a daemon), so scripts can test for it.

Per-user autostart, never a system service: macOS LaunchAgent `dev.blirp.daemon`, Linux `systemd --user` unit `blirp.service`, Windows `HKCU\...\Run` value `blirp`. Records the absolute path of the binary you ran it with and, on macOS/Linux, your current `PATH` and `BLIRP_HOME`; re-run after moving the binary or changing where agents are installed. Run from a temporary location (an AppImage mount or `/tmp`), it records the installed CLI instead (the one the install receipt names, else `blirp` on `PATH`) and refuses when there is none. Idempotent.

## blirp worktrees

```
blirp worktrees list    # session worktrees and their state
blirp worktrees prune   # remove the worktrees of ended sessions without changes
```

The git worktrees blirp created for sessions, under `~/.blirp/worktrees/<project>/<name>`. `list` reads the database read-only (no daemon needed) and prints, for each worktree of a session on this machine, the session id, its status, its uncommitted changes (`clean`, `<n> changed`, `missing` when the folder is gone, `unknown (<error>)` when `git status` fails) and the path; folders there that no session refers to are listed as `(no session)`. Prints "no blirp worktrees" when there are none.

`prune` needs the daemon. Through it (`POST /api/worktrees/prune`) it removes the worktree of every ended session that has no uncommitted changes (untracked files count as changes) or whose folder is already gone; branches are kept. It keeps, with the reason, the worktrees of running sessions, with changes, or whose state is unknown, and ends with `<n> removed, <n> kept`. Folders without a session are never removed. Exit code 0 also when some were kept. The app shows the same list at Settings > Agents > Session worktrees, with Prune and a Remove per worktree.

## blirp update

```
blirp update [--check] [--version <X.Y.Z>]
```

Updates an installation made by the install scripts to the latest published release, or to `--version` (the only way to go to an older release). It verifies the minisign signature of the release's `SHA256SUMS.txt` with the key built into blirp and the SHA-256 of every download, then stops the daemon, replaces `blirp` (Windows: plus `conpty.dll`, `x64\OpenConsole.exe`) and the desktop app if the script installed it, updates the install receipt and starts the daemon again if it was running (like `blirp start`, so through the autostart service when one manages it). Then the new binary refreshes blirp's unedited skills in your home folders ([skills.md](skills.md)); a failure there is reported but does not fail the update. Nothing is changed when a check fails. A `blirp` the scripts did not install (source build, package) is not replaced; the command says so.

It prints the running and the new version (`Updating blirp 0.1.0 -> 0.1.1`, then `Updated blirp 0.1.0 -> 0.1.1`) and appends each install attempt, with the error when it failed, to `logs/update.log` in the data folder; Settings > About shows the last one. **Update now** in the UI runs this same command in the background (`blirp update --version <the release it showed>`). `blirp --version` prints the version of the `blirp` you run.

- `--check`: only report. Prints one line; exit code `0` when up to date, `10` when an update is available.
- `GITHUB_TOKEN` and `BLIRP_RELEASE_BASE_URL` work as for the install scripts ([install.md](install.md#private-repository-mirrors-and-testing)).

## blirp uninstall

```
blirp uninstall [--purge] [--yes]
```

Stops the daemon, removes the autostart entry (`blirp service uninstall`), blirp's global hooks and MCP entries for every agent (`blirp hooks uninstall`; entries of other tools stay) and blirp's skills in your home folder (`blirp skills uninstall`; skills you edited stay), then removes what the install script installed: the CLI files, the desktop app with its menu entry or Start Menu shortcut and `blirp://` registration, the PATH change the script made, and the install receipt. Only known file names in the recorded locations are deleted; a `blirp` the scripts did not install is left in place. On Windows the running `blirp.exe` is deleted right after the command exits.

- `--purge`: also delete the data directory (`BLIRP_HOME`, default `~/.blirp`: memory, sessions, settings). Asks for confirmation; refuses a directory that does not look like blirp's.
- `--yes`: do not ask.

## blirp hook

```
blirp hook <AGENT> <EVENT> [--global]
```

Called by agents, not by you. Reads the agent's hook JSON from stdin, reports it to the daemon, prints what the agent expects (memory on session start), and always exits 0 within 2 seconds, even when the daemon is down. `--global` marks entries written by `blirp hooks install`.

## blirp mcp

```
blirp mcp [--control]
```

MCP server over stdio for agents and external IDEs ([memory.md](memory.md#mcp-tools)). Uses `BLIRP_PROJECT_ID` or the current directory to pick the project; opens the database read-only; `mem_record` and session control tools talk to the running daemon.

By default, `blirp mcp` exposes strictly the 5 memory tools (`mem_search`, `mem_session`, `mem_recent`, `mem_brief`, `mem_record`) and rejects calls to any `session_*` tool.

Passing `--control` (or setting `BLIRP_MCP_CONTROL=1`) opts into 6 session control tools for external coordinators and IDEs:

- `session_list`: list sessions (optionally by project or including children).
- `session_new`: launch a new session.
- `session_prompt`: send a prompt and return `baseline_seq` for race-free chaining with `session_wait`.
- `session_read`: read the newest transcript events via `?tail=N` (default 50, max 500).
- `session_wait`: wait for `idle`, `waiting`, or `ended` (accepts `after_seq`, timeout clamped to `1..=600` s).
- `session_stop`: stop a running session.

Tool approvals (`session_approve`) are never exposed over MCP; use `blirp sessions approve` or the UI. Both `--control` and `BLIRP_MCP_CONTROL=1` are ignored whenever `BLIRP_SESSION_ID` is present in the environment so agents spawned by blirp cannot inherit control tools. Note that `--control` is a guardrail, not a hard security boundary: any local agent with filesystem access can still read `~/.blirp/runtime.json` directly.

## Exit codes

`0` success; `1` error (message on stderr), `blirp status` with no daemon, `blirp service status` without autostart installed, `blirp doctor` with a failed check, `blirp hooks` with a failed agent, `blirp skills` with a skipped or failed skill, `blirp uninstall` when something could not be removed, a declined confirmation (`blirp uninstall --purge`, `blirp sessions delete|stop`, `blirp projects delete|merge`); `2` invalid arguments; `10` `blirp update --check` with an update available; `124` timeout in `blirp sessions wait` or `blirp sessions prompt --wait`. `blirp hook` always exits 0.
