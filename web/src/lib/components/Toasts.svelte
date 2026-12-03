<script lang="ts">
  import X from '@lucide/svelte/icons/x';
  import { app } from '../app.svelte';

  let host: HTMLDivElement | undefined = $state();

  // Render toasts in the Top Layer via manual popover so they stay visible above open <dialog> modals.
  $effect(() => {
    const count = app.toasts.length;
    const latestId = app.toasts.at(-1)?.id;
    void latestId;
    const el = host;
    if (!el || typeof el.showPopover !== 'function') return;
    try {
      if (count > 0) {
        if (el.matches(':popover-open')) el.hidePopover();
        el.showPopover();
      } else if (el.matches(':popover-open')) {
        el.hidePopover();
      }
    } catch {
      // Fallback: fixed positioning still shows the container when Popover API is unavailable.
    }
  });
</script>

<div bind:this={host} class="toasts" popover="manual" aria-live="polite">
  {#each app.toasts as t (t.id)}
    <div class="toast {t.kind}" role={t.kind === 'error' ? 'alert' : 'status'}>
      <span class="dot" aria-hidden="true"></span>
      <span class="msg">{t.text}</span>
      {#if t.action}
        {@const action = t.action}
        <button
          type="button"
          class="btn sm"
          onclick={() => {
            app.dismissToast(t.id);
            action.run();
          }}>{action.label}</button
        >
      {/if}
      <button type="button" class="icon-btn sm" aria-label="Dismiss" onclick={() => app.dismissToast(t.id)}><X size={14} /></button>
    </div>
  {/each}
</div>

<style>
  .toasts {
    position: fixed;
    inset: auto 16px 16px auto;
    margin: 0;
    padding: 0;
    border: 0;
    background: transparent;
    color: var(--text);
    overflow: visible;
    display: grid;
    gap: 8px;
    z-index: 100;
    max-width: min(420px, calc(100vw - 32px));
    pointer-events: none;
  }
  .toasts:popover-open {
    display: grid;
  }
  .toast {
    pointer-events: auto;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 9px 8px 9px 12px;
    border-radius: var(--radius);
    background: var(--panel);
    border: 1px solid var(--border-strong);
    box-shadow: var(--shadow-lg);
    font-size: 13px;
  }
  .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex: none;
    background: var(--completed);
  }
  .toast.error .dot {
    background: var(--danger);
  }
  .toast.error {
    border-color: color-mix(in srgb, var(--danger) 45%, var(--border-strong));
  }
  .msg {
    flex: 1;
    overflow-wrap: anywhere;
  }
</style>
