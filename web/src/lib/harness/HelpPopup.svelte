<script lang="ts">
  import Search from '@lucide/svelte/icons/search';
  import type { SlashCommand, SlashCommandGroup } from './commands';

  interface Props {
    commands: readonly SlashCommand[];
    compact?: boolean;
    onclose: () => void;
    onrun: (cmd: SlashCommand) => void;
  }

  let { commands, compact = false, onclose, onrun }: Props = $props();

  interface ShortcutItem {
    keys: readonly string[];
    desc: string;
  }

  const GROUP_ORDER: readonly { id: SlashCommandGroup; label: string }[] = [
    { id: 'popups', label: 'Inspect & Popups' },
    { id: 'controls', label: 'Model & Controls' },
    { id: 'workflows', label: 'CLI Workflows' },
    { id: 'panels', label: 'Panels & Views' },
    { id: 'session', label: 'Session Actions' },
    { id: 'custom', label: 'Custom & Skills' },
  ];

  const SHORTCUTS: readonly ShortcutItem[] = [
    { keys: ['Ctrl', 'K'], desc: 'Open command palette' },
    { keys: ['Ctrl', 'M'], desc: 'Switch active model or provider' },
    { keys: ['Enter'], desc: 'Send prompt (or queue while working)' },
    { keys: ['Shift', 'Enter'], desc: 'Insert a newline' },
    { keys: ['/'], desc: 'Open slash command completions' },
    { keys: ['@'], desc: 'Mention files, symbols, or git refs' },
    { keys: ['Tab'], desc: 'Accept active completion' },
    { keys: ['Shift', 'Tab'], desc: 'Cycle permission mode' },
    { keys: ['Esc'], desc: 'Close popup or cancel active turn' },
    { keys: ['y', 'a', 'n'], desc: 'Allow once / always / deny pending approval' },
  ];

  let query = $state('');
  let activeIndex = $state(0);
  let inputEl: HTMLInputElement | undefined = $state();

  $effect(() => {
    inputEl?.focus();
  });

  const filteredCommands: SlashCommand[] = $derived.by(() => {
    const q = query.trim().toLowerCase();
    if (!q) return [...commands];
    return commands.filter(
      (c) =>
        c.name.toLowerCase().includes(q) ||
        c.usage.toLowerCase().includes(q) ||
        c.desc.toLowerCase().includes(q) ||
        (c.aliases?.some((a) => a.toLowerCase().includes(q)) ?? false),
    );
  });

  const grouped: { id: SlashCommandGroup; label: string; items: { cmd: SlashCommand; flatIndex: number }[] }[] =
    $derived.by(() => {
      const out: {
        id: SlashCommandGroup;
        label: string;
        items: { cmd: SlashCommand; flatIndex: number }[];
      }[] = [];
      let flat = 0;
      for (const g of GROUP_ORDER) {
        const matched = filteredCommands.filter((c) => c.group === g.id);
        if (matched.length === 0) continue;
        out.push({
          id: g.id,
          label: g.label,
          items: matched.map((cmd) => ({ cmd, flatIndex: flat++ })),
        });
      }
      return out;
    });

  const orderedCommands: SlashCommand[] = $derived(
    grouped.flatMap((g) => g.items.map((x) => x.cmd)),
  );

  const filteredShortcuts: ShortcutItem[] = $derived.by(() => {
    const q = query.trim().toLowerCase();
    if (!q) return [...SHORTCUTS];
    return SHORTCUTS.filter(
      (s) =>
        s.desc.toLowerCase().includes(q) ||
        s.keys.some((k) => k.toLowerCase().includes(q)),
    );
  });

  $effect(() => {
    void query;
    activeIndex = 0;
  });

  function choose(cmd: SlashCommand): void {
    onclose();
    onrun(cmd);
  }

  function onKeydown(e: KeyboardEvent): void {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onclose();
    } else if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (orderedCommands.length > 0) activeIndex = (activeIndex + 1) % orderedCommands.length;
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      if (orderedCommands.length > 0)
        activeIndex = (activeIndex - 1 + orderedCommands.length) % orderedCommands.length;
    } else if (
      e.key === 'Enter' &&
      !(e.target instanceof HTMLButtonElement || e.target instanceof HTMLAnchorElement)
    ) {
      e.preventDefault();
      const target = orderedCommands[activeIndex];
      if (target) choose(target);
    }
  }
</script>

<div class="picker-backdrop" role="presentation" onclick={onclose}></div>
<div
  class="picker card"
  class:compact
  role="dialog"
  aria-label="Command palette and keyboard shortcuts"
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
      placeholder="Command palette: search slash commands and shortcuts…"
      aria-label="Command palette search"
      spellcheck="false"
    />
    <kbd>Ctrl+K</kbd>
    <kbd>Esc</kbd>
  </div>

  <div class="scroll">
    {#if grouped.length === 0 && filteredShortcuts.length === 0}
      <p class="empty muted small">No matching commands or shortcuts.</p>
    {:else}
      {#each grouped as grp (grp.id)}
        <div class="group-hdr">{grp.label}</div>
        <div role="listbox" aria-label={grp.label}>
          {#each grp.items as entry (entry.cmd.name)}
            {@const cmd = entry.cmd}
            <button
              type="button"
              class="item"
              class:active={entry.flatIndex === activeIndex}
              role="option"
              aria-selected={entry.flatIndex === activeIndex}
              onmouseenter={() => (activeIndex = entry.flatIndex)}
              onclick={() => choose(cmd)}
            >
              <span class="cmd-left">
                <span class="usage mono">{cmd.usage}</span>
                {#if cmd.aliases && cmd.aliases.length > 0}
                  <span class="aliases mono faint">{cmd.aliases.join(', ')}</span>
                {/if}
              </span>
              <span class="desc faint small ellipsis">{cmd.desc}</span>
            </button>
          {/each}
        </div>
      {/each}

      {#if filteredShortcuts.length > 0}
        <div class="group-hdr">Keyboard Shortcuts</div>
        <div class="shortcut-list">
          {#each filteredShortcuts as sc (sc.desc)}
            <div class="shortcut-row">
              <span class="keys">
                {#each sc.keys as k, i (k + i)}
                  {#if i > 0}<span class="faint tiny">+</span>{/if}
                  <kbd>{k}</kbd>
                {/each}
              </span>
              <span class="small muted">{sc.desc}</span>
            </div>
          {/each}
        </div>
      {/if}
    {/if}
  </div>

  <footer class="foot">
    <span class="faint small mono num">{commands.length} commands</span>
    <span class="faint small">Click any command or press Enter to run/fill</span>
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
    padding: 4px;
  }
  .empty {
    padding: 18px 12px;
    margin: 0;
    text-align: center;
  }
  .group-hdr {
    padding: 8px 8px 4px;
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--text-3);
  }
  .item {
    width: 100%;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 5px 8px;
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
  .cmd-left {
    display: inline-flex;
    align-items: baseline;
    gap: 6px;
    min-width: 0;
    flex: 0 1 auto;
  }
  .usage {
    font-size: 12px;
    font-weight: 600;
    color: var(--text);
    white-space: nowrap;
  }
  .aliases {
    font-size: 10.5px;
    white-space: nowrap;
  }
  .desc {
    flex: 1 1 0;
    text-align: right;
    font-size: 11.5px;
  }
  .shortcut-list {
    display: grid;
    gap: 2px;
    padding: 2px 6px 6px;
  }
  .shortcut-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 3px 4px;
  }
  .keys {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    flex: none;
  }
  .tiny {
    font-size: 10.5px;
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
