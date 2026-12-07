<script lang="ts">
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import Square from '@lucide/svelte/icons/square';
  import TerminalIcon from '@lucide/svelte/icons/terminal';
  import X from '@lucide/svelte/icons/x';
  import { SvelteSet } from 'svelte/reactivity';
  import type { BackgroundShellOrigin } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { stripAnsi } from './ansi';
  import {
    extractShellCommand,
    formatMinSec,
    type HarnessStreamStore,
  } from './stream.svelte';

  interface Props {
    stream: HarnessStreamStore;
    compact?: boolean;
    readonly?: boolean;
    hasAuxShell?: boolean;
    auxShellRunning?: boolean;
    onclose: () => void;
    ontoggleterminal?: () => void;
    onfocuscall?: (callId: string) => void;
  }

  let {
    stream,
    compact = false,
    readonly = false,
    hasAuxShell = false,
    auxShellRunning = false,
    onclose,
    ontoggleterminal,
    onfocuscall,
  }: Props = $props();

  let now = $state(Date.now());
  const expanded = new SvelteSet<string>();

  const hasAnyRunning = $derived(
    stream.runningBackgroundShellsCount > 0 || stream.activeShellTools.length > 0,
  );

  $effect(() => {
    if (!hasAnyRunning) return;
    now = Date.now();
    const id = setInterval(() => {
      now = Date.now();
    }, 1000);
    return () => clearInterval(id);
  });

  function originLabel(origin: BackgroundShellOrigin): string {
    switch (origin) {
      case 'claude':
        return 'Claude';
      case 'acp':
        return 'ACP';
      case 'codex':
        return 'Codex';
      case 'native':
        return 'Native';
      case 'terminal':
        return 'Terminal';
    }
  }

  function toggleExpanded(id: string): void {
    if (expanded.has(id)) expanded.delete(id);
    else expanded.add(id);
  }

  function onKeydown(e: KeyboardEvent): void {
    if (e.key === 'Escape') {
      e.preventDefault();
      onclose();
    }
  }

  const canControl = $derived(app.control && !readonly);
  const totalCount = $derived(
    stream.backgroundShells.length + stream.activeShellTools.length + (hasAuxShell ? 1 : 0),
  );
</script>

<svelte:window onkeydown={onKeydown} />

<div class="shells-popup card" class:compact role="dialog" aria-label="Session shells">
  <header class="sp-head">
    <div class="sp-title-wrap">
      <TerminalIcon size={13} aria-hidden="true" />
      <strong>Shells</strong>
      <span class="sp-cnt mono num">{totalCount}</span>
      {#if hasAnyRunning}
        <span class="sp-live-badge mono">
          <span class="sp-dot pulse" aria-hidden="true"></span>
          {stream.runningBackgroundShellsCount + stream.activeShellTools.length} running
        </span>
      {/if}
    </div>
    <div class="sp-head-actions">
      {#if ontoggleterminal}
        <button
          type="button"
          class="btn sm ghost"
          onclick={() => {
            onclose();
            ontoggleterminal();
          }}
        >
          <TerminalIcon size={11} aria-hidden="true" />
          <span>{hasAuxShell ? 'Toggle terminal' : 'Open shell'}</span>
        </button>
      {/if}
      <button type="button" class="icon-btn sm" aria-label="Close shells" onclick={onclose}>
        <X size={13} />
      </button>
    </div>
  </header>

  <div class="sp-body">
    {#if totalCount === 0}
      <p class="muted small sp-empty">
        No background or active shells in this session yet.
      </p>
    {:else}
      <ul class="sp-list">
        {#each stream.activeShellTools as tool (tool.callId)}
          {@const cmd = extractShellCommand(tool.inputPreview)}
          {@const open = expanded.has(`fg:${tool.callId}`)}
          <li class="sp-item running">
            <div class="sp-row">
              <button
                type="button"
                class="sp-expand"
                aria-expanded={open}
                onclick={() => toggleExpanded(`fg:${tool.callId}`)}
              >
                {#if open}<ChevronDown size={12} />{:else}<ChevronRight size={12} />{/if}
                <span class="sp-dot pulse" aria-hidden="true"></span>
                <code class="sp-cmd mono ellipsis" title={cmd}>$ {cmd}</code>
              </button>
              <span class="sp-origin mono">live</span>
              <span class="sp-dur mono num">{formatMinSec(Math.max(0, now - tool.ts))}</span>
              {#if onfocuscall}
                <button
                  type="button"
                  class="btn sm ghost sp-act"
                  onclick={() => {
                    onclose();
                    onfocuscall(tool.callId);
                  }}
                >
                  Jump
                </button>
              {/if}
            </div>
            {#if open && tool.output}
              <pre class="sp-out mono">{stripAnsi(tool.output).slice(-4000)}</pre>
            {/if}
          </li>
        {/each}

        {#each stream.backgroundShells as sh (sh.id)}
          {@const isRunning = sh.status === 'running'}
          {@const open = expanded.has(sh.id)}
          {@const elapsed = Math.max(0, (isRunning ? now : (sh.ended_at ?? now)) - sh.started_at)}
          <li class="sp-item st-{sh.status}">
            <div class="sp-row">
              <button
                type="button"
                class="sp-expand"
                aria-expanded={open}
                onclick={() => toggleExpanded(sh.id)}
              >
                {#if open}<ChevronDown size={12} />{:else}<ChevronRight size={12} />{/if}
                {#if isRunning}
                  <span class="sp-dot pulse" aria-hidden="true"></span>
                {:else if sh.status === 'completed'}
                  <span class="sp-glyph done" aria-hidden="true">✓</span>
                {:else if sh.status === 'failed'}
                  <span class="sp-glyph fail" aria-hidden="true">×</span>
                {:else}
                  <span class="sp-glyph killed" aria-hidden="true">■</span>
                {/if}
                <span class="sp-label ellipsis">
                  {#if sh.description}
                    <span class="sp-desc">{sh.description}</span>
                    <code class="sp-cmd faint mono ellipsis" title={sh.command}>$ {sh.command}</code>
                  {:else}
                    <code class="sp-cmd mono ellipsis" title={sh.command}>$ {sh.command}</code>
                  {/if}
                </span>
              </button>
              <span class="sp-origin mono">{originLabel(sh.origin)}</span>
              {#if sh.exit_code !== undefined && sh.exit_code !== null}
                <span class="sp-exit mono num" class:fail={sh.exit_code !== 0}>exit {sh.exit_code}</span>
              {:else if !isRunning}
                <span class="sp-exit mono">{sh.status}</span>
              {/if}
              <span class="sp-dur mono num">{formatMinSec(elapsed)}</span>
              {#if sh.call_id && onfocuscall}
                <button
                  type="button"
                  class="btn sm ghost sp-act"
                  onclick={() => {
                    onclose();
                    onfocuscall(sh.call_id!);
                  }}
                >
                  Jump
                </button>
              {/if}
              {#if isRunning && sh.can_kill && canControl}
                <button
                  type="button"
                  class="btn sm ghost sp-act danger"
                  title="Stop background shell"
                  onclick={() => stream.killBackgroundShell(sh.id)}
                >
                  <Square size={10} fill="currentColor" aria-hidden="true" />
                  <span>Stop</span>
                </button>
              {:else if !isRunning && canControl}
                <button
                  type="button"
                  class="icon-btn sm"
                  title="Dismiss"
                  aria-label="Dismiss shell {sh.id}"
                  onclick={() => stream.dismissBackgroundShell(sh.id)}
                >
                  <X size={11} />
                </button>
              {/if}
            </div>
            {#if open}
              <div class="sp-detail">
                <div class="sp-meta mono faint">
                  <span>id: {sh.id}</span>
                  <span>status: {sh.status}</span>
                </div>
                {#if sh.output_tail}
                  <pre class="sp-out mono">{stripAnsi(sh.output_tail)}</pre>
                {:else}
                  <p class="faint small sp-no-out">No output captured yet.</p>
                {/if}
              </div>
            {/if}
          </li>
        {/each}

        {#if hasAuxShell}
          <li class="sp-item" class:running={auxShellRunning}>
            <div class="sp-row">
              <button
                type="button"
                class="sp-expand"
                onclick={() => {
                  onclose();
                  ontoggleterminal?.();
                }}
              >
                <TerminalIcon size={12} aria-hidden="true" />
                <span class="sp-dot" class:pulse={auxShellRunning} aria-hidden="true"></span>
                <span class="sp-desc">Interactive session terminal (/terminal)</span>
              </button>
              <span class="sp-origin mono">Terminal</span>
              {#if ontoggleterminal}
                <button
                  type="button"
                  class="btn sm ghost sp-act"
                  onclick={() => {
                    onclose();
                    ontoggleterminal();
                  }}
                >
                  Focus
                </button>
              {/if}
            </div>
          </li>
        {/if}
      </ul>
    {/if}
  </div>
</div>

<style>
  .shells-popup {
    position: absolute;
    left: 0;
    right: 0;
    bottom: calc(100% + 8px);
    z-index: 40;
    background: var(--panel);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-lg);
    max-height: 360px;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }
  .shells-popup.compact {
    max-height: 260px;
  }
  .sp-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 8px 12px;
    border-bottom: 1px solid var(--border);
    background: var(--panel-2);
    flex: none;
  }
  .sp-title-wrap {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 12.5px;
    color: var(--text);
  }
  .sp-cnt {
    font-size: 11px;
    color: var(--text-3);
  }
  .sp-live-badge {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-size: 11px;
    color: var(--working);
    background: var(--working-bg);
    padding: 1px 7px;
    border-radius: 999px;
  }
  .sp-head-actions {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .sp-body {
    overflow: auto;
    padding: 6px 8px;
    flex: 1;
    min-height: 0;
  }
  .sp-empty {
    margin: 12px 6px;
    text-align: center;
  }
  .sp-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .sp-item {
    border: 1px solid var(--hairline-soft);
    border-radius: var(--radius);
    background: var(--panel-2);
    overflow: hidden;
  }
  .sp-item.running,
  .sp-item.st-running {
    border-color: color-mix(in srgb, var(--working) 38%, var(--border));
  }
  .sp-item.st-failed {
    border-color: color-mix(in srgb, var(--danger) 35%, var(--border));
  }
  .sp-row {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 5px 8px;
    min-width: 0;
  }
  .sp-expand {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 6px;
    background: transparent;
    border: 0;
    padding: 0;
    color: var(--text);
    text-align: left;
    cursor: pointer;
    font-size: 12px;
  }
  .sp-label {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    flex: 1;
  }
  .sp-desc {
    font-weight: 500;
    color: var(--text);
    white-space: nowrap;
    flex-shrink: 0;
    max-width: 45%;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .sp-cmd {
    font-size: 11.5px;
    color: var(--text-2);
    min-width: 0;
    flex: 1;
  }
  .sp-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--working);
    flex: none;
  }
  .sp-dot.pulse {
    animation: sp-pulse 1.6s ease-in-out infinite;
  }
  @keyframes sp-pulse {
    0%, 100% { opacity: 1; }
    50% { opacity: 0.35; }
  }
  .sp-glyph {
    font-size: 11px;
    width: 11px;
    text-align: center;
    flex: none;
  }
  .sp-glyph.done { color: var(--completed); }
  .sp-glyph.fail { color: var(--danger); }
  .sp-glyph.killed { color: var(--text-3); font-size: 8px; }
  .sp-origin {
    font-size: 10.5px;
    color: var(--text-3);
    background: var(--panel-3);
    padding: 1px 5px;
    border-radius: var(--radius-sm);
    flex: none;
  }
  .sp-exit {
    font-size: 10.5px;
    color: var(--text-3);
    flex: none;
  }
  .sp-exit.fail {
    color: var(--danger);
  }
  .sp-dur {
    font-size: 11px;
    color: var(--text-3);
    flex: none;
  }
  .sp-act {
    height: 20px;
    padding: 0 6px;
    font-size: 11px;
    flex: none;
  }
  .sp-act.danger {
    color: var(--danger);
  }
  .sp-detail {
    border-top: 1px solid var(--hairline-soft);
    padding: 6px 8px 8px;
    background: var(--bg);
  }
  .sp-meta {
    display: flex;
    gap: 12px;
    font-size: 10.5px;
    margin-bottom: 5px;
  }
  .sp-out {
    margin: 0;
    padding: 6px 8px;
    border-radius: var(--radius-sm);
    background: var(--panel);
    border: 1px solid var(--hairline-soft);
    font-size: 11px;
    line-height: 1.4;
    max-height: 150px;
    overflow: auto;
    white-space: pre-wrap;
    word-break: break-word;
    color: var(--text-2);
  }
  .sp-no-out {
    margin: 0;
  }
</style>
