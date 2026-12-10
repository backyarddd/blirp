<script lang="ts">
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import Code2 from '@lucide/svelte/icons/code-2';
  import ExternalLink from '@lucide/svelte/icons/external-link';
  import FileDiffIcon from '@lucide/svelte/icons/file-diff';
  import Send from '@lucide/svelte/icons/send';
  import Square from '@lucide/svelte/icons/square';
  import { untrack } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import type { Session, SessionStatus } from '../api/types.gen';
  import { app } from '../app.svelte';
  import Markdown from '../components/Markdown.svelte';
  import { formatJsonHighlighted, highlightCode } from '../highlight';
  import { isLive } from '../status';
  import { acquireSecondClock, getSecondNow } from './clock.svelte';
  import {
    HarnessStreamStore,
    extractCodeExecDetails,
    formatMinSec,
    formatSubagentToolLine,
    formatTokens,
    isCodeExecTool,
    shortModelLabel,
    type SubagentEntry,
  } from './stream.svelte';

  interface Props {
    subagent: SubagentEntry;
    expanded: boolean;
    canControl: boolean;
    ontoggle: () => void;
    onopen?: (childSessionId: string) => void;
    oncancel?: (childSessionId: string) => void;
    onsendmessage?: (childSessionId: string, text: string) => boolean;
  }

  let {
    subagent,
    expanded,
    canControl,
    ontoggle,
    onopen,
    oncancel,
    onsendmessage,
  }: Props = $props();

  const subagentId = $derived(subagent.id);
  const knownSession = $derived(app.sessionById.get(subagentId) ?? null);
  let childStream = $state.raw<HarnessStreamStore | null>(null);
  const MINI_FEED_INITIAL_CAP = 60;

  let latchedEndedAt = $state<number | null>(null);
  let lastLatchedId = untrack(() => subagent.id);
  const fallbackNow = Date.now();
  let draft = $state('');
  let showAllItems = $state(false);
  let feedEl: HTMLDivElement | undefined = $state();
  const expandedTools = new SvelteSet<string>();

  const effectiveStatus: SessionStatus = $derived.by(() => {
    if (childStream?.hasSnapshot || childStream?.conn === 'exited') return childStream.status;
    if (!isLive(subagent.status)) return subagent.status;
    if (knownSession && !isLive(knownSession.status)) return knownSession.status;
    return knownSession?.status ?? subagent.status;
  });

  const running = $derived(
    effectiveStatus === 'working' || effectiveStatus === 'starting' || effectiveStatus === 'waiting',
  );
  const failed = $derived(!running && effectiveStatus === 'failed');
  const stopped = $derived(
    !running &&
      !failed &&
      Boolean(
        subagent.stoppedByUser ||
          knownSession?.stopped_by_user ||
          effectiveStatus === 'detached',
      ),
  );

  const now = $derived(running ? getSecondNow() : fallbackNow);

  $effect(() => {
    if (!running) return;
    return acquireSecondClock();
  });

  // Connect a live/historical mini-session stream whenever this bubble is expanded.
  $effect(() => {
    const sid = subagentId;
    const isOpen = expanded;
    if (!sid || !isOpen) {
      childStream = null;
      return;
    }
    const store = untrack(() => {
      const base: Session = knownSession ?? {
        id: sid,
        project_id: '',
        machine_id: '',
        agent: `subagent:${subagent.agentType || 'general'}`,
        agent_session_id: null,
        origin: 'blirp',
        cwd: '',
        title: subagent.description,
        status: subagent.status,
        branch: null,
        worktree: null,
        transcript_path: null,
        started_at: subagent.startedAt,
        ended_at: subagent.endedAt,
        last_activity_at: Date.now(),
        exit_code: null,
        summary: null,
        distilled_through_seq: -1,
        tokens_in: subagent.tokensUsed,
        tokens_out: 0,
        cost_usd: 0,
        parent_session_id: null,
        stopped_by_user: Boolean(subagent.stoppedByUser),
        title_updated_at: 0,
        project_updated_at: 0,
        compacted_at: null,
        context_near_full_at: null,
        engine_kind: 'native',
        provider_id: null,
        model_id: subagent.model ?? null,
        effort: null,
        permission_mode: null,
        context_used: 0,
        context_limit: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        agent_type: subagent.agentType,
        code_mode: false,
      };
      const s = new HarnessStreamStore(base);
      s.connect();
      return s;
    });
    childStream = store;
    return () => {
      store.dispose();
      if (childStream === store) childStream = null;
    };
  });

  $effect(() => {
    const sid = subagentId;
    if (sid !== lastLatchedId) {
      lastLatchedId = sid;
      latchedEndedAt = null;
      showAllItems = false;
    }
  });

  $effect(() => {
    if (!expanded) {
      showAllItems = false;
    }
  });

  $effect(() => {
    if (childStream && knownSession) {
      childStream.updateSessionMeta(knownSession);
    }
  });

  $effect(() => {
    const s = childStream;
    if (!s) return;
    const st = s.hasSnapshot || s.conn === 'exited' ? s.status : null;
    if (st && isLive(st)) {
      untrack(() => {
        if (latchedEndedAt !== null) {
          latchedEndedAt = null;
        }
      });
    } else if (st && !isLive(st)) {
      untrack(() => {
        if (latchedEndedAt === null) {
          latchedEndedAt = s.session.ended_at ?? s.session.last_activity_at ?? Date.now();
        }
      });
    }
  });

  // Auto-scroll mini-session feed while running and new items stream in.
  $effect(() => {
    const count = childStream?.items.length ?? 0;
    if (!expanded || !running || count === 0) return;
    requestAnimationFrame(() => {
      if (feedEl) {
        feedEl.scrollTop = feedEl.scrollHeight;
      }
    });
  });

  const displayTitle = $derived(
    subagent.description.trim() || knownSession?.title?.trim() || 'Subagent',
  );
  const roleLabel = $derived(
    subagent.agentType.trim() || knownSession?.agent_type?.trim() || 'general',
  );
  const modelLabel = $derived(shortModelLabel(subagent.model || knownSession?.model_id));

  const startedAt = $derived(subagent.startedAt || knownSession?.started_at || now);
  const endedAt = $derived(
    subagent.endedAt ??
      knownSession?.ended_at ??
      latchedEndedAt ??
      (!running ? (knownSession?.last_activity_at ?? null) : null),
  );
  const elapsed = $derived.by(() => {
    if (running) return formatMinSec(Math.max(0, now - startedAt));
    if (endedAt !== null && endedAt >= startedAt) return formatMinSec(endedAt - startedAt);
    return formatMinSec(0);
  });

  const totalTokens = $derived.by(() => {
    const childTok = childStream
      ? childStream.tokensIn + childStream.tokensOut + childStream.cacheRead + childStream.cacheWrite
      : 0;
    const knownTok = knownSession
      ? knownSession.tokens_in +
        knownSession.tokens_out +
        knownSession.cache_read_tokens +
        knownSession.cache_write_tokens
      : 0;
    return Math.max(subagent.tokensUsed, childTok, knownTok);
  });

  const toolCount = $derived.by(() => {
    if (!childStream) return subagent.toolUses;
    let n = 0;
    for (const it of childStream.items) {
      if (it.kind === 'tool') n++;
    }
    return Math.max(subagent.toolUses, n);
  });

  const firstUserItemId = $derived.by(() => {
    const items = childStream?.items ?? [];
    for (const it of items) {
      if (it.kind === 'user') return it.id;
    }
    return null;
  });

  const visibleItems = $derived.by(() => {
    const all = childStream?.items ?? [];
    if (showAllItems || all.length <= MINI_FEED_INITIAL_CAP) return all;
    return all.slice(all.length - MINI_FEED_INITIAL_CAP);
  });

  const hiddenItemCount = $derived.by(() => {
    const all = childStream?.items ?? [];
    return showAllItems ? 0 : Math.max(0, all.length - MINI_FEED_INITIAL_CAP);
  });

  const lastChildAssistantId = $derived.by(() => {
    if (!childStream?.isStreamingAssistant) return null;
    for (let i = visibleItems.length - 1; i >= 0; i--) {
      const it = visibleItems[i];
      if (it?.kind === 'assistant') return it.id;
    }
    return null;
  });

  function toggleTool(id: string): void {
    if (expandedTools.has(id)) expandedTools.delete(id);
    else expandedTools.add(id);
  }

  function submitFollowup(e?: Event): void {
    e?.preventDefault();
    const text = draft.trim();
    if (!text || !onsendmessage) return;
    if (onsendmessage(subagent.id, text)) {
      draft = '';
    }
  }
</script>

<article
  class="sub-bubble"
  class:running
  class:previous={!running}
  class:failed
  class:stopped
  class:expanded
  data-subagent-id={subagent.id}
>
  <header class="sub-head">
    <button
      type="button"
      class="sub-head-toggle"
      aria-expanded={expanded}
      onclick={ontoggle}
    >
      <span class="sub-chev" aria-hidden="true">
        {#if expanded}<ChevronDown size={13} />{:else}<ChevronRight size={13} />{/if}
      </span>
      {#if running}
        <span class="sub-spinner" title="Running" aria-hidden="true"></span>
      {:else if failed}
        <span class="sub-glyph failed" title="Failed" aria-hidden="true">×</span>
      {:else if stopped}
        <span class="sub-glyph stopped" title="Stopped" aria-hidden="true"></span>
      {:else}
        <span class="sub-glyph done" title="Completed" aria-hidden="true">✓</span>
      {/if}
      <div class="sub-title-col">
        <div class="sub-title-row">
          <span class="sub-title ellipsis" title={displayTitle}>{displayTitle}</span>
          <span class="sub-role mono">{roleLabel}</span>
          {#if modelLabel}
            <span class="sub-model mono ellipsis" title={subagent.model || knownSession?.model_id || ''}>
              {modelLabel}
            </span>
          {/if}
        </div>
        <div class="sub-stats mono num">
          <span>{elapsed}</span>
          {#if toolCount > 0}
            <span>· {toolCount} {toolCount === 1 ? 'tool' : 'tools'}</span>
          {/if}
          {#if totalTokens > 0}
            <span>· {formatTokens(totalTokens)} tok</span>
          {/if}
        </div>
      </div>
    </button>
    <div class="sub-actions">
      {#if running && canControl && oncancel}
        <button
          type="button"
          class="sub-act-btn danger"
          title="Stop subagent"
          aria-label="Stop subagent"
          onclick={() => oncancel(subagent.id)}
        >
          <Square size={11} />
        </button>
      {/if}
      {#if onopen}
        <button
          type="button"
          class="sub-act-btn"
          title="Open full subagent view"
          aria-label="Open full subagent view"
          onclick={() => onopen(subagent.id)}
        >
          <ExternalLink size={12} />
        </button>
      {/if}
    </div>
  </header>

  {#if !expanded && (subagent.summary || subagent.error)}
    <button type="button" class="sub-collapsed-preview" onclick={ontoggle}>
      <span class="ellipsis">{subagent.summary || subagent.error}</span>
    </button>
  {/if}

  {#if expanded}
    <div class="sub-body">
      <div class="mini-feed" bind:this={feedEl}>
        {#if !childStream || (!childStream.hasSnapshot && childStream.items.length === 0)}
          {#if subagent.summary}
            <div class="mini-msg agent">
              <div class="mini-msg-label mono">Agent</div>
              <div class="mini-msg-body"><Markdown source={subagent.summary} /></div>
            </div>
          {:else}
            <div class="mini-loading mono small faint">Loading mini-session…</div>
          {/if}
        {:else if childStream.items.length === 0}
          {#if subagent.summary}
            <div class="mini-msg agent">
              <div class="mini-msg-label mono">Agent</div>
              <div class="mini-msg-body"><Markdown source={subagent.summary} /></div>
            </div>
          {:else}
            <div class="mini-loading mono small faint">
              {running ? 'Waiting for subagent activity…' : 'No transcript events recorded.'}
            </div>
          {/if}
        {:else}
          {#if hiddenItemCount > 0}
            <button
              type="button"
              class="mini-show-earlier mono"
              onclick={() => (showAllItems = true)}
            >
              Show {hiddenItemCount} earlier {hiddenItemCount === 1 ? 'item' : 'items'}
            </button>
          {/if}
          {#each visibleItems as it (it.id)}
            {#if it.kind === 'user'}
              <div class="mini-msg orchestrator">
                <div class="mini-msg-label mono">
                  {it.id === firstUserItemId ? 'Orchestrator → Task' : 'Orchestrator'}
                </div>
                <div class="mini-msg-text">{it.text}</div>
              </div>
            {:else if it.kind === 'thinking' && !it.done}
              <div class="mini-thinking mono small faint">Thinking…</div>
            {:else if it.kind === 'tool'}
              {@const isCode = isCodeExecTool(it.name)}
              {@const open = expandedTools.has(it.id)}
              {@const fmt = formatSubagentToolLine(it.name, it.inputPreview)}
              {@const codeInfo = isCode ? extractCodeExecDetails(it.inputPreview) : null}
              <div class="mini-tool" class:code={isCode}>
                <button
                  type="button"
                  class="mini-tool-row"
                  aria-expanded={open}
                  onclick={() => toggleTool(it.id)}
                >
                  {#if open}<ChevronDown size={11} />{:else}<ChevronRight size={11} />{/if}
                  <span
                    class="mini-tool-dot"
                    class:running={!it.finished}
                    class:ok={it.finished && it.ok !== false}
                    class:fail={it.finished && it.ok === false}
                  ></span>
                  {#if isCode}
                    <Code2 size={11} class="mini-code-ic" aria-hidden="true" />
                    <span class="mini-tool-verb">Code</span>
                    <span class="mini-tool-target mono ellipsis">
                      {codeInfo?.description || `${codeInfo?.lineCount || 0}L script`}
                    </span>
                  {:else}
                    <span class="mini-tool-verb">{fmt.verb}</span>
                    {#if fmt.target}
                      <span class="mini-tool-target mono ellipsis" title={fmt.target}>{fmt.target}</span>
                    {/if}
                  {/if}
                  {#if it.summary}
                    <span class="mini-tool-sum mono ellipsis">{it.summary}</span>
                  {/if}
                </button>
                {#if open}
                  <div class="mini-tool-detail mono">
                    {#if isCode && codeInfo?.code}
                      <pre class="mini-pre hljs">{@html highlightCode(codeInfo.code, 'javascript')}</pre>
                    {:else if it.inputPreview !== null}
                      <pre class="mini-pre hljs">{@html formatJsonHighlighted(it.inputPreview)}</pre>
                    {/if}
                    {#if it.output}
                      <pre class="mini-pre out">{it.output.length > 2000 ? `${it.output.slice(0, 2000)}\n…` : it.output}</pre>
                    {/if}
                  </div>
                {/if}
              </div>
            {:else if it.kind === 'file_diff'}
              <div class="mini-diff mono">
                <FileDiffIcon size={11} aria-hidden="true" />
                <span class="ellipsis" title={it.path}>{it.path}</span>
                <span class="diff-add">+{it.linesAdded}</span>
                <span class="diff-del">-{it.linesRemoved}</span>
              </div>
            {:else if it.kind === 'assistant' && it.text.trim()}
              <div class="mini-msg agent">
                <div class="mini-msg-label mono">
                  {roleLabel}{modelLabel ? ` · ${modelLabel}` : ''}
                </div>
                <div class="mini-msg-body"><Markdown source={it.text} streaming={it.id === lastChildAssistantId} /></div>
              </div>
            {:else if it.kind === 'error'}
              <div class="mini-err small">{it.message}</div>
            {/if}
          {/each}
        {/if}
      </div>

      {#if running && canControl && onsendmessage}
        <form class="mini-composer" onsubmit={submitFollowup}>
          <input
            type="text"
            class="mini-input"
            bind:value={draft}
            placeholder="Message this subagent…"
            aria-label="Send message to subagent"
          />
          <button
            type="submit"
            class="mini-send"
            disabled={!draft.trim()}
            title="Send message"
            aria-label="Send message"
          >
            <Send size={12} />
          </button>
        </form>
      {/if}
    </div>
  {/if}
</article>

<style>
  .sub-bubble {
    border: 1px solid var(--border);
    border-radius: 12px;
    background: var(--bg);
    overflow: hidden;
    transition: border-color 0.14s ease, box-shadow 0.14s ease;
  }
  .sub-bubble.running {
    border-color: color-mix(in srgb, var(--waiting, #eab308) 55%, var(--border));
    box-shadow: 0 0 0 1px color-mix(in srgb, var(--waiting, #eab308) 18%, transparent);
  }
  .sub-bubble.previous {
    background: color-mix(in srgb, var(--bg) 92%, var(--panel));
    border-color: color-mix(in srgb, var(--border) 78%, transparent);
  }
  .sub-bubble.failed {
    border-color: color-mix(in srgb, var(--failed) 42%, var(--border));
  }
  .sub-bubble.expanded {
    background: var(--panel);
  }

  .sub-head {
    display: flex;
    align-items: flex-start;
    gap: 6px;
    padding: 8px 8px 8px 10px;
    background: var(--panel-2);
  }
  .sub-bubble.running .sub-head {
    background: color-mix(in srgb, var(--waiting, #eab308) 8%, var(--panel-2));
  }
  .sub-bubble.previous .sub-head {
    background: color-mix(in srgb, var(--panel-2) 72%, var(--bg));
    opacity: 0.86;
    transition: opacity 0.14s ease;
  }
  .sub-bubble.previous:hover .sub-head,
  .sub-bubble.previous.expanded .sub-head {
    opacity: 1;
  }
  .sub-bubble.expanded .sub-head {
    border-bottom: 1px solid var(--border);
  }
  .sub-head-toggle {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: flex-start;
    gap: 7px;
    border: 0;
    background: transparent;
    padding: 0;
    text-align: left;
    color: var(--text);
    cursor: pointer;
  }
  .sub-chev {
    color: var(--text-3);
    margin-top: 2px;
    flex: none;
    display: inline-flex;
  }
  .sub-spinner {
    width: 12px;
    height: 12px;
    border-radius: 50%;
    border: 2px solid color-mix(in srgb, var(--waiting, #eab308) 28%, transparent);
    border-top-color: var(--waiting, #eab308);
    animation: sub-spin 0.85s linear infinite;
    margin-top: 2px;
    flex: none;
  }
  @keyframes sub-spin {
    to { transform: rotate(360deg); }
  }
  @keyframes sub-pulse {
    0%, 100% { opacity: 1; transform: scale(1); }
    50% { opacity: 0.45; transform: scale(0.85); }
  }
  @media (prefers-reduced-motion: reduce) {
    .sub-spinner {
      animation: none;
      border-color: var(--waiting, #eab308);
    }
    .mini-tool-dot.running {
      animation: none;
    }
  }
  .sub-glyph {
    width: 13px;
    margin-top: 1px;
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    font-size: 12px;
    font-weight: 700;
  }
  .sub-glyph.done { color: var(--completed); }
  .sub-glyph.failed { color: var(--failed); }
  .sub-glyph.stopped {
    width: 7px;
    height: 7px;
    margin: 5px 3px 0;
    border-radius: 1.5px;
    background: var(--text-3);
  }

  .sub-title-col {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .sub-title-row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 5px;
    min-width: 0;
  }
  .sub-title {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text);
    max-width: 100%;
  }
  .sub-role {
    font-size: 10px;
    padding: 1px 5px;
    border-radius: 999px;
    background: var(--panel);
    border: 1px solid var(--border);
    color: var(--text-2);
    text-transform: lowercase;
    flex: none;
  }
  .sub-model {
    font-size: 10px;
    padding: 1px 5px;
    border-radius: 999px;
    background: var(--accent-soft);
    color: var(--accent);
    max-width: 120px;
    flex: none;
  }
  .sub-stats {
    display: flex;
    align-items: center;
    gap: 5px;
    font-size: 10.5px;
    color: var(--text-3);
  }
  .sub-actions {
    display: inline-flex;
    align-items: center;
    gap: 2px;
    flex: none;
  }
  .sub-act-btn {
    width: 24px;
    height: 24px;
    border-radius: var(--radius-xs);
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-3);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
  }
  .sub-act-btn:hover {
    color: var(--text);
    background: var(--panel);
    border-color: var(--border);
  }
  .sub-act-btn.danger:hover {
    color: var(--failed);
    border-color: color-mix(in srgb, var(--failed) 40%, var(--border));
  }

  .sub-collapsed-preview {
    width: 100%;
    display: flex;
    border: 0;
    border-top: 1px solid var(--border);
    background: var(--bg);
    padding: 6px 10px;
    text-align: left;
    font-size: 11.5px;
    color: var(--text-3);
    cursor: pointer;
  }
  .sub-collapsed-preview:hover {
    color: var(--text-2);
    background: var(--panel-2);
  }

  .sub-body {
    display: flex;
    flex-direction: column;
  }
  .mini-feed {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 10px;
    max-height: 360px;
    overflow-y: auto;
    min-width: 0;
  }
  .mini-loading {
    padding: 6px 2px;
  }
  .mini-show-earlier {
    align-self: center;
    border: 1px solid var(--border);
    border-radius: 999px;
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 11px;
    padding: 3px 10px;
    cursor: pointer;
  }
  .mini-show-earlier:hover {
    color: var(--text);
    border-color: var(--border-strong);
    background: var(--panel);
  }

  .mini-msg {
    display: flex;
    flex-direction: column;
    gap: 3px;
    padding: 7px 9px;
    border-radius: 9px;
    border: 1px solid var(--border);
    font-size: 12px;
    line-height: 1.45;
    min-width: 0;
  }
  .mini-msg.orchestrator {
    background: color-mix(in srgb, var(--accent) 8%, var(--bg));
    border-color: color-mix(in srgb, var(--accent) 26%, var(--border));
    margin-left: 10px;
  }
  .mini-msg.agent {
    background: var(--bg);
    margin-right: 10px;
  }
  .mini-msg-label {
    font-size: 10px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-3);
  }
  .mini-msg.orchestrator .mini-msg-label {
    color: var(--accent);
  }
  .mini-msg-text {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    color: var(--text);
  }
  .mini-msg-body {
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .mini-msg-body :global(p) {
    margin: 0 0 6px;
  }
  .mini-msg-body :global(p:last-child) {
    margin-bottom: 0;
  }
  .mini-msg-body :global(pre) {
    font-size: 11px;
    max-height: 180px;
    overflow: auto;
  }

  .mini-thinking {
    padding-left: 4px;
  }

  .mini-tool {
    border: 1px solid var(--border);
    border-radius: 7px;
    background: var(--bg);
    overflow: hidden;
  }
  .mini-tool.code {
    border-color: color-mix(in srgb, var(--accent) 30%, var(--border));
  }
  .mini-tool-row {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 5px;
    padding: 4px 7px;
    border: 0;
    background: transparent;
    color: var(--text-2);
    font-size: 11.5px;
    text-align: left;
    cursor: pointer;
    min-width: 0;
  }
  .mini-tool-row:hover {
    background: var(--panel-2);
    color: var(--text);
  }
  .mini-tool-row :global(.mini-code-ic) {
    color: var(--accent);
    flex: none;
  }
  .mini-tool-dot {
    width: 5px;
    height: 5px;
    border-radius: 50%;
    background: var(--idle);
    flex: none;
  }
  .mini-tool-dot.running { background: var(--working); animation: sub-pulse 1.4s ease-in-out infinite; }
  .mini-tool-dot.ok { background: var(--completed); }
  .mini-tool-dot.fail { background: var(--failed); }
  .mini-tool-verb {
    font-weight: 600;
    color: var(--text);
    flex: none;
  }
  .mini-tool-target {
    color: var(--text-3);
    min-width: 0;
    flex: 1;
    font-size: 11px;
  }
  .mini-tool-sum {
    color: var(--text-3);
    font-size: 10.5px;
    max-width: 110px;
    flex-shrink: 1;
  }
  .mini-tool-detail {
    border-top: 1px solid var(--border);
    background: var(--panel-2);
  }
  .mini-pre {
    margin: 0;
    padding: 6px 8px;
    font-size: 11px;
    line-height: 1.4;
    max-height: 200px;
    overflow: auto;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .mini-pre.out {
    border-top: 1px solid var(--border);
    background: var(--bg);
    color: var(--text-2);
  }

  .mini-diff {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 4px 8px;
    border-radius: 6px;
    background: var(--bg);
    border: 1px solid var(--border);
    font-size: 11px;
    color: var(--text-2);
  }
  .diff-add { color: var(--completed); font-weight: 600; flex: none; }
  .diff-del { color: var(--failed); font-weight: 600; flex: none; }

  .mini-err {
    padding: 6px 8px;
    border-radius: 7px;
    background: color-mix(in srgb, var(--failed) 10%, var(--bg));
    border: 1px solid color-mix(in srgb, var(--failed) 35%, var(--border));
    color: var(--failed);
  }

  .mini-composer {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 7px 8px;
    border-top: 1px solid var(--border);
    background: var(--panel-2);
  }
  .mini-input {
    flex: 1;
    min-width: 0;
    border: 1px solid var(--border);
    border-radius: 7px;
    background: var(--bg);
    color: var(--text);
    padding: 5px 8px;
    font-size: 12px;
  }
  .mini-input:focus {
    outline: none;
    border-color: var(--focus);
  }
  .mini-send {
    width: 26px;
    height: 26px;
    border-radius: 7px;
    border: 1px solid var(--border);
    background: var(--accent);
    color: var(--bg);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
    flex: none;
  }
  .mini-send:disabled {
    opacity: 0.4;
    cursor: not-allowed;
  }
</style>
