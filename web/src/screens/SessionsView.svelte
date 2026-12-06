<script lang="ts">
  import { untrack } from 'svelte';
  import Menu from '@lucide/svelte/icons/menu';
  import X from '@lucide/svelte/icons/x';
  import { ApiError, api, errorMessage } from '../lib/api/client';
  import type { ProvidersOverview } from '../lib/api/types.gen';
  import { app } from '../lib/app.svelte';
  import { closePane, followRoute } from '../lib/panes';
  import { navigate } from '../lib/router.svelte';
  import { href } from '../lib/router';
  import { isHarnessSession, sessionTitle } from '../lib/status';
  import SessionSidebar from '../lib/components/SessionSidebar.svelte';
  import SessionToolbar from '../lib/components/SessionToolbar.svelte';
  import CompactionHint from '../lib/components/CompactionHint.svelte';
  import MemoryPanel from '../lib/components/MemoryPanel.svelte';
  import SessionPane from '../lib/components/SessionPane.svelte';
  import StatusChip from '../lib/components/StatusChip.svelte';
  import { forgetOpenSession, rememberOpenSession } from '../lib/machines';
  import { isMac } from '../lib/prefs';
  import { shortcutLabel } from '../lib/shortcuts';

  let { sessionId }: { sessionId: string | null } = $props();

  const session = $derived(sessionId ? app.sessionById.get(sessionId) : undefined);
  // Reopening the app (next day, after a restart) shows this session again (per browser).
  const openId = $derived(session?.id);
  $effect(() => {
    if (openId) rememberOpenSession(openId);
  });
  const project = $derived(session ? app.projectById.get(session.project_id) : undefined);

  // Two or more sessions tiled side by side; the routed one is the focused pane.
  // Compute effectivePanes synchronously so clicking another session in split view
  // never flashes single view or remounts surviving panes for one render cycle.
  let lastFocusedPane: string | null = null;
  const effectivePanes = $derived(
    sessionId !== null && app.panes.length >= 2
      ? app.panes.includes(sessionId)
        ? app.panes
        : followRoute(app.panes, lastFocusedPane, sessionId)
      : app.panes,
  );
  const split = $derived(sessionId !== null && effectivePanes.length >= 2 && effectivePanes.includes(sessionId));
  const isSingleHarness = $derived(!split && Boolean(session && isHarnessSession(session)));
  // A session opened while split (sidebar click) takes the focused pane's place.
  $effect(() => {
    const id = sessionId;
    const next = effectivePanes;
    untrack(() => {
      if (id && app.panes.length >= 2 && !app.panes.includes(id)) app.setPanes(next);
      if (id && next.includes(id)) lastFocusedPane = id;
    });
  });
  $effect(() => {
    const gone = app.panes.filter((id) => app.deletedSessions.has(id));
    if (gone.length) untrack(() => app.setPanes(gone.reduce(closePane, app.panes)));
  });

  // Share a single providers overview across all open split panes / harness sessions.
  let overview: ProvidersOverview | null = $state.raw(null);
  const needOverview = $derived(
    split ||
      Boolean(session && isHarnessSession(session)) ||
      effectivePanes.some((id) => {
        const ps = app.sessionById.get(id);
        return Boolean(ps && isHarnessSession(ps));
      }),
  );
  $effect(() => {
    if (!needOverview || overview !== null) return;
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

  // Restored or evicted panes can be outside the loaded list: read each on demand; 404 closes the pane.
  const loadingPanes = new Set<string>();
  $effect(() => {
    if (!app.sessionsLoaded) return;
    for (const id of effectivePanes) {
      if (id === sessionId || app.sessionById.has(id) || loadingPanes.has(id)) continue;
      loadingPanes.add(id);
      api.sessions
        .get(id)
        .then(
          ({ children_count, ...s }) => {
            void children_count;
            app.upsertSession(s);
          },
          (e: unknown) => {
            if (e instanceof ApiError && e.status === 404) app.setPanes(closePane(app.panes, id));
            else console.warn(`blirp: could not read session ${id}`, e);
          },
        )
        .finally(() => {
          loadingPanes.delete(id);
        });
    }
  });

  function focusPane(id: string): void {
    if (id !== sessionId) navigate(href.sessions(id), { replace: true });
  }
  function closeSplitPane(id: string): void {
    const before = app.panes;
    app.setPanes(closePane(before, id));
    if (id === sessionId) navigate(href.sessions(app.panes[0] ?? before.find((x) => x !== id) ?? null));
  }
  function closeCurrentSession(id: string): void {
    forgetOpenSession(id);
    navigate(href.sessions());
  }

  // The detail carries the subagent count (lists leave subagents out); it is re-read when the
  // status changes, since subagents are ingested while the parent works. Sessions older than
  // the sidebar window come from here too.
  let missing: string | null = $state(null);
  let childrenCount = $state(0);
  const status = $derived(session?.status);
  $effect(() => {
    const id = sessionId;
    void status;
    if (!id || !app.sessionsLoaded) return;
    untrack(() => {
      missing = null;
      api.sessions
        .get(id)
        .then(({ children_count, ...s }) => {
          if (id !== sessionId) return;
          childrenCount = children_count;
          if (!app.sessionById.has(id)) app.upsertSession(s);
        })
        .catch((e: unknown) => {
          if (id !== sessionId) return;
          if (app.sessionById.has(id)) console.warn(`blirp: could not read session ${id}`, e);
          else missing = errorMessage(e);
        });
    });
  });
  $effect(() => {
    void sessionId;
    childrenCount = 0;
  });
</script>

<div class="layout" class:with-memory={session && app.memoryPanel}>
  <aside class="sidebar" class:open={app.sidebarOpen} aria-label="Sessions">
    <SessionSidebar selectedId={sessionId} selectedChildren={childrenCount} />
  </aside>
  {#if app.sidebarOpen}
    <button type="button" class="scrim" aria-label="Close sessions list" onclick={() => (app.sidebarOpen = false)}></button>
  {/if}

  <section class="main" class:harness-canvas={isSingleHarness}>
    {#if !isSingleHarness}
      <div class="bar">
        <button type="button" class="icon-btn drawer-btn" aria-label="Show sessions list" onclick={() => (app.sidebarOpen = true)}>
          <Menu size={18} />
        </button>
        <nav class="crumbs ellipsis" aria-label="Breadcrumb">
          {#if project?.chats}
            <span>Chats</span>
          {:else if project}
            <a href={href.project(project.id)}>{project.name}</a>
          {:else}
            <span>All projects</span>
          {/if}
          <span class="sep" aria-hidden="true">/</span>
          <a href={href.sessions()} aria-current={session ? undefined : 'page'}>Sessions</a>
          {#if session}
            <span class="sep" aria-hidden="true">/</span>
            <span class="current ellipsis" aria-current="page">{sessionTitle(session)}</span>
          {/if}
        </nav>
        <span class="spacer"></span>
        {#if session}
          <SessionToolbar {session} />
          {#if !split}
            <button
              type="button"
              class="icon-btn sm"
              aria-label="Close session view"
              title="Close session view ({shortcutLabel('W', isMac)})"
              onclick={() => closeCurrentSession(session.id)}
            >
              <X size={15} />
            </button>
          {/if}
        {/if}
      </div>
      {#if session}
        {#key session.id}<CompactionHint {session} />{/key}
      {/if}
    {/if}

    <div class="frame" class:card={!isSingleHarness && !split} class:split class:harness-frame={isSingleHarness}>
      {#if split}
        <div class="split-strip" role="tablist" aria-label="Split panes ({effectivePanes.length} open)">
          <span class="faint small split-label">{effectivePanes.length} panes:</span>
          {#each effectivePanes as id (id)}
            {@const ps = app.sessionById.get(id)}
            <button
              type="button"
              role="tab"
              class="btn sm"
              class:primary={id === sessionId}
              aria-selected={id === sessionId}
              onclick={() => focusPane(id)}
            >
              <span class="ellipsis">{ps ? sessionTitle(ps) : 'Loading…'}</span>
            </button>
          {/each}
        </div>
        <div class="panes" style:--cols={effectivePanes.length === 4 ? 2 : effectivePanes.length}>
          {#each effectivePanes as id (id)}
            {@const ps = app.sessionById.get(id)}
            <section
              class="pane"
              class:focused={id === sessionId}
              aria-label={ps ? sessionTitle(ps) : 'Session'}
              onfocusin={() => focusPane(id)}
              onpointerdown={() => focusPane(id)}
            >
              <header>
                <span class="ptitle ellipsis">{ps ? sessionTitle(ps) : 'Loading…'}</span>
                {#if ps}
                  <span class="faint small ellipsis">{app.projectLabel(ps.project_id)}</span>
                  <span class="spacer"></span>
                  <StatusChip session={ps} />
                {:else}
                  <span class="spacer"></span>
                {/if}
                <button
                  type="button"
                  class="icon-btn sm"
                  aria-label="Close pane"
                  title="Close pane"
                  onpointerdown={(e) => e.stopPropagation()}
                  onclick={(e) => {
                    e.stopPropagation();
                    closeSplitPane(id);
                  }}><X size={14} /></button
                >
              </header>
              {#if ps}
                <SessionPane
                  session={ps}
                  autofocus={id === sessionId}
                  focused={id === sessionId}
                  inSplit={true}
                  sharedOverview={overview}
                />
              {:else}
                <div class="empty" role="status"><p class="muted">{id === sessionId && missing ? missing : 'Loading session…'}</p></div>
              {/if}
            </section>
          {/each}
        </div>
      {:else if session}
        <SessionPane
          {session}
          autofocus
          sharedOverview={overview}
          unifiedHeader={isSingleHarness
            ? {
                projectName: project?.chats ? 'Chats' : (project?.name ?? 'All projects'),
                projectHref: project && !project.chats ? href.project(project.id) : null,
                onopensidebar: () => (app.sidebarOpen = true),
                onclose: () => closeCurrentSession(session.id),
              }
            : undefined}
        />
      {:else if sessionId && missing}
        <div class="empty">
          <h2>Session unavailable</h2>
          <p class="muted">{missing}</p>
          <a class="btn" href={href.sessions()}>Back to sessions</a>
        </div>
      {:else if sessionId}
        <div class="empty" role="status"><p class="muted">Loading session…</p></div>
      {:else}
        <div class="empty">
          <h2>Pick a session</h2>
          <p class="muted">
            Choose a session on the left, or start a new one. Every new session starts with automatic project memory.
          </p>
          {#if app.control}<button type="button" class="btn primary" onclick={() => app.openNewSession()}>New session</button>{/if}
        </div>
      {/if}
    </div>
  </section>

  {#if session && app.memoryPanel}
    <button type="button" class="scrim memory-scrim" aria-label="Close memory panel" onclick={() => app.setMemoryPanel(false)}></button>
    <aside class="memory" aria-label="Memory">
      {#key session.id}<MemoryPanel {session} />{/key}
    </aside>
  {/if}
</div>

<style>
  .layout {
    position: relative;
    display: grid;
    grid-template-columns: 300px minmax(0, 1fr);
    height: 100%;
    overflow: hidden;
  }
  .layout.with-memory {
    grid-template-columns: 300px minmax(0, 1fr) 340px;
  }
  .sidebar {
    min-height: 0;
    border-right: 1px solid var(--border);
    background: var(--bg);
  }
  .main {
    display: flex;
    flex-direction: column;
    gap: 10px;
    min-width: 0;
    min-height: 0;
    padding: 12px 16px 16px;
  }
  .main.harness-canvas {
    padding: 0;
    gap: 0;
  }
  .bar {
    display: flex;
    align-items: center;
    gap: 12px;
    flex-wrap: wrap;
    min-height: 34px;
  }
  .crumbs {
    margin-bottom: 0;
    font-size: 13.5px;
  }
  .split-strip {
    display: none;
    align-items: center;
    gap: 6px;
    margin-bottom: 8px;
    overflow-x: auto;
    padding-bottom: 2px;
  }
  .split-strip .btn {
    max-width: 180px;
  }
  .split-label {
    white-space: nowrap;
  }
  .frame {
    flex: 1;
    min-height: 0;
    overflow: hidden;
    position: relative;
  }
  .frame.harness-frame {
    border: 0;
    border-radius: 0;
    background: var(--bg);
    box-shadow: none;
  }
  .frame.split {
    display: flex;
    flex-direction: column;
    background: none;
    border: 0;
    box-shadow: none;
    overflow: visible;
  }
  .panes {
    display: grid;
    grid-template-columns: repeat(var(--cols), minmax(0, 1fr));
    grid-auto-rows: minmax(0, 1fr);
    gap: 10px;
    flex: 1;
    min-height: 0;
  }
  .pane {
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
    border: 1px solid var(--border);
    border-radius: 10px;
    background: var(--panel);
    overflow: hidden;
  }
  .pane.focused {
    border-color: var(--accent);
    box-shadow: 0 0 0 2px var(--accent-soft);
  }
  .pane > header {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 4px 6px 4px 10px;
    border-bottom: 1px solid var(--border);
    min-width: 0;
    font-size: 12.5px;
  }
  .ptitle {
    font-weight: 600;
  }
  .pane > :global(.pane-body) {
    flex: 1;
  }
  .memory {
    min-height: 0;
    border-left: 1px solid var(--border);
    background: var(--panel);
  }
  .empty {
    display: grid;
    place-items: center;
    align-content: center;
    gap: 6px;
    height: 100%;
    padding: 24px;
    text-align: center;
  }
  .empty h2 {
    margin: 0;
    font-size: 17px;
  }
  .empty p {
    max-width: 420px;
    margin: 0 0 8px;
  }
  .drawer-btn,
  .scrim {
    display: none;
  }
  .scrim {
    position: absolute;
    inset: 0;
    background: var(--backdrop);
    border: 0;
    z-index: 25;
  }

  @media (max-width: 1100px) {
    .memory-scrim {
      display: block;
    }
    .layout.with-memory {
      grid-template-columns: 260px minmax(0, 1fr);
    }
    .memory {
      position: absolute;
      right: 0;
      top: 0;
      bottom: 0;
      width: min(360px, 92vw);
      z-index: 30;
      box-shadow: var(--shadow-lg);
    }
    .layout {
      grid-template-columns: 260px minmax(0, 1fr);
    }
  }

  @media (max-width: 800px) {
    .layout,
    .layout.with-memory {
      grid-template-columns: minmax(0, 1fr);
    }
    .drawer-btn {
      display: inline-grid;
    }
    .sidebar {
      position: absolute;
      top: 0;
      bottom: 0;
      left: 0;
      width: min(320px, 86vw);
      z-index: 40;
      transform: translateX(-100%);
      visibility: hidden; /* keeps the closed drawer out of the tab order */
      transition:
        transform 0.18s ease,
        visibility 0.18s;
      box-shadow: var(--shadow-lg);
    }
    .sidebar.open {
      transform: none;
      visibility: visible;
    }
    .scrim {
      display: block;
      z-index: 35;
    }
    .main {
      padding: 8px;
    }
    .main.harness-canvas {
      padding: 0;
    }
    .frame {
      border-radius: 8px;
    }
    .frame.harness-frame {
      border-radius: 0;
    }
    .split-strip {
      display: flex;
    }
    .panes {
      grid-template-columns: minmax(0, 1fr);
    }
    .pane:not(.focused) {
      display: none;
    }
  }
</style>
