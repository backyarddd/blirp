<script lang="ts">
  import Brain from '@lucide/svelte/icons/brain';
  import Cpu from '@lucide/svelte/icons/cpu';
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import Info from '@lucide/svelte/icons/info';
  import Laptop from '@lucide/svelte/icons/laptop';
  import Palette from '@lucide/svelte/icons/palette';
  import Plug from '@lucide/svelte/icons/plug';
  import ShieldCheck from '@lucide/svelte/icons/shield-check';
  import SlidersHorizontal from '@lucide/svelte/icons/sliders-horizontal';
  import Terminal from '@lucide/svelte/icons/terminal';
  import Wrench from '@lucide/svelte/icons/wrench';
  import { api } from '../lib/api/client';
  import type { SettingsView } from '../lib/api/types.gen';
  import { Resource } from '../lib/resource.svelte';
  import { href, type SettingsSection } from '../lib/router';
  import Loadable from '../lib/components/Loadable.svelte';
  import { app } from '../lib/app.svelte';
  import General from './settings/General.svelte';
  import Providers from './settings/Providers.svelte';
  import RulesAndHooks from './settings/RulesAndHooks.svelte';
  import McpSettings from './settings/McpSettings.svelte';
  import Agents from './settings/Agents.svelte';
  import MemorySettings from './settings/MemorySettings.svelte';
  import Sync from './settings/Sync.svelte';
  import Appearance from './settings/Appearance.svelte';
  import Advanced from './settings/Advanced.svelte';
  import About from './settings/About.svelte';

  let { section }: { section: SettingsSection } = $props();

  type NavIcon = typeof Cpu;
  type NavItem = { id: SettingsSection; label: string; icon: NavIcon };
  type NavGroup = { title: string; items: NavItem[] };

  const NAV_GROUPS: NavGroup[] = [
    {
      title: 'Workspace',
      items: [
        { id: 'general', label: 'General & Behavior', icon: SlidersHorizontal },
        { id: 'providers', label: 'Providers & Models', icon: Cpu },
        { id: 'rules', label: 'Rules, Hooks & Presets', icon: ShieldCheck },
        { id: 'mcp', label: 'MCP Servers', icon: Plug },
        { id: 'agents', label: 'CLI Hooks & Terminal', icon: Terminal },
        { id: 'memory', label: 'Memory', icon: Brain },
      ],
    },
    {
      title: 'Network & Sync',
      items: [
        { id: 'sync', label: 'Machines & Sync', icon: Laptop },
      ],
    },
    {
      title: 'Preferences',
      items: [
        { id: 'appearance', label: 'Appearance', icon: Palette },
        { id: 'advanced', label: 'Advanced', icon: Wrench },
        { id: 'about', label: 'About', icon: Info },
      ],
    },
  ];

  const settings = new Resource(() => api.settings.get());
  $effect(() => {
    void settings.load();
  });

  const activeSection = $derived(section === 'portal' ? 'sync' : section);
  const needsSettings = $derived(
    section === 'general' ||
      section === 'providers' ||
      section === 'rules' ||
      section === 'mcp' ||
      section === 'agents' ||
      section === 'memory' ||
      section === 'portal' ||
      section === 'sync' ||
      section === 'advanced',
  );

  function saved(s: SettingsView): void {
    settings.data = s;
  }
</script>

<div class="page">
  <div class="page-inner layout">
    <nav class="nav" aria-label="Settings sections">
      <h1 class="page-title">Settings</h1>
      <ul class="nav-list">
        {#each NAV_GROUPS as group, gi (group.title)}
          <li class="nav-group-label" class:first={gi === 0} role="presentation">{group.title}</li>
          {#each group.items as s (s.id)}
            {@const Icon = s.icon}
            <li>
              <a href={href.settings(s.id)} aria-current={s.id === activeSection ? 'page' : undefined}>
                <Icon size={15} class="nav-icon" aria-hidden="true" />
                <span>{s.label}</span>
              </a>
            </li>
          {/each}
        {/each}
        <li class="nav-sep" role="presentation"></li>
        <li>
          <a href={href.worktrees()} class="ext-link">
            <GitBranch size={15} class="nav-icon" aria-hidden="true" />
            <span>Worktrees</span>
          </a>
        </li>
      </ul>
      <div class="nav-foot">
        <span class="version mono" data-testid="settings-version">blirp {app.health?.version ?? __APP_VERSION__}</span>
      </div>
    </nav>
    <div class="content">
      {#if needsSettings}
        <Loadable loading={settings.loading} error={settings.error} empty={!settings.data} onretry={() => settings.load()}>
          {#if settings.data}
            {#if section === 'general'}
              <General settings={settings.data} onsaved={saved} />
            {:else if section === 'providers'}
              <Providers settings={settings.data} onsaved={saved} />
            {:else if section === 'rules'}
              <RulesAndHooks settings={settings.data} onsaved={saved} />
            {:else if section === 'mcp'}
              <McpSettings settings={settings.data} onsaved={saved} />
            {:else if section === 'agents'}
              <Agents settings={settings.data} onsaved={saved} />
            {:else if section === 'memory'}
              <MemorySettings settings={settings.data} onsaved={saved} />
            {:else if section === 'advanced'}
              <Advanced settings={settings.data} onsaved={saved} />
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
    grid-template-columns: 224px minmax(0, 1fr);
    gap: 28px;
    align-items: start;
  }
  .nav {
    position: sticky;
    top: 16px;
    min-width: 0;
  }
  .nav-list {
    list-style: none;
    margin: 14px 0 0;
    padding: 0;
    display: grid;
    gap: 2px;
  }
  .nav-group-label {
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--text-3);
    padding: 12px 10px 4px;
    user-select: none;
  }
  .nav-group-label.first {
    padding-top: 2px;
  }
  .nav a {
    display: flex;
    align-items: center;
    gap: 8px;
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
  .nav a :global(.nav-icon) {
    flex: none;
    color: var(--text-3);
    transition: color 0.12s ease;
  }
  .nav a:hover {
    background: var(--panel);
    color: var(--text);
  }
  .nav a:hover :global(.nav-icon) {
    color: var(--text-2);
  }
  .nav a[aria-current='page'] {
    background: var(--panel);
    color: var(--text);
    font-weight: 600;
    border-color: var(--border);
    box-shadow: var(--shadow);
  }
  .nav a[aria-current='page'] :global(.nav-icon) {
    color: var(--text);
  }
  .nav-sep {
    height: 1px;
    margin: 8px 10px;
    background: var(--border);
  }
  .nav-foot {
    margin: 14px 10px 0;
  }
  .version {
    display: inline-flex;
    align-items: center;
    padding: 2px 8px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--panel-2);
    color: var(--text-3);
    font-size: 11px;
  }
  .content {
    display: grid;
    gap: 16px;
    max-width: 840px;
    min-width: 0;
  }
  @media (max-width: 760px) {
    .layout {
      grid-template-columns: minmax(0, 1fr);
      gap: 14px;
    }
    .nav {
      position: static;
    }
    .nav-list {
      display: flex;
      overflow-x: auto;
      margin-top: 8px;
      padding-bottom: 2px;
      gap: 6px;
      -webkit-overflow-scrolling: touch;
      scrollbar-width: none;
    }
    .nav-list::-webkit-scrollbar {
      display: none;
    }
    .nav-group-label,
    .nav-sep,
    .nav-foot {
      display: none;
    }
    .nav li {
      flex: none;
    }
    .nav a {
      white-space: nowrap;
      padding: 6px 10px;
      font-size: 13px;
      border-radius: 999px;
      border-color: var(--border);
      background: var(--panel);
    }
    .nav a[aria-current='page'] {
      background: var(--primary);
      border-color: var(--primary);
      color: var(--on-primary);
    }
    .nav a[aria-current='page'] :global(.nav-icon) {
      color: var(--on-primary);
    }
  }
</style>
