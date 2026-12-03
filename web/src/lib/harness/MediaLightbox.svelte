<script lang="ts">
  import Copy from '@lucide/svelte/icons/copy';
  import Download from '@lucide/svelte/icons/download';
  import Maximize2 from '@lucide/svelte/icons/maximize-2';
  import Minimize2 from '@lucide/svelte/icons/minimize-2';
  import X from '@lucide/svelte/icons/x';
  import { app } from '../app.svelte';
  import { baseName, type MediaKind } from './media';

  export interface LightboxItem {
    url: string;
    path: string;
    alt: string;
    kind: MediaKind;
  }

  interface Props {
    item: LightboxItem | null;
    onclose: () => void;
  }

  let { item, onclose }: Props = $props();
  let zoomed = $state(false);

  $effect(() => {
    void item;
    zoomed = false;
  });

  $effect(() => {
    if (!item) return;
    const onKey = (e: KeyboardEvent): void => {
      if (e.key === 'Escape') {
        e.preventDefault();
        onclose();
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  });

  async function copyPath(): Promise<void> {
    if (!item) return;
    try {
      await navigator.clipboard.writeText(item.path);
      app.toast('Path copied', 'info');
    } catch {
      app.toast('Could not copy path');
    }
  }
</script>

{#if item}
  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <div
    class="lb-backdrop"
    role="dialog"
    aria-modal="true"
    aria-label="Media preview: {item.alt}"
    tabindex="-1"
    onclick={(e) => {
      if (e.target === e.currentTarget) onclose();
    }}
    onkeydown={(e) => {
      if (e.key === 'Escape') onclose();
    }}
  >
    <header class="lb-bar">
      <div class="lb-title">
        <strong class="ellipsis">{baseName(item.path)}</strong>
        <span class="mono small faint ellipsis" title={item.path}>{item.path}</span>
      </div>
      <div class="lb-actions">
        {#if item.kind === 'image'}
          <button
            type="button"
            class="btn sm"
            onclick={() => (zoomed = !zoomed)}
            title={zoomed ? 'Fit to screen' : 'Actual size'}
          >
            {#if zoomed}<Minimize2 size={13} aria-hidden="true" />Fit{:else}<Maximize2 size={13} aria-hidden="true" />1:1{/if}
          </button>
        {/if}
        <button type="button" class="btn sm" onclick={() => void copyPath()}>
          <Copy size={13} aria-hidden="true" />Copy path
        </button>
        <a class="btn sm" href={item.url} download={baseName(item.path)}>
          <Download size={13} aria-hidden="true" />Download
        </a>
        <button type="button" class="icon-btn" aria-label="Close preview" onclick={onclose}>
          <X size={16} />
        </button>
      </div>
    </header>

    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="lb-stage"
      class:zoomed
      onclick={(e) => {
        if (e.target === e.currentTarget) onclose();
      }}
    >
      {#if item.kind === 'image'}
        <img
          src={item.url}
          alt={item.alt}
          class="lb-img"
          class:zoomed
          onclick={() => (zoomed = !zoomed)}
        />
      {:else if item.kind === 'video'}
        <!-- svelte-ignore a11y_media_has_caption -->
        <video src={item.url} class="lb-video" controls autoplay playsinline></video>
      {:else if item.kind === 'audio'}
        <audio src={item.url} controls autoplay></audio>
      {/if}
    </div>
  </div>
{/if}

<style>
  .lb-backdrop {
    position: fixed;
    inset: 0;
    z-index: 90;
    background: rgba(0, 0, 0, 0.86);
    backdrop-filter: blur(8px);
    display: flex;
    flex-direction: column;
  }
  .lb-bar {
    flex: none;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 10px 16px;
    background: rgba(12, 12, 14, 0.92);
    border-bottom: 1px solid rgba(255, 255, 255, 0.1);
    color: #ededed;
  }
  .lb-title {
    display: flex;
    align-items: baseline;
    gap: 10px;
    min-width: 0;
  }
  .lb-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex: none;
  }
  .lb-stage {
    flex: 1;
    min-height: 0;
    overflow: auto;
    display: grid;
    place-items: center;
    padding: 20px;
  }
  .lb-stage.zoomed {
    place-items: start center;
  }
  .lb-img {
    max-width: min(94vw, 1400px);
    max-height: calc(100vh - 96px);
    object-fit: contain;
    border-radius: var(--radius-sm);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.65);
    cursor: zoom-in;
  }
  .lb-img.zoomed {
    max-width: none;
    max-height: none;
    cursor: zoom-out;
  }
  .lb-video {
    max-width: min(92vw, 1280px);
    max-height: calc(100vh - 96px);
    border-radius: var(--radius-sm);
    background: #000;
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.65);
  }
</style>
