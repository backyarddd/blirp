<script lang="ts">
  import FileCode from '@lucide/svelte/icons/file-code';
  import MessageSquare from '@lucide/svelte/icons/message-square';
  import RotateCcw from '@lucide/svelte/icons/rotate-ccw';
  import Search from '@lucide/svelte/icons/search';
  import Split from '@lucide/svelte/icons/split';
  import { api, errorMessage } from '../api/client';
  import type { Session } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { href } from '../router';
  import { navigate } from '../router.svelte';
  import { formatTime } from '../time';
  import type { HarnessStreamStore } from './stream.svelte';

  interface Props {
    session: Session;
    stream: HarnessStreamStore;
    compact?: boolean;
    onclose: () => void;
    onreverted?: (restoredPrompt?: string) => void;
  }

  let { session, stream, compact = false, onclose, onreverted }: Props = $props();

  interface TurnSummary {
    turnSeq: number;
    preview: string;
    diffCount: number;
    ts: number;
  }

  let query = $state('');
  let rewinding = $state(false);
  let busyKey: string | null = $state(null);
  let inputEl: HTMLInputElement | undefined = $state();

  $effect(() => {
    inputEl?.focus();
  });

  const turns: TurnSummary[] = $derived.by(() => {
    const bySeq = new Map<number, { preview: string; diffFiles: Set<string>; ts: number }>();
    for (const item of stream.visibleItems) {
      if (!('turnSeq' in item) || item.turnSeq < 0) continue;
      let entry = bySeq.get(item.turnSeq);
      if (!entry) {
        entry = { preview: '', diffFiles: new Set<string>(), ts: item.ts };
        bySeq.set(item.turnSeq, entry);
      }
      if (item.ts < entry.ts) entry.ts = item.ts;
      if (item.kind === 'user' && item.text.trim() && !entry.preview) {
        entry.preview = item.text.trim().replace(/\s+/g, ' ');
      }
      if (item.kind === 'file_diff') {
        entry.diffFiles.add(item.path);
      }
    }

    return [...bySeq.entries()]
      .sort((a, b) => b[0] - a[0])
      .map(([turnSeq, data]) => ({
        turnSeq,
        preview: data.preview || `Turn #${turnSeq}`,
        diffCount: data.diffFiles.size,
        ts: data.ts,
      }));
  });

  const filteredTurns: TurnSummary[] = $derived.by(() => {
    const q = query.trim().toLowerCase();
    if (!q) return turns;
    return turns.filter(
      (t) =>
        t.preview.toLowerCase().includes(q) ||
        String(t.turnSeq).includes(q) ||
        `#${t.turnSeq}`.includes(q),
    );
  });

  async function rewindTo(
    turnSeq: number,
    actionKey: string,
    opts: { restore_code: boolean; restore_chat: boolean; fork: boolean },
  ): Promise<void> {
    if (rewinding || !app.control || stream.readonly) return;
    rewinding = true;
    busyKey = `${turnSeq}:${actionKey}`;
    const rewoundPrompt = opts.restore_chat
      ? stream.visibleItems.find(
          (it): it is Extract<typeof it, { kind: 'user' }> =>
            it.kind === 'user' && it.turnSeq === turnSeq,
        )?.text
      : undefined;
    try {
      const res = await api.sessions.rewind(session.id, {
        target_turn_seq: turnSeq,
        restore_code: opts.restore_code,
        restore_chat: opts.restore_chat,
        fork: opts.fork,
      });
      if (res.forked_session) {
        app.upsertSession(res.forked_session);
        app.toast(`Forked session from turn #${turnSeq}`, 'info');
        onclose();
        navigate(href.sessions(res.forked_session.id));
      } else {
        const parts: string[] = [];
        if (res.restored_files.length > 0) {
          parts.push(
            `restored ${res.restored_files.length} ${res.restored_files.length === 1 ? 'file' : 'files'}`,
          );
        }
        if (res.removed_turns > 0) {
          parts.push(
            `removed ${res.removed_turns} ${res.removed_turns === 1 ? 'turn' : 'turns'}`,
          );
        }
        app.toast(
          parts.length > 0
            ? `Rewound to turn #${turnSeq} (${parts.join(' · ')})`
            : `Rewound to turn #${turnSeq}`,
          'info',
        );
        onreverted?.(rewoundPrompt);
        onclose();
      }
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not rewind: ${errorMessage(e)}`);
    } finally {
      rewinding = false;
      busyKey = null;
    }
  }

  function onKeydown(e: KeyboardEvent): void {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onclose();
    }
  }
</script>

<div class="picker-backdrop" role="presentation" onclick={onclose}></div>
<div
  class="picker card"
  class:compact
  role="dialog"
  aria-label="Rewind or fork from a turn"
  tabindex="-1"
  onkeydown={onKeydown}
>
  <div class="search-row">
    <Search size={14} class="faint" aria-hidden="true" />
    <input
      bind:this={inputEl}
      class="search-input"
      type="text"
      bind:value={query}
      placeholder="Filter turns by prompt or #number…"
      aria-label="Filter turns"
      spellcheck="false"
    />
    <kbd>Esc</kbd>
  </div>

  <div class="scroll">
    {#if filteredTurns.length === 0}
      <p class="empty muted small">
        {turns.length === 0 ? 'No turns to rewind yet.' : 'No turns match your filter.'}
      </p>
    {:else}
      <div class="turn-list">
        {#each filteredTurns as turn (turn.turnSeq)}
          <div class="turn-card">
            <div class="turn-head">
              <span class="seq-badge mono num">#{turn.turnSeq}</span>
              <span class="turn-preview ellipsis" title={turn.preview}>{turn.preview}</span>
              <span class="turn-meta mono num faint">
                {#if turn.diffCount > 0}
                  <span class="diff-pill">{turn.diffCount} {turn.diffCount === 1 ? 'file' : 'files'}</span>
                {/if}
                <span>{formatTime(turn.ts)}</span>
              </span>
            </div>
            <div class="turn-actions">
              <button
                type="button"
                class="act-btn"
                disabled={rewinding || !app.control || stream.readonly}
                onclick={() =>
                  void rewindTo(turn.turnSeq, 'both', {
                    restore_code: true,
                    restore_chat: true,
                    fork: false,
                  })}
              >
                <RotateCcw size={11} aria-hidden="true" />
                <span>{busyKey === `${turn.turnSeq}:both` ? 'Rewinding…' : 'Code + Chat'}</span>
              </button>
              <button
                type="button"
                class="act-btn"
                disabled={rewinding || !app.control || stream.readonly}
                onclick={() =>
                  void rewindTo(turn.turnSeq, 'code', {
                    restore_code: true,
                    restore_chat: false,
                    fork: false,
                  })}
              >
                <FileCode size={11} aria-hidden="true" />
                <span>{busyKey === `${turn.turnSeq}:code` ? 'Restoring…' : 'Code only'}</span>
              </button>
              <button
                type="button"
                class="act-btn"
                disabled={rewinding || !app.control || stream.readonly}
                onclick={() =>
                  void rewindTo(turn.turnSeq, 'chat', {
                    restore_code: false,
                    restore_chat: true,
                    fork: false,
                  })}
              >
                <MessageSquare size={11} aria-hidden="true" />
                <span>{busyKey === `${turn.turnSeq}:chat` ? 'Rewinding…' : 'Chat only'}</span>
              </button>
              <button
                type="button"
                class="act-btn"
                disabled={rewinding || !app.control || stream.readonly}
                onclick={() =>
                  void rewindTo(turn.turnSeq, 'fork', {
                    restore_code: false,
                    restore_chat: false,
                    fork: true,
                  })}
              >
                <Split size={11} aria-hidden="true" />
                <span>{busyKey === `${turn.turnSeq}:fork` ? 'Forking…' : 'Fork'}</span>
              </button>
            </div>
          </div>
        {/each}
      </div>
    {/if}
  </div>

  <footer class="foot">
    <span class="faint small mono num">
      {turns.length} {turns.length === 1 ? 'turn' : 'turns'}
    </span>
    <span class="faint small">Fork keeps this session untouched.</span>
  </footer>
</div>

<style>
  .picker-backdrop {
    position: fixed;
    inset: 0;
    z-index: 45;
  }
  .picker {
    position: absolute;
    left: 0;
    bottom: calc(100% + 6px);
    z-index: 46;
    width: min(560px, 100%);
    max-height: min(460px, 65vh);
    display: flex;
    flex-direction: column;
    background: var(--panel);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-lg);
    overflow: hidden;
  }
  .picker.compact {
    max-height: min(260px, 52vh);
  }
  .search-row {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 10px;
    border-bottom: 1px solid var(--border);
    flex: none;
  }
  .picker.compact .search-row {
    padding: 6px 8px;
  }
  .search-input {
    flex: 1;
    border: 0;
    background: transparent;
    font-size: 13px;
    outline: none;
    min-width: 0;
  }
  .scroll {
    flex: 1;
    overflow: auto;
    padding: 6px;
  }
  .empty {
    padding: 18px 12px;
    margin: 0;
    text-align: center;
  }
  .turn-list {
    display: grid;
    gap: 6px;
  }
  .turn-card {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel);
    padding: 7px 9px;
    display: grid;
    gap: 6px;
  }
  .turn-head {
    display: flex;
    align-items: center;
    gap: 7px;
    min-width: 0;
  }
  .seq-badge {
    font-size: 11px;
    font-weight: 600;
    padding: 1px 6px;
    border-radius: 999px;
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
    flex: none;
  }
  .turn-preview {
    flex: 1;
    font-size: 12.5px;
    font-weight: 500;
    color: var(--text);
  }
  .turn-meta {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: 11px;
    flex: none;
  }
  .diff-pill {
    font-size: 10.5px;
    padding: 1px 5px;
    border-radius: 999px;
    background: var(--working-bg);
    color: var(--working);
  }
  .turn-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
  }
  .act-btn {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 23px;
    padding: 0 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
    cursor: pointer;
    transition:
      background-color 0.08s ease,
      border-color 0.08s ease,
      color 0.08s ease;
  }
  .act-btn:hover:not(:disabled) {
    background: var(--selected);
    border-color: var(--border-strong);
    color: var(--text);
  }
  .act-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
  .foot {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 7px 10px;
    border-top: 1px solid var(--border);
    background: var(--panel-2);
    flex: none;
  }
</style>
