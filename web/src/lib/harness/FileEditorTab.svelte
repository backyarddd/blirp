<script module lang="ts">
  export interface OpenFileTarget {
    path: string;
    line?: number | null;
    endLine?: number | null;
  }
</script>

<script lang="ts">
  import { untrack } from 'svelte';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import CircleAlert from '@lucide/svelte/icons/circle-alert';
  import Code from '@lucide/svelte/icons/code';
  import Copy from '@lucide/svelte/icons/copy';
  import CornerLeftUp from '@lucide/svelte/icons/corner-left-up';
  import FileCode from '@lucide/svelte/icons/file-code';
  import FileIcon from '@lucide/svelte/icons/file';
  import Folder from '@lucide/svelte/icons/folder';
  import FolderOpen from '@lucide/svelte/icons/folder-open';
  import LoaderCircle from '@lucide/svelte/icons/loader-circle';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Save from '@lucide/svelte/icons/save';
  import TextWrap from '@lucide/svelte/icons/text-wrap';
  import { api, errorMessage } from '../api/client';
  import type { FileEntry, OpenTarget, Session, SessionFileResponse } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { dialogs } from '../dialogs.svelte';
  import { formatBytes } from '../files';
  import { highlightCode, langFromPath } from '../highlight';
  import { copyText } from '../manage';

  interface Props {
    session: Session;
    target: OpenFileTarget | null;
    readonly?: boolean;
    onnavigate?: (next: OpenFileTarget) => void;
  }

  interface Breadcrumb {
    label: string;
    path: string;
  }

  interface TargetSnapshot {
    sid: string;
    path: string;
    line: number | null;
    endLine: number | null;
  }

  let { session, target, readonly = false, onnavigate }: Props = $props();

  let loaded = $state.raw<SessionFileResponse | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let currentPath = $state('');
  let draft = $state('');
  let savedContent = $state('');
  let hadCrlf = $state(false);
  let saving = $state(false);
  let wordWrap = $state(false);
  let cursorLine = $state(1);
  let cursorCol = $state(1);
  let activeLine = $state<number | null>(null);
  let highlightStart = $state<number | null>(null);
  let highlightEnd = $state<number | null>(null);

  let scrollContainerEl: HTMLDivElement | undefined = $state();
  let textareaEl: HTMLTextAreaElement | undefined = $state();

  // Non-reactive guards to prevent stale async responses and duplicate fetches.
  let loadGen = 0;
  let lastSessionId = '';
  let skipNextPropSync: TargetSnapshot | null = null;

  const canWrite = $derived(!readonly && app.control);
  const canOpenLocal = $derived(app.admin && app.selfId !== null && session.machine_id === app.selfId);
  const isFile = $derived(loaded?.kind === 'file');
  const isDir = $derived(loaded?.kind === 'dir');
  const dirty = $derived(isFile && draft !== savedContent);
  const lang = $derived(loaded?.kind === 'file' ? langFromPath(loaded.path) : null);
  const highlightedHtml = $derived(isFile ? highlightCode(draft, lang).html : '');
  const lineCount = $derived(isFile ? countLines(draft) : 0);
  const draftBytes = $derived(isFile ? utf8ByteLength(draft) : (loaded?.size ?? 0));
  const lineRangeLabel = $derived(formatLineRange(highlightStart, highlightEnd));
  const breadcrumbs = $derived(buildBreadcrumbs(loaded, session.cwd));
  const parentRelPath = $derived(parentOfRelPath(loaded?.rel_path ?? null));
  const errorOpenPath = $derived(target?.path || currentPath || session.cwd);
  const headerFallbackPath = $derived(loaded ? (loaded.rel_path ?? loaded.path) : (currentPath || session.cwd));

  function normalizePath(p: string): string {
    return p.replaceAll('\\', '/').replace(/\/+$/, '');
  }

  function basenameOf(p: string): string {
    const clean = normalizePath(p);
    if (!clean) return '';
    const idx = clean.lastIndexOf('/');
    return idx === -1 ? clean : clean.slice(idx + 1);
  }

  function countLines(text: string): number {
    let n = 1;
    for (let i = 0; i < text.length; i++) {
      if (text.charCodeAt(i) === 10) n++;
    }
    return n;
  }

  function utf8ByteLength(text: string): number {
    return new TextEncoder().encode(text).length;
  }

  function formatLineRange(start: number | null, end: number | null): string | null {
    if (start == null || start < 1) return null;
    if (end != null && end > start) return `L${start}-${end}`;
    return `L${start}`;
  }

  function parentOfRelPath(rel: string | null): string | null {
    if (rel === null || rel === '') return null;
    const clean = normalizePath(rel);
    if (!clean) return null;
    const idx = clean.lastIndexOf('/');
    return idx === -1 ? '' : clean.slice(0, idx);
  }

  function buildBreadcrumbs(file: SessionFileResponse | null, cwd: string): Breadcrumb[] | null {
    if (!file || file.rel_path === null) return null;
    const rootLabel = basenameOf(cwd) || 'workspace';
    const crumbs: Breadcrumb[] = [{ label: rootLabel, path: '' }];
    const rel = normalizePath(file.rel_path);
    if (!rel) return crumbs;
    const parts = rel.split('/').filter(Boolean);
    let acc = '';
    for (const part of parts) {
      acc = acc ? `${acc}/${part}` : part;
      crumbs.push({ label: part, path: acc });
    }
    return crumbs;
  }

  function matchesLoaded(reqPath: string, file: SessionFileResponse | null): boolean {
    if (!file) return false;
    const norm = normalizePath(reqPath);
    if (norm === normalizePath(file.path)) return true;
    if (file.rel_path !== null && norm === normalizePath(file.rel_path)) return true;
    if (norm === '' && file.rel_path === '') return true;
    return false;
  }

  function isHighlightedLine(lineNumber: number): boolean {
    if (highlightStart == null) return false;
    const end = highlightEnd ?? highlightStart;
    return lineNumber >= highlightStart && lineNumber <= end;
  }

  function sameSnapshot(a: TargetSnapshot | null, b: TargetSnapshot): boolean {
    return a !== null && a.sid === b.sid && a.path === b.path && a.line === b.line && a.endLine === b.endLine;
  }

  function resetScroll(): void {
    if (scrollContainerEl) {
      scrollContainerEl.scrollTop = 0;
      scrollContainerEl.scrollLeft = 0;
    }
  }

  function scrollToLine(line: number): void {
    if (!scrollContainerEl) return;
    const refEl = textareaEl ?? scrollContainerEl;
    const style = getComputedStyle(refEl);
    const parsedLh = Number.parseFloat(style.lineHeight);
    const lineHeightPx = Number.isFinite(parsedLh) && parsedLh > 0 ? parsedLh : 12.5 * 1.55;
    const viewportHeight = scrollContainerEl.clientHeight || 300;
    const top = Math.max(0, (line - 1) * lineHeightPx - viewportHeight / 3);
    scrollContainerEl.scrollTop = top;
  }

  function jumpToLine(line: number): void {
    if (!isFile) return;
    cursorLine = line;
    cursorCol = 1;
    activeLine = line;
    if (!textareaEl) return;
    let offset = 0;
    let cur = 1;
    while (cur < line && offset < draft.length) {
      const nl = draft.indexOf('\n', offset);
      if (nl === -1) {
        offset = draft.length;
        break;
      }
      offset = nl + 1;
      cur++;
    }
    textareaEl.focus();
    textareaEl.setSelectionRange(offset, offset);
    scrollToLine(line);
  }

  function updateCursor(): void {
    if (!textareaEl) return;
    const pos = textareaEl.selectionStart ?? 0;
    const before = draft.slice(0, pos);
    const lastNl = before.lastIndexOf('\n');
    let line = 1;
    for (let i = 0; i < before.length; i++) {
      if (before.charCodeAt(i) === 10) line++;
    }
    const col = lastNl === -1 ? pos + 1 : pos - lastNl;
    cursorLine = line;
    cursorCol = col;
    activeLine = line;
  }

  async function confirmDiscard(nextLabel: string): Promise<boolean> {
    const fileLabel = loaded?.rel_path || loaded?.path || 'this file';
    return dialogs.confirm({
      title: 'Discard unsaved changes?',
      body: `You have unsaved edits in ${fileLabel}. Discard them and ${nextLabel}?`,
      confirm: 'Discard',
      danger: true,
    });
  }

  async function fetchFile(
    sid: string,
    reqPath: string,
    reqLine: number | null,
    reqEndLine: number | null,
  ): Promise<void> {
    const gen = ++loadGen;
    currentPath = reqPath;
    loading = true;
    error = null;
    highlightStart = reqLine;
    highlightEnd = reqEndLine ?? reqLine;
    try {
      const res = await api.sessions.file(sid, reqPath || undefined);
      if (gen !== loadGen) return;
      loaded = res;
      if (res.kind === 'file') {
        const raw = res.content ?? '';
        hadCrlf = raw.includes('\r\n');
        const norm = raw.replace(/\r\n/g, '\n');
        draft = norm;
        savedContent = norm;
        const initialLine = reqLine != null && reqLine >= 1 ? reqLine : 1;
        cursorLine = initialLine;
        cursorCol = 1;
        activeLine = reqLine != null && reqLine >= 1 ? reqLine : null;
        if (reqLine != null && reqLine >= 1) {
          requestAnimationFrame(() => scrollToLine(reqLine));
        } else {
          requestAnimationFrame(() => resetScroll());
        }
      } else {
        hadCrlf = false;
        draft = '';
        savedContent = '';
        cursorLine = 1;
        cursorCol = 1;
        activeLine = null;
      }
    } catch (e) {
      if (gen !== loadGen) return;
      loaded = null;
      hadCrlf = false;
      draft = '';
      savedContent = '';
      activeLine = reqLine;
      error = errorMessage(e);
    } finally {
      if (gen === loadGen) loading = false;
    }
  }

  async function syncFromTarget(snap: TargetSnapshot): Promise<void> {
    if (sameSnapshot(skipNextPropSync, snap)) {
      skipNextPropSync = null;
      return;
    }
    skipNextPropSync = null;

    if (snap.sid !== lastSessionId) {
      lastSessionId = snap.sid;
      loaded = null;
      hadCrlf = false;
      draft = '';
      savedContent = '';
      error = null;
      saving = false;
      await fetchFile(snap.sid, snap.path, snap.line, snap.endLine);
      return;
    }

    if (loaded !== null && matchesLoaded(snap.path, loaded)) {
      highlightStart = snap.line;
      highlightEnd = snap.endLine ?? snap.line;
      if (loaded.kind === 'file' && snap.line != null && snap.line >= 1) {
        cursorLine = snap.line;
        cursorCol = 1;
        activeLine = snap.line;
        requestAnimationFrame(() => scrollToLine(snap.line!));
      }
      return;
    }

    if (dirty) {
      const ok = await confirmDiscard(`open ${snap.path || 'the session folder'}`);
      if (snap.sid !== lastSessionId) return;
      if (!ok) {
        if (loaded) {
          const revertTarget: OpenFileTarget = { path: loaded.path, line: cursorLine };
          skipNextPropSync = {
            sid: session.id,
            path: revertTarget.path,
            line: revertTarget.line ?? null,
            endLine: null,
          };
          onnavigate?.(revertTarget);
        }
        return;
      }
    }

    await fetchFile(snap.sid, snap.path, snap.line, snap.endLine);
  }

  $effect(() => {
    const snap: TargetSnapshot = {
      sid: session.id,
      path: target?.path ?? '',
      line: target?.line ?? null,
      endLine: target?.endLine ?? null,
    };
    untrack(() => {
      void syncFromTarget(snap);
    });
  });

  async function navigateTo(next: OpenFileTarget): Promise<void> {
    const reqPath = next.path;
    const reqLine = next.line ?? null;
    const reqEndLine = next.endLine ?? null;
    if (dirty && !matchesLoaded(reqPath, loaded)) {
      const ok = await confirmDiscard(`open ${reqPath || 'the session folder'}`);
      if (!ok) return;
    }
    skipNextPropSync = {
      sid: session.id,
      path: reqPath,
      line: reqLine,
      endLine: reqEndLine,
    };
    onnavigate?.(next);
    await fetchFile(session.id, reqPath, reqLine, reqEndLine);
  }

  async function save(): Promise<void> {
    if (!loaded || loaded.kind !== 'file' || !canWrite || !dirty || saving) return;
    saving = true;
    const saveGen = loadGen;
    const contentToSave = draft;
    const payload = hadCrlf ? contentToSave.replace(/\n/g, '\r\n') : contentToSave;
    const pathToSave = loaded.path;
    try {
      const res = await api.sessions.saveFile(session.id, {
        path: pathToSave,
        content: payload,
      });
      if (saveGen === loadGen) {
        savedContent = contentToSave;
        loaded = { ...res, content: payload };
      }
      app.toast('File saved', 'info');
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not save file: ${errorMessage(e)}`);
    } finally {
      saving = false;
    }
  }

  async function reload(): Promise<void> {
    if (dirty) {
      const ok = await confirmDiscard('reload from disk');
      if (!ok) return;
    }
    const pathToReload = loaded ? (loaded.rel_path ?? loaded.path) : currentPath;
    await fetchFile(session.id, pathToReload, highlightStart, highlightEnd);
  }

  async function openExternal(mode: OpenTarget, path: string, line?: number | null): Promise<void> {
    try {
      await api.sessions.open(session.id, mode, path, mode === 'editor' ? (line ?? null) : null);
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not open ${mode === 'editor' ? 'in editor' : 'folder'}: ${errorMessage(e)}`);
    }
  }

  function handleKeydown(e: KeyboardEvent): void {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
      e.preventDefault();
      void save();
      return;
    }
    if (e.key === 'Tab' && canWrite && textareaEl) {
      e.preventDefault();
      const start = textareaEl.selectionStart;
      const end = textareaEl.selectionEnd;
      draft = `${draft.slice(0, start)}  ${draft.slice(end)}`;
      const nextPos = start + 2;
      requestAnimationFrame(() => {
        if (!textareaEl) return;
        textareaEl.selectionStart = nextPos;
        textareaEl.selectionEnd = nextPos;
        updateCursor();
      });
    }
  }

  function openEntry(entry: FileEntry): void {
    void navigateTo({ path: entry.path });
  }
</script>

<section class="ed-root" aria-label="Session file editor">
  <header class="ed-toolbar">
    <div class="ed-path-row">
      <span class="ed-kind-icon" aria-hidden="true">
        {#if isDir}
          <FolderOpen size={14} />
        {:else if isFile}
          <FileCode size={14} />
        {:else}
          <FileIcon size={14} />
        {/if}
      </span>

      {#if breadcrumbs}
        <nav class="ed-crumbs mono" aria-label="File path">
          {#each breadcrumbs as crumb, idx (crumb.path + ':' + idx)}
            {#if idx > 0}
              <ChevronRight size={11} class="ed-crumb-sep" aria-hidden="true" />
            {/if}
            {#if idx < breadcrumbs.length - 1}
              <button
                type="button"
                class="ed-crumb-btn"
                title={crumb.path || session.cwd}
                onclick={() => void navigateTo({ path: crumb.path })}
              >
                {crumb.label}
              </button>
            {:else}
              <span class="ed-crumb-cur ellipsis" title={loaded?.path ?? crumb.path}>{crumb.label}</span>
            {/if}
          {/each}
        </nav>
      {:else}
        <span class="ed-path-text mono ellipsis" title={loaded?.path ?? headerFallbackPath}>
          {headerFallbackPath}
        </span>
      {/if}

      {#if lineRangeLabel}
        <span class="badge ed-line-badge mono">{lineRangeLabel}</span>
      {/if}

      {#if dirty}
        <span class="ed-dirty" title="Unsaved changes">• Unsaved</span>
      {/if}
    </div>

    <div class="ed-actions">
      {#if isFile && canWrite}
        <button
          type="button"
          class="btn sm primary ed-save-btn"
          disabled={!dirty || saving}
          title="Save file (Ctrl+S / Cmd+S)"
          onclick={() => void save()}
        >
          {#if saving}
            <LoaderCircle size={12} class="spin" aria-hidden="true" />
            Saving…
          {:else}
            <Save size={12} aria-hidden="true" />
            Save
          {/if}
        </button>
      {/if}

      <button
        type="button"
        class="icon-btn sm"
        title="Reload from disk"
        aria-label="Reload from disk"
        disabled={loading}
        onclick={() => void reload()}
      >
        <RefreshCw size={13} class={loading ? 'spin' : ''} aria-hidden="true" />
      </button>

      {#if isFile}
        <button
          type="button"
          class="icon-btn sm"
          class:ed-btn-on={wordWrap}
          title={wordWrap ? 'Disable word wrap' : 'Enable word wrap'}
          aria-label="Toggle word wrap"
          aria-pressed={wordWrap}
          onclick={() => (wordWrap = !wordWrap)}
        >
          <TextWrap size={13} aria-hidden="true" />
        </button>
      {/if}

      {#if loaded}
        <button
          type="button"
          class="icon-btn sm"
          title="Copy full path"
          aria-label="Copy full path"
          onclick={() => loaded && void copyText(loaded.path, 'Path')}
        >
          <Copy size={13} aria-hidden="true" />
        </button>

        {#if canOpenLocal}
          <button
            type="button"
            class="icon-btn sm"
            title="Open in Editor"
            aria-label="Open in Editor"
            onclick={() =>
              loaded && void openExternal('editor', loaded.path, isFile ? (activeLine ?? target?.line ?? null) : null)}
          >
            <Code size={13} aria-hidden="true" />
          </button>

          <button
            type="button"
            class="icon-btn sm"
            title="Reveal in Folder"
            aria-label="Reveal in Folder"
            onclick={() => loaded && void openExternal('folder', loaded.path)}
          >
            <FolderOpen size={13} aria-hidden="true" />
          </button>
        {/if}
      {/if}
    </div>
  </header>

  <div class="ed-body">
    {#if loading && !loaded}
      <div class="ed-state muted small">
        <LoaderCircle size={16} class="spin" aria-hidden="true" />
        <span>Loading…</span>
      </div>
    {:else if error}
      <div class="ed-state ed-error">
        <CircleAlert size={18} class="ed-err-icon" aria-hidden="true" />
        <p class="ed-err-msg">{error}</p>
        {#if errorOpenPath}
          <p class="ed-err-path mono small muted ellipsis" title={errorOpenPath}>{errorOpenPath}</p>
        {/if}
        <div class="row wrap ed-err-actions">
          <button type="button" class="btn sm" onclick={() => void reload()}>
            <RefreshCw size={12} aria-hidden="true" />
            Retry
          </button>
          {#if canOpenLocal && errorOpenPath}
            <button
              type="button"
              class="btn sm"
              onclick={() => void openExternal('editor', errorOpenPath, target?.line ?? null)}
            >
              <Code size={12} aria-hidden="true" />
              Open in Editor
            </button>
            <button type="button" class="btn sm" onclick={() => void openExternal('folder', errorOpenPath)}>
              <FolderOpen size={12} aria-hidden="true" />
              Reveal in Folder
            </button>
          {/if}
        </div>
      </div>
    {:else if isDir && loaded}
      <div class="ed-dir">
        {#if parentRelPath !== null}
          <button
            type="button"
            class="ed-dir-row ed-dir-up"
            onclick={() => void navigateTo({ path: parentRelPath })}
          >
            <CornerLeftUp size={14} class="ed-entry-icon" aria-hidden="true" />
            <span class="mono">Up (..)</span>
          </button>
        {:else if loaded.rel_path === null}
          <button type="button" class="ed-dir-row ed-dir-up" onclick={() => void navigateTo({ path: '' })}>
            <CornerLeftUp size={14} class="ed-entry-icon" aria-hidden="true" />
            <span class="mono">Back to session folder</span>
          </button>
        {/if}

        {#if loaded.entries.length === 0}
          <p class="ed-empty muted small">This folder is empty.</p>
        {:else}
          <ul class="ed-dir-list">
            {#each loaded.entries as entry (entry.path)}
              <li>
                <button type="button" class="ed-dir-row" onclick={() => openEntry(entry)}>
                  {#if entry.kind === 'dir'}
                    <Folder size={14} class="ed-entry-icon dir" aria-hidden="true" />
                  {:else}
                    <FileIcon size={14} class="ed-entry-icon" aria-hidden="true" />
                  {/if}
                  <span class="ed-entry-name ellipsis">{entry.name}{entry.kind === 'dir' ? '/' : ''}</span>
                  {#if entry.kind !== 'dir'}
                    <span class="ed-entry-size mono faint num">{formatBytes(entry.size)}</span>
                  {/if}
                </button>
              </li>
            {/each}
          </ul>
        {/if}
      </div>
    {:else if isFile && loaded}
      <div class="ed-scroll" bind:this={scrollContainerEl}>
        <div class="ed-canvas" class:wrap={wordWrap}>
          {#if !wordWrap}
            <div class="ed-gutter" aria-hidden="true">
              {#each { length: lineCount } as _, i (i)}
                {@const n = i + 1}
                <button
                  type="button"
                  tabindex={-1}
                  class="ed-ln num"
                  class:target={isHighlightedLine(n)}
                  class:active={n === cursorLine}
                  onclick={() => jumpToLine(n)}
                >
                  {n}
                </button>
              {/each}
            </div>
          {/if}

          <!-- highlightCode escapes all user text and emits only hljs <span> tags -->
          <pre class="ed-highlight hljs" aria-hidden="true">{@html highlightedHtml + '\n'}</pre>
          <textarea
            class="ed-textarea"
            bind:this={textareaEl}
            bind:value={draft}
            readonly={!canWrite}
            spellcheck="false"
            autocomplete="off"
            autocapitalize="off"
            wrap={wordWrap ? 'soft' : 'off'}
            aria-label={`Edit ${loaded.rel_path || loaded.path}`}
            onkeydown={handleKeydown}
            onclick={updateCursor}
            onkeyup={updateCursor}
            oninput={updateCursor}
            onselect={updateCursor}
          ></textarea>
        </div>
      </div>

      <footer class="ed-status">
        <span class="mono num">Ln {cursorLine}, Col {cursorCol}</span>
        <span class="ed-sep" aria-hidden="true">·</span>
        <span>{lang ?? 'plain text'}</span>
        <span class="ed-sep" aria-hidden="true">·</span>
        <span class="mono num">{formatBytes(draftBytes)}</span>
        <span class="ed-sep" aria-hidden="true">·</span>
        <span>UTF-8</span>
        <span class="spacer"></span>
        {#if !canWrite}
          <span class="badge ed-ro">Read-only</span>
        {:else if dirty}
          <span class="faint">Ctrl+S to save</span>
        {/if}
      </footer>
    {/if}
  </div>
</section>

<style>
  .ed-root {
    display: flex;
    flex-direction: column;
    height: 100%;
    min-height: 0;
    background: var(--panel);
  }

  .ed-toolbar {
    flex: none;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
    padding: 6px 8px;
    border-bottom: 1px solid var(--border);
    background: var(--panel-2);
  }

  .ed-path-row {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    flex: 1 1 160px;
  }

  .ed-kind-icon {
    display: inline-grid;
    place-items: center;
    flex: none;
    color: var(--text-3);
  }

  .ed-crumbs {
    display: flex;
    align-items: center;
    gap: 2px;
    min-width: 0;
    overflow: hidden;
    font-size: 11.5px;
    color: var(--text-2);
  }

  .ed-crumb-btn {
    border: 0;
    background: transparent;
    padding: 1px 4px;
    border-radius: var(--radius-xs);
    color: var(--text-2);
    cursor: pointer;
    font: inherit;
    white-space: nowrap;
    flex: 0 1 auto;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .ed-crumb-btn:hover {
    background: var(--panel-3);
    color: var(--text);
  }

  .ed-crumb-cur {
    color: var(--text);
    font-weight: 600;
    padding: 1px 3px;
    flex: 1 1 auto;
  }

  .ed-crumbs :global(.ed-crumb-sep) {
    flex: none;
    color: var(--text-3);
  }

  .ed-path-text {
    font-size: 11.5px;
    color: var(--text);
    font-weight: 500;
  }

  .ed-line-badge {
    height: 18px;
    padding: 0 6px;
    font-size: 10.5px;
    background: var(--working-bg);
    color: var(--working);
    flex: none;
  }

  .ed-dirty {
    font-size: 11px;
    font-weight: 600;
    color: var(--waiting);
    white-space: nowrap;
    flex: none;
  }

  .ed-actions {
    display: flex;
    align-items: center;
    gap: 3px;
    flex: none;
  }

  .ed-save-btn {
    height: 24px;
    padding: 0 8px;
    font-size: 11.5px;
  }

  .ed-btn-on {
    background: var(--panel-3);
    color: var(--text);
    border-color: var(--border-strong);
  }

  .ed-root :global(.spin) {
    animation: spin 1.1s linear infinite;
  }

  .ed-body {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .ed-state {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 8px;
    padding: 24px 16px;
    text-align: center;
  }

  .ed-error :global(.ed-err-icon) {
    color: var(--danger);
  }

  .ed-err-msg {
    margin: 0;
    font-size: 13px;
    color: var(--text);
    max-width: 340px;
    overflow-wrap: anywhere;
  }

  .ed-err-path {
    margin: 0;
    max-width: 100%;
  }

  .ed-err-actions {
    justify-content: center;
    margin-top: 4px;
  }

  /* Folder view */
  .ed-dir {
    flex: 1;
    min-height: 0;
    overflow: auto;
    padding: 6px;
  }

  .ed-dir-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    gap: 1px;
  }

  .ed-dir-row {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 5px 8px;
    border: 0;
    border-radius: var(--radius-xs);
    background: transparent;
    color: var(--text);
    font-size: 12.5px;
    text-align: left;
    cursor: pointer;
    transition: background-color 0.1s ease;
  }

  .ed-dir-row:hover {
    background: var(--panel-2);
  }

  .ed-dir-up {
    color: var(--text-2);
    margin-bottom: 4px;
    border-bottom: 1px solid var(--border);
    border-radius: var(--radius-xs) var(--radius-xs) 0 0;
  }

  .ed-dir :global(.ed-entry-icon) {
    flex: none;
    color: var(--text-3);
  }

  .ed-dir :global(.ed-entry-icon.dir) {
    color: var(--focus);
  }

  .ed-entry-name {
    flex: 1;
    min-width: 0;
  }

  .ed-entry-size {
    flex: none;
    font-size: 11px;
  }

  .ed-empty {
    margin: 12px 8px;
  }

  /* Code editor */
  .ed-scroll {
    flex: 1;
    min-height: 0;
    overflow: auto;
    background: var(--bg);
  }

  .ed-canvas {
    display: grid;
    grid-template-columns: auto 1fr;
    min-height: 100%;
    min-width: 100%;
    width: max-content;
  }

  .ed-canvas.wrap {
    grid-template-columns: minmax(0, 1fr);
    width: 100%;
  }

  .ed-gutter {
    grid-area: 1 / 1;
    position: sticky;
    left: 0;
    z-index: 2;
    padding: 10px 0;
    user-select: none;
    background: var(--panel-2);
    border-right: 1px solid var(--border);
    min-width: 44px;
  }

  .ed-ln {
    display: block;
    width: 100%;
    border: 0;
    background: transparent;
    padding: 0 8px 0 10px;
    text-align: right;
    font-family: var(--mono);
    font-size: 12.5px;
    line-height: 1.55;
    color: var(--text-3);
    cursor: pointer;
  }

  .ed-ln:hover {
    color: var(--text-2);
  }

  .ed-ln.active {
    background: var(--panel-3);
    color: var(--text);
    font-weight: 600;
  }

  .ed-ln.target {
    background: var(--working-bg);
    color: var(--working);
    box-shadow: inset 2px 0 0 var(--focus);
    font-weight: 600;
  }

  .ed-highlight,
  .ed-textarea {
    grid-area: 1 / 2;
    margin: 0;
    padding: 10px 12px;
    border: 0;
    box-sizing: border-box;
    font-family: var(--mono);
    font-size: 12.5px;
    line-height: 1.55;
    tab-size: 2;
    -moz-tab-size: 2;
    letter-spacing: normal;
    word-spacing: normal;
    font-variant-ligatures: none;
    white-space: pre;
    overflow-wrap: normal;
    overflow: hidden;
  }

  .ed-canvas.wrap .ed-highlight,
  .ed-canvas.wrap .ed-textarea {
    grid-area: 1 / 1;
    min-width: 0;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .ed-highlight {
    pointer-events: none;
    color: var(--text);
    background: transparent;
  }

  .ed-textarea {
    width: 100%;
    height: 100%;
    resize: none;
    outline: none;
    background: transparent;
    color: transparent;
    -webkit-text-fill-color: transparent;
    caret-color: var(--text);
  }

  .ed-textarea::selection {
    background: color-mix(in srgb, var(--focus) 28%, transparent);
    color: transparent;
    -webkit-text-fill-color: transparent;
  }

  /* Status bar */
  .ed-status {
    flex: none;
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 4px 10px;
    border-top: 1px solid var(--border);
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 11px;
    white-space: nowrap;
    overflow: hidden;
  }

  .ed-sep {
    color: var(--text-3);
  }

  .ed-ro {
    height: 17px;
    padding: 0 6px;
    font-size: 10px;
  }
</style>
