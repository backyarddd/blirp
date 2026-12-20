<script module lang="ts">
  import type { PendingApproval } from '../api/types.gen';

  export function isImmutableHardGuard(ap: Pick<PendingApproval, 'summary'>): boolean {
    const summary = (ap.summary ?? '').trim();
    return (
      summary.startsWith('Refusing silent write') ||
      summary.startsWith('Shell command references protected path') ||
      summary.startsWith('Shell command mutates protected path')
    );
  }
</script>

<script lang="ts">
  import ArrowDown from '@lucide/svelte/icons/arrow-down';
  import Check from '@lucide/svelte/icons/check';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import Code2 from '@lucide/svelte/icons/code-2';
  import Copy from '@lucide/svelte/icons/copy';
  import FileCode from '@lucide/svelte/icons/file-code';
  import Folder from '@lucide/svelte/icons/folder';
  import GitBranch from '@lucide/svelte/icons/git-branch';
  import RotateCcw from '@lucide/svelte/icons/rotate-ccw';
  import ShieldAlert from '@lucide/svelte/icons/shield-alert';
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import Split from '@lucide/svelte/icons/split';
  import TerminalIcon from '@lucide/svelte/icons/terminal';
  import { tick } from 'svelte';
  import { SvelteSet } from 'svelte/reactivity';
  import { api, errorMessage } from '../api/client';
  import type { ApprovalDecision, JsonValue, Session } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { uiPrefs } from '../appearance.svelte';
  import Markdown from '../components/Markdown.svelte';
  import { dialogs } from '../dialogs.svelte';
  import { formatJsonHighlighted, highlightCode, highlightLine, langFromPath } from '../highlight';
  import { href } from '../router';
  import { navigate } from '../router.svelte';
  import { isLive } from '../status';
  import { formatTime } from '../time';
  import { ansiClasses, ansiInlineStyle, parseAnsi } from './ansi';
  import type { OpenFileTarget } from './FileEditorTab.svelte';
  import {
    baseName,
    extractMediaPaths,
    fetchSessionMedia,
    mediaKindFromPath,
    parseInlineImageTokens,
  } from './media';
  import MediaCard from './MediaCard.svelte';
  import type { LightboxItem } from './MediaLightbox.svelte';
  import QuestionPopup from './QuestionPopup.svelte';
  import {
    extractAssistantQuestions,
    extractToolCallQuestions,
    isAskQuestionToolName,
    type InteractiveQuestion,
  } from './questions';
  import { consumeScrollPos, saveScrollPos } from './nav.svelte';
  import SubagentBlock from './SubagentBlock.svelte';
  import {
    extractCodeExecDetails,
    extractPlanSteps,
    extractShellCommand,
    formatDurationMs,
    formatSubagentToolLine,
    formatTokens,
    formatWholeSeconds,
    isBlirpMcpSpawnTool,
    isCodeExecTool,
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
    isChildSession?: boolean;
    onreverted?: (restoredPrompt?: string) => void;
    onopenmedia?: (item: LightboxItem) => void;
    onopenfile?: (target: OpenFileTarget) => void;
    onquickprompt?: (prompt: string) => void;
    onopensubagent?: (childSessionId: string) => void;
  }

  let {
    session,
    stream,
    verbose,
    compact = false,
    focused = true,
    isChildSession = false,
    onreverted,
    onopenmedia,
    onopenfile,
    onquickprompt,
    onopensubagent,
  }: Props = $props();

  const QUICK_PROMPTS: readonly string[] = [
    'Explain this codebase architecture',
    'Review uncommitted git changes',
    'Run tests and diagnose failures',
    'Find recent TODOs or edge cases',
  ];

  function parseOptionalLine(raw: string | undefined): number | null {
    if (!raw) return null;
    const n = Number.parseInt(raw, 10);
    return Number.isFinite(n) && n > 0 ? n : null;
  }

  function parseSubagentNotice(text: string): { header: string; body: string } {
    const trimmed = text.trim();
    if (!trimmed) {
      return { header: 'Background subagent finished', body: '' };
    }
    const nl = trimmed.indexOf('\n');
    const firstLine = (nl === -1 ? trimmed : trimmed.slice(0, nl)).trim();
    const rest = nl === -1 ? '' : trimmed.slice(nl + 1).trim();
    const cleanedHeader = firstLine.replace(/^\[/, '').replace(/\]$/, '').trim();
    return {
      header: cleanedHeader || 'Background subagent finished',
      body: rest || (cleanedHeader ? '' : trimmed),
    };
  }

  function onAssistantClick(e: MouseEvent): void {
    const target = e.target as HTMLElement | null;
    const fileLink = target?.closest<HTMLAnchorElement>('a.md-file-link[data-file-path]');
    if (fileLink && fileLink.dataset.filePath) {
      e.preventDefault();
      const path = fileLink.dataset.filePath;
      const line = parseOptionalLine(fileLink.dataset.fileLine);
      const endLine = parseOptionalLine(fileLink.dataset.fileEndLine);
      onopenfile?.({ path, line, endLine });
      return;
    }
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
  const expandedCodeOutputs = new SvelteSet<string>();
  const collapsedCodeOutputs = new SvelteSet<string>();
  const expandedShells = new SvelteSet<string>();
  const expandedGroups = new SvelteSet<string>();
  const expandedCompactions = new SvelteSet<string>();
  const expandedDiffs = new SvelteSet<string>();
  const collapsedDiffs = new SvelteSet<string>();
  const fullDiffs = new SvelteSet<string>();
  let copiedScriptId: string | null = $state(null);

  const DIFF_PREVIEW_MAX_LINES = 120;

  interface DiffRenderSlice {
    totalLines: number;
    shownLines: number;
    truncated: boolean;
    hunks: {
      old_start: number;
      old_lines: number;
      new_start: number;
      new_lines: number;
      lines: { kind: string; old_line: number | null; new_line: number | null; text: string }[];
    }[];
  }

  function countDiffLines(hunks: readonly { lines: readonly unknown[] }[]): number {
    let total = 0;
    for (const h of hunks) total += h.lines.length;
    return total;
  }

  function countDiffChangedLines(
    hunks: readonly { lines: readonly { kind: string }[] }[],
  ): number {
    let total = 0;
    for (const h of hunks) {
      for (const l of h.lines) {
        if (l.kind === 'added' || l.kind === 'removed') total++;
      }
    }
    return total;
  }

  function sliceDiffHunks(
    hunks: readonly {
      old_start: number;
      old_lines: number;
      new_start: number;
      new_lines: number;
      lines: readonly { kind: string; old_line: number | null; new_line: number | null; text: string }[];
    }[],
    limit: number,
  ): DiffRenderSlice {
    let totalLines = 0;
    for (const h of hunks) totalLines += h.lines.length;
    if (totalLines <= limit) {
      return {
        totalLines,
        shownLines: totalLines,
        truncated: false,
        hunks: hunks as DiffRenderSlice['hunks'],
      };
    }
    const out: DiffRenderSlice['hunks'] = [];
    let remaining = limit;
    for (const h of hunks) {
      if (remaining <= 0) break;
      if (h.lines.length <= remaining) {
        out.push({
          old_start: h.old_start,
          old_lines: h.old_lines,
          new_start: h.new_start,
          new_lines: h.new_lines,
          lines: h.lines as DiffRenderSlice['hunks'][number]['lines'],
        });
        remaining -= h.lines.length;
      } else {
        out.push({
          old_start: h.old_start,
          old_lines: h.old_lines,
          new_start: h.new_start,
          new_lines: h.new_lines,
          lines: h.lines.slice(0, remaining),
        });
        remaining = 0;
      }
    }
    return {
      totalLines,
      shownLines: limit,
      truncated: true,
      hunks: out,
    };
  }

  function toggleDiffOpen(id: string, defaultOpen: boolean): void {
    if (defaultOpen) toggleSet(collapsedDiffs, id);
    else toggleSet(expandedDiffs, id);
  }

  async function copyCodeScript(id: string, code: string): Promise<void> {
    try {
      await navigator.clipboard.writeText(code);
      copiedScriptId = id;
      setTimeout(() => {
        if (copiedScriptId === id) copiedScriptId = null;
      }, 1500);
    } catch {
      // Clipboard unavailable.
    }
  }

  let denyNotes: Record<string, string> = $state({});
  let dismissedQuestionItemId: string | null = $state(null);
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

  const SPAWN_TOOL_NAMES = new Set([
    'spawn_agent',
    'spawn_subagent',
    'invoke_subagent',
    'Run invoke_subagent',
    'Agent',
    'Task',
  ]);

  // Hide raw spawn tool rows when a dedicated SubagentBlock exists for that call.
  const hiddenSpawnCallIds = $derived.by(() => {
    const set = new Set<string>();
    for (const s of stream.subagents) {
      if (s.toolCallId) set.add(s.toolCallId);
    }
    return set;
  });

  const entries: RenderEntry[] = $derived.by(() => {
    const raw = stream.visibleItems.filter(
      (it) =>
        !(
          it.kind === 'tool' &&
          (((it.category === 'agent' || SPAWN_TOOL_NAMES.has(it.name)) &&
            hiddenSpawnCallIds.has(it.callId)) ||
            (it.ok !== false &&
              stream.subagents.length > 0 &&
              isBlirpMcpSpawnTool(it.name, it.category, it.inputPreview)))
        ),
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

  const lastSubagentEntryIdx = $derived.by(() => {
    if (stream.runningSubagentsCount <= 0) return -1;
    for (let i = entries.length - 1; i >= 0; i--) {
      const e = entries[i];
      if (e && e.kind === 'item' && e.item.kind === 'subagent') return i;
    }
    return -1;
  });

  const firstUserItemId = $derived.by(() => {
    if (!isChildSession) return null;
    for (const it of stream.visibleItems) {
      if (it.kind === 'user') return it.id;
    }
    return null;
  });

  const lastAssistantItemId = $derived.by(() => {
    if (!stream.isStreamingAssistant) return null;
    for (let i = stream.visibleItems.length - 1; i >= 0; i--) {
      const it = stream.visibleItems[i];
      if (it && it.kind === 'assistant') return it.id;
    }
    return null;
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

  export function saveScroll(): void {
    if (scrollEl) saveScrollPos(session.id, scrollEl.scrollTop);
  }

  // Restore saved scroll position when returning from a child session once items render.
  let prevScrollSessionId: string | null = null;
  let restoredForSessionId: string | null = null;
  let restoringScroll = $state(false);
  $effect(() => {
    const sid = session.id;
    const itemCount = entries.length;
    const hasSnap = stream.hasSnapshot;
    const el = scrollEl;
    if (sid !== prevScrollSessionId) {
      prevScrollSessionId = sid;
      restoredForSessionId = null;
      pinnedToBottom = true;
      expandedDiffs.clear();
      collapsedDiffs.clear();
      fullDiffs.clear();
    }
    if (!el || restoredForSessionId === sid) return;
    if (itemCount === 0 && !hasSnap) return;
    restoredForSessionId = sid;
    const saved = consumeScrollPos(sid);
    if (saved !== null) {
      pinnedToBottom = false;
      restoringScroll = true;
      void tick().then(() => {
        requestAnimationFrame(() => {
          if (scrollEl && session.id === sid) {
            scrollEl.scrollTop = saved;
            lastClientHeight = scrollEl.clientHeight;
            lastScrollHeight = scrollEl.scrollHeight;
            lastScrollTop = scrollEl.scrollTop;
          }
          requestAnimationFrame(() => {
            if (scrollEl && session.id === sid) {
              scrollEl.scrollTop = saved;
              lastClientHeight = scrollEl.clientHeight;
              lastScrollHeight = scrollEl.scrollHeight;
              lastScrollTop = scrollEl.scrollTop;
            }
            restoringScroll = false;
          });
        });
      });
    }
  });

  // Keep pinned to bottom when new stream content or approvals arrive.
  $effect(() => {
    void stream.visibleItems;
    void stream.pendingApprovals.length;
    void showDetectedQuestions;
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
    if (!done) return !collapsedThinking.has(id);
    return uiPrefs.expandThinking ? !collapsedThinking.has(id) : expandedThinking.has(id);
  }

  function toggleThinking(id: string, done: boolean): void {
    if (!done || uiPrefs.expandThinking) toggleSet(collapsedThinking, id);
    else toggleSet(expandedThinking, id);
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

  function detectToolOutputLang(output: string, inputPreview: JsonValue): string | null {
    if (inputPreview && typeof inputPreview === 'object' && !Array.isArray(inputPreview)) {
      const obj = inputPreview as Record<string, JsonValue>;
      let pathVal: string | null = null;
      for (const k of ['file_path', 'path', 'Path', 'AbsolutePath', 'TargetFile', 'FilePath'] as const) {
        const v = obj[k];
        if (typeof v === 'string' && v.trim()) {
          pathVal = v.trim();
          break;
        }
      }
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

  function questionsForApproval(ap: PendingApproval): InteractiveQuestion[] {
    if (ap.questions && ap.questions.length > 0) {
      return ap.questions.map((q) => ({
        question: q.question,
        header: q.header ?? null,
        options: q.options.map((o) => ({
          label: o.label,
          description: o.description ?? null,
        })),
        multi_select: q.multi_select,
      }));
    }
    const summary = ap.summary ?? '';
    const optMatch = /\r?\nOptions:\s*(.+)$/i.exec(summary);
    const options =
      optMatch && optMatch[1]
        ? optMatch[1]
            .split('|')
            .map((s) => s.trim())
            .filter(Boolean)
            .map((label) => ({ label, description: null }))
        : [];
    const cleanSummary = optMatch ? summary.slice(0, optMatch.index).trim() : summary.trim();
    const question = (ap.command_or_path?.trim() || cleanSummary || summary).trim();
    return [{ question, header: null, options, multi_select: false }];
  }

  const approvalQuestionsById = $derived.by(() => {
    const map = new Map<string, InteractiveQuestion[]>();
    for (const ap of stream.pendingApprovals) {
      if (ap.tool === 'ask_user') {
        map.set(ap.request_id, questionsForApproval(ap));
      }
    }
    return map;
  });

  const detectedQuestionTurn = $derived.by(
    (): { itemId: string; questions: InteractiveQuestion[] } | null => {
      if (isChildSession || !isLive(stream.status) || stream.isWorking || !app.control || stream.readonly) {
        return null;
      }
      let lastAssistant: Extract<StreamItem, { kind: 'assistant' }> | null = null;
      let pendingAskTool: Extract<StreamItem, { kind: 'tool' }> | null = null;
      let sawOtherToolAfter = false;

      for (let i = stream.visibleItems.length - 1; i >= 0; i--) {
        const it = stream.visibleItems[i];
        if (!it) continue;
        if (it.kind === 'user') break;
        if (it.kind === 'assistant' && !lastAssistant && it.text.trim().length > 0) {
          lastAssistant = it;
        } else if (it.kind === 'tool') {
          if (!pendingAskTool && !sawOtherToolAfter && isAskQuestionToolName(it.name) && !it.finished) {
            pendingAskTool = it;
          } else if (!pendingAskTool) {
            sawOtherToolAfter = true;
          }
        }
      }

      if (pendingAskTool) {
        const fromTool = extractToolCallQuestions(pendingAskTool.inputPreview);
        if (fromTool.length > 0) {
          return { itemId: pendingAskTool.id, questions: fromTool };
        }
      }
      if (lastAssistant) {
        const fromText = extractAssistantQuestions(lastAssistant.text);
        if (fromText.length > 0) {
          return { itemId: lastAssistant.id, questions: fromText };
        }
      }
      return null;
    },
  );
  const hasAskUserApproval = $derived(
    stream.pendingApprovals.some((a) => a.tool === 'ask_user'),
  );
  const showDetectedQuestions = $derived(
    detectedQuestionTurn !== null &&
      dismissedQuestionItemId !== detectedQuestionTurn.itemId &&
      !hasAskUserApproval,
  );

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
        if (isImmutableHardGuard(first)) return;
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
  <div class="stream" class:restoring={restoringScroll} bind:this={scrollEl} onscroll={onScroll} role="log" aria-live="polite" aria-label="Execution stream">
    <div class="stream-inner" bind:this={innerEl}>
      {#if entries.length === 0}
        {#if isChildSession}
          <div class="child-empty muted small">
            {#if isLive(stream.status)}
              Starting subagent…
            {:else}
              No transcript entries recorded.
            {/if}
          </div>
        {:else}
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
        {/if}
      {:else}
      {#each entries as entry, entryIdx (entry.kind === 'item' ? entry.item.id : entry.id)}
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
                  {@const formatted = formatSubagentToolLine(t.name, t.inputPreview)}
                  <div class="tool-block" data-call-id={t.callId}>
                    <button
                      type="button"
                      class="tool-row sub"
                      aria-expanded={tOpen}
                      onclick={() => toggleSet(expandedTools, t.id)}
                    >
                      {#if tOpen}<ChevronDown size={12} />{:else}<ChevronRight size={12} />{/if}
                      <span class="tool-dot" class:running={!t.finished} class:ok={t.ok === true} class:fail={t.ok === false}></span>
                      <span class="tool-verb">{formatted.verb}</span>
                      {#if formatted.target}
                        <span class="mono tool-target ellipsis" title={formatted.target}>{formatted.target}</span>
                      {/if}
                      <span class="spacer"></span>
                      {#if t.summary}<span class="faint mono small ellipsis max-sum">{t.summary}</span>{/if}
                      {#if !isChildSession && t.durationMs !== null}<span class="faint mono num small">{formatDurationMs(t.durationMs)}</span>{/if}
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
          {#if isChildSession && u.id === firstUserItemId}
            <div class="parent-prompt-box">
              <div class="parent-prompt-lbl mono">Prompt from parent</div>
              <div class="parent-prompt-body">{u.text}</div>
            </div>
          {:else if u.source === 'subagent'}
            {@const notice = parseSubagentNotice(u.text)}
            <details class="subagent-notice">
              <summary class="subagent-notice-summary">
                <span class="subagent-notice-badge mono">Subagent</span>
                <span class="subagent-notice-header ellipsis" title={notice.header}>{notice.header}</span>
                <span class="spacer"></span>
                {#if uiPrefs.showTimestamps}<span class="ts mono faint">{formatTime(u.ts)}</span>{/if}
              </summary>
              {#if notice.body}
                <div class="subagent-notice-body">{notice.body}</div>
              {/if}
            </details>
          {:else}
          {@const segments = parseInlineImageTokens(u.text, u.attachments)}
          <div class="user-prompt" class:menu-open={rewindMenuId === u.id}>
            <div class="user-head">
              <span class="user-text">{#each segments as seg, segIdx (segIdx)}{#if seg.kind === 'text'}{seg.text}{:else if seg.path}<button type="button" class="inline-img-pill mono" title="Preview {seg.label} ({baseName(seg.path)})" onclick={() => void openInlineImage(seg.path!, `${seg.label} · ${baseName(seg.path!)}`)}>{seg.label}</button>{:else}<span class="inline-img-pill mono muted">{seg.label}</span>{/if}{/each}</span>
              {#if !isChildSession && app.control && !stream.readonly && u.turnSeq >= 0}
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
              {#if uiPrefs.showTimestamps}<span class="ts mono faint">{formatTime(u.ts)}</span>{/if}
            </div>
            {#if u.attachments.length > 0}
              <div class="attach-row">
                {#each u.attachments as att, attIdx (att + ':' + attIdx)}
                  <MediaCard
                    sessionId={session.id}
                    path={att}
                    alt={attachmentAlt(u.attachments, attIdx)}
                    refreshTick={stream.fileActivityTick}
                    onopen={(it) => onopenmedia?.(it)}
                  />
                {/each}
              </div>
            {/if}
          </div>
          {/if}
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
                <span>Thought for {formatWholeSeconds(elapsedMs)}</span>
              {:else}
                <span class="thinking-live">Thinking… {formatWholeSeconds(elapsedMs)}</span>
              {/if}
            </button>
            {#if open && th.text}
              <pre class="thinking-body mono">{th.text}</pre>
            {/if}
          </div>
        {:else if entry.item.kind === 'assistant'}
          {@const asst = entry.item}
          {@const mediaRefs = extractMediaPaths(asst.text)}
          {@const isStreaming = stream.isStreamingAssistant && asst.id === lastAssistantItemId}
          <!-- svelte-ignore a11y_click_events_have_key_events -->
          <!-- svelte-ignore a11y_no_static_element_interactions -->
          <div class="assistant-block" class:streaming={isStreaming} class:menu-open={rewindMenuId === asst.id} onclick={onAssistantClick}>
            {#if !isChildSession && app.control && !stream.readonly && asst.turnSeq >= 0}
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
            <div class="assistant-body">
              <Markdown source={asst.text} streaming={isStreaming} />{#if isStreaming}<span class="stream-caret" aria-hidden="true"></span>{/if}
            </div>
            {#if mediaRefs.length > 0}
              <div class="media-gallery">
                {#each mediaRefs as mr (mr.path)}
                  <MediaCard
                    sessionId={session.id}
                    path={mr.path}
                    alt={mr.alt}
                    hideIfMissing
                    refreshTick={stream.fileActivityTick}
                    onopen={(it) => onopenmedia?.(it)}
                  />
                {/each}
              </div>
            {/if}
          </div>
        {:else if entry.item.kind === 'file_diff'}
          {@const diff = entry.item}
          {@const diffLang = langFromPath(diff.path)}
          {@const totalDiffLines = countDiffLines(diff.hunks)}
          {@const serverTruncated =
            diff.linesAdded + diff.linesRemoved > countDiffChangedLines(diff.hunks)}
          {@const diffDefaultOpen =
            totalDiffLines > 0 &&
            (uiPrefs.diffCollapseLines === 0 || totalDiffLines <= uiPrefs.diffCollapseLines)}
          {@const diffOpen =
            totalDiffLines > 0 &&
            (diffDefaultOpen ? !collapsedDiffs.has(diff.id) : expandedDiffs.has(diff.id))}
          {@const diffSlice = diffOpen
            ? sliceDiffHunks(diff.hunks, fullDiffs.has(diff.id) ? totalDiffLines : DIFF_PREVIEW_MAX_LINES)
            : null}
          <section class="diff-card" class:reverted={diff.reverted} aria-label="File diff {diff.path}">
            <header class="diff-head" class:collapsed={!diffOpen}>
              {#if totalDiffLines > 0}
                <button
                  type="button"
                  class="diff-toggle"
                  aria-expanded={diffOpen}
                  onclick={() => toggleDiffOpen(diff.id, diffDefaultOpen)}
                >
                  {#if diffOpen}<ChevronDown size={13} aria-hidden="true" />{:else}<ChevronRight size={13} aria-hidden="true" />{/if}
                  <FileCode size={13} class="faint" aria-hidden="true" />
                  <span class="mono diff-path ellipsis" title={diff.path}>{diff.path}</span>
                  <span class="diff-stats mono num">
                    <span class="add">+{diff.linesAdded}</span>
                    <span class="del">-{diff.linesRemoved}</span>
                  </span>
                  {#if !diffOpen}
                    <span class="faint mono small">{totalDiffLines}L</span>
                  {/if}
                </button>
              {:else}
                <div class="diff-toggle">
                  <FileCode size={13} class="faint" aria-hidden="true" />
                  <span class="mono diff-path ellipsis" title={diff.path}>{diff.path}</span>
                  <span class="diff-stats mono num">
                    <span class="add">+{diff.linesAdded}</span>
                    <span class="del">-{diff.linesRemoved}</span>
                  </span>
                </div>
              {/if}
              <span class="spacer"></span>
              {#if diff.reverted}
                <span class="badge small">Reverted</span>
              {:else if !isChildSession && app.control && !stream.readonly && diff.checkpointId}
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
            {#if diffOpen && diffSlice}
              <div class="diff-body mono">
                {#each diffSlice.hunks as hunk, hIdx (hIdx)}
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
                {#if diffSlice.truncated}
                  <div class="diff-more">
                    <span class="faint small">Showing {diffSlice.shownLines} of {diffSlice.totalLines} streamed lines</span>
                    <button
                      type="button"
                      class="btn sm ghost"
                      onclick={() => fullDiffs.add(diff.id)}
                    >
                      Show all {diffSlice.totalLines} lines
                    </button>
                  </div>
                {:else if serverTruncated}
                  <div class="diff-more">
                    <span class="faint small">Diff truncated in stream (open Review drawer for full diff)</span>
                  </div>
                {/if}
              </div>
            {/if}
          </section>
        {:else if entry.item.kind === 'tool' && isCodeExecTool(entry.item.name)}
          {@const ce = entry.item}
          {@const details = extractCodeExecDetails(ce.inputPreview)}
          {@const scriptOpen = expandedTools.has(ce.id) || (!ce.finished && verbose)}
          {@const outDefaultOpen = ce.finished && ce.ok === false}
          {@const outOpen = outDefaultOpen
            ? !collapsedCodeOutputs.has(ce.id)
            : expandedCodeOutputs.has(ce.id)}
          <section class="code-exec-card" data-call-id={ce.callId} aria-label="Code Mode script">
            <header class="code-exec-head">
              <button
                type="button"
                class="code-exec-toggle"
                aria-expanded={scriptOpen}
                onclick={() => toggleSet(expandedTools, ce.id)}
              >
                {#if scriptOpen}<ChevronDown size={13} />{:else}<ChevronRight size={13} />{/if}
                <Code2 size={13} class="code-exec-ic" aria-hidden="true" />
                <span class="code-exec-badge mono">Code</span>
                <span class="code-exec-desc ellipsis" title={details.description || 'JavaScript script'}>
                  {details.description || 'JavaScript script'}
                </span>
                {#if details.lineCount > 0}
                  <span class="code-exec-meta mono num">{details.lineCount}L</span>
                {/if}
              </button>
              <span class="spacer"></span>
              {#if ce.summary}
                <span class="code-exec-sum mono ellipsis" title={ce.summary}>{ce.summary}</span>
              {/if}
              <span
                class="exit-badge mono num"
                class:running={!ce.finished}
                class:ok={ce.finished && ce.ok === true}
                class:fail={ce.finished && ce.ok === false}
              >
                {!ce.finished ? 'running…' : ce.ok === false ? 'error' : 'ok'}{!isChildSession && ce.durationMs !== null ? ` · ${formatDurationMs(ce.durationMs)}` : ''}
              </span>
              {#if details.code}
                <button
                  type="button"
                  class="code-copy-btn"
                  title="Copy script"
                  aria-label="Copy script"
                  onclick={() => void copyCodeScript(ce.id, details.code)}
                >
                  {#if copiedScriptId === ce.id}<Check size={12} />{:else}<Copy size={12} />{/if}
                </button>
              {/if}
            </header>
            {#if scriptOpen && details.code}
              <div class="code-exec-script-wrap">
                <pre class="code-exec-script mono hljs">{@html highlightCode(details.code, 'javascript')}</pre>
              </div>
            {/if}
            {#if ce.output}
              <div class="code-exec-out-wrap">
                <button
                  type="button"
                  class="code-exec-out-bar mono"
                  aria-expanded={outOpen}
                  onclick={() => {
                    if (outDefaultOpen) {
                      toggleSet(collapsedCodeOutputs, ce.id);
                    } else {
                      toggleSet(expandedCodeOutputs, ce.id);
                    }
                  }}
                >
                  {#if outOpen}<ChevronDown size={11} />{:else}<ChevronRight size={11} />{/if}
                  <span>Output ({ce.output.split(/\r?\n/).length} lines)</span>
                </button>
                {#if outOpen}
                  <pre class="code-exec-out mono hljs">{@html highlightToolOutput(ce.output, ce.inputPreview)}</pre>
                {/if}
              </div>
            {/if}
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
                {exitLabel(sh)}{!isChildSession && sh.durationMs !== null ? ` · ${formatDurationMs(sh.durationMs)}` : ''}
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
        {:else if entry.item.kind === 'tool'}
          {@const t = entry.item}
          {@const open = expandedTools.has(t.id)}
          {@const planSteps = extractPlanSteps(t.name, t.inputPreview)}
          {#if planSteps}
            {@const doneCount = planSteps.filter((s) => s.status === 'done').length}
            {@const activeStep = planSteps.find((s) => s.status === 'in_progress')}
            <div class="plan-card" data-call-id={t.callId}>
              <button
                type="button"
                class="plan-head"
                aria-expanded={open}
                onclick={() => toggleSet(expandedTools, t.id)}
              >
                {#if open}<ChevronDown size={13} />{:else}<ChevronRight size={13} />{/if}
                <span class="plan-title">Plan</span>
                <span class="plan-count mono num">{doneCount}/{planSteps.length} done</span>
                {#if !open && activeStep}
                  <span class="plan-active-preview ellipsis" title={activeStep.title}>· {activeStep.title}</span>
                {/if}
              </button>
              {#if open}
                <ul class="plan-steps">
                  {#each planSteps as step, sIdx (sIdx)}
                    <li class="plan-step status-{step.status}">
                      <span class="plan-glyph mono" aria-hidden="true">
                        {#if step.status === 'done'}✓{:else if step.status === 'in_progress'}●{:else if step.status === 'blocked'}×{:else}○{/if}
                      </span>
                      <span class="plan-step-text">{step.title}</span>
                    </li>
                  {/each}
                </ul>
              {/if}
            </div>
          {:else}
            {@const formatted = formatSubagentToolLine(t.name, t.inputPreview)}
            <div class="tool-block" data-call-id={t.callId}>
              <button
                type="button"
                class="tool-row"
                aria-expanded={open}
                onclick={() => toggleSet(expandedTools, t.id)}
              >
                {#if open}<ChevronDown size={13} />{:else}<ChevronRight size={13} />{/if}
                <span class="tool-dot" class:running={!t.finished} class:ok={t.ok === true} class:fail={t.ok === false}></span>
                <span class="tool-verb">{formatted.verb}</span>
                {#if formatted.target}
                  <span class="mono tool-target ellipsis" title={formatted.target}>{formatted.target}</span>
                {/if}
                <span class="spacer"></span>
                {#if t.summary}
                  <span class="faint mono small ellipsis max-sum">{t.summary}</span>
                {:else if !t.finished}
                  <span class="faint mono small">running…</span>
                {/if}
                {#if !isChildSession && t.durationMs !== null}
                  <span class="faint mono num small">{formatDurationMs(t.durationMs)}</span>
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
          {/if}
        {:else if entry.item.kind === 'model_switch'}
          <div class="divider mono small">
            <span class="line"></span>
            <span class="div-label">
              Switched: {entry.item.fromModel} → {entry.item.toModel} ({entry.item.mode === 'handoff_bridge' ? 'handoff bridge' : entry.item.mode === 'same_runtime' ? 'in-place' : entry.item.mode === 'initial' ? 'initial' : 'native IR'})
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
          {@const sub = subagentById.get(entry.item.childSessionId)}
          {#if sub}
            <SubagentBlock subagent={sub} onopen={(id) => onopensubagent?.(id)} />
          {/if}
          {#if stream.runningSubagentsCount > 0 && entryIdx === lastSubagentEntryIdx}
            <div class="waiting-agents">
              <span class="wait-dot pulse" aria-hidden="true"></span>
              <span>Waiting on {stream.runningSubagentsCount} {stream.runningSubagentsCount === 1 ? 'agent' : 'agents'}</span>
            </div>
          {/if}
        {:else if entry.item.kind === 'error'}
          <div class="error-strip" role="alert">
            <span class="mono err-code">{entry.item.code}</span>
            <span class="err-msg">{entry.item.message}</span>
            {#if entry.item.retryable}<span class="badge small">retryable</span>{/if}
          </div>
        {/if}
      {/each}
    {/if}

      {#if stream.runningSubagentsCount > 0 && lastSubagentEntryIdx === -1}
        <div class="waiting-agents">
          <span class="wait-dot pulse" aria-hidden="true"></span>
          <span>Waiting on {stream.runningSubagentsCount} {stream.runningSubagentsCount === 1 ? 'agent' : 'agents'}</span>
        </div>
      {/if}

      {#if stream.isWorking && entries.length > 0 && !hasActiveThinking && stream.runningSubagentsCount === 0 && !stream.isStreamingAssistant}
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

  {#if stream.pendingApprovals.length > 0 || showDetectedQuestions}
    <div
      class="approvals-dock"
      role="region"
      aria-label={stream.pendingApprovals.length > 0 ? 'Pending tool approvals' : 'Quick reply questions'}
    >
      <div class="approvals-inner">
        {#each stream.pendingApprovals as ap (ap.request_id)}
        {#if ap.tool === 'ask_user'}
          <QuestionPopup
            questions={approvalQuestionsById.get(ap.request_id) ?? []}
            resetKey={ap.request_id}
            title="Question from agent"
            disabled={!app.control || stream.readonly}
            onsubmit={(formatted) => stream.respondApproval(ap.request_id, 'allow_once', formatted)}
          />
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
              {#if !isImmutableHardGuard(ap)}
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
              {/if}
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
      {#if showDetectedQuestions && detectedQuestionTurn}
        {@const itemId = detectedQuestionTurn.itemId}
        <QuestionPopup
          questions={detectedQuestionTurn.questions}
          resetKey={itemId}
          title="Quick reply"
          subtitle="Select options to answer the agent"
          dismissible
          disabled={!app.control || stream.readonly}
          ondismiss={() => (dismissedQuestionItemId = itemId)}
          onsubmit={(formatted) => {
            dismissedQuestionItemId = itemId;
            stream.sendPrompt(formatted, [], 'queue');
          }}
        />
      {/if}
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

  .stream {
    flex: 1;
    min-height: 0;
    overflow: auto;
    overflow-anchor: none;
    padding: 20px var(--harness-pad-right, 20px) 24px var(--harness-pad-left, 28px);
    display: flex;
    flex-direction: column;
  }
  .stream-inner {
    width: 100%;
    max-width: var(--harness-content-max-w, 1120px);
    margin: var(--harness-content-margin, 0 auto 0 0);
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
  .child-empty {
    padding: 16px 2px;
  }

  .parent-prompt-box {
    padding: 12px 14px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--panel);
    display: grid;
    gap: 6px;
  }
  .parent-prompt-lbl {
    font-size: 11px;
    font-weight: 500;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-3);
  }
  .parent-prompt-body {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-size: 13.5px;
    line-height: 1.55;
    color: var(--text-2);
  }

  .subagent-notice {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel);
    overflow: hidden;
  }
  .subagent-notice-summary {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 10px;
    background: var(--panel-2);
    font-size: 12px;
    color: var(--text-2);
    cursor: pointer;
    list-style: none;
    user-select: none;
    min-width: 0;
  }
  .subagent-notice-summary::-webkit-details-marker {
    display: none;
  }
  .subagent-notice-summary:hover {
    color: var(--text);
  }
  .subagent-notice-badge {
    font-size: 10px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    padding: 1px 6px;
    border-radius: 999px;
    color: var(--text-3);
    background: var(--panel);
    border: 1px solid var(--border);
    flex: none;
  }
  .subagent-notice-header {
    font-weight: 500;
    color: var(--text-2);
    min-width: 0;
  }
  .subagent-notice-summary .ts {
    padding-top: 0;
  }
  .subagent-notice-body {
    padding: 8px 10px;
    border-top: 1px solid var(--border);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-size: 12.5px;
    line-height: 1.5;
    color: var(--text-2);
    max-height: 280px;
    overflow: auto;
  }

  .waiting-agents {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    padding: 4px 2px;
    font-size: 12.5px;
    color: var(--text-3);
  }
  .wait-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--accent);
    flex: none;
  }
  .wait-dot.pulse {
    animation: pulse 1.6s ease-in-out infinite;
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
  .assistant-body {
    min-width: 0;
  }
  .assistant-block.streaming .assistant-body :global(.md),
  .assistant-block.streaming .assistant-body :global(.md > p:last-child) {
    display: inline;
  }
  .stream-caret {
    display: inline-block;
    width: 7px;
    height: 15px;
    margin-left: 3px;
    vertical-align: -2px;
    border-radius: 1px;
    background: var(--text);
    animation: caret-blink 1s steps(2, start) infinite;
  }
  @keyframes caret-blink {
    0%,
    100% {
      opacity: 1;
    }
    50% {
      opacity: 0.15;
    }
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
  .diff-head.collapsed {
    border-bottom: none;
  }
  .diff-toggle {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    padding: 0;
    border: none;
    background: transparent;
    color: inherit;
    font: inherit;
    cursor: pointer;
    text-align: left;
  }
  .diff-more {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 6px 10px;
    background: var(--panel-2);
    border-top: 1px solid var(--border);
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
  .code-exec-card {
    border: 1px solid color-mix(in srgb, var(--accent) 28%, var(--border));
    border-radius: var(--radius-sm);
    background: var(--panel);
    overflow: hidden;
  }
  .code-exec-head {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 5px 8px;
    background: color-mix(in srgb, var(--accent) 6%, var(--panel-2));
    border-bottom: 1px solid transparent;
    min-width: 0;
  }
  .code-exec-card:has(.code-exec-script-wrap) .code-exec-head,
  .code-exec-card:has(.code-exec-out-wrap) .code-exec-head {
    border-bottom-color: var(--border);
  }
  .code-exec-toggle {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    border: 0;
    background: transparent;
    padding: 0;
    color: var(--text);
    font-size: 12px;
    cursor: pointer;
    min-width: 0;
    text-align: left;
  }
  .code-exec-toggle :global(.code-exec-ic) {
    color: var(--accent);
    flex: none;
  }
  .code-exec-badge {
    font-size: 10px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    padding: 1px 5px;
    border-radius: 999px;
    color: var(--accent);
    background: var(--accent-soft);
    flex: none;
  }
  .code-exec-desc {
    font-weight: 500;
    color: var(--text);
    min-width: 0;
  }
  .code-exec-meta,
  .code-exec-sum {
    font-size: 11px;
    color: var(--text-3);
    flex-shrink: 1;
    max-width: 220px;
  }
  .code-copy-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 22px;
    height: 22px;
    border-radius: var(--radius-xs);
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-3);
    cursor: pointer;
    flex: none;
  }
  .code-copy-btn:hover {
    color: var(--text);
    background: var(--panel);
    border-color: var(--border);
  }
  .code-exec-script-wrap {
    background: var(--bg);
  }
  .code-exec-script {
    margin: 0;
    padding: 10px 12px;
    font-size: 12px;
    line-height: 1.5;
    max-height: 360px;
    overflow: auto;
    white-space: pre;
    tab-size: 2;
  }
  .code-exec-out-wrap {
    border-top: 1px solid var(--border);
    background: var(--panel);
  }
  .code-exec-out-bar {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 5px;
    padding: 4px 10px;
    border: 0;
    background: var(--panel-2);
    color: var(--text-3);
    font-size: 11px;
    cursor: pointer;
    text-align: left;
  }
  .code-exec-out-bar:hover {
    color: var(--text);
  }
  .code-exec-out {
    margin: 0;
    padding: 8px 12px;
    font-size: 11.5px;
    line-height: 1.45;
    max-height: 260px;
    overflow: auto;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    border-top: 1px solid var(--border);
  }

  .plan-card {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel);
    overflow: hidden;
  }
  .plan-head {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 5px 9px;
    border: 0;
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 12px;
    text-align: left;
    cursor: pointer;
    min-width: 0;
    transition: background-color 0.12s ease;
  }
  .plan-head:hover {
    background: var(--panel-3);
  }
  .plan-title {
    font-weight: 600;
    color: var(--text);
    flex: none;
  }
  .plan-count {
    font-size: 11px;
    color: var(--text-3);
    flex: none;
  }
  .plan-active-preview {
    font-size: 11.5px;
    color: var(--text-2);
    min-width: 0;
    flex: 1 1 auto;
  }
  .plan-steps {
    list-style: none;
    margin: 0;
    padding: 6px 10px 7px;
    display: grid;
    gap: 4px;
    border-top: 1px solid var(--border);
    background: var(--panel);
  }
  .plan-step {
    display: flex;
    align-items: baseline;
    gap: 7px;
    font-size: 12px;
    line-height: 1.45;
    color: var(--text-2);
    min-width: 0;
  }
  .plan-glyph {
    width: 12px;
    text-align: center;
    flex: none;
    font-size: 11px;
    color: var(--text-3);
  }
  .plan-step-text {
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .plan-step.status-done .plan-glyph {
    color: var(--ok, var(--completed));
  }
  .plan-step.status-done .plan-step-text {
    color: var(--text-3);
  }
  .plan-step.status-in_progress .plan-glyph {
    color: var(--accent);
  }
  .plan-step.status-in_progress .plan-step-text {
    color: var(--text);
    font-weight: 500;
  }
  .plan-step.status-blocked .plan-glyph {
    color: var(--failed);
  }
  .plan-step.status-blocked .plan-step-text {
    color: var(--failed);
  }

  .tool-block,
  .tool-group {
    display: grid;
    gap: 2px;
  }
  .stream:not(.restoring) .user-prompt:not(.menu-open):not(:nth-last-child(-n+10)),
  .stream:not(.restoring) .assistant-block:not(.streaming):not(.menu-open):not(:nth-last-child(-n+10)),
  .stream:not(.restoring) .tool-group:not(:nth-last-child(-n+10)),
  .stream:not(.restoring) .thinking-block:not(.live):not(:nth-last-child(-n+10)),
  .stream:not(.restoring) .diff-card:not(:nth-last-child(-n+10)),
  .stream:not(.restoring) .subagent-notice:not(:nth-last-child(-n+10)) {
    content-visibility: auto;
    contain-intrinsic-size: auto 72px;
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
  .tool-verb,
  .tool-summary {
    font-weight: 600;
    color: var(--text);
    flex: none;
  }
  .tool-target {
    color: var(--text-3);
    min-width: 0;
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
    padding: 10px var(--harness-pad-right, 20px) 10px var(--harness-pad-left, 28px);
    max-height: 45%;
    overflow: auto;
  }
  .approvals-inner {
    width: 100%;
    max-width: var(--harness-content-max-w, 1120px);
    margin: var(--harness-content-margin, 0 auto 0 0);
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
