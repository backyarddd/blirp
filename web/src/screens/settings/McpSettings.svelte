<script lang="ts">
  import Pencil from '@lucide/svelte/icons/pencil';
  import Plug from '@lucide/svelte/icons/plug';
  import Plus from '@lucide/svelte/icons/plus';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import { api, errorMessage } from '../../lib/api/client';
  import type { Config, McpServerConfig, McpServerStatus, McpTransport, SettingsView } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { dialogs } from '../../lib/dialogs.svelte';

  let { settings, onsaved }: { settings: SettingsView; onsaved: (s: SettingsView) => void } = $props();

  let saving = $state(false);
  let statuses: McpServerStatus[] = $state.raw([]);
  let refreshing = $state(false);

  let formOpen = $state(false);
  let editingName: string | null = $state(null);
  let nameInput = $state('');
  let transport: McpTransport = $state('stdio');
  let commandInput = $state('');
  let argsInput = $state('');
  let urlInput = $state('');
  let envInput = $state('');

  async function refreshStatuses(force = false): Promise<void> {
    refreshing = true;
    try {
      const ov = await api.providers.list(force);
      statuses = ov.mcp_servers;
    } catch {
      // Status badges are best-effort
    } finally {
      refreshing = false;
    }
  }

  $effect(() => {
    void refreshStatuses(false);
  });

  function statusFor(name: string): McpServerStatus | undefined {
    return statuses.find((s) => s.name === name);
  }

  async function saveConfig(mutate: (c: Config) => Config, msg = 'Saved'): Promise<boolean> {
    saving = true;
    try {
      const next = mutate(settings.config);
      const updated = await api.settings.patch({ config: next, base: settings.config });
      onsaved(updated);
      app.toast(msg, 'info');
      void refreshStatuses(true);
      return true;
    } catch (e) {
      app.noteForbidden(e);
      app.toast(errorMessage(e));
      return false;
    } finally {
      saving = false;
    }
  }

  function parseEnvLines(text: string): Record<string, string> {
    const env: Record<string, string> = {};
    for (const rawLine of text.split('\n')) {
      const line = rawLine.trim();
      if (!line || line.startsWith('#')) continue;
      const eq = line.indexOf('=');
      if (eq <= 0) continue;
      const k = line.slice(0, eq).trim();
      const v = line.slice(eq + 1).trim();
      if (k) env[k] = v;
    }
    return env;
  }

  function formatEnvLines(env: Record<string, string>): string {
    return Object.entries(env)
      .map(([k, v]) => `${k}=${v}`)
      .join('\n');
  }

  function openAdd(): void {
    editingName = null;
    nameInput = '';
    transport = 'stdio';
    commandInput = '';
    argsInput = '';
    urlInput = '';
    envInput = '';
    formOpen = true;
  }

  function openEdit(s: McpServerConfig): void {
    editingName = s.name;
    nameInput = s.name;
    transport = s.transport;
    commandInput = s.command ?? '';
    argsInput = s.args.join(' ');
    urlInput = s.url ?? '';
    envInput = formatEnvLines(s.env);
    formOpen = true;
  }

  function closeForm(): void {
    formOpen = false;
    editingName = null;
  }

  async function submitServer(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!app.admin || saving) return;
    const name = nameInput.trim();
    if (!name) return;
    if (transport === 'stdio' && !commandInput.trim()) {
      app.toast('Command is required for stdio MCP servers.');
      return;
    }
    if (transport === 'streamable_http' && !urlInput.trim()) {
      app.toast('URL is required for Streamable HTTP MCP servers.');
      return;
    }
    const duplicate = settings.config.mcp.servers.some(
      (s) => s.name === name && s.name !== editingName,
    );
    if (duplicate) {
      app.toast(`An MCP server named "${name}" already exists.`);
      return;
    }

    const existing = editingName ? settings.config.mcp.servers.find((s) => s.name === editingName) : undefined;
    const entry: McpServerConfig = {
      name,
      enabled: existing?.enabled ?? true,
      transport,
      args:
        transport === 'stdio'
          ? argsInput
              .trim()
              .split(/\s+/)
              .filter(Boolean)
          : [],
      env: parseEnvLines(envInput),
      ...(transport === 'stdio' ? { command: commandInput.trim() } : { url: urlInput.trim() }),
    };

    const prevName = editingName;
    const ok = await saveConfig(
      (c) => ({
        ...c,
        mcp: {
          ...c.mcp,
          servers:
            prevName === null
              ? [...c.mcp.servers, entry]
              : c.mcp.servers.map((s) => (s.name === prevName ? entry : s)),
        },
      }),
      prevName === null ? `Added MCP server "${name}"` : `Updated MCP server "${name}"`,
    );
    if (ok) closeForm();
  }

  async function toggleServer(name: string, enabled: boolean): Promise<void> {
    if (!app.admin || saving) return;
    await saveConfig(
      (c) => ({
        ...c,
        mcp: {
          ...c.mcp,
          servers: c.mcp.servers.map((s) => (s.name === name ? { ...s, enabled } : s)),
        },
      }),
      enabled ? `Enabled MCP server "${name}"` : `Disabled MCP server "${name}"`,
    );
  }

  async function removeServer(name: string): Promise<void> {
    if (!app.admin || saving) return;
    const ok = await dialogs.confirm({
      title: `Remove MCP server "${name}"?`,
      body: 'New harness sessions will no longer connect to this MCP server.',
      confirm: 'Remove',
      danger: true,
    });
    if (!ok) return;
    const saved = await saveConfig(
      (c) => ({
        ...c,
        mcp: { ...c.mcp, servers: c.mcp.servers.filter((s) => s.name !== name) },
      }),
      `Removed MCP server "${name}"`,
    );
    if (saved && editingName === name) closeForm();
  }
</script>

<section class="card panel-pad" aria-labelledby="mcp-servers-h">
  <div class="card-head">
    <div>
      <div class="row wrap">
        <Plug size={15} class="faint" aria-hidden="true" />
        <h2 class="h" id="mcp-servers-h">MCP Servers</h2>
        <span class="badge mono num">{settings.config.mcp.servers.length}</span>
      </div>
      <p class="hint sub-gap">
        Global Model Context Protocol servers connected to native harness sessions (<code>config.toml</code>).
      </p>
    </div>
    <div class="row">
      <button type="button" class="btn sm" disabled={refreshing} onclick={() => void refreshStatuses(true)}>
        <RefreshCw size={12} aria-hidden="true" />{refreshing ? 'Checking…' : 'Refresh'}
      </button>
      {#if app.admin && !formOpen}
        <button type="button" class="btn sm primary" onclick={openAdd}>
          <Plus size={13} aria-hidden="true" />Add server
        </button>
      {/if}
    </div>
  </div>

  {#if !app.admin}
    <p class="hint top m0">MCP server configuration can only be edited from this machine's desktop app or CLI.</p>
  {/if}

  {#if settings.config.mcp.servers.length === 0 && !formOpen}
    <p class="muted small top m0">
      No global MCP servers configured yet. Add a <code>stdio</code> command or a <code>streamable_http</code> endpoint.
    </p>
  {:else if settings.config.mcp.servers.length > 0}
    <ul class="list top">
      {#each settings.config.mcp.servers as srv (srv.name)}
        {@const st = statusFor(srv.name)}
        {@const envCount = Object.keys(srv.env).length}
        <li class="srv-row" class:disabled-row={!srv.enabled}>
          <div class="srv-main">
            <div class="row wrap">
              <label class="check m0">
                <input
                  type="checkbox"
                  aria-label="Enable MCP server {srv.name}"
                  disabled={!app.admin || saving}
                  checked={srv.enabled}
                  onchange={(e) => void toggleServer(srv.name, e.currentTarget.checked)}
                />
                <strong>{srv.name}</strong>
              </label>
              <span class="badge mono">{srv.transport}</span>
              {#if envCount > 0}
                <span class="badge">{envCount} env</span>
              {/if}
              {#if st?.connected}
                <span class="badge ok">connected · {st.tool_count} tool{st.tool_count === 1 ? '' : 's'}</span>
              {:else if st?.error}
                <span class="badge bad" title={st.error}>error</span>
              {/if}
            </div>
            <code class="target-line mono">
              {#if srv.transport === 'stdio'}
                {srv.command ?? ''}{srv.args.length > 0 ? ` ${srv.args.join(' ')}` : ''}
              {:else}
                {srv.url ?? ''}
              {/if}
            </code>
            {#if st?.error}
              <p class="hint err m0">{st.error}</p>
            {/if}
          </div>

          {#if app.admin}
            <div class="row">
              <button type="button" class="btn sm" disabled={saving} onclick={() => openEdit(srv)}>
                <Pencil size={12} aria-hidden="true" />Edit
              </button>
              <button
                type="button"
                class="btn sm danger"
                aria-label="Remove MCP server {srv.name}"
                disabled={saving}
                onclick={() => void removeServer(srv.name)}
              >
                <Trash2 size={12} aria-hidden="true" />Remove
              </button>
            </div>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}

  {#if formOpen && app.admin}
    <form class="sub-form top" onsubmit={submitServer}>
      <div class="sub-form-title">{editingName === null ? 'Add MCP server' : `Edit MCP server "${editingName}"`}</div>
      <div class="grid-2">
        <label class="field" for="mcp-name">
          <span>Server name</span>
          <input
            id="mcp-name"
            class="input mono"
            type="text"
            required
            placeholder="e.g. filesystem"
            bind:value={nameInput}
            spellcheck="false"
          />
        </label>

        <div class="field">
          <span>Transport</span>
          <div class="pills" role="radiogroup" aria-label="MCP transport">
            <button
              type="button"
              class="pill"
              role="radio"
              aria-checked={transport === 'stdio'}
              class:active={transport === 'stdio'}
              onclick={() => (transport = 'stdio')}
            >
              stdio
            </button>
            <button
              type="button"
              class="pill"
              role="radio"
              aria-checked={transport === 'streamable_http'}
              class:active={transport === 'streamable_http'}
              onclick={() => (transport = 'streamable_http')}
            >
              streamable_http
            </button>
          </div>
        </div>
      </div>

      {#if transport === 'stdio'}
        <div class="grid-2">
          <label class="field" for="mcp-cmd">
            <span>Command</span>
            <input
              id="mcp-cmd"
              class="input mono"
              type="text"
              required
              placeholder="e.g. npx"
              bind:value={commandInput}
              spellcheck="false"
            />
          </label>
          <label class="field" for="mcp-args">
            <span>Arguments (space or newline separated)</span>
            <input
              id="mcp-args"
              class="input mono"
              type="text"
              placeholder="-y @modelcontextprotocol/server-filesystem ."
              bind:value={argsInput}
              spellcheck="false"
            />
          </label>
        </div>
      {:else}
        <label class="field" for="mcp-url">
          <span>Endpoint URL</span>
          <input
            id="mcp-url"
            class="input mono"
            type="url"
            required
            placeholder="https://mcp.example.com/sse"
            bind:value={urlInput}
            spellcheck="false"
          />
        </label>
      {/if}

      <label class="field" for="mcp-env">
        <span>{transport === 'stdio' ? 'Environment variables (KEY=VALUE, one per line)' : 'Headers / Environment (KEY=VALUE, one per line)'}</span>
        <textarea
          id="mcp-env"
          class="textarea mono"
          rows={3}
          placeholder="API_KEY=your-token"
          bind:value={envInput}
          spellcheck="false"
        ></textarea>
      </label>

      <div class="row wrap">
        <span class="spacer"></span>
        <button type="button" class="btn sm" onclick={closeForm}>Cancel</button>
        <button
          type="submit"
          class="btn sm primary"
          disabled={saving || !nameInput.trim() || (transport === 'stdio' ? !commandInput.trim() : !urlInput.trim())}
        >
          {saving ? 'Saving…' : editingName === null ? 'Add server' : 'Save changes'}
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
  .top {
    margin-top: 12px;
  }
  .m0 {
    margin: 0;
  }
  .srv-row {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 10px;
    padding: 11px 0;
    flex-wrap: wrap;
  }
  .disabled-row {
    opacity: 0.6;
  }
  .srv-main {
    display: grid;
    gap: 5px;
    min-width: 0;
    flex: 1 1 260px;
  }
  .target-line {
    font-size: 12.5px;
    color: var(--text-2);
    background: var(--panel-2);
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    padding: 4px 8px;
    overflow-wrap: anywhere;
  }
  .badge.ok {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .badge.bad {
    background: var(--failed-bg);
    color: var(--danger);
  }
  .sub-form {
    padding: 12px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border-strong);
    background: var(--panel-2);
    display: grid;
    gap: 4px;
  }
  .sub-form-title {
    font-size: 13px;
    font-weight: 600;
    margin-bottom: 8px;
  }
  .grid-2 {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 0 12px;
  }
  .err {
    color: var(--danger);
  }
  @media (max-width: 600px) {
    .grid-2 {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
