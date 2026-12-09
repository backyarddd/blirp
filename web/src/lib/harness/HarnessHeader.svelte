<script lang="ts">
  import Bot from '@lucide/svelte/icons/bot';
  import Brain from '@lucide/svelte/icons/brain';
  import Check from '@lucide/svelte/icons/check';
  import ChevronLeft from '@lucide/svelte/icons/chevron-left';
  import Command from '@lucide/svelte/icons/command';
  import Ellipsis from '@lucide/svelte/icons/ellipsis';
  import FileCode from '@lucide/svelte/icons/file-code';
  import FileDiff from '@lucide/svelte/icons/file-diff';
  import Gauge from '@lucide/svelte/icons/gauge';
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import GitFork from '@lucide/svelte/icons/git-fork';
  import ListTodo from '@lucide/svelte/icons/list-todo';
  import Menu from '@lucide/svelte/icons/menu';
  import Minimize2 from '@lucide/svelte/icons/minimize-2';
  import PanelRightClose from '@lucide/svelte/icons/panel-right-close';
  import Play from '@lucide/svelte/icons/play';
  import Plug from '@lucide/svelte/icons/plug';
  import ScrollText from '@lucide/svelte/icons/scroll-text';
  import SlidersHorizontal from '@lucide/svelte/icons/sliders-horizontal';
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import Square from '@lucide/svelte/icons/square';
  import TerminalIcon from '@lucide/svelte/icons/terminal';
  import Webhook from '@lucide/svelte/icons/webhook';
  import X from '@lucide/svelte/icons/x';
  import type { Session } from '../api/types.gen';
  import { sessionActions } from '../actions';
  import { app } from '../app.svelte';
  import MachineBadge from '../components/MachineBadge.svelte';
  import { handoffPendingLabel } from '../handoff';
  import { actionEnv, resumeSession, sessionOps, stopSession } from '../manage';
  import { isSeparator, tidy } from '../menu';
  import { isMac } from '../prefs';
  import { shortcutLabel } from '../shortcuts';
  import { canResume, isLive, sessionStatusInfo, sessionTitle } from '../status';
  import { formatElapsed } from '../time';
  import type { ComposerPopup } from './commands';
  import { formatCost, formatMinSec, formatTokens, type HarnessStreamStore } from './stream.svelte';
  import {
    formatCompactQuotaLabel,
    formatQuotaReset,
    quotaMaxPct,
    quotaTone,
    selectQuotaWindows,
    usageStore,
  } from './usage.svelte';

  export type DrawerTab = 'review' | 'agents' | 'board' | 'audit' | 'details' | 'file';

  export interface UnifiedHeaderProps {
    projectName: string;
    projectHref: string | null;
    onopensidebar: () => void;
    onclose: () => void;
  }

  interface Props {
    session: Session;
    stream: HarnessStreamStore;
    verbose: boolean;
    activeDrawer: DrawerTab | null;
    canSwitchModel?: boolean;
    hasOpenFile?: boolean;
    unifiedHeader?: UnifiedHeaderProps;
    isChildSession?: boolean;
    parentSession?: Session | null;
    onbacktoparent?: () => void;
    onstopchild?: () => void;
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
    unifiedHeader,
    isChildSession = false,
    parentSession = null,
    onbacktoparent,
    onstopchild,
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
  const showHeaderQuota = $derived(Boolean(activeQuota && quotaBadgeTone !== 'ok'));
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
  const hasLiveSubagent = $derived(stream.runningSubagentsCount > 0);

  function shortModelLabel(raw: string): string {
    const trimmed = raw.trim();
    if (!trimmed) return '';
    const noPrefix = trimmed.includes('/') ? trimmed.slice(trimmed.lastIndexOf('/') + 1) : trimmed;
    return noPrefix.replace(/-\d{8}$/, '');
  }

  const childStatus = $derived.by((): 'running' | 'done' | 'failed' | 'stopped' => {
    if (stream.status === 'working' || stream.status === 'starting' || stream.status === 'waiting') {
      return 'running';
    }
    if (stream.status === 'failed') return 'failed';
    if (stream.status === 'detached' || session.stopped_by_user) return 'stopped';
    return 'done';
  });
  const parentTitle = $derived(parentSession ? sessionTitle(parentSession) : 'Parent');
  const childDescription = $derived(session.title?.trim() || sessionTitle(session));
  const childAgentType = $derived(
    session.agent_type?.trim() || session.agent.replace(/^subagent:/, ''),
  );
  const childModelLabel = $derived(shortModelLabel(activeModelId));
  const childElapsed = $derived.by(() => {
    const start = session.started_at;
    if (!start) return '0:00';
    const end =
      childStatus === 'running'
        ? now
        : (session.ended_at ?? session.last_activity_at ?? now);
    return formatMinSec(Math.max(0, end - start));
  });
  const childTokens = $derived(
    stream.tokensIn + stream.tokensOut + stream.cacheRead + stream.cacheWrite,
  );
  const canControlChild = $derived(
    isLive(stream.status) && app.control && !stream.readonly && session.origin !== 'external',
  );

  const live = $derived(isLive(session.status));
  const resumable = $derived(canResume(session));
  const handingOff = $derived(app.handoffFrom.has(session.id));

  let busy = $state(false);
  async function handleStop(): Promise<void> {
    if (busy) return;
    busy = true;
    try {
      await stopSession(session);
    } finally {
      busy = false;
    }
  }
  async function handleResume(): Promise<void> {
    if (busy) return;
    busy = true;
    try {
      await resumeSession(session);
    } finally {
      busy = false;
    }
  }

  const MENU_EXCLUDED_LABELS = new Set([
    'Stop',
    'Resume',
    'Start new session from this session',
    'Continue in…',
  ]);
  const extraSessionActions = $derived(
    unifiedHeader && menuOpen
      ? tidy(
          sessionActions(session, actionEnv(), sessionOps).filter(
            (item) => isSeparator(item) || !MENU_EXCLUDED_LABELS.has(item.label),
          ),
        )
      : [],
  );

  function runMenu(fn?: () => void): void {
    menuOpen = false;
    fn?.();
  }
</script>

<svelte:window onpointerdown={onWindowPointerDown} onkeydown={onWindowKeydown} />

{#if isChildSession}
<header class="hdr child-hdr" aria-label="Subagent session header">
  <div class="child-left">
    <button
      type="button"
      class="child-back-btn"
      title="Back to {parentTitle}"
      onclick={onbacktoparent}
    >
      <ChevronLeft size={14} class="child-back-ico" aria-hidden="true" />
      <span class="child-parent ellipsis">{parentTitle}</span>
      <span class="child-slash" aria-hidden="true">/</span>
      <span class="child-title ellipsis">{childDescription}</span>
    </button>
  </div>

  <div class="child-right">
    <span class="child-status st-{childStatus}">
      {#if childStatus === 'running'}
        <span class="child-dot pulse" aria-hidden="true"></span>
        <span class="child-st-lbl">running</span>
      {:else if childStatus === 'done'}
        <span class="child-glyph done" aria-hidden="true">✓</span>
        <span class="child-st-lbl">done</span>
      {:else if childStatus === 'failed'}
        <span class="child-glyph failed" aria-hidden="true">×</span>
        <span class="child-st-lbl">failed</span>
      {:else}
        <span class="child-glyph stopped" aria-hidden="true"></span>
        <span class="child-st-lbl">stopped</span>
      {/if}
    </span>

    {#if childAgentType}
      <span class="child-meta mono">{childAgentType}</span>
    {/if}
    {#if childModelLabel}
      <span class="child-meta mono ellipsis child-model" title={activeModelId}>{childModelLabel}</span>
    {/if}
    <span class="child-meta mono num">{childElapsed}</span>
    <span class="child-meta mono num">{formatTokens(childTokens)} tok</span>

    {#if canControlChild}
      <button
        type="button"
        class="child-stop-btn"
        onclick={onstopchild}
      >
        <Square size={10} fill="currentColor" aria-hidden="true" />
        <span>Stop agent</span>
      </button>
    {/if}
  </div>
</header>
{:else}
<header class="hdr" aria-label="Session workspace header">
  <div class="left">
    {#if unifiedHeader}
      <button
        type="button"
        class="hdr-icon-btn drawer-btn"
        aria-label="Show sessions list"
        onclick={unifiedHeader.onopensidebar}
      >
        <Menu size={16} aria-hidden="true" />
      </button>
    {/if}

    <span
      class="status-dot tone-{statusMeta.tone}"
      class:pulse={statusMeta.pulse}
      title={statusMeta.label}
      aria-label={statusMeta.label}
    ></span>

    {#if unifiedHeader}
      {#if unifiedHeader.projectHref !== null}
        <a class="proj-crumb ellipsis" href={unifiedHeader.projectHref}>{unifiedHeader.projectName}</a>
      {:else}
        <span class="proj-crumb ellipsis">{unifiedHeader.projectName}</span>
      {/if}
      <span class="crumb-sep" aria-hidden="true">/</span>
    {/if}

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

    {#if unifiedHeader}
      <MachineBadge machineId={session.machine_id} />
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
        {#if stream.capabilities?.supports_cost_usd !== false || stream.costUsd > 0 || (stream.isWorking && turnElapsed)}
          <span class="sep" aria-hidden="true">·</span>
        {/if}
      {/if}
      {#if stream.capabilities?.supports_cost_usd !== false || stream.costUsd > 0}
        <span class="num">{formatCost(stream.costUsd)}</span>
        {#if stream.isWorking && turnElapsed}
          <span class="sep" aria-hidden="true">·</span>
          <span class="num working-time">{turnElapsed}</span>
        {/if}
      {:else if stream.isWorking && turnElapsed}
        <span class="num working-time">{turnElapsed}</span>
      {:else if !showHeaderQuota}
        <Gauge size={12} aria-hidden="true" />
        <span class="num">Usage</span>
      {/if}
    </button>

    {#if unifiedHeader && app.control}
      <button
        type="button"
        class="hdr-btn"
        title="Start new session from this session: a fresh session that starts with this session's handoff"
        aria-label="Fork session"
        onclick={() => sessionOps.fork(session)}
        disabled={handingOff}
        aria-busy={handingOff}
      >
        <GitFork size={12} aria-hidden="true" />
        <span class="btn-lbl">{handingOff ? handoffPendingLabel(session, app.health?.machine.id) : 'Fork'}</span>
      </button>
      {#if live && session.origin === 'blirp'}
        <button
          type="button"
          class="hdr-btn danger"
          disabled={busy}
          aria-busy={busy}
          title="Stop session"
          onclick={handleStop}
        >
          <Square size={10} fill="currentColor" aria-hidden="true" />
          <span>{busy ? 'Stopping…' : 'Stop'}</span>
        </button>
      {:else if resumable}
        <button
          type="button"
          class="hdr-btn primary"
          disabled={busy}
          aria-busy={busy}
          title="Resume session"
          onclick={handleResume}
        >
          <Play size={10} fill="currentColor" aria-hidden="true" />
          <span>{busy ? 'Resuming…' : 'Resume'}</span>
        </button>
      {/if}
      <span class="hdr-div" aria-hidden="true"></span>
    {/if}

    <div class="seg-rail" role="toolbar" aria-label="Inspector drawers">
      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'review'}
        aria-pressed={activeDrawer === 'review'}
        aria-label={stream.changedFilesCount > 0 ? `Review (${stream.changedFilesCount})` : 'Review'}
        title="Review file changes"
        onclick={() => ontoggledrawer('review')}
      >
        <FileDiff size={12} aria-hidden="true" />
        <span class="seg-lbl">Review</span>
        {#if stream.changedFilesCount > 0}
          <span class="cnt num">{stream.changedFilesCount}</span>
        {/if}
      </button>

      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'agents'}
        aria-pressed={activeDrawer === 'agents'}
        aria-label={stream.subagents.length > 0 ? `Agents (${stream.subagents.length})` : 'Agents'}
        title="Inspect subagents (Alt+Left)"
        onclick={() => ontoggledrawer('agents')}
      >
        <Bot size={12} aria-hidden="true" />
        <span class="seg-lbl">Agents</span>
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
        aria-label={boardBadge > 0 ? `Board (${boardBadge})` : 'Board'}
        title="Task board"
        onclick={() => ontoggledrawer('board')}
      >
        <ListTodo size={12} aria-hidden="true" />
        <span class="seg-lbl">Board</span>
        {#if boardBadge > 0}
          <span class="cnt num">{boardBadge}</span>
        {/if}
      </button>

      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'audit'}
        aria-pressed={activeDrawer === 'audit'}
        aria-label={stream.auditLog.length > 0 ? `Audit (${stream.auditLog.length})` : 'Audit'}
        title="Tool & action audit log"
        onclick={() => ontoggledrawer('audit')}
      >
        <ScrollText size={12} aria-hidden="true" />
        <span class="seg-lbl">Audit</span>
        {#if stream.auditLog.length > 0}
          <span class="cnt num">{stream.auditLog.length}</span>
        {/if}
      </button>

      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'details'}
        aria-pressed={activeDrawer === 'details'}
        aria-label="Details"
        title="Session details & memory"
        onclick={() => ontoggledrawer('details')}
      >
        <SlidersHorizontal size={12} aria-hidden="true" />
        <span class="seg-lbl">Details</span>
      </button>

      <button
        type="button"
        class="seg-btn"
        class:on={activeDrawer === 'file'}
        aria-pressed={activeDrawer === 'file'}
        aria-label="Files"
        title={hasOpenFile ? 'Open file editor' : 'Browse workspace files'}
        onclick={() => ontoggledrawer('file')}
      >
        <FileCode size={12} aria-hidden="true" />
        <span class="seg-lbl">Files</span>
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

          {#if unifiedHeader}
            <div class="menu-sep" role="separator"></div>
            <div class="menu-group">
              <button
                type="button"
                role="menuitemcheckbox"
                aria-checked={app.memoryPanel}
                class="menu-item"
                onclick={() => runMenu(() => app.setMemoryPanel(!app.memoryPanel))}
              >
                <span class="menu-ico"><Brain size={12} aria-hidden="true" /></span>
                <span class="menu-label">Memory panel</span>
                {#if app.memoryPanel}
                  <span class="menu-check"><Check size={12} aria-hidden="true" /></span>
                {/if}
              </button>
            </div>

            {#if extraSessionActions.length > 0}
              <div class="menu-sep" role="separator"></div>
              <div class="menu-group">
                {#each extraSessionActions as item}
                  {#if isSeparator(item)}
                    <div class="menu-sep" role="separator"></div>
                  {:else}
                    {@const Icon = item.icon}
                    <button
                      type="button"
                      role="menuitem"
                      class="menu-item"
                      class:danger={item.danger}
                      disabled={item.disabled}
                      onclick={() => runMenu(item.onselect)}
                    >
                      <span class="menu-ico">
                        {#if Icon}<Icon size={12} />{/if}
                      </span>
                      <span class="menu-label">{item.label}</span>
                      {#if item.hint}<kbd class="menu-kbd">{item.hint}</kbd>{/if}
                    </button>
                  {/if}
                {/each}
              </div>
            {/if}
          {/if}
        </div>
      {/if}
    </div>

    {#if unifiedHeader}
      <button
        type="button"
        class="hdr-icon-btn"
        aria-label="Close session view"
        title="Close session view ({shortcutLabel('W', isMac)})"
        onclick={unifiedHeader.onclose}
      >
        <X size={14} aria-hidden="true" />
      </button>
    {/if}
  </div>
</header>
{/if}

<style>
  .hdr {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: nowrap;
    gap: 10px;
    padding: 6px 14px;
    border-bottom: 1px solid var(--hairline-soft);
    background: var(--bg);
    height: 42px;
    flex: none;
    position: relative;
    z-index: 20;
    container-type: inline-size;
    container-name: session-hdr;
  }
  .left {
    display: flex;
    align-items: center;
    gap: 7px;
    min-width: 0;
    flex: 1;
    overflow: hidden;
  }
  .right {
    display: flex;
    align-items: center;
    gap: 5px;
    flex: none;
  }
  .drawer-btn {
    display: none;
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

  .proj-crumb {
    font-size: 12.5px;
    color: var(--text-3);
    text-decoration: none;
    max-width: 140px;
    flex-shrink: 1;
    min-width: 0;
    white-space: nowrap;
  }
  a.proj-crumb:hover {
    color: var(--text);
    text-decoration: underline;
  }
  .crumb-sep {
    color: var(--text-3);
    font-size: 12px;
    opacity: 0.55;
    flex: none;
  }
  .sess-title {
    font-size: 13px;
    font-weight: 600;
    color: var(--text);
    min-width: 0;
    flex: 0 1 auto;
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

  .hdr-div {
    width: 1px;
    height: 16px;
    background: var(--hairline-soft);
    margin: 0 2px;
    flex: none;
  }

  .hdr-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 5px;
    height: 26px;
    padding: 0 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel);
    color: var(--text-2);
    font-size: 12px;
    font-weight: 500;
    white-space: nowrap;
    cursor: pointer;
    flex: none;
    transition:
      background-color 0.12s ease,
      border-color 0.12s ease,
      color 0.12s ease;
  }
  .hdr-btn:hover:not(:disabled) {
    background: var(--panel-2);
    border-color: var(--border-strong);
    color: var(--text);
  }
  .hdr-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
  .hdr-btn.primary {
    background: var(--primary);
    border-color: var(--primary);
    color: var(--on-primary);
  }
  .hdr-btn.primary:hover:not(:disabled) {
    background: var(--primary-hover);
    border-color: var(--primary-hover);
  }
  .hdr-btn.danger {
    background: var(--failed-bg);
    border-color: color-mix(in srgb, var(--danger) 28%, transparent);
    color: var(--danger);
  }
  .hdr-btn.danger:hover:not(:disabled) {
    background: var(--danger);
    border-color: var(--danger);
    color: var(--danger-contrast);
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
    flex: none;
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
    max-height: calc(100vh - 60px);
    overflow-y: auto;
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
  .menu-item:hover:not(:disabled) {
    background: var(--selected);
  }
  .menu-item:disabled {
    color: var(--text-3);
    opacity: 0.6;
    cursor: not-allowed;
  }
  .menu-item.danger,
  .menu-item.danger .menu-ico {
    color: var(--danger);
  }
  .menu-ico {
    width: 14px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    color: var(--text-3);
    flex: none;
  }
  .menu-check {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    color: var(--text-2);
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

  @container session-hdr (max-width: 960px) {
    .seg-btn > .seg-lbl {
      display: none;
    }
    .seg-btn {
      padding: 0 6px;
    }
    .proj-crumb,
    .crumb-sep {
      display: none;
    }
  }

  @container session-hdr (max-width: 720px) {
    .branch-tag,
    .btn-lbl {
      display: none;
    }
    .hdr-btn {
      padding: 0 7px;
    }
  }

  @media (max-width: 800px) {
    .drawer-btn {
      display: inline-flex;
    }
    .hdr {
      padding: 6px 8px;
      gap: 6px;
    }
  }

  /* Child session top bar */
  .child-hdr {
    height: 44px;
    padding: 0 14px;
    background: var(--bg);
    border-bottom: 1px solid var(--hairline-soft);
  }
  .child-left {
    display: flex;
    align-items: center;
    min-width: 0;
    flex: 1;
    overflow: hidden;
  }
  .child-back-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    max-width: 100%;
    height: 28px;
    padding: 0 7px 0 4px;
    margin-left: -4px;
    border: 1px solid transparent;
    border-radius: var(--radius-sm);
    background: transparent;
    color: var(--text-3);
    cursor: pointer;
    transition:
      background-color 0.12s ease,
      color 0.12s ease;
  }
  .child-back-btn:hover {
    background: var(--panel-2);
    color: var(--text);
  }
  .child-back-btn :global(.child-back-ico) {
    flex: none;
    color: var(--text-3);
  }
  .child-back-btn:hover :global(.child-back-ico) {
    color: var(--text);
  }
  .child-parent {
    font-size: 13px;
    color: var(--text-3);
    max-width: 220px;
    flex: 0 1 auto;
    min-width: 0;
  }
  .child-back-btn:hover .child-parent {
    color: var(--text-2);
  }
  .child-slash {
    color: var(--text-3);
    opacity: 0.5;
    font-size: 12.5px;
    flex: none;
  }
  .child-title {
    font-size: 13px;
    font-weight: 600;
    color: var(--text);
    flex: 0 1 auto;
    min-width: 0;
  }
  .child-right {
    display: flex;
    align-items: center;
    gap: 12px;
    flex: none;
  }
  .child-status {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: 12px;
    color: var(--text-3);
    white-space: nowrap;
  }
  .child-status.st-running {
    color: var(--text);
    font-weight: 500;
  }
  .child-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--accent);
    flex: none;
  }
  .child-dot.pulse {
    animation: pulse 1.6s ease-in-out infinite;
  }
  .child-glyph {
    flex: none;
    line-height: 1;
  }
  .child-glyph.done {
    color: var(--completed);
    font-size: 12px;
    font-weight: 600;
  }
  .child-glyph.failed {
    color: var(--failed);
    font-size: 14px;
    font-weight: 600;
  }
  .child-glyph.stopped {
    width: 7px;
    height: 7px;
    border-radius: 1.5px;
    background: var(--text-3);
  }
  .child-st-lbl {
    line-height: 1;
  }
  .child-meta {
    font-size: 12px;
    color: var(--text-3);
    white-space: nowrap;
  }
  .child-model {
    max-width: 170px;
  }
  .child-stop-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    height: 26px;
    padding: 0 10px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-sm);
    background: var(--panel);
    color: var(--text);
    font-size: 12px;
    font-weight: 500;
    white-space: nowrap;
    cursor: pointer;
    flex: none;
    transition:
      background-color 0.12s ease,
      border-color 0.12s ease,
      color 0.12s ease;
  }
  .child-stop-btn:hover {
    background: var(--failed-bg);
    border-color: color-mix(in srgb, var(--danger) 40%, var(--border-strong));
    color: var(--danger);
  }

  @container session-hdr (max-width: 760px) {
    .child-model {
      display: none;
    }
    .child-right {
      gap: 8px;
    }
  }
  @container session-hdr (max-width: 560px) {
    .child-parent,
    .child-slash {
      display: none;
    }
  }
</style>
