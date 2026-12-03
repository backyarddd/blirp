<script lang="ts">
  import type { Snippet } from 'svelte';
  import X from '@lucide/svelte/icons/x';

  interface Props {
    open: boolean;
    title: string;
    wide?: boolean;
    onclose: () => void;
    children: Snippet;
    footer?: Snippet;
  }

  let { open, title, wide = false, onclose, children, footer }: Props = $props();
  let dialog: HTMLDialogElement | undefined = $state();
  let downOnBackdrop = false;
  const titleId = `modal-${Math.random().toString(36).slice(2)}`;

  // Native modal <dialog>: the rest of the page is inert (focus stays inside) and Esc closes.
  $effect(() => {
    const el = dialog;
    if (!el) return;
    if (open && !el.open) {
      el.showModal();
      // Land focus on the first explicit autofocus control, form field, or primary action — not Close X.
      queueMicrotask(() => {
        if (!el.open) return;
        const target =
          el.querySelector<HTMLElement>('[autofocus]') ??
          el.querySelector<HTMLElement>(
            '.body input:not([type="hidden"]):not(:disabled), .body textarea:not(:disabled), .body select:not(:disabled)',
          ) ??
          el.querySelector<HTMLElement>('.foot .btn.primary:not(:disabled), .foot .btn:not(:disabled)');
        target?.focus();
      });
    } else if (!open && el.open) {
      el.close();
    }
  });
</script>

<dialog
  bind:this={dialog}
  class="modal"
  class:wide
  aria-labelledby={titleId}
  onclose={() => {
    if (open) onclose();
  }}
  onpointerdown={(e) => {
    downOnBackdrop = e.target === dialog;
  }}
  onclick={(e) => {
    if (downOnBackdrop && e.target === dialog) onclose();
    downOnBackdrop = false;
  }}
>
  {#if open}
    <div class="head">
      <h2 id={titleId}>{title}</h2>
      <button type="button" class="icon-btn sm" aria-label="Close" onclick={onclose}><X size={16} /></button>
    </div>
    <div class="body">{@render children()}</div>
    {#if footer}<div class="foot">{@render footer()}</div>{/if}
  {/if}
</dialog>

<style>
  .wide {
    width: min(820px, calc(100vw - 24px));
  }
  .head {
    flex: none;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 14px 14px 12px 20px;
    border-bottom: 1px solid var(--border);
  }
  h2 {
    font-size: 15px;
    font-weight: 600;
    letter-spacing: -0.01em;
    margin: 0;
  }
  .body {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 16px 20px;
  }
  .foot {
    flex: none;
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    padding: 12px 20px;
    border-top: 1px solid var(--border);
    background: var(--panel-2);
  }
</style>
