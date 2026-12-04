<script lang="ts">
  import { copyText } from '../manage';
  import { renderMarkdown } from '../markdown';

  let { source, class: cls = '' }: { source: string; class?: string } = $props();
  const html = $derived(renderMarkdown(source));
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
