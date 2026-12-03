<script lang="ts">
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import { api } from '../lib/api/client';
  import type { SettingsView } from '../lib/api/types.gen';
  import { Resource } from '../lib/resource.svelte';
  import { href, type SettingsSection } from '../lib/router';
  import Loadable from '../lib/components/Loadable.svelte';
  import { app } from '../lib/app.svelte';
  import Providers from './settings/Providers.svelte';
  import Agents from './settings/Agents.svelte';
  import MemorySettings from './settings/MemorySettings.svelte';
  import Sync from './settings/Sync.svelte';
  import Appearance from './settings/Appearance.svelte';
  import About from './settings/About.svelte';

  let { section }: { section: SettingsSection } = $props();

  const SECTIONS: { id: SettingsSection; label: string }[] = [
    { id: 'providers', label: 'Providers & Models' },
    { id: 'agents', label: 'Legacy CLIs & Hooks' },
    { id: 'memory', label: 'Memory' },
    { id: 'sync', label: 'Machines & Sync' },
    { id: 'appearance', label: 'Appearance' },
    { id: 'about', label: 'About' },
  ];

  const settings = new Resource(() => api.settings.get());
  $effect(() => {
    void settings.load();
  });

  const needsSettings = $derived(
    section === 'providers' || section === 'agents' || section === 'memory' || section === 'portal' || section === 'sync',
  );

  function saved(s: SettingsView): void {
    settings.data = s;
  }
</script>

<div class="page">
  <div class="page-inner layout">
    <nav class="nav" aria-label="Settings sections">
      <h1 class="page-title">Settings</h1>
      <ul>
        {#each SECTIONS as s (s.id)}
          <li>
            <a href={href.settings(s.id)} aria-current={s.id === (section === 'portal' ? 'sync' : section) ? 'page' : undefined}
              >{s.label}</a
            >
          </li>
        {/each}
        <li class="nav-sep" role="presentation"></li>
        <li>
          <a href={href.worktrees()} class="ext-link"><GitBranch size={14} aria-hidden="true" /><span>Worktrees</span></a>
        </li>
      </ul>
      <p class="version faint small" data-testid="settings-version">blirp {app.health?.version ?? __APP_VERSION__}</p>
    </nav>
    <div class="content">
      {#if needsSettings}
        <Loadable loading={settings.loading} error={settings.error} empty={!settings.data} onretry={() => settings.load()}>
          {#if settings.data}
            {#if section === 'providers'}
              <Providers settings={settings.data} onsaved={saved} />
            {:else if section === 'agents'}
              <Agents settings={settings.data} onsaved={saved} />
            {:else if section === 'memory'}
              <MemorySettings settings={settings.data} onsaved={saved} />
            {:else}
              <!-- The LAN portal lives on the sync page; /settings/portal still lands there. -->
              <Sync settings={settings.data} onsaved={saved} fromPortal={section === 'portal'} />
            {/if}
          {/if}
        </Loadable>
      {:else if section === 'appearance'}
        <Appearance />
      {:else}
        <About />
      {/if}
    </div>
  </div>
</div>

<style>
  .layout {
    display: grid;
    grid-template-columns: 210px minmax(0, 1fr);
    gap: 24px;
    align-items: start;
  }
  .nav ul {
    list-style: none;
    margin: 12px 0 0;
    padding: 0;
    display: grid;
    gap: 2px;
  }
  .nav a {
    display: flex;
    align-items: center;
    gap: 7px;
    padding: 7px 10px;
    border-radius: var(--radius-sm);
    border: 1px solid transparent;
    text-decoration: none;
    color: var(--text-2);
    font-size: 13.5px;
    font-weight: 500;
    transition:
      background-color 0.12s ease,
      color 0.12s ease,
      border-color 0.12s ease;
  }
  .nav a:hover {
    background: var(--panel);
    color: var(--text);
  }
  .nav a[aria-current='page'] {
    background: var(--panel);
    color: var(--text);
    font-weight: 600;
    border-color: var(--border);
  }
  .nav-sep {
    height: 1px;
    margin: 6px 10px;
    background: var(--border);
  }
  .version {
    margin: 12px 10px 0;
  }
  .content {
    display: grid;
    gap: 16px;
    min-width: 0;
  }
  @media (max-width: 760px) {
    .layout {
      grid-template-columns: minmax(0, 1fr);
      gap: 12px;
    }
    .nav ul {
      display: flex;
      overflow-x: auto;
      margin-top: 4px;
      gap: 4px;
    }
    .nav a {
      white-space: nowrap;
    }
    .nav-sep {
      display: none;
    }
    .version {
      display: none;
    }
  }
</style>
