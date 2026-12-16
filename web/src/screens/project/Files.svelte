<script lang="ts">
  import { untrack } from 'svelte';
  import { SvelteMap } from 'svelte/reactivity';
  import Folder from '@lucide/svelte/icons/folder';
  import FolderOpen from '@lucide/svelte/icons/folder-open';
  import FileIcon from '@lucide/svelte/icons/file';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Copy from '@lucide/svelte/icons/copy';
  import { ApiError, api, errorMessage } from '../../lib/api/client';
  import type { FileEntry, ProjectSummary } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { highlightCode, langFromPath } from '../../lib/highlight';
  import { copyText } from '../../lib/manage';
  import { Resource } from '../../lib/resource.svelte';
  import Loadable from '../../lib/components/Loadable.svelte';
  import LocalCopies from './LocalCopies.svelte';

  let { project }: { project: ProjectSummary } = $props();
  const pid = $derived(project.id);

  interface DirState {
    entries: FileEntry[] | null;
    error: string | null;
  }

  // Multi-folder projects browse one folder of this machine at a time (`root=`).
  const roots = $derived(project.paths.filter((p) => p.local).map((p) => p.path));
  let root: string | undefined = $state(untrack(() => roots[0]));

  const dirs = new SvelteMap<string, DirState>();
  const expanded = new SvelteMap<string, boolean>();
  let selected: string | null = $state(null);

  async function loadDir(path: string): Promise<void> {
    dirs.set(path, { entries: null, error: null });
    try {
      // The daemon sorts directories first, then by name.
      const listing = await api.projects.files(pid, path, { root });
      dirs.set(path, { entries: listing.entries, error: null });
    } catch (e) {
      dirs.set(path, { entries: null, error: errorMessage(e) });
    }
  }

  // untracked: loadDir writes the SvelteMaps, which must not become dependencies of this effect.
  $effect(() => {
    void pid;
    void root;
    untrack(() => {
      dirs.clear();
      expanded.clear();
      selected = null;
      void loadDir('');
    });
  });

  function toggle(entry: FileEntry): void {
    const open = !expanded.get(entry.path);
    expanded.set(entry.path, open);
    if (open && !dirs.has(entry.path)) void loadDir(entry.path);
  }

  const content = new Resource(() =>
    selected ? api.projects.fileContent(pid, selected, { root }) : Promise.resolve(null),
  );
  $effect(() => {
    void content.load();
  });

  let silentBusy = false;

  function sameEntries(a: readonly FileEntry[] | null | undefined, b: readonly FileEntry[]): boolean {
    if (!a || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
      const ae = a[i];
      const be = b[i];
      if (!ae || !be || ae.path !== be.path || ae.name !== be.name || ae.kind !== be.kind || ae.size !== be.size) {
        return false;
      }
    }
    return true;
  }

  function visibleExpandedDirs(): string[] {
    const result: string[] = [''];
    const queue: string[] = [''];
    const seen = new Set<string>(['']);
    while (queue.length > 0) {
      const current = queue.shift()!;
      const entries = dirs.get(current)?.entries;
      if (!entries) continue;
      for (const entry of entries) {
        if (entry.kind === 'dir' && expanded.get(entry.path) === true && !seen.has(entry.path)) {
          seen.add(entry.path);
          result.push(entry.path);
          queue.push(entry.path);
        }
      }
    }
    return result;
  }

  function pruneDirSubtree(missingPath: string): void {
    const prefix = `${missingPath}/`;
    for (const key of [...expanded.keys()]) {
      if (key === missingPath || key.startsWith(prefix)) {
        expanded.delete(key);
      }
    }
    for (const key of [...dirs.keys()]) {
      if (key === missingPath || key.startsWith(prefix)) {
        dirs.delete(key);
      }
    }
  }

  async function silentRefresh(): Promise<void> {
    if (silentBusy) return;
    silentBusy = true;
    const currentPid = pid;
    const currentRoot = root;
    const currentSelected = selected;
    try {
      if (currentSelected) {
        try {
          const fresh = await api.projects.fileContent(currentPid, currentSelected, { root: currentRoot });
          if (pid === currentPid && root === currentRoot && selected === currentSelected) {
            if (!content.data || content.data.content !== fresh.content || content.data.size !== fresh.size) {
              content.data = fresh;
              content.error = null;
            }
          }
        } catch (e) {
          if (
            pid === currentPid &&
            root === currentRoot &&
            selected === currentSelected &&
            e instanceof ApiError &&
            (e.status === 404 || e.status === 413 || e.status === 415)
          ) {
            content.data = null;
            content.error = errorMessage(e);
          }
        }
      }

      const openDirs = visibleExpandedDirs();
      await Promise.allSettled(
        openDirs.map(async (dirPath) => {
          const listing = await api.projects.files(currentPid, dirPath, { root: currentRoot });
          if (pid === currentPid && root === currentRoot) {
            if (dirPath !== '' && expanded.get(dirPath) !== true) return;
            const cur = dirs.get(dirPath);
            if (!cur || !sameEntries(cur.entries, listing.entries) || cur.error !== null) {
              dirs.set(dirPath, { entries: listing.entries, error: null });
            }
            const nextDirPaths = new Set(
              listing.entries.filter((e) => e.kind === 'dir').map((e) => e.path),
            );
            const childPrefix = dirPath === '' ? '' : `${dirPath}/`;
            for (const key of [...expanded.keys()]) {
              if (!key || !key.startsWith(childPrefix)) continue;
              const rest = key.slice(childPrefix.length);
              if (rest && !rest.includes('/') && !nextDirPaths.has(key)) {
                pruneDirSubtree(key);
              }
            }
          }
        }),
      );
    } catch {
      // Ignore transient poll errors.
    } finally {
      silentBusy = false;
    }
  }

  let lastFilesTick = untrack(() => app.filesTick);
  $effect(() => {
    const tick = app.filesTick;
    if (tick === lastFilesTick) return;
    lastFilesTick = tick;
    untrack(() => {
      void silentRefresh();
    });
  });

  $effect(() => {
    void pid;
    void root;
    const onFocus = (): void => {
      if (document.visibilityState === 'visible') {
        void silentRefresh();
      }
    };
    const onVisibility = (): void => {
      if (document.visibilityState === 'visible') {
        void silentRefresh();
      }
    };
    window.addEventListener('focus', onFocus);
    document.addEventListener('visibilitychange', onVisibility);
    const interval = setInterval(() => {
      if (document.visibilityState === 'visible') {
        void silentRefresh();
      }
    }, 2500);
    return () => {
      window.removeEventListener('focus', onFocus);
      document.removeEventListener('visibilitychange', onVisibility);
      clearInterval(interval);
    };
  });

  const lines = $derived(content.data ? content.data.content.split('\n') : []);
  const highlightedHtml = $derived(content.data ? highlightCode(content.data.content, langFromPath(selected)).html : '');
</script>

{#snippet tree(path: string, depth: number)}
  {@const state = dirs.get(path)}
  {#if !state || (state.entries === null && !state.error)}
    <li class="note" style:padding-left="{depth * 14 + 8}px">Loading…</li>
  {:else if state.error}
    <li class="note err" style:padding-left="{depth * 14 + 8}px">
      {state.error} <button type="button" class="btn sm" onclick={() => loadDir(path)}>Retry</button>
    </li>
  {:else if state.entries && state.entries.length === 0}
    <li class="note" style:padding-left="{depth * 14 + 8}px">Empty folder</li>
  {:else}
    {#each state.entries ?? [] as entry (entry.path)}
      <li>
        {#if entry.kind === 'dir'}
          <button
            type="button"
            class="node"
            style:padding-left="{depth * 14 + 8}px"
            aria-expanded={expanded.get(entry.path) === true}
            onclick={() => toggle(entry)}
          >
            {#if expanded.get(entry.path)}<FolderOpen size={14} aria-hidden="true" />{:else}<Folder size={14} aria-hidden="true" />{/if}
            <span class="ellipsis">{entry.name}</span>
          </button>
          {#if expanded.get(entry.path)}
            <ul class="tree" role="group">{@render tree(entry.path, depth + 1)}</ul>
          {/if}
        {:else}
          <button
            type="button"
            class="node"
            class:selected={selected === entry.path}
            aria-current={selected === entry.path ? 'true' : undefined}
            style:padding-left="{depth * 14 + 8}px"
            onclick={() => (selected = entry.path)}
          >
            <FileIcon size={14} aria-hidden="true" />
            <span class="ellipsis">{entry.name}</span>
          </button>
        {/if}
      </li>
    {/each}
  {/if}
{/snippet}

<LocalCopies {project} />

{#if roots.length > 1}
  <label class="field roots">
    <span>Folder</span>
    <select class="select mono" bind:value={root}>
      {#each roots as r (r)}<option value={r}>{r}</option>{/each}
    </select>
  </label>
{/if}

<div class="files">
  <nav class="card side" aria-label="Project files">
    <ul class="tree">{@render tree('', 0)}</ul>
  </nav>
  <section class="card viewer" aria-label="File viewer">
    {#if !selected}
      <p class="muted pad">Select a file to view it. Files are read-only here.</p>
    {:else}
      <header class="vhead row">
        <span class="mono small ellipsis">{selected}</span>
        <span class="spacer"></span>
        <button type="button" class="btn sm ghost" title="Refresh file" disabled={content.loading} onclick={() => content.reload()}
          ><RefreshCw size={13} aria-hidden="true" />Refresh</button
        >
        <button type="button" class="btn sm ghost" title="Copy file path" onclick={() => selected && copyText(selected, 'File path')}
          ><Copy size={13} aria-hidden="true" />Copy path</button
        >
        {#if content.data}
          <button type="button" class="btn sm ghost" title="Copy file contents" onclick={() => content.data && copyText(content.data.content, 'File contents')}
            ><Copy size={13} aria-hidden="true" />Copy file</button
          >
        {/if}
      </header>
      <Loadable loading={content.loading} error={content.error} empty={!content.data} onretry={() => content.load()}>
        <!-- Binary and >1 MiB files arrive as errors (415 binary_file, 413 file_too_large). -->
        <div class="code">
          <pre class="nums" aria-hidden="true">{lines.map((_, i) => i + 1).join('\n')}</pre>
          <!-- highlightCode escapes all user text and emits only hljs <span> tags -->
          <pre class="text hljs">{@html highlightedHtml}</pre>
        </div>
      </Loadable>
    {/if}
  </section>
</div>

<style>
  .files {
    display: grid;
    grid-template-columns: 280px minmax(0, 1fr);
    gap: 16px;
    align-items: stretch;
  }
  .side {
    padding: 6px;
    min-height: 320px;
    max-height: 70vh;
    overflow: auto;
  }
  .tree {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .node {
    display: flex;
    align-items: center;
    gap: 6px;
    width: 100%;
    padding: 4px 8px;
    border: 0;
    border-radius: 6px;
    background: transparent;
    text-align: left;
    cursor: pointer;
    color: var(--text-2);
    font-size: 13px;
  }
  .node:hover {
    background: var(--panel-2);
    color: var(--text);
  }
  .node.selected {
    background: var(--accent-soft);
    color: var(--accent);
  }
  .note {
    font-size: 12.5px;
    color: var(--text-3);
    padding: 4px 8px;
  }
  .note.err {
    color: var(--danger);
  }
  .viewer {
    display: flex;
    flex-direction: column;
    min-height: 320px;
    max-height: 70vh;
    overflow: hidden;
  }
  .vhead {
    flex: none;
    padding: 8px 12px;
    border-bottom: 1px solid var(--border);
    color: var(--text-2);
    min-width: 0;
  }
  .pad {
    padding: 16px;
  }
  .roots {
    max-width: 520px;
  }
  .code {
    display: flex;
    flex: 1;
    min-height: 0;
    overflow: auto;
  }
  .code pre {
    margin: 0;
    padding: 10px 12px;
    font-size: 12.5px;
    line-height: 1.5;
  }
  .nums {
    text-align: right;
    color: var(--text-3);
    user-select: none;
    border-right: 1px solid var(--border);
    background: var(--panel-2);
    flex: none;
  }
  .text {
    flex: 1;
    white-space: pre;
  }
  @media (max-width: 760px) {
    .files {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
