<script lang="ts">
  import FileDiff from '@lucide/svelte/icons/file-diff';
  import Gauge from '@lucide/svelte/icons/gauge';
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import Layers from '@lucide/svelte/icons/layers';
  import ListTodo from '@lucide/svelte/icons/list-todo';
  import PanelRightClose from '@lucide/svelte/icons/panel-right-close';
  import ScrollText from '@lucide/svelte/icons/scroll-text';
  import SlidersHorizontal from '@lucide/svelte/icons/sliders-horizontal';
  import type { Session } from '../api/types.gen';
  import { sessionStatusInfo } from '../status';
  import { formatElapsed } from '../time';
  import {
    engineBadgeLabel,
    formatCost,
    type HarnessStreamStore,
  } from './stream.svelte';
  import {
    formatCompactQuotaLabel,
    formatQuotaReset,
    quotaMaxPct,
    quotaTone,
    selectQuotaWindows,
    usageStore,
  } from './usage.svelte';

  export type DrawerTab = 'review' | 'audit' | 'board' | 'details';

  interface Props {
    session: Session;
    stream: HarnessStreamStore;
    verbose: boolean;
    activeDrawer: DrawerTab | null;
    canSwitchModel?: boolean;
    ontoggleverbose: () => void;
    ontoggledrawer: (tab: DrawerTab) => void;
    onopenmodelpicker?: () => void;
    onopenstatus?: (tab: 'overview' | 'cost') => void;
    oncollapse: () => void;
  }

  let {
    session,
    stream,
    verbose,
    activeDrawer,
    canSwitchModel = true,
    ontoggleverbose,
    ontoggledrawer,
    onopenmodelpicker,
    onopenstatus,
    oncollapse,
  }: Props = $props();

  let now = $state(Date.now());
  $effect(() => {
    if (!stream.isWorking) return;
    now = Date.now();
    const id = setInterval(() => {
      now = Date.now();
    }, 1000);
    return () => clearInterval(id);
  });

  $effect(() => usageStore.subscribe());

  const activeProviderId = $derived(stream.providerId || session.provider_id || '');
  const activeModelId = $derived(stream.modelId || session.model_id || '');
  const activeQuota = $derived(usageStore.quotaForProvider(activeProviderId));
  const quotaBadgeTone = $derived(
    activeQuota ? quotaTone(activeQuota.status, quotaMaxPct(activeQuota, activeModelId)) : 'ok',
  );
  const quotaLabel = $derived(
    activeQuota
      ? formatCompactQuotaLabel(activeQuota, activeModelId)
      : usageStore.quotas.length > 0
        ? `Limits (${usageStore.quotas.length})`
        : 'Limits',
  );
  const quotaTooltip = $derived.by(() => {
    if (!activeQuota) {
      return usageStore.quotas.length > 0
        ? 'View CLI usage limits & quotas (/usage)'
        : 'View CLI usage limits & session cost (/usage)';
    }
    const name = activeQuota.display_name || activeQuota.provider_id;
    const parts: string[] = [name];
    const windows = selectQuotaWindows(activeQuota, activeModelId);
    if (windows.length > 0) {
      for (const w of windows) {
        const reset = formatQuotaReset(w.resets_at);
        const pct = Math.round(w.used_percent);
        parts.push(reset ? `${w.label}: ${pct}% (${reset})` : `${w.label}: ${pct}%`);
      }
    } else if (activeQuota.balance_usd !== null) {
      parts.push(`$${activeQuota.balance_usd.toFixed(2)} left`);
    } else if (activeQuota.detail) {
      parts.push(activeQuota.detail);
    } else {
      parts.push(activeQuota.status);
    }
    return `${parts.join(' · ')} · Click for all CLI limits (/usage)`;
  });

  const statusMeta = $derived(
    sessionStatusInfo({ status: stream.status, stopped_by_user: session.stopped_by_user }),
  );
  const turnElapsed = $derived(
    stream.turnStartedAt !== null
      ? formatElapsed(Math.max(0, now - stream.turnStartedAt))
      : '0s',
  );
  const engineLabel = $derived(
    engineBadgeLabel({
      engine_kind: session.engine_kind,
      provider_id: stream.providerId || session.provider_id,
    }),
  );
  const boardBadge = $derived(
    stream.board.filter((b) => b.status !== 'done').length + stream.subagents.length,
  );
</script>

<header class="hdr" aria-label="Harness status">
  <div class="left">
    <button
      type="button"
      class="pill-btn verb"
      aria-pressed={verbose}
      title={verbose ? 'Verbose stream: showing every tool call (click for compact)' : 'Compact stream: grouping read/search calls (click for verbose)'}
      onclick={ontoggleverbose}
    >
      <span
        class="dot tone-{statusMeta.tone}"
        class:pulse={statusMeta.pulse}
        aria-hidden="true"
      ></span>
      <span>{verbose ? 'Verbose' : 'Compact'}</span>
    </button>

    <button
      type="button"
      class="engine-badge"
      class:clickable-badge={canSwitchModel}
      disabled={!canSwitchModel}
      title={canSwitchModel ? 'Switch model or provider (Ctrl+M / /model)' : `${engineLabel}${stream.modelId ? ` · ${stream.modelId}` : ''}`}
      onclick={() => onopenmodelpicker?.()}
    >
      {engineLabel}{stream.modelId ? ` · ${stream.modelId}` : ''}
    </button>

    {#if session.branch || session.worktree}
      <span class="branch ellipsis" title={session.worktree ? `Worktree: ${session.worktree}` : `Branch: ${session.branch}`}>
        <GitBranch size={11} aria-hidden="true" />
        <span class="ellipsis">{session.branch ?? 'worktree'}</span>
      </span>
    {/if}

    <button
      type="button"
      class="metrics metrics-btn"
      aria-label="Session telemetry"
      title="View session cost, context & CLI quotas (/cost)"
      onclick={() => onopenstatus?.('cost')}
    >
      <span class="metric num" title="Session API cost">{formatCost(stream.costUsd)}</span>
      <span class="metric-dot" aria-hidden="true">·</span>
      <span
        class="metric num"
        class:active={stream.isWorking}
        title={stream.isWorking ? 'Active turn elapsed time' : 'Idle'}
      >
        {turnElapsed}
      </span>
    </button>

    <button
      type="button"
      class="quota-pill tone-{quotaBadgeTone}"
      class:subtle={!activeQuota}
      title={quotaTooltip}
      aria-label="CLI usage limits"
      onclick={() => onopenstatus?.('cost')}
    >
      <Gauge size={11} aria-hidden="true" />
      <span class="num">{quotaLabel}</span>
    </button>

    {#if stream.conn === 'reconnecting'}
      <span class="conn-pill warn">Reconnecting…</span>
    {:else if stream.conn === 'connecting'}
      <span class="conn-pill">Connecting…</span>
    {:else if stream.readonly}
      <span class="conn-pill">Read-only</span>
    {/if}
  </div>

  <div class="right" role="toolbar" aria-label="Inspector drawers">
    <button
      type="button"
      class="tab-btn"
      class:on={activeDrawer === 'review'}
      aria-pressed={activeDrawer === 'review'}
      onclick={() => ontoggledrawer('review')}
    >
      <FileDiff size={13} aria-hidden="true" />
      <span>Review</span>
      {#if stream.changedFilesCount > 0}
        <span class="cnt num">{stream.changedFilesCount}</span>
      {/if}
    </button>

    <button
      type="button"
      class="tab-btn"
      class:on={activeDrawer === 'audit'}
      aria-pressed={activeDrawer === 'audit'}
      onclick={() => ontoggledrawer('audit')}
    >
      <ScrollText size={13} aria-hidden="true" />
      <span>Audit</span>
      {#if stream.auditLog.length > 0}
        <span class="cnt num">{stream.auditLog.length}</span>
      {/if}
    </button>

    <button
      type="button"
      class="tab-btn"
      class:on={activeDrawer === 'board'}
      aria-pressed={activeDrawer === 'board'}
      onclick={() => ontoggledrawer('board')}
    >
      <ListTodo size={13} aria-hidden="true" />
      <span>Board</span>
      {#if boardBadge > 0}
        <span class="cnt num">{boardBadge}</span>
      {/if}
    </button>

    <button
      type="button"
      class="tab-btn"
      class:on={activeDrawer === 'details'}
      aria-pressed={activeDrawer === 'details'}
      onclick={() => ontoggledrawer('details')}
    >
      <SlidersHorizontal size={13} aria-hidden="true" />
      <span>Details</span>
    </button>

    <button
      type="button"
      class="tab-btn collapse-btn"
      title={activeDrawer ? 'Close drawer' : 'Toggle compact stream'}
      aria-label={activeDrawer ? 'Close drawer' : 'Toggle compact stream'}
      onclick={oncollapse}
    >
      {#if activeDrawer}
        <PanelRightClose size={13} aria-hidden="true" />
      {:else}
        <Layers size={13} aria-hidden="true" />
      {/if}
    </button>
  </div>
</header>

<style>
  .hdr {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 7px 16px;
    border-bottom: 1px solid var(--hairline-soft);
    background: var(--bg);
    min-height: 38px;
    flex: none;
    overflow-x: auto;
    scrollbar-width: none;
  }
  .hdr::-webkit-scrollbar {
    display: none;
  }
  .left,
  .right {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    flex-shrink: 0;
  }
  .pill-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 24px;
    padding: 0 9px;
    border: 1px solid var(--border);
    border-radius: 999px;
    background: var(--panel);
    color: var(--text);
    font-size: 12px;
    font-weight: 500;
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease;
  }
  .pill-btn:hover {
    border-color: var(--border-strong);
    background: var(--panel-2);
  }
  .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex: none;
  }
  .dot.pulse {
    animation: pulse 1.6s ease-in-out infinite;
  }
  .tone-working {
    background: var(--working);
  }
  .tone-idle {
    background: var(--completed);
  }
  .tone-waiting {
    background: var(--waiting);
  }
  .tone-completed {
    background: var(--completed);
  }
  .tone-failed {
    background: var(--failed);
  }
  .tone-detached {
    background: var(--detached);
  }
  .metrics {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 24px;
    padding: 0 8px;
    border-radius: 999px;
    background: var(--panel-2);
    border: 1px solid var(--hairline-soft);
  }
  .metrics-btn {
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease;
  }
  .metrics-btn:hover {
    border-color: var(--border-strong);
    background: var(--panel);
  }
  .metric-dot {
    color: var(--text-3);
    font-size: 11px;
  }
  .metric {
    font-size: 11.5px;
    color: var(--text-2);
    white-space: nowrap;
  }
  .metric.active {
    color: var(--working);
    font-weight: 600;
  }
  .quota-pill {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 24px;
    padding: 0 8px;
    border-radius: 999px;
    background: var(--panel-2);
    border: 1px solid var(--hairline-soft);
    color: var(--text-2);
    font-size: 11.5px;
    white-space: nowrap;
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease,
      color 0.12s ease;
  }
  .quota-pill:hover {
    border-color: var(--border-strong);
    background: var(--panel);
    color: var(--text);
  }
  .quota-pill.subtle {
    color: var(--text-3);
  }
  .quota-pill.subtle:hover {
    color: var(--text-2);
  }
  .quota-pill.tone-warn {
    border-color: color-mix(in srgb, var(--waiting) 45%, var(--border));
    background: var(--waiting-bg);
    color: var(--waiting);
  }
  .quota-pill.tone-crit {
    border-color: color-mix(in srgb, var(--failed) 50%, var(--border));
    background: var(--failed-bg);
    color: var(--failed);
  }
  .branch {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    max-width: 170px;
    height: 24px;
    padding: 0 8px;
    border-radius: 999px;
    background: var(--panel);
    border: 1px solid var(--border);
    color: var(--text-2);
    font-size: 11.5px;
  }
  .engine-badge {
    display: inline-flex;
    align-items: center;
    height: 24px;
    padding: 0 9px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--panel);
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
    max-width: 240px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .engine-badge:disabled {
    cursor: default;
    opacity: 0.85;
  }
  .clickable-badge {
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease,
      color 0.12s ease;
  }
  .clickable-badge:hover {
    border-color: var(--border-strong);
    background: var(--panel-2);
    color: var(--text);
  }
  .conn-pill {
    font-size: 11px;
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--idle-bg);
    color: var(--text-2);
  }
  .conn-pill.warn {
    background: var(--waiting-bg);
    color: var(--waiting);
  }
  .tab-btn {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 26px;
    padding: 0 9px;
    border: 1px solid transparent;
    border-radius: var(--radius-sm);
    background: transparent;
    color: var(--text-2);
    font-size: 12px;
    font-weight: 500;
    cursor: pointer;
    white-space: nowrap;
    transition:
      background-color 0.12s ease,
      color 0.12s ease,
      border-color 0.12s ease;
  }
  .tab-btn:hover {
    background: var(--panel-2);
    color: var(--text);
  }
  .tab-btn.on {
    background: var(--panel);
    border-color: var(--border-strong);
    color: var(--text);
    font-weight: 600;
    box-shadow: var(--shadow);
  }
  .cnt {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 16px;
    height: 16px;
    padding: 0 4px;
    border-radius: 999px;
    background: var(--panel-3);
    color: var(--text-2);
    font-size: 10.5px;
    font-weight: 600;
  }
  .tab-btn.on .cnt {
    background: var(--primary);
    color: var(--on-primary);
  }
  .collapse-btn {
    padding: 0 6px;
    border-color: var(--border);
    background: var(--panel);
  }
  .collapse-btn:hover {
    border-color: var(--border-strong);
    background: var(--panel-2);
  }
</style>
