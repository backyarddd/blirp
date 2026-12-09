<script lang="ts">
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import { untrack } from 'svelte';
  import type { Session, SessionStatus } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { isLive } from '../status';
  import {
    HarnessStreamStore,
    formatMinSec,
    formatSubagentToolLine,
    formatTokens,
    type SubagentEntry,
  } from './stream.svelte';

  interface Props {
    subagent: SubagentEntry;
    onopen: (childSessionId: string) => void;
  }

  let { subagent, onopen }: Props = $props();

  const STOPPED_SENTINEL = 'Subagent was stopped by user.';

  const subagentId = $derived(subagent.id);
  const knownSession = $derived(app.sessionById.get(subagentId) ?? null);

  let childStream = $state.raw<HarnessStreamStore | null>(null);
  let now = $state(Date.now());
  let expandedReport = $state(false);

  let latched = $state<{
    id: string;
    status: SessionStatus | null;
    tokens: number;
    toolUses: number;
    endedAt: number | null;
    summary: string | null;
    error: string | null;
  }>({
    id: untrack(() => subagent.id),
    status: null,
    tokens: 0,
    toolUses: 0,
    endedAt: null,
    summary: null,
    error: null,
  });

  $effect(() => {
    const sid = subagentId;
    if (untrack(() => latched.id) !== sid) {
      latched = {
        id: sid,
        status: null,
        tokens: 0,
        toolUses: 0,
        endedAt: null,
        summary: null,
        error: null,
      };
      expandedReport = false;
    }
  });

  const effectiveStatus: SessionStatus = $derived.by(() => {
    if (childStream?.hasSnapshot || childStream?.conn === 'exited') return childStream.status;
    if (!isLive(subagent.status)) return subagent.status;
    if (knownSession && !isLive(knownSession.status)) return knownSession.status;
    if (latched.id === subagentId && latched.status && !isLive(latched.status)) {
      return latched.status;
    }
    return knownSession?.status ?? subagent.status;
  });

  const running = $derived(
    effectiveStatus === 'working' || effectiveStatus === 'starting' || effectiveStatus === 'waiting',
  );
  const failed = $derived(!running && effectiveStatus === 'failed');
  const stoppedByUser = $derived(
    Boolean(
      subagent.stoppedByUser ||
        knownSession?.stopped_by_user ||
        effectiveStatus === 'detached',
    ),
  );
  const stopped = $derived(!running && !failed && stoppedByUser);
  const done = $derived(!running && !failed && !stopped);

  $effect(() => {
    if (!running) return;
    now = Date.now();
    const id = setInterval(() => {
      now = Date.now();
    }, 1000);
    return () => clearInterval(id);
  });

  $effect(() => {
    const sid = subagentId;
    const active = running;
    if (!sid || !active) {
      childStream = null;
      return;
    }
    const store = untrack(() => {
      const base: Session = knownSession ?? {
        id: sid,
        project_id: '',
        machine_id: '',
        agent: `subagent:${subagent.agentType}`,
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
    if (childStream && knownSession) {
      childStream.updateSessionMeta(knownSession);
    }
  });

  interface ToolLine {
    id: string;
    verb: string;
    target: string;
  }

  const allTools: ToolLine[] = $derived.by(() => {
    if (!childStream) return [];
    const toolCallIds = new Set<string>();
    for (const it of childStream.items) {
      if (it.kind === 'tool') toolCallIds.add(it.callId);
    }
    const out: ToolLine[] = [];
    for (const it of childStream.items) {
      if (it.kind === 'tool') {
        const line = formatSubagentToolLine(it.name, it.inputPreview);
        out.push({ id: it.id, verb: line.verb, target: line.target });
      } else if (it.kind === 'file_diff' && !toolCallIds.has(it.callId)) {
        out.push({ id: it.id, verb: 'Edit', target: it.path });
      }
    }
    return out;
  });

  const recentTools = $derived(allTools.slice(-3));
  const hiddenCount = $derived(Math.max(0, allTools.length - 3));

  $effect(() => {
    const s = childStream;
    if (!s) return;
    const tokens = s.tokensIn + s.tokensOut + s.cacheRead + s.cacheWrite;
    const toolsCount = allTools.length;
    const st = s.hasSnapshot || s.conn === 'exited' ? s.status : null;
    let lastAssistant: string | null = null;
    let lastError: string | null = null;
    if (st && !isLive(st)) {
      for (let i = s.items.length - 1; i >= 0; i--) {
        const it = s.items[i];
        if (!it) continue;
        if (!lastAssistant && it.kind === 'assistant' && it.text.trim()) {
          lastAssistant = it.text.trim();
        }
        if (!lastError && it.kind === 'error' && it.message.trim()) {
          lastError = it.message.trim();
        }
        if (lastAssistant && lastError) break;
      }
    }
    untrack(() => {
      if (latched.id !== subagent.id) return;
      const nextTokens = Math.max(latched.tokens, tokens);
      const nextTools = Math.max(latched.toolUses, toolsCount);
      const nextStatus = st && !isLive(st) ? st : latched.status;
      const nextEndedAt =
        st && !isLive(st) ? (latched.endedAt ?? s.session.ended_at ?? Date.now()) : latched.endedAt;
      const nextSummary = lastAssistant ?? latched.summary;
      const nextError = lastError ?? latched.error;
      if (
        nextTokens !== latched.tokens ||
        nextTools !== latched.toolUses ||
        nextStatus !== latched.status ||
        nextEndedAt !== latched.endedAt ||
        nextSummary !== latched.summary ||
        nextError !== latched.error
      ) {
        latched = {
          id: latched.id,
          status: nextStatus,
          tokens: nextTokens,
          toolUses: nextTools,
          endedAt: nextEndedAt,
          summary: nextSummary,
          error: nextError,
        };
      }
    });
  });

  const displayDescription = $derived(
    subagent.description.trim() || knownSession?.title?.trim() || 'Subagent',
  );
  const agentTypeLabel = $derived(
    subagent.agentType.trim() || knownSession?.agent_type?.trim() || 'general',
  );

  const startedAt = $derived(subagent.startedAt || knownSession?.started_at || now);
  const endedAt = $derived(
    subagent.endedAt ??
      knownSession?.ended_at ??
      (latched.id === subagent.id ? latched.endedAt : null),
  );
  const elapsed = $derived.by(() => {
    if (running) return formatMinSec(Math.max(0, now - startedAt));
    if (endedAt !== null && endedAt >= startedAt) return formatMinSec(endedAt - startedAt);
    return formatMinSec(0);
  });

  const liveTokens = $derived.by(() => {
    const childTok = childStream
      ? childStream.tokensIn + childStream.tokensOut + childStream.cacheRead + childStream.cacheWrite
      : 0;
    const knownTok = knownSession
      ? knownSession.tokens_in +
        knownSession.tokens_out +
        knownSession.cache_read_tokens +
        knownSession.cache_write_tokens
      : 0;
    const latchedTok = latched.id === subagent.id ? latched.tokens : 0;
    return Math.max(subagent.tokensUsed, childTok, knownTok, latchedTok);
  });

  const totalToolUses = $derived(
    Math.max(subagent.toolUses, allTools.length, latched.id === subagent.id ? latched.toolUses : 0),
  );

  const reportText = $derived.by(() => {
    const subRaw = subagent.summary?.trim() ?? '';
    const subClean = subRaw === STOPPED_SENTINEL ? '' : subRaw;
    const latchedRaw = latched.id === subagent.id ? (latched.summary?.trim() ?? '') : '';
    const latchedClean = latchedRaw === STOPPED_SENTINEL ? '' : latchedRaw;
    return latchedClean.length > subClean.length ? latchedClean : subClean;
  });
  const canExpandReport = $derived(reportText.length > 220 || reportText.includes('\n'));

  const errorText = $derived(
    subagent.error?.trim() ||
      (latched.id === subagent.id ? latched.error?.trim() : '') ||
      'Subagent failed.',
  );
</script>

<div class="sub-block">
  <button type="button" class="sub-hdr" onclick={() => onopen(subagent.id)}>
    <span class="glyph-col">
      {#if running}
        <span class="glyph dot pulse" aria-label="Running"></span>
      {:else if done}
        <span class="glyph ok" aria-label="Done">✓</span>
      {:else if failed}
        <span class="glyph fail" aria-label="Failed">×</span>
      {:else}
        <span class="glyph stopped" aria-label="Stopped"></span>
      {/if}
    </span>
    <span class="desc ellipsis">{displayDescription}</span>
    <span class="meta mono num ellipsis">
      {agentTypeLabel} · {elapsed}{#if liveTokens > 0} · {formatTokens(liveTokens)} tok{/if}{#if done && totalToolUses > 0} · {totalToolUses} {totalToolUses === 1 ? 'tool use' : 'tool uses'}{/if}
    </span>
    <ChevronRight size={13} class="chev" aria-hidden="true" />
  </button>

  {#if running}
    {#if recentTools.length > 0 || hiddenCount > 0}
      <div class="sub-body">
        {#each recentTools as tool (tool.id)}
          <div class="tool-line mono ellipsis">
            <span class="tree-branch" aria-hidden="true">└</span>
            <span class="verb">{tool.verb}</span>{#if tool.target}{' '}<span class="target">{tool.target}</span>{/if}
          </div>
        {/each}
        {#if hiddenCount > 0}
          <div class="more-tools mono">
            +{hiddenCount} more tool {hiddenCount === 1 ? 'use' : 'uses'}
          </div>
        {/if}
      </div>
    {/if}
  {:else if done}
    {#if reportText}
      <div class="sub-body">
        <div class="report" class:clamped={!expandedReport}>{reportText}</div>
        {#if canExpandReport}
          <button
            type="button"
            class="show-toggle"
            onclick={() => (expandedReport = !expandedReport)}
          >
            {expandedReport ? 'Show less' : 'Show more'}
          </button>
        {/if}
      </div>
    {/if}
  {:else if failed}
    <div class="sub-body">
      <div class="fail-msg">{errorText}</div>
    </div>
  {:else if stopped}
    <div class="sub-body">
      <div class="stopped-msg">Stopped by you. Partial transcript kept.</div>
    </div>
  {/if}
</div>

<style>
  .sub-block {
    margin: 6px 0;
    padding: 2px 0;
  }

  .sub-hdr {
    display: flex;
    align-items: center;
    gap: 6px;
    width: 100%;
    padding: 3px 4px;
    margin: 0 -4px;
    border: 0;
    border-radius: var(--radius-xs);
    background: transparent;
    text-align: left;
    cursor: pointer;
  }

  .sub-hdr:hover {
    background: var(--panel-2);
  }

  .glyph-col {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 14px;
    flex: none;
  }

  .glyph.dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: var(--accent);
  }

  .glyph.dot.pulse {
    animation: sub-pulse 1.6s ease-in-out infinite;
  }

  .glyph.ok {
    color: var(--completed);
    font-size: 12px;
    font-weight: 600;
    line-height: 1;
  }

  .glyph.fail {
    color: var(--failed);
    font-size: 14px;
    font-weight: 600;
    line-height: 1;
  }

  .glyph.stopped {
    width: 7px;
    height: 7px;
    border-radius: 1.5px;
    background: var(--text-3);
  }

  .desc {
    font-size: 13.5px;
    font-weight: 600;
    color: var(--text);
    flex: 0 1 auto;
    min-width: 0;
  }

  .meta {
    font-size: 12px;
    color: var(--text-3);
    flex: 0 1 auto;
    min-width: 0;
  }

  .sub-hdr :global(.chev) {
    margin-left: auto;
    flex: none;
    color: var(--text-3);
    opacity: 0.65;
  }

  .sub-hdr:hover :global(.chev) {
    color: var(--text-2);
    opacity: 1;
  }

  .sub-body {
    margin-left: 20px;
    margin-top: 4px;
  }

  .tool-line {
    font-size: 12px;
    line-height: 1.55;
    color: var(--text-3);
  }

  .tree-branch {
    color: var(--text-3);
    opacity: 0.65;
    margin-right: 4px;
  }

  .verb {
    color: var(--text-2);
    font-weight: 500;
  }

  .target {
    color: var(--text-3);
  }

  .more-tools {
    font-size: 11.5px;
    line-height: 1.5;
    color: var(--text-3);
    opacity: 0.8;
    padding-left: 14px;
  }

  .report {
    font-size: 13px;
    line-height: 1.5;
    color: var(--text-2);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .report.clamped {
    display: -webkit-box;
    -webkit-line-clamp: 3;
    line-clamp: 3;
    -webkit-box-orient: vertical;
    overflow: hidden;
  }

  .show-toggle {
    margin-top: 3px;
    padding: 0;
    border: 0;
    background: transparent;
    color: var(--text-3);
    font-size: 12px;
    font-weight: 500;
    cursor: pointer;
  }

  .show-toggle:hover {
    color: var(--text);
  }

  .fail-msg {
    font-size: 13px;
    line-height: 1.5;
    color: var(--failed);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .stopped-msg {
    font-size: 13px;
    line-height: 1.5;
    color: var(--text-3);
  }

  @keyframes sub-pulse {
    0%,
    100% {
      opacity: 1;
      transform: scale(1);
    }
    50% {
      opacity: 0.35;
      transform: scale(0.8);
    }
  }
</style>
