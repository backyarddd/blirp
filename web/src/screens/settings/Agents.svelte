<script lang="ts">
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import Plus from '@lucide/svelte/icons/plus';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import { api } from '../../lib/api/client';
  import type { AgentInfo, AgentToken, Config, CustomAgent, InjectMode, IntegrationState, SettingsView } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { dialogs } from '../../lib/dialogs.svelte';
  import { href } from '../../lib/router';
  import { agentLabel } from '../../lib/status';
  import Modal from '../../lib/components/Modal.svelte';

  let { settings, onsaved }: { settings: SettingsView; onsaved: (s: SettingsView) => void } = $props();

  let refreshing = $state(false);
  let busyAgent: string | null = $state(null);
  let confirming: AgentInfo | null = $state.raw(null);
  /** claude login token being pasted; never shown back (the daemon never returns it). */
  let tokenInput = $state('');
  let savingToken = $state(false);

  $effect(() => {
    void refresh();
  });

  async function refresh(): Promise<void> {
    refreshing = true;
    await app.refreshAgents();
    refreshing = false;
  }

  // User config files each agent's global integration edits (ARCHITECTURE §9).
  const FILES: Record<string, string[]> = {
    claude: ['~/.claude/settings.json (hooks)', '~/.claude.json (MCP server)'],
    codex: ['~/.codex/hooks.json (hooks)', '~/.codex/config.toml (MCP server)'],
    gemini: ['~/.gemini/settings.json (hooks and MCP server)'],
    cursor: ['~/.cursor/hooks.json (hooks)', '~/.cursor/mcp.json (MCP server)'],
    opencode: ['~/.config/opencode/opencode.json (MCP server)'],
  };

  const STATE: Record<IntegrationState, string> = {
    installed: 'installed',
    not_installed: 'not installed',
    unsupported: 'not supported',
  };
  const INJECT: Record<InjectMode, string> = {
    hook: 'session-start hook',
    instructions: 'system instructions',
    flag: 'command-line flag',
    none: 'none (BLIRP_MEMORY_FILE only)',
  };

  const sortedAgents = $derived([
    ...app.agents.filter((a) => a.installed),
    ...app.agents.filter((a) => !a.installed),
  ]);

  const supported = (a: AgentInfo): boolean =>
    a.integration.global_hooks !== 'unsupported' || a.integration.mcp !== 'unsupported';
  const anyIs = (a: AgentInfo, st: IntegrationState): boolean =>
    a.integration.global_hooks === st || a.integration.mcp === st;
  const nameOf = (a: AgentInfo): string => a.display_name || agentLabel(a.id);

  async function run(a: AgentInfo, install: boolean): Promise<void> {
    confirming = null;
    busyAgent = a.id;
    const updated = await app.act(
      () => (install ? api.agents.installHooks(a.id) : api.agents.uninstallHooks(a.id)),
      install ? `Global integration installed for ${nameOf(a)}` : `Global integration removed from ${nameOf(a)}`,
    );
    busyAgent = null;
    if (updated) replaceAgent(updated);
  }

  const replaceAgent = (updated: AgentInfo): void => {
    app.agents = app.agents.map((x) => (x.id === updated.id ? updated : x));
  };

  function loginText(a: AgentInfo): string {
    if (!a.auth) return 'unknown';
    return a.auth.logged_in ? `logged in${a.auth.method ? ` (${a.auth.method})` : ''}` : 'not logged in';
  }

  function tokenText(t: AgentToken): string {
    if (t.env) return 'CLAUDE_CODE_OAUTH_TOKEN from the daemon environment';
    return t.stored ? 'stored' : 'none';
  }

  async function saveToken(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    const token = tokenInput.trim();
    if (token === '') return;
    savingToken = true;
    const updated = await app.act(() => api.agents.setToken('claude', token), 'Claude login token saved');
    savingToken = false;
    if (updated) {
      tokenInput = '';
      replaceAgent(updated);
    }
  }

  async function clearToken(): Promise<void> {
    const ok = await dialogs.confirm({
      title: 'Remove Claude login token?',
      body: 'New claude sessions on this machine will use its normal login again.',
      confirm: 'Remove token',
      danger: true,
    });
    if (!ok) return;
    savingToken = true;
    const updated = await app.act(() => api.agents.clearToken('claude'), 'Claude login token removed');
    savingToken = false;
    if (updated) replaceAgent(updated);
  }

  async function uninstall(a: AgentInfo): Promise<void> {
    const ok = await dialogs.confirm({
      title: `Uninstall ${nameOf(a)} integration?`,
      body: `Remove blirp's hooks and MCP server from ${nameOf(a)}'s user config? Other entries are left alone.`,
      confirm: 'Uninstall',
      danger: true,
    });
    if (ok) void run(a, false);
  }

  let savingDefaults = $state(false);
  // Sent with its base, so only this change is applied (§11).
  async function saveConfig(change: (c: Config) => Config, msg = 'Saved'): Promise<boolean> {
    savingDefaults = true;
    const s = await app.saveSettings({ config: change(settings.config), base: settings.config }, msg);
    savingDefaults = false;
    if (s) {
      onsaved(s);
      return true;
    }
    return false;
  }

  // Custom CLI Agents form state
  let customName = $state('');
  let customCommand = $state('');
  let customArgs = $state('');

  async function addCustomAgent(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!app.admin || savingDefaults) return;
    const name = customName.trim();
    const command = customCommand.trim();
    if (!name || !command) return;
    if (settings.config.agents.custom.some((a) => a.name === name)) {
      app.toast(`A custom agent named "${name}" already exists.`);
      return;
    }
    const entry: CustomAgent = {
      name,
      command,
      args: customArgs
        .trim()
        .split(/\s+/)
        .filter(Boolean),
    };
    const ok = await saveConfig(
      (c) => ({ ...c, agents: { ...c.agents, custom: [...c.agents.custom, entry] } }),
      `Added custom agent "${name}"`,
    );
    if (ok) {
      customName = '';
      customCommand = '';
      customArgs = '';
      void app.refreshAgents();
    }
  }

  async function removeCustomAgent(name: string): Promise<void> {
    if (!app.admin || savingDefaults) return;
    const ok = await saveConfig(
      (c) => ({
        ...c,
        agents: {
          ...c.agents,
          custom: c.agents.custom.filter((a) => a.name !== name),
        },
      }),
      `Removed custom agent "${name}"`,
    );
    if (ok) void app.refreshAgents();
  }
</script>

<section class="card panel-pad">
  <div class="card-head">
    <div>
      <h2 class="h">Detected agents</h2>
      <p class="hint sub-gap">Optional global hooks &amp; MCP integrations for CLI sessions started outside blirp.</p>
    </div>
    <button type="button" class="btn sm" onclick={refresh} disabled={refreshing}>
      <RefreshCw size={13} aria-hidden="true" />{refreshing ? 'Detecting…' : 'Re-detect'}
    </button>
  </div>

  {#if !app.admin}
    <p class="small muted readonly-note">Global integration can only be changed from this machine's own desktop app or CLI.</p>
  {/if}

  {#if app.agentsError}
    <p class="err small" role="alert">{app.agentsError}</p>
  {:else if sortedAgents.length === 0}
    <p class="muted small top-sm">{refreshing ? 'Detecting agents…' : 'No agents detected on PATH.'}</p>
  {:else}
    <ul class="list top-sm">
      {#each sortedAgents as a (a.id)}
        <li class="agent" class:missing={!a.installed} data-agent={a.id}>
          <div class="agent-head">
            <div class="row wrap head-main">
              <strong>{nameOf(a)}</strong>
              {#if a.installed}
                <span class="badge ok">installed{a.version ? ` · ${a.version}` : ''}</span>
              {:else}
                <span class="badge">not found</span>
              {/if}
              {#if !a.builtin}<span class="badge">custom</span>{/if}
              {#if a.path}
                <span class="path-pill mono ellipsis" title={a.path}>{a.path}</span>
              {/if}
            </div>
            <span class="spacer"></span>
            {#if app.admin && supported(a)}
              <div class="acts">
                {#if anyIs(a, 'not_installed')}
                  <button type="button" class="btn sm primary" disabled={busyAgent === a.id} onclick={() => (confirming = a)}>
                    {anyIs(a, 'installed') ? 'Complete install' : 'Install'}
                  </button>
                {/if}
                {#if anyIs(a, 'installed')}
                  <button type="button" class="btn sm" disabled={busyAgent === a.id} onclick={() => uninstall(a)}>Uninstall</button>
                {/if}
              </div>
            {/if}
          </div>

          <div class="meta-strip">
            <span class="meta-item">
              <span class="meta-k">Hooks</span>
              <span class="meta-v {a.integration.global_hooks}" data-testid="hooks-state">{STATE[a.integration.global_hooks]}</span>
            </span>
            <span class="meta-item">
              <span class="meta-k">MCP</span>
              <span class="meta-v {a.integration.mcp}" data-testid="mcp-state">{STATE[a.integration.mcp]}</span>
            </span>
            <span class="meta-item">
              <span class="meta-k">Memory</span>
              <span class="meta-v">{INJECT[a.integration.inject]}</span>
            </span>
            {#if a.token}
              <span class="meta-item">
                <span class="meta-k">Login</span>
                <span class="meta-v" data-testid="login-state">{loginText(a)}</span>
              </span>
              <span class="meta-item">
                <span class="meta-k">Token</span>
                <span class="meta-v" data-testid="token-state">{tokenText(a.token)}</span>
              </span>
            {/if}
          </div>

          {#if a.integration.detail}
            <p class="small muted m0">{a.integration.detail}</p>
          {/if}

          {#if a.token}
            <div class="token-box">
              <p class="hint m0">
                Headless/SSH login token: run <code>claude setup-token</code> and paste below (local only, never synced).
              </p>
              {#if app.admin}
                <form class="token-form" onsubmit={saveToken}>
                  <input
                    class="input mono grow"
                    type="password"
                    aria-label="Claude login token"
                    placeholder={a.token.stored ? 'Paste a new token to replace the stored one' : 'Token from claude setup-token'}
                    bind:value={tokenInput}
                    autocomplete="off"
                    spellcheck="false"
                  />
                  <button type="submit" class="btn sm primary" disabled={savingToken || tokenInput.trim() === ''}>Save token</button>
                  {#if a.token.stored}
                    <button type="button" class="btn sm" disabled={savingToken} onclick={clearToken}>Remove token</button>
                  {/if}
                </form>
              {/if}
            </div>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
</section>

<Modal open={confirming !== null} title="Install global integration" onclose={() => (confirming = null)}>
  {#if confirming}
    <p>
      This edits {nameOf(confirming)}'s user configuration on this machine, so sessions started outside blirp report to blirp and
      receive its memory:
    </p>
    <ul class="files">
      {#each FILES[confirming.id] ?? ["the agent's user config"] as f (f)}<li class="mono small">{f}</li>{/each}
    </ul>
    <p class="small muted">
      Existing entries are kept and each file is backed up once to <code>&lt;file&gt;.blirp-backup</code>. Files with comments or
      invalid syntax are never rewritten. Uninstall removes exactly the added entries.
    </p>
  {/if}
  {#snippet footer()}
    <button type="button" class="btn" onclick={() => (confirming = null)}>Cancel</button>
    <button type="button" class="btn primary" onclick={() => confirming && run(confirming, true)}>Install</button>
  {/snippet}
</Modal>

<section class="card panel-pad">
  <h2 class="h">Session &amp; Terminal Defaults</h2>
  <div class="defaults-grid">
    <label class="field m0">
      <span>Default agent for new sessions</span>
      <select
        class="select"
        disabled={!app.admin || savingDefaults}
        value={settings.config.agents.default}
        onchange={async (e) => {
          const el = e.currentTarget;
          const value = el.value;
          if (!(await saveConfig((c) => ({ ...c, agents: { ...c.agents, default: value } })))) {
            el.value = settings.config.agents.default;
          }
        }}
      >
        {#each app.agents.filter((a) => a.installed || a.id === settings.config.agents.default) as a (a.id)}
          <option value={a.id}>{nameOf(a)}</option>
        {/each}
      </select>
    </label>

    <div class="wt-wrap">
      <label class="check">
        <input
          type="checkbox"
          disabled={!app.admin || savingDefaults}
          checked={settings.config.sessions.worktree_default}
          onchange={async (e) => {
            const el = e.currentTarget;
            const on = el.checked;
            if (!(await saveConfig((c) => ({ ...c, sessions: { ...c.sessions, worktree_default: on } })))) {
              el.checked = settings.config.sessions.worktree_default;
            }
          }}
        />
        <span>Start sessions in git projects in a new worktree by default</span>
      </label>
    </div>
  </div>

  <div class="wt-foot">
    <GitBranch size={13} class="faint" aria-hidden="true" />
    <span class="small muted">
      <a href={href.worktrees()} class="wt-link">Session worktrees on this machine</a>: inspect changes, prune, or remove them.
    </span>
  </div>
</section>

<section class="card panel-pad" aria-labelledby="custom-agents-h">
  <div class="card-head">
    <div>
      <h2 class="h" id="custom-agents-h">Custom CLI Agents</h2>
      <p class="hint sub-gap">Register additional terminal commands as launchable agents (<code>custom:&lt;name&gt;</code>).</p>
    </div>
    <span class="badge mono num">{settings.config.agents.custom.length}</span>
  </div>

  {#if settings.config.agents.custom.length === 0}
    <p class="muted small top-sm m0">No custom CLI agents configured yet.</p>
  {:else}
    <ul class="list top-sm">
      {#each settings.config.agents.custom as ca (ca.name)}
        <li class="custom-row">
          <div class="custom-main">
            <div class="row wrap">
              <strong>{ca.name}</strong>
              <span class="badge mono">custom:{ca.name}</span>
            </div>
            <code class="cmd-pill mono">{ca.command}{ca.args.length > 0 ? ` ${ca.args.join(' ')}` : ''}</code>
          </div>
          {#if app.admin}
            <button
              type="button"
              class="btn sm danger"
              aria-label="Remove custom agent {ca.name}"
              disabled={savingDefaults}
              onclick={() => void removeCustomAgent(ca.name)}
            >
              <Trash2 size={12} aria-hidden="true" />Remove
            </button>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}

  {#if app.admin}
    <form class="custom-form" onsubmit={addCustomAgent}>
      <div class="custom-grid">
        <label class="field m0" for="custom-agent-name">
          <span>Name</span>
          <input
            id="custom-agent-name"
            class="input"
            type="text"
            required
            placeholder="e.g. aider"
            disabled={savingDefaults}
            bind:value={customName}
            spellcheck="false"
          />
        </label>
        <label class="field m0" for="custom-agent-cmd">
          <span>Command</span>
          <input
            id="custom-agent-cmd"
            class="input mono"
            type="text"
            required
            placeholder="e.g. aider"
            disabled={savingDefaults}
            bind:value={customCommand}
            spellcheck="false"
          />
        </label>
        <label class="field m0" for="custom-agent-args">
          <span>Arguments (space-separated)</span>
          <input
            id="custom-agent-args"
            class="input mono"
            type="text"
            placeholder="e.g. --model sonnet --watch"
            disabled={savingDefaults}
            bind:value={customArgs}
            spellcheck="false"
          />
        </label>
      </div>
      <div class="custom-actions">
        <button
          type="submit"
          class="btn sm primary"
          disabled={savingDefaults || !customName.trim() || !customCommand.trim()}
        >
          <Plus size={12} aria-hidden="true" />Add custom agent
        </button>
      </div>
    </form>
  {/if}
</section>

<style>
  .card-head {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }
  .h {
    font-size: 15px;
    margin: 0;
  }
  .sub-gap {
    margin: 2px 0 0;
  }
  .top-sm {
    margin-top: 10px;
  }
  .m0 {
    margin: 0;
  }
  .readonly-note {
    margin: 10px 0 0;
  }
  .agent {
    display: grid;
    gap: 7px;
    padding: 12px 0;
    min-width: 0;
  }
  .agent.missing {
    opacity: 0.78;
    padding: 9px 0;
  }
  .agent-head {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    min-width: 0;
  }
  .head-main {
    min-width: 0;
  }
  .path-pill {
    font-size: 11px;
    padding: 1px 7px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-3);
    max-width: 240px;
  }
  .acts {
    display: flex;
    gap: 6px;
    flex-wrap: wrap;
    justify-content: flex-end;
    flex-shrink: 0;
  }
  .meta-strip {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    min-width: 0;
  }
  .meta-item {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 2px 8px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--border);
    font-size: 11.5px;
    line-height: 1.4;
    max-width: 100%;
  }
  .meta-k {
    color: var(--text-3);
    font-weight: 500;
  }
  .meta-v {
    color: var(--text-2);
    font-weight: 500;
    overflow-wrap: anywhere;
  }
  .meta-v.installed {
    color: var(--completed);
  }
  .meta-v.unsupported {
    color: var(--text-3);
  }
  .token-box {
    display: grid;
    gap: 7px;
    padding: 9px 11px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    min-width: 0;
  }
  .token-form {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
    min-width: 0;
  }
  .grow {
    flex: 1 1 200px;
    min-width: 0;
  }
  .files {
    margin: 8px 0;
    padding-left: 18px;
  }
  .badge.ok {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .defaults-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 14px;
    align-items: end;
    margin-top: 12px;
  }
  .wt-wrap {
    padding-bottom: 5px;
  }
  .wt-foot {
    display: flex;
    align-items: center;
    gap: 7px;
    margin-top: 14px;
    padding-top: 12px;
    border-top: 1px solid var(--border);
  }
  .wt-link {
    color: var(--link);
    text-decoration: none;
    font-weight: 500;
  }
  .wt-link:hover {
    text-decoration: underline;
  }
  .err {
    color: var(--danger);
  }
  .custom-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 10px 0;
    flex-wrap: wrap;
  }
  .custom-main {
    display: grid;
    gap: 4px;
    min-width: 0;
    flex: 1 1 220px;
  }
  .cmd-pill {
    font-size: 12px;
    color: var(--text-2);
    background: var(--panel-2);
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    padding: 3px 7px;
    overflow-wrap: anywhere;
  }
  .custom-form {
    margin-top: 14px;
    padding-top: 14px;
    border-top: 1px solid var(--border);
    display: grid;
    gap: 10px;
  }
  .custom-grid {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 10px;
  }
  .custom-actions {
    display: flex;
    justify-content: flex-end;
  }
  @media (max-width: 600px) {
    .defaults-grid,
    .custom-grid {
      grid-template-columns: minmax(0, 1fr);
    }
    .path-pill {
      max-width: 100%;
    }
  }
</style>
