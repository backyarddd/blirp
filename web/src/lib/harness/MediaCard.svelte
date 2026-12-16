<script lang="ts">
  import Film from '@lucide/svelte/icons/film';
  import Maximize2 from '@lucide/svelte/icons/maximize-2';
  import Music from '@lucide/svelte/icons/music';
  import Paperclip from '@lucide/svelte/icons/paperclip';
  import { baseName, fetchSessionMedia, mediaKindFromPath, type MediaKind } from './media';
  import type { LightboxItem } from './MediaLightbox.svelte';

  interface Props {
    sessionId: string;
    path: string;
    alt?: string;
    /** Hide completely if the referenced file does not exist on disk (used for agent text guesses). */
    hideIfMissing?: boolean;
    /** Bumped by parent when files may have changed on disk to trigger silent ETag revalidation. */
    refreshTick?: number;
    onopen?: (item: LightboxItem) => void;
  }

  let { sessionId, path, alt = '', hideIfMissing = false, refreshTick = 0, onopen }: Props = $props();

  const kind: MediaKind = $derived(mediaKindFromPath(path));
  const label = $derived(alt.trim() || baseName(path));
  const isMedia = $derived(kind === 'image' || kind === 'video' || kind === 'audio');

  let url: string | null = $state(null);
  let settled = $state(false);
  let lastKey = '';

  $effect(() => {
    const sid = sessionId;
    const p = path;
    const tick = refreshTick;
    void tick;
    if (!isMedia) {
      url = null;
      settled = true;
      lastKey = '';
      return;
    }
    const key = `${sid}::${p}`;
    let cancelled = false;
    if (key !== lastKey) {
      url = null;
      settled = false;
      lastKey = key;
    }
    fetchSessionMedia(sid, p).then((resolved) => {
      if (cancelled) return;
      if (resolved !== url) url = resolved;
      settled = true;
    });
    return () => {
      cancelled = true;
    };
  });

  async function openPreview(): Promise<void> {
    const sid = sessionId;
    const p = path;
    const fallback = url;
    const fresh = await fetchSessionMedia(sid, p);
    if (sid === sessionId && p === path) {
      if (fresh !== null && fresh !== url) url = fresh;
      const resolvedUrl = fresh ?? fallback;
      if (resolvedUrl) onopen?.({ url: resolvedUrl, path: p, alt: label, kind });
    }
  }
</script>

{#if isMedia && url}
  {#if kind === 'image'}
    <button
      type="button"
      class="img-card"
      title="Click to zoom: {path}"
      onclick={() => void openPreview()}
    >
      <img src={url} alt={label} loading="lazy" />
      <span class="img-cap mono ellipsis">{label}</span>
    </button>
  {:else if kind === 'video'}
    <div class="video-card">
      <!-- svelte-ignore a11y_media_has_caption -->
      <video src={url} controls preload="metadata" playsinline></video>
      <div class="video-foot">
        <Film size={12} class="faint" aria-hidden="true" />
        <span class="mono small ellipsis" title={path}>{label}</span>
        <span class="spacer"></span>
        {#if onopen}
          <button
            type="button"
            class="icon-btn sm"
            aria-label="Expand video {label}"
            title="Expand video"
            onclick={() => void openPreview()}
          >
            <Maximize2 size={12} />
          </button>
        {/if}
      </div>
    </div>
  {:else if kind === 'audio'}
    <div class="audio-card">
      <div class="row">
        <Music size={12} class="faint" aria-hidden="true" />
        <span class="mono small ellipsis" title={path}>{label}</span>
      </div>
      <audio src={url} controls preload="metadata"></audio>
    </div>
  {/if}
{:else if !hideIfMissing && settled}
  <span class="file-chip mono" title={path}>
    <Paperclip size={11} aria-hidden="true" />
    <span class="ellipsis">{label}</span>
  </span>
{/if}

<style>
  .img-card {
    display: flex;
    flex-direction: column;
    padding: 0;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    overflow: hidden;
    cursor: zoom-in;
    max-width: 260px;
    text-align: left;
    transition: border-color 0.12s ease, transform 0.12s ease;
  }
  .img-card:hover {
    border-color: var(--border-strong);
  }
  .img-card img {
    display: block;
    max-width: 260px;
    max-height: 170px;
    width: auto;
    height: auto;
    object-fit: cover;
    background: var(--panel);
  }
  .img-cap {
    padding: 4px 8px;
    font-size: 11px;
    color: var(--text-2);
    border-top: 1px solid var(--border);
    max-width: 100%;
  }
  .video-card {
    display: flex;
    flex-direction: column;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    overflow: hidden;
    max-width: 380px;
  }
  .video-card video {
    display: block;
    width: 100%;
    max-height: 240px;
    background: #000;
  }
  .video-foot {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 4px 8px;
    border-top: 1px solid var(--border);
  }
  .audio-card {
    display: grid;
    gap: 6px;
    padding: 8px 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    max-width: 340px;
  }
  .audio-card audio {
    width: 100%;
    height: 32px;
  }
  .file-chip {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    max-width: 240px;
    padding: 2px 8px;
    border-radius: var(--radius-xs);
    border: 1px solid var(--border);
    background: var(--panel);
    font-size: 11px;
    color: var(--text-2);
  }
</style>
