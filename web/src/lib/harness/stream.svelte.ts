import { untrack } from 'svelte';
import { harnessWsPath, socketUrl } from '../api/client';
import type {
  ApprovalDecision,
  BoardItem,
  DiffHunk,
  EffortLevel,
  HarnessClientMessage,
  HarnessEvent,
  HarnessServerMessage,
  JsonValue,
  OutputStream,
  PendingApproval,
  PermissionMode,
  PromptQueueMode,
  SequencedHarnessEvent,
  Session,
  SessionDiffFile,
  SessionLoop,
  SessionStatus,
  SwitchMode,
  ToolCategory,
} from '../api/types.gen';
import { app } from '../app.svelte';
import { isLive } from '../status';
import { backoffDelay } from '../terminal/protocol';
import { stripAnsi } from './ansi';
import { usageStore } from './usage.svelte';

export type HarnessConnState = 'connecting' | 'open' | 'reconnecting' | 'exited' | 'closed';

export const EFFORT_ORDER: readonly EffortLevel[] = ['low', 'medium', 'high', 'xhigh'];
export const PERMISSION_ORDER: readonly PermissionMode[] = ['ask', 'auto_edit', 'plan', 'bypass'];

export function nextEffort(cur: EffortLevel, allowed?: readonly EffortLevel[]): EffortLevel {
  const list = allowed && allowed.length > 0 ? allowed : EFFORT_ORDER;
  const idx = list.indexOf(cur);
  return list[(idx + 1) % list.length] ?? 'medium';
}

export function nextPermissionMode(cur: PermissionMode): PermissionMode {
  const idx = PERMISSION_ORDER.indexOf(cur);
  return PERMISSION_ORDER[(idx + 1) % PERMISSION_ORDER.length] ?? 'ask';
}

export function permissionLabel(mode: PermissionMode): string {
  switch (mode) {
    case 'ask':
      return 'ask permissions';
    case 'auto_edit':
      return 'auto-edit on';
    case 'plan':
      return 'plan mode';
    case 'bypass':
      return 'bypass permissions on';
  }
}

export function formatTokens(n: number): string {
  if (n >= 1_000_000) {
    const v = n / 1_000_000;
    return `${v >= 10 ? Math.round(v) : v.toFixed(1)}M`;
  }
  if (n >= 1_000) {
    const v = n / 1_000;
    return `${v >= 100 ? Math.round(v) : v >= 10 ? Math.round(v) : v.toFixed(1)}k`;
  }
  return String(Math.max(0, Math.round(n)));
}

export function formatCost(usd: number): string {
  if (!Number.isFinite(usd) || usd <= 0) return '$0.00';
  if (usd < 0.01) return `$${usd.toFixed(4)}`;
  return `$${usd.toFixed(2)}`;
}

export function formatDurationMs(ms: number): string {
  const safe = Math.max(0, ms);
  if (safe < 1000) return `${Math.round(safe)}ms`;
  const secs = safe / 1000;
  if (secs < 60) return `${secs.toFixed(1)}s`;
  const m = Math.floor(secs / 60);
  const s = Math.floor(secs % 60);
  return `${m}m ${String(s).padStart(2, '0')}s`;
}

export function engineBadgeLabel(session: Pick<Session, 'engine_kind' | 'provider_id'>): string {
  if (session.engine_kind === 'native') return 'Native';
  if (session.engine_kind === 'pty') return 'PTY';
  switch (session.provider_id) {
    case 'codex':
      return 'Codex';
    case 'claude_code':
      return 'Claude Sub';
    case 'opencode':
      return 'OpenCode';
    case 'copilot':
      return 'Copilot';
    case 'gemini_cli':
      return 'Gemini CLI';
    default:
      return 'ACP';
  }
}

export type StreamItem =
  | {
      kind: 'user';
      id: string;
      turnId: string;
      turnSeq: number;
      ts: number;
      text: string;
      attachments: string[];
      pending?: boolean;
      sentAfterSeq?: number;
    }
  | {
      kind: 'thinking';
      id: string;
      turnId: string;
      turnSeq: number;
      ts: number;
      text: string;
      done: boolean;
      durationMs: number | null;
    }
  | {
      kind: 'assistant';
      id: string;
      turnId: string;
      turnSeq: number;
      ts: number;
      text: string;
    }
  | {
      kind: 'tool';
      id: string;
      turnId: string;
      turnSeq: number;
      callId: string;
      ts: number;
      name: string;
      category: ToolCategory;
      inputPreview: JsonValue;
      output: string;
      stderr: string;
      ok: boolean | null;
      durationMs: number | null;
      summary: string | null;
      finished: boolean;
    }
  | {
      kind: 'file_diff';
      id: string;
      turnId: string;
      turnSeq: number;
      callId: string;
      ts: number;
      path: string;
      hunks: DiffHunk[];
      checkpointId: string;
      linesAdded: number;
      linesRemoved: number;
      reverted: boolean;
    }
  | {
      kind: 'model_switch';
      id: string;
      ts: number;
      fromProvider: string;
      fromModel: string;
      toProvider: string;
      toModel: string;
      mode: SwitchMode;
    }
  | {
      kind: 'compacted';
      id: string;
      ts: number;
      beforeTokens: number;
      afterTokens: number;
      summaryPreview: string;
    }
  | {
      kind: 'rewound';
      id: string;
      ts: number;
      targetTurnSeq: number;
      restoredFiles: string[];
      removedTurns: number;
    }
  | {
      kind: 'subagent';
      id: string;
      ts: number;
      childSessionId: string;
      role: string;
      status: SessionStatus;
    }
  | {
      kind: 'error';
      id: string;
      ts: number;
      code: string;
      message: string;
      retryable: boolean;
    };

export interface AuditEntry {
  id: string;
  ts: number;
  kind: 'tool' | 'approval' | 'error' | 'model' | 'mode';
  title: string;
  detail: string;
  ok: boolean | null;
  durationMs: number | null;
  category?: ToolCategory;
  callId?: string;
}

export interface SubagentActivityItem {
  id: string;
  ts: number;
  kind: string;
  text: string;
  toolName?: string;
  ok?: boolean | null;
}

export interface SubagentEntry {
  id: string;
  role: string;
  status: SessionStatus;
  ts: number;
  kind: 'session' | 'tool';
  toolCallId?: string;
  prompt?: string;
  model?: string;
  output?: string;
  summary?: string;
  durationMs?: number | null;
  turnSeq?: number;
  activity?: SubagentActivityItem[];
}

const SUBAGENT_TOOL_NAME_RE = /^(?:invoke_subagent|spawn_subagent|task|agent)$/i;

export function isSubagentTool(
  name: string,
  category: ToolCategory,
  inputPreview: JsonValue,
): boolean {
  if (category === 'agent') return true;
  const trimmed = name.trim();
  if (SUBAGENT_TOOL_NAME_RE.test(trimmed) || /subagent/i.test(trimmed)) return true;
  if (typeof inputPreview === 'object' && inputPreview !== null && !Array.isArray(inputPreview)) {
    const obj = inputPreview as Record<string, JsonValue>;
    if ('Role' in obj && 'TypeName' in obj && obj.Role !== null && obj.TypeName !== null) {
      return true;
    }
    if ('subagent_type' in obj && obj.subagent_type !== null) {
      return true;
    }
  }
  return false;
}

function truncateSubagentRole(s: string): string {
  return s.length > 60 ? `${s.slice(0, 59)}…` : s;
}

export function extractSubagentRole(name: string, inputPreview: JsonValue): string {
  if (typeof inputPreview === 'object' && inputPreview !== null && !Array.isArray(inputPreview)) {
    const obj = inputPreview as Record<string, JsonValue>;
    const roleVal = typeof obj.Role === 'string' ? obj.Role.trim() : '';
    const typeVal = typeof obj.TypeName === 'string' ? obj.TypeName.trim() : '';
    if (roleVal && typeVal) {
      return truncateSubagentRole(`${roleVal} (${typeVal})`);
    }
    for (const key of ['Role', 'role', 'description', 'subagent_type', 'TypeName', 'agent'] as const) {
      const v = obj[key];
      if (typeof v === 'string') {
        const cleaned = v.trim();
        if (cleaned) return truncateSubagentRole(cleaned);
      }
    }
  }
  return name;
}

export function extractSubagentPrompt(inputPreview: JsonValue): string | undefined {
  if (typeof inputPreview === 'object' && inputPreview !== null && !Array.isArray(inputPreview)) {
    const obj = inputPreview as Record<string, JsonValue>;
    for (const key of ['Prompt', 'prompt', 'task', 'instructions', 'description'] as const) {
      const v = obj[key];
      if (typeof v === 'string') {
        const cleaned = v.trim();
        if (cleaned) return cleaned;
      }
    }
  }
  return undefined;
}

export function extractSubagentModel(inputPreview: JsonValue): string | undefined {
  if (typeof inputPreview === 'object' && inputPreview !== null && !Array.isArray(inputPreview)) {
    const obj = inputPreview as Record<string, JsonValue>;
    for (const key of ['Model', 'model', 'model_id', 'subagent_type'] as const) {
      const v = obj[key];
      if (typeof v === 'string') {
        const cleaned = v.trim();
        if (cleaned) return cleaned;
      }
    }
  }
  return undefined;
}

function isEmptyInputPreview(v: JsonValue): boolean {
  if (v === null || v === undefined) return true;
  if (typeof v === 'string') return v.trim().length === 0;
  if (Array.isArray(v)) return v.length === 0;
  if (typeof v === 'object') return Object.keys(v).length === 0;
  return false;
}

function sameAttachments(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((v, i) => v === b[i]);
}

function isServerMessage(v: unknown): v is HarnessServerMessage {
  if (typeof v !== 'object' || v === null || !('type' in v)) return false;
  const t = (v as { type?: unknown }).type;
  return (
    t === 'snapshot' ||
    t === 'replay' ||
    t === 'event' ||
    t === 'readonly' ||
    t === 'lag_reset' ||
    t === 'exit'
  );
}

/**
 * Reactive WebSocket store for a single native/runtime harness session.
 */
export class HarnessStreamStore {
  readonly sessionId: string;

  session: Session = $state.raw({} as Session);
  conn: HarnessConnState = $state('connecting');
  readonly = $state(false);
  hasSnapshot = $state(false);

  items: StreamItem[] = $state.raw([]);
  clearedBeforeIndex = $state(0);
  board: BoardItem[] = $state.raw([]);
  pendingApprovals: PendingApproval[] = $state.raw([]);
  queuedPrompts: string[] = $state.raw([]);
  loops: SessionLoop[] = $state.raw([]);
  subagentIds: string[] = $state.raw([]);
  subagents: SubagentEntry[] = $state.raw([]);
  auditLog: AuditEntry[] = $state.raw([]);
  liveDiffs: SessionDiffFile[] = $state.raw([]);

  status: SessionStatus = $state('idle');
  providerId: string = $state('');
  modelId: string = $state('');
  effort: EffortLevel = $state('medium');
  permissionMode: PermissionMode = $state('ask');

  tokensIn = $state(0);
  tokensOut = $state(0);
  cacheRead = $state(0);
  cacheWrite = $state(0);
  contextUsed = $state(0);
  contextLimit = $state(0);
  costUsd = $state(0);

  activeTurnId: string | null = $state(null);
  turnStartedAt: number | null = $state(null);

  visibleItems: StreamItem[] = $derived(
    this.clearedBeforeIndex > 0 ? this.items.slice(this.clearedBeforeIndex) : this.items,
  );
  isWorking: boolean = $derived(this.status === 'working' || this.status === 'starting');
  changedFilesCount: number = $derived(this.liveDiffs.length);
  latestTurnSeq: number = $derived.by(() => {
    let max = 0;
    for (const it of this.items) {
      if ('turnSeq' in it && it.turnSeq > max) max = it.turnSeq;
    }
    return max;
  });

  latestPreview: string = $derived.by(() => {
    for (let i = this.items.length - 1; i >= 0; i--) {
      const it = this.items[i];
      if (!it) continue;
      if (it.kind === 'tool') {
        const prefix = it.finished ? (it.ok ? '✓' : '✕') : '⋯';
        return `${prefix} ${it.name}${it.summary ? `: ${it.summary}` : ''}`;
      }
      if (it.kind === 'file_diff') {
        return `Edited ${it.path} (+${it.linesAdded} -${it.linesRemoved})`;
      }
      if (it.kind === 'assistant' && it.text.trim()) {
        const clean = it.text.trim().replace(/\s+/g, ' ');
        return clean.length > 140 ? `${clean.slice(0, 140)}…` : clean;
      }
      if (it.kind === 'thinking' && !it.done) {
        return 'Thinking…';
      }
      if (it.kind === 'rewound') {
        return `Rewound to turn #${it.targetTurnSeq}`;
      }
      if (it.kind === 'error') {
        return `Error: ${it.message}`;
      }
      if (it.kind === 'user' && it.text.trim()) {
        return `> ${it.text.trim().slice(0, 120)}`;
      }
    }
    return '';
  });

  #ws: WebSocket | null = null;
  #lastSeq = 0;
  #attempt = 0;
  #timer: ReturnType<typeof setTimeout> | undefined;
  #disposed = false;
  #started = false;
  #gen = 0;
  #toolIndexByCall = new Map<string, number>();
  #auditIndexByCall = new Map<string, number>();
  #diffByPath = new Map<string, SessionDiffFile>();
  #subagentById = new Map<string, SubagentEntry>();
  #subagentItemIndexBySession = new Map<string, number>();
  #turnCounter = 0;
  #turnSeqById = new Map<string, number>();
  #pendingUserSeq = 0;
  #subagentActivitySeq = 0;
  #sawQueueUpdated = false;

  #findSubagentByCallId(callId: string): SubagentEntry | undefined {
    const byTool = this.#subagentById.get(`tool:${callId}`);
    if (byTool) return byTool;
    const direct = this.#subagentById.get(callId);
    if (direct) return direct;
    for (const sub of this.#subagentById.values()) {
      if (sub.toolCallId === callId) return sub;
    }
    return undefined;
  }

  #finalizeWorkingToolSubagents(finalStatus: SessionStatus): boolean {
    let changed = false;
    for (const [id, sub] of this.#subagentById) {
      if (sub.kind === 'tool' && (sub.status === 'working' || sub.status === 'starting')) {
        this.#subagentById.set(id, { ...sub, status: finalStatus });
        changed = true;
      }
    }
    return changed;
  }

  #finalizeOpenThinking(items: StreamItem[], ts: number, turnId?: string): void {
    for (let i = 0; i < items.length; i++) {
      const it = items[i];
      if (
        it &&
        it.kind === 'thinking' &&
        !it.done &&
        (turnId === undefined || it.turnId === turnId)
      ) {
        items[i] = {
          ...it,
          done: true,
          durationMs: Math.max(0, ts - it.ts),
        };
      }
    }
  }

  #turnSeqFor(turnId: string, authoritativeSeq?: number | null): number {
    if (authoritativeSeq !== null && authoritativeSeq !== undefined) {
      this.#turnSeqById.set(turnId, authoritativeSeq);
      if (authoritativeSeq > this.#turnCounter) this.#turnCounter = authoritativeSeq;
      return authoritativeSeq;
    }
    const existing = this.#turnSeqById.get(turnId);
    if (existing !== undefined) return existing;
    const m = /^hist-(\d+)$/.exec(turnId);
    const next = m ? Number(m[1]) : ++this.#turnCounter;
    if (next > this.#turnCounter) this.#turnCounter = next;
    this.#turnSeqById.set(turnId, next);
    return next;
  }

  constructor(initial: Session) {
    this.sessionId = initial.id;
    this.#syncFromSession(initial);
  }

  #syncFromSession(s: Session): void {
    this.session = s;
    this.status = s.status;
    this.providerId = s.provider_id ?? this.providerId;
    this.modelId = s.model_id ?? this.modelId;
    if (s.effort) this.effort = s.effort;
    if (s.permission_mode) this.permissionMode = s.permission_mode;
    this.tokensIn = s.tokens_in;
    this.tokensOut = s.tokens_out;
    this.cacheRead = s.cache_read_tokens;
    this.cacheWrite = s.cache_write_tokens;
    this.contextUsed = s.context_used;
    this.contextLimit = s.context_limit;
    this.costUsd = s.cost_usd;
  }

  /** Called when the global `app.sessions` store receives an updated Session row. */
  updateSessionMeta(s: Session): void {
    if (s.id !== this.sessionId) return;
    untrack(() => {
      const wasLive = isLive(this.status);
      const nowLive = isLive(s.status);
      this.session = s;
      if (!this.hasSnapshot || this.conn !== 'open') {
        this.#syncFromSession(s);
      } else {
        // Keep status/title/branch synchronized even between turn events.
        this.status = s.status;
        if (!nowLive) {
          this.activeTurnId = null;
          this.turnStartedAt = null;
        }
      }
      if (this.#started && !this.#disposed && nowLive && (!wasLive || this.conn === 'exited')) {
        this.#reconnectFresh();
      }
    });
  }

  connect(): void {
    if (this.#disposed) return;
    this.#started = true;
    this.#connectInternal();
  }

  dispose(): void {
    this.#disposed = true;
    this.#started = false;
    this.#gen++;
    clearTimeout(this.#timer);
    if (this.#ws) {
      this.#ws.close(1000);
      this.#ws = null;
    }
    this.conn = 'closed';
  }

  #reconnectFresh(): void {
    clearTimeout(this.#timer);
    this.#timer = undefined;
    if (this.#ws) {
      const old = this.#ws;
      this.#ws = null;
      old.close(1000);
    }
    this.#lastSeq = 0;
    this.#attempt = 0;
    this.#connectInternal();
  }

  #connectInternal(): void {
    if (this.#disposed) return;
    this.conn = this.#attempt === 0 ? 'connecting' : 'reconnecting';
    this.readonly = false;
    const gen = ++this.#gen;
    const seq = this.#lastSeq;
    socketUrl(harnessWsPath(this.sessionId)).then(
      (baseUrl) => {
        if (this.#disposed || gen !== this.#gen) return;
        const url =
          seq > 0 ? `${baseUrl}${baseUrl.includes('?') ? '&' : '?'}after_seq=${seq}` : baseUrl;
        this.#openSocket(url, gen);
      },
      () => {
        if (this.#disposed || gen !== this.#gen) return;
        this.#scheduleRetry();
      },
    );
  }

  #openSocket(url: string, gen: number): void {
    const ws = new WebSocket(url);
    this.#ws = ws;
    ws.onopen = () => {
      if (this.#disposed || gen !== this.#gen) {
        ws.close(1000);
        return;
      }
      this.#attempt = 0;
      this.conn = 'open';
    };
    ws.onmessage = (ev: MessageEvent<unknown>) => {
      if (this.#disposed || gen !== this.#gen || typeof ev.data !== 'string') return;
      this.#handleRaw(ev.data);
    };
    ws.onclose = () => {
      if (this.#disposed || this.#ws !== ws) return;
      this.#ws = null;
      if (this.conn === 'exited') return;
      this.#scheduleRetry();
    };
  }

  #scheduleRetry(): void {
    if (this.#disposed) return;
    const live = app.sessionById.get(this.sessionId);
    if (live && !isLive(live.status) && this.hasSnapshot) {
      this.conn = 'exited';
      return;
    }
    this.conn = 'reconnecting';
    this.#timer = setTimeout(() => this.#connectInternal(), backoffDelay(this.#attempt++));
  }

  #handleRaw(raw: string): void {
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch {
      console.warn('blirp: ignoring malformed harness ws frame');
      return;
    }
    if (!isServerMessage(parsed)) return;
    switch (parsed.type) {
      case 'snapshot': {
        this.hasSnapshot = true;
        this.#syncFromSession(parsed.session);
        this.board = parsed.board;
        this.pendingApprovals = parsed.pending_approvals;
        this.queuedPrompts = parsed.queued_prompts;
        this.subagentIds = parsed.subagent_ids;
        this.#rebuildFromEvents(parsed.events);
        this.#lastSeq = parsed.last_seq;
        const sessionLive = isLive(parsed.session.status);
        const linkedCallIds = new Set<string>();
        for (const sub of this.#subagentById.values()) {
          if (sub.toolCallId) linkedCallIds.add(sub.toolCallId);
        }
        const unlinkedSpawnTools = this.items.filter(
          (it): it is Extract<StreamItem, { kind: 'tool' }> =>
            it.kind === 'tool' && it.name === 'spawn_subagent' && !linkedCallIds.has(it.callId),
        );
        const takeSpawnTool = (
          childId: string,
          roleHint?: string,
        ): Extract<StreamItem, { kind: 'tool' }> | undefined => {
          let idx = unlinkedSpawnTools.findIndex(
            (it) =>
              it.output.includes(childId) || (it.summary !== null && it.summary.includes(childId)),
          );
          if (idx === -1 && roleHint) {
            idx = unlinkedSpawnTools.findIndex(
              (it) => extractSubagentRole(it.name, it.inputPreview) === roleHint,
            );
          }
          if (idx === -1 && unlinkedSpawnTools.length > 0) {
            idx = 0;
          }
          if (idx === -1) return undefined;
          const [matched] = unlinkedSpawnTools.splice(idx, 1);
          return matched;
        };
        for (const id of parsed.subagent_ids) {
          const existing = this.#subagentById.get(id);
          if (!existing) {
            const known = app.sessionById.get(id);
            const matchedTool = takeSpawnTool(id, known?.title ?? undefined);
            const prompt = matchedTool
              ? extractSubagentPrompt(matchedTool.inputPreview)
              : undefined;
            const model = matchedTool ? extractSubagentModel(matchedTool.inputPreview) : undefined;
            this.#subagentById.set(id, {
              id,
              role:
                known?.title ??
                (matchedTool
                  ? extractSubagentRole(matchedTool.name, matchedTool.inputPreview)
                  : 'Subagent'),
              status: known?.status ?? (sessionLive ? 'working' : 'completed'),
              ts: known?.started_at ?? matchedTool?.ts ?? Date.now(),
              kind: 'session',
              ...(matchedTool ? { toolCallId: matchedTool.callId } : {}),
              ...(prompt !== undefined ? { prompt } : {}),
              ...(model !== undefined ? { model } : {}),
              ...(matchedTool && matchedTool.output ? { output: matchedTool.output } : {}),
              ...(matchedTool && matchedTool.summary !== null
                ? { summary: matchedTool.summary }
                : {}),
              ...(matchedTool && matchedTool.durationMs !== null
                ? { durationMs: matchedTool.durationMs }
                : {}),
              ...(matchedTool ? { turnSeq: matchedTool.turnSeq } : {}),
            });
          } else if (existing.kind === 'session' && !existing.toolCallId) {
            const matchedTool = takeSpawnTool(id, existing.role || undefined);
            if (matchedTool) {
              const prompt =
                existing.prompt ?? extractSubagentPrompt(matchedTool.inputPreview);
              const model = existing.model ?? extractSubagentModel(matchedTool.inputPreview);
              const output =
                existing.output ?? (matchedTool.output ? matchedTool.output : undefined);
              const summary =
                existing.summary ?? (matchedTool.summary !== null ? matchedTool.summary : undefined);
              const durationMs =
                existing.durationMs !== undefined
                  ? existing.durationMs
                  : matchedTool.durationMs !== null
                    ? matchedTool.durationMs
                    : undefined;
              this.#subagentById.set(id, {
                ...existing,
                toolCallId: matchedTool.callId,
                ...(prompt !== undefined ? { prompt } : {}),
                ...(model !== undefined ? { model } : {}),
                ...(output !== undefined ? { output } : {}),
                ...(summary !== undefined ? { summary } : {}),
                ...(durationMs !== undefined ? { durationMs } : {}),
                ...(existing.turnSeq === undefined ? { turnSeq: matchedTool.turnSeq } : {}),
              });
            }
          }
        }
        if (!sessionLive) {
          const finalSubStatus: SessionStatus =
            parsed.session.status === 'failed'
              ? 'failed'
              : parsed.session.status === 'detached'
                ? 'detached'
                : 'completed';
          this.#finalizeWorkingToolSubagents(finalSubStatus);
          this.activeTurnId = null;
          this.turnStartedAt = null;
          if (this.items.some((it) => it.kind === 'thinking' && !it.done)) {
            const next = [...this.items];
            this.#finalizeOpenThinking(
              next,
              parsed.session.ended_at ?? parsed.session.last_activity_at ?? Date.now(),
            );
            this.items = next;
          }
        }
        this.subagents = [...this.#subagentById.values()];
        this.loops = parsed.loops ?? [];
        break;
      }
      case 'replay': {
        this.#applyBatch(parsed.events);
        if (parsed.last_seq > this.#lastSeq) this.#lastSeq = parsed.last_seq;
        break;
      }
      case 'event': {
        if (parsed.entry.seq === 0 || parsed.entry.seq > this.#lastSeq) {
          this.#applyBatch([parsed.entry]);
          if (parsed.entry.seq > this.#lastSeq) this.#lastSeq = parsed.entry.seq;
        }
        break;
      }
      case 'readonly': {
        this.readonly = true;
        break;
      }
      case 'lag_reset': {
        // Server immediately follows `lag_reset` with a full `snapshot` on the same socket.
        this.#lastSeq = 0;
        break;
      }
      case 'exit': {
        this.status = parsed.status;
        this.activeTurnId = null;
        this.turnStartedAt = null;
        if (this.items.some((it) => it.kind === 'thinking' && !it.done)) {
          const next = [...this.items];
          this.#finalizeOpenThinking(next, Date.now());
          this.items = next;
        }
        const finalSubStatus: SessionStatus =
          parsed.status === 'failed'
            ? 'failed'
            : parsed.status === 'detached'
              ? 'detached'
              : 'completed';
        if (this.#finalizeWorkingToolSubagents(finalSubStatus)) {
          this.subagents = [...this.#subagentById.values()];
        }
        this.conn = 'exited';
        break;
      }
    }
  }

  #rebuildFromEvents(events: readonly SequencedHarnessEvent[]): void {
    const priorPending = this.items.filter(
      (it): it is Extract<StreamItem, { kind: 'user' }> => it.kind === 'user' && it.pending === true,
    );
    const items: StreamItem[] = [];
    const audit: AuditEntry[] = [];
    this.#toolIndexByCall.clear();
    this.#auditIndexByCall.clear();
    this.#diffByPath.clear();
    this.#subagentById.clear();
    this.#subagentItemIndexBySession.clear();
    this.#turnCounter = 0;
    this.#turnSeqById.clear();
    this.activeTurnId = null;
    this.turnStartedAt = null;

    const serverUsers: {
      seq: number;
      text: string;
      attachments: readonly string[];
      consumed: boolean;
    }[] = [];
    for (const entry of events) {
      if (entry.event.type === 'user_message') {
        serverUsers.push({
          seq: entry.seq,
          text: entry.event.text,
          attachments: entry.event.attachments,
          consumed: false,
        });
      }
      this.#reduceEvent(entry, items, audit, true);
    }
    for (const pending of priorPending) {
      const minSeq = pending.sentAfterSeq ?? 0;
      const match = serverUsers.find(
        (srv) =>
          !srv.consumed &&
          srv.seq > minSeq &&
          srv.text.trim() === pending.text.trim() &&
          sameAttachments(srv.attachments, pending.attachments),
      );
      if (match) {
        match.consumed = true;
      } else {
        items.push(pending);
      }
    }
    this.items = items;
    this.auditLog = audit;
    this.liveDiffs = [...this.#diffByPath.values()];
    this.subagents = [...this.#subagentById.values()];
  }

  #applyBatch(entries: readonly SequencedHarnessEvent[]): void {
    if (entries.length === 0) return;
    const items = [...this.items];
    const audit = [...this.auditLog];
    let diffsChanged = false;
    let subagentsChanged = false;

    for (const entry of entries) {
      const res = this.#reduceEvent(entry, items, audit, false);
      if (res.diffChanged) diffsChanged = true;
      if (res.subagentChanged) subagentsChanged = true;
    }

    this.items = items;
    this.auditLog = audit;
    if (diffsChanged) this.liveDiffs = [...this.#diffByPath.values()];
    if (subagentsChanged) this.subagents = [...this.#subagentById.values()];
  }

  #reduceEvent(
    entry: SequencedHarnessEvent,
    items: StreamItem[],
    audit: AuditEntry[],
    replayingSnapshot: boolean,
  ): { diffChanged: boolean; subagentChanged: boolean } {
    const ev: HarnessEvent = entry.event;
    const seq = entry.seq;
    const ts = entry.ts;
    let diffChanged = false;
    let subagentChanged = false;

    switch (ev.type) {
      case 'user_message': {
        this.#finalizeOpenThinking(items, ts);
        const turnSeq = this.#turnSeqFor(ev.turn_id, ev.turn_seq);
        const authoritative: StreamItem = {
          kind: 'user',
          id: `u-${seq}`,
          turnId: ev.turn_id,
          turnSeq,
          ts,
          text: ev.text,
          attachments: ev.attachments,
        };
        const pendingIdx = items.findIndex(
          (it) =>
            it.kind === 'user' &&
            it.pending === true &&
            it.text.trim() === ev.text.trim() &&
            sameAttachments(it.attachments, ev.attachments),
        );
        if (pendingIdx !== -1) {
          items[pendingIdx] = authoritative;
        } else {
          items.push(authoritative);
        }
        if (
          !replayingSnapshot &&
          !this.#sawQueueUpdated &&
          ev.turn_seq !== null &&
          this.queuedPrompts.length > 0
        ) {
          const head = this.queuedPrompts[0];
          const attachLabel =
            ev.text === '' && ev.attachments.length > 0
              ? `[${ev.attachments.length} attachment(s)]`
              : null;
          if (head === ev.text || (attachLabel !== null && head === attachLabel)) {
            this.queuedPrompts = this.queuedPrompts.slice(1);
          }
        }
        break;
      }
      case 'turn_started': {
        this.#finalizeOpenThinking(items, ts);
        this.#turnSeqFor(ev.turn_id);
        this.activeTurnId = ev.turn_id;
        this.turnStartedAt = ts;
        this.status = 'working';
        this.providerId = ev.provider_id;
        this.modelId = ev.model_id;
        this.effort = ev.effort;
        break;
      }
      case 'thinking_delta': {
        const turnSeq = this.#turnSeqFor(ev.turn_id);
        const last = items[items.length - 1];
        if (last && last.kind === 'thinking' && last.turnId === ev.turn_id && !last.done) {
          items[items.length - 1] = { ...last, text: last.text + ev.text };
        } else {
          this.#finalizeOpenThinking(items, ts);
          items.push({
            kind: 'thinking',
            id: `th-${seq}`,
            turnId: ev.turn_id,
            turnSeq,
            ts,
            text: ev.text,
            done: false,
            durationMs: null,
          });
        }
        break;
      }
      case 'thinking_done': {
        for (let i = items.length - 1; i >= 0; i--) {
          const it = items[i];
          if (it && it.kind === 'thinking' && it.turnId === ev.turn_id && !it.done) {
            items[i] = { ...it, done: true, durationMs: ev.duration_ms };
            break;
          }
        }
        break;
      }
      case 'text_delta': {
        this.#finalizeOpenThinking(items, ts, ev.turn_id);
        const turnSeq = this.#turnSeqFor(ev.turn_id);
        const last = items[items.length - 1];
        if (last && last.kind === 'assistant' && last.turnId === ev.turn_id) {
          items[items.length - 1] = { ...last, text: last.text + ev.text };
        } else {
          items.push({
            kind: 'assistant',
            id: `a-${seq}`,
            turnId: ev.turn_id,
            turnSeq,
            ts,
            text: ev.text,
          });
        }
        break;
      }
      case 'tool_call_started': {
        this.#finalizeOpenThinking(items, ts, ev.turn_id);
        const turnSeq = this.#turnSeqFor(ev.turn_id);
        const existingIdx = this.#toolIndexByCall.get(ev.call_id);
        if (existingIdx !== undefined) {
          const cur = items[existingIdx];
          let nextInputPreview = ev.input_preview;
          if (cur && cur.kind === 'tool') {
            const hasNewInput =
              !isEmptyInputPreview(ev.input_preview) || isEmptyInputPreview(cur.inputPreview);
            nextInputPreview = hasNewInput ? ev.input_preview : cur.inputPreview;
            items[existingIdx] = {
              ...cur,
              inputPreview: nextInputPreview,
            };
          }
          const aIdx = this.#auditIndexByCall.get(ev.call_id);
          if (aIdx !== undefined) {
            const curAudit = audit[aIdx];
            if (curAudit) {
              const nextDetail = summarizeInput(nextInputPreview);
              if (nextDetail) {
                audit[aIdx] = {
                  ...curAudit,
                  detail: nextDetail,
                };
              }
            }
          }
          if (
            isSubagentTool(ev.name, ev.category, nextInputPreview) &&
            ev.name !== 'spawn_subagent'
          ) {
            const subId = `tool:${ev.call_id}`;
            const existingSub = this.#subagentById.get(subId);
            const nextRole = extractSubagentRole(ev.name, nextInputPreview);
            const nextPrompt = extractSubagentPrompt(nextInputPreview);
            const nextModel = extractSubagentModel(nextInputPreview);
            if (existingSub) {
              this.#subagentById.set(subId, {
                ...existingSub,
                role: nextRole,
                ...(nextPrompt !== undefined ? { prompt: nextPrompt } : {}),
                ...(nextModel !== undefined ? { model: nextModel } : {}),
              });
            } else {
              const existingItem = items[existingIdx];
              const subStatus: SessionStatus =
                existingItem && existingItem.kind === 'tool' && existingItem.finished
                  ? existingItem.ok
                    ? 'completed'
                    : 'failed'
                  : 'working';
              const subOutput =
                existingItem && existingItem.kind === 'tool' && existingItem.output
                  ? existingItem.output
                  : undefined;
              const subSummary =
                existingItem && existingItem.kind === 'tool' && existingItem.summary !== null
                  ? existingItem.summary
                  : undefined;
              const subDurationMs =
                existingItem && existingItem.kind === 'tool' && existingItem.durationMs !== null
                  ? existingItem.durationMs
                  : undefined;
              this.#subagentById.set(subId, {
                id: subId,
                role: nextRole,
                status: subStatus,
                ts: existingItem ? existingItem.ts : ts,
                kind: 'tool',
                toolCallId: ev.call_id,
                turnSeq:
                  existingItem && 'turnSeq' in existingItem ? existingItem.turnSeq : turnSeq,
                ...(nextPrompt !== undefined ? { prompt: nextPrompt } : {}),
                ...(nextModel !== undefined ? { model: nextModel } : {}),
                ...(subOutput !== undefined ? { output: subOutput } : {}),
                ...(subSummary !== undefined ? { summary: subSummary } : {}),
                ...(subDurationMs !== undefined ? { durationMs: subDurationMs } : {}),
              });
            }
            subagentChanged = true;
          }
          break;
        }
        const idx = items.length;
        this.#toolIndexByCall.set(ev.call_id, idx);
        items.push({
          kind: 'tool',
          id: `tc-${seq}`,
          turnId: ev.turn_id,
          turnSeq,
          callId: ev.call_id,
          ts,
          name: ev.name,
          category: ev.category,
          inputPreview: ev.input_preview,
          output: '',
          stderr: '',
          ok: null,
          durationMs: null,
          summary: null,
          finished: false,
        });
        const aIdx = audit.length;
        this.#auditIndexByCall.set(ev.call_id, aIdx);
        audit.push({
          id: `aud-${seq}`,
          ts,
          kind: 'tool',
          title: ev.name,
          detail: summarizeInput(ev.input_preview),
          ok: null,
          durationMs: null,
          category: ev.category,
          callId: ev.call_id,
        });
        if (
          isSubagentTool(ev.name, ev.category, ev.input_preview) &&
          ev.name !== 'spawn_subagent'
        ) {
          const subId = `tool:${ev.call_id}`;
          const existingSub = this.#subagentById.get(subId);
          const prompt = extractSubagentPrompt(ev.input_preview);
          const model = extractSubagentModel(ev.input_preview);
          this.#subagentById.set(subId, {
            id: subId,
            role: extractSubagentRole(ev.name, ev.input_preview),
            status: existingSub?.status ?? 'working',
            ts: existingSub ? existingSub.ts : ts,
            kind: 'tool',
            toolCallId: ev.call_id,
            turnSeq,
            ...(prompt !== undefined ? { prompt } : {}),
            ...(model !== undefined ? { model } : {}),
            ...(existingSub?.activity !== undefined ? { activity: existingSub.activity } : {}),
          });
          subagentChanged = true;
        }
        break;
      }
      case 'tool_output_delta': {
        const idx = this.#toolIndexByCall.get(ev.call_id);
        if (idx !== undefined) {
          const cur = items[idx];
          if (cur && cur.kind === 'tool') {
            items[idx] = {
              ...cur,
              output: cur.output + ev.chunk,
              stderr: ev.stream === 'stderr' ? cur.stderr + ev.chunk : cur.stderr,
            };
          }
        }
        const existingSub = this.#findSubagentByCallId(ev.call_id);
        if (existingSub) {
          this.#subagentById.set(existingSub.id, {
            ...existingSub,
            output: (existingSub.output ?? '') + ev.chunk,
          });
          subagentChanged = true;
        }
        break;
      }
      case 'file_diff': {
        this.#finalizeOpenThinking(items, ts, ev.turn_id);
        const turnSeq = this.#turnSeqFor(ev.turn_id);
        items.push({
          kind: 'file_diff',
          id: `fd-${seq}`,
          turnId: ev.turn_id,
          turnSeq,
          callId: ev.call_id,
          ts,
          path: ev.path,
          hunks: ev.hunks,
          checkpointId: ev.checkpoint_id,
          linesAdded: ev.lines_added,
          linesRemoved: ev.lines_removed,
          reverted: false,
        });
        this.#diffByPath.set(ev.path, {
          path: ev.path,
          checkpoint_id: ev.checkpoint_id,
          lines_added: ev.lines_added,
          lines_removed: ev.lines_removed,
          hunks: ev.hunks,
        });
        diffChanged = true;
        break;
      }
      case 'tool_call_finished': {
        const idx = this.#toolIndexByCall.get(ev.call_id);
        if (idx !== undefined) {
          const cur = items[idx];
          if (cur && cur.kind === 'tool') {
            items[idx] = {
              ...cur,
              ok: ev.ok,
              durationMs: ev.duration_ms,
              summary: ev.summary,
              finished: true,
            };
          }
        }
        const aIdx = this.#auditIndexByCall.get(ev.call_id);
        if (aIdx !== undefined) {
          const cur = audit[aIdx];
          if (cur) {
            audit[aIdx] = {
              ...cur,
              ok: ev.ok,
              durationMs: ev.duration_ms,
              detail: ev.summary || cur.detail,
            };
          }
        }
        const existingSub = this.#findSubagentByCallId(ev.call_id);
        if (existingSub) {
          this.#subagentById.set(existingSub.id, {
            ...existingSub,
            status:
              existingSub.kind === 'tool' ? (ev.ok ? 'completed' : 'failed') : existingSub.status,
            summary: ev.summary,
            durationMs: ev.duration_ms,
          });
          subagentChanged = true;
        }
        break;
      }
      case 'approval_requested': {
        if (!replayingSnapshot) {
          if (!this.pendingApprovals.some((a) => a.request_id === ev.approval.request_id)) {
            this.pendingApprovals = [...this.pendingApprovals, ev.approval];
          }
          this.status = 'waiting';
        }
        audit.push({
          id: `aud-${seq}`,
          ts,
          kind: 'approval',
          title: `Approval requested: ${ev.approval.tool}`,
          detail: ev.approval.command_or_path ?? ev.approval.summary,
          ok: null,
          durationMs: null,
        });
        break;
      }
      case 'approval_resolved': {
        if (!replayingSnapshot) {
          this.pendingApprovals = this.pendingApprovals.filter((a) => a.request_id !== ev.request_id);
          if (this.pendingApprovals.length === 0 && this.activeTurnId !== null) {
            this.status = 'working';
          }
        }
        audit.push({
          id: `aud-${seq}`,
          ts,
          kind: 'approval',
          title: `Decision: ${ev.decision.replace('_', ' ')}`,
          detail: ev.request_id,
          ok: ev.decision !== 'deny',
          durationMs: null,
        });
        break;
      }
      case 'usage_updated': {
        this.tokensIn = ev.tokens_in;
        this.tokensOut = ev.tokens_out;
        this.cacheRead = ev.cache_read;
        this.cacheWrite = ev.cache_write;
        this.contextUsed = ev.context_used;
        if (ev.context_limit > 0) this.contextLimit = ev.context_limit;
        this.costUsd = ev.cost_usd;
        break;
      }
      case 'board_updated': {
        this.board = ev.items;
        break;
      }
      case 'queue_updated': {
        if (!replayingSnapshot) {
          this.#sawQueueUpdated = true;
          this.queuedPrompts = ev.queued_prompts;
        }
        break;
      }
      case 'subagent_spawned': {
        const existingIdx = this.#subagentItemIndexBySession.get(ev.child_session_id);
        const curItem = existingIdx !== undefined ? items[existingIdx] : undefined;
        if (existingIdx !== undefined && curItem && curItem.kind === 'subagent') {
          items[existingIdx] = {
            ...curItem,
            role: ev.role || curItem.role,
            status: ev.status,
          };
        } else {
          this.#subagentItemIndexBySession.set(ev.child_session_id, items.length);
          items.push({
            kind: 'subagent',
            id: `sub-${seq}`,
            ts,
            childSessionId: ev.child_session_id,
            role: ev.role,
            status: ev.status,
          });
        }
        const existingSub = this.#subagentById.get(ev.child_session_id);
        const callId = ev.call_id ?? existingSub?.toolCallId;
        const placeholderSub = callId ? this.#subagentById.get(`tool:${callId}`) : undefined;
        if (placeholderSub && callId) {
          this.#subagentById.delete(`tool:${callId}`);
        }
        const toolIdx = callId ? this.#toolIndexByCall.get(callId) : undefined;
        const toolItem = toolIdx !== undefined ? items[toolIdx] : undefined;
        const linkedTool = toolItem && toolItem.kind === 'tool' ? toolItem : undefined;
        const prompt =
          existingSub?.prompt ??
          (linkedTool ? extractSubagentPrompt(linkedTool.inputPreview) : undefined);
        const model =
          existingSub?.model ??
          (linkedTool ? extractSubagentModel(linkedTool.inputPreview) : undefined);
        const output =
          existingSub?.output ||
          (linkedTool && linkedTool.output ? linkedTool.output : undefined) ||
          placeholderSub?.output;
        const summary =
          existingSub?.summary ??
          (linkedTool && linkedTool.summary !== null ? linkedTool.summary : undefined) ??
          placeholderSub?.summary;
        const durationMs =
          existingSub?.durationMs !== undefined
            ? existingSub.durationMs
            : linkedTool && linkedTool.durationMs !== null
              ? linkedTool.durationMs
              : placeholderSub?.durationMs;
        const turnSeq =
          existingSub?.turnSeq ?? linkedTool?.turnSeq ?? placeholderSub?.turnSeq;
        const activity = existingSub?.activity ?? placeholderSub?.activity;

        this.#subagentById.set(ev.child_session_id, {
          id: ev.child_session_id,
          role: ev.role || existingSub?.role || '',
          status: ev.status,
          ts: existingSub ? existingSub.ts : ts,
          kind: 'session',
          ...(callId ? { toolCallId: callId } : {}),
          ...(prompt !== undefined ? { prompt } : {}),
          ...(model !== undefined ? { model } : {}),
          ...(output !== undefined ? { output } : {}),
          ...(summary !== undefined ? { summary } : {}),
          ...(durationMs !== undefined ? { durationMs } : {}),
          ...(turnSeq !== undefined ? { turnSeq } : {}),
          ...(activity !== undefined ? { activity } : {}),
        });
        if (!this.subagentIds.includes(ev.child_session_id)) {
          this.subagentIds = [...this.subagentIds, ev.child_session_id];
        }
        subagentChanged = true;
        break;
      }
      case 'subagent_event': {
        let target = this.#findSubagentByCallId(ev.call_id);
        if (!target) {
          target = {
            id: `tool:${ev.call_id}`,
            role: ev.tool_name || 'Subagent',
            status: 'working',
            ts,
            kind: 'tool',
            toolCallId: ev.call_id,
            activity: [],
          };
        }
        const prevActivity = target.activity ?? [];
        const last = prevActivity[prevActivity.length - 1];
        let nextActivity: SubagentActivityItem[];
        if (
          (ev.kind === 'text' || ev.kind === 'thinking') &&
          last &&
          last.kind === ev.kind &&
          last.text.length + ev.text.length <= 16_000
        ) {
          nextActivity = [
            ...prevActivity.slice(0, -1),
            {
              ...last,
              text: last.text + ev.text,
            },
          ];
        } else {
          const nextItem: SubagentActivityItem = {
            id: `sa-${seq}-${++this.#subagentActivitySeq}`,
            ts,
            kind: ev.kind,
            text: ev.text,
            ...(ev.tool_name ? { toolName: ev.tool_name } : {}),
            ...(ev.ok !== null && ev.ok !== undefined ? { ok: ev.ok } : {}),
          };
          nextActivity = [...prevActivity, nextItem];
          if (nextActivity.length > 200) {
            nextActivity = nextActivity.slice(nextActivity.length - 200);
          }
        }
        this.#subagentById.set(target.id, {
          ...target,
          activity: nextActivity,
        });
        subagentChanged = true;
        break;
      }
      case 'quota_updated': {
        usageStore.recordQuota(ev.quota);
        break;
      }
      case 'loops_updated': {
        this.loops = ev.loops;
        break;
      }
      case 'hook_executed': {
        audit.push({
          id: `aud-${seq}`,
          ts,
          kind: 'approval',
          title: `Hook ${ev.event}${ev.tool ? ` (${ev.tool})` : ''}`,
          detail: ev.output ? `${ev.command} -> ${ev.output}` : ev.command,
          ok: !ev.blocked,
          durationMs: ev.duration_ms,
        });
        break;
      }
      case 'model_switched': {
        this.providerId = ev.to_provider;
        this.modelId = ev.to_model;
        this.contextLimit = ev.to_context_limit > 0 ? ev.to_context_limit : 0;
        items.push({
          kind: 'model_switch',
          id: `ms-${seq}`,
          ts,
          fromProvider: ev.from_provider,
          fromModel: ev.from_model,
          toProvider: ev.to_provider,
          toModel: ev.to_model,
          mode: ev.mode,
        });
        audit.push({
          id: `aud-${seq}`,
          ts,
          kind: 'model',
          title: `Switched model -> ${ev.to_model}`,
          detail: `${ev.from_provider}/${ev.from_model} -> ${ev.to_provider}/${ev.to_model} (${ev.mode})`,
          ok: true,
          durationMs: null,
        });
        break;
      }
      case 'permission_mode_changed': {
        this.permissionMode = ev.mode;
        audit.push({
          id: `aud-${seq}`,
          ts,
          kind: 'mode',
          title: `Permission mode: ${ev.mode}`,
          detail: permissionLabel(ev.mode),
          ok: true,
          durationMs: null,
        });
        break;
      }
      case 'effort_changed': {
        this.effort = ev.effort;
        break;
      }
      case 'compacted': {
        this.contextUsed = ev.after_tokens;
        items.push({
          kind: 'compacted',
          id: `cmp-${seq}`,
          ts,
          beforeTokens: ev.before_tokens,
          afterTokens: ev.after_tokens,
          summaryPreview: ev.summary_preview,
        });
        break;
      }
      case 'turn_rewound': {
        if (ev.removed_turns > 0) {
          const kept = items.filter((it) => !('turnSeq' in it) || it.turnSeq <= ev.target_turn_seq);
          items.length = 0;
          items.push(...kept);
          this.#toolIndexByCall.clear();
          this.#subagentItemIndexBySession.clear();
          items.forEach((it, idx) => {
            if (it.kind === 'tool') this.#toolIndexByCall.set(it.callId, idx);
            else if (it.kind === 'subagent') {
              this.#subagentItemIndexBySession.set(it.childSessionId, idx);
            }
          });
          for (const [subId, sub] of this.#subagentById) {
            if (
              sub.kind === 'tool' &&
              sub.turnSeq !== undefined &&
              sub.turnSeq > ev.target_turn_seq
            ) {
              this.#subagentById.delete(subId);
              subagentChanged = true;
            }
          }
          this.#turnCounter = Math.max(0, ev.target_turn_seq);
          for (const [tid, tseq] of this.#turnSeqById) {
            if (tseq > ev.target_turn_seq) this.#turnSeqById.delete(tid);
          }
          if (this.clearedBeforeIndex > items.length) {
            this.clearedBeforeIndex = 0;
          }
        }
        if (ev.restored_files.length > 0) {
          for (const path of ev.restored_files) {
            this.#diffByPath.delete(path);
          }
          diffChanged = true;
        }
        items.push({
          kind: 'rewound',
          id: `rw-${seq}`,
          ts,
          targetTurnSeq: ev.target_turn_seq,
          restoredFiles: ev.restored_files,
          removedTurns: ev.removed_turns,
        });
        const parts: string[] = [];
        if (ev.restored_files.length > 0) {
          parts.push(
            `restored ${ev.restored_files.length} ${ev.restored_files.length === 1 ? 'file' : 'files'}`,
          );
        }
        if (ev.removed_turns > 0) {
          parts.push(`removed ${ev.removed_turns} ${ev.removed_turns === 1 ? 'turn' : 'turns'}`);
        }
        const detail = parts.length > 0 ? parts.join(' · ') : 'rewind completed';
        audit.push({
          id: `aud-${seq}`,
          ts,
          kind: 'mode',
          title: `Rewound to turn #${ev.target_turn_seq}`,
          detail,
          ok: true,
          durationMs: null,
        });
        if (!replayingSnapshot) {
          this.activeTurnId = null;
          this.turnStartedAt = null;
          app.toast(`Rewound to turn #${ev.target_turn_seq} (${detail})`, 'info');
        }
        break;
      }
      case 'turn_finished': {
        this.#finalizeOpenThinking(items, ts);
        this.activeTurnId = null;
        this.turnStartedAt = null;
        if (ev.stop_reason === 'error') {
          this.status = 'idle';
        } else if (isLive(this.status)) {
          this.status = 'idle';
        }
        const finalSubStatus: SessionStatus =
          ev.stop_reason === 'error'
            ? 'failed'
            : ev.stop_reason === 'cancelled'
              ? 'detached'
              : 'completed';
        if (this.#finalizeWorkingToolSubagents(finalSubStatus)) {
          subagentChanged = true;
        }
        break;
      }
      case 'error': {
        this.#finalizeOpenThinking(items, ts);
        items.push({
          kind: 'error',
          id: seq > 0 ? `err-${seq}` : `err-0-${ts}-${items.length}`,
          ts,
          code: ev.code,
          message: ev.message,
          retryable: ev.retryable,
        });
        audit.push({
          id: seq > 0 ? `aud-${seq}` : `aud-0-${ts}-${audit.length}`,
          ts,
          kind: 'error',
          title: `Error (${ev.code})`,
          detail: ev.message,
          ok: false,
          durationMs: null,
        });
        break;
      }
    }

    return { diffChanged, subagentChanged };
  }

  #send(msg: HarnessClientMessage): boolean {
    if (this.readonly || !app.control) {
      app.toast('Read-only: this device cannot control harness sessions.');
      return false;
    }
    if (this.#ws?.readyState !== WebSocket.OPEN) {
      app.toast('Not connected to session stream yet.');
      return false;
    }
    this.#ws.send(JSON.stringify(msg));
    return true;
  }

  sendPrompt(text: string, attachments: string[] = [], mode: PromptQueueMode = 'queue'): boolean {
    const trimmed = text.trim();
    if (!trimmed && attachments.length === 0) return false;
    const sent = this.#send({ type: 'send_prompt', text: trimmed, attachments, mode });
    if (sent) {
      if (!this.isWorking) {
        this.items = [
          ...this.items,
          {
            kind: 'user',
            id: `pending-u-${++this.#pendingUserSeq}`,
            turnId: '',
            turnSeq: -1,
            ts: Date.now(),
            text: trimmed,
            attachments: [...attachments],
            pending: true,
            sentAfterSeq: this.#lastSeq,
          },
        ];
      } else if (mode === 'queue') {
        const label =
          trimmed || (attachments.length > 0 ? `[${attachments.length} attachment(s)]` : '');
        this.queuedPrompts = [...this.queuedPrompts, label];
      }
    }
    return sent;
  }

  removeQueuedPrompt(index: number): boolean {
    const sent = this.#send({ type: 'remove_queued_prompt', index });
    if (sent) {
      this.queuedPrompts = this.queuedPrompts.filter((_, i) => i !== index);
    }
    return sent;
  }

  steerQueuedPrompt(index: number): boolean {
    const sent = this.#send({ type: 'steer_queued_prompt', index });
    if (sent) {
      this.queuedPrompts = this.queuedPrompts.filter((_, i) => i !== index);
    }
    return sent;
  }

  cancelTurn(): boolean {
    return this.#send({ type: 'cancel_turn' });
  }

  cancelSubagent(subagentId: string): boolean {
    return this.#send({ type: 'cancel_subagent', subagent_id: subagentId });
  }

  sendSubagentMessage(subagentId: string, text: string): boolean {
    const trimmed = text.trim();
    if (!trimmed) return false;
    return this.#send({ type: 'send_subagent_message', subagent_id: subagentId, text: trimmed });
  }

  createLoop(intervalSecs: number | null, prompt: string): boolean {
    return this.#send({ type: 'create_loop', interval_secs: intervalSecs, prompt });
  }

  cancelLoop(loopId: string | null = null): boolean {
    return this.#send({ type: 'cancel_loop', loop_id: loopId });
  }

  approve(requestId: string, decision: ApprovalDecision, message: string | null = null): boolean {
    const sent = this.#send({ type: 'approve', request_id: requestId, decision, message });
    if (sent) {
      this.pendingApprovals = this.pendingApprovals.filter((a) => a.request_id !== requestId);
    }
    return sent;
  }

  respondApproval(requestId: string, decision: ApprovalDecision, message: string | null = null): boolean {
    return this.approve(requestId, decision, message);
  }

  switchModel(providerId: string, modelId: string): boolean {
    return this.#send({ type: 'switch_model', provider_id: providerId, model_id: modelId });
  }

  setEffort(effort: EffortLevel): boolean {
    const sent = this.#send({ type: 'set_effort', effort });
    if (sent) this.effort = effort;
    return sent;
  }

  setPermissionMode(mode: PermissionMode): boolean {
    const sent = this.#send({ type: 'set_permission_mode', mode });
    if (sent) this.permissionMode = mode;
    return sent;
  }

  compact(focus: string | null = null): boolean {
    return this.#send({ type: 'compact', focus });
  }

  clearLocalView(): void {
    this.clearedBeforeIndex = this.items.length;
  }

  markReverted(checkpointId: string): void {
    this.items = this.items.map((it) =>
      it.kind === 'file_diff' && it.checkpointId === checkpointId ? { ...it, reverted: true } : it,
    );
  }
}

export function summarizeInput(input: JsonValue): string {
  if (input === null || input === undefined) return '';
  if (typeof input === 'string') return stripAnsi(input).slice(0, 140);
  if (typeof input === 'object' && !Array.isArray(input)) {
    const obj = input as Record<string, JsonValue>;
    const preferred =
      obj.command ?? obj.cmd ?? obj.path ?? obj.file_path ?? obj.pattern ?? obj.query ?? obj.url ?? obj.prompt;
    if (typeof preferred === 'string' && preferred.trim()) {
      return preferred.trim().slice(0, 140);
    }
  }
  try {
    const s = JSON.stringify(input);
    return s.length > 140 ? `${s.slice(0, 140)}…` : s;
  } catch {
    return '';
  }
}

export function extractShellCommand(input: JsonValue): string {
  if (typeof input === 'string') return input;
  if (typeof input === 'object' && input !== null && !Array.isArray(input)) {
    const obj = input as Record<string, JsonValue>;
    if (typeof obj.command === 'string') return obj.command;
    if (typeof obj.cmd === 'string') return obj.cmd;
  }
  return summarizeInput(input);
}
