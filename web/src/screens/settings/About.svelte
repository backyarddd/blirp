<script lang="ts">
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import { api } from '../../lib/api/client';
  import { app } from '../../lib/app.svelte';
  import { dialogs } from '../../lib/dialogs.svelte';
  import { updates } from '../../lib/update.svelte';
  import { formatDateTime, formatRelative } from '../../lib/time';

  let stopping = $state(false);
  const update = $derived(updates.status);
  const last = $derived(update?.last_update ?? null);

  // Fresh when the page opens; the daemon answers from its cache.
  $effect(() => {
    void updates.refresh();
  });

  async function shutdown(): Promise<void> {
    const confirmed = await dialogs.confirm({
      title: 'Stop the blirp daemon?',
      body: 'Every running session on this machine ends, and this page disconnects.',
      confirm: 'Stop daemon',
      danger: true,
    });
    if (!confirmed) return;
    stopping = true;
    const ok = await app.act(() => api.shutdown().then(() => true));
    if (!ok) {
      stopping = false;
      return;
    }
    app.stopStream();
    app.auth = 'offline';
    app.bootError = 'The daemon was stopped. Start blirp again to reconnect.';
  }
</script>

<section class="card panel-pad">
  <h2 class="h">About blirp</h2>
  <p class="desc">
    Multi-model coding workspace with a native agent harness, terminal sessions, and automatic project memory. Free and open source.
  </p>

  <div class="facts-grid">
    <div class="fact-tile">
      <span class="fact-k">Daemon version</span>
      <span class="fact-v mono">{app.health?.version ?? 'unknown'}</span>
    </div>
    <div class="fact-tile">
      <span class="fact-k">UI version</span>
      <span class="fact-v mono">{__APP_VERSION__}</span>
    </div>
    <div class="fact-tile">
      <span class="fact-k">Machine</span>
      <span class="fact-v">{app.health ? `${app.health.machine.name} (${app.health.machine.os})` : 'unknown'}</span>
    </div>
    <div class="fact-tile">
      <span class="fact-k">Sync role</span>
      <span class="fact-v">{app.health?.role ?? 'unknown'}</span>
    </div>
  </div>

  <p class="hint m0">Run <code>blirp doctor</code> in a terminal to check integration health.</p>
</section>

<section class="card panel-pad" aria-live="polite" data-testid="about-updates">
  <div class="card-head">
    <div class="row wrap">
      <h2 class="h">Updates</h2>
      {#if update}
        {#if !update.enabled}
          <span class="badge">Off</span>
        {:else if update.available}
          <span class="badge accent">Update available</span>
        {:else if update.latest}
          <span class="badge ok">Up to date</span>
        {/if}
      {/if}
    </div>
    {#if app.admin && update?.enabled}
      <button type="button" class="btn sm" onclick={() => updates.check()} disabled={updates.checking}>
        <RefreshCw size={12} aria-hidden="true" />{updates.checking ? 'Checking…' : 'Check now'}
      </button>
    {/if}
  </div>

  <div class="update-body">
    {#if !update}
      <p class="hint m0">
        {updates.loadError ? `Could not ask the daemon about updates: ${updates.loadError}` : 'Checking for updates…'}
      </p>
    {:else if !update.enabled}
      <p class="hint m0">Update checks are off (<code>[update] check = false</code> in config.toml).</p>
    {:else}
      {#if update.available}
        <p class="m0">
          <strong>blirp {update.latest} is available</strong> (this machine runs {update.current}).
          {#if update.notes_url}<a href={update.notes_url} target="_blank" rel="noreferrer">Release notes</a>{/if}
        </p>
        {#if !app.local}
          <p class="hint m0">
            Updates are installed on {app.health?.machine.name ?? 'this machine'} itself: from its own desktop app or browser tab, or with
            <code>blirp update</code> in its terminal. This screen cannot update it.
          </p>
        {:else if update.self_update}
          <p class="hint m0">
            Update now stops the daemon (running sessions end; you can resume them), replaces blirp and the desktop app, and starts the
            daemon again, like <code>blirp update</code> in a terminal. If anything fails, the current version stays installed.
          </p>
          <div>
            <button
              type="button"
              class="btn primary"
              onclick={() => updates.updateNow()}
              disabled={updates.starting || updates.phase === 'updating'}
            >
              {updates.phase === 'updating' ? 'Updating…' : updates.starting ? 'Starting…' : `Update to ${update.latest}`}
            </button>
          </div>
        {:else}
          <p class="hint m0">
            This blirp was not installed by the install script (it came from an installer, a package manager or a source build), so it
            cannot update itself. Update it the way you installed it: for example <code>brew upgrade blirp</code>, your Linux package
            manager, or the installer from the
            {#if update.notes_url}<a href={update.notes_url} target="_blank" rel="noreferrer">release page</a>{:else}release page{/if}.
          </p>
        {/if}
      {:else if update.latest}
        <p class="hint m0">blirp {update.current} is up to date.</p>
      {:else}
        <p class="hint m0">Could not check for updates: {update.error ?? 'no answer'}. The daemon tries again within an hour.</p>
      {/if}

      {#if update.checked_at}
        <p class="hint m0" title={formatDateTime(update.checked_at)}>Checked {formatRelative(update.checked_at)}</p>
      {/if}
      {#if updates.loadError}
        <p class="hint m0">Could not ask the daemon: {updates.loadError}</p>
      {/if}
    {/if}

    {#if last && (last.installed || !last.ok)}
      <p class="hint m0" data-testid="last-update">
        Last update ({formatDateTime(last.finished_at)}):
        {#if last.installed && last.ok}
          {last.from} to {last.to}.
        {:else if last.installed}
          blirp {last.to} was installed, but the daemon did not start again: {last.error ?? 'unknown error'}
        {:else}
          updating{last.to ? ` to ${last.to}` : ''} failed, {last.from} stayed installed: {last.error ?? 'unknown error'}
        {/if}
      </p>
    {/if}
  </div>
</section>

{#if app.local}
  <section class="card panel-pad danger-card">
    <div class="daemon-row">
      <div class="daemon-copy">
        <h2 class="h">Daemon</h2>
        <p class="hint sub-gap">
          Keeps sessions and sync running in the background. Stopping it ends all running sessions on this machine.
        </p>
      </div>
      <button type="button" class="btn danger" onclick={shutdown} disabled={stopping}>
        {stopping ? 'Stopping…' : 'Stop daemon'}
      </button>
    </div>
  </section>
{/if}

<style>
  .card-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }
  .h {
    font-size: 15px;
    margin: 0;
  }
  .m0 {
    margin: 0;
  }
  .sub-gap {
    margin: 3px 0 0;
  }
  .desc {
    margin: 6px 0 0;
    color: var(--text-2);
    font-size: 13.5px;
  }
  .facts-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px;
    margin: 14px 0 12px;
  }
  .fact-tile {
    display: grid;
    gap: 3px;
    padding: 9px 11px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--panel-2);
    min-width: 0;
  }
  .fact-k {
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.03em;
    text-transform: uppercase;
    color: var(--text-3);
  }
  .fact-v {
    font-size: 13.5px;
    font-weight: 500;
    color: var(--text);
    overflow-wrap: anywhere;
  }
  .update-body {
    display: grid;
    gap: 8px;
    margin-top: 10px;
  }
  .badge.ok {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .danger-card {
    border-color: color-mix(in srgb, var(--danger) 35%, var(--border));
  }
  .daemon-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
    flex-wrap: wrap;
  }
  .daemon-copy {
    flex: 1 1 240px;
    min-width: 0;
  }
  @media (max-width: 600px) {
    .facts-grid {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
