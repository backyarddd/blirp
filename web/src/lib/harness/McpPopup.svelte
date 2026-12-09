<script lang="ts">
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import CircleAlert from '@lucide/svelte/icons/circle-alert';
  import Plug from '@lucide/svelte/icons/plug';
  import Plus from '@lucide/svelte/icons/plus';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Search from '@lucide/svelte/icons/search';
  import Settings from '@lucide/svelte/icons/settings';
  import ShieldCheck from '@lucide/svelte/icons/shield-check';
  import ShieldOff from '@lucide/svelte/icons/shield-off';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import { SvelteSet } from 'svelte/reactivity';
  import { api, errorMessage } from '../api/client';
  import type {
    Config,
    McpServerConfig,
    McpToolInfo,
    McpTransport,
    Session,
    SessionMcpOverview,
    SessionMcpServer,
  } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { dialogs } from '../dialogs.svelte';
  import { href } from '../router';

  interface Props {
    session: Session;
    compact?: boolean;
    readonly?: boolean;
    onclose: () => void;
    onrefreshoverview?: () => void;
  }

  let { session, compact = false, readonly = false, onclose, onrefreshoverview }: Props = $props();

  let overview = $state.raw<SessionMcpOverview | null>(null);
  let loading = $state(true);
  let loadError: string | null = $state(null);
  let reconnecting = $state(false);
  let saving = $state(false);
  let query = $state('');
  let inputEl: HTMLInputElement | undefined = $state();
  const expanded = new SvelteSet<string>();

  // Inline add global server form state
  let adding = $state(false);
  let mcpName = $state('');
  let mcpTransport: McpTransport = $state('stdio');
  let mcpCommand = $state('');
  let mcpArgs = $state('');
  let mcpUrl = $state('');
  let mcpEnvText = $state('');

  const isLocalMachine = $derived(app.selfId !== null && session.machine_id === app.selfId);
  const canMutateGlobal = $derived(app.admin && isLocalMachine);
  const canReconnect = $derived(app.control && !readonly);

  const sessionId = $derived(session.id);

  $effect(() => {
    inputEl?.focus();
  });

  $effect(() => {
    const sid = sessionId;
    let cancelled = false;
    loading = true;
    loadError = null;
    api.sessions
      .mcp(sid)
      .then((res) => {
        if (cancelled) return;
        overview = res;
      })
      .catch((e: unknown) => {
        if (cancelled) return;
        loadError = errorMessage(e);
      })
      .finally(() => {
        if (!cancelled) loading = false;
      });
    return () => {
      cancelled = true;
    };
  });

  function serverKey(srv: SessionMcpServer): string {
    return `${srv.source}:${srv.name}`;
  }

  function matchingTools(srv: SessionMcpServer, q: string): McpToolInfo[] {
    if (!q) return srv.tools;
    return srv.tools.filter(
      (t) => t.name.toLowerCase().includes(q) || t.description.toLowerCase().includes(q),
    );
  }

  const filteredServers: SessionMcpServer[] = $derived.by(() => {
    const list = overview?.servers ?? [];
    const q = query.trim().toLowerCase();
    if (!q) return list;
    return list.filter(
      (srv) =>
        srv.name.toLowerCase().includes(q) ||
        srv.source.toLowerCase().includes(q) ||
        srv.target.toLowerCase().includes(q) ||
        matchingTools(srv, q).length > 0,
    );
  });

  const totalTools = $derived(
    (overview?.servers ?? []).reduce((acc, s) => acc + (s.connected ? s.tool_count : 0), 0),
  );
  const connectedCount = $derived((overview?.servers ?? []).filter((s) => s.connected).length);
  const hasProjectServers = $derived(
    Boolean(overview?.project_config_path) ||
      (overview?.servers.some((s) => s.source !== 'global') ?? false),
  );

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

  function normalizePath(p: string): string {
    let out = p.trim().replace(/\\/g, '/');
    // Strip trailing slashes except root "/" or Windows drive root "C:/".
    while (out.length > 1 && out.endsWith('/') && !/^[a-zA-Z]:\/$/.test(out)) {
      out = out.slice(0, -1);
    }
    // Case-fold only Windows drive or UNC paths; preserve Unix case sensitivity.
    if (/^[a-zA-Z]:\//.test(out) || out.startsWith('//')) {
      out = out.toLowerCase();
    }
    return out;
  }

  async function reconnect(): Promise<void> {
    if (reconnecting || !canReconnect) return;
    reconnecting = true;
    loadError = null;
    try {
      overview = await api.sessions.reconnectMcp(session.id);
      onrefreshoverview?.();
      app.toast('MCP servers reconnected', 'info');
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not reconnect MCP: ${errorMessage(e)}`);
    } finally {
      reconnecting = false;
    }
  }

  async function patchConfigAndReconnect(
    mutate: (cur: Config) => Config | null,
    successToast: string,
  ): Promise<boolean> {
    if (saving) return false;
    saving = true;
    try {
      const cur = await api.settings.get();
      const next = mutate(cur.config);
      if (!next) return false;
      await api.settings.patch({ config: next, base: cur.config });
      overview = await api.sessions.reconnectMcp(session.id);
      onrefreshoverview?.();
      app.toast(successToast, 'info');
      return true;
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not update MCP config: ${errorMessage(e)}`);
      return false;
    } finally {
      saving = false;
    }
  }

  async function toggleProjectTrust(): Promise<void> {
    if (!overview || !canMutateGlobal) return;
    const currentlyTrusted = overview.project_trusted;
    const cwd = session.cwd;
    const normCwd = normalizePath(cwd);

    if (!currentlyTrusted) {
      await patchConfigAndReconnect(
        (c) => {
          const existing = c.harness.trusted_mcp_projects;
          const already = existing.some((p) => normalizePath(p) === normCwd);
          return {
            ...c,
            harness: {
              ...c.harness,
              trusted_mcp_projects: already ? existing : [...existing, cwd],
            },
          };
        },
        'Trusted project MCP servers',
      );
    } else {
      let matched = false;
      const ok = await patchConfigAndReconnect(
        (c) => {
          const filtered = c.harness.trusted_mcp_projects.filter((p) => {
            const same = normalizePath(p) === normCwd;
            if (same) matched = true;
            return !same;
          });
          if (!matched) {
            app.toast(
              'Project is trusted via a parent or git root path. Manage trusted roots in Settings -> Providers.',
              'info',
            );
            return null;
          }
          return {
            ...c,
            harness: {
              ...c.harness,
              trusted_mcp_projects: filtered,
            },
          };
        },
        'Untrusted project MCP servers',
      );
      if (!ok) return;
    }
  }

  async function toggleGlobalServer(srv: SessionMcpServer): Promise<void> {
    const nextEnabled = !srv.enabled;
    await patchConfigAndReconnect(
      (c) => ({
        ...c,
        mcp: {
          ...c.mcp,
          servers: c.mcp.servers.map((s) => (s.name === srv.name ? { ...s, enabled: nextEnabled } : s)),
        },
      }),
      nextEnabled ? `Enabled MCP server "${srv.name}"` : `Disabled MCP server "${srv.name}"`,
    );
  }

  async function removeGlobalServer(srv: SessionMcpServer): Promise<void> {
    const ok = await dialogs.confirm({
      title: `Remove MCP server "${srv.name}"?`,
      body: 'Global harness sessions will no longer connect to this MCP server.',
      confirm: 'Remove',
      danger: true,
    });
    if (!ok) return;
    await patchConfigAndReconnect(
      (c) => ({
        ...c,
        mcp: {
          ...c.mcp,
          servers: c.mcp.servers.filter((s) => s.name !== srv.name),
        },
      }),
      `Removed MCP server "${srv.name}"`,
    );
  }

  async function submitAddServer(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    const name = mcpName.trim();
    if (!name) {
      app.toast('Server name is required.');
      return;
    }
    if (mcpTransport === 'stdio') {
      if (!mcpCommand.trim()) {
        app.toast('Command is required for stdio MCP servers.');
        return;
      }
    } else if (!mcpUrl.trim()) {
      app.toast('Server URL is required for streamable_http MCP servers.');
      return;
    }
    const entry: McpServerConfig = {
      name,
      enabled: true,
      transport: mcpTransport,
      args:
        mcpTransport === 'stdio'
          ? mcpArgs
              .trim()
              .split(/\s+/)
              .filter(Boolean)
          : [],
      env: parseEnvLines(mcpEnvText),
      ...(mcpTransport === 'stdio' ? { command: mcpCommand.trim() } : { url: mcpUrl.trim() }),
    };

    const ok = await patchConfigAndReconnect((c) => {
      if (c.mcp.servers.some((s) => s.name === name)) {
        app.toast(`An MCP server named "${name}" already exists.`);
        return null;
      }
      return {
        ...c,
        mcp: {
          ...c.mcp,
          servers: [...c.mcp.servers, entry],
        },
      };
    }, `Added MCP server "${name}"`);

    if (ok) {
      mcpName = '';
      mcpCommand = '';
      mcpArgs = '';
      mcpUrl = '';
      mcpEnvText = '';
      adding = false;
    }
  }

  function toggleExpanded(key: string): void {
    if (expanded.has(key)) expanded.delete(key);
    else expanded.add(key);
  }

  function statusBadge(srv: SessionMcpServer): { text: string; tone: 'ok' | 'warn' | 'err' | 'muted' } {
    if (!srv.enabled) return { text: 'disabled', tone: 'muted' };
    if (!srv.trusted) return { text: 'untrusted', tone: 'warn' };
    if (srv.connected) {
      return {
        text: `connected · ${srv.tool_count} ${srv.tool_count === 1 ? 'tool' : 'tools'}`,
        tone: 'ok',
      };
    }
    if (srv.error) return { text: 'error', tone: 'err' };
    return { text: 'disconnected', tone: 'muted' };
  }

  function onKeydown(e: KeyboardEvent): void {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onclose();
    }
  }
</script>

<div class="picker-backdrop" role="presentation" onclick={onclose}></div>
<div
  class="picker card"
  class:compact
  role="dialog"
  aria-label="MCP servers and tools"
  tabindex="-1"
  onkeydown={onKeydown}
>
  <div class="search-row">
    <Search size={14} class="faint" aria-hidden="true" />
    <input
      bind:this={inputEl}
      class="search-input"
      type="text"
      bind:value={query}
      placeholder="Filter MCP servers or tools…"
      aria-label="Filter MCP servers or tools"
      spellcheck="false"
    />
    <button
      type="button"
      class="hdr-btn"
      title={canReconnect ? 'Reconnect MCP servers' : 'Read-only session: cannot reconnect MCP servers'}
      disabled={!canReconnect || reconnecting || saving || loading}
      onclick={() => void reconnect()}
    >
      <RefreshCw size={12} class={reconnecting ? 'spin' : ''} aria-hidden="true" />
      <span>{reconnecting ? 'Reconnecting…' : 'Reconnect'}</span>
    </button>
    {#if canMutateGlobal}
      <button
        type="button"
        class="hdr-btn"
        class:active={adding}
        disabled={saving}
        onclick={() => (adding = !adding)}
      >
        <Plus size={12} aria-hidden="true" />
        <span>{adding ? 'Cancel' : 'Add'}</span>
      </button>
    {/if}
    <kbd>Esc</kbd>
  </div>

  {#if hasProjectServers && overview}
    <div class="trust-bar" class:untrusted={!overview.project_trusted}>
      <div class="trust-info">
        {#if overview.project_trusted}
          <ShieldCheck size={13} class="ok-ic" aria-hidden="true" />
        {:else}
          <ShieldOff size={13} class="warn-ic" aria-hidden="true" />
        {/if}
        <span class="small ellipsis">
          Project MCP
          {#if overview.project_config_path}
            <code class="mono">{overview.project_config_path}</code>
          {/if}
          · {overview.project_trusted ? 'Trusted' : 'Not trusted'}
        </span>
      </div>
      {#if canMutateGlobal}
        <button
          type="button"
          class="btn sm"
          disabled={saving || reconnecting}
          onclick={() => void toggleProjectTrust()}
        >
          {overview.project_trusted ? 'Untrust' : 'Trust project'}
        </button>
      {/if}
    </div>
  {/if}

  <div class="scroll">
    {#if adding && canMutateGlobal}
      <form class="add-form" onsubmit={(e) => void submitAddServer(e)}>
        <div class="grid-2">
          <label class="field m0">
            <span>Server name</span>
            <input
              class="input sm mono"
              bind:value={mcpName}
              placeholder="e.g. github"
              required
              spellcheck="false"
            />
          </label>
          <label class="field m0">
            <span>Transport</span>
            <select class="select sm" bind:value={mcpTransport}>
              <option value="stdio">stdio (local command)</option>
              <option value="streamable_http">streamable_http (remote URL)</option>
            </select>
          </label>
        </div>
        {#if mcpTransport === 'stdio'}
          <div class="grid-2">
            <label class="field m0">
              <span>Command</span>
              <input
                class="input sm mono"
                bind:value={mcpCommand}
                placeholder="npx"
                required
                spellcheck="false"
              />
            </label>
            <label class="field m0">
              <span>Arguments</span>
              <input
                class="input sm mono"
                bind:value={mcpArgs}
                placeholder="-y @modelcontextprotocol/server-github"
                spellcheck="false"
              />
            </label>
          </div>
        {:else}
          <label class="field m0">
            <span>Server URL</span>
            <input
              class="input sm mono"
              type="url"
              bind:value={mcpUrl}
              placeholder="https://mcp.example.com/v1"
              required
              spellcheck="false"
            />
          </label>
        {/if}
        <label class="field m0">
          <span>Environment <span class="faint">(optional, KEY=VALUE per line)</span></span>
          <textarea
            class="textarea mono env-area"
            rows="2"
            bind:value={mcpEnvText}
            placeholder="API_KEY=..."
            spellcheck="false"
          ></textarea>
        </label>
        <div class="row">
          <span class="spacer"></span>
          <button type="button" class="btn sm" onclick={() => (adding = false)}>Cancel</button>
          <button
            type="submit"
            class="btn sm primary"
            disabled={saving ||
              !mcpName.trim() ||
              (mcpTransport === 'stdio' ? !mcpCommand.trim() : !mcpUrl.trim())}
          >
            {saving ? 'Adding…' : 'Add server'}
          </button>
        </div>
      </form>
    {/if}

    {#if loading && !overview}
      <p class="empty muted small">Loading MCP servers…</p>
    {:else if loadError}
      <div class="err-box small">
        <CircleAlert size={13} aria-hidden="true" />
        <span>{loadError}</span>
      </div>
    {:else if filteredServers.length === 0}
      <div class="empty">
        <p class="muted small m0">
          {(overview?.servers.length ?? 0) === 0
            ? 'No MCP servers configured for this session.'
            : 'No MCP servers or tools match your filter.'}
        </p>
        {#if (overview?.servers.length ?? 0) === 0}
          <p class="faint small m0 sub-hint">
            Add a global server here or place <code>.blirp/mcp.json</code> / <code>.mcp.json</code> in the project root.
          </p>
        {/if}
      </div>
    {:else}
      <div class="srv-list">
        {#each filteredServers as srv (serverKey(srv))}
          {@const key = serverKey(srv)}
          {@const st = statusBadge(srv)}
          {@const q = query.trim().toLowerCase()}
          {@const tools = matchingTools(srv, q)}
          {@const isOpen = expanded.has(key) || (q.length > 0 && tools.length > 0)}
          <div class="srv-card">
            <div class="srv-head">
              <button
                type="button"
                class="srv-toggle"
                aria-expanded={isOpen}
                disabled={srv.tools.length === 0}
                onclick={() => toggleExpanded(key)}
              >
                <span class="chev" aria-hidden="true">
                  {#if srv.tools.length > 0}
                    {#if isOpen}<ChevronDown size={13} />{:else}<ChevronRight size={13} />{/if}
                  {:else}
                    <Plug size={12} class="faint" />
                  {/if}
                </span>
                <span class="srv-main">
                  <span class="srv-title-row">
                    <span class="srv-name mono ellipsis">{srv.name}</span>
                    <span class="pill mono">{srv.source}</span>
                    <span class="pill mono">{srv.transport}</span>
                    <span class="status-pill {st.tone} mono num">{st.text}</span>
                  </span>
                  {#if srv.target}
                    <span class="srv-target mono faint ellipsis">{srv.target}</span>
                  {/if}
                </span>
              </button>

              {#if canMutateGlobal && srv.source === 'global'}
                <div class="srv-actions">
                  <button
                    type="button"
                    class="act-btn"
                    disabled={saving || reconnecting}
                    onclick={() => void toggleGlobalServer(srv)}
                  >
                    {srv.enabled ? 'Disable' : 'Enable'}
                  </button>
                  <button
                    type="button"
                    class="icon-btn sm"
                    title="Remove global server"
                    aria-label={`Remove ${srv.name}`}
                    disabled={saving || reconnecting}
                    onclick={() => void removeGlobalServer(srv)}
                  >
                    <Trash2 size={12} />
                  </button>
                </div>
              {/if}
            </div>

            {#if srv.error}
              <div class="srv-error small">
                <CircleAlert size={12} aria-hidden="true" />
                <span>{srv.error}</span>
              </div>
            {/if}

            {#if isOpen && tools.length > 0}
              <div class="tool-list">
                {#each tools as tool (tool.name)}
                  <div class="tool-row">
                    <span class="tool-name mono">{tool.name}</span>
                    {#if tool.description}
                      <span class="tool-desc faint small">{tool.description}</span>
                    {/if}
                  </div>
                {/each}
              </div>
            {/if}
          </div>
        {/each}
      </div>
    {/if}
  </div>

  <footer class="foot">
    <span class="faint small mono num">
      {connectedCount}/{overview?.servers.length ?? 0} connected · {totalTools}
      {totalTools === 1 ? 'tool' : 'tools'}
    </span>
    <a class="cfg-link small" href={href.settings('providers')} onclick={onclose}>
      <Settings size={12} aria-hidden="true" />Settings → Providers
    </a>
  </footer>
</div>

<style>
  .picker-backdrop {
    position: fixed;
    inset: 0;
    z-index: 45;
  }
  .picker {
    position: absolute;
    left: 0;
    bottom: calc(100% + 6px);
    z-index: 46;
    width: min(560px, 100%);
    max-height: min(460px, 65vh);
    display: flex;
    flex-direction: column;
    background: var(--panel);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-lg);
    overflow: hidden;
  }
  .picker.compact {
    max-height: min(260px, 52vh);
  }
  .search-row {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 8px 10px;
    border-bottom: 1px solid var(--border);
    flex: none;
  }
  .picker.compact .search-row {
    padding: 6px 8px;
  }
  .search-input {
    flex: 1;
    border: 0;
    background: transparent;
    font-size: 13px;
    outline: none;
    min-width: 0;
  }
  .hdr-btn {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 24px;
    padding: 0 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
    cursor: pointer;
    white-space: nowrap;
  }
  .hdr-btn:hover:not(:disabled),
  .hdr-btn.active {
    background: var(--selected);
    border-color: var(--border-strong);
    color: var(--text);
  }
  .hdr-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
  .trust-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 6px 10px;
    background: var(--panel-2);
    border-bottom: 1px solid var(--border);
    flex: none;
  }
  .trust-bar.untrusted {
    background: var(--waiting-bg);
  }
  .trust-info {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    flex: 1;
  }
  :global(.ok-ic) {
    color: var(--completed);
    flex: none;
  }
  :global(.warn-ic) {
    color: var(--waiting);
    flex: none;
  }
  .scroll {
    flex: 1;
    overflow: auto;
    padding: 6px;
  }
  .add-form {
    display: grid;
    gap: 8px;
    padding: 10px;
    margin-bottom: 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
  }
  .grid-2 {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px;
  }
  .m0 {
    margin: 0;
  }
  .env-area {
    min-height: 48px;
    font-size: 12px;
  }
  .empty {
    padding: 18px 12px;
    text-align: center;
  }
  .sub-hint {
    margin-top: 4px;
  }
  .err-box {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 8px 10px;
    border-radius: var(--radius-sm);
    background: var(--failed-bg);
    color: var(--failed);
  }
  .srv-list {
    display: grid;
    gap: 6px;
  }
  .srv-card {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel);
    overflow: hidden;
  }
  .srv-head {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 6px 8px;
  }
  .srv-toggle {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: flex-start;
    gap: 6px;
    border: 0;
    background: transparent;
    padding: 0;
    text-align: left;
    cursor: pointer;
  }
  .srv-toggle:disabled {
    cursor: default;
  }
  .chev {
    width: 16px;
    height: 18px;
    display: inline-grid;
    place-items: center;
    color: var(--text-2);
    flex: none;
  }
  .srv-main {
    flex: 1;
    min-width: 0;
    display: grid;
    gap: 2px;
  }
  .srv-title-row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 5px;
  }
  .srv-name {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text);
  }
  .srv-target {
    font-size: 11px;
  }
  .pill {
    font-size: 10.5px;
    padding: 1px 5px;
    border-radius: 999px;
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
  }
  .status-pill {
    font-size: 10.5px;
    font-weight: 600;
    padding: 1px 6px;
    border-radius: 999px;
  }
  .status-pill.ok {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .status-pill.warn {
    background: var(--waiting-bg);
    color: var(--waiting);
  }
  .status-pill.err {
    background: var(--failed-bg);
    color: var(--failed);
  }
  .status-pill.muted {
    background: var(--idle-bg);
    color: var(--text-2);
  }
  .srv-actions {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    flex: none;
  }
  .act-btn {
    height: 22px;
    padding: 0 7px;
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 11px;
    font-weight: 500;
    cursor: pointer;
  }
  .act-btn:hover:not(:disabled) {
    background: var(--selected);
    color: var(--text);
  }
  .act-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
  .srv-error {
    display: flex;
    align-items: flex-start;
    gap: 6px;
    padding: 6px 10px;
    border-top: 1px solid var(--border);
    background: var(--failed-bg);
    color: var(--failed);
    word-break: break-word;
  }
  .tool-list {
    border-top: 1px solid var(--border);
    background: var(--panel-2);
    padding: 4px 8px;
    display: grid;
    gap: 4px;
  }
  .tool-row {
    display: grid;
    gap: 1px;
    padding: 3px 4px;
    border-radius: var(--radius-xs);
  }
  .tool-name {
    font-size: 11.5px;
    font-weight: 600;
    color: var(--text);
  }
  .tool-desc {
    font-size: 11px;
    line-height: 1.35;
  }
  .foot {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 7px 10px;
    border-top: 1px solid var(--border);
    background: var(--panel-2);
    flex: none;
  }
  .cfg-link {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    color: var(--link);
    text-decoration: none;
    font-weight: 500;
  }
  .cfg-link:hover {
    text-decoration: underline;
  }
  :global(.spin) {
    animation: mcp-spin 0.9s linear infinite;
  }
  @keyframes mcp-spin {
    to {
      transform: rotate(360deg);
    }
  }
</style>
