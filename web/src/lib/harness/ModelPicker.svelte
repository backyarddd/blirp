<script lang="ts">
  import Check from '@lucide/svelte/icons/check';
  import KeyRound from '@lucide/svelte/icons/key-round';
  import Search from '@lucide/svelte/icons/search';
  import Settings from '@lucide/svelte/icons/settings';
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import type { ModelSpec, ProviderInfo, ProvidersOverview } from '../api/types.gen';
  import { href } from '../router';
  import { formatTokens, stripModelEffortSuffix } from './stream.svelte';

  interface Props {
    overview: ProvidersOverview | null;
    providerId: string;
    modelId: string;
    initialQuery?: string;
    compact?: boolean;
    onselect: (providerId: string, modelId: string) => void;
    onclose: () => void;
  }

  let {
    overview,
    providerId,
    modelId,
    initialQuery = '',
    compact = false,
    onselect,
    onclose,
  }: Props = $props();

  interface ModelRow {
    provider: ProviderInfo;
    model: ModelSpec;
    group: 'api' | 'subscription';
  }

  let query = $state('');
  let selectedProviderFilter = $state('all');
  let activeIndex = $state(0);
  let inputEl: HTMLInputElement | undefined = $state();

  $effect(() => {
    if (initialQuery) query = initialQuery;
  });

  $effect(() => {
    inputEl?.focus();
  });

  const normalizedModelId = $derived(stripModelEffortSuffix(modelId));

  const providerTabs: ProviderInfo[] = $derived.by(() =>
    [...(overview?.providers ?? [])]
      .filter((p) => p.models.length > 0)
      .sort((a, b) => Number(b.configured) - Number(a.configured)),
  );

  const activeProviderFilter = $derived(
    selectedProviderFilter === 'all' || providerTabs.some((p) => p.id === selectedProviderFilter)
      ? selectedProviderFilter
      : 'all',
  );

  const allRows: ModelRow[] = $derived.by(() => {
    const out: ModelRow[] = [];
    for (const p of providerTabs) {
      const group: 'api' | 'subscription' = p.kind === 'native_api' ? 'api' : 'subscription';
      for (const m of p.models) {
        out.push({ provider: p, model: m, group });
      }
    }
    return out;
  });

  const filtered: ModelRow[] = $derived.by(() => {
    const q = query.trim().toLowerCase();
    return allRows.filter((r) => {
      if (activeProviderFilter !== 'all' && r.provider.id !== activeProviderFilter) return false;
      if (!q) return true;
      return (
        r.model.display_name.toLowerCase().includes(q) ||
        r.model.model_id.toLowerCase().includes(q) ||
        r.provider.display_name.toLowerCase().includes(q) ||
        r.provider.id.toLowerCase().includes(q)
      );
    });
  });

  const apiRows = $derived(filtered.filter((r) => r.group === 'api'));
  const subRows = $derived(filtered.filter((r) => r.group === 'subscription'));
  const ordered = $derived([...apiRows, ...subRows]);

  $effect(() => {
    void query;
    void activeProviderFilter;
    activeIndex = 0;
  });

  function formatPrice(m: ModelSpec, p: ProviderInfo): string {
    if (p.kind !== 'native_api') return 'Subscription';
    const inp = m.pricing.input_per_million;
    const out = m.pricing.output_per_million;
    if (inp === 0 && out === 0) return 'Free / Local';
    const fmt = (v: number): string => (v >= 10 ? v.toFixed(0) : v >= 1 ? v.toFixed(2).replace(/\.00$/, '') : v.toFixed(2));
    return `$${fmt(inp)} / $${fmt(out)}`;
  }

  function authLabel(p: ProviderInfo): { text: string; ok: boolean } {
    if (!p.configured) return { text: p.kind === 'native_api' ? 'Key needed' : 'Not signed in', ok: false };
    switch (p.auth_source) {
      case 'oauth':
        return { text: 'OAuth', ok: true };
      case 'cli':
        return { text: 'CLI auth', ok: true };
      case 'env':
        return { text: 'Env', ok: true };
      case 'secret':
        return { text: 'Key', ok: true };
      default:
        return { text: 'Ready', ok: true };
    }
  }

  function choose(row: ModelRow): void {
    onselect(row.provider.id, row.model.model_id);
    onclose();
  }

  function onKeydown(e: KeyboardEvent): void {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onclose();
    } else if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (ordered.length > 0) activeIndex = (activeIndex + 1) % ordered.length;
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      if (ordered.length > 0) activeIndex = (activeIndex - 1 + ordered.length) % ordered.length;
    } else if (
      e.key === 'Enter' &&
      !(e.target instanceof HTMLButtonElement || e.target instanceof HTMLAnchorElement)
    ) {
      e.preventDefault();
      const target = ordered[activeIndex];
      if (target) choose(target);
    }
  }
</script>

<div class="picker-backdrop" role="presentation" onclick={onclose}></div>
<div class="picker card" class:compact role="dialog" aria-label="Select model" tabindex="-1" onkeydown={onKeydown}>
  <div class="search-row">
    <Search size={14} class="faint" aria-hidden="true" />
    <input
      bind:this={inputEl}
      class="search-input"
      type="text"
      bind:value={query}
      placeholder="Switch model or provider…"
      aria-label="Filter models"
      spellcheck="false"
    />
    <kbd>Esc</kbd>
  </div>

  {#if providerTabs.length > 0}
    <div class="provider-tabs" role="tablist" aria-label="Filter by harness or provider">
      <button
        type="button"
        role="tab"
        class="prov-pill"
        aria-selected={activeProviderFilter === 'all'}
        class:active={activeProviderFilter === 'all'}
        onclick={() => {
          selectedProviderFilter = 'all';
          inputEl?.focus();
        }}
      >
        All
      </button>
      {#each providerTabs as p (p.id)}
        <button
          type="button"
          role="tab"
          class="prov-pill"
          aria-selected={activeProviderFilter === p.id}
          class:active={activeProviderFilter === p.id}
          onclick={() => {
            selectedProviderFilter = p.id;
            inputEl?.focus();
          }}
        >
          {#if p.configured}
            <span class="ready-dot" aria-hidden="true"></span>
          {/if}
          <span>{p.display_name}</span>
        </button>
      {/each}
    </div>
  {/if}

  <div class="scroll" role="listbox" aria-label="Models">
    {#if ordered.length === 0}
      <p class="empty muted small">
        {overview ? 'No matching models.' : 'Loading model catalog…'}
      </p>
    {:else}
      {#if apiRows.length > 0}
        <div class="group-hdr">Direct APIs</div>
        {#each apiRows as row, idx (`${row.provider.id}:${row.model.model_id}`)}
          {@const selected =
            row.provider.id === providerId &&
            (row.model.model_id === modelId || row.model.model_id === normalizedModelId)}
          {@const auth = authLabel(row.provider)}
          <button
            type="button"
            class="item"
            class:active={activeIndex === idx}
            class:selected
            class:unconfigured={!row.provider.configured}
            role="option"
            aria-selected={selected}
            onmouseenter={() => (activeIndex = idx)}
            onclick={() => choose(row)}
          >
            <span class="chk" aria-hidden="true">
              {#if selected}<Check size={13} />{:else}<Sparkles size={11} class="faint" />{/if}
            </span>
            <span class="main">
              <span class="name ellipsis">{row.model.display_name}</span>
              <span class="sub mono faint ellipsis">{row.provider.display_name} · {row.model.model_id}</span>
            </span>
            <span class="meta">
              <span class="ctx mono num">{formatTokens(row.model.context_limit)}</span>
              <span class="price mono num faint">{formatPrice(row.model, row.provider)}</span>
              <span class="auth-pill" class:ok={auth.ok}>{auth.text}</span>
            </span>
          </button>
        {/each}
      {/if}

      {#if subRows.length > 0}
        <div class="group-hdr">Subscriptions (Headless Runtimes)</div>
        {#each subRows as row, sIdx (`${row.provider.id}:${row.model.model_id}`)}
          {@const idx = apiRows.length + sIdx}
          {@const selected =
            row.provider.id === providerId &&
            (row.model.model_id === modelId || row.model.model_id === normalizedModelId)}
          {@const auth = authLabel(row.provider)}
          <button
            type="button"
            class="item"
            class:active={activeIndex === idx}
            class:selected
            class:unconfigured={!row.provider.configured}
            role="option"
            aria-selected={selected}
            onmouseenter={() => (activeIndex = idx)}
            onclick={() => choose(row)}
          >
            <span class="chk" aria-hidden="true">
              {#if selected}<Check size={13} />{:else}<KeyRound size={11} class="faint" />{/if}
            </span>
            <span class="main">
              <span class="name ellipsis">{row.model.display_name}</span>
              <span class="sub mono faint ellipsis">{row.provider.display_name} · {row.model.model_id}</span>
            </span>
            <span class="meta">
              {#if row.model.context_limit > 0}
                <span class="ctx mono num">{formatTokens(row.model.context_limit)}</span>
              {/if}
              <span class="price mono faint">{formatPrice(row.model, row.provider)}</span>
              <span class="auth-pill" class:ok={auth.ok}>{auth.text}</span>
            </span>
          </button>
        {/each}
      {/if}
    {/if}
  </div>

  <footer class="foot">
    <span class="faint small">Switching mid-session preserves full context.</span>
    <a class="cfg-link small" href={href.settings('providers')} onclick={onclose}>
      <Settings size={12} aria-hidden="true" />Configure providers
    </a>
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
    width: min(520px, 100%);
    max-height: min(440px, 60vh);
    display: flex;
    flex-direction: column;
    background: var(--panel);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-lg);
    overflow: hidden;
  }
  .search-row {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 10px;
    border-bottom: 1px solid var(--border);
  }
  .picker.compact {
    max-height: min(260px, 50vh);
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
  .provider-tabs {
    display: flex;
    align-items: center;
    gap: 4px;
    padding: 6px 8px;
    border-bottom: 1px solid var(--border);
    overflow-x: auto;
    scrollbar-width: none;
    flex: none;
  }
  .provider-tabs::-webkit-scrollbar {
    display: none;
  }
  .prov-pill {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    flex: none;
    height: 24px;
    padding: 0 9px;
    border: 1px solid var(--border);
    border-radius: 999px;
    background: transparent;
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
    white-space: nowrap;
    cursor: pointer;
    transition:
      background-color 0.08s ease,
      border-color 0.08s ease,
      color 0.08s ease;
  }
  .prov-pill:hover {
    background: var(--panel-2);
    border-color: var(--border-strong);
    color: var(--text);
  }
  .prov-pill.active {
    background: var(--selected);
    border-color: var(--focus);
    color: var(--text);
    font-weight: 600;
  }
  .ready-dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: var(--completed);
    flex: none;
  }
  .scroll {
    flex: 1;
    overflow: auto;
    padding: 4px;
  }
  .empty {
    padding: 16px 12px;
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
  .item.selected {
    background: color-mix(in srgb, var(--focus) 10%, var(--selected));
  }
  .item.unconfigured {
    opacity: 0.72;
  }
  .chk {
    width: 16px;
    display: inline-grid;
    place-items: center;
    color: var(--focus);
    flex: none;
  }
  .main {
    flex: 1;
    min-width: 0;
    display: grid;
    gap: 1px;
  }
  .name {
    font-size: 13px;
    font-weight: 500;
    color: var(--text);
  }
  .sub {
    font-size: 11px;
  }
  .meta {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    flex: none;
  }
  .ctx {
    font-size: 11px;
    color: var(--text-2);
  }
  .price {
    font-size: 11px;
  }
  .auth-pill {
    font-size: 10.5px;
    font-weight: 600;
    padding: 1px 6px;
    border-radius: 999px;
    background: var(--waiting-bg);
    color: var(--waiting);
  }
  .auth-pill.ok {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .foot {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 7px 10px;
    border-top: 1px solid var(--border);
    background: var(--panel-2);
  }
  .cfg-link {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    color: var(--link);
    text-decoration: none;
    font-weight: 500;
  }
  .cfg-link:hover {
    text-decoration: underline;
  }
</style>
