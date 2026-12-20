<script module lang="ts">
  import type { ProviderUsageSummary } from '../api/types.gen';

  export function providerTotalTokens(
    p: Pick<ProviderUsageSummary, 'tokens_in' | 'tokens_out' | 'cache_read_tokens' | 'cache_write_tokens'>,
  ): number {
    return p.tokens_in + p.tokens_out + p.cache_read_tokens + p.cache_write_tokens;
  }

  export function sessionTotalTokens(s: {
    tokensIn: number;
    tokensOut: number;
    cacheRead: number;
    cacheWrite: number;
  }): number {
    return s.tokensIn + s.tokensOut + s.cacheRead + s.cacheWrite;
  }
</script>

<script lang="ts">
  import Activity from '@lucide/svelte/icons/activity';
  import Bot from '@lucide/svelte/icons/bot';
  import Copy from '@lucide/svelte/icons/copy';
  import Coins from '@lucide/svelte/icons/coins';
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import Minimize2 from '@lucide/svelte/icons/minimize-2';
  import Plug from '@lucide/svelte/icons/plug';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import type { ProvidersOverview, Session } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { copyText } from '../manage';
  import {
    effortLabel,
    engineBadgeLabel,
    findModelSpec,
    formatCost,
    formatTokens,
    permissionLabel,
    type HarnessStreamStore,
  } from './stream.svelte';
  import {
    clampQuotaPct,
    formatQuotaReset,
    quotaMaxPct,
    quotaTone,
    usageStore,
  } from './usage.svelte';

  interface Props {
    session: Session;
    stream: HarnessStreamStore;
    overview: ProvidersOverview | null;
    initialTab?: 'overview' | 'cost';
    compact?: boolean;
    onclose: () => void;
    onopenmodel?: () => void;
    onopenmcp?: () => void;
    oncompact?: () => void;
  }

  let {
    session,
    stream,
    overview,
    initialTab = 'overview',
    compact = false,
    onclose,
    onopenmodel,
    onopenmcp,
    oncompact,
  }: Props = $props();

  let tab: 'overview' | 'cost' = $state('overview');
  let rootEl: HTMLDivElement | undefined = $state();

  const usage = $derived(usageStore.summary);
  const loadingUsage = $derived(usageStore.loading);
  const usageError = $derived(usageStore.error);

  $effect(() => {
    tab = initialTab;
  });

  $effect(() => {
    rootEl?.focus();
  });

  $effect(() => {
    void usageStore.refresh(false);
  });

  const activeProviderId = $derived(stream.providerId || session.provider_id || '');
  const activeModelId = $derived(stream.modelId || session.model_id || '');
  const activeProvider = $derived(overview?.providers.find((p) => p.id === activeProviderId) ?? null);
  const activeModel = $derived(findModelSpec(overview, activeProviderId, activeModelId) ?? null);
  const effectiveContextLimit = $derived(stream.contextLimit || activeModel?.context_limit || 0);

  const activeQuotaProviderId = $derived(
    usageStore.quotaForProvider(activeProviderId)?.provider_id ?? null,
  );
  const orderedQuotas = $derived.by(() => {
    const list = usageStore.quotas;
    if (!activeQuotaProviderId) return list;
    return [...list].sort((a, b) => {
      if (a.provider_id === activeQuotaProviderId) return -1;
      if (b.provider_id === activeQuotaProviderId) return 1;
      return 0;
    });
  });

  const contextPct = $derived.by(() => {
    if (effectiveContextLimit <= 0) return 0;
    return clampQuotaPct((stream.contextUsed / effectiveContextLimit) * 100);
  });

  const contextTone: 'ok' | 'warn' | 'crit' = $derived(
    contextPct >= 90 ? 'crit' : contextPct >= 75 ? 'warn' : 'ok',
  );

  const cacheHitPct = $derived.by(() => {
    const denom = stream.tokensIn + stream.cacheRead;
    if (denom <= 0) return null;
    return Math.round((stream.cacheRead / denom) * 100);
  });

  function quotaStatusLabel(status: string): string {
    const s = status.toLowerCase();
    if (s === 'allowed_warning') return 'warning';
    return status.replace(/_/g, ' ');
  }

  function providerDisplayName(id: string): string {
    return overview?.providers.find((p) => p.id === id)?.display_name ?? id;
  }

  async function refreshNow(): Promise<void> {
    await usageStore.refresh(true);
    if (!usageStore.error) app.toast('Usage & quotas refreshed', 'info');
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
  bind:this={rootEl}
  class="picker card"
  class:compact
  role="dialog"
  aria-label="Session status, cost, context and quotas"
  tabindex="-1"
  onkeydown={onKeydown}
>
  <div class="top-row">
    <div class="tabs" role="tablist" aria-label="Status sections">
      <button
        type="button"
        role="tab"
        class="tab-pill"
        class:active={tab === 'overview'}
        aria-selected={tab === 'overview'}
        onclick={() => (tab = 'overview')}
      >
        <Activity size={12} aria-hidden="true" />
        <span>Overview</span>
      </button>
      <button
        type="button"
        role="tab"
        class="tab-pill"
        class:active={tab === 'cost'}
        aria-selected={tab === 'cost'}
        onclick={() => (tab = 'cost')}
      >
        <Coins size={12} aria-hidden="true" />
        <span>Cost &amp; Context</span>
      </button>
    </div>
    <div class="top-right">
      <button
        type="button"
        class="icon-btn sm"
        title="Refresh usage & quotas"
        aria-label="Refresh usage and quotas"
        disabled={loadingUsage}
        onclick={() => void refreshNow()}
      >
        <RefreshCw size={12} class={loadingUsage ? 'spin' : ''} aria-hidden="true" />
      </button>
      <kbd>Esc</kbd>
    </div>
  </div>

  <div class="scroll">
    {#if tab === 'overview'}
      <div class="sec">
        <div class="kv-grid">
          <div class="kv">
            <span class="k faint">Session ID</span>
            <span class="v row-v">
              <code class="mono ellipsis">{session.id}</code>
              <button
                type="button"
                class="icon-btn sm"
                title="Copy session ID"
                aria-label="Copy session ID"
                onclick={() => void copyText(session.id, 'Session ID')}
              >
                <Copy size={11} aria-hidden="true" />
              </button>
            </span>
          </div>

          <div class="kv">
            <span class="k faint">Engine</span>
            <span class="v">
              <span class="pill mono">{engineBadgeLabel(session)}</span>
              <span class="faint mono small">{session.engine_kind}</span>
            </span>
          </div>

          <div class="kv">
            <span class="k faint">Provider</span>
            <span class="v ellipsis">
              {activeProvider?.display_name ?? (activeProviderId || '—')}
              {#if activeProviderId && activeProvider?.display_name !== activeProviderId}
                <span class="faint mono small">({activeProviderId})</span>
              {/if}
            </span>
          </div>

          <div class="kv">
            <span class="k faint">Model</span>
            <span class="v ellipsis">
              {activeModel?.display_name ?? (activeModelId || '—')}
              {#if activeModelId && activeModel?.display_name !== activeModelId}
                <span class="faint mono small">({activeModelId})</span>
              {/if}
            </span>
          </div>

          {#if !activeModel || activeModel.effort_levels.length > 1}
            <div class="kv">
              <span class="k faint">Effort</span>
              <span class="v mono">{effortLabel(stream.effort)}</span>
            </div>
          {/if}

          <div class="kv">
            <span class="k faint">Permissions</span>
            <span class="v">{permissionLabel(stream.permissionMode)}</span>
          </div>

          <div class="kv full">
            <span class="k faint">Working directory</span>
            <span class="v row-v">
              <code class="mono ellipsis" title={session.cwd}>{session.cwd}</code>
              <button
                type="button"
                class="icon-btn sm"
                title="Copy working directory"
                aria-label="Copy working directory"
                onclick={() => void copyText(session.cwd, 'Path')}
              >
                <Copy size={11} aria-hidden="true" />
              </button>
            </span>
          </div>

          {#if session.branch || session.worktree}
            <div class="kv full">
              <span class="k faint">Branch / Worktree</span>
              <span class="v row-v">
                {#if session.branch}
                  <span class="pill mono">
                    <GitBranch size={11} aria-hidden="true" />{session.branch}
                  </span>
                {/if}
                {#if session.worktree}
                  <code class="mono faint small ellipsis" title={session.worktree}>{session.worktree}</code>
                {/if}
              </span>
            </div>
          {/if}

          <div class="kv">
            <span class="k faint">Connection</span>
            <span class="v">
              <span class="conn-dot {stream.conn}" aria-hidden="true"></span>
              <span class="mono">{stream.conn}</span>
              <span class="faint small">· {stream.status}</span>
              {#if stream.readonly}
                <span class="pill">read-only</span>
              {/if}
            </span>
          </div>

          <div class="kv">
            <span class="k faint">Subagents</span>
            <span class="v row-v">
              <Bot size={12} class="faint" aria-hidden="true" />
              <span class="mono num">{stream.subagents.length}</span>
            </span>
          </div>
        </div>
      </div>

      {#if onopenmodel || onopenmcp || oncompact}
        <div class="sec">
          <div class="sec-hdr">Quick actions</div>
          <div class="quick-row">
            {#if onopenmodel}
              <button
                type="button"
                class="btn sm"
                onclick={() => {
                  onclose();
                  onopenmodel();
                }}
              >
                <Sparkles size={12} aria-hidden="true" />Switch model
              </button>
            {/if}
            {#if onopenmcp}
              <button
                type="button"
                class="btn sm"
                onclick={() => {
                  onclose();
                  onopenmcp();
                }}
              >
                <Plug size={12} aria-hidden="true" />MCP servers
              </button>
            {/if}
            {#if oncompact}
              <button
                type="button"
                class="btn sm"
                onclick={() => {
                  onclose();
                  oncompact();
                }}
              >
                <Minimize2 size={12} aria-hidden="true" />Compact context
              </button>
            {/if}
          </div>
        </div>
      {/if}
    {:else}
      <!-- Cost & Context tab -->
      <div class="sec">
        <div class="sec-head-row">
          <span class="sec-hdr m0">Context window</span>
          <div class="row">
            <span class="mono num small">
              {formatTokens(stream.contextUsed)}
              {#if effectiveContextLimit > 0}
                <span class="faint">/ {formatTokens(effectiveContextLimit)} ({Math.round(contextPct)}%)</span>
              {/if}
            </span>
            {#if oncompact}
              <button
                type="button"
                class="btn sm"
                onclick={() => {
                  onclose();
                  oncompact();
                }}
              >
                <Minimize2 size={11} aria-hidden="true" />Compact
              </button>
            {/if}
          </div>
        </div>
        <div
          class="bar-track"
          role="progressbar"
          aria-label="Context window usage"
          aria-valuenow={Math.round(contextPct)}
          aria-valuemin={0}
          aria-valuemax={100}
        >
          <div class="bar-fill" data-tone={contextTone} style={`width: ${contextPct.toFixed(1)}%`}></div>
        </div>

        <div class="stat-grid">
          <div class="stat-box">
            <span class="faint tiny">Session cost</span>
            <strong class="mono num">{formatCost(stream.costUsd)}</strong>
          </div>
          <div class="stat-box">
            <span class="faint tiny">Input / Output</span>
            <strong class="mono num">{formatTokens(stream.tokensIn)} / {formatTokens(stream.tokensOut)}</strong>
          </div>
          <div class="stat-box">
            <span class="faint tiny">Cache read / write</span>
            <strong class="mono num">{formatTokens(stream.cacheRead)} / {formatTokens(stream.cacheWrite)}</strong>
          </div>
          <div class="stat-box">
            <span class="faint tiny">Cache hit</span>
            <strong class="mono num">{cacheHitPct === null ? '—' : `${cacheHitPct}%`}</strong>
          </div>
        </div>
      </div>

      <div class="sec">
        <div class="sec-hdr">Workspace usage</div>
        {#if loadingUsage && !usage}
          <p class="faint small m0">Loading usage &amp; quotas…</p>
        {:else if usageError && !usage}
          <p class="err-text small m0">{usageError}</p>
        {:else if usage}
          <div class="stat-grid">
            <div class="stat-box">
              <span class="faint tiny">Today ({usage.sessions_today} sess)</span>
              <strong class="mono num">{formatCost(usage.today_usd)}</strong>
            </div>
            <div class="stat-box">
              <span class="faint tiny">7 days</span>
              <strong class="mono num">{formatCost(usage.week_usd)}</strong>
            </div>
            <div class="stat-box">
              <span class="faint tiny">All-time</span>
              <strong class="mono num">{formatCost(usage.total_usd)}</strong>
            </div>
            {#if usage.openrouter_remaining_usd !== null}
              <div class="stat-box">
                <span class="faint tiny">OpenRouter credit</span>
                <strong class="mono num ok-text">{formatCost(usage.openrouter_remaining_usd)}</strong>
              </div>
            {/if}
          </div>
        {/if}

        <div class="sub-block">
          <div class="sec-head-row">
            <span class="sec-hdr m0">CLI &amp; API Quotas</span>
            <button
              type="button"
              class="btn sm ghost"
              disabled={loadingUsage}
              onclick={() => void refreshNow()}
            >
              <RefreshCw size={11} class={loadingUsage ? 'spin' : ''} aria-hidden="true" />
              {loadingUsage ? 'Refreshing…' : 'Refresh'}
            </button>
          </div>
          {#if orderedQuotas.length > 0}
            <div class="quota-list">
              {#each orderedQuotas as q (q.provider_id)}
                {@const isActive = q.provider_id === activeQuotaProviderId}
                {@const tone = quotaTone(q.status, quotaMaxPct(q))}
                <div class="quota-card" class:active={isActive}>
                  <div class="quota-head">
                    <span class="row-v">
                      <strong class="small">{q.display_name || providerDisplayName(q.provider_id)}</strong>
                      {#if isActive}
                        <span class="pill active-pill">Active</span>
                      {/if}
                      {#if q.plan_type}
                        <span class="pill">{q.plan_type}</span>
                      {/if}
                    </span>
                    <span class="status-pill {tone}">{quotaStatusLabel(q.status)}</span>
                  </div>
                  {#if (q.windows ?? []).length > 0}
                    <div class="win-list">
                      {#each q.windows ?? [] as w, i (`${w.label}:${i}`)}
                        {@const pct = clampQuotaPct(w.used_percent)}
                        {@const wTone = quotaTone(
                          q.status.toLowerCase() === 'rejected' || q.status.toLowerCase() === 'limited'
                            ? q.status
                            : '',
                          pct,
                        )}
                        {@const resetText = formatQuotaReset(w.resets_at)}
                        <div class="win-row">
                          <div class="win-meta">
                            <span class="tiny">{w.label}</span>
                            <span class="mono num tiny">
                              <span class="pct-{wTone}">{Math.round(pct)}%</span>
                              {#if resetText}
                                <span class="faint">· {resetText}</span>
                              {/if}
                            </span>
                          </div>
                          <div
                            class="bar-track sm"
                            role="progressbar"
                            aria-label={`${q.display_name || q.provider_id} ${w.label}`}
                            aria-valuenow={Math.round(pct)}
                            aria-valuemin={0}
                            aria-valuemax={100}
                          >
                            <div
                              class="bar-fill"
                              data-tone={wTone}
                              style={`width: ${pct.toFixed(1)}%`}
                            ></div>
                          </div>
                        </div>
                      {/each}
                    </div>
                  {/if}
                  {#if q.balance_usd !== null || q.limit_usd !== null || q.usage_daily_usd !== null || q.usage_weekly_usd !== null}
                    <div class="quota-nums mono num tiny faint">
                      {#if q.balance_usd !== null}
                        <span>Balance {formatCost(q.balance_usd)}{q.limit_usd !== null ? ` / ${formatCost(q.limit_usd)}` : ''}</span>
                      {:else if q.limit_usd !== null}
                        <span>Limit {formatCost(q.limit_usd)}</span>
                      {/if}
                      {#if q.usage_daily_usd !== null}
                        <span>Today {formatCost(q.usage_daily_usd)}</span>
                      {/if}
                      {#if q.usage_weekly_usd !== null}
                        <span>Week {formatCost(q.usage_weekly_usd)}</span>
                      {/if}
                    </div>
                  {/if}
                  {#if q.detail}
                    <p class="faint tiny m0">{q.detail}</p>
                  {/if}
                </div>
              {/each}
            </div>
          {:else}
            <div class="quota-card quota-empty">
              <p class="faint small m0">
                No CLI rate-limit data yet. Antigravity, Claude Code &amp; Codex probe automatically; OpenRouter reports when an API key is set.
              </p>
              <div>
                <button
                  type="button"
                  class="btn sm"
                  disabled={loadingUsage}
                  onclick={() => void refreshNow()}
                >
                  <RefreshCw size={11} class={loadingUsage ? 'spin' : ''} aria-hidden="true" />
                  {loadingUsage ? 'Refreshing…' : 'Refresh limits'}
                </button>
              </div>
            </div>
          {/if}
        </div>

        {#if usage && (usage.providers ?? []).length > 0}
          <div class="sub-block">
            <div class="sec-hdr">Per-provider spend</div>
            <div class="prov-list">
              {#each usage.providers ?? [] as p (`${p.provider_id}:${p.engine_kind}`)}
                <div class="prov-row">
                  <span class="prov-left ellipsis">
                    <span class="small ellipsis">{providerDisplayName(p.provider_id)}</span>
                    <span class="pill mono">{p.engine_kind}</span>
                  </span>
                  <span class="prov-right mono num tiny">
                    <span>{formatCost(p.today_usd)}</span>
                    <span class="faint">/ {formatCost(p.total_usd)}</span>
                    <span
                      class="faint"
                      title={`In ${formatTokens(p.tokens_in)} · Out ${formatTokens(p.tokens_out)} · Cache read ${formatTokens(p.cache_read_tokens)} · Cache write ${formatTokens(p.cache_write_tokens)}`}
                    >· {formatTokens(providerTotalTokens(p))} tok</span>
                  </span>
                </div>
              {/each}
            </div>
          </div>
        {/if}
      </div>
    {/if}
  </div>

  <footer class="foot">
    <span
      class="faint small mono num"
      title={`In ${formatTokens(stream.tokensIn)} · Out ${formatTokens(stream.tokensOut)} · Cache read ${formatTokens(stream.cacheRead)} · Cache write ${formatTokens(stream.cacheWrite)}`}
    >
      {formatTokens(sessionTotalTokens(stream))} tok · {formatCost(stream.costUsd)}
    </span>
    <span class="faint small">
      {tab === 'overview' ? '/cost for quotas & spend' : '/status for session details'}
    </span>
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
  .top-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 7px 10px;
    border-bottom: 1px solid var(--border);
    flex: none;
  }
  .tabs {
    display: flex;
    align-items: center;
    gap: 4px;
  }
  .tab-pill {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 24px;
    padding: 0 9px;
    border: 1px solid var(--border);
    border-radius: 999px;
    background: transparent;
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
    cursor: pointer;
  }
  .tab-pill:hover {
    background: var(--panel-2);
    color: var(--text);
  }
  .tab-pill.active {
    background: var(--selected);
    border-color: var(--focus);
    color: var(--text);
    font-weight: 600;
  }
  .top-right {
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .scroll {
    flex: 1;
    overflow: auto;
    padding: 10px;
    display: grid;
    gap: 12px;
    align-content: start;
  }
  .sec {
    display: grid;
    gap: 8px;
  }
  .sec-hdr {
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--text-3);
  }
  .sec-head-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .m0 {
    margin: 0;
  }
  .kv-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px 12px;
  }
  .kv {
    display: grid;
    gap: 2px;
    min-width: 0;
  }
  .kv.full {
    grid-column: 1 / -1;
  }
  .k {
    font-size: 11px;
  }
  .v {
    font-size: 12.5px;
    color: var(--text);
    display: inline-flex;
    align-items: center;
    gap: 5px;
    min-width: 0;
  }
  .row-v {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    min-width: 0;
  }
  .pill {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    font-size: 10.5px;
    padding: 1px 6px;
    border-radius: 999px;
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
    white-space: nowrap;
  }
  .active-pill {
    background: var(--selected);
    border-color: var(--focus);
    color: var(--text);
    font-weight: 600;
  }
  .conn-dot {
    width: 7px;
    height: 7px;
    border-radius: 999px;
    background: var(--idle);
    flex: none;
  }
  .conn-dot.open {
    background: var(--completed);
  }
  .conn-dot.connecting,
  .conn-dot.reconnecting {
    background: var(--waiting);
  }
  .conn-dot.exited,
  .conn-dot.closed {
    background: var(--detached);
  }
  .quick-row {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .bar-track {
    height: 7px;
    border-radius: 999px;
    background: var(--panel-3);
    overflow: hidden;
  }
  .bar-track.sm {
    height: 5px;
  }
  .bar-fill {
    height: 100%;
    border-radius: 999px;
    background: var(--completed);
    transition: width 0.2s ease;
  }
  .bar-fill[data-tone='warn'] {
    background: var(--waiting);
  }
  .bar-fill[data-tone='crit'] {
    background: var(--failed);
  }
  .stat-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 6px;
  }
  .stat-box {
    padding: 6px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    display: grid;
    gap: 2px;
  }
  .stat-box strong {
    font-size: 12.5px;
  }
  .tiny {
    font-size: 11px;
  }
  .ok-text {
    color: var(--completed);
  }
  .err-text {
    color: var(--failed);
  }
  .sub-block {
    display: grid;
    gap: 6px;
    margin-top: 4px;
  }
  .quota-list {
    display: grid;
    gap: 6px;
  }
  .quota-card {
    padding: 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    display: grid;
    gap: 6px;
  }
  .quota-card.active {
    border-color: color-mix(in srgb, var(--focus) 45%, var(--border));
  }
  .quota-empty {
    gap: 8px;
  }
  .quota-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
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
  .status-pill.crit {
    background: var(--failed-bg);
    color: var(--failed);
  }
  .win-list {
    display: grid;
    gap: 5px;
  }
  .win-row {
    display: grid;
    gap: 3px;
  }
  .win-meta {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .pct-ok {
    color: var(--text);
  }
  .pct-warn {
    color: var(--waiting);
  }
  .pct-crit {
    color: var(--failed);
  }
  .quota-nums {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
  .prov-list {
    display: grid;
    gap: 4px;
  }
  .prov-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 4px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
  }
  .prov-left {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }
  .prov-right {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    flex: none;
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
  :global(.spin) {
    animation: status-spin 0.9s linear infinite;
  }
  @keyframes status-spin {
    to {
      transform: rotate(360deg);
    }
  }
</style>
