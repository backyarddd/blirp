<script lang="ts">
  import Activity from '@lucide/svelte/icons/activity';
  import Bot from '@lucide/svelte/icons/bot';
  import Brain from '@lucide/svelte/icons/brain';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import Columns2 from '@lucide/svelte/icons/columns-2';
  import ExternalLink from '@lucide/svelte/icons/external-link';
  import FileDiff from '@lucide/svelte/icons/file-diff';
  import Maximize2 from '@lucide/svelte/icons/maximize-2';
  import Send from '@lucide/svelte/icons/send';
  import Square from '@lucide/svelte/icons/square';
  import Wrench from '@lucide/svelte/icons/wrench';
  import { untrack } from 'svelte';
  import type { Session, SessionStatus } from '../api/types.gen';
  import { app } from '../app.svelte';
  import Markdown from '../components/Markdown.svelte';
  import { formatJsonHighlighted } from '../highlight';
  import { sessionOps } from '../manage';
  import { href } from '../router';
  import { navigate } from '../router.svelte';
  import { isLive, statusInfo } from '../status';
  import {
    HarnessStreamStore,
    formatCost,
    formatDurationMs,
    formatTokens,
    summarizeInput,
    type StreamItem,
    type SubagentEntry,
  } from './stream.svelte';

  interface Props {
    subagent: SubagentEntry;
    toolItem?: Extract<StreamItem, { kind: 'tool' }> | null;
    canControl?: boolean;
    oninspect?: (id: string) => void;
    oncancel?: (subagentId: string) => void;
    onsendmessage?: (subagentId: string, text: string) => void;
  }

  let {
    subagent,
    toolItem = null,
    canControl = false,
    oninspect,
    oncancel,
    onsendmessage,
  }: Props = $props();

  const knownSession = $derived(
    subagent.kind === 'session' ? (app.sessionById.get(subagent.id) ?? null) : null,
  );
  const streamSessionId = $derived(subagent.kind === 'session' ? subagent.id : null);

  // Start expanded while actively working so mini-sessions show real work live.
  let expanded = $state(untrack(() => subagent.status === 'working' || subagent.status === 'starting'));
  let childStream = $state.raw<HarnessStreamStore | null>(null);
  let bodyEl: HTMLDivElement | undefined = $state();
  let steerDraft = $state('');
  let now = $state(Date.now());

  const effectiveStatus: SessionStatus = $derived.by(() => {
    if (childStream?.hasSnapshot) return childStream.status;
    const known = knownSession?.status;
    if (!isLive(subagent.status)) return subagent.status;
    if (known && !isLive(known)) return known;
    return known ?? subagent.status;
  });

  const working = $derived(effectiveStatus === 'working' || effectiveStatus === 'starting');
  const statusMeta = $derived(statusInfo(effectiveStatus));

  $effect(() => {
    if (!working) return;
    now = Date.now();
    const id = setInterval(() => {
      now = Date.now();
    }, 1000);
    return () => clearInterval(id);
  });

  // Connect embedded mini-session stream when expanded (or actively working).
  $effect(() => {
    const sid = streamSessionId;
    const shouldConnect = Boolean(sid) && (expanded || working);
    if (!sid || !shouldConnect) {
      childStream = null;
      return;
    }
    const store = untrack(() => {
      const base: Session = knownSession ?? {
        id: sid,
        project_id: '',
        machine_id: '',
        agent: `subagent:${subagent.role}`,
        agent_session_id: null,
        origin: 'blirp',
        cwd: '',
        title: subagent.role,
        status: subagent.status,
        branch: null,
        worktree: null,
        transcript_path: null,
        started_at: subagent.ts,
        ended_at: null,
        last_activity_at: Date.now(),
        exit_code: null,
        summary: null,
        distilled_through_seq: -1,
        tokens_in: 0,
        tokens_out: 0,
        cost_usd: 0,
        parent_session_id: null,
        stopped_by_user: false,
        title_updated_at: 0,
        project_updated_at: 0,
        compacted_at: null,
        context_near_full_at: null,
        engine_kind: 'native',
        provider_id: null,
        model_id: null,
        effort: null,
        permission_mode: null,
        context_used: 0,
        context_limit: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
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
    if (childStream && knownSession) {
      childStream.updateSessionMeta(knownSession);
    }
  });

  const firstChildUserId = $derived.by(() => {
    if (!childStream) return null;
    for (const it of childStream.items) {
      if (it.kind === 'user' && it.text.trim()) return it.id;
    }
    return null;
  });

  const childItems = $derived.by(() => {
    if (!childStream) return [];
    return childStream.visibleItems.filter(
      (it) =>
        !(it.kind === 'user' && it.id === firstChildUserId) &&
        (it.kind === 'user' ||
          it.kind === 'thinking' ||
          it.kind === 'tool' ||
          it.kind === 'file_diff' ||
          it.kind === 'assistant' ||
          it.kind === 'error'),
    );
  });

  // Auto-pin the mini-session viewport while near the bottom.
  $effect(() => {
    const count = childItems.length + (subagent.activity?.length ?? 0);
    const last = childItems[childItems.length - 1];
    const _tail =
      last && (last.kind === 'assistant' || last.kind === 'thinking')
        ? last.text.length
        : count;
    void _tail;
    if (!bodyEl || !expanded) return;
    const dist = bodyEl.scrollHeight - bodyEl.scrollTop - bodyEl.clientHeight;
    if (dist < 72) {
      bodyEl.scrollTop = bodyEl.scrollHeight;
    }
  });

  const displayTitle = $derived(knownSession?.title?.trim() || subagent.role || 'Subagent');
  const modelLabel = $derived(
    subagent.model || childStream?.modelId || knownSession?.model_id || null,
  );
  const elapsedText = $derived.by(() => {
    if (toolItem && toolItem.durationMs !== null) return formatDurationMs(toolItem.durationMs);
    if (subagent.durationMs !== undefined && subagent.durationMs !== null) {
      return formatDurationMs(subagent.durationMs);
    }
    if (knownSession?.ended_at && knownSession.ended_at >= knownSession.started_at) {
      return formatDurationMs(knownSession.ended_at - knownSession.started_at);
    }
    if (working) {
      return formatDurationMs(Math.max(0, now - subagent.ts));
    }
    return null;
  });

  const activeStepLabel = $derived.by(() => {
    if (childItems.length > 0) {
      for (let i = childItems.length - 1; i >= 0; i--) {
        const it = childItems[i];
        if (!it) continue;
        if (it.kind === 'tool') {
          const inp = summarizeInput(it.inputPreview);
          return inp ? `${it.name} · ${inp}` : it.name;
        }
        if (it.kind === 'file_diff') {
          return `Edited ${it.path} (+${it.linesAdded} -${it.linesRemoved})`;
        }
        if (it.kind === 'thinking' && !it.done) return 'Thinking…';
        if (it.kind === 'assistant' && it.text.trim()) {
          return it.text.trim().replace(/\s+/g, ' ').slice(0, 72);
        }
      }
    }
    const acts = subagent.activity ?? [];
    if (acts.length > 0) {
      const last = acts[acts.length - 1]!;
      if (last.toolName) {
        return last.text ? `${last.toolName} · ${last.text}` : last.toolName;
      }
      if (last.kind === 'thinking') return 'Thinking…';
      return last.text.trim().replace(/\s+/g, ' ').slice(0, 72);
    }
    if (subagent.summary) return subagent.summary;
    return null;
  });

  const toolCount = $derived.by(() => {
    if (childStream) {
      return childItems.filter((it) => it.kind === 'tool' || it.kind === 'file_diff').length;
    }
    return (subagent.activity ?? []).filter((a) => a.kind === 'tool_start').length;
  });

  const finalOutput = $derived(
    (toolItem?.output?.trim() || subagent.output?.trim() || '').trim(),
  );

  function submitSteer(e: SubmitEvent): void {
    e.preventDefault();
    const text = steerDraft.trim();
    if (!text || !streamSessionId || !onsendmessage) return;
    onsendmessage(streamSessionId, text);
    steerDraft = '';
  }
</script>

<section
  class="sub-card"
  class:working
  class:failed={effectiveStatus === 'failed'}
  data-call-id={subagent.toolCallId ?? undefined}
  aria-label="Subagent mini-session {displayTitle}"
>
  <header class="sub-head">
    <button
      type="button"
      class="sub-toggle"
      aria-expanded={expanded}
      onclick={() => (expanded = !expanded)}
    >
      {#if expanded}
        <ChevronDown size={13} aria-hidden="true" />
      {:else}
        <ChevronRight size={13} aria-hidden="true" />
      {/if}
      <span class="sub-dot tone-{statusMeta.tone}" class:pulse={statusMeta.pulse} aria-hidden="true"></span>
      <Bot size={13} class="sub-bot" aria-hidden="true" />
      <span class="sub-title ellipsis" title={displayTitle}>{displayTitle}</span>
      {#if modelLabel}
        <span class="sub-pill mono ellipsis">{modelLabel}</span>
      {/if}
      {#if !expanded && activeStepLabel}
        <span class="sub-preview mono faint ellipsis">· {activeStepLabel}</span>
      {/if}
    </button>

    <div class="sub-meta">
      {#if toolCount > 0}
        <span class="faint mono num tiny">{toolCount} {toolCount === 1 ? 'op' : 'ops'}</span>
      {/if}
      {#if childStream && (childStream.tokensIn > 0 || childStream.tokensOut > 0)}
        <span class="faint mono num tiny">
          {formatTokens(childStream.tokensIn + childStream.tokensOut)}{#if childStream.costUsd > 0} · {formatCost(childStream.costUsd)}{/if}
        </span>
      {/if}
      {#if elapsedText}
        <span class="faint mono num tiny">{elapsedText}</span>
      {/if}
      {#if working && streamSessionId && oncancel && canControl}
        <button
          type="button"
          class="icon-btn sm stop-btn"
          title="Stop subagent"
          aria-label="Stop subagent"
          onclick={() => oncancel(streamSessionId)}
        >
          <Square size={10} fill="currentColor" aria-hidden="true" />
        </button>
      {/if}
      {#if streamSessionId}
        <button
          type="button"
          class="icon-btn sm"
          title="Open mini-session in split pane"
          aria-label="Open in split"
          onclick={() => {
            const target = app.sessionById.get(streamSessionId);
            if (target) sessionOps.split(target);
            else navigate(href.sessions(streamSessionId));
          }}
        >
          <Columns2 size={12} aria-hidden="true" />
        </button>
        <button
          type="button"
          class="icon-btn sm"
          title="Open full session"
          aria-label="Open full session"
          onclick={() => navigate(href.sessions(streamSessionId))}
        >
          <ExternalLink size={12} aria-hidden="true" />
        </button>
      {/if}
      {#if oninspect}
        <button
          type="button"
          class="icon-btn sm"
          title="Inspect details"
          aria-label="Inspect details"
          onclick={() => oninspect(subagent.id)}
        >
          <Maximize2 size={12} aria-hidden="true" />
        </button>
      {/if}
    </div>
  </header>

  {#if expanded}
    <div class="sub-body" bind:this={bodyEl}>
      {#if subagent.prompt}
        <details class="sub-prompt-details">
          <summary class="mono tiny faint">Task instructions</summary>
          <div class="sub-prompt-text">{subagent.prompt}</div>
        </details>
      {/if}

      {#if subagent.kind === 'session' && childStream}
        {#if childItems.length === 0}
          <div class="sub-empty small faint">
            {#if !childStream.hasSnapshot}
              Connecting to mini-session…
            {:else if working}
              Working…
            {:else if finalOutput}
              <Markdown source={finalOutput} />
            {:else}
              No stream output recorded.
            {/if}
          </div>
        {:else}
          <div class="mini-stream">
            {#each childItems as it (it.id)}
              {#if it.kind === 'user'}
                <div class="mini-user small">{it.text}</div>
              {:else if it.kind === 'thinking'}
                <details class="mini-thinking" open={!it.done}>
                  <summary class="mini-row mono tiny faint">
                    <Brain size={11} aria-hidden="true" />
                    <span>{it.done ? 'Thought' : 'Thinking…'}</span>
                    {#if it.durationMs !== null}
                      <span class="num">{formatDurationMs(it.durationMs)}</span>
                    {/if}
                  </summary>
                  {#if it.text.trim()}
                    <pre class="mini-pre mono">{it.text}</pre>
                  {/if}
                </details>
              {:else if it.kind === 'tool'}
                <details class="mini-tool">
                  <summary class="mini-row mono tiny">
                    <Wrench size={11} class="faint" aria-hidden="true" />
                    <span class="mini-tname">{it.name}</span>
                    <span class="faint ellipsis">{summarizeInput(it.inputPreview)}</span>
                    <span class="spacer"></span>
                    <span
                      class="mini-mark"
                      class:ok={it.finished && it.ok === true}
                      class:err={it.finished && it.ok === false}
                    >
                      {it.finished ? (it.ok ? '✓' : '✕') : '⋯'}
                    </span>
                    {#if it.durationMs !== null}
                      <span class="faint num">{formatDurationMs(it.durationMs)}</span>
                    {/if}
                  </summary>
                  {#if it.inputPreview !== null}
                    <pre class="mini-pre mono hljs">{@html formatJsonHighlighted(it.inputPreview)}</pre>
                  {/if}
                  {#if it.output.trim()}
                    <pre class="mini-pre mono">{it.output.trim()}</pre>
                  {/if}
                </details>
              {:else if it.kind === 'file_diff'}
                <div class="mini-diff mono tiny">
                  <FileDiff size={11} class="faint" aria-hidden="true" />
                  <span class="ellipsis">{it.path}</span>
                  <span class="spacer"></span>
                  <span class="diff-add num">+{it.linesAdded}</span>
                  <span class="diff-del num">-{it.linesRemoved}</span>
                </div>
              {:else if it.kind === 'assistant' && it.text.trim()}
                <div class="mini-asst">
                  <Markdown source={it.text} />
                </div>
              {:else if it.kind === 'error'}
                <div class="mini-err small" role="alert">
                  <span class="mono">{it.code}</span>
                  <span>{it.message}</span>
                </div>
              {/if}
            {/each}
          </div>
        {/if}
      {:else}
        <div class="mini-stream">
          {#if (subagent.activity ?? []).length > 0}
            {#each subagent.activity ?? [] as act (act.id)}
              {#if act.kind === 'tool_start' || act.kind === 'tool_end'}
                <div class="mini-row mono tiny mini-act-row">
                  <Wrench size={11} class="faint" aria-hidden="true" />
                  {#if act.toolName}<span class="mini-tname">{act.toolName}</span>{/if}
                  {#if act.text}<span class="faint ellipsis">{act.text}</span>{/if}
                  <span class="spacer"></span>
                  {#if act.ok !== undefined && act.ok !== null}
                    <span class="mini-mark" class:ok={act.ok} class:err={!act.ok}>
                      {act.ok ? '✓' : '✕'}
                    </span>
                  {/if}
                </div>
              {:else if act.kind === 'thinking'}
                <div class="mini-row tiny faint mini-act-row italic">
                  <Brain size={11} aria-hidden="true" />
                  <span class="ellipsis">{act.text}</span>
                </div>
              {:else if act.kind === 'text'}
                <div class="mini-asst">
                  <Markdown source={act.text} />
                </div>
              {:else}
                <div class="mini-row tiny faint mini-act-row">
                  <Activity size={11} aria-hidden="true" />
                  <span class="ellipsis">{act.text}</span>
                </div>
              {/if}
            {/each}
          {/if}

          {#if finalOutput}
            <div class="mini-asst mini-final">
              <Markdown source={finalOutput} />
            </div>
          {:else if working && (subagent.activity ?? []).length === 0}
            <div class="sub-empty small faint">Subagent running…</div>
          {/if}
        </div>
      {/if}
    </div>

    {#if streamSessionId && onsendmessage && canControl}
      <form class="mini-composer" onsubmit={submitSteer}>
        <input
          class="mini-input"
          type="text"
          bind:value={steerDraft}
          placeholder={working ? 'Steer this subagent mid-run…' : 'Send a follow-up to this subagent…'}
          aria-label="Message subagent {displayTitle}"
        />
        <button
          type="submit"
          class="btn sm primary mini-send"
          disabled={!steerDraft.trim()}
        >
          <Send size={11} aria-hidden="true" />
          <span>{working ? 'Steer' : 'Send'}</span>
        </button>
      </form>
    {/if}
  {/if}
</section>

<style>
  .sub-card {
    border: 1px solid var(--border);
    border-left: 3px solid var(--border-strong);
    border-radius: var(--radius);
    background: var(--panel);
    overflow: hidden;
    box-shadow: var(--shadow);
  }
  .sub-card.working {
    border-left-color: var(--working);
  }
  .sub-card.failed {
    border-left-color: var(--failed);
  }
  .sub-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 5px 8px;
    background: var(--panel-2);
    min-width: 0;
  }
  .sub-toggle {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    flex: 1;
    border: 0;
    background: transparent;
    padding: 2px 0;
    text-align: left;
    cursor: pointer;
    color: var(--text);
  }
  .sub-toggle :global(svg) {
    flex: none;
  }
  .sub-bot {
    color: var(--text-3);
  }
  .sub-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex: none;
  }
  .sub-dot.pulse {
    animation: pulse 1.4s ease-in-out infinite;
  }
  .tone-working { background: var(--working); }
  .tone-idle { background: var(--idle); }
  .tone-waiting { background: var(--waiting); }
  .tone-completed { background: var(--completed); }
  .tone-failed { background: var(--failed); }
  .tone-detached { background: var(--detached); }
  .sub-title {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text);
    max-width: 280px;
  }
  .sub-pill {
    font-size: 10.5px;
    padding: 1px 6px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--panel);
    color: var(--text-2);
    max-width: 150px;
    flex-shrink: 0;
  }
  .sub-preview {
    font-size: 11px;
    min-width: 0;
    flex: 1;
  }
  .sub-meta {
    display: flex;
    align-items: center;
    gap: 5px;
    flex: none;
  }
  .stop-btn {
    color: var(--danger);
  }
  .sub-body {
    border-top: 1px solid var(--border);
    padding: 8px 10px;
    display: grid;
    gap: 8px;
    max-height: 360px;
    overflow: auto;
    background: var(--bg);
  }
  .sub-prompt-details {
    padding: 4px 8px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--hairline-soft);
  }
  .sub-prompt-details summary {
    cursor: pointer;
    user-select: none;
  }
  .sub-prompt-text {
    margin-top: 6px;
    font-size: 12px;
    line-height: 1.45;
    color: var(--text-2);
    white-space: pre-wrap;
    word-break: break-word;
  }
  .mini-stream {
    display: grid;
    gap: 6px;
  }
  .mini-user {
    padding: 5px 8px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text);
    font-weight: 500;
  }
  .mini-row {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }
  .mini-thinking,
  .mini-tool {
    padding: 4px 7px;
    border: 1px solid var(--hairline-soft);
    border-radius: var(--radius-xs);
    background: var(--panel);
  }
  .mini-thinking summary,
  .mini-tool summary {
    cursor: pointer;
    list-style: none;
    user-select: none;
  }
  .mini-thinking summary::-webkit-details-marker,
  .mini-tool summary::-webkit-details-marker {
    display: none;
  }
  .mini-act-row,
  .mini-diff {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 3px 7px;
    border: 1px solid var(--hairline-soft);
    border-radius: var(--radius-xs);
    background: var(--panel);
  }
  .italic {
    font-style: italic;
  }
  .mini-tname {
    font-weight: 600;
    color: var(--text);
    flex: none;
  }
  .mini-mark {
    font-weight: 700;
    color: var(--text-3);
    flex: none;
  }
  .mini-mark.ok { color: var(--completed); }
  .mini-mark.err { color: var(--failed); }
  .diff-add { color: var(--completed); font-weight: 600; }
  .diff-del { color: var(--failed); font-weight: 600; }
  .mini-pre {
    margin: 5px 0 0;
    padding: 6px 8px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--hairline-soft);
    font-size: 11px;
    line-height: 1.4;
    max-height: 160px;
    overflow: auto;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .mini-asst {
    font-size: 13px;
    line-height: 1.5;
    padding: 2px 2px;
  }
  .mini-final {
    border-top: 1px solid var(--hairline-soft);
    padding-top: 6px;
  }
  .mini-err {
    display: flex;
    gap: 6px;
    padding: 5px 8px;
    border-radius: var(--radius-xs);
    background: var(--failed-bg);
    color: var(--failed);
  }
  .sub-empty {
    padding: 4px 2px;
  }
  .mini-composer {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 6px 8px;
    border-top: 1px solid var(--border);
    background: var(--panel-2);
  }
  .mini-input {
    flex: 1;
    min-width: 0;
    height: 26px;
    padding: 0 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    background: var(--panel);
    color: var(--text);
    font-size: 12px;
  }
  .mini-input:focus {
    outline: none;
    border-color: var(--focus);
  }
  .mini-send {
    height: 26px;
    padding: 0 8px;
    font-size: 11.5px;
    flex: none;
  }
  .tiny {
    font-size: 11px;
  }
</style>
