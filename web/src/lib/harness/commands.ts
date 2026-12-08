import type { CustomCommandItem } from '../api/types.gen';

export type SlashCommandGroup =
  | 'controls'
  | 'popups'
  | 'workflows'
  | 'panels'
  | 'session'
  | 'custom';

export interface SlashCommand {
  name: string;
  usage: string;
  desc: string;
  group: SlashCommandGroup;
  aliases?: readonly string[];
  source?: string;
  prompt?: string;
  needsArg?: boolean;
}

export type ComposerPopup =
  | { kind: 'model'; query?: string }
  | { kind: 'mcp' }
  | { kind: 'hooks' }
  | { kind: 'shells' }
  | { kind: 'status'; tab: 'overview' | 'cost' }
  | { kind: 'rewind' }
  | { kind: 'commands' }
  | { kind: 'help' };

export const BUILTIN_COMMANDS: readonly SlashCommand[] = [
  // Popups & primary controls
  { name: '/mcp', usage: '/mcp', desc: 'Inspect & manage MCP servers and tools', group: 'popups' },
  { name: '/hooks', usage: '/hooks', desc: 'Inspect & edit lifecycle hooks (Claude/Codex style)', group: 'popups' },
  {
    name: '/shells',
    usage: '/shells',
    desc: 'Inspect running & background shells',
    group: 'popups',
    aliases: ['/tasks', '/bashes'],
  },
  { name: '/model', usage: '/model [query]', desc: 'Switch active model or provider', group: 'controls' },
  { name: '/status', usage: '/status', desc: 'Show session info, context & CLI quotas', group: 'popups' },
  {
    name: '/cost',
    usage: '/cost',
    desc: 'Show session tokens, spend & CLI rate limits',
    group: 'popups',
    aliases: ['/usage', '/context'],
  },
  {
    name: '/skills',
    usage: '/skills',
    desc: 'Browse project & global skills and commands',
    group: 'popups',
    aliases: ['/commands', '/prompts'],
  },
  {
    name: '/rewind',
    usage: '/rewind [turn]',
    desc: 'Pick a turn to rewind code/chat or fork',
    group: 'session',
    aliases: ['/undo'],
  },
  { name: '/doctor', usage: '/doctor', desc: 'Check daemon, CLI providers & workspace health', group: 'popups' },
  {
    name: '/config',
    usage: '/config',
    desc: 'Open blirp settings',
    group: 'popups',
    aliases: ['/settings'],
  },
  { name: '/help', usage: '/help', desc: 'Show all slash commands and shortcuts', group: 'popups' },

  // Controls
  {
    name: '/effort',
    usage: '/effort [low|medium|high|xhigh]',
    desc: 'Cycle or set reasoning effort',
    group: 'controls',
    aliases: ['/reasoning'],
  },
  {
    name: '/fast',
    usage: '/fast [on|off]',
    desc: 'Toggle fast mode (low effort vs high effort)',
    group: 'controls',
  },
  {
    name: '/mode',
    usage: '/mode [ask|auto_edit|plan|bypass]',
    desc: 'Cycle or set permission mode',
    group: 'controls',
    aliases: ['/permissions'],
  },
  {
    name: '/codemode',
    usage: '/codemode [on|off]',
    desc: 'Toggle Code Mode (JS REPL tool batching)',
    group: 'controls',
    aliases: ['/cm'],
  },
  { name: '/plan', usage: '/plan [task]', desc: 'Toggle plan mode or plan a task', group: 'controls' },
  { name: '/compact', usage: '/compact [focus]', desc: 'Compact conversation context', group: 'controls' },
  {
    name: '/loop',
    usage: '/loop [interval] <prompt>',
    desc: 'Schedule a recurring prompt (e.g. /loop 5m check CI, /loop stop)',
    group: 'controls',
    aliases: ['/loops', '/schedule'],
  },
  { name: '/verbose', usage: '/verbose', desc: 'Toggle verbose vs compact tool stream', group: 'controls' },

  // CLI Workflows (Antigravity, Claude Code, Codex)
  {
    name: '/init',
    usage: '/init',
    desc: 'Generate or update project AGENTS.md / CLAUDE.md',
    group: 'workflows',
  },
  {
    name: '/btw',
    usage: '/btw <question>',
    desc: 'Ask a quick side question without derailing the task',
    group: 'workflows',
    aliases: ['/side'],
    needsArg: true,
  },
  {
    name: '/code-review',
    usage: '/code-review [focus]',
    desc: 'Review uncommitted git diff for bugs & regressions',
    group: 'workflows',
  },
  {
    name: '/goal',
    usage: '/goal <objective>',
    desc: 'Run thoroughly until the goal is completely finished',
    group: 'workflows',
    needsArg: true,
  },
  {
    name: '/grill-me',
    usage: '/grill-me [topic]',
    desc: 'Interactive interview to align on a plan & decisions',
    group: 'workflows',
  },
  {
    name: '/teamwork',
    usage: '/teamwork <task>',
    desc: 'Coordinate parallel subagents on a multi-part task',
    group: 'workflows',
    needsArg: true,
  },
  {
    name: '/boost',
    usage: '/boost <task>',
    desc: 'Deep reasoning, planning & multi-angle verification',
    group: 'workflows',
    needsArg: true,
  },
  {
    name: '/learn',
    usage: '/learn [note]',
    desc: 'Capture recent fixes into project rules or skills',
    group: 'workflows',
  },
  {
    name: '/browser',
    usage: '/browser <task>',
    desc: 'Run a web or browser verification task',
    group: 'workflows',
    needsArg: true,
  },
  {
    name: '/add-dir',
    usage: '/add-dir <path>',
    desc: 'Include an extra directory in session context',
    group: 'workflows',
    needsArg: true,
  },

  // Panels
  {
    name: '/review',
    usage: '/review [focus]',
    desc: 'Toggle file diffs drawer, or review changes with focus',
    group: 'panels',
    aliases: ['/diff'],
  },
  { name: '/files', usage: '/files', desc: 'Toggle workspace file editor drawer', group: 'panels' },
  { name: '/audit', usage: '/audit', desc: 'Toggle tool & permission audit log', group: 'panels' },
  { name: '/board', usage: '/board', desc: 'Toggle task checklist & subagents', group: 'panels' },
  { name: '/details', usage: '/details', desc: 'Toggle session telemetry & memory drawer', group: 'panels' },
  { name: '/memory', usage: '/memory', desc: 'Open project memory in details drawer', group: 'panels' },
  { name: '/agents', usage: '/agents', desc: 'Toggle subagents bar', group: 'panels' },
  { name: '/terminal', usage: '/terminal', desc: 'Toggle inline auxiliary shell', group: 'panels' },

  // Session
  {
    name: '/fork',
    usage: '/fork',
    desc: 'Fork session into a new session',
    group: 'session',
    aliases: ['/branch'],
  },
  { name: '/new', usage: '/new', desc: 'Start a new session in this project', group: 'session' },
  { name: '/rename', usage: '/rename [title]', desc: 'Rename current session', group: 'session' },
  { name: '/copy', usage: '/copy [n]', desc: 'Copy last (or Nth-last) assistant reply to clipboard', group: 'session' },
  { name: '/pin', usage: '/pin', desc: 'Pin or unpin this session', group: 'session' },
  { name: '/resume', usage: '/resume', desc: 'Resume this session or open session list', group: 'session' },
  { name: '/worktree', usage: '/worktree', desc: 'Start a new session in a fresh git worktree', group: 'session' },
  { name: '/export', usage: '/export [md|json]', desc: 'Export session transcript', group: 'session' },
  { name: '/cancel', usage: '/cancel', desc: 'Cancel active turn', group: 'session' },
  {
    name: '/stop',
    usage: '/stop',
    desc: 'Stop this session',
    group: 'session',
    aliases: ['/quit', '/exit'],
  },
  { name: '/clear', usage: '/clear', desc: 'Clear visible stream viewport', group: 'session' },
];

export function mergeCommands(customCommands: readonly CustomCommandItem[]): SlashCommand[] {
  const reserved = new Set<string>();
  for (const cmd of BUILTIN_COMMANDS) {
    reserved.add(cmd.name.toLowerCase());
    if (cmd.aliases) {
      for (const alias of cmd.aliases) {
        reserved.add(alias.toLowerCase());
      }
    }
  }

  const custom: SlashCommand[] = [];
  for (const item of customCommands) {
    const trimmed = item.name.trim();
    if (!trimmed) continue;
    const normalized = trimmed.startsWith('/') ? trimmed : `/${trimmed}`;
    const key = normalized.toLowerCase();
    if (reserved.has(key)) continue;
    reserved.add(key);
    custom.push({
      name: normalized,
      usage: item.prompt.includes('$ARGUMENTS') ? `${normalized} [args]` : normalized,
      desc: item.description || item.source,
      group: 'custom',
      source: item.source,
      prompt: item.prompt,
    });
  }

  return [...BUILTIN_COMMANDS, ...custom];
}

export function matchCommands(all: readonly SlashCommand[], query: string): SlashCommand[] {
  const trimmed = query.trim().toLowerCase();
  if (!trimmed || trimmed === '/') return [...all];

  const prefix = trimmed.startsWith('/') ? trimmed : `/${trimmed}`;
  const needle = trimmed.startsWith('/') ? trimmed.slice(1) : trimmed;

  const byExactName: SlashCommand[] = [];
  const byExactAlias: SlashCommand[] = [];
  const byNamePrefix: SlashCommand[] = [];
  const byAliasPrefix: SlashCommand[] = [];
  const bySubstring: SlashCommand[] = [];

  for (const cmd of all) {
    const nameLower = cmd.name.toLowerCase();
    const aliasesLower = cmd.aliases?.map((a) => a.toLowerCase()) ?? [];

    if (nameLower === prefix) {
      byExactName.push(cmd);
      continue;
    }
    if (aliasesLower.some((a) => a === prefix)) {
      byExactAlias.push(cmd);
      continue;
    }
    if (nameLower.startsWith(prefix)) {
      byNamePrefix.push(cmd);
      continue;
    }
    if (aliasesLower.some((a) => a.startsWith(prefix))) {
      byAliasPrefix.push(cmd);
      continue;
    }
    if (needle.length > 1) {
      if (nameLower.includes(needle) || aliasesLower.some((a) => a.includes(needle))) {
        bySubstring.push(cmd);
      }
    }
  }

  return [...byExactName, ...byExactAlias, ...byNamePrefix, ...byAliasPrefix, ...bySubstring];
}

export function parseSlashInput(raw: string): { cmd: string; arg: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { cmd: '', arg: '' };
  const ws = /\s/.exec(trimmed);
  if (!ws) return { cmd: trimmed.toLowerCase(), arg: '' };
  return {
    cmd: trimmed.slice(0, ws.index).toLowerCase(),
    arg: trimmed.slice(ws.index).trim(),
  };
}

export function commandNeedsArg(cmd: SlashCommand): boolean {
  return Boolean(cmd.needsArg || cmd.name === '/loop' || (cmd.prompt && cmd.prompt.includes('$ARGUMENTS')));
}

const ANTIGRAVITY_NATIVE_COMMANDS: ReadonlySet<string> = new Set([
  '/goal',
  '/grill-me',
  '/teamwork',
  '/boost',
  '/learn',
  '/browser',
]);

const WORKFLOW_REQUIRES_ARG: ReadonlySet<string> = new Set([
  '/goal',
  '/btw',
  '/side',
  '/teamwork',
  '/boost',
  '/browser',
  '/add-dir',
]);

export function buildWorkflowPrompt(
  cmd: string,
  arg: string,
  providerId: string,
): string | null {
  const normalizedCmd = cmd.trim().toLowerCase();
  const provider = providerId.trim().toLowerCase();
  const trimmedArg = arg.trim();

  if (WORKFLOW_REQUIRES_ARG.has(normalizedCmd) && !trimmedArg) {
    return null;
  }

  const isAntigravity = provider === 'antigravity' || provider === 'agy';
  if (
    isAntigravity &&
    (ANTIGRAVITY_NATIVE_COMMANDS.has(normalizedCmd) ||
      (normalizedCmd === '/plan' && trimmedArg.length > 0))
  ) {
    return trimmedArg ? `${normalizedCmd} ${trimmedArg}` : normalizedCmd;
  }

  switch (normalizedCmd) {
    case '/init':
      return trimmedArg
        ? `Inspect this repository and create or update its project guidance file (AGENTS.md / CLAUDE.md) with accurate architecture, build/test commands, conventions, and workflows. Focus: ${trimmedArg}`
        : 'Inspect this repository and create or update its project guidance file (AGENTS.md / CLAUDE.md) with accurate architecture, build/test commands, conventions, and workflows.';
    case '/btw':
    case '/side':
      return `Quick side question (answer concisely without modifying files or derailing the active task): ${trimmedArg}`;
    case '/code-review':
      return trimmedArg
        ? `Review the uncommitted git diff and recent changes in this workspace for bugs, edge cases, security issues, and regressions. Focus specifically on: ${trimmedArg}. Cite concrete file paths and line numbers.`
        : 'Review the uncommitted git diff and recent changes in this workspace for bugs, edge cases, security issues, and regressions. Cite concrete file paths and line numbers.';
    case '/review':
    case '/diff':
      if (!trimmedArg) return null;
      return `Review the uncommitted git diff and recent changes in this workspace for bugs, edge cases, security issues, and regressions. Focus specifically on: ${trimmedArg}. Cite concrete file paths and line numbers.`;
    case '/plan':
      if (!trimmedArg) return null;
      return `Create a concrete, step-by-step implementation plan before editing files (list affected files, interfaces, edge cases, and verification commands) for: ${trimmedArg}`;
    case '/goal':
      return `Work thoroughly and end-to-end until the following objective is completely finished, verified with tests/checks, and free of regressions: ${trimmedArg}`;
    case '/grill-me':
      return trimmedArg
        ? `Interview me interactively about "${trimmedArg}" to clarify requirements, edge cases, tradeoffs, and design decisions. Ask focused questions a few at a time until we align on a clear plan.`
        : 'Interview me interactively about the current task to clarify requirements, edge cases, tradeoffs, and design decisions. Ask focused questions a few at a time until we align on a clear plan.';
    case '/teamwork':
      return `Decompose this multi-part task into clean workstreams, coordinate parallel subagents where appropriate, integrate the changes, and verify the complete result: ${trimmedArg}`;
    case '/boost':
      return `Apply deep reasoning, careful upfront planning, and multi-angle verification (types, edge cases, tests, and regressions) to solve this task thoroughly: ${trimmedArg}`;
    case '/learn':
      return trimmedArg
        ? `Capture the following lesson into durable project rules, documentation, or reusable skills so future sessions retain it: ${trimmedArg}`
        : 'Review recent fixes and discoveries in this session and capture reusable lessons into project rules, documentation, or skills.';
    case '/browser':
      return `Run the following web or browser verification task and report observed behavior, any console/network issues, and clear findings: ${trimmedArg}`;
    case '/add-dir':
      return `Include the extra directory "${trimmedArg}" in session context: inspect its relevant structure and files as needed for the current task.`;
    default:
      return null;
  }
}

export interface ParsedLoopInput {
  action: 'create' | 'list' | 'stop';
  intervalSecs?: number;
  prompt?: string;
  loopId?: string | null;
}

const LOOP_TOKEN_RE = /^(\d+)([smhd])$/i;
const LOOP_UNIT_MULT: Record<string, number> = {
  s: 1,
  sec: 1,
  secs: 1,
  second: 1,
  seconds: 1,
  m: 60,
  min: 60,
  mins: 60,
  minute: 60,
  minutes: 60,
  h: 3600,
  hr: 3600,
  hrs: 3600,
  hour: 3600,
  hours: 3600,
  d: 86400,
  day: 86400,
  days: 86400,
};

function clampLoopSecs(raw: number): number {
  return Math.min(7 * 86400, Math.max(60, Math.round(raw)));
}

export function parseLoopCommandArg(raw: string): ParsedLoopInput | null {
  const trimmed = raw.trim();
  if (!trimmed || trimmed.toLowerCase() === 'list') {
    return { action: 'list' };
  }
  const lower = trimmed.toLowerCase();
  if (lower === 'stop' || lower === 'cancel' || lower === 'clear' || lower === 'stop all') {
    return { action: 'stop', loopId: null };
  }
  const stopMatch = /^(?:stop|cancel)\s+(\S+)$/i.exec(trimmed);
  if (stopMatch) {
    const target = stopMatch[1]!;
    return { action: 'stop', loopId: target.toLowerCase() === 'all' ? null : target };
  }

  // Leading token: `5m <prompt>`
  const wsIdx = trimmed.search(/\s/);
  if (wsIdx > 0) {
    const first = trimmed.slice(0, wsIdx);
    const rest = trimmed.slice(wsIdx).trim();
    const m = LOOP_TOKEN_RE.exec(first);
    if (m) {
      const n = Number.parseInt(m[1]!, 10);
      const mult = LOOP_UNIT_MULT[m[2]!.toLowerCase()];
      if (n > 0 && mult && rest) {
        return { action: 'create', intervalSecs: clampLoopSecs(n * mult), prompt: rest };
      }
      return null;
    }
  }

  // Trailing `every <N><unit>` or `every <N> <unit-word>`
  const tokens = trimmed.split(/\s+/);
  if (tokens.length >= 3 && tokens[tokens.length - 2]!.toLowerCase() === 'every') {
    const m = LOOP_TOKEN_RE.exec(tokens[tokens.length - 1]!);
    if (m) {
      const n = Number.parseInt(m[1]!, 10);
      const mult = LOOP_UNIT_MULT[m[2]!.toLowerCase()];
      const prompt = tokens.slice(0, -2).join(' ').trim();
      if (n > 0 && mult && prompt) {
        return { action: 'create', intervalSecs: clampLoopSecs(n * mult), prompt };
      }
    }
  }
  if (tokens.length >= 4 && tokens[tokens.length - 3]!.toLowerCase() === 'every') {
    const n = Number.parseInt(tokens[tokens.length - 2]!, 10);
    const mult = LOOP_UNIT_MULT[tokens[tokens.length - 1]!.toLowerCase()];
    const prompt = tokens.slice(0, -3).join(' ').trim();
    if (Number.isFinite(n) && n > 0 && mult && prompt) {
      return { action: 'create', intervalSecs: clampLoopSecs(n * mult), prompt };
    }
  }

  return { action: 'create', intervalSecs: 600, prompt: trimmed };
}

export function formatLoopInterval(secs: number): string {
  if (secs >= 86400 && secs % 86400 === 0) return `${secs / 86400}d`;
  if (secs >= 3600 && secs % 3600 === 0) return `${secs / 3600}h`;
  if (secs >= 60) return `${Math.round(secs / 60)}m`;
  return `${secs}s`;
}
