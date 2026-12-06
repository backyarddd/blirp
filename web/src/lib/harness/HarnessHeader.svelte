<script lang="ts">
  import Bot from '@lucide/svelte/icons/bot';
  import Check from '@lucide/svelte/icons/check';
  import Command from '@lucide/svelte/icons/command';
  import Ellipsis from '@lucide/svelte/icons/ellipsis';
  import FileCode from '@lucide/svelte/icons/file-code';
  import FileDiff from '@lucide/svelte/icons/file-diff';
  import Gauge from '@lucide/svelte/icons/gauge';
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import ListTodo from '@lucide/svelte/icons/list-todo';
  import Minimize2 from '@lucide/svelte/icons/minimize-2';
  import PanelRightClose from '@lucide/svelte/icons/panel-right-close';
  import Plug from '@lucide/svelte/icons/plug';
  import ScrollText from '@lucide/svelte/icons/scroll-text';
  import SlidersHorizontal from '@lucide/svelte/icons/sliders-horizontal';
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import TerminalIcon from '@lucide/svelte/icons/terminal';
  import Webhook from '@lucide/svelte/icons/webhook';
  import type { Session } from '../api/types.gen';
  import { sessionStatusInfo, sessionTitle } from '../status';
  import { formatElapsed } from '../time';
  import type { ComposerPopup } from './commands';
  import { formatCost, type HarnessStreamStore } from './stream.svelte';
  import {
    formatCompactQuotaLabel,
    formatQuotaReset,
    quotaMaxPct,
    quotaTone,
    selectQuotaWindows,
    usageStore,
  } from './usage.svelte';

  export type DrawerTab = 'review' | 'agents' | 'board' | 'audit' | 'details' | 'file';

  interface Props {
    session: Session;
    stream: HarnessStreamStore;
    verbose: boolean;
    activeDrawer: DrawerTab | null;
    canSwitchModel?: boolean;
    hasOpenFile?: boolean;
    ontoggleverbose: () => void;
    ontoggledrawer: (tab: DrawerTab) => void;
    onopenmodelpicker?: () => void;
    onopenstatus?: (tab: 'overview' | 'cost') => void;
    onopenpopup?: (popup: ComposerPopup) => void;
    ontoggleterminal?: () => void;
    oncompact?: () => void;
    oncollapse: () => void;
  }

  let {
    session,
    stream,
    verbose,
    activeDrawer,
    canSwitchModel = true,
    hasOpenFile = false,
    ontoggleverbose,
    ontoggledrawer,
    onopenmodelpicker,
    onopenstatus,
    onopenpopup,
    ontoggleterminal,
    oncompact,
    oncollapse,
  }: Props = $props();

  let now = $state(Date.now());
  let menuOpen = $state(false);
  let menuAnchorEl: HTMLDivElement | undefined = $state();

  $effect(() => {
    if (!stream.isWorking) return;
    now = Date.now();
    const id = setInterval(() => {
      now = Date.now();
    }, 1000);
    return () => clearInterval(id);
  });

  $effect(() => usageStore.subscribe());

  function onWindowPointerDown(e: PointerEvent): void {
    if (!menuOpen) return;
    const t = e.target instanceof Node ? e.target : null;
    if (t && menuAnchorEl?.contains(t)) return;
    menuOpen = false;
  }

  function onWindowKeydown(e: KeyboardEvent): void {
    if (e.key === 'Escape' && menuOpen) {
      menuOpen = false;
    }
  }

  const activeProviderId = $derived(stream.providerId || session.provider_id || '');
  const activeModelId = $derived(stream.modelId || session.model_id || '');
  const activeQuota = $derived(usageStore.quotaForProvider(activeProviderId));
  const activeQuotaMaxPct = $derived(
    activeQuota ? quotaMaxPct(activeQuota, activeModelId) : 0,
  );
  const quotaBadgeTone = $derived(
    activeQuota ? quotaTone(activeQuota.status, activeQuotaMaxPct) : 'ok',
  );
  const showHeaderQuota = $derived(
    Boolean(activeQuota && (quotaBadgeTone !== 'ok' || activeQuotaMaxPct >= 50)),
  );
  const quotaLabel = $derived(
    activeQuota ? formatCompactQuotaLabel(activeQuota, activeModelId) : '',
  );
  const quotaTooltip = $derived.by(() => {
    if (!activeQuota) return 'Session usage, cost & CLI limits (/cost)';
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
    return `${parts.join(' · ')} · Click for limits & spend (/cost)`;
  });

  const statusMeta = $derived(
    sessionStatusInfo({ status: stream.status, stopped_by_user: session.stopped_by_user }),
  );
  const turnElapsed = $derived(
    stream.turnStartedAt !== null
      ? formatElapsed(Math.max(0, now - stream.turnStartedAt))
      : null,
  );
  const titleText = $derived(sessionTitle(session));
  const boardBadge = $derived(stream.board.filter((b) => b.status !== 'done').length);
  const hasLiveSubagent = $derived(
    stream.subagents.some((s) => s.status === 'working' || s.status === 'starting'),
  );

  function runMenu(fn?: () => void): void {
    menuOpen = false;
    fn?.();
  }
</script>

<svelte:window onpointerdown={onWindowPointerDown} onkeydown={onWindowKeydown} />

<header class="hdr" aria-label="Session workspace header">
  <div class="left">
    <span
      class="status-dot tone-{statusMeta.tone}"
      class:pulse={statusMeta.pulse}
      title={statusMeta.label}
      aria-label={statusMeta.label}
    ></span>

    <span class="sess-title ellipsis" title={titleText}>{titleText}</span>

    {#if session.branch || session.worktree}
      <span
        class="branch-tag mono ellipsis"
        title={session.worktree ? `Worktree: ${session.worktree}` : `Branch: ${session.branch}`}
      >
        <GitBranch size={11} aria-hidden="true" />
        <span class="ellipsis">{session.branch ?? 'worktree'}</span>
      </span>
    {/if}

    {#if stream.conn === 'reconnecting'}
      <span class="conn-tag warn">Reconnecting…</span>
    {:else if stream.conn === 'connecting'}
      <span class="conn-tag">Connecting…</span>
    {:else if stream.readonly}
      <span class="conn-tag">Read-only</span>
    {/if}
  </div>

  <div class="right">
    <button
      type="button"
      class="telemetry-btn tone-{quotaBadgeTone}"
      aria-label="Session telemetry and limits"
      title={quotaTooltip}
      onclick={() => onopenstatus?.('cost')}
    >
      {#if showHeaderQuota && quotaLabel}
        <Gauge size={12} aria-hidden="true" />
        <span class="num">{quotaLabel}</span>
        <span class="sep" aria-hidden="true">·</span>
      {/if}
      <span class="num">{formatCost(stream.costUsd)}</span>
      {#if stream.isWorking && turnElapsed}
        <span class="sep" aria-hidden="true">·</span>
        <span class="num working-time">{turnElapsed}</span>
      {/if}
    </button>

    <div class="seg-rail" role="toolbar" aria-label="Inspector drawers">
      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'review'}
        aria-pressed={activeDrawer === 'review'}
        onclick={() => ontoggledrawer('review')}
      >
        <FileDiff size={12} aria-hidden="true" />
        <span>Review</span>
        {#if stream.changedFilesCount > 0}
          <span class="cnt num">{stream.changedFilesCount}</span>
        {/if}
      </button>

      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'agents'}
        aria-pressed={activeDrawer === 'agents'}
        onclick={() => ontoggledrawer('agents')}
      >
        <Bot size={12} aria-hidden="true" />
        <span>Agents</span>
        {#if hasLiveSubagent}
          <span class="agent-live-dot" aria-hidden="true"></span>
        {/if}
        {#if stream.subagents.length > 0}
          <span class="cnt num">{stream.subagents.length}</span>
        {/if}
      </button>

      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'board'}
        aria-pressed={activeDrawer === 'board'}
        onclick={() => ontoggledrawer('board')}
      >
        <ListTodo size={12} aria-hidden="true" />
        <span>Board</span>
        {#if boardBadge > 0}
          <span class="cnt num">{boardBadge}</span>
        {/if}
      </button>

      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'audit'}
        aria-pressed={activeDrawer === 'audit'}
        onclick={() => ontoggledrawer('audit')}
      >
        <ScrollText size={12} aria-hidden="true" />
        <span>Audit</span>
        {#if stream.auditLog.length > 0}
          <span class="cnt num">{stream.auditLog.length}</span>
        {/if}
      </button>

      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'details'}
        aria-pressed={activeDrawer === 'details'}
        onclick={() => ontoggledrawer('details')}
      >
        <SlidersHorizontal size={12} aria-hidden="true" />
        <span>Details</span>
      </button>

      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'file'}
        aria-pressed={activeDrawer === 'file'}
        title={hasOpenFile ? 'Open file editor' : 'Browse workspace files'}
        onclick={() => ontoggledrawer('file')}
      >
        <FileCode size={12} aria-hidden="true" />
        <span>Files</span>
        {#if hasOpenFile}
          <span class="file-open-dot" aria-hidden="true"></span>
        {/if}
      </button>
    </div>

    {#if activeDrawer}
      <button
        type="button"
        class="hdr-icon-btn"
        title="Close inspector drawer"
        aria-label="Close inspector drawer"
        onclick={oncollapse}
      >
        <PanelRightClose size={14} aria-hidden="true" />
      </button>
    {/if}

    <div class="menu-anchor" bind:this={menuAnchorEl}>
      <button
        type="button"
        class="hdr-icon-btn"
        class:on={menuOpen}
        aria-haspopup="menu"
        aria-expanded={menuOpen}
        title="Session actions & view options"
        aria-label="Session actions"
        onclick={() => (menuOpen = !menuOpen)}
      >
        <Ellipsis size={14} aria-hidden="true" />
      </button>

      {#if menuOpen}
        <div class="hdr-menu" role="menu" aria-label="Session menu">
          <div class="menu-group">
            <button
              type="button"
              role="menuitemcheckbox"
              aria-checked={verbose}
              class="menu-item"
              onclick={() => runMenu(ontoggleverbose)}
            >
              <span class="menu-ico">
                {#if verbose}<Check size={12} aria-hidden="true" />{/if}
              </span>
              <span class="menu-label">Verbose tool stream</span>
              <kbd class="menu-kbd">/verbose</kbd>
            </button>
            <button
              type="button"
              role="menuitem"
              class="menu-item"
              onclick={() => runMenu(ontoggleterminal)}
            >
              <span class="menu-ico"><TerminalIcon size={12} aria-hidden="true" /></span>
              <span class="menu-label">Auxiliary terminal</span>
              <kbd class="menu-kbd">/terminal</kbd>
            </button>
          </div>

          <div class="menu-sep" role="separator"></div>

          <div class="menu-group">
            {#if canSwitchModel}
              <button
                type="button"
                role="menuitem"
                class="menu-item"
                onclick={() => runMenu(onopenmodelpicker)}
              >
                <span class="menu-ico"><Sparkles size={12} aria-hidden="true" /></span>
                <span class="menu-label">Switch model…</span>
                <kbd class="menu-kbd">Ctrl+M</kbd>
              </button>
            {/if}
            <button
              type="button"
              role="menuitem"
              class="menu-item"
              onclick={() => runMenu(() => onopenpopup?.({ kind: 'mcp' }))}
            >
              <span class="menu-ico"><Plug size={12} aria-hidden="true" /></span>
              <span class="menu-label">MCP servers…</span>
              <kbd class="menu-kbd">/mcp</kbd>
            </button>
            <button
              type="button"
              role="menuitem"
              class="menu-item"
              onclick={() => runMenu(() => onopenpopup?.({ kind: 'hooks' }))}
            >
              <span class="menu-ico"><Webhook size={12} aria-hidden="true" /></span>
              <span class="menu-label">Lifecycle hooks…</span>
              <kbd class="menu-kbd">/hooks</kbd>
            </button>
            <button
              type="button"
              role="menuitem"
              class="menu-item"
              onclick={() => runMenu(oncompact)}
            >
              <span class="menu-ico"><Minimize2 size={12} aria-hidden="true" /></span>
              <span class="menu-label">Compact context</span>
              <kbd class="menu-kbd">/compact</kbd>
            </button>
          </div>

          <div class="menu-sep" role="separator"></div>

          <div class="menu-group">
            <button
              type="button"
              role="menuitem"
              class="menu-item"
              onclick={() => runMenu(() => onopenstatus?.('cost'))}
            >
              <span class="menu-ico"><Gauge size={12} aria-hidden="true" /></span>
              <span class="menu-label">Usage & CLI limits…</span>
              <kbd class="menu-kbd">/cost</kbd>
            </button>
            <button
              type="button"
              role="menuitem"
              class="menu-item"
              onclick={() => runMenu(() => onopenpopup?.({ kind: 'help' }))}
            >
              <span class="menu-ico"><Command size={12} aria-hidden="true" /></span>
              <span class="menu-label">Command palette</span>
              <kbd class="menu-kbd">Ctrl+K</kbd>
            </button>
          </div>
        </div>
      {/if}
    </div>
  </div>
</header>

<style>
  .hdr {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 6px 14px;
    border-bottom: 1px solid var(--hairline-soft);
    background: var(--bg);
    height: 40px;
    flex: none;
    position: relative;
    z-index: 20;
  }
  .left {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
    flex: 1;
  }
  .right {
    display: flex;
    align-items: center;
    gap: 6px;
    flex: none;
  }
  .status-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex: none;
  }
  .status-dot.pulse {
    animation: pulse 1.6s ease-in-out infinite;
  }
  .tone-working { background: var(--working); }
  .tone-idle { background: var(--completed); }
  .tone-waiting { background: var(--waiting); }
  .tone-completed { background: var(--completed); }
  .tone-failed { background: var(--failed); }
  .tone-detached { background: var(--detached); }

  .sess-title {
    font-size: 13px;
    font-weight: 600;
    color: var(--text);
    min-width: 0;
    max-width: 340px;
  }
  .branch-tag {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    font-size: 11.5px;
    color: var(--text-3);
    padding: 1px 6px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    max-width: 160px;
    flex-shrink: 0;
  }
  .conn-tag {
    font-size: 11px;
    padding: 1px 7px;
    border-radius: var(--radius-xs);
    background: var(--idle-bg);
    color: var(--text-2);
    flex: none;
  }
  .conn-tag.warn {
    background: var(--waiting-bg);
    color: var(--waiting);
  }

  .telemetry-btn {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 26px;
    padding: 0 8px;
    border: 1px solid transparent;
    border-radius: var(--radius-sm);
    background: transparent;
    color: var(--text-3);
    font-size: 11.5px;
    white-space: nowrap;
    cursor: pointer;
    transition:
      background-color 0.12s ease,
      border-color 0.12s ease,
      color 0.12s ease;
  }
  .telemetry-btn:hover {
    background: var(--panel-2);
    border-color: var(--hairline-soft);
    color: var(--text);
  }
  .telemetry-btn.tone-warn {
    color: var(--waiting);
    background: var(--waiting-bg);
  }
  .telemetry-btn.tone-crit {
    color: var(--failed);
    background: var(--failed-bg);
  }
  .sep {
    opacity: 0.55;
  }
  .working-time {
    color: var(--working);
    font-weight: 600;
  }

  .seg-rail {
    display: inline-flex;
    align-items: center;
    gap: 2px;
    padding: 2px;
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    border: 1px solid var(--hairline-soft);
  }
  .seg-btn {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 24px;
    padding: 0 8px;
    border: 1px solid transparent;
    border-radius: calc(var(--radius-sm) - 2px);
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
  .seg-btn:hover {
    color: var(--text);
    background: color-mix(in srgb, var(--panel) 60%, transparent);
  }
  .seg-btn.on {
    background: var(--panel);
    border-color: var(--border);
    color: var(--text);
    font-weight: 600;
    box-shadow: var(--shadow);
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
  .seg-btn.on .cnt {
    background: var(--primary);
    color: var(--on-primary);
  }
  .agent-live-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--working);
    animation: pulse 1.4s ease-in-out infinite;
    flex: none;
  }
  .file-open-dot {
    width: 5px;
    height: 5px;
    border-radius: 50%;
    background: var(--focus);
    flex: none;
  }

  .hdr-icon-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 28px;
    height: 28px;
    padding: 0;
    border: 1px solid transparent;
    border-radius: var(--radius-sm);
    background: transparent;
    color: var(--text-2);
    cursor: pointer;
    transition:
      background-color 0.12s ease,
      border-color 0.12s ease,
      color 0.12s ease;
  }
  .hdr-icon-btn:hover,
  .hdr-icon-btn.on {
    background: var(--panel-2);
    border-color: var(--border);
    color: var(--text);
  }

  .menu-anchor {
    position: relative;
  }
  .hdr-menu {
    position: absolute;
    right: 0;
    top: calc(100% + 6px);
    z-index: 60;
    min-width: 230px;
    padding: 4px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    background: color-mix(in srgb, var(--panel) 96%, transparent);
    backdrop-filter: blur(12px);
    box-shadow: var(--shadow-lg);
    display: grid;
    gap: 2px;
  }
  .menu-group {
    display: grid;
    gap: 1px;
  }
  .menu-sep {
    height: 1px;
    background: var(--hairline-soft);
    margin: 3px 4px;
  }
  .menu-item {
    display: flex;
    align-items: center;
    gap: 8px;
    width: 100%;
    padding: 6px 8px;
    border: 0;
    border-radius: var(--radius-xs);
    background: transparent;
    color: var(--text);
    font-size: 12.5px;
    text-align: left;
    cursor: pointer;
    transition: background-color 0.1s ease;
  }
  .menu-item:hover {
    background: var(--selected);
  }
  .menu-ico {
    width: 14px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    color: var(--text-3);
    flex: none;
  }
  .menu-label {
    flex: 1;
    white-space: nowrap;
  }
  .menu-kbd {
    font: 10.5px var(--mono);
    color: var(--text-3);
    background: var(--panel-2);
    border: 1px solid var(--hairline-soft);
    border-radius: 3px;
    padding: 1px 5px;
  }
</style>
