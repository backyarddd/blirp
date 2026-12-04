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
  | { kind: 'status'; tab: 'overview' | 'cost' }
  | { kind: 'rewind' }
  | { kind: 'commands' }
  | { kind: 'help' };

export const BUILTIN_COMMANDS: readonly SlashCommand[] = [
  // Popups & primary controls
  { name: '/mcp', usage: '/mcp', desc: 'Inspect & manage MCP servers and tools', group: 'popups' },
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
  return Boolean(cmd.prompt && cmd.prompt.includes('$ARGUMENTS'));
}
