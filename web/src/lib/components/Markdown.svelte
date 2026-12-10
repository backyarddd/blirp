<script lang="ts">
  import { untrack } from 'svelte';
  import { copyText } from '../manage';
  import { renderMarkdown } from '../markdown';

  const STREAM_THROTTLE_MS = 90;

  let {
    source,
    class: cls = '',
    streaming = false,
  }: { source: string; class?: string; streaming?: boolean } = $props();

  let throttledSource = $state(untrack(() => source));
  let lastRenderAt = 0;

  $effect(() => {
    const next = source;
    if (!streaming) {
      throttledSource = next;
      lastRenderAt = 0;
      return;
    }
    const now = Date.now();
    const remaining = lastRenderAt === 0 ? 0 : STREAM_THROTTLE_MS - (now - lastRenderAt);
    if (remaining <= 0) {
      throttledSource = next;
      lastRenderAt = now;
      return;
    }
    const timer = setTimeout(() => {
      throttledSource = next;
      lastRenderAt = Date.now();
    }, remaining);
    return () => clearTimeout(timer);
  });

  const html = $derived(renderMarkdown(streaming ? throttledSource : source));
  let rootEl: HTMLDivElement | undefined = $state();

  $effect(() => {
    void html;
    if (!rootEl) return;
    const timers = new Set<ReturnType<typeof setTimeout>>();
    for (const block of rootEl.querySelectorAll<HTMLElement>('.code-block')) {
      const head = block.querySelector<HTMLElement>('.code-head');
      if (!head || head.querySelector('.code-copy')) continue;
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'code-copy';
      btn.setAttribute('aria-label', 'Copy code');
      btn.textContent = 'Copy';
      let timer: ReturnType<typeof setTimeout> | undefined;
      btn.addEventListener('click', () => {
        const text = block.querySelector('pre code')?.textContent ?? '';
        void copyText(text, 'Code');
        btn.textContent = 'Copied';
        btn.classList.add('copied');
        if (timer !== undefined) {
          clearTimeout(timer);
          timers.delete(timer);
        }
        timer = setTimeout(() => {
          btn.textContent = 'Copy';
          btn.classList.remove('copied');
          if (timer !== undefined) timers.delete(timer);
          timer = undefined;
        }, 1500);
        timers.add(timer);
      });
      head.appendChild(btn);
    }
    return () => {
      for (const t of timers) clearTimeout(t);
      timers.clear();
    };
  });
</script>

<!-- renderMarkdown sanitizes with DOMPurify -->
<div bind:this={rootEl} class="md {cls}">{@html html}</div>
