<script lang="ts">
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import Minus from '@lucide/svelte/icons/minus';
  import type { Session } from '../api/types.gen';
  import { sessionStatusInfo } from '../status';
  import { formatElapsed } from '../time';
  import {
    engineBadgeLabel,
    formatCost,
    type HarnessStreamStore,
  } from './stream.svelte';

  export type DrawerTab = 'review' | 'audit' | 'board' | 'details';

  interface Props {
    session: Session;
    stream: HarnessStreamStore;
    verbose: boolean;
    activeDrawer: DrawerTab | null;
    ontoggleverbose: () => void;
    ontoggledrawer: (tab: DrawerTab) => void;
    onopenmodelpicker?: () => void;
    oncollapse: () => void;
  }

  let {
    session,
    stream,
    verbose,
    activeDrawer,
    ontoggleverbose,
    ontoggledrawer,
    onopenmodelpicker,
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
      title={verbose ? 'Verbose stream: showing every tool call (click for compact)' : 'Compact stream: grouping read/search calls (click for full)'}
      onclick={ontoggleverbose}
    >
      <span
        class="dot tone-{statusMeta.tone}"
        class:pulse={statusMeta.pulse}
        aria-hidden="true"
      ></span>
      <span class="mono">{verbose ? 'full' : 'compact'}</span>
    </button>

    <span class="sep" aria-hidden="true">·</span>

    <span class="metric mono num" title="Session API cost">{formatCost(stream.costUsd)}</span>

    <span class="sep" aria-hidden="true">·</span>

    <span
      class="metric mono num"
      class:active={stream.isWorking}
      title={stream.isWorking ? 'Active turn elapsed time' : 'Idle'}
    >
      {turnElapsed}
    </span>

    {#if session.branch || session.worktree}
      <span class="branch mono ellipsis" title={session.worktree ? `Worktree: ${session.worktree}` : `Branch: ${session.branch}`}>
        <GitBranch size={11} aria-hidden="true" />
        <span class="ellipsis">{session.branch ?? 'worktree'}</span>
      </span>
    {/if}

    <button
      type="button"
      class="engine-badge mono clickable-badge"
      title="Switch model or provider (Ctrl+M / /model)"
      onclick={() => onopenmodelpicker?.()}
    >
      {engineLabel}{stream.modelId ? ` · ${stream.modelId}` : ''}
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
      <span>Review</span>
      {#if stream.changedFilesCount > 0}
        <span class="cnt mono num">{stream.changedFilesCount}</span>
      {/if}
    </button>

    <button
      type="button"
      class="tab-btn"
      class:on={activeDrawer === 'audit'}
      aria-pressed={activeDrawer === 'audit'}
      onclick={() => ontoggledrawer('audit')}
    >
      <span>Audit</span>
      {#if stream.auditLog.length > 0}
        <span class="cnt mono num">{stream.auditLog.length}</span>
      {/if}
    </button>

    <button
      type="button"
      class="tab-btn"
      class:on={activeDrawer === 'board'}
      aria-pressed={activeDrawer === 'board'}
      onclick={() => ontoggledrawer('board')}
    >
      <span>Board</span>
      {#if boardBadge > 0}
        <span class="cnt mono num">{boardBadge}</span>
      {/if}
    </button>

    <button
      type="button"
      class="tab-btn"
      class:on={activeDrawer === 'details'}
      aria-pressed={activeDrawer === 'details'}
      onclick={() => ontoggledrawer('details')}
    >
      <span>Details</span>
    </button>

    <button
      type="button"
      class="tab-btn collapse-btn"
      title={activeDrawer ? 'Close drawer' : 'Toggle compact stream'}
      aria-label={activeDrawer ? 'Close drawer' : 'Toggle compact stream'}
      onclick={oncollapse}
    >
      <Minus size={12} aria-hidden="true" />
    </button>
  </div>
</header>

<style>
  .hdr {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 5px 10px;
    border-bottom: 1px solid var(--border);
    background: var(--panel-2);
    min-height: 32px;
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
    height: 22px;
    padding: 0 8px;
    border: 1px solid var(--border);
    border-radius: 999px;
    background: var(--panel);
    color: var(--text);
    font-size: 11.5px;
    font-weight: 500;
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease;
  }
  .pill-btn:hover {
    border-color: var(--border-strong);
    background: var(--panel-3);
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
  .sep {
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
  .branch {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    max-width: 170px;
    height: 20px;
    padding: 0 7px;
    border-radius: var(--radius-xs);
    background: var(--panel);
    border: 1px solid var(--border);
    color: var(--text-2);
    font-size: 11px;
  }
  .engine-badge {
    display: inline-flex;
    align-items: center;
    height: 20px;
    padding: 0 7px;
    border-radius: var(--radius-xs);
    border: 1px solid var(--border);
    background: var(--panel-3);
    color: var(--text-2);
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.02em;
    max-width: 220px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .clickable-badge {
    cursor: pointer;
    transition: border-color 0.1s ease, color 0.1s ease;
  }
  .clickable-badge:hover {
    border-color: var(--border-strong);
    color: var(--text);
  }
  .conn-pill {
    font-size: 11px;
    padding: 1px 7px;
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
    height: 22px;
    padding: 0 8px;
    border: 1px solid transparent;
    border-radius: var(--radius-xs);
    background: transparent;
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
    cursor: pointer;
    white-space: nowrap;
    transition:
      background-color 0.1s ease,
      color 0.1s ease,
      border-color 0.1s ease;
  }
  .tab-btn:hover {
    background: var(--panel);
    color: var(--text);
  }
  .tab-btn.on {
    background: var(--panel);
    border-color: var(--border-strong);
    color: var(--text);
    font-weight: 600;
  }
  .cnt {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 15px;
    height: 15px;
    padding: 0 4px;
    border-radius: 999px;
    background: var(--panel-3);
    color: var(--text-2);
    font-size: 10px;
    font-weight: 600;
  }
  .tab-btn.on .cnt {
    background: var(--focus);
    color: #fff;
  }
  .collapse-btn {
    padding: 0 5px;
    border-color: var(--border);
  }
</style>
