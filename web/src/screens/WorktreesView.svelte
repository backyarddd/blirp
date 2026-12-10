<script lang="ts">
  // The git worktrees blirp made for sessions on this machine (`blirp worktrees list`): their changes,
  // Prune for the clean ones of ended sessions, Archive/Run recipe actions, and Remove per worktree.
  import Archive from '@lucide/svelte/icons/archive';
  import FolderX from '@lucide/svelte/icons/folder-x';
  import Play from '@lucide/svelte/icons/play';
  import Scissors from '@lucide/svelte/icons/scissors';
  import X from '@lucide/svelte/icons/x';
  import { ApiError, api, errorMessage } from '../lib/api/client';
  import type {
    Session,
    WorktreeInfo,
    WorktreeScriptOutput,
  } from '../lib/api/types.gen';
  import { app } from '../lib/app.svelte';
  import { dialogs } from '../lib/dialogs.svelte';
  import { removeWorktreeNow } from '../lib/manage';
  import { Resource } from '../lib/resource.svelte';
  import { href } from '../lib/router';
  import { isLive, sessionTitle } from '../lib/status';
  import { formatRelative } from '../lib/time';
  import Loadable from '../lib/components/Loadable.svelte';

  const list = new Resource(() => api.worktrees.list());
  $effect(() => {
    void list.load();
  });

  // The force dialog of a dirty worktree closes after a force removal (or Cancel): read again.
  let forcing = false;
  $effect(() => {
    const open = dialogs.dirtyWorktree !== null;
    if (forcing && !open) void list.reload();
    forcing = open;
  });

  let busy = $state(false);
  let runningKey = $state<string | null>(null);
  let scriptResult = $state<{ label: string; output: WorktreeScriptOutput } | null>(null);

  async function prune(): Promise<void> {
    busy = true;
    const out = await app.act(() => api.worktrees.prune());
    busy = false;
    if (!out) return;
    const removed = out.filter((w) => w.removed).length;
    app.toast(`Removed ${removed} ${removed === 1 ? 'worktree' : 'worktrees'}; kept ${out.length - removed}.`, 'info');
    void list.reload();
  }

  async function remove(s: Session, w: WorktreeInfo): Promise<void> {
    const ok = await dialogs.confirm({
      title: 'Remove worktree?',
      body: `Remove the git worktree of "${sessionTitle(s)}" at ${w.path}? The folder is deleted; its branch is kept.`,
      confirm: 'Remove worktree',
      danger: true,
    });
    if (!ok) return;
    busy = true;
    await removeWorktreeNow(s, false);
    busy = false;
    void list.reload();
  }

  async function archive(s: Session, w: WorktreeInfo): Promise<void> {
    const ok = await dialogs.confirm({
      title: 'Archive worktree?',
      body: `Run the archive script (if trusted) and remove the worktree of "${sessionTitle(s)}" at ${w.path}? Its branch is kept.`,
      confirm: 'Archive',
    });
    if (!ok) return;
    busy = true;
    try {
      const res = await api.sessions.archiveWorktree(s.id, { force: false });
      handleArchiveSuccess(s, res);
    } catch (e) {
      if (e instanceof ApiError && (e.code === 'dirty_worktree' || e.code === 'worktree_dirty')) {
        const forceOk = await dialogs.confirm({
          title: 'Worktree has uncommitted changes',
          body: `${e.message} Force archive anyway? Uncommitted changes in ${w.path} will be lost.`,
          confirm: 'Force archive',
          danger: true,
        });
        if (forceOk) {
          try {
            const res = await api.sessions.archiveWorktree(s.id, { force: true });
            handleArchiveSuccess(s, res);
          } catch (fe) {
            app.noteForbidden(fe);
            app.toast(`Archive failed: ${errorMessage(fe)}`);
          }
        }
      } else {
        app.noteForbidden(e);
        app.toast(`Archive failed: ${errorMessage(e)}`);
      }
    } finally {
      busy = false;
      void list.reload();
    }
  }

  function handleArchiveSuccess(
    s: Session,
    res: { script_output?: WorktreeScriptOutput; script_skipped_untrusted: boolean },
  ): void {
    if (res.script_output) {
      scriptResult = { label: `${sessionTitle(s)} · archive`, output: res.script_output };
      app.toast(
        `Archived worktree (archive script exited ${res.script_output.exit_code}).`,
        'info',
      );
    } else if (res.script_skipped_untrusted) {
      app.toast('Archived worktree (archive script skipped: project not trusted).', 'info');
    } else {
      app.toast('Archived worktree.', 'info');
    }
  }

  async function runScript(s: Session, script: string): Promise<void> {
    const key = `${s.id}:${script}`;
    runningKey = key;
    try {
      const output = await api.sessions.runWorktreeScript(s.id, script);
      scriptResult = { label: `${sessionTitle(s)} · ${script}`, output };
      if (output.timed_out) {
        app.toast(`Script "${script}" timed out.`);
      } else if (output.exit_code !== 0) {
        app.toast(`Script "${script}" exited with code ${output.exit_code}.`);
      } else {
        app.toast(`Script "${script}" finished.`, 'info');
      }
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not run "${script}": ${errorMessage(e)}`);
    } finally {
      runningKey = null;
    }
  }

  const changes = (w: WorktreeInfo): string =>
    w.state === 'changed'
      ? `${w.changes} uncommitted ${w.changes === 1 ? 'change' : 'changes'}`
      : w.state === 'unknown'
        ? `state unknown: ${w.error ?? 'git status failed'}`
        : w.state === 'missing'
          ? 'folder missing'
          : 'clean';
</script>

<div class="page">
  <div class="page-inner">
    <nav class="crumbs small" aria-label="Breadcrumb"><a href={href.settings()}>Settings</a> <span class="sep" aria-hidden="true">/</span> <span class="current" aria-current="page">Worktrees</span></nav>
    <div class="row wrap head">
      <h1 class="page-title">Session worktrees</h1>
      <span class="spacer"></span>
      {#if app.control}
        <button type="button" class="btn" disabled={busy} onclick={prune}><Scissors size={15} aria-hidden="true" />Prune</button>
      {/if}
    </div>
    <p class="muted sub">
      Git worktrees blirp made for sessions on this machine, in <code>~/.blirp/worktrees</code>. Prune removes those of ended sessions
      without uncommitted changes. Removing or archiving a worktree deletes its folder; its <code>blirp/…</code> branch and commits are kept.
    </p>
    {#if scriptResult}
      {@const out = scriptResult.output}
      <div class="card script-out" role="region" aria-label="Worktree script output">
        <div class="row wrap script-out-head">
          <strong>{scriptResult.label}</strong>
          <span class="badge" class:warn={out.timed_out || out.exit_code !== 0}>
            {out.timed_out ? 'timed out' : `exit ${out.exit_code}`}
          </span>
          {#if out.truncated}
            <span class="small muted">truncated</span>
          {/if}
          <span class="spacer"></span>
          <button
            type="button"
            class="btn sm"
            aria-label="Dismiss script output"
            onclick={() => (scriptResult = null)}
          ><X size={14} aria-hidden="true" /></button>
        </div>
        {#if out.stdout.trim()}
          <pre class="mono small script-pre">{out.stdout.trim()}</pre>
        {/if}
        {#if out.stderr.trim()}
          <pre class="mono small script-pre err">{out.stderr.trim()}</pre>
        {/if}
        {#if !out.stdout.trim() && !out.stderr.trim()}
          <p class="small muted" style="margin: 6px 0 0;">(no output)</p>
        {/if}
      </div>
    {/if}
    <Loadable
      loading={list.loading && !list.data}
      error={list.error}
      empty={(list.data ?? []).length === 0}
      emptyText="No blirp worktrees on this machine."
      onretry={() => list.load()}
    >
      <ul class="rows card" aria-label="Worktrees">
        {#each list.data ?? [] as w (w.path)}
          {@const s = w.session}
          <li class="row wrap">
            <div class="main">
              {#if s}
                <a class="ellipsis" href={href.sessions(s.id)}><strong>{sessionTitle(s)}</strong></a>
              {:else}
                <strong>No session</strong>
              {/if}
              <span class="mono small ellipsis" title={w.path}>{w.path}</span>
              <span class="small muted">
                <span class="badge" class:warn={w.state === 'changed' || w.state === 'unknown'}>{changes(w)}</span>
                {#if s}
                  {s.status}{#if s.branch} · <span class="mono">{s.branch}</span>{/if} · started {formatRelative(s.started_at)}
                {:else}
                  no session refers to it; blirp never removes it
                {/if}
              </span>
            </div>
            {#if s && app.control}
              <div class="row wrap actions">
                {#if w.recipe_trusted && w.run_scripts.length > 0 && w.state !== 'missing'}
                  {#each w.run_scripts as script (script)}
                    {@const key = `${s.id}:${script}`}
                    <button
                      type="button"
                      class="btn sm"
                      disabled={busy || runningKey !== null}
                      onclick={() => runScript(s, script)}
                    >
                      <Play size={13} aria-hidden="true" />{runningKey === key ? `Running ${script}…` : script}
                    </button>
                  {/each}
                {/if}
                {#if !isLive(s.status)}
                  <button type="button" class="btn sm" disabled={busy || runningKey !== null} onclick={() => archive(s, w)}
                    ><Archive size={14} aria-hidden="true" />Archive</button
                  >
                  <button type="button" class="btn sm danger" disabled={busy || runningKey !== null} onclick={() => remove(s, w)}
                    ><FolderX size={14} aria-hidden="true" />Remove…</button
                  >
                {/if}
              </div>
            {/if}
          </li>
        {/each}
      </ul>
    </Loadable>
  </div>
</div>

<style>
  .head {
    margin-bottom: 4px;
  }
  .sub {
    margin: 0 0 16px;
  }
  .rows {
    list-style: none;
    margin: 0;
    padding: 4px 16px;
  }
  .rows li {
    gap: 12px;
    padding: 12px 0;
    border-bottom: 1px solid var(--border);
  }
  .rows li:last-child {
    border-bottom: 0;
  }
  .main {
    display: grid;
    gap: 4px;
    flex: 1;
    min-width: 0;
  }
  .actions {
    gap: 6px;
  }
  .badge.warn {
    color: var(--warn);
    background: var(--waiting-bg);
  }
  .script-out {
    margin-bottom: 16px;
    padding: 12px 16px;
  }
  .script-out-head {
    gap: 8px;
    align-items: center;
  }
  .script-pre {
    margin: 8px 0 0;
    padding: 8px 10px;
    border-radius: 6px;
    background: var(--panel);
    max-height: 220px;
    overflow: auto;
    white-space: pre-wrap;
    word-break: break-word;
  }
  .script-pre.err {
    color: var(--warn);
  }
</style>
