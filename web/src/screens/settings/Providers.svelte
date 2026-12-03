<script lang="ts">
  import { untrack } from 'svelte';
  import Check from '@lucide/svelte/icons/check';
  import Copy from '@lucide/svelte/icons/copy';
  import ExternalLink from '@lucide/svelte/icons/external-link';
  import KeyRound from '@lucide/svelte/icons/key-round';
  import Plug from '@lucide/svelte/icons/plug';
  import Plus from '@lucide/svelte/icons/plus';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Shield from '@lucide/svelte/icons/shield';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import { api, errorMessage } from '../../lib/api/client';
  import type {
    Config,
    EffortLevel,
    HarnessConfig,
    McpServerConfig,
    McpTransport,
    PermissionMode,
    ProviderInfo,
    ProvidersOverview,
    SettingsView,
    UsageSummary,
  } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { dialogs } from '../../lib/dialogs.svelte';
  import {
    EFFORT_ORDER,
    PERMISSION_ORDER,
    formatCost,
    formatTokens,
    permissionLabel,
  } from '../../lib/harness/stream.svelte';

  let { settings, onsaved }: { settings: SettingsView; onsaved: (s: SettingsView) => void } = $props();

  let overview = $state.raw<ProvidersOverview | null>(null);
  let usage = $state.raw<UsageSummary | null>(null);
  let loading = $state(true);
  let loadError: string | null = $state(null);

  let savingDefaults = $state(false);
  let busyProvider: string | null = $state(null);
  let oauthBusy = $state(false);

  // Safety, Fallback & Alerts draft state
  let maxSessionUsd = $state(untrack(() => settings.config.harness.max_session_usd));
  let fallbackText = $state(untrack(() => settings.config.harness.fallback_providers.join('\n')));
  let allowRulesText = $state(untrack(() => settings.config.harness.allow_rules.join('\n')));
  let denyRulesText = $state(untrack(() => settings.config.harness.deny_rules.join('\n')));
  let webhookUrl = $state(untrack(() => settings.config.harness.webhook_url ?? ''));
  let savingSafety = $state(false);
  let safetyError: string | null = $state(null);

  function parseCsvOrLines(text: string): string[] {
    return text
      .split(/[\n,]+/)
      .map((s) => s.trim())
      .filter(Boolean);
  }

  function parseLines(text: string): string[] {
    return text
      .split('\n')
      .map((s) => s.trim())
      .filter(Boolean);
  }

  const safetyDirty = $derived.by(() => {
    const h = settings.config.harness;
    return (
      Number(maxSessionUsd) !== h.max_session_usd ||
      parseCsvOrLines(fallbackText).join('\0') !== h.fallback_providers.join('\0') ||
      parseLines(allowRulesText).join('\0') !== h.allow_rules.join('\0') ||
      parseLines(denyRulesText).join('\0') !== h.deny_rules.join('\0') ||
      webhookUrl.trim() !== (h.webhook_url ?? '').trim()
    );
  });

  async function saveSafety(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    safetyError = null;
    const cap = Number(maxSessionUsd);
    if (!Number.isFinite(cap) || cap < 0) {
      safetyError = 'Max session spend must be 0 (unlimited) or a positive dollar amount.';
      return;
    }
    const wh = webhookUrl.trim();
    if (wh && !/^https?:\/\//i.test(wh)) {
      safetyError = 'Webhook URL must start with http:// or https://.';
      return;
    }
    savingSafety = true;
    const ok = await saveConfig((c) => {
      const nextHarness: HarnessConfig = {
        ...c.harness,
        max_session_usd: cap,
        fallback_providers: parseCsvOrLines(fallbackText),
        allow_rules: parseLines(allowRulesText),
        deny_rules: parseLines(denyRulesText),
      };
      if (wh) nextHarness.webhook_url = wh;
      else delete nextHarness.webhook_url;
      return { ...c, harness: nextHarness };
    }, 'Safety, fallback & alert settings saved');
    savingSafety = false;
    if (ok) {
      maxSessionUsd = cap;
      fallbackText = parseCsvOrLines(fallbackText).join('\n');
      allowRulesText = parseLines(allowRulesText).join('\n');
      denyRulesText = parseLines(denyRulesText).join('\n');
      webhookUrl = wh;
    }
  }

  // Per-provider transient input state
  let keyInputs: Record<string, string> = $state({});
  let baseUrlInputs: Record<string, string> = $state({});

  // Add MCP server form state
  let addingMcp = $state(false);
  let mcpName = $state('');
  let mcpTransport: McpTransport = $state('stdio');
  let mcpCommand = $state('');
  let mcpArgs = $state('');
  let mcpUrl = $state('');
  let mcpEnvText = $state('');
  let savingMcp = $state(false);

  async function refresh(): Promise<void> {
    loading = true;
    loadError = null;
    try {
      const [data, usageData] = await Promise.all([
        api.providers.list(),
        api.usage().catch(() => null),
      ]);
      overview = data;
      usage = usageData;
      const nextUrls: Record<string, string> = { ...baseUrlInputs };
      for (const p of data.providers) {
        if (nextUrls[p.id] === undefined) {
          nextUrls[p.id] = p.base_url ?? settings.config.providers[p.id]?.base_url ?? '';
        }
      }
      baseUrlInputs = nextUrls;
    } catch (e) {
      loadError = errorMessage(e);
    } finally {
      loading = false;
    }
  }

  $effect(() => {
    void refresh();
  });

  const apiProviders = $derived((overview?.providers ?? []).filter((p) => p.kind === 'native_api'));
  const subProviders = $derived((overview?.providers ?? []).filter((p) => p.kind !== 'native_api'));
  const allProviders = $derived(overview?.providers ?? []);

  const defaultProviderObj = $derived(
    allProviders.find((p) => p.id === settings.config.harness.default_provider),
  );

  async function saveConfig(change: (c: Config) => Config, msg = 'Saved'): Promise<boolean> {
    savingDefaults = true;
    const updated = await app.saveSettings({ config: change(settings.config), base: settings.config }, msg);
    savingDefaults = false;
    if (updated) {
      onsaved(updated);
      return true;
    }
    return false;
  }

  function replaceProvider(updated: ProviderInfo): void {
    if (!overview) return;
    overview = {
      ...overview,
      providers: overview.providers.map((p) => (p.id === updated.id ? updated : p)),
    };
  }

  async function saveProviderSecret(p: ProviderInfo, e: SubmitEvent): Promise<void> {
    e.preventDefault();
    const apiKey = (keyInputs[p.id] ?? '').trim();
    const baseUrl = (baseUrlInputs[p.id] ?? '').trim();
    if (!apiKey && baseUrl === (p.base_url ?? '')) return;

    busyProvider = p.id;
    try {
      const body: { api_key?: string; base_url?: string } = {};
      if (apiKey) body.api_key = apiKey;
      if (baseUrl !== (p.base_url ?? '')) body.base_url = baseUrl;
      const updated = await app.act(
        () => api.providers.setSecret(p.id, body),
        `${p.display_name} settings saved`,
      );
      if (updated) {
        replaceProvider(updated);
        keyInputs = { ...keyInputs, [p.id]: '' };
        baseUrlInputs = { ...baseUrlInputs, [p.id]: updated.base_url ?? baseUrl };
      }
    } finally {
      busyProvider = null;
    }
  }

  async function removeProviderSecret(p: ProviderInfo): Promise<void> {
    const ok = await dialogs.confirm({
      title: `Remove ${p.display_name} credentials?`,
      body: `Delete the stored API key / OAuth token for ${p.display_name} on this machine? Environment variables (if set) remain unaffected.`,
      confirm: 'Remove',
      danger: true,
    });
    if (!ok) return;
    busyProvider = p.id;
    try {
      const updated = await app.act(
        () => api.providers.clearSecret(p.id),
        `${p.display_name} credentials removed`,
      );
      if (updated) replaceProvider(updated);
    } finally {
      busyProvider = null;
    }
  }

  async function startOpenRouterOAuth(): Promise<void> {
    oauthBusy = true;
    try {
      const res = await api.providers.startOpenRouterOAuth();
      window.open(res.authorize_url, '_blank', 'noopener,noreferrer');
      app.toast('Opened OpenRouter authorization in your browser. Click Refresh once completed.', 'info');
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not start OpenRouter OAuth: ${errorMessage(e)}`);
    } finally {
      oauthBusy = false;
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

  async function addMcpServer(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    const name = mcpName.trim();
    if (!name) return;
    if (settings.config.mcp.servers.some((s) => s.name === name)) {
      app.toast(`An MCP server named "${name}" already exists.`);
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

    savingMcp = true;
    const ok = await saveConfig(
      (c) => ({ ...c, mcp: { ...c.mcp, servers: [...c.mcp.servers, entry] } }),
      `Added MCP server "${name}"`,
    );
    savingMcp = false;
    if (ok) {
      mcpName = '';
      mcpCommand = '';
      mcpArgs = '';
      mcpUrl = '';
      mcpEnvText = '';
      addingMcp = false;
      void refresh();
    }
  }

  async function toggleMcpServer(name: string, enabled: boolean): Promise<void> {
    const ok = await saveConfig(
      (c) => ({
        ...c,
        mcp: {
          ...c.mcp,
          servers: c.mcp.servers.map((s) => (s.name === name ? { ...s, enabled } : s)),
        },
      }),
      enabled ? `Enabled MCP server "${name}"` : `Disabled MCP server "${name}"`,
    );
    if (ok) void refresh();
  }

  async function removeMcpServer(name: string): Promise<void> {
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
    if (saved) void refresh();
  }

  function mcpStatusFor(name: string) {
    return overview?.mcp_servers.find((s) => s.name === name);
  }

  async function setAsDefault(p: ProviderInfo): Promise<void> {
    const firstModel = p.models[0]?.model_id ?? settings.config.harness.default_model;
    await saveConfig(
      (c) => ({
        ...c,
        harness: { ...c.harness, default_provider: p.id, default_model: firstModel },
      }),
      `Default harness set to ${p.display_name}`,
    );
  }

  function cliLoginCommand(providerId: string): string | null {
    if (providerId === 'codex') return 'codex login';
    if (providerId === 'claude_code') return 'claude login';
    if (providerId === 'antigravity') return 'agy acp --login';
    if (providerId === 'copilot') return 'gh auth login';
    if (providerId === 'gemini_cli') return 'gemini';
    return null;
  }

  async function copyCmd(cmd: string): Promise<void> {
    try {
      await navigator.clipboard.writeText(cmd);
      app.toast(`Copied "${cmd}"`, 'info');
    } catch {
      app.toast('Copy failed');
    }
  }
</script>

<div class="stack">
  {#if !app.admin}
    <div class="card panel-pad">
      <p class="small muted m0">
        Provider credentials and harness defaults can only be modified from this machine's desktop app or local UI.
      </p>
    </div>
  {/if}

  {#if usage}
    <section class="card spend-strip" aria-label="Spend and credit summary">
      <div class="spend-cell">
        <span class="faint small">Today</span>
        <strong class="mono num">{formatCost(usage.today_usd)}</strong>
        <span class="faint small mono num">{usage.sessions_today} {usage.sessions_today === 1 ? 'session' : 'sessions'}</span>
      </div>
      <div class="spend-cell">
        <span class="faint small">7-Day</span>
        <strong class="mono num">{formatCost(usage.week_usd)}</strong>
      </div>
      <div class="spend-cell">
        <span class="faint small">All-time</span>
        <strong class="mono num">{formatCost(usage.total_usd)}</strong>
      </div>
      {#if usage.openrouter_remaining_usd !== null}
        <div class="spend-cell or-cell">
          <span class="faint small">OpenRouter credit</span>
          <strong class="mono num or-val">{formatCost(usage.openrouter_remaining_usd)}</strong>
        </div>
      {/if}
    </section>
  {/if}

  <!-- Section 1: Default Harness Model & Behavior -->
  <section class="card panel-pad">
    <div class="row">
      <h2 class="h m0">Default Harness Model &amp; Behavior</h2>
      <span class="spacer"></span>
      <button type="button" class="btn sm" disabled={loading} onclick={() => void refresh()}>
        <RefreshCw size={13} aria-hidden="true" />{loading ? 'Refreshing…' : 'Refresh catalog'}
      </button>
    </div>
    <p class="hint">
      Applied to new Native Harness sessions. Models, effort, and permissions can always be switched mid-session.
    </p>
    {#if loadError}<p class="err small" role="alert">{loadError}</p>{/if}

    <div class="grid-2 top">
      <label class="field">
        <span>Default provider</span>
        <select
          class="select"
          disabled={!app.admin || savingDefaults || allProviders.length === 0}
          value={settings.config.harness.default_provider}
          onchange={async (e) => {
            const el = e.currentTarget;
            const pid = el.value;
            const pObj = allProviders.find((x) => x.id === pid);
            const firstModel = pObj?.models[0]?.model_id ?? settings.config.harness.default_model;
            if (
              !(await saveConfig(
                (c) => ({
                  ...c,
                  harness: { ...c.harness, default_provider: pid, default_model: firstModel },
                }),
                'Default provider saved',
              ))
            ) {
              el.value = settings.config.harness.default_provider;
            }
          }}
        >
          {#if !allProviders.some((p) => p.id === settings.config.harness.default_provider)}
            <option value={settings.config.harness.default_provider}>{settings.config.harness.default_provider}</option>
          {/if}
          {#each allProviders as p (p.id)}
            <option value={p.id}>{p.display_name}{p.configured ? '' : ' (not configured)'}</option>
          {/each}
        </select>
      </label>

      <label class="field">
        <span>Default model</span>
        <select
          class="select"
          disabled={!app.admin || savingDefaults}
          value={settings.config.harness.default_model}
          onchange={async (e) => {
            const el = e.currentTarget;
            const mid = el.value;
            if (
              !(await saveConfig(
                (c) => ({ ...c, harness: { ...c.harness, default_model: mid } }),
                'Default model saved',
              ))
            ) {
              el.value = settings.config.harness.default_model;
            }
          }}
        >
          {#if !(defaultProviderObj?.models ?? []).some((m) => m.model_id === settings.config.harness.default_model)}
            <option value={settings.config.harness.default_model}>{settings.config.harness.default_model}</option>
          {/if}
          {#each defaultProviderObj?.models ?? [] as m (m.model_id)}
            <option value={m.model_id}>
              {m.display_name}{m.context_limit > 0 ? ` (${formatTokens(m.context_limit)})` : ''}
            </option>
          {/each}
        </select>
      </label>

      <label class="field">
        <span>Default reasoning effort</span>
        <select
          class="select"
          disabled={!app.admin || savingDefaults}
          value={settings.config.harness.default_effort}
          onchange={async (e) => {
            const el = e.currentTarget;
            const val = el.value as EffortLevel;
            if (
              !(await saveConfig(
                (c) => ({ ...c, harness: { ...c.harness, default_effort: val } }),
                'Default effort saved',
              ))
            ) {
              el.value = settings.config.harness.default_effort;
            }
          }}
        >
          {#each EFFORT_ORDER as lvl (lvl)}
            <option value={lvl}>{lvl}</option>
          {/each}
        </select>
      </label>

      <label class="field">
        <span>Default permission mode</span>
        <select
          class="select"
          disabled={!app.admin || savingDefaults}
          value={settings.config.harness.default_permission_mode}
          onchange={async (e) => {
            const el = e.currentTarget;
            const val = el.value as PermissionMode;
            if (
              !(await saveConfig(
                (c) => ({ ...c, harness: { ...c.harness, default_permission_mode: val } }),
                'Default permission mode saved',
              ))
            ) {
              el.value = settings.config.harness.default_permission_mode;
            }
          }}
        >
          {#each PERMISSION_ORDER as mode (mode)}
            <option value={mode}>{permissionLabel(mode)}</option>
          {/each}
        </select>
      </label>

      <label class="field">
        <span>Auto-compact threshold ({Math.round(settings.config.harness.auto_compact_threshold * 100)}%)</span>
        <input
          class="input mono num"
          type="number"
          min="50"
          max="98"
          step="1"
          disabled={!app.admin || savingDefaults}
          value={Math.round(settings.config.harness.auto_compact_threshold * 100)}
          onchange={async (e) => {
            const el = e.currentTarget;
            const pct = Math.max(50, Math.min(98, Math.round(Number(el.value) || 85)));
            if (
              !(await saveConfig(
                (c) => ({ ...c, harness: { ...c.harness, auto_compact_threshold: pct / 100 } }),
                'Auto-compact threshold saved',
              ))
            ) {
              el.value = String(Math.round(settings.config.harness.auto_compact_threshold * 100));
            }
          }}
        />
      </label>

      <label class="field">
        <span>Max concurrent subagents</span>
        <input
          class="input mono num"
          type="number"
          min="1"
          max="16"
          step="1"
          disabled={!app.admin || savingDefaults}
          value={settings.config.harness.max_subagents}
          onchange={async (e) => {
            const el = e.currentTarget;
            const n = Math.max(1, Math.min(16, Math.round(Number(el.value) || 4)));
            if (
              !(await saveConfig(
                (c) => ({ ...c, harness: { ...c.harness, max_subagents: n } }),
                'Max subagents saved',
              ))
            ) {
              el.value = String(settings.config.harness.max_subagents);
            }
          }}
        />
      </label>
    </div>

    <div class="toggles">
      <label class="check">
        <input
          type="checkbox"
          disabled={!app.admin || savingDefaults}
          checked={settings.config.harness.verbose_stream}
          onchange={async (e) => {
            const el = e.currentTarget;
            const on = el.checked;
            if (
              !(await saveConfig(
                (c) => ({ ...c, harness: { ...c.harness, verbose_stream: on } }),
                'Stream verbosity saved',
              ))
            ) {
              el.checked = settings.config.harness.verbose_stream;
            }
          }}
        />
        <span>Verbose stream by default (show every read/search call instead of grouping)</span>
      </label>
      <label class="check">
        <input
          type="checkbox"
          disabled={!app.admin || savingDefaults}
          checked={settings.config.harness.refresh_catalog}
          onchange={async (e) => {
            const el = e.currentTarget;
            const on = el.checked;
            if (
              !(await saveConfig(
                (c) => ({ ...c, harness: { ...c.harness, refresh_catalog: on } }),
                'Catalog refresh preference saved',
              ))
            ) {
              el.checked = settings.config.harness.refresh_catalog;
            }
          }}
        />
        <span>Refresh model pricing &amp; context catalog in the background (daily)</span>
      </label>
    </div>
  </section>

  <!-- Section 1b: Safety, Fallback & Alerts -->
  <section class="card panel-pad">
    <div class="row">
      <Shield size={15} class="faint" aria-hidden="true" />
      <h2 class="h m0">Safety, Fallback &amp; Alerts</h2>
    </div>
    <p class="hint">
      Set per-session spend guardrails, provider failover chain, tool permission rules, and webhook notifications for waiting/completed sessions.
    </p>
    <form class="safety-form" onsubmit={(e) => void saveSafety(e)}>
      <div class="grid-2">
        <label class="field">
          <span>Max session spend (USD, 0 = unlimited)</span>
          <input
            class="input mono num"
            type="number"
            min="0"
            step="0.25"
            disabled={!app.admin || savingSafety}
            bind:value={maxSessionUsd}
          />
        </label>
        <label class="field">
          <span>Webhook URL <span class="faint">(Slack / Discord / custom)</span></span>
          <input
            class="input mono"
            type="url"
            spellcheck="false"
            disabled={!app.admin || savingSafety}
            bind:value={webhookUrl}
            placeholder="https://hooks.slack.com/services/..."
          />
        </label>
      </div>

      <label class="field">
        <span>Fallback providers <span class="faint">(comma or newline separated <code>provider/model</code>)</span></span>
        <textarea
          class="textarea mono"
          rows="2"
          spellcheck="false"
          disabled={!app.admin || savingSafety}
          bind:value={fallbackText}
          placeholder="openrouter/anthropic/claude-sonnet-4&#10;deepseek/deepseek-reasoner"
        ></textarea>
      </label>

      <div class="grid-2">
        <label class="field">
          <span>Allow rules <span class="faint">(one glob/pattern per line)</span></span>
          <textarea
            class="textarea mono"
            rows="3"
            spellcheck="false"
            disabled={!app.admin || savingSafety}
            bind:value={allowRulesText}
            placeholder="shell:git status*&#10;shell:pnpm test*"
          ></textarea>
        </label>
        <label class="field">
          <span>Deny rules <span class="faint">(one glob/pattern per line)</span></span>
          <textarea
            class="textarea mono"
            rows="3"
            spellcheck="false"
            disabled={!app.admin || savingSafety}
            bind:value={denyRulesText}
            placeholder="shell:rm -rf /*&#10;shell:git push --force*"
          ></textarea>
        </label>
      </div>

      {#if safetyError}<p class="err small m0" role="alert">{safetyError}</p>{/if}

      {#if app.admin}
        <div class="row">
          <span class="spacer"></span>
          <button type="submit" class="btn sm primary" disabled={savingSafety || !safetyDirty}>
            {savingSafety ? 'Saving…' : 'Save safety & alerts'}
          </button>
        </div>
      {/if}
    </form>
  </section>

  <!-- Section 2: Direct API Providers -->
  <section class="card panel-pad">
    <h2 class="h">Direct API Providers</h2>
    <p class="hint">
      API keys and OAuth tokens are stored locally on this machine in <code>BLIRP_HOME/secrets/providers/</code> and are never synced.
    </p>
    {#if loading && apiProviders.length === 0}
      <p class="muted small">Loading providers…</p>
    {:else if apiProviders.length === 0}
      <p class="muted small">No direct API providers available.</p>
    {:else}
      <ul class="list">
        {#each apiProviders as p (p.id)}
          <li class="prov-item">
            <div class="prov-head">
              <div class="row wrap">
                <strong>{p.display_name}</strong>
                {#if p.configured}
                  <span class="badge ok">Configured · {p.auth_source}</span>
                {:else}
                  <span class="badge">Not configured</span>
                {/if}
                {#if p.auth_hint}
                  <span class="mono small faint">{p.auth_hint}</span>
                {/if}
                <span class="faint small mono">{p.models.length} {p.models.length === 1 ? 'model' : 'models'}</span>
              </div>
              {#if p.supports_oauth && app.admin}
                <button
                  type="button"
                  class="btn sm primary"
                  disabled={oauthBusy}
                  onclick={() => void startOpenRouterOAuth()}
                >
                  <ExternalLink size={12} aria-hidden="true" />
                  {oauthBusy ? 'Starting…' : 'Connect with OpenRouter (OAuth)'}
                </button>
              {/if}
            </div>

            {#if p.detail}<p class="hint m0">{p.detail}</p>{/if}

            {#if app.admin}
              <form class="prov-form" onsubmit={(e) => void saveProviderSecret(p, e)}>
                <input
                  class="input mono grow"
                  type="password"
                  autocomplete="off"
                  spellcheck="false"
                  aria-label="{p.display_name} API key"
                  placeholder={p.configured ? 'Paste a new API key to replace…' : `Enter ${p.display_name} API key…`}
                  value={keyInputs[p.id] ?? ''}
                  oninput={(e) => {
                    keyInputs = { ...keyInputs, [p.id]: e.currentTarget.value };
                  }}
                />
                <input
                  class="input mono base-url"
                  type="url"
                  spellcheck="false"
                  aria-label="{p.display_name} Base URL (optional)"
                  placeholder="Base URL (optional)"
                  value={baseUrlInputs[p.id] ?? ''}
                  oninput={(e) => {
                    baseUrlInputs = { ...baseUrlInputs, [p.id]: e.currentTarget.value };
                  }}
                />
                <button
                  type="submit"
                  class="btn sm primary"
                  disabled={busyProvider === p.id || (!(keyInputs[p.id] ?? '').trim() && (baseUrlInputs[p.id] ?? '').trim() === (p.base_url ?? ''))}
                >
                  <KeyRound size={12} aria-hidden="true" />Save
                </button>
                {#if p.configured && (p.auth_source === 'secret' || p.auth_source === 'oauth')}
                  <button
                    type="button"
                    class="btn sm"
                    disabled={busyProvider === p.id}
                    onclick={() => void removeProviderSecret(p)}
                  >
                    Remove
                  </button>
                {/if}
              </form>
            {/if}

            {#if p.models.length > 0}
              <div class="model-chips">
                {#each p.models.slice(0, 6) as m (m.model_id)}
                  <span class="mchip mono" title="{m.model_id} · {formatTokens(m.context_limit)} ctx">{m.display_name}</span>
                {/each}
                {#if p.models.length > 6}
                  <span class="faint small">+{p.models.length - 6} more</span>
                {/if}
              </div>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
  </section>

  <!-- Section 3: Subscription Runtimes (Headless — Zero PTY) -->
  <section class="card panel-pad">
    <div class="row">
      <h2 class="h m0">Auto-Detected CLIs &amp; Subscriptions (Zero PTY)</h2>
      <span class="spacer"></span>
      <button type="button" class="btn sm" disabled={loading} onclick={() => void refresh()}>
        <RefreshCw size={12} aria-hidden="true" />{loading ? 'Scanning…' : 'Re-scan CLIs'}
      </button>
    </div>
    <p class="hint">
      blirp automatically detects installed CLIs (Codex, Claude Code, OpenCode, GitHub Copilot, Gemini CLI) and connects them straight into the structured Native Harness with zero terminal emulation overhead.
    </p>
    {#if subProviders.length === 0 && !loading}
      <p class="muted small">No subscription runtimes detected.</p>
    {:else}
      <ul class="list">
        {#each subProviders as p (p.id)}
          {@const isDefault = settings.config.harness.default_provider === p.id}
          {@const loginCmd = cliLoginCommand(p.id)}
          <li class="prov-item">
            <div class="prov-head">
              <div class="row wrap">
                <strong>{p.display_name}</strong>
                {#if p.configured}
                  <span class="badge ok">Ready{p.auth_source !== 'none' ? ` · ${p.auth_source}` : ''}</span>
                {:else}
                  <span class="badge">{p.version ? 'Not signed in' : 'Not installed'}</span>
                {/if}
                {#if p.version}
                  <span class="mono small faint">{p.version}</span>
                {/if}
                {#if p.auth_hint}
                  <span class="mono small muted">{p.auth_hint}</span>
                {/if}
              </div>
              <div class="row">
                {#if p.configured && app.admin}
                  {#if isDefault}
                    <span class="badge accent"><Check size={11} aria-hidden="true" /> Default</span>
                  {:else}
                    <button type="button" class="btn sm" disabled={savingDefaults} onclick={() => void setAsDefault(p)}>
                      Use as default
                    </button>
                  {/if}
                {/if}
                {#if ((p.version && !p.configured) || (p.kind === 'acp_runtime' && p.configured)) && loginCmd}
                  <button type="button" class="btn sm" onclick={() => void copyCmd(loginCmd)}>
                    <Copy size={11} aria-hidden="true" />Copy <code>{loginCmd}</code>
                  </button>
                {/if}
                <span class="badge mono">{p.kind === 'acp_runtime' ? 'ACP' : 'Runtime'}</span>
              </div>
            </div>
            {#if p.detail}<p class="small muted m0">{p.detail}</p>{/if}
            {#if p.models.length > 0}
              <div class="model-chips">
                {#each p.models as m (m.model_id)}
                  <span class="mchip mono">{m.display_name}</span>
                {/each}
              </div>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
  </section>

  <!-- Section 4: MCP Servers -->
  <section class="card panel-pad">
    <div class="row">
      <h2 class="h m0">MCP Servers</h2>
      <span class="spacer"></span>
      {#if app.admin}
        <button type="button" class="btn sm" onclick={() => (addingMcp = !addingMcp)}>
          <Plus size={13} aria-hidden="true" />{addingMcp ? 'Cancel' : 'Add MCP server'}
        </button>
      {/if}
    </div>
    <p class="hint">
      Model Context Protocol servers expose extra tools to Native Harness sessions via <code>stdio</code> or <code>streamable_http</code>.
    </p>

    {#if addingMcp && app.admin}
      <form class="mcp-form" onsubmit={(e) => void addMcpServer(e)}>
        <div class="grid-2">
          <label class="field">
            <span>Server name</span>
            <input class="input mono" bind:value={mcpName} placeholder="e.g. linear" required spellcheck="false" />
          </label>
          <label class="field">
            <span>Transport</span>
            <select class="select" bind:value={mcpTransport}>
              <option value="stdio">stdio (local command)</option>
              <option value="streamable_http">streamable_http (remote URL)</option>
            </select>
          </label>
        </div>
        {#if mcpTransport === 'stdio'}
          <div class="grid-2">
            <label class="field">
              <span>Command</span>
              <input class="input mono" bind:value={mcpCommand} placeholder="npx" required spellcheck="false" />
            </label>
            <label class="field">
              <span>Arguments <span class="faint">(space-separated)</span></span>
              <input class="input mono" bind:value={mcpArgs} placeholder="-y @modelcontextprotocol/server-github" spellcheck="false" />
            </label>
          </div>
        {:else}
          <label class="field">
            <span>Server URL</span>
            <input class="input mono" type="url" bind:value={mcpUrl} placeholder="https://mcp.example.com/v1" required spellcheck="false" />
          </label>
        {/if}
        <label class="field">
          <span>Environment variables <span class="faint">(optional, KEY=VALUE per line)</span></span>
          <textarea class="textarea mono" rows="2" bind:value={mcpEnvText} placeholder="API_KEY=..." spellcheck="false"></textarea>
        </label>
        <div class="row">
          <span class="spacer"></span>
          <button type="button" class="btn sm" onclick={() => (addingMcp = false)}>Cancel</button>
          <button type="submit" class="btn sm primary" disabled={savingMcp || !mcpName.trim()}>
            {savingMcp ? 'Adding…' : 'Add server'}
          </button>
        </div>
      </form>
    {/if}

    {#if settings.config.mcp.servers.length === 0 && (overview?.mcp_servers.length ?? 0) === 0}
      <p class="muted small">No MCP servers configured yet.</p>
    {:else}
      <ul class="list">
        {#each settings.config.mcp.servers as srv (srv.name)}
          {@const st = mcpStatusFor(srv.name)}
          <li class="mcp-row">
            <div class="mcp-info">
              <div class="row wrap">
                <Plug size={13} class="faint" aria-hidden="true" />
                <strong class="mono">{srv.name}</strong>
                <span class="badge mono">{srv.transport}</span>
                {#if st?.connected}
                  <span class="badge ok mono num">connected · {st.tool_count} tools</span>
                {:else if srv.enabled}
                  <span class="badge">disconnected</span>
                {:else}
                  <span class="badge">disabled</span>
                {/if}
              </div>
              <span class="mono small faint ellipsis">
                {srv.transport === 'stdio' ? `${srv.command ?? ''} ${srv.args.join(' ')}`.trim() : (srv.url ?? '')}
              </span>
              {#if st?.error}<span class="err small">{st.error}</span>{/if}
            </div>
            {#if app.admin}
              <div class="row">
                <label class="check small">
                  <input
                    type="checkbox"
                    checked={srv.enabled}
                    onchange={(e) => void toggleMcpServer(srv.name, e.currentTarget.checked)}
                  />
                  <span>Enabled</span>
                </label>
                <button
                  type="button"
                  class="icon-btn sm"
                  aria-label="Remove {srv.name}"
                  title="Remove MCP server"
                  onclick={() => void removeMcpServer(srv.name)}
                >
                  <Trash2 size={14} />
                </button>
              </div>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
  </section>
</div>

<style>
  .stack {
    display: grid;
    gap: 16px;
  }
  .m0 {
    margin: 0;
  }
  .top {
    margin-top: 12px;
  }
  .grid-2 {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(220px, 1fr));
    gap: 0 14px;
  }
  .toggles {
    display: grid;
    gap: 8px;
    margin-top: 6px;
  }
  .prov-item {
    display: grid;
    gap: 8px;
    padding: 12px 0;
  }
  .prov-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
  }
  .prov-form {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
  }
  .grow {
    flex: 1;
    min-width: 190px;
  }
  .base-url {
    width: 210px;
  }
  .model-chips {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 5px;
  }
  .mchip {
    font-size: 11px;
    padding: 2px 7px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
  }
  .badge.ok {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .err {
    color: var(--danger);
  }
  .mcp-form {
    padding: 12px;
    margin: 10px 0;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    display: grid;
    gap: 6px;
  }
  .mcp-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 10px 0;
  }
  .mcp-info {
    display: grid;
    gap: 3px;
    min-width: 0;
  }
  .spend-strip {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(130px, 1fr));
    gap: 10px;
    padding: 12px 14px;
    background: var(--panel);
  }
  .spend-cell {
    display: grid;
    gap: 2px;
    padding: 4px 8px;
    border-left: 1px solid var(--border);
  }
  .spend-cell:first-child {
    border-left: 0;
    padding-left: 0;
  }
  .spend-cell strong {
    font-size: 15px;
  }
  .or-val {
    color: var(--completed);
  }
  .safety-form {
    display: grid;
    gap: 8px;
    margin-top: 10px;
  }
</style>
