<script lang="ts">
  import Activity from '@lucide/svelte/icons/activity';
  import ArrowUpRight from '@lucide/svelte/icons/arrow-up-right';
  import Bot from '@lucide/svelte/icons/bot';
  import Brain from '@lucide/svelte/icons/brain';
  import Clock from '@lucide/svelte/icons/clock';
  import Columns2 from '@lucide/svelte/icons/columns-2';
  import Copy from '@lucide/svelte/icons/copy';
  import ExternalLink from '@lucide/svelte/icons/external-link';
  import FileDiff from '@lucide/svelte/icons/file-diff';
  import Send from '@lucide/svelte/icons/send';
  import Square from '@lucide/svelte/icons/square';
  import Wrench from '@lucide/svelte/icons/wrench';
  import { untrack } from 'svelte';
  import type { JsonValue, Session } from '../api/types.gen';
  import Markdown from '../components/Markdown.svelte';
  import Modal from '../components/Modal.svelte';
  import { formatJsonHighlighted } from '../highlight';
  import { copyText } from '../manage';
  import { isLive, sessionTitle, statusInfo } from '../status';
  import {
    HarnessStreamStore,
    formatCost,
    formatDurationMs,
    formatTokens,
    type StreamItem,
    type SubagentEntry,
  } from './stream.svelte';

  interface Props {
    subagent: SubagentEntry | null;
    toolItem?: Extract<StreamItem, { kind: 'tool' }> | null;
    childSession?: Session | null;
    canControl?: boolean;
    onclose: () => void;
    oncancel?: (subagentId: string) => void;
    onsendmessage?: (subagentId: string, text: string) => void;
    onjump?: (callId: string) => void;
    onopen?: (sessionId: string) => void;
    onsplit?: (sessionId: string) => void;
  }

  let {
    subagent,
    toolItem = null,
    childSession = null,
    canControl = false,
    onclose,
    oncancel,
    onsendmessage,
    onjump,
    onopen,
    onsplit,
  }: Props = $props();

  function asRecord(val: JsonValue | undefined): Record<string, JsonValue> | null {
    if (typeof val === 'object' && val !== null && !Array.isArray(val)) {
      return val as Record<string, JsonValue>;
    }
    return null;
  }

  function firstString(obj: Record<string, JsonValue> | null, keys: readonly string[]): string | null {
    if (!obj) return null;
    for (const k of keys) {
      const v = obj[k];
      if (typeof v === 'string' && v.trim()) return v.trim();
    }
    return null;
  }

  const targetSessionId = $derived(
    childSession?.id ?? (subagent?.kind === 'session' ? subagent.id : null),
  );
  const streamSessionId = $derived(subagent?.kind === 'session' ? targetSessionId : null);

  let childStream: HarnessStreamStore | null = $state.raw(null);
  let liveStreamEl: HTMLDivElement | undefined = $state();
  let steerDraft = $state('');

  function submitSteer(e: SubmitEvent): void {
    e.preventDefault();
    const text = steerDraft.trim();
    if (!text || !streamSessionId || !onsendmessage) return;
    onsendmessage(streamSessionId, text);
    steerDraft = '';
  }

  $effect(() => {
    const sid = streamSessionId;
    if (!sid) {
      childStream = null;
      return;
    }
    const store = untrack(() => {
      const baseSession: Session = childSession ?? {
        id: sid,
        project_id: '',
        machine_id: '',
        agent: `subagent:${subagent?.role ?? 'worker'}`,
        agent_session_id: null,
        origin: 'blirp',
        cwd: '',
        title: subagent?.role ?? 'Subagent',
        status: subagent?.status ?? 'working',
        branch: null,
        worktree: null,
        transcript_path: null,
        started_at: subagent?.ts ?? Date.now(),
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
      const s = new HarnessStreamStore(baseSession);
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
    if (childStream && childSession) {
      childStream.updateSessionMeta(childSession);
    }
  });

  const inputObj = $derived(asRecord(toolItem?.inputPreview));

  const title = $derived(subagent ? `Subagent · ${subagent.role}` : 'Subagent');

  const effectiveStatus = $derived.by(() => {
    if (!subagent) return null;
    if (childStream?.hasSnapshot) return childStream.status;
    return childSession?.status ?? subagent.status;
  });

  const statusMeta = $derived(effectiveStatus ? statusInfo(effectiveStatus) : null);

  const modelLabel = $derived.by(() => {
    const model =
      firstString(inputObj, ['model', 'Model', 'model_id']) ??
      subagent?.model ??
      (childStream?.modelId || null) ??
      childSession?.model_id ??
      null;
    const provider =
      firstString(inputObj, ['provider', 'Provider', 'provider_id']) ??
      (childStream?.providerId || null) ??
      childSession?.provider_id ??
      null;
    if (provider && model) return `${provider} · ${model}`;
    return model ?? provider;
  });

  const durationText = $derived.by(() => {
    if (toolItem && toolItem.durationMs !== null) {
      return formatDurationMs(toolItem.durationMs);
    }
    if (subagent && subagent.durationMs !== undefined && subagent.durationMs !== null) {
      return formatDurationMs(subagent.durationMs);
    }
    if (childSession && childSession.ended_at !== null && childSession.ended_at >= childSession.started_at) {
      return formatDurationMs(childSession.ended_at - childSession.started_at);
    }
    return null;
  });

  const firstChildUserItem = $derived.by(() => {
    if (!childStream) return null;
    for (const it of childStream.items) {
      if (it.kind === 'user' && it.text.trim()) return it;
    }
    return null;
  });

  const childStreamItems = $derived.by(() => {
    if (!childStream) return [];
    const skipId = firstChildUserItem?.id ?? null;
    return childStream.visibleItems.filter(
      (it) =>
        !(it.kind === 'user' && it.id === skipId) &&
        (it.kind === 'thinking' ||
          it.kind === 'tool' ||
          it.kind === 'file_diff' ||
          it.kind === 'assistant' ||
          it.kind === 'error'),
    );
  });

  const childConnLabel = $derived.by(() => {
    if (!childStream) return null;
    if (childStream.conn === 'connecting' || childStream.conn === 'reconnecting') {
      return 'Connecting…';
    }
    if (
      childStream.conn === 'exited' ||
      childStream.conn === 'closed' ||
      (childStream.hasSnapshot && !isLive(childStream.status))
    ) {
      return 'Ended';
    }
    return 'Live';
  });

  $effect(() => {
    const count = childStreamItems.length;
    const last = childStreamItems[count - 1];
    // Touch reactive tail text so streaming deltas keep the live feed pinned when near bottom.
    const _tail =
      last && (last.kind === 'assistant' || last.kind === 'thinking')
        ? last.text.length
        : last && last.kind === 'tool'
          ? last.output.length + (last.finished ? 1 : 0)
          : 0;
    void _tail;
    if (!liveStreamEl) return;
    const distFromBottom =
      liveStreamEl.scrollHeight - liveStreamEl.scrollTop - liveStreamEl.clientHeight;
    if (distFromBottom < 80) {
      liveStreamEl.scrollTop = liveStreamEl.scrollHeight;
    }
  });

  const promptText = $derived.by(() => {
    const extracted = firstString(inputObj, [
      'prompt',
      'Prompt',
      'task',
      'Task',
      'description',
      'Description',
      'instructions',
      'Instructions',
    ]);
    if (extracted) return extracted;
    if (subagent?.prompt?.trim()) return subagent.prompt.trim();
    if (firstChildUserItem) return firstChildUserItem.text.trim();
    if (typeof toolItem?.inputPreview === 'string' && toolItem.inputPreview.trim()) {
      return toolItem.inputPreview.trim();
    }
    if (childSession) return childSession.title?.trim() || sessionTitle(childSession);
    return null;
  });

  const rawInputHtml = $derived.by(() => {
    if (!toolItem || toolItem.inputPreview === null || toolItem.inputPreview === undefined) {
      return null;
    }
    return formatJsonHighlighted(toolItem.inputPreview);
  });

  const outputText = $derived.by(() => {
    const out = toolItem?.output?.trim();
    if (out) return out;
    const subOut = subagent?.output?.trim();
    if (subOut) return subOut;
    const summary = toolItem?.summary?.trim();
    if (summary) return summary;
    const subSummary = subagent?.summary?.trim();
    if (subSummary) return subSummary;
    return '';
  });

  const stderrText = $derived(toolItem?.stderr?.trim() ?? '');

  const isWorking = $derived(
    effectiveStatus === 'working' || effectiveStatus === 'starting',
  );

  const activityItems = $derived(subagent?.activity ?? []);

  const callId = $derived(subagent?.toolCallId ?? toolItem?.callId ?? null);
</script>

<Modal open={subagent !== null} {title} wide {onclose}>
  {#if subagent}
    <div class="insp">
      <div class="meta-bar">
        {#if statusMeta}
          <span class="chip {statusMeta.tone}">
            <span class="dot" class:pulse={statusMeta.pulse} aria-hidden="true"></span>
            {statusMeta.label}
          </span>
        {/if}
        <span class="pill mono">
          <Bot size={11} aria-hidden="true" />
          {subagent.kind}
        </span>
        {#if modelLabel}
          <span class="pill mono">{modelLabel}</span>
        {/if}
        {#if durationText}
          <span class="pill mono num">
            <Clock size={11} aria-hidden="true" />
            {durationText}
          </span>
        {/if}
        {#if childStream && (childStream.tokensIn > 0 || childStream.tokensOut > 0 || childStream.costUsd > 0)}
          <span class="pill mono num">
            {formatTokens(childStream.tokensIn)} in · {formatTokens(childStream.tokensOut)} out{#if childStream.costUsd > 0} · {formatCost(childStream.costUsd)}{/if}
          </span>
        {/if}
      </div>

      <section class="sec">
        <div class="sec-head">
          <span class="sec-hdr">Prompt</span>
          {#if promptText}
            <button
              type="button"
              class="icon-btn sm"
              title="Copy prompt"
              aria-label="Copy prompt"
              onclick={() => void copyText(promptText, 'Prompt')}
            >
              <Copy size={12} aria-hidden="true" />
            </button>
          {/if}
        </div>
        {#if promptText}
          <div class="prompt-box">{promptText}</div>
        {:else}
          <p class="faint small m0">No prompt details recorded.</p>
        {/if}

        {#if rawInputHtml !== null}
          <details class="raw-details">
            <summary class="small muted">Raw tool input JSON</summary>
            <!-- formatJsonHighlighted escapes HTML before applying hljs spans -->
            <pre class="json-pre"><code>{@html rawInputHtml}</code></pre>
          </details>
        {/if}
      </section>

      {#if subagent.kind === 'session' && childStream}
        <section class="sec">
          <div class="sec-head">
            <span class="sec-hdr">Live session stream</span>
            {#if childConnLabel}
              <span
                class="conn-pill mono"
                class:live={childConnLabel === 'Live'}
                class:connecting={childConnLabel === 'Connecting…'}
              >
                {childConnLabel}
              </span>
            {/if}
          </div>
          <div class="live-box" bind:this={liveStreamEl}>
            {#if childStreamItems.length === 0}
              <p class="muted small m0">
                {#if !childStream.hasSnapshot}
                  Connecting to subagent stream…
                {:else if isWorking}
                  Waiting for subagent activity…
                {:else}
                  No stream events recorded.
                {/if}
              </p>
            {:else}
              {#each childStreamItems as it (it.id)}
                {#if it.kind === 'thinking'}
                  <details class="live-thinking" open={!it.done}>
                    <summary class="live-row mono small">
                      <Brain size={12} aria-hidden="true" />
                      <span>{it.done ? 'Thought' : 'Thinking…'}</span>
                      {#if it.durationMs !== null}
                        <span class="faint num">{formatDurationMs(it.durationMs)}</span>
                      {/if}
                    </summary>
                    {#if it.text.trim()}
                      <pre class="live-pre">{it.text}</pre>
                    {/if}
                  </details>
                {:else if it.kind === 'tool'}
                  {#if it.output.trim() || it.stderr.trim() || it.summary}
                    <details class="live-tool">
                      <summary class="live-row mono small">
                        <Wrench size={12} aria-hidden="true" />
                        <span class="tool-name">{it.name}</span>
                        <span
                          class="status-mark"
                          class:ok={it.finished && it.ok === true}
                          class:err={it.finished && it.ok === false}
                        >
                          {it.finished ? (it.ok ? '✓' : '✕') : '⋯'}
                        </span>
                        {#if it.durationMs !== null}
                          <span class="faint num">{formatDurationMs(it.durationMs)}</span>
                        {/if}
                        {#if it.summary}
                          <span class="faint ellipsis live-summary">{it.summary}</span>
                        {/if}
                      </summary>
                      {#if it.output.trim()}
                        <pre class="live-pre">{it.output.trim()}</pre>
                      {/if}
                      {#if it.stderr.trim()}
                        <pre class="live-pre err-pre">{it.stderr.trim()}</pre>
                      {/if}
                    </details>
                  {:else}
                    <div class="live-row mono small live-tool-plain">
                      <Wrench size={12} aria-hidden="true" />
                      <span class="tool-name">{it.name}</span>
                      <span
                        class="status-mark"
                        class:ok={it.finished && it.ok === true}
                        class:err={it.finished && it.ok === false}
                      >
                        {it.finished ? (it.ok ? '✓' : '✕') : '⋯'}
                      </span>
                      {#if it.durationMs !== null}
                        <span class="faint num">{formatDurationMs(it.durationMs)}</span>
                      {/if}
                    </div>
                  {/if}
                {:else if it.kind === 'file_diff'}
                  <div class="live-row mono small live-diff">
                    <FileDiff size={12} aria-hidden="true" />
                    <span class="ellipsis diff-path">{it.path}</span>
                    <span class="diff-add num">+{it.linesAdded}</span>
                    <span class="diff-del num">-{it.linesRemoved}</span>
                  </div>
                {:else if it.kind === 'assistant'}
                  {#if it.text.trim()}
                    <div class="live-asst">
                      <Markdown source={it.text} />
                    </div>
                  {/if}
                {:else if it.kind === 'error'}
                  <div class="live-err" role="alert">
                    <span class="mono err-code">{it.code}</span>
                    <span>{it.message}</span>
                  </div>
                {/if}
              {/each}
            {/if}
          </div>
          {#if streamSessionId && onsendmessage && canControl}
            <form class="insp-steer" onsubmit={submitSteer}>
              <input
                class="input sm insp-steer-input"
                type="text"
                bind:value={steerDraft}
                placeholder={isWorking ? 'Steer this subagent mid-run…' : 'Send a follow-up message to this subagent…'}
                aria-label="Message subagent"
              />
              <button type="submit" class="btn sm primary" disabled={!steerDraft.trim()}>
                <Send size={11} aria-hidden="true" />{isWorking ? 'Steer' : 'Send'}
              </button>
            </form>
          {/if}
        </section>
      {/if}

      {#if activityItems.length > 0}
        <section class="sec">
          <div class="sec-head">
            <span class="sec-hdr">Live activity</span>
            <span class="pill mono num">{activityItems.length}</span>
          </div>
          <div class="activity-box">
            {#each activityItems as item (item.id)}
              {#if item.kind === 'tool_start' || item.kind === 'tool_end'}
                <div class="live-row mono small act-tool">
                  <Wrench size={12} aria-hidden="true" />
                  {#if item.toolName}
                    <span class="tool-name">{item.toolName}</span>
                  {/if}
                  {#if item.ok !== undefined && item.ok !== null}
                    <span class="status-mark" class:ok={item.ok} class:err={!item.ok}>
                      {item.ok ? '✓' : '✕'}
                    </span>
                  {/if}
                  {#if item.text}
                    <span class="muted act-text">{item.text}</span>
                  {/if}
                </div>
              {:else if item.kind === 'thinking'}
                <div class="live-row small faint act-thinking">
                  <Brain size={12} aria-hidden="true" />
                  <span class="act-text">{item.text}</span>
                </div>
              {:else if item.kind === 'text'}
                <div class="live-asst">
                  <Markdown source={item.text} />
                </div>
              {:else}
                <div class="live-row small muted act-progress">
                  <Activity size={12} aria-hidden="true" />
                  <span class="act-text">{item.text}</span>
                </div>
              {/if}
            {/each}
          </div>
        </section>
      {/if}

      <section class="sec">
        <div class="sec-head">
          <span class="sec-hdr">Output</span>
          {#if outputText}
            <button
              type="button"
              class="icon-btn sm"
              title="Copy output"
              aria-label="Copy output"
              onclick={() => void copyText(outputText, 'Output')}
            >
              <Copy size={12} aria-hidden="true" />
            </button>
          {/if}
        </div>

        {#if outputText}
          <div class="output-box">
            <Markdown source={outputText} />
          </div>
        {:else if isWorking}
          <p class="muted small m0">Waiting for subagent output…</p>
        {:else if subagent.kind === 'session' && !toolItem}
          <p class="muted small m0">
            This subagent runs as its own session. Open the session or view it in split pane to inspect its full stream.
          </p>
        {:else}
          <p class="faint small m0">No output recorded.</p>
        {/if}

        {#if stderrText}
          <div class="stderr-box">
            <span class="sec-hdr err-hdr">stderr</span>
            <pre class="stderr-pre">{stderrText}</pre>
          </div>
        {/if}
      </section>
    </div>
  {/if}

  {#snippet footer()}
    {#if subagent?.kind === 'session' && isWorking && targetSessionId && oncancel && canControl}
      <button
        type="button"
        class="btn sm danger"
        onclick={() => oncancel(targetSessionId)}
      >
        <Square size={10} fill="currentColor" aria-hidden="true" />Stop subagent
      </button>
    {/if}
    {#if callId && onjump}
      <button
        type="button"
        class="btn sm"
        onclick={() => {
          onjump(callId);
          onclose();
        }}
      >
        <ArrowUpRight size={13} aria-hidden="true" />Jump to call
      </button>
    {/if}
    {#if targetSessionId && onsplit}
      <button
        type="button"
        class="btn sm"
        onclick={() => {
          onsplit(targetSessionId);
          onclose();
        }}
      >
        <Columns2 size={13} aria-hidden="true" />Open in split
      </button>
    {/if}
    {#if targetSessionId && onopen}
      <button
        type="button"
        class="btn sm primary"
        onclick={() => {
          onopen(targetSessionId);
          onclose();
        }}
      >
        <ExternalLink size={13} aria-hidden="true" />Open session
      </button>
    {/if}
    <button type="button" class="btn sm" onclick={onclose}>Close</button>
  {/snippet}
</Modal>

<style>
  .insp {
    display: grid;
    gap: 14px;
  }
  .meta-bar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
  }
  .chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 22px;
    padding: 0 8px;
    border-radius: 999px;
    font-size: 11.5px;
    font-weight: 600;
    white-space: nowrap;
  }
  .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: currentColor;
  }
  .dot.pulse {
    animation: pulse 1.4s ease-in-out infinite;
  }
  .chip.working {
    color: var(--working);
    background: var(--working-bg);
  }
  .chip.idle {
    color: var(--idle);
    background: var(--idle-bg);
  }
  .chip.waiting {
    color: var(--waiting);
    background: var(--waiting-bg);
  }
  .chip.completed {
    color: var(--completed);
    background: var(--completed-bg);
  }
  .chip.failed {
    color: var(--failed);
    background: var(--failed-bg);
  }
  .chip.detached {
    color: var(--detached);
    background: var(--detached-bg);
  }
  .pill {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 22px;
    padding: 0 8px;
    border-radius: 999px;
    font-size: 11px;
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
  }
  .conn-pill {
    display: inline-flex;
    align-items: center;
    height: 18px;
    padding: 0 7px;
    border-radius: 999px;
    font-size: 10.5px;
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-3);
  }
  .conn-pill.live {
    color: var(--working);
    background: var(--working-bg);
    border-color: color-mix(in srgb, var(--working) 30%, var(--border));
  }
  .conn-pill.connecting {
    color: var(--waiting);
    background: var(--waiting-bg);
    border-color: color-mix(in srgb, var(--waiting) 30%, var(--border));
  }
  .sec {
    display: grid;
    gap: 6px;
  }
  .sec-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .sec-hdr {
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--text-3);
  }
  .m0 {
    margin: 0;
  }
  .prompt-box {
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    font-size: 13px;
    line-height: 1.5;
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 200px;
    overflow: auto;
  }
  .raw-details {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    padding: 6px 10px;
  }
  .raw-details summary {
    cursor: pointer;
    user-select: none;
  }
  .json-pre {
    margin: 8px 0 2px;
    padding: 8px 10px;
    border-radius: var(--radius-xs);
    background: var(--panel);
    border: 1px solid var(--border);
    overflow: auto;
    max-height: 220px;
    font-size: 12px;
    line-height: 1.45;
  }
  .live-box,
  .activity-box {
    display: grid;
    gap: 6px;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    overflow: auto;
  }
  .live-box {
    max-height: 340px;
  }
  .insp-steer {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .insp-steer-input {
    flex: 1;
    min-width: 0;
  }
  .activity-box {
    max-height: 280px;
  }
  .live-row {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    color: var(--text-2);
  }
  .live-row :global(svg) {
    flex: none;
  }
  .live-thinking,
  .live-tool {
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    background: var(--panel);
    padding: 4px 8px;
  }
  .live-thinking summary,
  .live-tool summary {
    cursor: pointer;
    user-select: none;
    list-style: none;
  }
  .live-thinking summary::-webkit-details-marker,
  .live-tool summary::-webkit-details-marker {
    display: none;
  }
  .live-tool-plain,
  .live-diff,
  .act-tool,
  .act-thinking,
  .act-progress {
    padding: 4px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    background: var(--panel);
  }
  .act-thinking {
    font-style: italic;
  }
  .act-text {
    white-space: pre-wrap;
    word-break: break-word;
    min-width: 0;
    flex: 1;
  }
  .tool-name {
    font-weight: 600;
    color: var(--text);
    flex: none;
  }
  .status-mark {
    flex: none;
    font-weight: 700;
    color: var(--text-3);
  }
  .status-mark.ok {
    color: var(--completed);
  }
  .status-mark.err {
    color: var(--failed);
  }
  .live-summary {
    flex: 1;
    min-width: 0;
  }
  .live-pre {
    margin: 6px 0 2px;
    padding: 6px 8px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--border);
    font-size: 11.5px;
    line-height: 1.45;
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 160px;
    overflow: auto;
    color: var(--text-2);
  }
  .live-pre.err-pre {
    color: var(--failed);
    background: var(--failed-bg);
    border-color: color-mix(in srgb, var(--failed) 30%, var(--border));
  }
  .diff-path {
    flex: 1;
    min-width: 0;
    color: var(--text);
  }
  .diff-add {
    color: var(--completed);
    font-weight: 600;
    flex: none;
  }
  .diff-del {
    color: var(--failed);
    font-weight: 600;
    flex: none;
  }
  .live-asst {
    padding: 6px 8px;
    border-radius: var(--radius-xs);
    background: var(--panel);
    border: 1px solid var(--border);
    font-size: 13px;
    line-height: 1.5;
  }
  .live-err {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    padding: 6px 8px;
    border: 1px solid color-mix(in srgb, var(--failed) 35%, var(--border));
    border-radius: var(--radius-xs);
    background: var(--failed-bg);
    color: var(--failed);
    font-size: 12px;
  }
  .err-code {
    font-weight: 700;
  }
  .output-box {
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    max-height: 340px;
    overflow: auto;
  }
  .stderr-box {
    display: grid;
    gap: 4px;
    padding: 8px 10px;
    border: 1px solid color-mix(in srgb, var(--failed) 30%, var(--border));
    border-radius: var(--radius-sm);
    background: var(--failed-bg);
  }
  .err-hdr {
    color: var(--failed);
  }
  .stderr-pre {
    margin: 0;
    white-space: pre-wrap;
    word-break: break-word;
    font-size: 12px;
    color: var(--failed);
    max-height: 160px;
    overflow: auto;
  }
</style>
