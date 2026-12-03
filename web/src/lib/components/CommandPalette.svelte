<script lang="ts">
  import Search from '@lucide/svelte/icons/search';
  import X from '@lucide/svelte/icons/x';
  import { app } from '../app.svelte';
  import { nav, navigate } from '../router.svelte';
  import { href } from '../router';
  import { agentLabel, sessionStatusInfo, sessionTitle } from '../status';
  import { toggleTheme } from '../theme.svelte';
  import { isMac } from '../prefs';
  import { shortcutLabel } from '../shortcuts';
  import { projectActions, sessionActions } from '../actions';
  import { actionEnv, projectOps, sessionOps } from '../manage';
  import { actionsOf } from '../menu';
  import { projectKey, sessionArchived } from '../marks';

  interface Item {
    id: string;
    group: 'Actions' | 'This session' | 'This project' | 'Sessions' | 'Projects';
    label: string;
    hint: string;
    shortcut?: string;
    run: () => void;
  }

  let dialog: HTMLDialogElement | undefined = $state();
  let input: HTMLInputElement | undefined = $state();
  let query = $state('');
  let active = $state(0);

  $effect(() => {
    if (!dialog) return;
    if (app.paletteOpen && !dialog.open) {
      query = '';
      active = 0;
      dialog.showModal();
      input?.focus();
    } else if (!app.paletteOpen && dialog.open) {
      dialog.close();
    }
  });

  const go = (to: string) => () => navigate(to);

  function jumpToNextWaiting(): void {
    const waiting = app.sessions.filter((s) => s.status === 'waiting');
    if (waiting.length === 0) {
      app.toast('No sessions waiting for attention.', 'info');
      return;
    }
    const current = nav.route.name === 'sessions' ? nav.route.sessionId : null;
    const idx = current ? waiting.findIndex((s) => s.id === current) : -1;
    const next = waiting[(idx + 1) % waiting.length];
    if (next) navigate(href.sessions(next.id));
  }

  const items: Item[] = $derived.by(() => {
    const q = query.trim();
    const waitingCount = app.sessions.filter((s) => s.status === 'waiting').length;
    const actions: Item[] = [
      ...(app.control
        ? [
            {
              id: 'a:new',
              group: 'Actions' as const,
              label: 'New session',
              hint: '',
              shortcut: shortcutLabel('T', isMac),
              run: () => app.openNewSession(),
            },
          ]
        : []),
      {
        id: 'a:next-waiting',
        group: 'Actions',
        label: 'Jump to next waiting session',
        hint: waitingCount > 0 ? `${waitingCount} waiting` : 'none waiting',
        shortcut: 'Alt+N',
        run: jumpToNextWaiting,
      },
      ...(q
        ? [
            {
              id: 'a:search',
              group: 'Actions' as const,
              label: `Search transcripts & memory for "${q}"`,
              hint: '',
              run: go(href.search(q)),
            },
          ]
        : []),
      {
        id: 'a:grid',
        group: 'Actions',
        label: nav.route.name === 'grid' ? 'Leave grid view' : 'Grid view',
        hint: '',
        shortcut: shortcutLabel('G', isMac),
        run: go(nav.route.name === 'grid' ? href.sessions() : href.grid()),
      },
      { id: 'a:projects', group: 'Actions', label: 'Go to projects', hint: '', run: go(href.projects()) },
      { id: 'a:sessions', group: 'Actions', label: 'Go to sessions', hint: '', run: go(href.sessions()) },
      { id: 'a:searchpage', group: 'Actions', label: 'Open search', hint: '', run: go(href.search()) },
      { id: 'a:worktrees', group: 'Actions', label: 'Open Worktrees', hint: 'session git worktrees', run: go(href.worktrees()) },
      { id: 'a:providers', group: 'Actions', label: 'Open Providers & Models', hint: 'API keys & models', run: go(href.settings('providers')) },
      { id: 'a:trash', group: 'Actions', label: 'Open the Trash', hint: 'deleted projects', run: go(href.trash()) },
      {
        id: 'a:archived',
        group: 'Actions',
        label: app.showArchived ? 'Hide archived items' : 'Show archived items',
        hint: '',
        run: () => (app.showArchived = !app.showArchived),
      },
      { id: 'a:settings', group: 'Actions', label: 'Settings', hint: '', run: go(href.settings()) },
      { id: 'a:theme', group: 'Actions', label: 'Toggle light / dark theme', hint: '', run: toggleTheme },
    ];
    // What the menus of the session or project on screen offer.
    const r = nav.route;
    const current = r.name === 'sessions' && r.sessionId ? app.sessionById.get(r.sessionId) : undefined;
    const currentProject = r.name === 'project' ? app.projectById.get(r.projectId) : undefined;
    const here: Item[] = current
      ? actionsOf(sessionActions(current, actionEnv(), sessionOps))
          .filter((a) => !a.disabled)
          .map((a, i) => ({ id: `c:s${i}`, group: 'This session' as const, label: a.label, hint: sessionTitle(current), run: a.onselect }))
      : currentProject
        ? actionsOf(projectActions(currentProject, actionEnv(), projectOps))
            .filter((a) => !a.disabled)
            .map((a, i) => ({ id: `c:p${i}`, group: 'This project' as const, label: a.label, hint: currentProject.name, run: a.onselect }))
        : [];
    const shownSession = (x: (typeof app.topSessions)[number]): boolean =>
      app.showArchived || !sessionArchived(x, app.archived, app.projectById);
    const sessions: Item[] = app.topSessions.filter(shownSession).map((s) => ({
      id: `s:${s.id}`,
      group: 'Sessions',
      label: sessionTitle(s),
      hint: `${agentLabel(s.agent)} · ${app.projectLabel(s.project_id)} · ${sessionStatusInfo(s).label}`,
      run: go(href.sessions(s.id)),
    }));
    const projects: Item[] = app.realProjects
      .filter((p) => app.showArchived || !app.archived.has(projectKey(p)))
      .map((p) => ({
        id: `p:${p.id}`,
        group: 'Projects',
        label: p.name,
        hint: p.paths[0]?.path ?? '',
        run: go(href.project(p.id)),
      }));
    const terms = q.toLowerCase().split(/\s+/).filter(Boolean);
    const match = (it: Item): boolean => {
      const hay = `${it.label} ${it.hint}`.toLowerCase();
      return terms.every((t) => hay.includes(t));
    };
    const found = [...sessions.filter(match).slice(0, 30), ...projects.filter(match).slice(0, 20)];
    // With a query, jumping to a match is the common case; without one, actions lead.
    return q ? [...here.filter(match), ...found, ...actions.filter(match)] : [...here, ...actions, ...found];
  });

  $effect(() => {
    if (active >= items.length) active = Math.max(0, items.length - 1);
  });

  function run(it: Item | undefined): void {
    if (!it) return;
    app.paletteOpen = false;
    it.run();
  }

  function onKey(e: KeyboardEvent): void {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      const n = items.length;
      if (n) active = (active + (e.key === 'ArrowDown' ? 1 : -1) + n) % n;
      document.getElementById(`pal-${active}`)?.scrollIntoView({ block: 'nearest' });
    } else if (e.key === 'Enter') {
      e.preventDefault();
      run(items[active]);
    }
  }
</script>

<dialog
  bind:this={dialog}
  class="palette"
  aria-label="Command palette"
  onclose={() => (app.paletteOpen = false)}
  onpointerdown={(e) => {
    if (e.target === dialog) app.paletteOpen = false;
  }}
>
  <div class="search-bar">
    <Search size={16} class="search-icon" aria-hidden="true" />
    <input
      bind:this={input}
      bind:value={query}
      oninput={() => (active = 0)}
      onkeydown={onKey}
      class="q"
      type="text"
      placeholder="Jump to a session or project, or type a command…"
      role="combobox"
      aria-expanded="true"
      aria-controls="palette-list"
      aria-activedescendant={items.length ? `pal-${active}` : undefined}
      aria-autocomplete="list"
      autocomplete="off"
      spellcheck="false"
    />
    <button type="button" class="icon-btn sm" aria-label="Close command palette" onclick={() => (app.paletteOpen = false)}>
      <X size={15} />
    </button>
  </div>
  <ul id="palette-list" role="listbox" aria-label="Results">
    {#each items as it, i (it.id)}
      {#if i === 0 || items[i - 1]?.group !== it.group}
        <li class="group" role="presentation">{it.group}</li>
      {/if}
      <!-- Keyboard selection is handled on the combobox input (aria-activedescendant). -->
      <!-- svelte-ignore a11y_click_events_have_key_events -->
      <li
        id="pal-{i}"
        role="option"
        aria-selected={i === active}
        class:active={i === active}
        onclick={() => run(it)}
        onmousemove={() => (active = i)}
      >
        <span class="ellipsis">{it.label}</span>
        {#if it.shortcut}
          <kbd>{it.shortcut}</kbd>
        {:else if it.hint}
          <span class="hint ellipsis">{it.hint}</span>
        {/if}
      </li>
    {:else}
      <li class="none" role="presentation">No matches</li>
    {/each}
  </ul>
  <div class="foot" aria-hidden="true">
    <span><kbd>↑</kbd><kbd>↓</kbd> navigate</span>
    <span><kbd>↵</kbd> select</span>
    <span><kbd>Esc</kbd> close</span>
  </div>
</dialog>

<style>
  .palette {
    width: min(620px, calc(100vw - 24px));
    margin-top: 12vh;
    padding: 0;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    background: var(--panel);
    color: var(--text);
    box-shadow: var(--shadow-lg);
    overflow: hidden;
  }
  .palette::backdrop {
    background: var(--backdrop);
  }
  .search-bar {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 10px 12px 10px 14px;
    border-bottom: 1px solid var(--border);
    transition: border-color 0.12s ease;
  }
  .search-bar:focus-within {
    border-bottom-color: var(--focus);
  }
  .search-bar :global(.search-icon) {
    color: var(--text-3);
    flex: none;
  }
  .q {
    flex: 1;
    min-width: 0;
    border: 0;
    padding: 2px 0;
    font-size: 14.5px;
    background: transparent;
    outline: none;
  }
  ul {
    list-style: none;
    margin: 0;
    padding: 6px;
    max-height: min(400px, 56vh);
    overflow: auto;
  }
  .group {
    padding: 8px 10px 4px;
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--text-3);
  }
  [role='option'] {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 14px;
    padding: 7px 10px;
    border-radius: var(--radius-sm);
    cursor: pointer;
    font-size: 13.5px;
  }
  [role='option'].active {
    background: var(--selected);
    color: var(--text);
  }
  [role='option'] .hint {
    max-width: 50%;
    flex: none;
  }
  .none {
    padding: 18px;
    color: var(--text-3);
    text-align: center;
    font-size: 13px;
  }
  .foot {
    display: flex;
    align-items: center;
    gap: 14px;
    padding: 7px 14px;
    border-top: 1px solid var(--border);
    background: var(--panel-2);
    font-size: 11.5px;
    color: var(--text-3);
  }
  .foot span {
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }
</style>
