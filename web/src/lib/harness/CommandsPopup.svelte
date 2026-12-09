<script lang="ts">
  import BookOpen from '@lucide/svelte/icons/book-open';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Search from '@lucide/svelte/icons/search';
  import TerminalIcon from '@lucide/svelte/icons/terminal';
  import { api, errorMessage } from '../api/client';
  import type { CustomCommandItem, Session } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { commandNeedsArg, type SlashCommand } from './commands';

  interface Props {
    session: Session;
    customCommands: readonly CustomCommandItem[];
    compact?: boolean;
    onclose: () => void;
    onrun: (cmd: SlashCommand) => void;
    onrefresh?: () => Promise<void>;
  }

  let { session, customCommands, compact = false, onclose, onrun, onrefresh }: Props = $props();

  type FilterTab = 'all' | 'skills' | 'commands';

  let query = $state('');
  let filterTab: FilterTab = $state('all');
  let activeIndex = $state(0);
  let refreshing = $state(false);
  let localOverride: CustomCommandItem[] | null = $state.raw(null);
  let inputEl: HTMLInputElement | undefined = $state();

  const sessionId = $derived(session.id);

  $effect(() => {
    inputEl?.focus();
  });

  $effect(() => {
    void sessionId;
    void customCommands;
    localOverride = null;
  });

  function isSkill(item: CustomCommandItem): boolean {
    return item.source.toLowerCase().startsWith('skill:');
  }

  function toSlashCommand(item: CustomCommandItem): SlashCommand {
    const trimmed = item.name.trim();
    const normalized = trimmed.startsWith('/') ? trimmed : `/${trimmed}`;
    return {
      name: normalized,
      usage: item.prompt.includes('$ARGUMENTS') ? `${normalized} [args]` : normalized,
      desc: item.description || item.source,
      group: 'custom',
      source: item.source,
      prompt: item.prompt,
    };
  }

  const items: readonly CustomCommandItem[] = $derived(localOverride ?? customCommands);
  const skillCount = $derived(items.filter(isSkill).length);
  const commandCount = $derived(items.length - skillCount);

  const filtered: CustomCommandItem[] = $derived.by(() => {
    const q = query.trim().toLowerCase();
    return items.filter((item) => {
      if (filterTab === 'skills' && !isSkill(item)) return false;
      if (filterTab === 'commands' && isSkill(item)) return false;
      if (!q) return true;
      return (
        item.name.toLowerCase().includes(q) ||
        item.description.toLowerCase().includes(q) ||
        item.source.toLowerCase().includes(q)
      );
    });
  });

  $effect(() => {
    void query;
    void filterTab;
    activeIndex = 0;
  });

  async function refresh(): Promise<void> {
    if (refreshing) return;
    refreshing = true;
    try {
      if (onrefresh) {
        await onrefresh();
      } else {
        localOverride = await api.sessions.commands(session.id);
      }
    } catch (e) {
      app.toast(`Could not refresh skills & commands: ${errorMessage(e)}`);
    } finally {
      refreshing = false;
    }
  }

  function choose(item: CustomCommandItem): void {
    onclose();
    onrun(toSlashCommand(item));
  }

  function sourceScope(source: string): string {
    return source.replace(/^skill:/i, '') || 'project';
  }

  function onKeydown(e: KeyboardEvent): void {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onclose();
    } else if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (filtered.length > 0) activeIndex = (activeIndex + 1) % filtered.length;
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      if (filtered.length > 0) activeIndex = (activeIndex - 1 + filtered.length) % filtered.length;
    } else if (
      e.key === 'Enter' &&
      !(e.target instanceof HTMLButtonElement || e.target instanceof HTMLAnchorElement)
    ) {
      e.preventDefault();
      const target = filtered[activeIndex];
      if (target) choose(target);
    }
  }
</script>

<div class="picker-backdrop" role="presentation" onclick={onclose}></div>
<div
  class="picker card"
  class:compact
  role="dialog"
  aria-label="Skills and custom commands"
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
      placeholder="Filter skills & custom commands…"
      aria-label="Filter skills and custom commands"
      spellcheck="false"
    />
    <button
      type="button"
      class="hdr-btn"
      title="Rescan project and global skills/commands"
      disabled={refreshing}
      onclick={() => void refresh()}
    >
      <RefreshCw size={12} class={refreshing ? 'spin' : ''} aria-hidden="true" />
      <span>{refreshing ? 'Refreshing…' : 'Refresh'}</span>
    </button>
    <kbd>Esc</kbd>
  </div>

  <div class="filter-tabs" role="tablist" aria-label="Filter by type">
    <button
      type="button"
      role="tab"
      class="tab-pill"
      class:active={filterTab === 'all'}
      aria-selected={filterTab === 'all'}
      onclick={() => {
        filterTab = 'all';
        inputEl?.focus();
      }}
    >
      <span>All</span>
      <span class="cnt mono num">{items.length}</span>
    </button>
    <button
      type="button"
      role="tab"
      class="tab-pill"
      class:active={filterTab === 'skills'}
      aria-selected={filterTab === 'skills'}
      onclick={() => {
        filterTab = 'skills';
        inputEl?.focus();
      }}
    >
      <span>Skills</span>
      <span class="cnt mono num">{skillCount}</span>
    </button>
    <button
      type="button"
      role="tab"
      class="tab-pill"
      class:active={filterTab === 'commands'}
      aria-selected={filterTab === 'commands'}
      onclick={() => {
        filterTab = 'commands';
        inputEl?.focus();
      }}
    >
      <span>Commands</span>
      <span class="cnt mono num">{commandCount}</span>
    </button>
  </div>

  <div class="scroll" role="listbox" aria-label="Discovered skills and commands">
    {#if filtered.length === 0}
      <div class="empty">
        {#if items.length === 0}
          <p class="muted small m0">No custom commands or skills found for this session.</p>
          <div class="paths-hint faint small">
            <div>Add a skill at <code class="mono">.blirp/skills/&lt;name&gt;/SKILL.md</code></div>
            <div>Add a command at <code class="mono">.blirp/commands/&lt;name&gt;.md</code></div>
          </div>
        {:else}
          <p class="muted small m0">No matching skills or commands.</p>
        {/if}
      </div>
    {:else}
      {#each filtered as item, idx (`${item.source}:${item.name}`)}
        {@const cmd = toSlashCommand(item)}
        {@const skill = isSkill(item)}
        {@const needsArg = commandNeedsArg(cmd)}
        <button
          type="button"
          class="item"
          class:active={idx === activeIndex}
          role="option"
          aria-selected={idx === activeIndex}
          onmouseenter={() => (activeIndex = idx)}
          onclick={() => choose(item)}
        >
          <span class="ic" aria-hidden="true">
            {#if skill}<BookOpen size={13} />{:else}<TerminalIcon size={13} />{/if}
          </span>
          <span class="main">
            <span class="title-row">
              <span class="name mono ellipsis">{cmd.name}</span>
              <span class="pill mono">{skill ? 'skill' : 'command'}</span>
              <span class="pill mono">{sourceScope(item.source)}</span>
            </span>
            {#if item.description}
              <span class="desc faint small ellipsis">{item.description}</span>
            {/if}
          </span>
          <span class="act-hint mono faint">{needsArg ? 'Fill args' : 'Run'}</span>
        </button>
      {/each}
    {/if}
  </div>

  <footer class="foot">
    <span class="faint small mono num">
      {skillCount} {skillCount === 1 ? 'skill' : 'skills'} · {commandCount}
      {commandCount === 1 ? 'command' : 'commands'}
    </span>
    <span class="faint small">Click or press Enter to invoke</span>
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
    gap: 6px;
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
  .hdr-btn {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 24px;
    padding: 0 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
    cursor: pointer;
    white-space: nowrap;
  }
  .hdr-btn:hover:not(:disabled) {
    background: var(--selected);
    border-color: var(--border-strong);
    color: var(--text);
  }
  .hdr-btn:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
  .filter-tabs {
    display: flex;
    align-items: center;
    gap: 4px;
    padding: 6px 8px;
    border-bottom: 1px solid var(--border);
    flex: none;
  }
  .tab-pill {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 24px;
    padding: 0 9px;
    border: 1px solid var(--border);
    border-radius: 999px;
    background: transparent;
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
    cursor: pointer;
  }
  .tab-pill:hover {
    background: var(--panel-2);
    color: var(--text);
  }
  .tab-pill.active {
    background: var(--selected);
    border-color: var(--focus);
    color: var(--text);
    font-weight: 600;
  }
  .cnt {
    font-size: 10.5px;
    color: var(--text-3);
  }
  .scroll {
    flex: 1;
    overflow: auto;
    padding: 4px;
  }
  .empty {
    padding: 18px 12px;
    text-align: center;
    display: grid;
    gap: 8px;
  }
  .m0 {
    margin: 0;
  }
  .paths-hint {
    display: grid;
    gap: 4px;
  }
  .item {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 8px;
    border: 0;
    border-radius: var(--radius-sm);
    background: transparent;
    text-align: left;
    cursor: pointer;
    transition: background-color 0.08s ease;
  }
  .item.active,
  .item:hover {
    background: var(--selected);
  }
  .ic {
    width: 18px;
    display: inline-grid;
    place-items: center;
    color: var(--text-2);
    flex: none;
  }
  .main {
    flex: 1;
    min-width: 0;
    display: grid;
    gap: 2px;
  }
  .title-row {
    display: flex;
    align-items: center;
    gap: 5px;
    min-width: 0;
  }
  .name {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text);
  }
  .pill {
    font-size: 10px;
    padding: 0 5px;
    border-radius: 999px;
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
    flex: none;
  }
  .desc {
    font-size: 11.5px;
  }
  .act-hint {
    font-size: 11px;
    flex: none;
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
  :global(.spin) {
    animation: cmd-spin 0.9s linear infinite;
  }
  @keyframes cmd-spin {
    to {
      transform: rotate(360deg);
    }
  }
</style>
