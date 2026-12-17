<script lang="ts">
  import Paperclip from '@lucide/svelte/icons/paperclip';
  import TerminalIcon from '@lucide/svelte/icons/terminal';
  import X from '@lucide/svelte/icons/x';
  import { untrack } from 'svelte';
  import { api, errorMessage } from '../api/client';
  import type { ProvidersOverview, Session } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { readNumberPref, writePref } from '../prefs';
  import { href } from '../router';
  import { navigate } from '../router.svelte';
  import { isLive, isSubagent } from '../status';
  import { dropAction, pasteAction } from '../terminal/paste';
  import Terminal from '../terminal/Terminal.svelte';
  import CompactionHint from '../components/CompactionHint.svelte';
  import type { ComposerPopup } from './commands';
  import type { OpenFileTarget } from './FileEditorTab.svelte';
  import HarnessComposer from './HarnessComposer.svelte';
  import HarnessDrawer from './HarnessDrawer.svelte';
  import HarnessHeader, { type DrawerTab, type UnifiedHeaderProps } from './HarnessHeader.svelte';
  import HarnessStream from './HarnessStream.svelte';
  import MediaLightbox, { type LightboxItem } from './MediaLightbox.svelte';
  import PlanDock from './PlanDock.svelte';
  import { HarnessStreamStore, nextPermissionMode } from './stream.svelte';

  interface Props {
    session: Session;
    autofocus?: boolean;
    compact?: boolean;
    focused?: boolean;
    inSplit?: boolean;
    sharedOverview?: ProvidersOverview | null;
    unifiedHeader?: UnifiedHeaderProps;
  }

  let {
    session,
    autofocus = false,
    compact = false,
    focused = true,
    inSplit = false,
    sharedOverview,
    unifiedHeader,
  }: Props = $props();

  const stream = untrack(() => new HarnessStreamStore(session));

  $effect(() => {
    stream.updateSessionMeta(session);
  });

  $effect(() => {
    stream.connect();
    return () => {
      stream.dispose();
    };
  });

  let overview: ProvidersOverview | null = $state.raw(null);
  const resolvedOverview = $derived(sharedOverview !== undefined ? sharedOverview : overview);
  async function refreshOverview(): Promise<void> {
    if (sharedOverview !== undefined) return;
    try {
      overview = await api.providers.list();
    } catch (e: unknown) {
      console.warn('blirp: providers overview unavailable', e);
    }
  }
  $effect(() => {
    if (sharedOverview !== undefined) return;
    let cancelled = false;
    api.providers
      .list()
      .then((o) => {
        if (!cancelled) overview = o;
      })
      .catch((e: unknown) => {
        console.warn('blirp: providers overview unavailable', e);
      });
    return () => {
      cancelled = true;
    };
  });

  let verbose = $state(true);
  let activeDrawer: DrawerTab | null = $state(null);
  let activePopup: ComposerPopup | null = $state(null);
  let openFileTarget: OpenFileTarget | null = $state(null);
  let focusMemoryTick = $state(0);

  const isChildSession = $derived(isSubagent(session));
  let fetchedParentSession = $state.raw<Session | null>(null);
  const parentSession = $derived(
    session.parent_session_id
      ? (app.sessionById.get(session.parent_session_id) ??
          (fetchedParentSession?.id === session.parent_session_id ? fetchedParentSession : null))
      : null,
  );

  let fetchedParentId: string | null = null;
  $effect(() => {
    const pid = session.parent_session_id;
    if (!pid) {
      fetchedParentSession = null;
      fetchedParentId = null;
      return;
    }
    if (app.sessionById.get(pid) || fetchedParentId === pid) return;
    fetchedParentId = pid;
    let cancelled = false;
    api.sessions
      .get(pid)
      .then((detail) => {
        if (!cancelled) fetchedParentSession = detail;
      })
      .catch((e: unknown) => {
        console.warn('blirp: parent session unavailable', e);
      });
    return () => {
      cancelled = true;
    };
  });

  let prevSessionId = untrack(() => session.id);
  $effect(() => {
    if (session.id !== prevSessionId) {
      prevSessionId = session.id;
      openFileTarget = null;
      if (isSubagent(session)) {
        activeDrawer = null;
      }
    }
  });
  let diffTick = $state(0);
  let lightboxItem: LightboxItem | null = $state(null);
  let paneDragDepth = $state(0);
  let composerRef:
    | { attachFiles: (files: File[], folders?: number) => Promise<void>; fillPrompt: (text: string) => void }
    | undefined = $state();
  let streamRef:
    | {
        scrollToBottom: () => void;
        focusToolCall: (callId: string) => Promise<void>;
        saveScroll: () => void;
      }
    | undefined = $state();

  const canSwitchModel = $derived(isLive(stream.status) && !stream.readonly && app.control);
  $effect(() => {
    if (!canSwitchModel && activePopup?.kind === 'model') activePopup = null;
  });

  function openChildSession(childId: string): void {
    streamRef?.saveScroll();
    navigate(href.sessions(childId));
  }

  function backToParent(): void {
    if (session.parent_session_id) {
      navigate(href.sessions(session.parent_session_id));
    }
  }

  // Inline auxiliary shell drawer (`/terminal`).
  let showAuxShell = $state(false);
  let auxShellId: string | null = $state(null);
  let launchingShell = $state(false);
  let auxShellError: string | null = $state(null);
  let auxHeight = $state(untrack(() => (compact ? 170 : 240)));

  async function toggleAuxTerminal(): Promise<void> {
    if (showAuxShell) {
      showAuxShell = false;
      return;
    }
    showAuxShell = true;
    if (auxShellId) {
      const existing = app.sessionById.get(auxShellId);
      if (!existing || isLive(existing.status)) return;
      auxShellId = null;
    }
    if (!app.control) {
      auxShellError = 'Read-only device: cannot launch an auxiliary shell.';
      return;
    }
    launchingShell = true;
    auxShellError = null;
    try {
      const launched = await api.sessions.launch({
        agent: 'shell',
        engine_kind: 'pty',
        cwd: session.cwd,
        project_id: session.project_id,
      });
      app.upsertSession(launched);
      auxShellId = launched.id;
    } catch (e) {
      app.noteForbidden(e);
      auxShellError = errorMessage(e);
    } finally {
      launchingShell = false;
    }
  }

  function startResize(e: PointerEvent): void {
    e.preventDefault();
    const startY = e.clientY;
    const startH = auxHeight;
    const minH = compact ? 110 : 140;
    const maxH = compact ? 260 : 520;
    const onMove = (ev: PointerEvent): void => {
      const delta = startY - ev.clientY;
      auxHeight = Math.max(minH, Math.min(maxH, startH + delta));
    };
    const onUp = (): void => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
  }

  const MIN_DRAWER_W = 290;
  const MAX_DRAWER_W = 1100;
  let customDrawerWidth: number | null = $state(
    readNumberPref('blirp.drawer.width', MIN_DRAWER_W, MAX_DRAWER_W, 0) || null,
  );
  let resizingDrawer = $state(false);
  let mainEl: HTMLDivElement | undefined = $state();
  let stopDrawerResize: (() => void) | null = null;
  $effect(() => () => stopDrawerResize?.());

  function startDrawerResize(e: PointerEvent, currentElWidth: number): void {
    if (e.button !== 0 || compact || inSplit) return;
    e.preventDefault();
    stopDrawerResize?.();
    const handleEl = e.currentTarget instanceof HTMLElement ? e.currentTarget : null;
    const pointerId = e.pointerId;
    if (handleEl) {
      try {
        handleEl.setPointerCapture(pointerId);
      } catch {
        // Ignore if pointer capture is unavailable (e.g. synthetic events).
      }
    }
    const startX = e.clientX;
    const startW = customDrawerWidth ?? currentElWidth;
    // Cache container width once on pointerdown to eliminate layout thrashing during pointermove.
    const containerW = mainEl?.clientWidth || window.innerWidth;
    const maxW = Math.min(MAX_DRAWER_W, Math.max(MIN_DRAWER_W, containerW - 320));
    const drawerNode = mainEl?.querySelector<HTMLElement>('.drawer') ?? null;
    let pendingW = Math.round(Math.min(maxW, Math.max(MIN_DRAWER_W, startW)));
    let rafId = 0;
    resizingDrawer = true;
    document.body.style.userSelect = 'none';
    document.body.style.cursor = 'col-resize';
    const flush = (): void => {
      rafId = 0;
      drawerNode?.style.setProperty('--drawer-w', `${pendingW}px`);
    };
    const onMove = (ev: PointerEvent): void => {
      const next = Math.round(Math.min(maxW, Math.max(MIN_DRAWER_W, startW + (startX - ev.clientX))));
      if (next === pendingW) return;
      pendingW = next;
      if (!rafId) rafId = requestAnimationFrame(flush);
    };
    const finish = (): void => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', finish);
      window.removeEventListener('pointercancel', finish);
      window.removeEventListener('blur', finish);
      if (rafId) {
        cancelAnimationFrame(rafId);
        rafId = 0;
      }
      if (handleEl) {
        try {
          if (handleEl.hasPointerCapture(pointerId)) {
            handleEl.releasePointerCapture(pointerId);
          }
        } catch {
          // Ignore if pointer capture was already released.
        }
      }
      document.body.style.userSelect = '';
      document.body.style.cursor = '';
      customDrawerWidth = pendingW;
      drawerNode?.style.setProperty('--drawer-w', `${pendingW}px`);
      resizingDrawer = false;
      stopDrawerResize = null;
      writePref('blirp.drawer.width', String(pendingW));
    };
    stopDrawerResize = finish;
    window.addEventListener('pointermove', onMove, { passive: true });
    window.addEventListener('pointerup', finish);
    window.addEventListener('pointercancel', finish);
    window.addEventListener('blur', finish);
  }

  function resetDrawerWidth(): void {
    customDrawerWidth = null;
    mainEl?.querySelector<HTMLElement>('.drawer')?.style.removeProperty('--drawer-w');
    try {
      localStorage.removeItem('blirp.drawer.width');
    } catch {
      // Storage unavailable (private mode / blocked site data).
    }
  }

  function toggleDrawer(tab: DrawerTab): void {
    activeDrawer = activeDrawer === tab ? null : tab;
  }

  function openFileInDrawer(target: OpenFileTarget): void {
    openFileTarget = target;
    activeDrawer = 'file';
  }

  function onPaneKeydown(e: KeyboardEvent): void {
    if (e.key === 'Tab' && e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey) {
      if (isChildSession || !isLive(stream.status) || stream.readonly || !app.control) return;
      e.preventDefault();
      stream.setPermissionMode(nextPermissionMode(stream.permissionMode));
      return;
    }
    if ((e.key === 'm' || e.key === 'M') && (e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey) {
      if (isChildSession || !isLive(stream.status) || stream.readonly || !app.control) return;
      e.preventDefault();
      activePopup = activePopup?.kind === 'model' ? null : { kind: 'model' };
      return;
    }
    if ((e.key === 'k' || e.key === 'K') && (e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey) {
      e.preventDefault();
      activePopup = activePopup?.kind === 'help' ? null : { kind: 'help' };
      return;
    }
    if (e.key === 'ArrowLeft' && e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey) {
      if (isChildSession) return;
      e.preventDefault();
      toggleDrawer('agents');
    }
  }

  function onPanePaste(e: ClipboardEvent): void {
    // Let the textarea's own paste handler handle it when focused there.
    const t = e.target as HTMLElement | null;
    if (t && (t.tagName === 'TEXTAREA' || t.tagName === 'INPUT' || t.isContentEditable)) return;
    const action = pasteAction(e.clipboardData);
    if (action.kind !== 'upload') return;
    e.preventDefault();
    void composerRef?.attachFiles(action.files, action.folders);
  }

  function onPaneDragEnter(e: DragEvent): void {
    if (!e.dataTransfer?.types.includes('Files')) return;
    e.preventDefault();
    paneDragDepth++;
  }

  function onPaneDragOver(e: DragEvent): void {
    if (!e.dataTransfer?.types.includes('Files')) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'copy';
  }

  function onPaneDragLeave(): void {
    paneDragDepth = Math.max(0, paneDragDepth - 1);
  }

  function onPaneDrop(e: DragEvent): void {
    paneDragDepth = 0;
    const action = dropAction(e.dataTransfer);
    if (action.kind !== 'upload') return;
    e.preventDefault();
    e.stopPropagation();
    void composerRef?.attachFiles(action.files, action.folders);
  }
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<div
  class="harness-root"
  role="region"
  aria-label="Native harness session"
  onkeydown={onPaneKeydown}
  onpaste={onPanePaste}
  ondragenter={onPaneDragEnter}
  ondragover={onPaneDragOver}
  ondragleave={onPaneDragLeave}
  ondrop={onPaneDrop}
  ondragend={() => (paneDragDepth = 0)}
>
  {#if paneDragDepth > 0 && isLive(stream.status) && app.control && !stream.readonly}
    <div class="drop-overlay" aria-hidden="true">
      <div class="drop-box">
        <Paperclip size={20} />
        <strong>Drop images, videos, or files to attach</strong>
        <span class="small faint">Up to 25 MB per file · Images are sent directly to vision models</span>
      </div>
    </div>
  {/if}

  {#if compact && (stream.conn === 'reconnecting' || stream.conn === 'connecting' || stream.readonly)}
    <div class="compact-conn-bar" role="status">
      {#if stream.conn === 'reconnecting'}
        <span class="conn-pill warn">Reconnecting…</span>
      {:else if stream.conn === 'connecting'}
        <span class="conn-pill">Connecting…</span>
      {:else if stream.readonly}
        <span class="conn-pill">Read-only</span>
      {/if}
    </div>
  {/if}

  {#if !compact}
    <HarnessHeader
      {session}
      {stream}
      {verbose}
      {activeDrawer}
      {canSwitchModel}
      {unifiedHeader}
      {isChildSession}
      {parentSession}
      hasOpenFile={openFileTarget !== null}
      onbacktoparent={backToParent}
      onstopchild={() => stream.cancelTurn()}
      ontoggleverbose={() => (verbose = !verbose)}
      ontoggledrawer={toggleDrawer}
      onopenmodelpicker={() => {
        if (canSwitchModel) {
          activePopup = activePopup?.kind === 'model' ? null : { kind: 'model' };
        }
      }}
      onopenstatus={(tab) => {
        activePopup =
          activePopup?.kind === 'status' && activePopup.tab === tab ? null : { kind: 'status', tab };
      }}
      onopenpopup={(popup) => {
        activePopup = activePopup?.kind === popup.kind ? null : popup;
      }}
      ontoggleterminal={() => void toggleAuxTerminal()}
      oncompact={() => {
        if (isLive(stream.status) && !stream.readonly && app.control) {
          stream.compact(null);
          app.toast('Compacting conversation context…', 'info');
        }
      }}
      oncollapse={() => {
        if (activeDrawer) activeDrawer = null;
        else verbose = !verbose;
      }}
    />
    {#if unifiedHeader && !isChildSession}
      {#key session.id}<CompactionHint {session} />{/key}
    {/if}
  {/if}

  <div class="harness-main" class:resizing-drawer={resizingDrawer} bind:this={mainEl}>
    <div class="stream-col" class:compact>
      <HarnessStream
        bind:this={streamRef}
        {session}
        {stream}
        {verbose}
        {compact}
        {focused}
        {isChildSession}
        onopenfile={openFileInDrawer}
        onopensubagent={openChildSession}
        onopenmedia={(it) => (lightboxItem = it)}
        onquickprompt={(text) => composerRef?.fillPrompt(text)}
        onreverted={(restoredPrompt) => {
          diffTick++;
          if (restoredPrompt?.trim()) {
            composerRef?.fillPrompt(restoredPrompt.trim());
          }
        }}
      />

      {#if showAuxShell}
        <section class="aux-shell" class:compact style:height="{auxHeight}px" aria-label="Auxiliary shell">
          <!-- svelte-ignore a11y_no_static_element_interactions -->
          <div class="resize-handle" title="Drag to resize terminal" onpointerdown={startResize}></div>
          <header class="aux-head">
            <TerminalIcon size={12} class="faint" aria-hidden="true" />
            <span class="mono small">Shell · {session.cwd}</span>
            <span class="spacer"></span>
            <button type="button" class="icon-btn sm" aria-label="Close auxiliary shell" onclick={() => (showAuxShell = false)}>
              <X size={13} />
            </button>
          </header>
          <div class="aux-body">
            {#if launchingShell}
              <p class="muted small pad-msg">Starting shell in {session.cwd}…</p>
            {:else if auxShellError}
              <p class="err small pad-msg" role="alert">{auxShellError}</p>
            {:else if auxShellId}
              <Terminal sessionId={auxShellId} label="Auxiliary shell" compact webgl={!compact} />
            {/if}
          </div>
        </section>
      {/if}

      {#if !isChildSession}
        <PlanDock {stream} {compact} />
      {/if}

      <HarnessComposer
        bind:this={composerRef}
        {session}
        {stream}
        overview={resolvedOverview}
        {autofocus}
        {compact}
        {isChildSession}
        {activePopup}
        onpopupchange={(p) => (activePopup = p)}
        ontoggledrawer={toggleDrawer}
        onopenmemory={() => {
          activeDrawer = 'details';
          focusMemoryTick++;
        }}
        ontoggleverbose={() => {
          verbose = !verbose;
          app.toast(verbose ? 'Stream: Verbose' : 'Stream: Compact', 'info');
        }}
        ontoggleterminal={() => void toggleAuxTerminal()}
        ontoggleagents={() => toggleDrawer('agents')}
        hasAuxShell={Boolean(auxShellId)}
        auxShellRunning={Boolean(auxShellId && isLive(app.sessionById.get(auxShellId)?.status ?? 'idle'))}
        onfocuscall={(callId) => void streamRef?.focusToolCall(callId)}
        onopenmedia={(it) => (lightboxItem = it)}
        onreverted={(restoredPrompt) => {
          diffTick++;
          if (restoredPrompt?.trim()) {
            composerRef?.fillPrompt(restoredPrompt.trim());
          }
        }}
        onrefreshoverview={() => void refreshOverview()}
        onsent={() => streamRef?.scrollToBottom()}
        onfiledrop={() => (paneDragDepth = 0)}
      />
    </div>

    {#if activeDrawer}
      <HarnessDrawer
        {session}
        {stream}
        overview={resolvedOverview}
        tab={activeDrawer}
        {diffTick}
        {compact}
        showHeader={compact || isChildSession}
        {inSplit}
        {focusMemoryTick}
        fileTarget={openFileTarget}
        customWidth={customDrawerWidth}
        resizing={resizingDrawer}
        onstartresize={startDrawerResize}
        onresetwidth={resetDrawerWidth}
        onselecttab={(t) => (activeDrawer = t)}
        onclose={() => (activeDrawer = null)}
        onopenmcp={() => (activePopup = { kind: 'mcp' })}
        onopensubagent={openChildSession}
        onnavigatefile={(next) => (openFileTarget = next)}
        onopenmedia={(it) => (lightboxItem = it)}
      />
    {/if}
  </div>

  <MediaLightbox item={lightboxItem} onclose={() => (lightboxItem = null)} />
</div>

<style>
  .harness-root {
    height: 100%;
    min-height: 0;
    display: flex;
    flex-direction: column;
    background: var(--bg);
    position: relative;
  }
  .harness-root > :global([data-testid='compaction-hint']) {
    margin: 8px 14px 0;
    flex: none;
  }
  .compact-conn-bar {
    display: flex;
    align-items: center;
    padding: 3px 8px;
    border-bottom: 1px solid var(--hairline-soft);
    background: var(--bg);
    flex: none;
  }
  .conn-pill {
    font-size: 10.5px;
    padding: 1px 7px;
    border-radius: 999px;
    background: var(--idle-bg);
    color: var(--text-2);
  }
  .conn-pill.warn {
    background: var(--waiting-bg);
    color: var(--waiting);
  }
  .harness-main {
    flex: 1;
    min-height: 0;
    display: flex;
    position: relative;
    overflow: hidden;
  }
  .harness-main.resizing-drawer .stream-col {
    pointer-events: none;
  }
  .harness-main.resizing-drawer :global(.drawer-body) {
    pointer-events: none;
  }
  .stream-col {
    --harness-content-max-w: var(--ui-chat-max-w, 1120px);
    --harness-content-margin: var(--ui-chat-margin, 0 auto 0 0);
    --harness-pad-left: 28px;
    --harness-pad-right: 20px;
    flex: 1;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }
  .stream-col.compact {
    --harness-content-margin: var(--ui-grid-chat-margin, 0 auto);
    --harness-pad-left: 16px;
    --harness-pad-right: 16px;
  }
  .aux-shell {
    flex: none;
    display: flex;
    flex-direction: column;
    border-top: 1px solid var(--border-strong);
    background: var(--panel);
    min-height: 140px;
  }
  .aux-shell.compact {
    min-height: 110px;
  }
  .resize-handle {
    height: 5px;
    cursor: ns-resize;
    background: transparent;
    flex: none;
  }
  .resize-handle:hover {
    background: var(--focus);
    opacity: 0.35;
  }
  .aux-head {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 2px 8px;
    border-bottom: 1px solid var(--border);
    background: var(--panel-2);
    flex: none;
  }
  .aux-body {
    flex: 1;
    min-height: 0;
    position: relative;
  }
  .pad-msg {
    padding: 12px;
    margin: 0;
  }
  .err {
    color: var(--danger);
  }
  .drop-overlay {
    position: absolute;
    inset: 0;
    z-index: 60;
    background: color-mix(in srgb, var(--panel) 84%, transparent);
    backdrop-filter: blur(4px);
    display: grid;
    place-items: center;
    pointer-events: none;
  }
  .drop-box {
    display: grid;
    justify-items: center;
    gap: 6px;
    padding: 24px 32px;
    border: 2px dashed var(--focus);
    border-radius: var(--radius-lg);
    background: var(--panel-2);
    color: var(--text);
    box-shadow: var(--shadow-lg);
  }
</style>
