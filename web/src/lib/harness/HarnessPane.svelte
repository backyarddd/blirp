<script lang="ts">
  import Paperclip from '@lucide/svelte/icons/paperclip';
  import TerminalIcon from '@lucide/svelte/icons/terminal';
  import X from '@lucide/svelte/icons/x';
  import { untrack } from 'svelte';
  import { api, errorMessage } from '../api/client';
  import type { ProvidersOverview, Session } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { isLive } from '../status';
  import { dropAction, pasteAction } from '../terminal/paste';
  import Terminal from '../terminal/Terminal.svelte';
  import HarnessComposer from './HarnessComposer.svelte';
  import HarnessDrawer from './HarnessDrawer.svelte';
  import HarnessHeader, { type DrawerTab } from './HarnessHeader.svelte';
  import HarnessStream from './HarnessStream.svelte';
  import MediaLightbox, { type LightboxItem } from './MediaLightbox.svelte';
  import { HarnessStreamStore, nextPermissionMode } from './stream.svelte';

  interface Props {
    session: Session;
    autofocus?: boolean;
    compact?: boolean;
    sharedOverview?: ProvidersOverview | null;
  }

  let { session, autofocus = false, compact = false, sharedOverview }: Props = $props();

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
  let modelPickerOpen = $state(false);
  let showAgentsBar = $state(false);
  let lastAutoOpenedSubCount = 0;

  $effect(() => {
    const count = stream.subagents.length;
    const hasActive = stream.subagents.some(
      (s) => s.status === 'working' || s.status === 'starting',
    );
    if (count > lastAutoOpenedSubCount && hasActive) {
      showAgentsBar = true;
      lastAutoOpenedSubCount = count;
    } else if (count < lastAutoOpenedSubCount) {
      lastAutoOpenedSubCount = count;
    }
  });
  let diffTick = $state(0);
  let lightboxItem: LightboxItem | null = $state(null);
  let paneDragDepth = $state(0);
  let composerRef:
    | { attachFiles: (files: File[], folders?: number) => Promise<void>; fillPrompt: (text: string) => void }
    | undefined = $state();
  let streamRef: { scrollToBottom: () => void } | undefined = $state();

  const canSwitchModel = $derived(isLive(stream.status) && !stream.readonly && app.control);
  $effect(() => {
    if (!canSwitchModel && modelPickerOpen) modelPickerOpen = false;
  });

  // Inline auxiliary shell drawer (`/terminal`).
  let showAuxShell = $state(false);
  let auxShellId: string | null = $state(null);
  let launchingShell = $state(false);
  let auxShellError: string | null = $state(null);
  let auxHeight = $state(240);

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
    const onMove = (ev: PointerEvent): void => {
      const delta = startY - ev.clientY;
      auxHeight = Math.max(140, Math.min(520, startH + delta));
    };
    const onUp = (): void => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
    };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
  }

  function toggleDrawer(tab: DrawerTab): void {
    activeDrawer = activeDrawer === tab ? null : tab;
  }

  function onPaneKeydown(e: KeyboardEvent): void {
    if (e.key === 'Tab' && e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey) {
      if (!isLive(stream.status) || stream.readonly || !app.control) return;
      e.preventDefault();
      stream.setPermissionMode(nextPermissionMode(stream.permissionMode));
      return;
    }
    if ((e.key === 'm' || e.key === 'M') && (e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey) {
      if (!isLive(stream.status) || stream.readonly || !app.control) return;
      e.preventDefault();
      modelPickerOpen = !modelPickerOpen;
      return;
    }
    if (e.key === 'ArrowLeft' && e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey) {
      e.preventDefault();
      showAgentsBar = !showAgentsBar;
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

  {#if !compact}
    <HarnessHeader
      {session}
      {stream}
      {verbose}
      {activeDrawer}
      {canSwitchModel}
      ontoggleverbose={() => (verbose = !verbose)}
      ontoggledrawer={toggleDrawer}
      onopenmodelpicker={() => {
        if (canSwitchModel) modelPickerOpen = !modelPickerOpen;
      }}
      oncollapse={() => {
        if (activeDrawer) activeDrawer = null;
        else verbose = !verbose;
      }}
    />
  {/if}

  <div class="harness-main">
    <div class="stream-col">
      <HarnessStream
        bind:this={streamRef}
        {session}
        {stream}
        {verbose}
        {compact}
        {showAgentsBar}
        oncloseagentsbar={() => (showAgentsBar = false)}
        onopenmedia={(it) => (lightboxItem = it)}
        onquickprompt={(text) => composerRef?.fillPrompt(text)}
        onreverted={() => {
          diffTick++;
        }}
      />

      {#if showAuxShell}
        <section class="aux-shell" style:height="{auxHeight}px" aria-label="Auxiliary shell">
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
              <Terminal sessionId={auxShellId} label="Auxiliary shell" compact />
            {/if}
          </div>
        </section>
      {/if}

      <HarnessComposer
        bind:this={composerRef}
        {session}
        {stream}
        overview={resolvedOverview}
        {autofocus}
        {compact}
        {modelPickerOpen}
        onmodelpickertoggle={(open) => (modelPickerOpen = open)}
        onopendrawer={(tab) => (activeDrawer = tab)}
        ontoggleterminal={() => void toggleAuxTerminal()}
        ontoggleagents={() => (showAgentsBar = !showAgentsBar)}
        onopenmedia={(it) => (lightboxItem = it)}
        onsent={() => streamRef?.scrollToBottom()}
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
        onselecttab={(t) => (activeDrawer = t)}
        onclose={() => (activeDrawer = null)}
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
  .harness-main {
    flex: 1;
    min-height: 0;
    display: flex;
    position: relative;
    overflow: hidden;
  }
  .stream-col {
    flex: 1;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }
  .aux-shell {
    flex: none;
    display: flex;
    flex-direction: column;
    border-top: 1px solid var(--border-strong);
    background: var(--panel);
    min-height: 140px;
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
