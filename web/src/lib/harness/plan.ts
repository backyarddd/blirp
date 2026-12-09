import type { BoardItem, JsonValue } from '../api/types.gen';
import type { StreamItem } from './stream.svelte';

export interface PlanStepItem {
  title: string;
  status: 'pending' | 'in_progress' | 'done' | 'blocked';
}

export interface StickyPlanItem {
  id: string;
  title: string;
  status: PlanStepItem['status'];
}

export interface StickyPlanState {
  source: 'board' | 'tool' | 'markdown';
  items: StickyPlanItem[];
  done: number;
  inProgress: number;
  blocked: number;
  pending: number;
  total: number;
  percent: number;
  activeItem: StickyPlanItem | null;
  allDone: boolean;
  fingerprint: string;
}

const PLAN_TOOL_NAMES = new Set([
  'update_steps',
  'update_board',
  'update_plan',
  'todowrite',
  'todo_write',
  'write_todos',
  'task_list',
  'manage_todo_list',
  'plan',
]);

export function extractPlanSteps(name: string, inputPreview: JsonValue): PlanStepItem[] | null {
  const lower = name.trim().toLowerCase().replace(/^run\s+/, '');
  if (!PLAN_TOOL_NAMES.has(lower)) {
    return null;
  }
  if (!inputPreview || typeof inputPreview !== 'object' || Array.isArray(inputPreview)) {
    return null;
  }
  const obj = inputPreview as Record<string, JsonValue>;
  const rawList = Array.isArray(obj.steps)
    ? obj.steps
    : Array.isArray(obj.Steps)
      ? obj.Steps
      : Array.isArray(obj.plan)
        ? obj.plan
        : Array.isArray(obj.Plan)
          ? obj.Plan
          : Array.isArray(obj.items)
            ? obj.items
            : Array.isArray(obj.Items)
              ? obj.Items
              : Array.isArray(obj.todos)
                ? obj.todos
                : Array.isArray(obj.Todos)
                  ? obj.Todos
                  : null;
  if (!rawList || rawList.length === 0) return null;
  const steps: PlanStepItem[] = [];
  for (const entry of rawList) {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) continue;
    const rec = entry as Record<string, JsonValue>;
    const rawTitle =
      rec.title ?? rec.Title ?? rec.content ?? rec.Content ?? rec.step ?? rec.Step ?? rec.activeForm;
    const title = typeof rawTitle === 'string' ? rawTitle.trim() : '';
    if (!title) continue;
    const rawStatusVal = rec.status ?? rec.Status;
    const rawStatus = typeof rawStatusVal === 'string' ? rawStatusVal.trim().toLowerCase() : '';
    const status = normalizeBoardStatus(rawStatus);
    steps.push({ title, status });
  }
  return steps.length > 0 ? steps : null;
}

const MAX_MARKDOWN_ITEMS = 24;
const CHECKBOX_LINE_RE = /^[ \t]*(?:[-*+]|\d+[.)])[ \t]+\[([ xX~-])\][ \t]+(.+)$/;

function normalizeBoardStatus(raw: string): PlanStepItem['status'] {
  switch (raw.trim().toLowerCase()) {
    case 'done':
    case 'completed':
      return 'done';
    case 'in_progress':
    case 'inprogress':
    case 'in-progress':
    case 'active':
    case 'working':
      return 'in_progress';
    case 'blocked':
    case 'failed':
    case 'skipped':
      return 'blocked';
    default:
      return 'pending';
  }
}

function cleanChecklistText(raw: string): string {
  let s = raw.trim();
  if (
    (s.startsWith('**') && s.endsWith('**') && s.length > 4) ||
    (s.startsWith('__') && s.endsWith('__') && s.length > 4)
  ) {
    s = s.slice(2, -2).trim();
  }
  return s;
}

/**
 * Extracts markdown task checklist items (`- [ ] ...` / `- [x] ...`) outside
 * fenced code blocks. Requires at least 2 items to avoid false positives.
 */
export function extractMarkdownChecklist(markdown: string): StickyPlanItem[] {
  if (!markdown.trim()) return [];
  const lines = markdown.split(/\r?\n/);
  const items: StickyPlanItem[] = [];

  let inFence = false;
  let fenceChar = '';
  let fenceLen = 0;

  for (const line of lines) {
    if (!inFence) {
      const open = /^[ \t]*(`{3,}|~{3,})/.exec(line);
      if (open && open[1]) {
        inFence = true;
        fenceChar = open[1][0] ?? '`';
        fenceLen = open[1].length;
        continue;
      }
      const m = CHECKBOX_LINE_RE.exec(line);
      if (!m || !m[1] || !m[2]) continue;
      const title = cleanChecklistText(m[2]);
      if (!title) continue;
      const mark = m[1].toLowerCase();
      const status: PlanStepItem['status'] =
        mark === 'x' ? 'done' : mark === '~' ? 'in_progress' : mark === '-' ? 'blocked' : 'pending';
      items.push({
        id: `md-${items.length}`,
        title,
        status,
      });
      if (items.length >= MAX_MARKDOWN_ITEMS) break;
    } else {
      const closeRe =
        fenceChar === '`'
          ? new RegExp(`^[ \\t]*\`{${fenceLen},}[ \\t]*$`)
          : new RegExp(`^[ \\t]*~{${fenceLen},}[ \\t]*$`);
      if (closeRe.test(line)) {
        inFence = false;
        fenceChar = '';
        fenceLen = 0;
      }
    }
  }

  return items.length >= 2 ? items : [];
}

function buildPlanState(source: StickyPlanState['source'], items: StickyPlanItem[]): StickyPlanState | null {
  if (items.length === 0) return null;
  let done = 0;
  let inProgress = 0;
  let blocked = 0;
  let pending = 0;
  let activeItem: StickyPlanItem | null = null;

  for (const item of items) {
    if (item.status === 'done') done++;
    else if (item.status === 'in_progress') {
      inProgress++;
      if (!activeItem) activeItem = item;
    } else if (item.status === 'blocked') {
      blocked++;
    } else {
      pending++;
    }
  }

  if (!activeItem) {
    activeItem = items.find((i) => i.status === 'pending') ?? items.find((i) => i.status === 'blocked') ?? null;
  }

  const total = items.length;
  const percent = total > 0 ? Math.round((done / total) * 100) : 0;
  const allDone = total > 0 && done === total;
  const fingerprint = `${source}:${items.map((i) => `${i.status}:${i.title}`).join('|')}`;

  return {
    source,
    items,
    done,
    inProgress,
    blocked,
    pending,
    total,
    percent,
    activeItem,
    allDone,
    fingerprint,
  };
}

/**
 * Resolves the active plan/checklist to display in the sticky PlanDock above
 * the chat composer. Prefers live `stream.board`, falling back to the latest
 * plan tool call (`update_steps`, `TodoWrite`, `update_plan`, `update_board`)
 * and finally markdown task checklists in the latest assistant turn.
 */
export function resolveStickyPlan(
  board: readonly BoardItem[],
  visibleItems: readonly StreamItem[],
): StickyPlanState | null {
  if (board.length > 0) {
    const items: StickyPlanItem[] = [];
    for (let i = 0; i < board.length; i++) {
      const b = board[i];
      if (!b) continue;
      const title = b.title.trim();
      if (!title) continue;
      items.push({
        id: b.id || `board-${i}`,
        title,
        status: normalizeBoardStatus(b.status),
      });
    }
    if (items.length > 0) {
      return buildPlanState('board', items);
    }
  }

  for (let i = visibleItems.length - 1; i >= 0; i--) {
    const it = visibleItems[i];
    if (!it) continue;
    if (it.kind === 'tool') {
      const steps = extractPlanSteps(it.name, it.inputPreview);
      if (steps && steps.length > 0) {
        const items: StickyPlanItem[] = steps.map((s, idx) => ({
          id: `${it.id}-${idx}`,
          title: s.title,
          status: s.status,
        }));
        return buildPlanState('tool', items);
      }
    }
  }

  for (let i = visibleItems.length - 1; i >= 0; i--) {
    const it = visibleItems[i];
    if (!it) continue;
    if (it.kind === 'user') break;
    if (it.kind === 'assistant' && it.text.trim()) {
      const mdItems = extractMarkdownChecklist(it.text);
      if (mdItems.length > 0) {
        return buildPlanState('markdown', mdItems);
      }
      break;
    }
  }

  return null;
}
