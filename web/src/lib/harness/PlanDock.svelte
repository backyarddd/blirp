<script lang="ts">
  import Check from '@lucide/svelte/icons/check';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import ListChecks from '@lucide/svelte/icons/list-checks';
  import X from '@lucide/svelte/icons/x';
  import { untrack } from 'svelte';
  import { resolveStickyPlan } from './plan';
  import type { HarnessStreamStore } from './stream.svelte';

  interface Props {
    stream: HarnessStreamStore;
    compact?: boolean;
  }

  let { stream, compact = false }: Props = $props();

  const plan = $derived(resolveStickyPlan(stream.board, stream.visibleItems));

  let userCollapsed: boolean | null = $state(null);
  let dismissedFingerprint: string | null = $state(null);
  let lastFingerprint: string | null = null;
  let prevAllDone = false;

  $effect(() => {
    const fp = plan?.fingerprint ?? null;
    const allDone = plan?.allDone ?? false;
    if (fp !== lastFingerprint) {
      lastFingerprint = fp;
      if (fp && untrack(() => dismissedFingerprint) !== null && dismissedFingerprint !== fp) {
        dismissedFingerprint = null;
      }
      if (!prevAllDone && allDone && untrack(() => userCollapsed) === null) {
        // Keep finished plans neat and collapsed until clicked.
        userCollapsed = true;
      } else if (prevAllDone && !allDone && untrack(() => userCollapsed) === true) {
        userCollapsed = false;
      }
      prevAllDone = allDone;
    }
  });

  const visible = $derived(plan !== null && dismissedFingerprint !== plan.fingerprint);
  const expanded = $derived(
    plan === null ? false : userCollapsed !== null ? !userCollapsed : !plan.allDone,
  );

  function toggleExpanded(): void {
    userCollapsed = expanded;
  }

  function dismiss(): void {
    if (plan) {
      dismissedFingerprint = plan.fingerprint;
    }
  }
</script>

{#if visible && plan}
  <section class="plan-dock" class:compact aria-label="Active plan checklist">
    <div class="plan-dock-inner">
      <div class="plan-box" class:all-done={plan.allDone}>
        <div class="plan-bar">
          <button
            type="button"
            class="plan-toggle"
            aria-expanded={expanded}
            onclick={toggleExpanded}
          >
            {#if expanded}
              <ChevronDown size={13} class="chev" aria-hidden="true" />
            {:else}
              <ChevronRight size={13} class="chev" aria-hidden="true" />
            {/if}
            <ListChecks size={13} class="plan-icon" aria-hidden="true" />
            <span class="plan-label">Plan</span>
            <span class="plan-badge mono num" class:done={plan.allDone}>
              {plan.done}/{plan.total}{#if plan.allDone} done{/if}
            </span>
            {#if !expanded && plan.activeItem && !plan.allDone}
              <span class="plan-preview ellipsis" title={plan.activeItem.title}>
                · {plan.activeItem.title}
              </span>
            {/if}
          </button>
          <button
            type="button"
            class="icon-btn sm plan-close"
            aria-label="Hide plan box"
            title="Hide until updated"
            onclick={dismiss}
          >
            <X size={12} aria-hidden="true" />
          </button>
        </div>

        <div class="plan-progress-track" aria-hidden="true">
          <div
            class="plan-progress-fill"
            class:done={plan.allDone}
            style:width="{plan.percent}%"
          ></div>
        </div>

        {#if expanded}
          <ol class="plan-list">
            {#each plan.items as item (item.id)}
              <li class="plan-item st-{item.status}">
                <span class="plan-glyph" aria-hidden="true">
                  {#if item.status === 'done'}
                    <Check size={11} strokeWidth={2.75} />
                  {:else if item.status === 'in_progress'}
                    <span class="pulse-dot"></span>
                  {:else if item.status === 'blocked'}
                    <span class="glyph-char mono">×</span>
                  {:else}
                    <span class="glyph-ring"></span>
                  {/if}
                </span>
                <span class="plan-text">{item.title}</span>
              </li>
            {/each}
          </ol>
        {/if}
      </div>
    </div>
  </section>
{/if}

<style>
  .plan-dock {
    flex: none;
    padding: 6px var(--harness-pad-right, 20px) 0 var(--harness-pad-left, 28px);
    background: var(--bg);
  }

  .plan-dock.compact {
    padding: 4px 10px 0;
  }

  .plan-dock-inner {
    width: 100%;
    max-width: var(--harness-content-max-w, 1120px);
    margin: var(--harness-content-margin, 0 auto 0 0);
  }

  .plan-box {
    border: 1px solid var(--border);
    border-radius: var(--radius-md, var(--radius));
    background: var(--panel);
    overflow: hidden;
    box-shadow: var(--shadow-sm, none);
  }

  .plan-box.all-done {
    border-color: color-mix(in srgb, var(--ok) 35%, var(--border));
  }

  .plan-bar {
    display: flex;
    align-items: center;
    gap: 4px;
    padding: 0 6px 0 0;
    min-height: 30px;
  }

  .plan-toggle {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 6px 8px;
    border: 0;
    background: transparent;
    color: var(--text);
    font: inherit;
    font-size: 12px;
    text-align: left;
    cursor: pointer;
  }

  .plan-toggle:hover {
    background: var(--panel-2);
  }

  .plan-toggle :global(.chev) {
    color: var(--text-3, var(--text-2));
    flex: none;
  }

  .plan-toggle :global(.plan-icon) {
    color: var(--focus);
    flex: none;
  }

  .plan-box.all-done .plan-toggle :global(.plan-icon) {
    color: var(--ok);
  }

  .plan-label {
    font-weight: 600;
    flex: none;
  }

  .plan-badge {
    font-size: 11px;
    padding: 1px 6px;
    border-radius: 999px;
    background: var(--panel-2);
    color: var(--text-2);
    border: 1px solid var(--border);
    flex: none;
  }

  .plan-badge.done {
    color: var(--ok);
    border-color: color-mix(in srgb, var(--ok) 40%, var(--border));
    background: color-mix(in srgb, var(--ok) 10%, var(--panel-2));
  }

  .plan-preview {
    color: var(--text-2);
    font-size: 11.5px;
    min-width: 0;
  }

  .plan-close {
    flex: none;
    color: var(--text-2);
  }

  .plan-progress-track {
    height: 2px;
    width: 100%;
    background: var(--hairline-soft, var(--border));
    overflow: hidden;
  }

  .plan-progress-fill {
    height: 100%;
    background: var(--focus);
    transition: width 180ms ease;
  }

  .plan-progress-fill.done {
    background: var(--ok);
  }

  .plan-list {
    list-style: none;
    margin: 0;
    padding: 6px 10px 8px;
    display: grid;
    gap: 4px;
    max-height: 185px;
    overflow-y: auto;
    border-top: 1px solid var(--hairline-soft, var(--border));
    background: color-mix(in srgb, var(--panel-2) 45%, var(--panel));
  }

  .plan-dock.compact .plan-list {
    max-height: 125px;
    padding: 4px 8px 6px;
  }

  .plan-item {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    font-size: 12px;
    line-height: 1.4;
    color: var(--text);
  }

  .plan-glyph {
    width: 14px;
    height: 16px;
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    margin-top: 1px;
  }

  .plan-item.st-done .plan-glyph {
    color: var(--ok);
  }

  .plan-item.st-done .plan-text {
    color: var(--text-2);
    text-decoration: line-through;
    opacity: 0.8;
  }

  .plan-item.st-in_progress .plan-text {
    font-weight: 500;
    color: var(--text);
  }

  .plan-item.st-blocked .plan-glyph,
  .plan-item.st-blocked .plan-text {
    color: var(--danger);
  }

  .plan-item.st-pending .plan-text {
    color: var(--text-2);
  }

  .pulse-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--focus);
    box-shadow: 0 0 0 2px color-mix(in srgb, var(--focus) 25%, transparent);
    animation: plan-pulse 1.5s ease-in-out infinite;
  }

  .glyph-ring {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    border: 1.5px solid var(--text-3, var(--text-2));
    opacity: 0.65;
  }

  .glyph-char {
    font-size: 12px;
    font-weight: 700;
    line-height: 1;
  }

  .plan-text {
    min-width: 0;
    word-break: break-word;
  }

  @keyframes plan-pulse {
    0%,
    100% {
      transform: scale(1);
      opacity: 1;
    }
    50% {
      transform: scale(0.82);
      opacity: 0.6;
    }
  }

  @media (max-width: 640px) {
    .plan-dock {
      padding: 4px 10px 0;
    }
  }
</style>
