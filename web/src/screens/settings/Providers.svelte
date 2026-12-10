<script lang="ts">
  import { untrack } from 'svelte';
  import Check from '@lucide/svelte/icons/check';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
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
    McpServerStatus,
    McpTransport,
    PermissionMode,
    ProviderInfo,
    ProviderQuota,
    ProvidersOverview,
    SettingsView,
    UsageSummary,
  } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { dialogs } from '../../lib/dialogs.svelte';
  import {
    EFFORT_ORDER,
    PERMISSION_ORDER,
    effortLabel,
    formatCost,
    formatTokens,
    permissionLabel,
  } from '../../lib/harness/stream.svelte';

  let { settings, onsaved }: { settings: SettingsView; onsaved: (s: SettingsView) => void } = $props();

  let activeTab: 'models' | 'safety' = $state('models');
  let expandedProviders = $state<Record<string, boolean>>({});

  let overview = $state.raw<ProvidersOverview | null>(null);
  let usage = $state.raw<UsageSummary | null>(null);
  let refreshingUsage = $state(false);
  let loading = $state(true);
  let loadError: string | null = $state(null);

  let savingDefaults = $state(false);
  let busyProvider: string | null = $state(null);
  let oauthBusy = $state(false);

  // Custom harness rules draft state (synced when config reloads)
  let customRulesDraft = $state(untrack(() => settings.config.harness.custom_rules ?? ''));
  let syncedCustomRules = $state(untrack(() => settings.config.harness.custom_rules ?? ''));

  $effect(() => {
    const serverRules = settings.config.harness.custom_rules ?? '';
    if (serverRules !== syncedCustomRules) {
      syncedCustomRules = serverRules;
      customRulesDraft = serverRules;
    }
  });

  const customRulesDirty = $derived(
    customRulesDraft.trim() !== (settings.config.harness.custom_rules ?? '').trim(),
  );

  async function saveCustomRules(): Promise<void> {
    const trimmed = customRulesDraft.trim();
    const ok = await saveConfig((c) => {
      const nextHarness: HarnessConfig = { ...c.harness };
      if (trimmed) nextHarness.custom_rules = trimmed;
      else delete nextHarness.custom_rules;
      return { ...c, harness: nextHarness };
    }, 'Custom harness rules saved');
    if (ok) {
      syncedCustomRules = trimmed;
      customRulesDraft = trimmed;
    }
  }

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

  const safetyBadgeCount = $derived(
    settings.config.mcp.servers.length +
      settings.config.harness.allow_rules.length +
      settings.config.harness.deny_rules.length,
  );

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

  async function refresh(force = false): Promise<void> {
    loading = true;
    loadError = null;
    try {
      const [data, usageData] = await Promise.all([
        api.providers.list(force),
        api.usage(force).catch(() => null),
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
    void refresh(false);
  });

  const apiProviders = $derived((overview?.providers ?? []).filter((p) => p.kind === 'native_api'));
  const subProviders = $derived((overview?.providers ?? []).filter((p) => p.kind !== 'native_api'));
  const installedSubs = $derived(subProviders.filter((p) => p.configured || Boolean(p.version)));
  const uninstalledSubs = $derived(subProviders.filter((p) => !p.configured && !p.version));
  const allProviders = $derived(overview?.providers ?? []);

  const defaultProviderObj = $derived(
    allProviders.find((p) => p.id === settings.config.harness.default_provider),
  );

  function toggleProvider(id: string): void {
    expandedProviders = { ...expandedProviders, [id]: !expandedProviders[id] };
  }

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

  function mcpStatusFor(name: string): McpServerStatus | undefined {
    return overview?.mcp_servers.find((s) => s.name === name);
  }

  async function setAsDefault(p: ProviderInfo): Promise<void> {
    const firstModel = p.models[0]?.model_id ?? 'default';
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

  function formatReset(resetsAt: number | null): string {
    if (resetsAt === null || !Number.isFinite(resetsAt)) return '';
    const diffMs = resetsAt - Date.now();
    if (diffMs <= 0) return 'resetting';
    const totalMins = Math.max(1, Math.ceil(diffMs / 60_000));
    const days = Math.floor(totalMins / 1440);
    const hours = Math.floor((totalMins % 1440) / 60);
    const mins = totalMins % 60;
    if (days > 0) return `in ${days}d ${hours}h`;
    if (hours > 0) return `in ${hours}h ${mins}m`;
    return `in ${mins}m`;
  }

  function clampPercent(pct: number): number {
    if (!Number.isFinite(pct)) return 0;
    return Math.min(100, Math.max(0, pct));
  }

  function quotaTone(status: string, maxPct: number): 'ok' | 'warn' | 'crit' {
    const s = status.toLowerCase();
    if (s === 'rejected' || s === 'limited' || maxPct >= 95) return 'crit';
    if (s.includes('warn') || maxPct >= 80) return 'warn';
    return 'ok';
  }

  function quotaMaxPercent(q: ProviderQuota): number {
    let max = 0;
    for (const w of q.windows ?? []) {
      const pct = clampPercent(w.used_percent);
      if (pct > max) max = pct;
    }
    return max;
  }

  function quotaStatusLabel(status: string): string {
    const s = status.toLowerCase();
    if (s === 'allowed_warning') return 'warning';
    return status.replace(/_/g, ' ');
  }

  function providerDisplayName(id: string): string {
    return overview?.providers.find((p) => p.id === id)?.display_name ?? id;
  }

  async function refreshUsage(): Promise<void> {
    if (refreshingUsage) return;
    refreshingUsage = true;
    try {
      usage = await api.usage(true);
    } catch (e) {
      app.toast(`Could not refresh usage: ${errorMessage(e)}`);
    } finally {
      refreshingUsage = false;
    }
  }
</script>

<div class="stack">
  <div class="page-head">
    <div class="page-head-copy">
      <h2 class="section-title">Providers &amp; Models</h2>
      <p class="section-sub">Configure default harness models, auto-detected CLI subscriptions, and API keys.</p>
    </div>
    <button type="button" class="btn sm" disabled={loading} onclick={() => void refresh(true)}>
      <RefreshCw size={13} aria-hidden="true" />{loading ? 'Refreshing…' : 'Refresh catalog'}
    </button>
  </div>

  {#if !app.admin}
    <div class="card panel-pad readonly-note">
      <p class="small muted m0">
        Provider credentials and harness defaults can only be modified from this machine's desktop app or local UI.
      </p>
    </div>
  {/if}

  {#if usage}
    <section class="card spend-strip" aria-label="Spend and credit summary">
      <div class="spend-cells">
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
          <div class="spend-cell">
            <span class="faint small">OpenRouter credit</span>
            <strong class="mono num or-val">{formatCost(usage.openrouter_remaining_usd)}</strong>
          </div>
        {/if}
      </div>
      <button
        type="button"
        class="icon-btn sm spend-refresh"
        title="Refresh usage & quotas"
        aria-label="Refresh usage and quotas"
        disabled={refreshingUsage}
        onclick={() => void refreshUsage()}
      >
        <RefreshCw size={13} class={refreshingUsage ? 'spin' : ''} aria-hidden="true" />
      </button>
    </section>

    {#if (usage.quotas ?? []).length > 0 || (usage.providers ?? []).length > 0}
      <section class="card panel-pad usage-details" aria-label="CLI quotas and per-provider usage">
        {#if (usage.quotas ?? []).length > 0}
          <div class="usage-subsec">
            <div class="usage-subhead">
              <h3 class="usage-heading m0">Connected CLI &amp; API Quotas</h3>
              <span class="faint small">Rate limits &amp; credit</span>
            </div>
            <div class="quota-grid">
              {#each usage.quotas ?? [] as q (q.provider_id)}
                {@const tone = quotaTone(q.status, quotaMaxPercent(q))}
                <div class="quota-card" data-tone={tone}>
                  <div class="quota-head">
                    <div class="row wrap quota-title-row">
                      <strong class="quota-name ellipsis">{q.display_name || providerDisplayName(q.provider_id)}</strong>
                      {#if q.plan_type}
                        <span class="badge quota-plan">{q.plan_type}</span>
                      {/if}
                    </div>
                    <span
                      class="badge quota-status"
                      class:ok={tone === 'ok'}
                      class:warn-badge={tone === 'warn'}
                      class:crit-badge={tone === 'crit'}
                    >
                      {quotaStatusLabel(q.status)}
                    </span>
                  </div>

                  {#if (q.windows ?? []).length > 0}
                    <div class="quota-windows">
                      {#each q.windows ?? [] as w, i (`${w.label}:${i}`)}
                        {@const pct = clampPercent(w.used_percent)}
                        {@const wTone = quotaTone(
                          q.status.toLowerCase() === 'rejected' || q.status.toLowerCase() === 'limited'
                            ? q.status
                            : '',
                          pct,
                        )}
                        {@const resetLabel = formatReset(w.resets_at)}
                        <div class="quota-window">
                          <div class="quota-window-meta">
                            <span class="quota-window-label">{w.label}</span>
                            <span class="quota-window-right mono num">
                              <span class="quota-pct" data-tone={wTone}>{Math.round(pct)}%</span>
                              {#if resetLabel}
                                <span class="faint">· {resetLabel}</span>
                              {/if}
                            </span>
                          </div>
                          <div
                            class="quota-track"
                            role="progressbar"
                            aria-label={`${q.display_name || q.provider_id} ${w.label}`}
                            aria-valuenow={Math.round(pct)}
                            aria-valuemin={0}
                            aria-valuemax={100}
                          >
                            <div
                              class="quota-fill"
                              data-tone={wTone}
                              style={`width: ${pct.toFixed(1)}%`}
                            ></div>
                          </div>
                        </div>
                      {/each}
                    </div>
                  {/if}

                  {#if q.balance_usd !== null || q.limit_usd !== null || q.usage_daily_usd !== null || q.usage_weekly_usd !== null}
                    <div class="quota-metrics mono num">
                      {#if q.balance_usd !== null}
                        <span class="quota-metric">
                          <span class="faint">Balance</span>
                          <span class="or-val">{formatCost(q.balance_usd)}</span>
                          {#if q.limit_usd !== null}
                            <span class="faint">/ {formatCost(q.limit_usd)}</span>
                          {/if}
                        </span>
                      {:else if q.limit_usd !== null}
                        <span class="quota-metric">
                          <span class="faint">Limit</span>
                          <span>{formatCost(q.limit_usd)}</span>
                        </span>
                      {/if}
                      {#if q.usage_daily_usd !== null}
                        <span class="quota-metric">
                          <span class="faint">Today</span>
                          <span>{formatCost(q.usage_daily_usd)}</span>
                        </span>
                      {/if}
                      {#if q.usage_weekly_usd !== null}
                        <span class="quota-metric">
                          <span class="faint">7-Day</span>
                          <span>{formatCost(q.usage_weekly_usd)}</span>
                        </span>
                      {/if}
                    </div>
                  {/if}

                  {#if q.detail}
                    <p class="quota-detail small muted m0">{q.detail}</p>
                  {/if}
                </div>
              {/each}
            </div>
          </div>
        {/if}

        {#if (usage.providers ?? []).length > 0}
          <div class="usage-subsec" class:usage-subsec-sep={(usage.quotas ?? []).length > 0}>
            <div class="usage-subhead">
              <h3 class="usage-heading m0">Usage by CLI &amp; Provider</h3>
              <span class="faint small">{(usage.providers ?? []).length} {(usage.providers ?? []).length === 1 ? 'source' : 'sources'}</span>
            </div>
            <div class="usage-table-wrap">
              <table class="usage-table">
                <thead>
                  <tr>
                    <th>Provider</th>
                    <th class="num-col">Today</th>
                    <th class="num-col">7-Day</th>
                    <th class="num-col">All-time</th>
                    <th class="num-col">Tokens</th>
                    <th class="num-col">Sessions</th>
                  </tr>
                </thead>
                <tbody>
                  {#each usage.providers ?? [] as p (`${p.provider_id}:${p.engine_kind}`)}
                    {@const cachedTokens = p.cache_read_tokens + p.cache_write_tokens}
                    <tr>
                      <td class="prov-col">
                        <div class="prov-col-inner">
                          <strong class="ellipsis">{providerDisplayName(p.provider_id)}</strong>
                          <span class="badge engine-badge mono">{p.engine_kind}</span>
                        </div>
                      </td>
                      <td class="num-col mono num">{formatCost(p.today_usd)}</td>
                      <td class="num-col mono num">{formatCost(p.week_usd)}</td>
                      <td class="num-col mono num"><strong>{formatCost(p.total_usd)}</strong></td>
                      <td
                        class="num-col mono num tokens-col"
                        title={`Input: ${p.tokens_in.toLocaleString()} · Output: ${p.tokens_out.toLocaleString()} · Cache read: ${p.cache_read_tokens.toLocaleString()} · Cache write: ${p.cache_write_tokens.toLocaleString()}`}
                      >
                        <span>{formatTokens(p.tokens_in)} in</span>
                        <span class="faint">/</span>
                        <span>{formatTokens(p.tokens_out)} out</span>
                        {#if cachedTokens > 0}
                          <span class="faint">· {formatTokens(cachedTokens)} cache</span>
                        {/if}
                      </td>
                      <td
                        class="num-col mono num"
                        title={`${p.sessions_today} today, ${p.sessions_total} total`}
                      >
                        <span>{p.sessions_today}</span>
                        <span class="faint">/ {p.sessions_total}</span>
                      </td>
                    </tr>
                  {/each}
                </tbody>
              </table>
            </div>
          </div>
        {/if}
      </section>
    {/if}
  {/if}

  <div class="tab-bar" role="tablist" aria-label="Provider settings sections">
    <button
      type="button"
      class="tab-btn"
      role="tab"
      aria-selected={activeTab === 'models'}
      onclick={() => (activeTab = 'models')}
    >
      Models &amp; Providers
    </button>
    <button
      type="button"
      class="tab-btn"
      role="tab"
      aria-selected={activeTab === 'safety'}
      onclick={() => (activeTab = 'safety')}
    >
      <span>Safety, Fallbacks &amp; MCP</span>
      {#if safetyBadgeCount > 0}
        <span class="tab-count mono num">{safetyBadgeCount}</span>
      {/if}
    </button>
  </div>

  {#if loadError}<p class="err small m0" role="alert">{loadError}</p>{/if}

  {#if activeTab === 'models'}
    <!-- Card 1: Default Harness -->
    <section class="card panel-pad">
      <div class="card-head">
        <div>
          <h2 class="h m0">Default Harness</h2>
          <p class="hint m0 sub-gap">Applied to new Native Harness sessions; always switchable mid-session.</p>
        </div>
      </div>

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
              const firstModel = pObj?.models[0]?.model_id ?? 'default';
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
              <option value={lvl}>{effortLabel(lvl)}</option>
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
      </div>

      <details class="adv-details">
        <summary>
          <ChevronRight size={14} class="chev" aria-hidden="true" />
          <span>Advanced harness options</span>
        </summary>
        <div class="adv-body">
          <div class="grid-2">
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
            <label class="check">
              <input
                type="checkbox"
                disabled={!app.admin || savingDefaults}
                checked={settings.config.harness.apply_default_rules ?? true}
                onchange={async (e) => {
                  const el = e.currentTarget;
                  const on = el.checked;
                  if (
                    !(await saveConfig(
                      (c) => ({ ...c, harness: { ...c.harness, apply_default_rules: on } }),
                      'Harness rules preference saved',
                    ))
                  ) {
                    el.checked = settings.config.harness.apply_default_rules ?? true;
                  }
                }}
              />
              <span>Use blirp's built-in harness rules (clear, concise, natural human tone &amp; engineering bar)</span>
            </label>
            <label class="check">
              <input
                type="checkbox"
                disabled={!app.admin || savingDefaults}
                checked={settings.config.harness.code_mode ?? false}
                onchange={async (e) => {
                  const el = e.currentTarget;
                  const on = el.checked;
                  if (
                    !(await saveConfig(
                      (c) => ({ ...c, harness: { ...c.harness, code_mode: on } }),
                      'Default Code Mode preference saved',
                    ))
                  ) {
                    el.checked = settings.config.harness.code_mode ?? false;
                  }
                }}
              />
              <span>Enable Code Mode by default for new sessions (persistent JS REPL tool batching)</span>
            </label>
            <label class="check">
              <input
                type="checkbox"
                disabled={!app.admin || savingDefaults}
                checked={settings.config.harness.prompt_suggestions ?? true}
                onchange={async (e) => {
                  const el = e.currentTarget;
                  const on = el.checked;
                  if (
                    !(await saveConfig(
                      (c) => ({ ...c, harness: { ...c.harness, prompt_suggestions: on } }),
                      'Prompt suggestions preference saved',
                    ))
                  ) {
                    el.checked = settings.config.harness.prompt_suggestions ?? true;
                  }
                }}
              />
              <span>Suggest likely next replies as dim ghost text in the empty composer (Tab to accept)</span>
            </label>
          </div>

          <div class="rules-box">
            <label class="field">
              <span>Custom harness rules</span>
              <span class="hint">
                Extra rules injected into every session (also reads <code>.blirp/rules.md</code> and <code>~/.blirp/rules.md</code>).
              </span>
              <textarea
                class="textarea"
                rows="4"
                disabled={!app.admin || savingDefaults}
                bind:value={customRulesDraft}
                placeholder="e.g. Keep answers brief, explain tradeoffs in plain English, always run tests before finishing…"
              ></textarea>
            </label>
            {#if app.admin}
              <div class="rules-actions">
                {#if customRulesDirty}<span class="faint small">Unsaved changes</span>{/if}
                <span class="spacer"></span>
                <button
                  type="button"
                  class="btn sm primary"
                  disabled={!app.admin || savingDefaults || !customRulesDirty}
                  onclick={() => void saveCustomRules()}
                >
                  {savingDefaults ? 'Saving…' : 'Save rules'}
                </button>
              </div>
            {/if}
          </div>
        </div>
      </details>
    </section>

    <!-- Card 2: Auto-Detected CLIs & Subscriptions -->
    <section class="card panel-pad">
      <div class="card-head">
        <div>
          <h2 class="h m0">Auto-Detected CLIs &amp; Subscriptions</h2>
          <p class="hint m0 sub-gap">Installed CLIs connect straight into the structured harness with zero PTY overhead.</p>
        </div>
        <button type="button" class="btn sm" disabled={loading} onclick={() => void refresh(true)}>
          <RefreshCw size={12} aria-hidden="true" />{loading ? 'Scanning…' : 'Re-scan CLIs'}
        </button>
      </div>

      {#if loading && subProviders.length === 0}
        <p class="muted small top-sm m0">Scanning installed CLIs…</p>
      {:else if subProviders.length === 0}
        <p class="muted small top-sm m0">No subscription runtimes detected.</p>
      {:else}
        {#if installedSubs.length > 0}
          <ul class="list top-sm">
            {#each installedSubs as p (p.id)}
              {@const isDefault = settings.config.harness.default_provider === p.id}
              {@const loginCmd = cliLoginCommand(p.id)}
              <li class="prov-item">
                <div class="prov-head">
                  <div class="row wrap">
                    <strong>{p.display_name}</strong>
                    {#if p.configured}
                      <span class="badge ok">Ready{p.auth_source !== 'none' ? ` · ${p.auth_source}` : ''}</span>
                    {:else}
                      <span class="badge warn-badge">Not signed in</span>
                    {/if}
                    {#if p.version}
                      <span class="mono small faint">{p.version}</span>
                    {/if}
                    {#if p.auth_hint}
                      <span class="mono small muted">{p.auth_hint}</span>
                    {/if}
                  </div>
                  <div class="row wrap acts-row">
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
                  </div>
                </div>
                {#if p.detail}<p class="small muted m0">{p.detail}</p>{/if}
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
        {:else}
          <p class="muted small top-sm m0">No installed subscription CLIs detected on PATH.</p>
        {/if}

        {#if uninstalledSubs.length > 0}
          <details class="uninstalled-details">
            <summary>
              <ChevronRight size={14} class="chev" aria-hidden="true" />
              <span>Not installed on this machine ({uninstalledSubs.length})</span>
            </summary>
            <ul class="list uninstalled-list">
              {#each uninstalledSubs as p (p.id)}
                <li class="uninstalled-row">
                  <span class="muted">{p.display_name}</span>
                  <span class="badge">Not installed</span>
                  <span class="spacer"></span>
                  {#if p.detail}
                    <span class="faint small ellipsis">{p.detail}</span>
                  {/if}
                </li>
              {/each}
            </ul>
          </details>
        {/if}
      {/if}
    </section>

    <!-- Card 3: Direct API Providers -->
    <section class="card panel-pad">
      <div class="card-head">
        <div>
          <h2 class="h m0">Direct API Providers</h2>
          <p class="hint m0 sub-gap">
            Keys are stored locally in <code>BLIRP_HOME/secrets/providers/</code> and never synced.
          </p>
        </div>
      </div>

      {#if loading && apiProviders.length === 0}
        <p class="muted small top-sm m0">Loading providers…</p>
      {:else if apiProviders.length === 0}
        <p class="muted small top-sm m0">No direct API providers available.</p>
      {:else}
        <ul class="list top-sm">
          {#each apiProviders as p (p.id)}
            {@const isExpanded = Boolean(expandedProviders[p.id])}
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
                <div class="row wrap acts-row">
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
                  {#if app.admin}
                    <button
                      type="button"
                      class="btn sm"
                      aria-expanded={isExpanded}
                      onclick={() => toggleProvider(p.id)}
                    >
                      {#if isExpanded}
                        <ChevronDown size={13} aria-hidden="true" />Done
                      {:else}
                        {p.configured ? 'Edit' : 'Configure'}
                      {/if}
                    </button>
                  {/if}
                </div>
              </div>

              {#if p.detail && !isExpanded}<p class="hint m0">{p.detail}</p>{/if}

              {#if !isExpanded && p.configured && p.models.length > 0}
                <div class="model-chips">
                  {#each p.models.slice(0, 5) as m (m.model_id)}
                    <span class="mchip mono" title="{m.model_id} · {formatTokens(m.context_limit)} ctx">{m.display_name}</span>
                  {/each}
                  {#if p.models.length > 5}
                    <span class="faint small">+{p.models.length - 5} more</span>
                  {/if}
                </div>
              {/if}

              {#if isExpanded && app.admin}
                <div class="prov-inset">
                  {#if p.detail}<p class="hint m0">{p.detail}</p>{/if}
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
                    <div class="row">
                      <button
                        type="submit"
                        class="btn sm primary"
                        disabled={busyProvider === p.id ||
                          (!(keyInputs[p.id] ?? '').trim() && (baseUrlInputs[p.id] ?? '').trim() === (p.base_url ?? ''))}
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
                    </div>
                  </form>
                  {#if p.models.length > 0}
                    <div class="model-chips">
                      {#each p.models.slice(0, 8) as m (m.model_id)}
                        <span class="mchip mono" title="{m.model_id} · {formatTokens(m.context_limit)} ctx">{m.display_name}</span>
                      {/each}
                      {#if p.models.length > 8}
                        <span class="faint small">+{p.models.length - 8} more</span>
                      {/if}
                    </div>
                  {/if}
                </div>
              {/if}
            </li>
          {/each}
        </ul>
      {/if}
    </section>
  {:else}
    <!-- Tab 2: Safety, Fallback & Alerts + MCP Servers -->
    <section class="card panel-pad">
      <div class="row">
        <Shield size={15} class="faint" aria-hidden="true" />
        <h2 class="h m0">Safety, Fallback &amp; Alerts</h2>
      </div>
      <p class="hint sub-gap">
        Per-session spend guardrails, provider failover chain, tool permission rules, and webhook notifications.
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
            {#if safetyDirty}<span class="faint small">Unsaved changes</span>{/if}
            <span class="spacer"></span>
            <button type="submit" class="btn sm primary" disabled={savingSafety || !safetyDirty}>
              {savingSafety ? 'Saving…' : 'Save safety & alerts'}
            </button>
          </div>
        {/if}
      </form>
    </section>

    <section class="card panel-pad">
      <div class="card-head">
        <div>
          <h2 class="h m0">MCP Servers</h2>
          <p class="hint m0 sub-gap">
            Expose extra tools to Native Harness sessions via <code>stdio</code> or <code>streamable_http</code>.
          </p>
        </div>
        {#if app.admin}
          <button type="button" class="btn sm" onclick={() => (addingMcp = !addingMcp)}>
            <Plus size={13} aria-hidden="true" />{addingMcp ? 'Cancel' : 'Add MCP server'}
          </button>
        {/if}
      </div>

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
        <p class="muted small top-sm m0">No MCP servers configured yet.</p>
      {:else}
        <ul class="list top-sm">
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
  {/if}
</div>

<style>
  .stack {
    display: grid;
    gap: 16px;
    min-width: 0;
  }
  .page-head {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }
  .page-head-copy {
    min-width: 0;
  }
  .section-title {
    font-size: 18px;
    font-weight: 650;
    letter-spacing: -0.02em;
    text-transform: none;
    color: var(--text);
    margin: 0;
  }
  .section-sub {
    margin: 3px 0 0;
    font-size: 13px;
    color: var(--text-2);
  }
  .card-head {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }
  .sub-gap {
    margin-top: 2px;
  }
  .m0 {
    margin: 0;
  }
  .top {
    margin-top: 14px;
  }
  .top-sm {
    margin-top: 10px;
  }
  .readonly-note {
    background: var(--panel-2);
  }
  .tab-bar {
    display: inline-flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 2px;
    padding: 3px;
    border-radius: var(--radius);
    background: var(--panel-2);
    border: 1px solid var(--border);
    justify-self: start;
    max-width: 100%;
  }
  .tab-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 28px;
    padding: 0 12px;
    border: 0;
    border-radius: var(--radius-sm);
    background: transparent;
    color: var(--text-2);
    font-size: 13px;
    font-weight: 500;
    cursor: pointer;
    white-space: nowrap;
    transition:
      background-color 0.12s ease,
      color 0.12s ease;
  }
  .tab-btn:hover {
    color: var(--text);
  }
  .tab-btn[aria-selected='true'] {
    background: var(--panel);
    color: var(--text);
    font-weight: 600;
    box-shadow: var(--shadow);
  }
  .tab-count {
    font-size: 11px;
    padding: 0 6px;
    height: 17px;
    display: inline-flex;
    align-items: center;
    border-radius: 999px;
    background: var(--panel-3);
    color: var(--text-2);
  }
  .grid-2 {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 0 14px;
  }
  .adv-details,
  .uninstalled-details {
    margin-top: 8px;
    border-top: 1px solid var(--border);
    padding-top: 10px;
  }
  .adv-details summary,
  .uninstalled-details summary {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    cursor: pointer;
    list-style: none;
    font-size: 12.5px;
    font-weight: 500;
    color: var(--text-2);
    user-select: none;
  }
  .adv-details summary::-webkit-details-marker,
  .uninstalled-details summary::-webkit-details-marker {
    display: none;
  }
  .adv-details summary:hover,
  .uninstalled-details summary:hover {
    color: var(--text);
  }
  .adv-details summary :global(.chev),
  .uninstalled-details summary :global(.chev) {
    transition: transform 0.14s ease;
    color: var(--text-3);
  }
  .adv-details[open] summary :global(.chev),
  .uninstalled-details[open] summary :global(.chev) {
    transform: rotate(90deg);
  }
  .adv-body {
    margin-top: 12px;
  }
  .toggles {
    display: grid;
    gap: 8px;
    margin-top: 4px;
  }
  .rules-box {
    display: grid;
    gap: 8px;
    margin-top: 12px;
    padding-top: 12px;
    border-top: 1px solid var(--border);
  }
  .rules-box .field {
    margin-bottom: 0;
  }
  .rules-actions {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .uninstalled-list {
    margin-top: 8px;
  }
  .uninstalled-row {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 7px 0;
    font-size: 13px;
    opacity: 0.78;
    min-width: 0;
  }
  .prov-item {
    display: grid;
    gap: 7px;
    padding: 11px 0;
    min-width: 0;
  }
  .prov-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
    min-width: 0;
  }
  .acts-row {
    flex-shrink: 0;
  }
  .prov-inset {
    display: grid;
    gap: 9px;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    min-width: 0;
  }
  .prov-form {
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
  .base-url {
    flex: 1 1 170px;
    max-width: 220px;
    min-width: 0;
  }
  .model-chips {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px;
  }
  .mchip {
    font-size: 11px;
    padding: 2px 7px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
  }
  .prov-inset .mchip {
    background: var(--panel);
  }
  .badge.ok {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .badge.warn-badge {
    background: var(--waiting-bg);
    color: var(--waiting);
  }
  .badge.crit-badge {
    background: var(--failed-bg);
    color: var(--failed);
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
    flex-wrap: wrap;
  }
  .mcp-info {
    display: grid;
    gap: 3px;
    min-width: 0;
    flex: 1 1 200px;
  }
  .spend-strip {
    display: flex;
    align-items: flex-start;
    gap: 10px;
    padding: 11px 14px;
    background: var(--panel);
  }
  .spend-cells {
    flex: 1 1 auto;
    min-width: 0;
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(120px, 1fr));
    gap: 10px;
  }
  .spend-refresh {
    margin-top: -1px;
  }
  .spend-refresh :global(.spin) {
    animation: spin 0.8s linear infinite;
  }
  .spend-cell {
    display: grid;
    gap: 2px;
    padding: 2px 10px;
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
  .usage-details {
    display: grid;
    gap: 14px;
    padding: 14px 16px;
  }
  .usage-subsec {
    display: grid;
    gap: 10px;
    min-width: 0;
  }
  .usage-subsec-sep {
    padding-top: 14px;
    border-top: 1px solid var(--border);
  }
  .usage-subhead {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
  }
  .usage-heading {
    font-size: 13px;
    font-weight: 600;
    color: var(--text);
  }
  .quota-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(230px, 1fr));
    gap: 10px;
  }
  .quota-card {
    display: grid;
    gap: 8px;
    align-content: start;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    min-width: 0;
  }
  .quota-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    min-width: 0;
  }
  .quota-title-row {
    gap: 6px;
    min-width: 0;
  }
  .quota-name {
    font-size: 13px;
    color: var(--text);
  }
  .quota-plan {
    font-size: 10.5px;
    height: 18px;
    padding: 0 6px;
    text-transform: uppercase;
    letter-spacing: 0.03em;
  }
  .quota-status {
    flex-shrink: 0;
    font-size: 11px;
    height: 19px;
    text-transform: capitalize;
  }
  .quota-windows {
    display: grid;
    gap: 7px;
  }
  .quota-window {
    display: grid;
    gap: 4px;
  }
  .quota-window-meta {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    font-size: 12px;
  }
  .quota-window-label {
    color: var(--text-2);
    font-weight: 500;
  }
  .quota-window-right {
    display: inline-flex;
    align-items: baseline;
    gap: 4px;
    font-size: 11.5px;
    white-space: nowrap;
  }
  .quota-pct {
    font-weight: 600;
    color: var(--text);
  }
  .quota-pct[data-tone='ok'] {
    color: var(--completed);
  }
  .quota-pct[data-tone='warn'] {
    color: var(--waiting);
  }
  .quota-pct[data-tone='crit'] {
    color: var(--failed);
  }
  .quota-track {
    height: 5px;
    border-radius: 999px;
    background: var(--panel-3);
    overflow: hidden;
  }
  .quota-fill {
    height: 100%;
    border-radius: 999px;
    background: var(--completed);
    transition: width 0.2s ease;
  }
  .quota-fill[data-tone='warn'] {
    background: var(--waiting);
  }
  .quota-fill[data-tone='crit'] {
    background: var(--failed);
  }
  .quota-metrics {
    display: flex;
    flex-wrap: wrap;
    gap: 6px 12px;
    font-size: 12px;
    color: var(--text);
  }
  .quota-metric {
    display: inline-flex;
    align-items: baseline;
    gap: 4px;
    white-space: nowrap;
  }
  .quota-detail {
    font-size: 11.5px;
    line-height: 1.4;
  }
  .usage-table-wrap {
    overflow-x: auto;
    max-width: 100%;
  }
  .usage-table {
    width: 100%;
    border-collapse: collapse;
    font-size: 12.5px;
  }
  .usage-table th {
    text-align: left;
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-3);
    padding: 0 8px 7px;
    border-bottom: 1px solid var(--border);
    white-space: nowrap;
  }
  .usage-table th:first-child,
  .usage-table td:first-child {
    padding-left: 0;
  }
  .usage-table th:last-child,
  .usage-table td:last-child {
    padding-right: 0;
  }
  .usage-table td {
    padding: 8px;
    border-bottom: 1px solid var(--border);
    color: var(--text);
    vertical-align: middle;
    white-space: nowrap;
  }
  .usage-table tbody tr:last-child td {
    border-bottom: 0;
    padding-bottom: 2px;
  }
  .usage-table .num-col {
    text-align: right;
  }
  .prov-col {
    max-width: 240px;
  }
  .prov-col-inner {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    max-width: 100%;
  }
  .engine-badge {
    font-size: 10.5px;
    height: 18px;
    padding: 0 6px;
    font-weight: 500;
  }
  .tokens-col {
    font-size: 12px;
  }
  .safety-form {
    display: grid;
    gap: 8px;
    margin-top: 12px;
  }
  @media (max-width: 600px) {
    .grid-2 {
      grid-template-columns: minmax(0, 1fr);
    }
    .base-url {
      max-width: none;
    }
    .spend-cell {
      border-left: 0;
      padding-left: 0;
    }
  }
</style>
