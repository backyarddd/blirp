import type { CustomCommandItem } from '../api/types.gen';

export type SlashCommandGroup = 'controls' | 'popups' | 'panels' | 'session' | 'custom';

export interface SlashCommand {
  name: string;
  usage: string;
  desc: string;
  group: SlashCommandGroup;
  aliases?: readonly string[];
  source?: string;
  prompt?: string;
}

export type ComposerPopup =
  | { kind: 'model'; query?: string }
  | { kind: 'mcp' }
  | { kind: 'hooks' }
  | { kind: 'status'; tab: 'overview' | 'cost' }
  | { kind: 'rewind' }
  | { kind: 'commands' }
  | { kind: 'help' };

export const BUILTIN_COMMANDS: readonly SlashCommand[] = [
  // Popups & primary controls
  { name: '/mcp', usage: '/mcp', desc: 'Inspect & manage MCP servers and tools', group: 'popups' },
  { name: '/hooks', usage: '/hooks', desc: 'Inspect & edit lifecycle hooks (Claude/Codex style)', group: 'popups' },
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
    aliases: ['/commands'],
  },
  { name: '/rewind', usage: '/rewind [turn]', desc: 'Pick a turn to rewind code/chat or fork', group: 'session' },
  { name: '/help', usage: '/help', desc: 'Show all slash commands and shortcuts', group: 'popups' },

  // Controls
  {
    name: '/effort',
    usage: '/effort [low|medium|high|xhigh]',
    desc: 'Cycle or set reasoning effort',
    group: 'controls',
  },
  {
    name: '/mode',
    usage: '/mode [ask|auto_edit|plan|bypass]',
    desc: 'Cycle or set permission mode',
    group: 'controls',
    aliases: ['/permissions'],
  },
  { name: '/plan', usage: '/plan', desc: 'Toggle plan permission mode', group: 'controls' },
  { name: '/compact', usage: '/compact [focus]', desc: 'Compact conversation context', group: 'controls' },
  {
    name: '/loop',
    usage: '/loop [interval] <prompt>',
    desc: 'Schedule a recurring prompt (e.g. /loop 5m check CI, /loop stop)',
    group: 'controls',
    aliases: ['/loops'],
  },
  { name: '/verbose', usage: '/verbose', desc: 'Toggle verbose vs compact tool stream', group: 'controls' },

  // Panels
  {
    name: '/review',
    usage: '/review',
    desc: 'Toggle file diffs & ship drawer',
    group: 'panels',
    aliases: ['/diff'],
  },
  { name: '/audit', usage: '/audit', desc: 'Toggle tool & permission audit log', group: 'panels' },
  { name: '/board', usage: '/board', desc: 'Toggle task checklist & subagents', group: 'panels' },
  { name: '/details', usage: '/details', desc: 'Toggle session telemetry & memory drawer', group: 'panels' },
  { name: '/memory', usage: '/memory', desc: 'Open project memory in details drawer', group: 'panels' },
  { name: '/agents', usage: '/agents', desc: 'Toggle subagents bar', group: 'panels' },
  { name: '/terminal', usage: '/terminal', desc: 'Toggle inline auxiliary shell', group: 'panels' },

  // Session
  { name: '/fork', usage: '/fork', desc: 'Fork session into a new session', group: 'session' },
  { name: '/new', usage: '/new', desc: 'Start a new session in this project', group: 'session' },
  { name: '/rename', usage: '/rename [title]', desc: 'Rename current session', group: 'session' },
  { name: '/export', usage: '/export [md|json]', desc: 'Export session transcript', group: 'session' },
  { name: '/cancel', usage: '/cancel', desc: 'Cancel active turn', group: 'session' },
  { name: '/stop', usage: '/stop', desc: 'Stop this session', group: 'session' },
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
  if (cmd.name === '/loop') return true;
  return Boolean(cmd.prompt && cmd.prompt.includes('$ARGUMENTS'));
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
