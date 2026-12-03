<script lang="ts">
  import Plus from '@lucide/svelte/icons/plus';
  import LayoutGrid from '@lucide/svelte/icons/layout-grid';
  import Settings from '@lucide/svelte/icons/settings';
  import Search from '@lucide/svelte/icons/search';
  import Coffee from '@lucide/svelte/icons/coffee';
  import logo from '../assets/logo.svg';
  import { app } from '../app.svelte';
  import { nav } from '../router.svelte';
  import { href } from '../router';
  import { isMac } from '../prefs';
  import { shortcutLabel } from '../shortcuts';
  import { updates } from '../update.svelte';
  import AttentionInbox from './AttentionInbox.svelte';

  const section = $derived(
    nav.route.name === 'projects' || nav.route.name === 'project' || nav.route.name === 'trash'
      ? 'projects'
      : nav.route.name === 'sessions'
        ? 'sessions'
        : null,
  );
  const inGrid = $derived(nav.route.name === 'grid');
  const inSearch = $derived(nav.route.name === 'search');
  const inSettings = $derived(nav.route.name === 'settings' || nav.route.name === 'worktrees');
  // The daemon's version (the UI's own before health is known).
  const versionLabel = $derived(`blirp ${app.health?.version ?? __APP_VERSION__}`);
  const updateAvailable = $derived(updates.status?.available === true);

  // Machines holding a sleep-prevention assertion while their sessions run (sessions.keep_awake).
  const awake = $derived(
    Object.entries(app.awake)
      .filter(([, on]) => on)
      .map(([id]) => app.machineName(id)),
  );

  const connLabel = $derived.by(() => {
    const where = app.health ? `${app.health.machine.name} (${app.health.role})` : 'daemon';
    if (app.conn === 'open') return `Live updates connected to ${where}`;
    if (app.conn === 'connecting') return `Connecting to ${where}…`;
    return `Connection to ${where} lost, reconnecting…`;
  });
</script>

<header class="topbar">
  <a class="logo" href={href.sessions()} aria-label="blirp home" title={versionLabel} data-testid="logo">
    <img src={logo} width="24" height="24" alt="" />
    <span>blirp</span>
  </a>

  <nav class="pills" aria-label="Main">
    <a class="pill" href={href.projects()} aria-current={section === 'projects' ? 'page' : undefined}>Projects</a>
    <a class="pill" href={href.sessions()} aria-current={section === 'sessions' ? 'page' : undefined}>Sessions</a>
  </nav>

  {#if app.control}
    <button
      type="button"
      class="btn primary sm new-btn"
      aria-label="New session"
      title="New session ({shortcutLabel('T', isMac)})"
      onclick={() => app.openNewSession()}
    >
      <Plus size={14} strokeWidth={2.5} aria-hidden="true" />
      <span class="new-label">New</span>
      <kbd class="hide-md">{shortcutLabel('T', isMac)}</kbd>
    </button>
  {/if}

  <span class="spacer"></span>

  <button
    type="button"
    class="palette-trigger"
    aria-label="Command palette"
    title="Command palette ({shortcutLabel('K', isMac)})"
    onclick={() => (app.paletteOpen = true)}
  >
    <Search size={14} aria-hidden="true" />
    <span class="palette-text hide-sm">Search or jump…</span>
    <kbd class="hide-sm">{shortcutLabel('K', isMac)}</kbd>
  </button>

  <a
    class="icon-btn"
    class:active={inSearch}
    href={href.search()}
    aria-label="Search"
    aria-current={inSearch ? 'page' : undefined}
    title="Search transcripts and memory"
  >
    <Search size={17} />
  </a>
  <a
    class="icon-btn"
    class:active={inGrid}
    href={inGrid ? href.sessions() : href.grid()}
    aria-label={inGrid ? 'Leave grid view' : 'Grid view'}
    aria-current={inGrid ? 'page' : undefined}
    title="Grid view ({shortcutLabel('G', isMac)})"
  >
    <LayoutGrid size={17} />
  </a>
  <AttentionInbox />
  {#if awake.length > 0}
    {@const text = `Keeping ${awake.join(' and ')} awake`}
    <span class="awake" role="status" aria-label={text} title="{text} while sessions run" data-testid="keep-awake">
      <Coffee size={13} aria-hidden="true" /><span class="hide-md" aria-hidden="true">{text}</span>
    </span>
  {/if}
  <span class="conn {app.conn}" role="img" aria-label={connLabel} title={connLabel}>
    <span class="dot" aria-hidden="true"></span>
    <span class="conn-text hide-md">{app.health?.machine.name ?? ''}</span>
  </span>
  <a
    class="icon-btn settings"
    class:active={inSettings}
    href={href.settings()}
    aria-label={updateAvailable ? `Settings (blirp ${updates.status?.latest} is available)` : 'Settings'}
    title={updateAvailable ? `Settings: blirp ${updates.status?.latest} is available` : 'Settings'}
    aria-current={inSettings ? 'page' : undefined}
    ><Settings size={17} />{#if updateAvailable}<span class="update-dot" aria-hidden="true" data-testid="update-dot"></span>{/if}</a
  >
</header>

<style>
  .topbar {
    height: var(--topbar-h);
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 0 14px;
    background: var(--panel);
    border-bottom: 1px solid var(--border);
  }
  .logo {
    display: flex;
    align-items: center;
    gap: 8px;
    text-decoration: none;
    font-weight: 700;
    font-size: 15.5px;
    letter-spacing: -0.025em;
    margin-right: 4px;
  }
  .new-btn {
    gap: 5px;
    padding: 0 9px;
  }
  .palette-trigger {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    height: 28px;
    padding: 0 8px 0 10px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--panel-2);
    color: var(--text-3);
    font-size: 12.5px;
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      color 0.12s ease,
      background-color 0.12s ease;
  }
  .palette-trigger:hover {
    border-color: var(--border-strong);
    color: var(--text-2);
    background: var(--panel-3);
  }
  .palette-text {
    padding-right: 8px;
  }
  .settings {
    position: relative;
  }
  .update-dot {
    position: absolute;
    top: 4px;
    right: 4px;
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--accent);
    box-shadow: 0 0 0 2px var(--panel);
  }
  .awake {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 24px;
    padding: 0 8px;
    border-radius: 999px;
    font-size: 11.5px;
    font-weight: 600;
    color: var(--accent);
    background: var(--accent-soft);
    white-space: nowrap;
  }
  .icon-btn.active,
  .icon-btn[aria-current='page'] {
    background: var(--panel-2);
    border-color: var(--border);
    color: var(--text);
  }
  .conn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 0 6px;
    height: 26px;
    border-radius: 999px;
    font-size: 12px;
    color: var(--text-2);
    max-width: 160px;
  }
  .conn-text {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex: none;
    background: var(--completed);
  }
  .conn.connecting .dot {
    background: var(--idle);
  }
  .conn.reconnecting .dot {
    background: var(--waiting);
    animation: pulse 1.2s ease-in-out infinite;
  }
  @media (max-width: 920px) {
    .hide-md {
      display: none;
    }
  }
  @media (max-width: 720px) {
    .topbar {
      gap: 4px;
      padding: 0 8px;
    }
    .logo span,
    .hide-sm {
      display: none;
    }
    .logo {
      margin-right: 0;
    }
    .palette-trigger {
      width: 28px;
      padding: 0;
      justify-content: center;
    }
    .pill {
      padding: 0 8px;
    }
    .new-label {
      display: none;
    }
    .new-btn {
      padding: 0 6px;
    }
  }
  @media (max-width: 480px) {
    .topbar {
      gap: 2px;
      padding: 0 6px;
    }
    .pill {
      padding: 0 6px;
      font-size: 12px;
    }
    .conn {
      padding: 0 2px;
    }
    .topbar :global(.icon-btn),
    .palette-trigger {
      width: 26px;
      height: 26px;
    }
  }
</style>
