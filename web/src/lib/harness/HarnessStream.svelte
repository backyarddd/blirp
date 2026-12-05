<script lang="ts">
  import ArrowDown from '@lucide/svelte/icons/arrow-down';
  import ArrowLeft from '@lucide/svelte/icons/arrow-left';
  import Bot from '@lucide/svelte/icons/bot';
  import Check from '@lucide/svelte/icons/check';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import FileCode from '@lucide/svelte/icons/file-code';
  import Folder from '@lucide/svelte/icons/folder';
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import MessageSquare from '@lucide/svelte/icons/message-square';
  import RotateCcw from '@lucide/svelte/icons/rotate-ccw';
  import Send from '@lucide/svelte/icons/send';
  import ShieldAlert from '@lucide/svelte/icons/shield-alert';
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import Split from '@lucide/svelte/icons/split';
  import TerminalIcon from '@lucide/svelte/icons/terminal';
  import X from '@lucide/svelte/icons/x';
  import { tick } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { api, errorMessage } from '../api/client';
  import type { ApprovalDecision, JsonValue, PendingApproval, Session, SessionStatus } from '../api/types.gen';
  import { app } from '../app.svelte';
  import Markdown from '../components/Markdown.svelte';
  import { dialogs } from '../dialogs.svelte';
  import { formatJsonHighlighted, highlightCode, highlightLine, langFromPath } from '../highlight';
  import { sessionOps } from '../manage';
  import { href } from '../router';
  import { navigate } from '../router.svelte';
  import { isLive } from '../status';
  import { formatTime } from '../time';
  import { ansiClasses, ansiInlineStyle, parseAnsi } from './ansi';
  import {
    baseName,
    extractMediaPaths,
    fetchSessionMedia,
    mediaKindFromPath,
    parseInlineImageTokens,
  } from './media';
  import MediaCard from './MediaCard.svelte';
  import type { LightboxItem } from './MediaLightbox.svelte';
  import SubagentCard from './SubagentCard.svelte';
  import {
    extractShellCommand,
    formatDurationMs,
    formatTokens,
    isSubagentTool,
    summarizeInput,
    type HarnessStreamStore,
    type StreamItem,
    type SubagentEntry,
  } from './stream.svelte';

  interface Props {
    session: Session;
    stream: HarnessStreamStore;
    verbose: boolean;
    compact?: boolean;
    focused?: boolean;
    showAgentsBar: boolean;
    oncloseagentsbar: () => void;
    onreverted?: (restoredPrompt?: string) => void;
    onopenmedia?: (item: LightboxItem) => void;
    onquickprompt?: (prompt: string) => void;
    oninspectsubagent?: (subId: string) => void;
  }

  let {
    session,
    stream,
    verbose,
    compact = false,
    focused = true,
    showAgentsBar,
    oncloseagentsbar,
    onreverted,
    onopenmedia,
    onquickprompt,
    oninspectsubagent,
  }: Props = $props();

  const QUICK_PROMPTS: readonly string[] = [
    'Explain this codebase architecture',
    'Review uncommitted git changes',
    'Run tests and diagnose failures',
    'Find recent TODOs or edge cases',
  ];

  function onAssistantClick(e: MouseEvent): void {
    const target = e.target as HTMLElement | null;
    if (target && target.tagName === 'IMG') {
      const img = target as HTMLImageElement;
      if (img.src) {
        e.preventDefault();
        onopenmedia?.({
          url: img.src,
          path: img.getAttribute('src') ?? img.src,
          alt: img.alt || 'Image',
          kind: 'image',
        });
      }
    }
  }

  let scrollEl: HTMLDivElement | undefined = $state();
  let innerEl: HTMLDivElement | undefined = $state();
  let pinnedToBottom = $state(true);
  let lastClientHeight = 0;
  let lastScrollHeight = 0;
  let lastScrollTop = 0;

  const expandedThinking = new SvelteSet<string>();
  const collapsedThinking = new SvelteSet<string>();
  const expandedTools = new SvelteSet<string>();
  const expandedShells = new SvelteSet<string>();
  const expandedGroups = new SvelteSet<string>();
  const expandedCompactions = new SvelteSet<string>();

  let denyNotes: Record<string, string> = $state({});
  let answerNotes: Record<string, string> = $state({});
  let revertingId: string | null = $state(null);
  let rewindMenuId: string | null = $state(null);
  let rewinding = $state(false);

  // Live ticker for active thinking duration.
  let now = $state(Date.now());
  const hasActiveThinking = $derived(
    stream.visibleItems.some((it) => it.kind === 'thinking' && !it.done),
  );
  $effect(() => {
    if (!hasActiveThinking) return;
    now = Date.now();
    const id = setInterval(() => {
      now = Date.now();
    }, 200);
    return () => clearInterval(id);
  });

  // Group consecutive read/search tool calls in compact mode.
  type ToolItem = Extract<StreamItem, { kind: 'tool' }>;
  type RenderEntry =
    | { kind: 'item'; item: StreamItem }
    | { kind: 'tool_group'; id: string; tools: ToolItem[] };

  const subagentById = $derived.by(() => {
    const map = new Map<string, SubagentEntry>();
    for (const s of stream.subagents) map.set(s.id, s);
    return map;
  });

  const subagentByCallId = $derived.by(() => {
    const map = new Map<string, SubagentEntry>();
    for (const s of stream.subagents) {
      if (s.toolCallId) map.set(s.toolCallId, s);
    }
    return map;
  });

  const toolItemByCallId = $derived.by(() => {
    const map = new Map<string, ToolItem>();
    for (const it of stream.items) {
      if (it.kind === 'tool') map.set(it.callId, it);
    }
    return map;
  });

  // Hide raw `spawn_subagent` tool rows when a dedicated session SubagentCard exists for that call.
  const hiddenSpawnCallIds = $derived.by(() => {
    const set = new Set<string>();
    for (const s of stream.subagents) {
      if (s.kind === 'session' && s.toolCallId) set.add(s.toolCallId);
    }
    return set;
  });

  const entries: RenderEntry[] = $derived.by(() => {
    const raw = stream.visibleItems.filter(
      (it) => !(it.kind === 'tool' && it.name === 'spawn_subagent' && hiddenSpawnCallIds.has(it.callId)),
    );
    if (verbose) return raw.map((item) => ({ kind: 'item', item }));

    const out: RenderEntry[] = [];
    let buf: ToolItem[] = [];
    const flush = (): void => {
      if (buf.length === 0) return;
      if (buf.length === 1) {
        out.push({ kind: 'item', item: buf[0]! });
      } else {
        out.push({ kind: 'tool_group', id: `grp-${buf[0]!.id}`, tools: buf });
      }
      buf = [];
    };

    for (const item of raw) {
      if (item.kind === 'tool' && (item.category === 'read' || item.category === 'search')) {
        buf.push(item);
      } else {
        flush();
        out.push({ kind: 'item', item });
      }
    }
    flush();
    return out;
  });

  function groupSummary(tools: readonly ToolItem[]): string {
    let reads = 0;
    let searches = 0;
    for (const t of tools) {
      if (t.category === 'read') reads++;
      else searches++;
    }
    const parts: string[] = [];
    if (reads > 0) parts.push(`Read ${reads} ${reads === 1 ? 'file' : 'files'}`);
    if (searches > 0) parts.push(`Search ${searches} ${searches === 1 ? 'query' : 'queries'}`);
    return parts.join(' · ');
  }

  function pinNow(el: HTMLDivElement): void {
    el.scrollTop = el.scrollHeight;
    lastClientHeight = el.clientHeight;
    lastScrollHeight = el.scrollHeight;
    lastScrollTop = el.scrollTop;
  }

  function onScroll(): void {
    const el = scrollEl;
    if (!el) return;
    const geomChanged =
      el.clientHeight !== lastClientHeight || el.scrollHeight !== lastScrollHeight;
    const scrolledUp = el.scrollTop < lastScrollTop - 1;
    lastClientHeight = el.clientHeight;
    lastScrollHeight = el.scrollHeight;
    lastScrollTop = el.scrollTop;

    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    if (pinnedToBottom && geomChanged && !scrolledUp) {
      pinNow(el);
      return;
    }
    pinnedToBottom = distance < 48;
  }

  export function scrollToBottom(): void {
    pinnedToBottom = true;
    if (!scrollEl) return;
    pinNow(scrollEl);
    requestAnimationFrame(() => {
      if (scrollEl && pinnedToBottom) {
        pinNow(scrollEl);
      }
    });
  }

  // Keep pinned to bottom when new stream content or approvals arrive.
  $effect(() => {
    void stream.visibleItems;
    void stream.pendingApprovals.length;
    if (pinnedToBottom && scrollEl) {
      requestAnimationFrame(() => {
        if (scrollEl && pinnedToBottom) {
          pinNow(scrollEl);
        }
      });
    }
  });

  // Keep pinned to bottom when either the stream viewport or its inner content resizes
  // (e.g., composer/queue/attachments height changes, markdown/image loads, thinking collapse).
  $effect(() => {
    const el = scrollEl;
    const inner = innerEl;
    if (!el || typeof ResizeObserver === 'undefined') return;
    lastClientHeight = el.clientHeight;
    lastScrollHeight = el.scrollHeight;
    lastScrollTop = el.scrollTop;
    const ro = new ResizeObserver(() => {
      if (pinnedToBottom) {
        pinNow(el);
      } else {
        lastClientHeight = el.clientHeight;
        lastScrollHeight = el.scrollHeight;
        lastScrollTop = el.scrollTop;
      }
    });
    ro.observe(el);
    if (inner) ro.observe(inner);
    return () => ro.disconnect();
  });

  function toggleSet(set: SvelteSet<string>, id: string): void {
    if (set.has(id)) set.delete(id);
    else set.add(id);
  }

  function isThinkingOpen(id: string, done: boolean): boolean {
    return done ? expandedThinking.has(id) : !collapsedThinking.has(id);
  }

  function toggleThinking(id: string, done: boolean): void {
    if (done) toggleSet(expandedThinking, id);
    else toggleSet(collapsedThinking, id);
  }

  async function openInlineImage(path: string, alt: string): Promise<void> {
    const url = await fetchSessionMedia(session.id, path);
    if (url) {
      onopenmedia?.({ url, path, alt, kind: 'image' });
    }
  }

  function attachmentAlt(attachments: readonly string[], idx: number): string {
    const att = attachments[idx] ?? '';
    if (mediaKindFromPath(att) !== 'image') return baseName(att);
    let imgNum = 0;
    for (let i = 0; i <= idx; i++) {
      if (mediaKindFromPath(attachments[i] ?? '') === 'image') imgNum++;
    }
    return `#${imgNum} · ${baseName(att)}`;
  }

  async function focusToolSubagent(callId: string): Promise<void> {
    for (const entry of entries) {
      if (entry.kind === 'tool_group') {
        const match = entry.tools.find((t) => t.callId === callId);
        if (match) {
          expandedGroups.add(entry.id);
          expandedTools.add(match.id);
          break;
        }
      } else if (entry.item.kind === 'tool' && entry.item.callId === callId) {
        expandedTools.add(entry.item.id);
        break;
      }
    }
    await tick();
    const escaped =
      typeof CSS !== 'undefined' && typeof CSS.escape === 'function'
        ? CSS.escape(callId)
        : callId.replace(/"/g, '\\"');
    const el = scrollEl?.querySelector<HTMLElement>(`[data-call-id="${escaped}"]`);
    if (el) {
      pinnedToBottom = false;
      el.scrollIntoView({ behavior: 'smooth', block: 'center' });
    }
  }

  export async function focusToolCall(callId: string): Promise<void> {
    await focusToolSubagent(callId);
  }

  function resolveSubagentStatus(
    streamStatus: SessionStatus,
    knownStatus?: SessionStatus,
  ): SessionStatus {
    // Prefer terminal status on stream entry if `app.sessionById` hasn't caught up yet;
    // prefer terminal known status if session updated outside stream.
    if (!isLive(streamStatus)) return streamStatus;
    if (knownStatus && !isLive(knownStatus)) return knownStatus;
    return knownStatus ?? streamStatus;
  }

  function detectToolOutputLang(output: string, inputPreview: JsonValue): string | null {
    if (inputPreview && typeof inputPreview === 'object' && !Array.isArray(inputPreview)) {
      const obj = inputPreview as Record<string, JsonValue>;
      const pathVal =
        typeof obj.path === 'string'
          ? obj.path
          : typeof obj.file_path === 'string'
            ? obj.file_path
            : null;
      if (pathVal) {
        const lang = langFromPath(pathVal);
        if (lang) return lang;
      }
    }
    const trimmed = output.trim();
    if ((trimmed.startsWith('{') || trimmed.startsWith('[')) && output.length <= 65536) {
      try {
        JSON.parse(trimmed);
        return 'json';
      } catch {
        // Fall back to escaped text.
      }
    }
    return null;
  }

  const READ_LINE_NUM_RE = /^(\s*\d+(?:→|\t))(.*)$/;

  function highlightToolOutput(output: string, inputPreview: JsonValue): string {
    const lang = detectToolOutputLang(output, inputPreview);
    if (!lang) {
      return highlightCode(output, null, true).html;
    }
    // Claude Code `Read` tool prefixes lines with `   12→...` or `   12\t...`.
    // Strip the prefix per line before tokenizing so syntax highlighting still works.
    const lines = output.split('\n');
    const numbered = lines.length > 0 && lines.slice(0, 5).every((l) => !l || READ_LINE_NUM_RE.test(l));
    if (numbered) {
      return lines
        .map((line) => {
          const m = READ_LINE_NUM_RE.exec(line);
          if (!m) return highlightLine(line, lang);
          const prefix = m[1]!.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;');
          return `<span class="hljs-comment">${prefix}</span>${highlightLine(m[2]!, lang)}`;
        })
        .join('\n');
    }
    return highlightCode(output, lang).html;
  }

  function shellDisplayOutput(item: ToolItem): {
    text: string;
    truncated: boolean;
    totalLines: number;
  } {
    const raw = item.output;
    if (!raw) return { text: '', truncated: false, totalLines: 0 };
    const lines = raw.replace(/\r\n/g, '\n').split('\n');
    if (item.finished && lines.length > 10 && !expandedShells.has(item.id)) {
      return {
        text: lines.slice(-10).join('\n'),
        truncated: true,
        totalLines: lines.length,
      };
    }
    return { text: raw, truncated: false, totalLines: lines.length };
  }

  function exitLabel(item: ToolItem): string {
    if (!item.finished) return 'running…';
    if (item.summary && /^exit\s+-?\d+/i.test(item.summary.trim())) return item.summary.trim();
    return item.ok ? 'exit 0' : 'exit 1';
  }

  async function revertCheckpoint(checkpointId: string, path: string): Promise<void> {
    const ok = await dialogs.confirm({
      title: `Revert ${path}?`,
      body: `Restore ${path} to its state before this edit checkpoint?`,
      confirm: 'Revert file',
      danger: true,
    });
    if (!ok) return;
    revertingId = checkpointId;
    try {
      const res = await api.sessions.revert(session.id, { checkpoint_id: checkpointId });
      stream.markReverted(checkpointId);
      app.toast(
        res.restored ? `Reverted ${res.path}` : `Removed newly created ${res.path}`,
        'info',
      );
      onreverted?.();
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not revert ${path}: ${errorMessage(e)}`);
    } finally {
      revertingId = null;
    }
  }

  async function rewindTo(
    turnSeq: number,
    opts: { restore_code: boolean; restore_chat: boolean; fork: boolean },
  ): Promise<void> {
    if (rewinding) return;
    rewinding = true;
    rewindMenuId = null;
    const restoredPrompt = opts.restore_chat
      ? stream.items.find(
          (it): it is Extract<StreamItem, { kind: 'user' }> =>
            it.kind === 'user' && it.turnSeq === turnSeq && it.text.trim().length > 0,
        )?.text
      : undefined;
    try {
      const res = await api.sessions.rewind(session.id, {
        target_turn_seq: turnSeq,
        restore_code: opts.restore_code,
        restore_chat: opts.restore_chat,
        fork: opts.fork,
      });
      if (res.forked_session) {
        app.upsertSession(res.forked_session);
        app.toast(`Forked session from turn #${turnSeq}`, 'info');
        navigate(href.sessions(res.forked_session.id));
      } else {
        const parts: string[] = [];
        if (res.restored_files.length > 0) {
          parts.push(`restored ${res.restored_files.length} ${res.restored_files.length === 1 ? 'file' : 'files'}`);
        }
        if (res.removed_turns > 0) {
          parts.push(`removed ${res.removed_turns} ${res.removed_turns === 1 ? 'turn' : 'turns'}`);
        }
        app.toast(
          parts.length > 0 ? `Rewound to turn #${turnSeq} (${parts.join(' · ')})` : `Rewound to turn #${turnSeq}`,
          'info',
        );
        onreverted?.(restoredPrompt);
      }
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not rewind: ${errorMessage(e)}`);
    } finally {
      rewinding = false;
    }
  }

  function submitAnswer(approval: PendingApproval): void {
    const answer = (answerNotes[approval.request_id] ?? '').trim();
    if (!answer) return;
    stream.respondApproval(approval.request_id, 'allow_once', answer);
    if (approval.request_id in answerNotes) {
      const next = { ...answerNotes };
      delete next[approval.request_id];
      answerNotes = next;
    }
  }

  function decide(approval: PendingApproval, decision: ApprovalDecision): void {
    const note = denyNotes[approval.request_id]?.trim() || null;
    stream.approve(approval.request_id, decision, decision === 'deny' ? note : null);
    if (approval.request_id in denyNotes) {
      const next = { ...denyNotes };
      delete next[approval.request_id];
      denyNotes = next;
    }
  }

  // Tactile y/a/n keyboard shortcuts when an approval is pending and focus isn't in an input.
  $effect(() => {
    if (compact || !focused || !app.control || stream.readonly || stream.pendingApprovals.length === 0) return;
    const onKey = (e: KeyboardEvent): void => {
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      const t = e.target as HTMLElement | null;
      if (t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.isContentEditable)) return;
      if (t?.closest('[role="dialog"], dialog[open]') || document.querySelector('[role="dialog"], dialog[open]')) {
        return;
      }
      const first = stream.pendingApprovals[0];
      if (!first || first.tool === 'ask_user') return;
      if (e.key === 'y') {
        e.preventDefault();
        decide(first, 'allow_once');
      } else if (e.key === 'a') {
        e.preventDefault();
        decide(first, 'allow_session');
      } else if (e.key === 'n') {
        e.preventDefault();
        decide(first, 'deny');
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  });

  const parentSession = $derived(
    session.parent_session_id ? app.sessionById.get(session.parent_session_id) : undefined,
  );

  function onWindowKeydown(e: KeyboardEvent): void {
    if (e.key === 'Escape' && rewindMenuId !== null) {
      rewindMenuId = null;
    }
  }

  function onWindowPointerDown(e: PointerEvent): void {
    if (rewindMenuId === null) return;
    const t = e.target instanceof Element ? e.target : null;
    if (!t || !t.closest('.rewind-anchor')) {
      rewindMenuId = null;
    }
  }
</script>

<svelte:window onkeydown={onWindowKeydown} onpointerdown={onWindowPointerDown} />

<div class="stream-wrap" class:compact>
  {#if showAgentsBar}
    <div class="agents-bar" role="region" aria-label="Agent stack">
      <div class="agents-left">
        <Bot size={13} aria-hidden="true" />
        <span class="mono small">Agents</span>
        {#if session.parent_session_id}
          <button
            type="button"
            class="agent-chip"
            onclick={() => navigate(href.sessions(session.parent_session_id!))}
          >
            <ArrowLeft size={11} aria-hidden="true" />
            <span>{parentSession?.title ?? 'Parent session'}</span>
          </button>
        {/if}
        {#if stream.subagents.length === 0}
          <span class="faint small">No child subagents spawned yet.</span>
        {:else}
          {#each stream.subagents as sub (sub.id)}
            {@const known = sub.kind === 'session' ? app.sessionById.get(sub.id) : undefined}
            {@const status = resolveSubagentStatus(sub.status, known?.status)}
            {@const lastAct = sub.activity?.[sub.activity.length - 1]}
            {@const actLabel = lastAct
              ? (lastAct.toolName ??
                (lastAct.kind === 'thinking'
                  ? 'thinking'
                  : lastAct.text.trim().slice(0, 28) || 'working'))
              : null}
            {@const modelHint = sub.model ?? known?.model_id ?? null}
            {@const baseTitle = oninspectsubagent
              ? `Inspect subagent: ${known?.title ?? sub.role}`
              : sub.kind === 'tool'
                ? `Jump to subagent call: ${sub.role}`
                : `Open subagent session: ${known?.title ?? sub.role}`}
            <button
              type="button"
              class="agent-chip"
              title={modelHint ? `${baseTitle} (${modelHint})` : baseTitle}
              onclick={() => {
                if (oninspectsubagent) {
                  oninspectsubagent(sub.id);
                } else if (sub.kind === 'tool' && sub.toolCallId) {
                  void focusToolSubagent(sub.toolCallId);
                } else {
                  navigate(href.sessions(sub.id));
                }
              }}
            >
              <span class="sub-dot st-{status}"></span>
              <span class="ellipsis">{known?.title ?? sub.role}</span>
              {#if status === 'working' && actLabel}
                <span class="sub-act faint mono ellipsis">· {actLabel}</span>
              {/if}
            </button>
          {/each}
        {/if}
      </div>
      <button type="button" class="icon-btn sm" aria-label="Hide agents bar" onclick={oncloseagentsbar}>
        <X size={13} />
      </button>
    </div>
  {/if}

  <div class="stream" bind:this={scrollEl} onscroll={onScroll} role="log" aria-live="polite" aria-label="Execution stream">
    <div class="stream-inner" bind:this={innerEl}>
      {#if entries.length === 0}
        <div class="welcome">
          <div class="welcome-icon" aria-hidden="true">
            <Sparkles size={20} />
          </div>
          <div class="welcome-head">
            <h2 class="welcome-title">{stream.modelId || session.model_id || 'Native Harness'}</h2>
            {#if stream.providerId || session.provider_id}
              <span class="provider-pill">{stream.providerId || session.provider_id}</span>
            {/if}
          </div>
          <div class="welcome-meta">
            <span class="meta-chip" title={session.cwd}>
              <Folder size={12} aria-hidden="true" />
              <span class="ellipsis">{session.cwd}</span>
            </span>
            {#if session.branch}
              <span class="meta-chip" title="Branch: {session.branch}">
                <GitBranch size={12} aria-hidden="true" />
                <span class="ellipsis">{session.branch}</span>
              </span>
            {/if}
          </div>
          {#if app.control && !stream.readonly}
            <div class="quick-grid">
              {#each QUICK_PROMPTS as prompt (prompt)}
                <button
                  type="button"
                  class="quick-card"
                  disabled={!isLive(stream.status)}
                  onclick={() => onquickprompt?.(prompt)}
                >
                  <span>{prompt}</span>
                </button>
              {/each}
            </div>
          {/if}
          <p class="welcome-hint">
            Type <code class="mono">/</code> for slash commands or <code class="mono">@</code> to reference project files.
          </p>
        </div>
      {:else}
      {#each entries as entry (entry.kind === 'item' ? entry.item.id : entry.id)}
        {#if entry.kind === 'tool_group'}
          {@const open = expandedGroups.has(entry.id)}
          {@const running = entry.tools.some((t) => !t.finished)}
          <div class="tool-group">
            <button
              type="button"
              class="tool-row"
              aria-expanded={open}
              onclick={() => toggleSet(expandedGroups, entry.id)}
            >
              {#if open}<ChevronDown size={13} />{:else}<ChevronRight size={13} />{/if}
              <span class="tool-dot" class:running class:ok={!running && entry.tools.every((t) => t.ok !== false)}></span>
              <span class="mono tool-summary">{groupSummary(entry.tools)}</span>
              <span class="spacer"></span>
              <span class="faint mono num small">{entry.tools.length} ops</span>
            </button>
            {#if open}
              <div class="group-children">
                {#each entry.tools as t (t.id)}
                  {@const tOpen = expandedTools.has(t.id)}
                  <div class="tool-block" data-call-id={t.callId}>
                    <button
                      type="button"
                      class="tool-row sub"
                      aria-expanded={tOpen}
                      onclick={() => toggleSet(expandedTools, t.id)}
                    >
                      {#if tOpen}<ChevronDown size={12} />{:else}<ChevronRight size={12} />{/if}
                      <span class="tool-dot" class:running={!t.finished} class:ok={t.ok === true} class:fail={t.ok === false}></span>
                      <span class="mono tool-name">{t.name}</span>
                      <span class="mono faint ellipsis">{summarizeInput(t.inputPreview)}</span>
                      <span class="spacer"></span>
                      {#if t.summary}<span class="faint mono small ellipsis max-sum">{t.summary}</span>{/if}
                      {#if t.durationMs !== null}<span class="faint mono num small">{formatDurationMs(t.durationMs)}</span>{/if}
                    </button>
                    {#if tOpen}
                      <div class="tool-detail mono">
                        {#if t.inputPreview !== null}
                          <pre class="detail-pre hljs">{@html formatJsonHighlighted(t.inputPreview)}</pre>
                        {/if}
                        {#if t.output}
                          <pre class="detail-pre out hljs">{@html highlightToolOutput(t.output, t.inputPreview)}</pre>
                        {/if}
                      </div>
                    {/if}
                  </div>
                {/each}
              </div>
            {/if}
          </div>
        {:else if entry.item.kind === 'user'}
          {@const u = entry.item}
          {@const segments = parseInlineImageTokens(u.text, u.attachments)}
          <div class="user-prompt">
            <div class="user-head">
              <span class="user-text">{#each segments as seg, segIdx (segIdx)}{#if seg.kind === 'text'}{seg.text}{:else if seg.path}<button type="button" class="inline-img-pill mono" title="Preview {seg.label} ({baseName(seg.path)})" onclick={() => void openInlineImage(seg.path!, `${seg.label} · ${baseName(seg.path!)}`)}>{seg.label}</button>{:else}<span class="inline-img-pill mono muted">{seg.label}</span>{/if}{/each}</span>
              {#if app.control && !stream.readonly && u.turnSeq >= 0}
                <div class="rewind-anchor">
                  <button
                    type="button"
                    class="turn-rewind-btn mono"
                    disabled={rewinding}
                    aria-expanded={rewindMenuId === u.id}
                    title="Rewind or fork from turn #{u.turnSeq}"
                    onclick={() => (rewindMenuId = rewindMenuId === u.id ? null : u.id)}
                  >
                    <RotateCcw size={11} aria-hidden="true" />Rewind
                  </button>
                  {#if rewindMenuId === u.id}
                    <div class="rewind-pop card" role="menu" aria-label="Rewind options">
                      <button
                        type="button"
                        role="menuitem"
                        class="rewind-opt"
                        disabled={rewinding}
                        onclick={() => void rewindTo(u.turnSeq, { restore_code: true, restore_chat: true, fork: false })}
                      >
                        <RotateCcw size={12} aria-hidden="true" />
                        <span>Restore code + chat</span>
                      </button>
                      <button
                        type="button"
                        role="menuitem"
                        class="rewind-opt"
                        disabled={rewinding}
                        onclick={() => void rewindTo(u.turnSeq, { restore_code: true, restore_chat: false, fork: false })}
                      >
                        <FileCode size={12} aria-hidden="true" />
                        <span>Restore code only</span>
                      </button>
                      <button
                        type="button"
                        role="menuitem"
                        class="rewind-opt"
                        disabled={rewinding}
                        onclick={() => void rewindTo(u.turnSeq, { restore_code: false, restore_chat: false, fork: true })}
                      >
                        <Split size={12} aria-hidden="true" />
                        <span>Fork from here</span>
                      </button>
                    </div>
                  {/if}
                </div>
              {/if}
              <span class="ts mono faint">{formatTime(u.ts)}</span>
            </div>
            {#if u.attachments.length > 0}
              <div class="attach-row">
                {#each u.attachments as att, attIdx (att + ':' + attIdx)}
                  <MediaCard
                    sessionId={session.id}
                    path={att}
                    alt={attachmentAlt(u.attachments, attIdx)}
                    onopen={(it) => onopenmedia?.(it)}
                  />
                {/each}
              </div>
            {/if}
          </div>
        {:else if entry.item.kind === 'thinking'}
          {@const th = entry.item}
          {@const open = isThinkingOpen(th.id, th.done)}
          {@const elapsedMs = th.done ? (th.durationMs ?? 0) : Math.max(0, now - th.ts)}
          <div class="thinking-block" class:live={!th.done}>
            <button
              type="button"
              class="thinking-toggle mono"
              aria-expanded={open}
              onclick={() => toggleThinking(th.id, th.done)}
            >
              {#if open}<ChevronDown size={12} />{:else}<ChevronRight size={12} />{/if}
              {#if th.done}
                <span>Thought for {formatDurationMs(elapsedMs)}</span>
              {:else}
                <span class="thinking-live">Thinking… {formatDurationMs(elapsedMs)}</span>
              {/if}
            </button>
            {#if open && th.text}
              <pre class="thinking-body mono">{th.text}</pre>
            {/if}
          </div>
        {:else if entry.item.kind === 'assistant'}
          {@const asst = entry.item}
          {@const mediaRefs = extractMediaPaths(asst.text)}
          <!-- svelte-ignore a11y_click_events_have_key_events -->
          <!-- svelte-ignore a11y_no_static_element_interactions -->
          <div class="assistant-block" onclick={onAssistantClick}>
            {#if app.control && !stream.readonly && asst.turnSeq >= 0}
              <div class="asst-tools">
                <div class="rewind-anchor">
                  <button
                    type="button"
                    class="turn-rewind-btn mono"
                    disabled={rewinding}
                    aria-expanded={rewindMenuId === asst.id}
                    title="Rewind or fork from turn #{asst.turnSeq}"
                    onclick={(e) => {
                      e.stopPropagation();
                      rewindMenuId = rewindMenuId === asst.id ? null : asst.id;
                    }}
                  >
                    <RotateCcw size={11} aria-hidden="true" />Rewind
                  </button>
                  {#if rewindMenuId === asst.id}
                    <div class="rewind-pop card" role="menu" aria-label="Rewind options">
                      <button
                        type="button"
                        role="menuitem"
                        class="rewind-opt"
                        disabled={rewinding}
                        onclick={(e) => {
                          e.stopPropagation();
                          void rewindTo(asst.turnSeq, { restore_code: true, restore_chat: true, fork: false });
                        }}
                      >
                        <RotateCcw size={12} aria-hidden="true" />
                        <span>Restore code + chat</span>
                      </button>
                      <button
                        type="button"
                        role="menuitem"
                        class="rewind-opt"
                        disabled={rewinding}
                        onclick={(e) => {
                          e.stopPropagation();
                          void rewindTo(asst.turnSeq, { restore_code: true, restore_chat: false, fork: false });
                        }}
                      >
                        <FileCode size={12} aria-hidden="true" />
                        <span>Restore code only</span>
                      </button>
                      <button
                        type="button"
                        role="menuitem"
                        class="rewind-opt"
                        disabled={rewinding}
                        onclick={(e) => {
                          e.stopPropagation();
                          void rewindTo(asst.turnSeq, { restore_code: false, restore_chat: false, fork: true });
                        }}
                      >
                        <Split size={12} aria-hidden="true" />
                        <span>Fork from here</span>
                      </button>
                    </div>
                  {/if}
                </div>
              </div>
            {/if}
            <Markdown source={asst.text} />
            {#if mediaRefs.length > 0}
              <div class="media-gallery">
                {#each mediaRefs as mr (mr.path)}
                  <MediaCard
                    sessionId={session.id}
                    path={mr.path}
                    alt={mr.alt}
                    hideIfMissing
                    onopen={(it) => onopenmedia?.(it)}
                  />
                {/each}
              </div>
            {/if}
          </div>
        {:else if entry.item.kind === 'file_diff'}
          {@const diff = entry.item}
          {@const diffLang = langFromPath(diff.path)}
          <section class="diff-card" class:reverted={diff.reverted} aria-label="File diff {diff.path}">
            <header class="diff-head">
              <FileCode size={13} class="faint" aria-hidden="true" />
              <span class="mono diff-path ellipsis" title={diff.path}>{diff.path}</span>
              <span class="diff-stats mono num">
                <span class="add">+{diff.linesAdded}</span>
                <span class="del">-{diff.linesRemoved}</span>
              </span>
              <span class="spacer"></span>
              {#if diff.reverted}
                <span class="badge small">Reverted</span>
              {:else if app.control && !stream.readonly && diff.checkpointId}
                <button
                  type="button"
                  class="btn sm ghost revert-btn"
                  disabled={revertingId === diff.checkpointId}
                  onclick={() => void revertCheckpoint(diff.checkpointId, diff.path)}
                >
                  <RotateCcw size={12} aria-hidden="true" />
                  {revertingId === diff.checkpointId ? 'Reverting…' : 'Revert'}
                </button>
              {/if}
            </header>
            <div class="diff-body mono">
              {#each diff.hunks as hunk, hIdx (hIdx)}
                <div class="hunk-hdr faint">
                  @@ -{hunk.old_start},{hunk.old_lines} +{hunk.new_start},{hunk.new_lines} @@
                </div>
                {#each hunk.lines as line, lIdx (lIdx)}
                  <div class="dline kind-{line.kind}">
                    <span class="ln num">{line.old_line ?? ''}</span>
                    <span class="ln num">{line.new_line ?? ''}</span>
                    <span class="sig">{line.kind === 'added' ? '+' : line.kind === 'removed' ? '-' : ' '}</span>
                    <span class="code hljs">{@html highlightLine(line.text, diffLang)}</span>
                  </div>
                {/each}
              {/each}
            </div>
          </section>
        {:else if entry.item.kind === 'tool' && entry.item.category === 'shell'}
          {@const sh = entry.item}
          {@const disp = shellDisplayOutput(sh)}
          {@const spans = parseAnsi(disp.text)}
          <section class="shell-card" data-call-id={sh.callId} aria-label="Shell command">
            <header class="shell-head">
              <TerminalIcon size={12} class="faint" aria-hidden="true" />
              <code class="shell-cmd ellipsis" title={extractShellCommand(sh.inputPreview)}>$ {extractShellCommand(sh.inputPreview)}</code>
              <span class="spacer"></span>
              <span
                class="exit-badge mono num"
                class:running={!sh.finished}
                class:ok={sh.finished && sh.ok === true}
                class:fail={sh.finished && sh.ok === false}
              >
                {exitLabel(sh)}{sh.durationMs !== null ? ` · ${formatDurationMs(sh.durationMs)}` : ''}
              </span>
            </header>
            {#if disp.text}
              {#if disp.truncated}
                <button
                  type="button"
                  class="expand-shell mono"
                  onclick={() => toggleSet(expandedShells, sh.id)}
                >
                  Showing last 10 of {disp.totalLines} lines · Expand all
                </button>
              {:else if sh.finished && expandedShells.has(sh.id) && disp.totalLines > 10}
                <button
                  type="button"
                  class="expand-shell mono"
                  onclick={() => toggleSet(expandedShells, sh.id)}
                >
                  Collapse output ({disp.totalLines} lines)
                </button>
              {/if}
              <pre class="shell-out mono">{#each spans as sp, sIdx (sIdx)}<span class={ansiClasses(sp.style)} style={ansiInlineStyle(sp.style)}>{sp.text}</span>{/each}</pre>
            {/if}
          </section>
        {:else if entry.item.kind === 'tool' && isSubagentTool(entry.item.name, entry.item.category, entry.item.inputPreview)}
          {@const t = entry.item}
          {@const matchedSub =
            subagentByCallId.get(t.callId) ??
            subagentById.get(`tool:${t.callId}`) ?? {
              id: `tool:${t.callId}`,
              role: t.name,
              status: t.finished ? (t.ok ? 'completed' : 'failed') : 'working',
              ts: t.ts,
              kind: 'tool' as const,
              toolCallId: t.callId,
              output: t.output || undefined,
              summary: t.summary ?? undefined,
              durationMs: t.durationMs,
            }}
          <SubagentCard
            subagent={matchedSub}
            toolItem={t}
            canControl={app.control && !stream.readonly}
            oninspect={oninspectsubagent}
            oncancel={(sid) => stream.cancelSubagent(sid)}
            onsendmessage={(sid, text) => stream.sendSubagentMessage(sid, text)}
          />
        {:else if entry.item.kind === 'tool'}
          {@const t = entry.item}
          {@const open = expandedTools.has(t.id)}
          <div class="tool-block" data-call-id={t.callId}>
            <button
              type="button"
              class="tool-row"
              aria-expanded={open}
              onclick={() => toggleSet(expandedTools, t.id)}
            >
              {#if open}<ChevronDown size={13} />{:else}<ChevronRight size={13} />{/if}
              <span class="tool-dot" class:running={!t.finished} class:ok={t.ok === true} class:fail={t.ok === false}></span>
              <span class="mono tool-name">{t.name}</span>
              <span class="mono faint ellipsis">{summarizeInput(t.inputPreview)}</span>
              {#if t.summary}
                <span class="arrow faint">→</span>
                <span class="mono small muted ellipsis max-sum">{t.summary}</span>
              {/if}
              <span class="spacer"></span>
              {#if t.durationMs !== null}
                <span class="faint mono num small">{formatDurationMs(t.durationMs)}</span>
              {:else if !t.finished}
                <span class="faint mono small">running…</span>
              {/if}
            </button>
            {#if open}
              <div class="tool-detail mono">
                {#if t.inputPreview !== null}
                  <pre class="detail-pre hljs">{@html formatJsonHighlighted(t.inputPreview)}</pre>
                {/if}
                {#if t.output}
                  <pre class="detail-pre out hljs">{@html highlightToolOutput(t.output, t.inputPreview)}</pre>
                {/if}
              </div>
            {/if}
          </div>
        {:else if entry.item.kind === 'model_switch'}
          <div class="divider mono small">
            <span class="line"></span>
            <span class="div-label">
              Switched: {entry.item.fromModel} → {entry.item.toModel} ({entry.item.mode === 'handoff_bridge' ? 'handoff bridge' : 'native IR'})
            </span>
            <span class="line"></span>
          </div>
        {:else if entry.item.kind === 'compacted'}
          {@const c = entry.item}
          {@const open = expandedCompactions.has(c.id)}
          <div class="compact-div">
            <button
              type="button"
              class="divider mono small clickable"
              aria-expanded={open}
              onclick={() => toggleSet(expandedCompactions, c.id)}
            >
              <span class="line"></span>
              <span class="div-label">
                Compacted context: {formatTokens(c.beforeTokens)} → {formatTokens(c.afterTokens)} tokens
              </span>
              <span class="line"></span>
            </button>
            {#if open && c.summaryPreview}
              <div class="compact-preview small muted">{c.summaryPreview}</div>
            {/if}
          </div>
        {:else if entry.item.kind === 'rewound'}
          {@const rw = entry.item}
          <div class="divider mono small">
            <span class="line"></span>
            <span class="div-label">
              Rewound to turn #{rw.targetTurnSeq}{#if rw.restoredFiles.length > 0} · restored {rw.restoredFiles.length} {rw.restoredFiles.length === 1 ? 'file' : 'files'}{/if}{#if rw.removedTurns > 0} · removed {rw.removedTurns} {rw.removedTurns === 1 ? 'turn' : 'turns'}{/if}
            </span>
            <span class="line"></span>
          </div>
        {:else if entry.item.kind === 'subagent'}
          {@const sub = entry.item}
          {@const fullSub =
            subagentById.get(sub.childSessionId) ?? {
              id: sub.childSessionId,
              role: sub.role,
              status: sub.status,
              ts: sub.ts,
              kind: 'session' as const,
            }}
          {@const linkedTool = fullSub.toolCallId ? (toolItemByCallId.get(fullSub.toolCallId) ?? null) : null}
          <SubagentCard
            subagent={fullSub}
            toolItem={linkedTool}
            canControl={app.control && !stream.readonly}
            oninspect={oninspectsubagent}
            oncancel={(sid) => stream.cancelSubagent(sid)}
            onsendmessage={(sid, text) => stream.sendSubagentMessage(sid, text)}
          />
        {:else if entry.item.kind === 'error'}
          <div class="error-strip" role="alert">
            <span class="mono err-code">{entry.item.code}</span>
            <span class="err-msg">{entry.item.message}</span>
            {#if entry.item.retryable}<span class="badge small">retryable</span>{/if}
          </div>
        {/if}
      {/each}
    {/if}

      {#if stream.isWorking && entries.length > 0 && !hasActiveThinking}
        <div class="working-foot mono small faint">
          <span class="spin-dot"></span>
          <span>Working…</span>
        </div>
      {/if}
    </div>
  </div>

  {#if !pinnedToBottom}
    <button type="button" class="jump-btn btn sm" onclick={scrollToBottom}>
      <ArrowDown size={13} aria-hidden="true" />Jump to latest
    </button>
  {/if}

  {#if stream.pendingApprovals.length > 0}
    <div class="approvals-dock" role="region" aria-label="Pending tool approvals">
      <div class="approvals-inner">
        {#each stream.pendingApprovals as ap (ap.request_id)}
        {#if ap.tool === 'ask_user'}
          <div class="approval-card question-card">
            <div class="ap-head">
              <MessageSquare size={14} class="q-icon" aria-hidden="true" />
              <strong>Question from agent</strong>
              {#if ap.summary && ap.command_or_path && ap.summary !== ap.command_or_path}
                <span class="faint small">{ap.summary}</span>
              {/if}
            </div>
            <p class="q-body">{ap.command_or_path || ap.summary}</p>
            <div class="ap-actions">
              <input
                class="input sm q-input"
                type="text"
                placeholder="Type your answer…"
                aria-label="Answer agent question"
                disabled={!app.control || stream.readonly}
                value={answerNotes[ap.request_id] ?? ''}
                oninput={(e) => {
                  answerNotes = { ...answerNotes, [ap.request_id]: e.currentTarget.value };
                }}
                onkeydown={(e) => {
                  if (e.key === 'Enter') {
                    e.preventDefault();
                    submitAnswer(ap);
                  }
                }}
              />
              <button
                type="button"
                class="btn sm primary"
                disabled={!app.control || stream.readonly || !(answerNotes[ap.request_id] ?? '').trim()}
                onclick={() => submitAnswer(ap)}
              >
                <Send size={12} aria-hidden="true" />Send answer
              </button>
            </div>
          </div>
        {:else}
          <div class="approval-card risk-{ap.risk}">
            <div class="ap-head">
              <ShieldAlert size={14} class="ap-icon" aria-hidden="true" />
              <strong class="mono">{ap.tool}</strong>
              <span class="risk-pill risk-{ap.risk} mono">{ap.risk} risk</span>
              <span class="spacer"></span>
              <span class="faint small">{ap.summary}</span>
            </div>
            {#if ap.command_or_path}
              <pre class="ap-cmd mono">{ap.command_or_path}</pre>
            {/if}
            <div class="ap-actions">
              <button
                type="button"
                class="btn sm primary"
                disabled={!app.control || stream.readonly}
                onclick={() => decide(ap, 'allow_once')}
              >
                <Check size={12} aria-hidden="true" />Allow once{#if !compact} <kbd>y</kbd>{/if}
              </button>
              <button
                type="button"
                class="btn sm"
                disabled={!app.control || stream.readonly}
                onclick={() => decide(ap, 'allow_session')}
              >
                Allow session{#if !compact} <kbd>a</kbd>{/if}
              </button>
              <button
                type="button"
                class="btn sm"
                disabled={!app.control || stream.readonly}
                onclick={() => decide(ap, 'allow_project')}
              >
                Allow project
              </button>
              <button
                type="button"
                class="btn sm danger"
                disabled={!app.control || stream.readonly}
                onclick={() => decide(ap, 'deny')}
              >
                Deny{#if !compact} <kbd>n</kbd>{/if}
              </button>
              <input
                class="input sm deny-note"
                type="text"
                placeholder="Optional feedback when denying…"
                aria-label="Denial feedback"
                value={denyNotes[ap.request_id] ?? ''}
                oninput={(e) => {
                  denyNotes = { ...denyNotes, [ap.request_id]: e.currentTarget.value };
                }}
                onkeydown={(e) => {
                  if (e.key === 'Enter') {
                    e.preventDefault();
                    decide(ap, 'deny');
                  }
                }}
              />
            </div>
          </div>
        {/if}
      {/each}
      </div>
    </div>
  {/if}
</div>

<style>
  .stream-wrap {
    position: relative;
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
    background: var(--bg);
  }
  .agents-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 6px 12px;
    border-bottom: 1px solid var(--border);
    background: var(--panel-2);
    flex: none;
  }
  .agents-left {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    min-width: 0;
  }
  .agent-chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    max-width: 300px;
    height: 22px;
    padding: 0 8px;
    border: 1px solid var(--border-strong);
    border-radius: 999px;
    background: var(--panel);
    color: var(--text);
    font-size: 11.5px;
    cursor: pointer;
  }
  .sub-act {
    font-size: 10.5px;
    max-width: 110px;
    flex-shrink: 1;
  }
  .agent-chip:hover {
    border-color: var(--focus);
  }
  .sub-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--idle);
    flex: none;
  }
  .sub-dot.st-working,
  .sub-dot.st-starting {
    background: var(--working);
  }
  .sub-dot.st-completed,
  .sub-dot.st-idle {
    background: var(--completed);
  }
  .sub-dot.st-failed {
    background: var(--failed);
  }

  .stream {
    flex: 1;
    min-height: 0;
    overflow: auto;
    overflow-anchor: none;
    padding: 20px 20px 24px;
    display: flex;
    flex-direction: column;
  }
  .stream-inner {
    width: 100%;
    max-width: 880px;
    margin: 0 auto;
    display: flex;
    flex-direction: column;
    gap: 14px;
    flex: 1;
  }

  .welcome {
    margin: auto;
    width: 100%;
    max-width: 580px;
    padding: 32px 12px;
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 16px;
    justify-items: center;
    text-align: center;
  }
  .welcome-icon {
    width: 40px;
    height: 40px;
    border-radius: var(--radius-lg);
    border: 1px solid var(--border);
    background: var(--panel);
    color: var(--text);
    display: grid;
    place-items: center;
    box-shadow: var(--shadow);
  }
  .welcome-head {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .welcome-title {
    margin: 0;
    font-size: 18px;
    font-weight: 600;
    color: var(--text);
    letter-spacing: -0.015em;
  }
  .provider-pill {
    display: inline-flex;
    align-items: center;
    height: 22px;
    padding: 0 9px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
  }
  .welcome-meta {
    display: flex;
    align-items: center;
    justify-content: center;
    flex-wrap: wrap;
    gap: 6px;
    min-width: 0;
    width: 100%;
    max-width: 100%;
  }
  .meta-chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    min-width: 0;
    max-width: 100%;
    overflow: hidden;
    height: 24px;
    padding: 0 9px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--panel);
    color: var(--text-2);
    font-size: 11.5px;
  }
  .meta-chip :global(svg) {
    flex: none;
  }
  .quick-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px;
    width: 100%;
    margin-top: 4px;
  }
  .quick-card {
    display: flex;
    align-items: center;
    text-align: left;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--panel);
    color: var(--text-2);
    font-size: 12.5px;
    font-weight: 500;
    line-height: 1.35;
    cursor: pointer;
    box-shadow: var(--shadow);
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease,
      color 0.12s ease;
  }
  .quick-card:hover:not(:disabled) {
    border-color: var(--border-strong);
    background: var(--panel-2);
    color: var(--text);
  }
  .quick-card:disabled {
    opacity: 0.55;
    cursor: default;
  }
  .welcome-hint {
    margin: 0;
    font-size: 12px;
    color: var(--text-3);
  }

  .user-prompt {
    padding: 12px 14px;
    border: 1px solid var(--border);
    background: var(--panel-2);
    border-radius: var(--radius-lg);
    display: grid;
    gap: 8px;
    box-shadow: var(--shadow);
  }
  .user-head {
    display: flex;
    align-items: flex-start;
    gap: 10px;
  }
  .user-text {
    flex: 1;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-size: 14px;
    line-height: 1.5;
    font-weight: 500;
    color: var(--text);
  }
  .inline-img-pill {
    display: inline-flex;
    align-items: center;
    vertical-align: baseline;
    padding: 0 6px;
    margin: 0 1px;
    height: 20px;
    border-radius: var(--radius-xs);
    border: 1px solid var(--border-strong);
    background: var(--panel);
    color: var(--text);
    font-size: 11.5px;
    font-weight: 500;
    line-height: 18px;
  }
  button.inline-img-pill {
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease,
      color 0.12s ease;
  }
  button.inline-img-pill:hover {
    border-color: var(--focus);
    color: var(--focus);
    background: var(--panel-2);
  }
  .ts {
    font-size: 10.5px;
    flex: none;
    padding-top: 3px;
  }
  .attach-row {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }

  .thinking-block {
    display: grid;
    gap: 4px;
  }
  .thinking-toggle {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    border: 0;
    background: transparent;
    padding: 2px 0;
    font-size: 12px;
    color: var(--text-3);
    cursor: pointer;
    width: fit-content;
  }
  .thinking-toggle:hover {
    color: var(--text-2);
  }
  .thinking-live {
    color: var(--working);
  }
  .thinking-body {
    margin: 0;
    padding: 8px 10px;
    border-left: 2px solid var(--border-strong);
    background: var(--panel-2);
    color: var(--text-3);
    font-size: 12px;
    line-height: 1.5;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    max-height: 260px;
    overflow: auto;
  }

  .assistant-block {
    position: relative;
    padding: 2px 4px;
    font-size: 14px;
    line-height: 1.62;
  }
  .asst-tools {
    position: absolute;
    top: 0;
    right: 0;
    opacity: 0;
    transition: opacity 0.12s ease;
    z-index: 4;
  }
  .assistant-block:hover .asst-tools,
  .assistant-block:focus-within .asst-tools {
    opacity: 1;
  }
  .rewind-anchor {
    position: relative;
    flex: none;
  }
  .turn-rewind-btn {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 20px;
    padding: 0 6px;
    border: 1px solid transparent;
    border-radius: var(--radius-xs);
    background: transparent;
    color: var(--text-3);
    font-size: 10.5px;
    cursor: pointer;
    opacity: 0.72;
  }
  .user-prompt:hover .turn-rewind-btn,
  .turn-rewind-btn:hover,
  .turn-rewind-btn[aria-expanded='true'] {
    opacity: 1;
    color: var(--text);
    background: var(--panel);
    border-color: var(--border-strong);
  }
  .rewind-pop {
    position: absolute;
    right: 0;
    top: calc(100% + 4px);
    z-index: 30;
    min-width: 175px;
    padding: 4px;
    display: grid;
    gap: 2px;
    background: var(--panel);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-sm);
    box-shadow: var(--shadow-lg);
  }
  .rewind-opt {
    display: flex;
    align-items: center;
    gap: 7px;
    width: 100%;
    padding: 5px 8px;
    border: 0;
    border-radius: var(--radius-xs);
    background: transparent;
    color: var(--text);
    font-size: 12px;
    text-align: left;
    cursor: pointer;
    white-space: nowrap;
  }
  .rewind-opt:hover:not(:disabled) {
    background: var(--selected);
  }
  .assistant-block :global(img) {
    max-width: min(100%, 520px);
    max-height: 360px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    cursor: zoom-in;
  }
  .media-gallery {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    margin-top: 8px;
  }

  /* Diff cards */
  .diff-card {
    border: 1px solid var(--border);
    border-radius: var(--radius);
    overflow: hidden;
    background: var(--panel);
    box-shadow: var(--shadow);
  }
  .diff-card.reverted {
    opacity: 0.6;
  }
  .diff-head {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 5px 10px;
    background: var(--panel-2);
    border-bottom: 1px solid var(--border);
    font-size: 12px;
  }
  .diff-path {
    font-weight: 600;
    color: var(--text);
  }
  .diff-stats {
    display: inline-flex;
    gap: 6px;
    font-size: 11.5px;
    font-weight: 600;
  }
  .diff-stats .add {
    color: var(--completed);
  }
  .diff-stats .del {
    color: var(--failed);
  }
  .revert-btn {
    height: 22px;
    padding: 0 7px;
    font-size: 11.5px;
  }
  .diff-body {
    font-size: 12px;
    line-height: 1.48;
    overflow-x: auto;
    max-height: 360px;
    overflow-y: auto;
  }
  .hunk-hdr {
    padding: 2px 10px;
    background: var(--panel-2);
    font-size: 11px;
    border-bottom: 1px solid var(--hairline-soft);
  }
  .dline {
    display: grid;
    grid-template-columns: 40px 40px 14px minmax(0, 1fr);
    padding: 0 8px 0 4px;
    white-space: pre;
  }
  .dline.kind-added {
    background: #e6f7ed;
  }
  .dline.kind-removed {
    background: #fde8e8;
  }
  :global(:root[data-theme='dark']) .dline.kind-added {
    background: rgba(89, 212, 153, 0.12);
  }
  :global(:root[data-theme='dark']) .dline.kind-removed {
    background: rgba(255, 97, 97, 0.12);
  }
  .dline .ln {
    color: var(--text-3);
    text-align: right;
    padding-right: 6px;
    user-select: none;
    font-size: 11px;
  }
  .dline .sig {
    user-select: none;
    text-align: center;
    color: var(--text-3);
  }
  .dline.kind-added .sig {
    color: var(--completed);
  }
  .dline.kind-removed .sig {
    color: var(--failed);
  }
  .dline .code {
    white-space: pre;
  }

  /* Shell cards */
  .shell-card {
    border: 1px solid var(--border);
    border-radius: var(--radius);
    overflow: hidden;
    background: var(--panel);
    box-shadow: var(--shadow);
  }
  .shell-head {
    display: flex;
    align-items: center;
    gap: 7px;
    padding: 5px 10px;
    background: var(--panel-2);
    border-bottom: 1px solid var(--border);
    font-size: 12px;
    min-width: 0;
  }
  .shell-cmd {
    font-size: 12px;
    color: var(--text);
    background: transparent;
    border: 0;
    padding: 0;
  }
  .exit-badge {
    font-size: 11px;
    padding: 1px 7px;
    border-radius: 999px;
    background: var(--idle-bg);
    color: var(--text-2);
    white-space: nowrap;
    flex: none;
  }
  .exit-badge.running {
    background: var(--working-bg);
    color: var(--working);
  }
  .exit-badge.ok {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .exit-badge.fail {
    background: var(--failed-bg);
    color: var(--failed);
  }
  .expand-shell {
    width: 100%;
    text-align: left;
    padding: 4px 10px;
    border: 0;
    border-bottom: 1px solid var(--border);
    background: var(--panel-2);
    color: var(--link);
    font-size: 11px;
    cursor: pointer;
  }
  .expand-shell:hover {
    text-decoration: underline;
  }
  .shell-out {
    margin: 0;
    padding: 8px 10px;
    font-size: 12px;
    line-height: 1.45;
    max-height: 320px;
    overflow: auto;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    background: var(--panel);
  }

  /* Tool rows */
  .tool-block,
  .tool-group {
    display: grid;
    gap: 2px;
  }
  .tool-row {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 4px 8px;
    border: 1px solid transparent;
    border-radius: var(--radius-xs);
    background: transparent;
    text-align: left;
    font-size: 12px;
    cursor: pointer;
    min-width: 0;
  }
  .tool-row:hover {
    background: var(--panel-2);
    border-color: var(--border);
  }
  .tool-row.sub {
    padding-left: 20px;
  }
  .tool-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--idle);
    flex: none;
  }
  .tool-dot.running {
    background: var(--working);
    animation: pulse 1.4s ease-in-out infinite;
  }
  .tool-dot.ok {
    background: var(--completed);
  }
  .tool-dot.fail {
    background: var(--failed);
  }
  .tool-name,
  .tool-summary {
    font-weight: 600;
    color: var(--text);
    flex: none;
  }
  .arrow {
    flex: none;
  }
  .max-sum {
    max-width: 240px;
  }
  .group-children {
    border-left: 1px solid var(--border);
    margin-left: 11px;
    padding-left: 4px;
    display: grid;
    gap: 1px;
  }
  .tool-detail {
    margin: 2px 0 4px 20px;
    display: grid;
    gap: 4px;
  }
  .detail-pre {
    margin: 0;
    padding: 7px 9px;
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    font-size: 11.5px;
    max-height: 220px;
    overflow: auto;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .detail-pre.out {
    background: var(--panel);
  }

  /* Dividers */
  .divider {
    display: flex;
    align-items: center;
    gap: 10px;
    color: var(--text-3);
    padding: 4px 0;
    width: 100%;
    border: 0;
    background: transparent;
  }
  .divider.clickable {
    cursor: pointer;
  }
  .divider.clickable:hover {
    color: var(--text-2);
  }
  .divider .line {
    flex: 1;
    height: 1px;
    background: var(--border);
  }
  .div-label {
    white-space: normal;
    text-align: center;
  }
  .compact-div {
    display: grid;
    gap: 4px;
  }
  .compact-preview {
    padding: 8px 10px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--border);
    white-space: pre-wrap;
  }

  .subagent-row {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    padding: 8px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--panel);
    box-shadow: var(--shadow);
  }
  .sub-status.st-working,
  .sub-status.st-starting {
    background: var(--working-bg);
    color: var(--working);
  }
  .sub-status.st-completed,
  .sub-status.st-idle {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .sub-status.st-failed {
    background: var(--failed-bg);
    color: var(--failed);
  }

  .error-strip {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    padding: 8px 10px;
    border: 1px solid color-mix(in srgb, var(--failed) 35%, var(--border));
    border-radius: var(--radius-sm);
    background: var(--failed-bg);
    color: var(--failed);
    font-size: 12.5px;
  }
  .err-code {
    font-weight: 700;
  }
  .err-msg {
    flex: 1;
    overflow-wrap: anywhere;
  }

  .working-foot {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    padding: 4px 2px;
  }
  .spin-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--working);
    animation: pulse 1.3s ease-in-out infinite;
  }

  .jump-btn {
    position: absolute;
    right: 16px;
    bottom: 14px;
    z-index: 6;
    box-shadow: var(--shadow-lg);
    background: var(--panel);
  }

  /* Inline approvals */
  .approvals-dock {
    flex: none;
    border-top: 1px solid var(--border);
    background: var(--bg);
    padding: 10px 20px;
    max-height: 45%;
    overflow: auto;
  }
  .approvals-inner {
    width: 100%;
    max-width: 880px;
    margin: 0 auto;
    display: grid;
    gap: 8px;
  }
  .approval-card {
    display: grid;
    gap: 7px;
    padding: 10px 12px;
    border-radius: var(--radius);
    border: 1px solid var(--border);
    background: var(--panel);
    box-shadow: var(--shadow);
  }
  .approval-card.risk-high {
    border-color: color-mix(in srgb, var(--failed) 55%, var(--border));
  }
  .approval-card.risk-medium {
    border-color: color-mix(in srgb, var(--waiting) 55%, var(--border));
  }
  .ap-head {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    font-size: 12.5px;
  }
  .ap-head :global(.ap-icon) {
    color: var(--waiting);
  }
  .approval-card.risk-high .ap-head :global(.ap-icon) {
    color: var(--failed);
  }
  .risk-pill {
    font-size: 10.5px;
    font-weight: 600;
    padding: 1px 6px;
    border-radius: 999px;
    text-transform: uppercase;
  }
  .risk-pill.risk-low {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .risk-pill.risk-medium {
    background: var(--waiting-bg);
    color: var(--waiting);
  }
  .risk-pill.risk-high {
    background: var(--failed-bg);
    color: var(--failed);
  }
  .ap-cmd {
    margin: 0;
    padding: 6px 8px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--border);
    font-size: 12px;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    max-height: 120px;
    overflow: auto;
  }
  .ap-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
  }
  .deny-note {
    flex: 1;
    min-width: 180px;
  }
  .question-card {
    border-color: color-mix(in srgb, var(--focus) 50%, var(--border));
    background: color-mix(in srgb, var(--focus) 5%, var(--panel));
  }
  .ap-head :global(.q-icon) {
    color: var(--focus);
  }
  .q-body {
    margin: 0;
    font-size: 13px;
    line-height: 1.45;
    color: var(--text);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .q-input {
    flex: 1;
    min-width: 180px;
  }

  /* Theme-aware ANSI named foreground/background classes */
  .shell-out :global(.ansi-fg-black) { color: #24292f; }
  .shell-out :global(.ansi-fg-red) { color: #cf222e; }
  .shell-out :global(.ansi-fg-green) { color: #116329; }
  .shell-out :global(.ansi-fg-yellow) { color: #9a6700; }
  .shell-out :global(.ansi-fg-blue) { color: #0969da; }
  .shell-out :global(.ansi-fg-magenta) { color: #8250df; }
  .shell-out :global(.ansi-fg-cyan) { color: #1b7c83; }
  .shell-out :global(.ansi-fg-white) { color: #6e7781; }
  .shell-out :global(.ansi-fg-bright-black) { color: #57606a; }
  .shell-out :global(.ansi-fg-bright-red) { color: #a40e26; }
  .shell-out :global(.ansi-fg-bright-green) { color: #1a7f37; }
  .shell-out :global(.ansi-fg-bright-yellow) { color: #7d4e00; }
  .shell-out :global(.ansi-fg-bright-blue) { color: #218bff; }
  .shell-out :global(.ansi-fg-bright-magenta) { color: #a475f9; }
  .shell-out :global(.ansi-fg-bright-cyan) { color: #3192aa; }
  .shell-out :global(.ansi-fg-bright-white) { color: #171717; }

  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-black) { color: #6b7080; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-red) { color: #ff6b61; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-green) { color: #59d499; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-yellow) { color: #ffc533; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-blue) { color: #57c1ff; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-magenta) { color: #c49bff; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-cyan) { color: #4fc4cf; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-white) { color: #d0d3d9; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-bright-black) { color: #8b909a; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-bright-red) { color: #ff8a80; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-bright-green) { color: #6fdc9c; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-bright-yellow) { color: #ffd173; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-bright-blue) { color: #94b6ff; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-bright-magenta) { color: #dcbcff; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-bright-cyan) { color: #7fe0e8; }
  :global(:root[data-theme='dark']) .shell-out :global(.ansi-fg-bright-white) { color: #ffffff; }

  .stream-wrap.compact .stream {
    padding: 10px 12px 12px;
  }
  .stream-wrap.compact .approvals-dock {
    padding: 8px 10px;
  }
  .stream-wrap.compact .stream-inner {
    gap: 10px;
  }
  .stream-wrap.compact .welcome {
    padding: 16px 8px;
    gap: 10px;
  }
  .stream-wrap.compact .quick-grid {
    grid-template-columns: 1fr;
    gap: 6px;
  }
  .stream-wrap.compact .user-prompt {
    padding: 8px 10px;
  }
  .stream-wrap.compact .user-text,
  .stream-wrap.compact .assistant-block {
    font-size: 13px;
    line-height: 1.5;
  }

  @media (max-width: 640px) {
    .stream {
      padding: 12px 12px 16px;
    }
    .approvals-dock {
      padding: 8px 12px;
    }
    .quick-grid {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
