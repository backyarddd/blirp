import { untrack } from 'svelte';
import { harnessWsPath, socketUrl } from '../api/client';
import type {
  ApprovalDecision,
  BackgroundShell,
  BoardItem,
  DiffHunk,
  EffortLevel,
  EngineCapabilities,
  HarnessClientMessage,
  HarnessEvent,
  HarnessServerMessage,
  JsonValue,
  ModelSpec,
  OutputStream,
  PendingApproval,
  PermissionMode,
  PromptQueueMode,
  PromptSource,
  ProvidersOverview,
  SequencedHarnessEvent,
  Session,
  SessionDiffFile,
  SessionLoop,
  SessionStatus,
  SwitchMode,
  ToolCategory,
} from '../api/types.gen';
import { app } from '../app.svelte';
import { isLive, isSubagent } from '../status';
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

const EFFORT_SUFFIX_RE = /-(?:low|medium|high|xhigh)$/i;

export function stripModelEffortSuffix(modelId: string): string {
  const stripped = modelId.trim().replace(EFFORT_SUFFIX_RE, '');
  return stripped || modelId.trim();
}

export function shortModelLabel(raw: string | undefined | null): string {
  const trimmed = raw?.trim() ?? '';
  if (!trimmed) return '';
  const noPrefix = trimmed.includes('/') ? trimmed.slice(trimmed.lastIndexOf('/') + 1) : trimmed;
  return noPrefix.replace(/-\d{8}$/, '');
}

export function findModelSpec(
  overview: ProvidersOverview | null,
  providerId: string | null | undefined,
  modelId: string | null | undefined,
): ModelSpec | undefined {
  const mid = modelId?.trim();
  if (!overview || !mid) return undefined;
  const pid = providerId?.trim() || '';
  const stripped = stripModelEffortSuffix(mid);
  const candidates = pid ? overview.providers.filter((p) => p.id === pid) : overview.providers;
  for (const p of candidates) {
    const exact = p.models.find((m) => m.model_id === mid);
    if (exact) return exact;
  }
  if (stripped !== mid) {
    for (const p of candidates) {
      const base = p.models.find((m) => m.model_id === stripped);
      if (base) return base;
    }
  }
  return undefined;
}

export function nextPermissionMode(cur: PermissionMode): PermissionMode {
  const idx = PERMISSION_ORDER.indexOf(cur);
  return PERMISSION_ORDER[(idx + 1) % PERMISSION_ORDER.length] ?? 'ask';
}

export function effortLabel(effort: EffortLevel | string): string {
  switch (effort.trim().toLowerCase()) {
    case 'low':
      return 'Low';
    case 'medium':
      return 'Medium';
    case 'high':
      return 'High';
    case 'xhigh':
      return 'Extra High';
    case 'max':
      return 'Max';
    default:
      return effort ? effort.charAt(0).toUpperCase() + effort.slice(1) : '';
  }
}

export function permissionLabel(mode: PermissionMode): string {
  switch (mode) {
    case 'ask':
      return 'Ask Permissions';
    case 'auto_edit':
      return 'Auto-Edit On';
    case 'plan':
      return 'Plan Mode';
    case 'bypass':
      return 'Bypass Permissions';
  }
}

export function compactPermissionLabel(mode: PermissionMode): string {
  switch (mode) {
    case 'ask':
      return 'Ask';
    case 'auto_edit':
      return 'Auto Edit';
    case 'plan':
      return 'Plan';
    case 'bypass':
      return 'Bypass';
  }
}

export { extractPlanSteps, type PlanStepItem } from './plan';

export function formatTokens(n: number): string {
  if (n >= 1_000_000) {
    const v = n / 1_000_000;
    return `${v >= 100 ? Math.round(v) : v.toFixed(1)}M`;
  }
  if (n >= 1_000) {
    const v = n / 1_000;
    return `${v >= 100 ? Math.round(v) : v.toFixed(1)}k`;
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

export function formatMinSec(ms: number): string {
  const totalSec = Math.max(0, Math.floor(ms / 1000));
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return `${m}:${String(s).padStart(2, '0')}`;
}

export function formatWholeSeconds(ms: number): string {
  const totalSec = Math.max(1, Math.round(ms / 1000));
  if (totalSec < 60) return `${totalSec}s`;
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return s > 0 ? `${m}m ${s}s` : `${m}m`;
}

function clipText(s: string, max: number): string {
  const clean = s.replace(/\s+/g, ' ').trim();
  if (clean.length <= max) return clean;
  return `${clean.slice(0, Math.max(1, max - 1))}…`;
}

function humanizeToolName(name: string): string {
  const cleaned = name.trim().replace(/[_-]+/g, ' ');
  if (!cleaned) return 'Tool';
  return cleaned.charAt(0).toUpperCase() + cleaned.slice(1);
}

export function formatSubagentToolLine(
  name: string,
  inputPreview: JsonValue,
): { verb: string; target: string } {
  const obj =
    typeof inputPreview === 'object' && inputPreview !== null && !Array.isArray(inputPreview)
      ? (inputPreview as Record<string, JsonValue>)
      : null;
  const str = (...keys: string[]): string => {
    for (const key of keys) {
      const v = obj?.[key];
      if (typeof v === 'string' && v.trim()) return v.trim();
    }
    return '';
  };
  const fallbackTarget = isEmptyInputPreview(inputPreview) ? '' : summarizeInput(inputPreview);
  const rawTrimmed = name.trim();

  // Normalize legacy ACP titles (`"File crates/..."`, `"Run update_steps"`, multi-line scripts).
  if (rawTrimmed.startsWith('File ')) {
    const fileTarget = str('file_path', 'path', 'Path', 'AbsolutePath', 'TargetFile') || rawTrimmed.slice(5).trim();
    const isEdit = Boolean(obj && ('Content' in obj || 'content' in obj || 'Target' in obj || 'Edits' in obj || 'Replacement' in obj));
    return { verb: isEdit ? 'Edit' : 'Read', target: fileTarget };
  }
  const cleanName = rawTrimmed.replace(/^Run\s+/i, '').trim();
  const lower = cleanName.toLowerCase();

  if (rawTrimmed.includes('\n') || rawTrimmed.length > 64) {
    const cmd = str('command', 'CommandLine', 'cmd', 'Cmd');
    if (cmd) return { verb: 'Run', target: clipText(cmd, 72) };
  }

  switch (lower) {
    case 'read_file':
    case 'view_file':
    case 'read':
      return {
        verb: 'Read',
        target: str('file_path', 'path', 'Path', 'AbsolutePath', 'TargetFile') || fallbackTarget,
      };
    case 'grep':
    case 'grep_search':
    case 'search_files': {
      const pattern = str('pattern', 'Pattern', 'query', 'Query');
      const path = str('path', 'file_path', 'SearchPath', 'DirectoryPath', 'Path');
      if (pattern && path) return { verb: 'Grep', target: `"${pattern}" in ${path}` };
      if (pattern) return { verb: 'Grep', target: `"${pattern}"` };
      if (path) return { verb: 'Grep', target: path };
      return { verb: 'Grep', target: fallbackTarget };
    }
    case 'glob':
    case 'find_by_name': {
      const pattern = str('pattern', 'Pattern');
      const path = str('path', 'dir', 'SearchPath', 'DirectoryPath');
      if (pattern && path) return { verb: 'Glob', target: `${pattern} in ${path}` };
      if (pattern) return { verb: 'Glob', target: pattern };
      if (path) return { verb: 'Glob', target: path };
      return { verb: 'Glob', target: fallbackTarget };
    }
    case 'edit_file':
    case 'replace_file_content':
    case 'multi_replace_file_content':
    case 'file_change':
    case 'edit':
      return {
        verb: 'Edit',
        target: str('file_path', 'path', 'Path', 'TargetFile', 'AbsolutePath') || fallbackTarget,
      };
    case 'write_file':
    case 'write_to_file':
    case 'write':
      return {
        verb: 'Write',
        target: str('file_path', 'path', 'Path', 'TargetFile', 'AbsolutePath') || fallbackTarget,
      };
    case 'run_shell':
    case 'run_command':
    case 'shell':
    case 'bash':
    case 'powershell':
      return {
        verb: 'Run',
        target: clipText(str('command', 'CommandLine', 'cmd', 'Cmd') || fallbackTarget, 72),
      };
    case 'web_fetch':
    case 'webfetch':
      return {
        verb: 'Fetch',
        target: str('url', 'Url') || fallbackTarget,
      };
    case 'web_search':
    case 'websearch':
    case 'search_web':
      return {
        verb: 'Search',
        target: str('query', 'Query', 'pattern') || fallbackTarget,
      };
    case 'load_skill':
      return {
        verb: 'Skill',
        target: str('name') || fallbackTarget,
      };
    case 'update_steps':
    case 'update_board':
    case 'todowrite': {
      const steps = obj?.steps ?? obj?.items ?? obj?.todos;
      const count = Array.isArray(steps) ? steps.length : 0;
      return {
        verb: 'Plan',
        target: count > 0 ? `${count} ${count === 1 ? 'step' : 'steps'}` : fallbackTarget,
      };
    }
    case 'spawn_agent':
    case 'spawn_subagent':
    case 'invoke_subagent':
    case 'agent':
    case 'task':
      return {
        verb: 'Spawn',
        target: str('description', 'Role', 'role', 'subagent_type', 'TypeName') || fallbackTarget,
      };
    default:
      return {
        verb: humanizeToolName(cleanName),
        target: fallbackTarget,
      };
  }
}

export function engineBadgeLabel(session: Pick<Session, 'engine_kind' | 'provider_id'>): string {
  if (session.engine_kind === 'native') return 'Native';
  if (session.engine_kind === 'pty') return 'PTY';
  switch (session.provider_id) {
    case 'codex':
      return 'Codex';
    case 'claude_code':
      return 'Claude Sub';
    case 'antigravity':
      return 'Antigravity';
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
      source?: PromptSource;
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

export interface SubagentEntry {
  id: string;
  description: string;
  agentType: string;
  model?: string;
  status: SessionStatus;
  startedAt: number;
  endedAt: number | null;
  toolCallId?: string;
  prompt?: string;
  tokensUsed: number;
  toolUses: number;
  summary?: string;
  error?: string;
  stoppedByUser?: boolean;
}

const SUBAGENT_TOOL_NAME_RE = /^(?:spawn_agent|spawn_subagent|invoke_subagent|agent|task)$/i;
const STOPPED_BY_USER_TEXT = 'Subagent was stopped by user.';

export function isSubagentTool(
  name: string,
  _category?: ToolCategory,
  _inputPreview?: JsonValue,
): boolean {
  return SUBAGENT_TOOL_NAME_RE.test(name.trim());
}

export function isBlirpMcpSpawnTool(
  name: string,
  _category?: ToolCategory,
  inputPreview?: JsonValue,
): boolean {
  const normalized = name.trim().toLowerCase().replace(/^run\s+/, '');
  if (normalized.includes('blirp') && normalized.includes('spawn_agent')) {
    return true;
  }
  if (typeof inputPreview === 'object' && inputPreview !== null && !Array.isArray(inputPreview)) {
    const obj = inputPreview as Record<string, JsonValue>;
    const server = typeof obj.ServerName === 'string' ? obj.ServerName.trim().toLowerCase() : '';
    const tool = typeof obj.ToolName === 'string' ? obj.ToolName.trim().toLowerCase() : '';
    if ((server === 'blirp' || server === 'blirp_harness') && tool === 'spawn_agent') {
      return true;
    }
  }
  return false;
}

export function isCodeExecTool(name: string): boolean {
  const normalized = name.trim().toLowerCase().replace(/^run\s+/, '');
  return (
    normalized === 'code_exec' ||
    normalized === 'repl' ||
    /(?:^|[\s_/:.-])code_exec$/.test(normalized)
  );
}

export interface CodeExecDetails {
  code: string;
  description: string;
  lineCount: number;
}

export function extractCodeExecDetails(inputPreview: JsonValue): CodeExecDetails {
  if (typeof inputPreview === 'object' && inputPreview !== null && !Array.isArray(inputPreview)) {
    const obj = inputPreview as Record<string, JsonValue>;
    let source = obj;
    if (typeof obj.code !== 'string') {
      const nested = obj.Arguments ?? obj.arguments;
      if (typeof nested === 'object' && nested !== null && !Array.isArray(nested)) {
        source = nested as Record<string, JsonValue>;
      }
    }
    const code = typeof source.code === 'string' ? source.code : '';
    const description =
      typeof source.description === 'string' && source.description.trim()
        ? source.description.trim()
        : '';
    const lineCount = code ? code.split(/\r?\n/).length : 0;
    return { code, description, lineCount };
  }
  return { code: '', description: '', lineCount: 0 };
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
    for (const key of ['Model', 'model', 'model_id'] as const) {
      const v = obj[key];
      if (typeof v === 'string') {
        const cleaned = v.trim();
        if (cleaned) return cleaned;
      }
    }
  }
  return undefined;
}

function extractSubagentAgentType(inputPreview: JsonValue): string | undefined {
  if (typeof inputPreview === 'object' && inputPreview !== null && !Array.isArray(inputPreview)) {
    const obj = inputPreview as Record<string, JsonValue>;
    for (const key of ['agent_type', 'subagent_type', 'TypeName', 'type'] as const) {
      const v = obj[key];
      if (typeof v === 'string') {
        const cleaned = v.trim();
        if (cleaned) return cleaned;
      }
    }
  }
  return undefined;
}

function extractSubagentDescription(inputPreview: JsonValue): string | undefined {
  if (typeof inputPreview === 'object' && inputPreview !== null && !Array.isArray(inputPreview)) {
    const obj = inputPreview as Record<string, JsonValue>;
    for (const key of ['description', 'Role', 'role', 'task'] as const) {
      const v = obj[key];
      if (typeof v === 'string') {
        const cleaned = v.trim();
        if (cleaned) return cleaned;
      }
    }
  }
  return undefined;
}

function parseRoleFallback(role: string): { description: string; agentType: string } {
  const trimmed = role.trim();
  if (!trimmed) return { description: '', agentType: '' };
  const match = /^(.+?)\s*\(([^)]+)\)$/.exec(trimmed);
  if (match && match[1] && match[2]) {
    return { description: match[1].trim(), agentType: match[2].trim() };
  }
  return { description: trimmed, agentType: '' };
}

function agentTypeFromSession(session: Session | undefined): string | undefined {
  if (!session) return undefined;
  const explicit = session.agent_type?.trim();
  if (explicit) return explicit;
  if (session.agent.startsWith('subagent:')) {
    const stripped = session.agent.replace(/^subagent:/, '').trim();
    if (stripped) return stripped;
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

function pickLongerSummary(...candidates: readonly (string | undefined)[]): string | undefined {
  let best: string | undefined;
  for (const raw of candidates) {
    const trimmed = raw?.trim();
    if (!trimmed || trimmed === STOPPED_BY_USER_TEXT) continue;
    if (best === undefined || trimmed.length > best.length) {
      best = trimmed;
    }
  }
  return best;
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
  backgroundShells: BackgroundShell[] = $state.raw([]);
  capabilities: EngineCapabilities | null = $state.raw(null);
  subagentIds: string[] = $state.raw([]);
  subagents: SubagentEntry[] = $state.raw([]);
  auditLog: AuditEntry[] = $state.raw([]);
  liveDiffs: SessionDiffFile[] = $state.raw([]);
  fileActivityTick: number = $state(0);

  status: SessionStatus = $state('idle');
  providerId: string = $state('');
  modelId: string = $state('');
  effort: EffortLevel = $state('medium');
  permissionMode: PermissionMode = $state('ask');
  codeMode: boolean = $state(false);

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
  isWorking: boolean = $derived(
    this.status === 'working' || this.status === 'starting' || this.status === 'waiting',
  );
  changedFilesCount: number = $derived(this.liveDiffs.length);
  latestTurnSeq: number = $derived.by(() => {
    let max = 0;
    for (const it of this.items) {
      if ('turnSeq' in it && it.turnSeq > max) max = it.turnSeq;
    }
    return max;
  });

  get runningSubagentsCount(): number {
    let count = 0;
    for (const s of this.subagents) {
      if (s.status === 'working' || s.status === 'starting' || s.status === 'waiting') count++;
    }
    return count;
  }

  get runningBackgroundShellsCount(): number {
    let count = 0;
    for (const sh of this.backgroundShells) {
      if (sh.status === 'running') count++;
    }
    return count;
  }

  get activeShellTools(): Extract<StreamItem, { kind: 'tool' }>[] {
    const out: Extract<StreamItem, { kind: 'tool' }>[] = [];
    for (const it of this.items) {
      if (it.kind === 'tool' && it.category === 'shell' && !it.finished) {
        out.push(it);
      }
    }
    return out;
  }

  get isStreamingAssistant(): boolean {
    if (!this.isWorking) return false;
    const last = this.visibleItems[this.visibleItems.length - 1];
    return last?.kind === 'assistant';
  }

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
  #pendingLive: SequencedHarnessEvent[] = [];
  #rafId: number | null = null;
  #flushTimer: ReturnType<typeof setTimeout> | undefined;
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
  #sawQueueUpdated = false;

  #findSubagentByCallId(callId: string): SubagentEntry | undefined {
    for (const sub of this.#subagentById.values()) {
      if (sub.toolCallId === callId) return sub;
    }
    return undefined;
  }

  #finalizeOpenThinking(items: StreamItem[], ts: number, turnId?: string): boolean {
    let changed = false;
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
        changed = true;
      }
    }
    return changed;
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
    this.codeMode = Boolean(s.code_mode);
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
    this.#cancelPendingLive();
    if (this.#ws) {
      this.#ws.close(1000);
      this.#ws = null;
    }
    this.conn = 'closed';
  }

  #cancelPendingLive(): void {
    if (this.#rafId !== null && typeof cancelAnimationFrame === 'function') {
      cancelAnimationFrame(this.#rafId);
    }
    this.#rafId = null;
    if (this.#flushTimer !== undefined) {
      clearTimeout(this.#flushTimer);
      this.#flushTimer = undefined;
    }
    this.#pendingLive.length = 0;
  }

  #flushPendingLive(): void {
    if (this.#rafId !== null && typeof cancelAnimationFrame === 'function') {
      cancelAnimationFrame(this.#rafId);
    }
    this.#rafId = null;
    if (this.#flushTimer !== undefined) {
      clearTimeout(this.#flushTimer);
      this.#flushTimer = undefined;
    }
    if (this.#pendingLive.length === 0) return;
    const batch = this.#pendingLive;
    this.#pendingLive = [];
    this.#applyBatch(batch);
  }

  #enqueueLiveEvent(entry: SequencedHarnessEvent): void {
    const immediate =
      typeof requestAnimationFrame !== 'function' ||
      entry.event.type === 'approval_requested' ||
      entry.event.type === 'approval_resolved' ||
      entry.event.type === 'turn_finished' ||
      entry.event.type === 'error';
    this.#pendingLive.push(entry);
    if (immediate) {
      this.#flushPendingLive();
      return;
    }
    if (this.#rafId === null) {
      this.#rafId = requestAnimationFrame(() => {
        this.#rafId = null;
        if (this.#disposed) {
          this.#cancelPendingLive();
          return;
        }
        this.#flushPendingLive();
      });
    }
    // Backup timer ensures background tabs (where browsers pause rAF) still
    // drain queued live events within ~100ms instead of buffering unboundedly.
    if (this.#flushTimer === undefined) {
      this.#flushTimer = setTimeout(() => {
        this.#flushTimer = undefined;
        if (this.#disposed) {
          this.#cancelPendingLive();
          return;
        }
        this.#flushPendingLive();
      }, 100);
    }
  }

  #reconnectFresh(): void {
    clearTimeout(this.#timer);
    this.#timer = undefined;
    this.#cancelPendingLive();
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
        this.#cancelPendingLive();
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
            it.kind === 'tool' && isSubagentTool(it.name) && !linkedCallIds.has(it.callId),
        );
        const takeSpawnTool = (
          childId: string,
          explicitCallId?: string,
          descHint?: string,
        ): Extract<StreamItem, { kind: 'tool' }> | undefined => {
          if (explicitCallId) {
            const exactIdx = unlinkedSpawnTools.findIndex((it) => it.callId === explicitCallId);
            if (exactIdx !== -1) {
              const [matched] = unlinkedSpawnTools.splice(exactIdx, 1);
              return matched;
            }
            const toolIdx = this.#toolIndexByCall.get(explicitCallId);
            const item = toolIdx !== undefined ? this.items[toolIdx] : undefined;
            if (item && item.kind === 'tool') return item;
          }
          let idx = unlinkedSpawnTools.findIndex(
            (it) =>
              it.output.includes(childId) || (it.summary !== null && it.summary.includes(childId)),
          );
          if (idx === -1 && descHint) {
            idx = unlinkedSpawnTools.findIndex(
              (it) =>
                extractSubagentDescription(it.inputPreview) === descHint ||
                extractSubagentRole(it.name, it.inputPreview) === descHint,
            );
          }
          if (idx === -1 && unlinkedSpawnTools.length > 0) {
            idx = 0;
          }
          if (idx === -1) return undefined;
          const [matched] = unlinkedSpawnTools.splice(idx, 1);
          return matched;
        };
        let itemsPatched = false;
        const patchedItems = [...this.items];
        for (const cid of parsed.subagent_ids) {
          const existing = this.#subagentById.get(cid);
          const known = app.sessionById.get(cid);
          const knownTokens = known
            ? known.tokens_in + known.tokens_out + known.cache_read_tokens + known.cache_write_tokens
            : 0;
          const knownAgentType = agentTypeFromSession(known);
          if (!existing) {
            const matchedTool = takeSpawnTool(
              cid,
              known?.spawned_by_tool_call_id,
              known?.title ?? undefined,
            );
            const status: SessionStatus = known?.status ?? (sessionLive ? 'working' : 'completed');
            const startedAt = known?.started_at ?? matchedTool?.ts ?? Date.now();
            const endedAt =
              known?.ended_at ?? (isLive(status) ? null : (known?.last_activity_at ?? null));
            const toolCallId = known?.spawned_by_tool_call_id ?? matchedTool?.callId;
            const prompt = matchedTool
              ? extractSubagentPrompt(matchedTool.inputPreview)
              : undefined;
            const model =
              known?.model_id?.trim() ||
              (matchedTool ? extractSubagentModel(matchedTool.inputPreview) : undefined);
            const rawOutput = matchedTool?.output?.trim() ?? '';
            const isStoppedOutput = rawOutput === STOPPED_BY_USER_TEXT;
            const stoppedByUser = Boolean(
              known?.stopped_by_user || status === 'detached' || isStoppedOutput,
            );
            const summary =
              matchedTool && matchedTool.finished && matchedTool.ok && rawOutput && !isStoppedOutput
                ? rawOutput
                : undefined;
            const error =
              matchedTool && matchedTool.finished && matchedTool.ok === false
                ? rawOutput || matchedTool.summary || 'Failed'
                : undefined;
            const description =
              known?.title?.trim() ||
              (matchedTool ? extractSubagentDescription(matchedTool.inputPreview) : undefined) ||
              'Subagent';
            const agentType =
              knownAgentType ||
              (matchedTool ? extractSubagentAgentType(matchedTool.inputPreview) : undefined) ||
              'general';

            this.#subagentById.set(cid, {
              id: cid,
              description,
              agentType,
              status,
              startedAt,
              endedAt,
              tokensUsed: knownTokens,
              toolUses: 0,
              ...(model ? { model } : {}),
              ...(toolCallId ? { toolCallId } : {}),
              ...(prompt !== undefined ? { prompt } : {}),
              ...(summary !== undefined ? { summary } : {}),
              ...(error !== undefined ? { error } : {}),
              ...(stoppedByUser ? { stoppedByUser: true } : {}),
            });
            if (!this.#subagentItemIndexBySession.has(cid)) {
              this.#subagentItemIndexBySession.set(cid, patchedItems.length);
              patchedItems.push({
                kind: 'subagent',
                id: `sub-${cid}`,
                ts: startedAt,
                childSessionId: cid,
                role: description,
                status,
              });
              itemsPatched = true;
            }
          } else {
            const matchedTool = !existing.toolCallId
              ? takeSpawnTool(
                  cid,
                  known?.spawned_by_tool_call_id,
                  existing.description || known?.title || undefined,
                )
              : undefined;
            const status: SessionStatus =
              known && !isLive(known.status) && isLive(existing.status)
                ? known.status
                : existing.status;
            const endedAt =
              existing.endedAt ??
              known?.ended_at ??
              (isLive(status) ? null : (known?.last_activity_at ?? null));
            const toolCallId =
              existing.toolCallId ?? known?.spawned_by_tool_call_id ?? matchedTool?.callId;
            const prompt =
              existing.prompt ??
              (matchedTool ? extractSubagentPrompt(matchedTool.inputPreview) : undefined);
            const model =
              existing.model ??
              (known?.model_id?.trim() ||
                (matchedTool ? extractSubagentModel(matchedTool.inputPreview) : undefined));
            const rawOutput = matchedTool?.output?.trim() ?? '';
            const isStoppedOutput = rawOutput === STOPPED_BY_USER_TEXT;
            const stoppedByUser = Boolean(
              existing.stoppedByUser ||
                known?.stopped_by_user ||
                status === 'detached' ||
                isStoppedOutput,
            );
            const summary = pickLongerSummary(
              existing.summary,
              matchedTool && matchedTool.finished && matchedTool.ok ? rawOutput : undefined,
            );
            const error =
              existing.error ??
              (matchedTool && matchedTool.finished && matchedTool.ok === false
                ? rawOutput || matchedTool.summary || 'Failed'
                : undefined);
            const description =
              existing.description && existing.description !== 'Subagent'
                ? existing.description
                : known?.title?.trim() ||
                  (matchedTool ? extractSubagentDescription(matchedTool.inputPreview) : undefined) ||
                  existing.description ||
                  'Subagent';
            const agentType =
              existing.agentType && existing.agentType !== 'general'
                ? existing.agentType
                : knownAgentType ||
                  (matchedTool ? extractSubagentAgentType(matchedTool.inputPreview) : undefined) ||
                  existing.agentType ||
                  'general';

            this.#subagentById.set(cid, {
              ...existing,
              description,
              agentType,
              status,
              endedAt,
              tokensUsed: Math.max(existing.tokensUsed, knownTokens),
              ...(model ? { model } : {}),
              ...(toolCallId ? { toolCallId } : {}),
              ...(prompt !== undefined ? { prompt } : {}),
              ...(summary !== undefined ? { summary } : {}),
              ...(error !== undefined ? { error } : {}),
              ...(stoppedByUser ? { stoppedByUser: true } : {}),
            });
            if (status !== existing.status) {
              const itemIdx = this.#subagentItemIndexBySession.get(cid);
              const curItem = itemIdx !== undefined ? patchedItems[itemIdx] : undefined;
              if (itemIdx !== undefined && curItem && curItem.kind === 'subagent') {
                patchedItems[itemIdx] = { ...curItem, status };
                itemsPatched = true;
              }
            }
          }
        }
        if (itemsPatched) {
          this.items = patchedItems;
        }
        // Authoritative snapshot status must win over replayed historical events.
        this.status = parsed.session.status;
        if (parsed.session.status !== 'working' && parsed.session.status !== 'waiting') {
          this.activeTurnId = null;
          this.turnStartedAt = null;
        }
        if (!sessionLive) {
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
        this.backgroundShells = parsed.background_shells ?? [];
        this.capabilities = parsed.capabilities ?? null;
        break;
      }
      case 'replay': {
        this.#flushPendingLive();
        this.#applyBatch(parsed.events);
        if (parsed.last_seq > this.#lastSeq) this.#lastSeq = parsed.last_seq;
        break;
      }
      case 'event': {
        if (parsed.entry.seq === 0 || parsed.entry.seq > this.#lastSeq) {
          this.#enqueueLiveEvent(parsed.entry);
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
        this.#cancelPendingLive();
        this.#lastSeq = 0;
        break;
      }
      case 'exit': {
        this.#flushPendingLive();
        this.status = parsed.status;
        this.activeTurnId = null;
        this.turnStartedAt = null;
        if (this.items.some((it) => it.kind === 'thinking' && !it.done)) {
          const next = [...this.items];
          this.#finalizeOpenThinking(next, Date.now());
          this.items = next;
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
      if (
        entry.event.type === 'user_message' &&
        entry.event.source !== 'subagent' &&
        entry.event.source !== 'loop'
      ) {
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
    if (this.clearedBeforeIndex > items.length) {
      this.clearedBeforeIndex = 0;
    }
    this.auditLog = audit;
    this.liveDiffs = [...this.#diffByPath.values()];
    this.subagents = [...this.#subagentById.values()];
  }

  #applyBatch(entries: readonly SequencedHarnessEvent[]): void {
    if (entries.length === 0) return;
    const items = [...this.items];
    const audit = [...this.auditLog];
    let itemsChanged = false;
    let auditChanged = false;
    let diffsChanged = false;
    let subagentsChanged = false;
    let fileActivity = false;

    for (const entry of entries) {
      const res = this.#reduceEvent(entry, items, audit, false);
      if (res.itemsChanged) itemsChanged = true;
      if (res.auditChanged) auditChanged = true;
      if (res.diffChanged) diffsChanged = true;
      if (res.subagentChanged) subagentsChanged = true;
      if (res.fileActivity) fileActivity = true;
    }

    if (itemsChanged) {
      this.items = items;
      if (this.clearedBeforeIndex > items.length) {
        this.clearedBeforeIndex = 0;
      }
    }
    if (auditChanged) {
      this.auditLog = audit;
    }
    if (diffsChanged) this.liveDiffs = [...this.#diffByPath.values()];
    if (subagentsChanged) this.subagents = [...this.#subagentById.values()];
    if (fileActivity) this.fileActivityTick += 1;
  }

  #reduceEvent(
    entry: SequencedHarnessEvent,
    items: StreamItem[],
    audit: AuditEntry[],
    replayingSnapshot: boolean,
  ): {
    itemsChanged: boolean;
    auditChanged: boolean;
    diffChanged: boolean;
    subagentChanged: boolean;
    fileActivity: boolean;
  } {
    const ev: HarnessEvent = entry.event;
    const seq = entry.seq;
    const ts = entry.ts;
    let itemsChanged = false;
    let auditChanged = false;
    let diffChanged = false;
    let subagentChanged = false;
    let fileActivity = false;

    switch (ev.type) {
      case 'user_message': {
        this.#finalizeOpenThinking(items, ts);
        const turnSeq = this.#turnSeqFor(ev.turn_id, ev.turn_seq);
        const source: PromptSource = ev.source ?? 'user';
        const authoritative: StreamItem = {
          kind: 'user',
          id: `u-${seq}`,
          turnId: ev.turn_id,
          turnSeq,
          ts,
          text: ev.text,
          attachments: ev.attachments,
          source,
        };
        const pendingIdx =
          source === 'subagent' || source === 'loop'
            ? -1
            : items.findIndex(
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
        itemsChanged = true;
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
        if (this.#finalizeOpenThinking(items, ts)) itemsChanged = true;
        this.#turnSeqFor(ev.turn_id);
        this.activeTurnId = ev.turn_id;
        this.turnStartedAt = ts;
        if (!replayingSnapshot) {
          this.status = 'working';
        }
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
        itemsChanged = true;
        break;
      }
      case 'thinking_done': {
        for (let i = items.length - 1; i >= 0; i--) {
          const it = items[i];
          if (it && it.kind === 'thinking' && it.turnId === ev.turn_id && !it.done) {
            items[i] = { ...it, done: true, durationMs: ev.duration_ms };
            itemsChanged = true;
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
        itemsChanged = true;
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
            itemsChanged = true;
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
                auditChanged = true;
              }
            }
          }
          const linkedSub = this.#findSubagentByCallId(ev.call_id);
          if (linkedSub) {
            const nextPrompt = linkedSub.prompt ?? extractSubagentPrompt(nextInputPreview);
            const nextModel = linkedSub.model ?? extractSubagentModel(nextInputPreview);
            const nextDesc =
              linkedSub.description && linkedSub.description !== 'Subagent'
                ? linkedSub.description
                : (extractSubagentDescription(nextInputPreview) ?? linkedSub.description);
            const nextAgentType =
              linkedSub.agentType && linkedSub.agentType !== 'general'
                ? linkedSub.agentType
                : (extractSubagentAgentType(nextInputPreview) ?? linkedSub.agentType);
            this.#subagentById.set(linkedSub.id, {
              ...linkedSub,
              description: nextDesc,
              agentType: nextAgentType,
              ...(nextPrompt !== undefined ? { prompt: nextPrompt } : {}),
              ...(nextModel !== undefined ? { model: nextModel } : {}),
            });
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
        itemsChanged = true;
        auditChanged = true;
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
            itemsChanged = true;
          }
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
        itemsChanged = true;
        diffChanged = true;
        if (!replayingSnapshot) fileActivity = true;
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
            itemsChanged = true;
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
            auditChanged = true;
          }
        }
        const existingSub = this.#findSubagentByCallId(ev.call_id);
        if (existingSub) {
          const finishedTool =
            idx !== undefined && items[idx]?.kind === 'tool' ? items[idx] : undefined;
          const rawOutput = finishedTool?.output.trim() ?? '';
          const isStoppedMsg = rawOutput === STOPPED_BY_USER_TEXT;
          let nextSub = existingSub;
          if (!ev.ok && !existingSub.error) {
            nextSub = {
              ...nextSub,
              error: rawOutput || ev.summary || 'Failed',
            };
          } else if (ev.ok && !isStoppedMsg) {
            const bestSummary = pickLongerSummary(existingSub.summary, rawOutput);
            if (bestSummary !== undefined && bestSummary !== existingSub.summary) {
              nextSub = {
                ...nextSub,
                summary: bestSummary,
              };
            }
          }
          if (isStoppedMsg && !nextSub.stoppedByUser) {
            nextSub = { ...nextSub, stoppedByUser: true };
          }
          if (nextSub !== existingSub) {
            this.#subagentById.set(existingSub.id, nextSub);
            subagentChanged = true;
          }
        }
        if (!replayingSnapshot) fileActivity = true;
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
        auditChanged = true;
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
        auditChanged = true;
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
          // If a prompt sent while idle was actually queued on the server, drop its
          // optimistic pending bubble so it isn't duplicated or stranded if removed.
          if (ev.queued_prompts.length > 0) {
            for (const label of ev.queued_prompts) {
              const pIdx = items.findIndex((it) => {
                if (it.kind !== 'user' || it.pending !== true) return false;
                const itemLabel =
                  it.text.trim() ||
                  (it.attachments.length > 0 ? `[${it.attachments.length} attachment(s)]` : '');
                return itemLabel === label;
              });
              if (pIdx !== -1) {
                items.splice(pIdx, 1);
                itemsChanged = true;
              }
            }
          }
        }
        break;
      }
      case 'subagent_spawned': {
        const existingSub = this.#subagentById.get(ev.child_session_id);
        const known = app.sessionById.get(ev.child_session_id);
        const callId = ev.call_id ?? existingSub?.toolCallId ?? known?.spawned_by_tool_call_id;
        const toolIdx = callId ? this.#toolIndexByCall.get(callId) : undefined;
        const toolItem = toolIdx !== undefined ? items[toolIdx] : undefined;
        const linkedTool = toolItem && toolItem.kind === 'tool' ? toolItem : undefined;
        const roleParsed = parseRoleFallback(ev.role);

        const description =
          ev.description?.trim() ||
          (existingSub?.description && existingSub.description !== 'Subagent'
            ? existingSub.description
            : '') ||
          known?.title?.trim() ||
          (linkedTool ? extractSubagentDescription(linkedTool.inputPreview) : undefined) ||
          roleParsed.description ||
          'Subagent';

        const agentType =
          ev.agent_type?.trim() ||
          (existingSub?.agentType && existingSub.agentType !== 'general'
            ? existingSub.agentType
            : '') ||
          agentTypeFromSession(known) ||
          (linkedTool ? extractSubagentAgentType(linkedTool.inputPreview) : undefined) ||
          roleParsed.agentType ||
          'general';

        const model =
          ev.model_id?.trim() ||
          existingSub?.model ||
          known?.model_id?.trim() ||
          (linkedTool ? extractSubagentModel(linkedTool.inputPreview) : undefined);

        const prompt =
          existingSub?.prompt ??
          (linkedTool ? extractSubagentPrompt(linkedTool.inputPreview) : undefined);

        const startedAt =
          typeof ev.started_at === 'number' && ev.started_at > 0
            ? ev.started_at
            : (existingSub?.startedAt ?? known?.started_at ?? linkedTool?.ts ?? ts);

        const endedAt =
          typeof ev.ended_at === 'number' && ev.ended_at > 0
            ? ev.ended_at
            : existingSub?.endedAt !== undefined && existingSub.endedAt !== null
              ? existingSub.endedAt
              : known?.ended_at !== undefined && known.ended_at !== null
                ? known.ended_at
                : !isLive(ev.status)
                  ? ts
                  : null;

        const knownTokens = known
          ? known.tokens_in + known.tokens_out + known.cache_read_tokens + known.cache_write_tokens
          : 0;
        const tokensUsed = Math.max(
          ev.tokens_used ?? 0,
          existingSub?.tokensUsed ?? 0,
          knownTokens,
        );
        const toolUses = Math.max(ev.tool_uses ?? 0, existingSub?.toolUses ?? 0);

        const evSummaryRaw = ev.summary?.trim() ?? '';
        const linkedOutputRaw = linkedTool?.output?.trim() ?? '';
        const isStoppedMsg =
          evSummaryRaw === STOPPED_BY_USER_TEXT || linkedOutputRaw === STOPPED_BY_USER_TEXT;
        const stoppedByUser = Boolean(
          existingSub?.stoppedByUser ||
            known?.stopped_by_user ||
            ev.status === 'detached' ||
            isStoppedMsg,
        );

        const summary = pickLongerSummary(
          ev.status !== 'failed' ? evSummaryRaw : undefined,
          existingSub?.summary,
          linkedTool && linkedTool.finished && linkedTool.ok ? linkedOutputRaw : undefined,
        );

        const error =
          ev.status === 'failed' && evSummaryRaw && !isStoppedMsg
            ? evSummaryRaw
            : existingSub?.error ??
              (linkedTool && linkedTool.finished && linkedTool.ok === false
                ? linkedOutputRaw || linkedTool.summary || 'Failed'
                : undefined);

        const itemRole = ev.role.trim() || description;
        const existingIdx = this.#subagentItemIndexBySession.get(ev.child_session_id);
        const curItem = existingIdx !== undefined ? items[existingIdx] : undefined;
        if (existingIdx !== undefined && curItem && curItem.kind === 'subagent') {
          const nextRole = itemRole || curItem.role;
          if (nextRole !== curItem.role || ev.status !== curItem.status) {
            items[existingIdx] = {
              ...curItem,
              role: nextRole,
              status: ev.status,
            };
            itemsChanged = true;
          }
        } else {
          this.#subagentItemIndexBySession.set(ev.child_session_id, items.length);
          items.push({
            kind: 'subagent',
            id: `sub-${ev.child_session_id}`,
            ts: startedAt,
            childSessionId: ev.child_session_id,
            role: itemRole,
            status: ev.status,
          });
          itemsChanged = true;
        }

        this.#subagentById.set(ev.child_session_id, {
          id: ev.child_session_id,
          description,
          agentType,
          status: ev.status,
          startedAt,
          endedAt,
          tokensUsed,
          toolUses,
          ...(model ? { model } : {}),
          ...(callId ? { toolCallId: callId } : {}),
          ...(prompt !== undefined ? { prompt } : {}),
          ...(summary !== undefined ? { summary } : {}),
          ...(error !== undefined ? { error } : {}),
          ...(stoppedByUser ? { stoppedByUser: true } : {}),
        });
        if (!this.subagentIds.includes(ev.child_session_id)) {
          this.subagentIds = [...this.subagentIds, ev.child_session_id];
        }
        subagentChanged = true;
        break;
      }
      case 'subagent_event': {
        // Real child sessions stream directly via their own WebSocket; ignore legacy tool subagent events.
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
      case 'background_shells_updated': {
        this.backgroundShells = ev.shells;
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
        auditChanged = true;
        break;
      }
      case 'model_switched': {
        this.providerId = ev.to_provider;
        this.modelId = ev.to_model;
        this.contextLimit = ev.to_context_limit > 0 ? ev.to_context_limit : 0;
        const hasConversation = items.some(
          (it) => it.kind !== 'model_switch' && it.kind !== 'error',
        );
        if (ev.mode !== 'initial' && hasConversation) {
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
          itemsChanged = true;
        }
        audit.push({
          id: `aud-${seq}`,
          ts,
          kind: 'model',
          title: `Switched model -> ${ev.to_model}`,
          detail: `${ev.from_provider}/${ev.from_model} -> ${ev.to_provider}/${ev.to_model} (${ev.mode === 'initial' ? 'initial selection' : ev.mode})`,
          ok: true,
          durationMs: null,
        });
        auditChanged = true;
        break;
      }
      case 'permission_mode_changed': {
        this.permissionMode = ev.mode;
        audit.push({
          id: `aud-${seq}`,
          ts,
          kind: 'mode',
          title: `Permission mode: ${compactPermissionLabel(ev.mode)}`,
          detail: permissionLabel(ev.mode),
          ok: true,
          durationMs: null,
        });
        auditChanged = true;
        break;
      }
      case 'effort_changed': {
        this.effort = ev.effort;
        break;
      }
      case 'code_mode_changed': {
        this.codeMode = ev.enabled;
        audit.push({
          id: `aud-${seq}`,
          ts,
          kind: 'mode',
          title: `Code Mode: ${ev.enabled ? 'on' : 'off'}`,
          detail: ev.enabled
            ? 'JS REPL tool batching enabled'
            : 'Switched back to standard tool calls',
          ok: true,
          durationMs: null,
        });
        auditChanged = true;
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
        itemsChanged = true;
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
        itemsChanged = true;
        auditChanged = true;
        if (!replayingSnapshot) {
          this.activeTurnId = null;
          this.turnStartedAt = null;
          fileActivity = true;
          app.toast(`Rewound to turn #${ev.target_turn_seq} (${detail})`, 'info');
        }
        break;
      }
      case 'turn_finished': {
        if (this.#finalizeOpenThinking(items, ts)) itemsChanged = true;
        this.activeTurnId = null;
        this.turnStartedAt = null;
        if (!replayingSnapshot) fileActivity = true;
        if (!replayingSnapshot && isSubagent(this.session)) {
          if (isLive(this.status)) {
            if (ev.stop_reason === 'error') {
              this.status = 'failed';
            } else if (ev.stop_reason === 'cancelled') {
              this.status = 'detached';
            } else {
              this.status = 'completed';
            }
          }
        } else if (
          !replayingSnapshot &&
          isLive(this.status) &&
          this.queuedPrompts.length === 0 &&
          this.pendingApprovals.length === 0
        ) {
          this.status = 'idle';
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
        itemsChanged = true;
        auditChanged = true;
        break;
      }
    }

    return { itemsChanged, auditChanged, diffChanged, subagentChanged, fileActivity };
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

  killBackgroundShell(shellId: string): boolean {
    return this.#send({ type: 'kill_background_shell', shell_id: shellId });
  }

  dismissBackgroundShell(shellId: string): boolean {
    return this.#send({ type: 'dismiss_background_shell', shell_id: shellId });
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

  setCodeMode(enabled: boolean): boolean {
    const sent = this.#send({ type: 'set_code_mode', enabled });
    if (sent) this.codeMode = enabled;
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
      obj.command ??
      obj.CommandLine ??
      obj.cmd ??
      obj.Cmd ??
      obj.file_path ??
      obj.path ??
      obj.Path ??
      obj.AbsolutePath ??
      obj.TargetFile ??
      obj.FilePath ??
      obj.SearchPath ??
      obj.DirectoryPath ??
      obj.pattern ??
      obj.Pattern ??
      obj.query ??
      obj.Query ??
      obj.url ??
      obj.Url ??
      obj.description ??
      obj.Role ??
      obj.prompt ??
      obj.Prompt;
    if (typeof preferred === 'string' && preferred.trim()) {
      return preferred.trim().replace(/\s+/g, ' ').slice(0, 140);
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
    for (const key of ['command', 'CommandLine', 'cmd', 'Cmd', 'script'] as const) {
      const v = obj[key];
      if (typeof v === 'string' && v.trim()) return v.trim();
    }
  }
  return summarizeInput(input);
}
