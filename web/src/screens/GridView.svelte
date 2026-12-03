<script lang="ts">
  import { tick, untrack } from 'svelte';
  import Maximize from '@lucide/svelte/icons/maximize-2';
  import Ellipsis from '@lucide/svelte/icons/ellipsis';
  import GripVertical from '@lucide/svelte/icons/grip-vertical';
  import ShieldAlert from '@lucide/svelte/icons/shield-alert';
  import { SvelteMap } from 'svelte/reactivity';
  import type { Session } from '../lib/api/types.gen';
  import { sessionActions } from '../lib/actions';
  import { actionEnv, sessionOps } from '../lib/manage';
  import { contextmenu } from '../lib/contextmenu';
  import Menu from '../lib/components/Menu.svelte';
  import { app } from '../lib/app.svelte';
  import { href } from '../lib/router';
  import { agentLabel, isHarnessSession, isLive, sessionTitle } from '../lib/status';
  import StatusChip from '../lib/components/StatusChip.svelte';
  import Loadable from '../lib/components/Loadable.svelte';
  import Terminal from '../lib/terminal/Terminal.svelte';
  import MachineBadge from '../lib/components/MachineBadge.svelte';
  import { gridLayout, moveTile, orderTiles, readGridOrder, writeGridOrder } from '../lib/grid';
  import {
    HarnessStreamStore,
    engineBadgeLabel,
    formatCost,
    formatTokens,
    permissionLabel,
  } from '../lib/harness/stream.svelte';

  // Browsers cap live WebGL contexts (~16); beyond a handful of tiles use the DOM renderer.
  const WEBGL_TILE_LIMIT = 6;
  const TILE_MIN_WIDTH = 460;
  const GAP = 12;

  let saved = $state(readGridOrder());
  const liveForGrid = $derived(app.sessions.filter((s) => s.origin === 'blirp' && isLive(s.status)));
  const tiles = $derived(orderTiles(liveForGrid, saved));
  const ptyCount = $derived(tiles.filter((s) => !isHarnessSession(s)).length);
  let width = $state(0);
  // The page has GAP padding on both sides.
  const layout = $derived(gridLayout(tiles.length, Math.floor((width - GAP) / (TILE_MIN_WIDTH + GAP))));

  // Maintain live HarnessStreamStore instances for active native/runtime tiles in the grid.
  const harnessStores = new SvelteMap<string, HarnessStreamStore>();
  $effect(() => {
    const harnessTiles = tiles.filter(isHarnessSession);
    const activeIds = new Set(harnessTiles.map((s) => s.id));
    untrack(() => {
      for (const [id, st] of [...harnessStores.entries()]) {
        if (!activeIds.has(id)) {
          st.dispose();
          harnessStores.delete(id);
        }
      }
      for (const s of harnessTiles) {
        const existing = harnessStores.get(s.id);
        if (existing) {
          existing.updateSessionMeta(s);
        } else {
          const st = new HarnessStreamStore(s);
          harnessStores.set(s.id, st);
          st.connect();
        }
      }
    });
  });

  $effect(() => {
    return () => {
      for (const st of harnessStores.values()) st.dispose();
      harnessStores.clear();
    };
  });

  function ctxPercent(s: Session, st: HarnessStreamStore | undefined): number {
    const used = st ? st.contextUsed : s.context_used;
    const limit = st ? st.contextLimit : s.context_limit;
    if (limit <= 0) return 0;
    return Math.min(100, Math.round((used / limit) * 100));
  }

  let dragging = $state<string | null>(null);
  let over = $state<string | null>(null);
  const TILE_MIME = 'application/x-blirp-tile';

  function move(id: string, to: number): void {
    const ids = tiles.map((t) => t.id);
    const from = ids.indexOf(id);
    if (from < 0 || from === to) return;
    saved = moveTile(ids, from, to);
    writeGridOrder(saved);
  }

  function onDragStart(e: DragEvent, id: string): void {
    if (!e.dataTransfer) return;
    e.dataTransfer.setData(TILE_MIME, id);
    e.dataTransfer.effectAllowed = 'move';
    const tile = (e.currentTarget as HTMLElement).closest('.tile');
    if (tile) e.dataTransfer.setDragImage(tile, 24, 16);
    dragging = id;
  }

  function onDragOver(e: DragEvent, id: string): void {
    if (dragging === null || !e.dataTransfer?.types.includes(TILE_MIME)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = 'move';
    over = id;
  }

  function onDrop(e: DragEvent, index: number): void {
    if (dragging === null || !e.dataTransfer?.types.includes(TILE_MIME)) return;
    // Also keeps the browser from dropping the id as text into the terminal's input.
    e.preventDefault();
    move(dragging, index);
    dragging = over = null;
  }

  async function onGripKey(e: KeyboardEvent, id: string, index: number): Promise<void> {
    const perRow = layout.columns / layout.span;
    const steps: Record<string, number> = { ArrowLeft: -1, ArrowRight: 1, ArrowUp: -perRow, ArrowDown: perRow };
    const step = steps[e.key];
    if (step === undefined) return;
    e.preventDefault();
    move(id, Math.max(0, index + step));
    // Moving the focused tile's element drops its focus; give it back so the keys keep working.
    await tick();
    document.querySelector<HTMLElement>(`[data-grip="${CSS.escape(id)}"]`)?.focus();
  }
</script>

<div class="grid-page" bind:clientWidth={width}>
  <Loadable
    loading={!app.sessionsLoaded}
    error={app.sessionsError}
    empty={tiles.length === 0}
    emptyText="No live sessions right now. Sessions you start from blirp appear here while they run."
    onretry={() => app.refreshSessions()}
  >
    {#snippet emptyAction()}
      {#if app.control}<button type="button" class="btn primary" onclick={() => app.openNewSession()}>New session</button>{/if}
    {/snippet}
    <div class="grid" style:grid-template-columns="repeat({layout.columns}, minmax(0, 1fr))">
      {#each tiles as s, i (s.id)}
        {@const harness = isHarnessSession(s)}
        <section
          class="tile card"
          class:dragging={dragging === s.id}
          class:over={over === s.id && dragging !== s.id}
          aria-label={sessionTitle(s)}
          style:grid-column="span {i >= layout.lastFrom ? layout.lastSpan : layout.span}"
          ondragover={(e) => onDragOver(e, s.id)}
          ondrop={(e) => onDrop(e, i)}
        >
          <!-- The menu is on the header only: right-click in the terminal below belongs to xterm. -->
          <header
            use:contextmenu={{
              items: () => sessionActions(s, actionEnv(), sessionOps),
              label: sessionTitle(s),
              rename: app.control ? () => sessionOps.rename(s) : undefined,
            }}
          >
            <!-- A span, not a button: Firefox starts no drag from a <button>. -->
            <span
              role="button"
              tabindex="0"
              data-grip={s.id}
              class="grip icon-btn sm"
              draggable="true"
              aria-label="Move {sessionTitle(s)} (arrow keys)"
              title="Drag to move"
              ondragstart={(e) => onDragStart(e, s.id)}
              ondragend={() => (dragging = over = null)}
              onkeydown={(e) => void onGripKey(e, s.id, i)}><GripVertical size={14} /></span
            >
            <a class="name ellipsis" href={href.sessions(s.id)}>{sessionTitle(s)}</a>
            <span class="faint small ellipsis hide-sm">
              {app.projectLabel(s.project_id)} · {harness ? (s.model_id ?? agentLabel(s.agent)) : agentLabel(s.agent)}
            </span>
            <span class="spacer"></span>
            <MachineBadge machineId={s.machine_id} />
            <StatusChip session={s} />
            <Menu items={sessionActions(s, actionEnv(), sessionOps)} label="Actions for {sessionTitle(s)}" title="More actions" triggerClass="icon-btn sm" align="right"
              ><Ellipsis size={14} /></Menu
            >
            <a class="icon-btn sm" href={href.sessions(s.id)} aria-label="Open {sessionTitle(s)}" title="Open session"><Maximize size={14} /></a>
          </header>
          {#if harness}
            {@const st = harnessStores.get(s.id)}
            {@const pct = ctxPercent(s, st)}
            {@const used = st ? st.contextUsed : s.context_used}
            {@const limit = st ? st.contextLimit : s.context_limit}
            {@const cost = st ? st.costUsd : s.cost_usd}
            {@const model = st?.modelId || s.model_id || agentLabel(s.agent)}
            {@const effort = st?.effort ?? s.effort ?? 'medium'}
            {@const mode = st?.permissionMode ?? s.permission_mode ?? 'ask'}
            {@const pending = st?.pendingApprovals.length ?? 0}
            <a class="hcard" href={href.sessions(s.id)}>
              <div class="hmeta mono small">
                <span class="hbadge">{engineBadgeLabel(s)}</span>
                <span class="hmodel ellipsis">◆ {model}</span>
                <span class="faint">· {effort}</span>
                <span class="spacer"></span>
                <span class="num muted">{formatCost(cost)}</span>
              </div>

              <div class="hctx">
                <div class="hbar">
                  <div class="hfill" class:warn={pct >= 75} class:crit={pct >= 90} style:width="{pct}%"></div>
                </div>
                <span class="mono num small faint">
                  {pct}%{#if limit > 0} ({formatTokens(used)} / {formatTokens(limit)}){/if}
                </span>
              </div>

              {#if pending > 0}
                <div class="hap mono small">
                  <ShieldAlert size={13} aria-hidden="true" />
                  <span>{pending} pending {pending === 1 ? 'approval' : 'approvals'} — click to review</span>
                </div>
              {/if}

              <div class="hpreview mono">
                {#if st?.latestPreview}
                  {st.latestPreview}
                {:else}
                  <span class="faint">Waiting for next turn in {s.cwd}…</span>
                {/if}
              </div>

              <div class="hfoot mono small faint">
                <span class:bypass={mode === 'bypass'}>{permissionLabel(mode)}</span>
                <span class="spacer"></span>
                {#if (st?.changedFilesCount ?? 0) > 0}
                  <span>{st?.changedFilesCount} files changed</span>
                  <span>·</span>
                {/if}
                <span class="open-hint">Open stream →</span>
              </div>
            </a>
          {:else}
            <div class="term">
              <Terminal sessionId={s.id} label="Terminal: {sessionTitle(s)}" webgl={ptyCount <= WEBGL_TILE_LIMIT} compact />
            </div>
          {/if}
        </section>
      {/each}
    </div>
  </Loadable>
</div>

<style>
  .grid-page {
    height: 100%;
    overflow: auto;
    padding: 12px;
  }
  .grid {
    display: grid;
    grid-auto-rows: minmax(300px, 1fr);
    gap: 12px;
    min-height: 100%;
  }
  .tile {
    display: flex;
    flex-direction: column;
    min-height: 0;
    min-width: 0;
    overflow: hidden;
  }
  .tile:focus-within {
    border-color: var(--accent);
    box-shadow: 0 0 0 3px var(--accent-soft);
  }
  .tile.dragging {
    opacity: 0.5;
  }
  .tile.over {
    border-color: var(--accent);
    box-shadow: 0 0 0 3px var(--accent-soft);
  }
  .grip {
    cursor: grab;
    margin-right: -4px;
  }
  header {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 8px 6px 4px;
    border-bottom: 1px solid var(--border);
    min-width: 0;
  }
  .name {
    font-weight: 600;
    text-decoration: none;
    flex: 0 1 auto;
  }
  .term {
    flex: 1;
    min-height: 0;
  }

  /* Compact live harness tile */
  .hcard {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
    gap: 10px;
    padding: 12px 14px;
    text-decoration: none;
    background: var(--panel);
    transition: background-color 0.12s ease;
  }
  .hcard:hover {
    background: var(--panel-2);
  }
  .hmeta {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }
  .hbadge {
    padding: 1px 6px;
    border-radius: var(--radius-xs);
    background: var(--panel-3);
    color: var(--text-2);
    font-size: 10.5px;
    font-weight: 600;
    flex: none;
  }
  .hmodel {
    font-weight: 600;
    color: var(--text);
  }
  .hctx {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .hbar {
    flex: 1;
    height: 6px;
    border-radius: 999px;
    background: var(--panel-3);
    overflow: hidden;
  }
  .hfill {
    height: 100%;
    background: var(--focus);
    transition: width 0.2s ease;
  }
  .hfill.warn {
    background: var(--waiting);
  }
  .hfill.crit {
    background: var(--failed);
  }
  .hap {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 5px 8px;
    border-radius: var(--radius-xs);
    background: var(--waiting-bg);
    color: var(--waiting);
    font-weight: 600;
  }
  .hpreview {
    flex: 1;
    min-height: 0;
    padding: 10px 12px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 12px;
    line-height: 1.5;
    overflow: hidden;
    display: -webkit-box;
    line-clamp: 6;
    -webkit-line-clamp: 6;
    -webkit-box-orient: vertical;
    overflow-wrap: anywhere;
  }
  .hfoot {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .hfoot .bypass {
    color: var(--accent);
    font-weight: 600;
  }
  .open-hint {
    color: var(--link);
  }
  @media (max-width: 720px) {
    .hide-sm {
      display: none;
    }
  }
</style>
