import { describe, expect, it } from 'vitest';
import type { CustomCommandItem } from '../api/types.gen';
import {
  BUILTIN_COMMANDS,
  commandNeedsArg,
  formatLoopInterval,
  matchCommands,
  mergeCommands,
  parseLoopCommandArg,
  parseSlashInput,
  type SlashCommand,
} from './commands';

describe('harness slash commands registry', () => {
  it('defines unique builtin command names and aliases', () => {
    const seen = new Set<string>();
    for (const cmd of BUILTIN_COMMANDS) {
      expect(cmd.name.startsWith('/')).toBe(true);
      const lower = cmd.name.toLowerCase();
      expect(seen.has(lower)).toBe(false);
      seen.add(lower);
      for (const alias of cmd.aliases ?? []) {
        expect(alias.startsWith('/')).toBe(true);
        const aliasLower = alias.toLowerCase();
        expect(seen.has(aliasLower)).toBe(false);
        seen.add(aliasLower);
      }
    }
  });

  it('merges custom commands and lets builtins and aliases win on collision', () => {
    const customs: CustomCommandItem[] = [
      { name: 'mcp', description: 'override attempt', source: 'project', prompt: 'nope' },
      { name: '/usage', description: 'alias collision with /cost', source: 'project', prompt: 'nope' },
      { name: '/DIFF', description: 'case-insensitive alias collision', source: 'project', prompt: 'nope' },
      { name: 'deploy', description: 'Deploy current branch', source: 'project:.blirp/commands/deploy.md', prompt: 'Deploy $ARGUMENTS' },
      { name: '/lint', description: '', source: 'skill:lint', prompt: 'Run linter' },
      { name: 'deploy', description: 'duplicate custom', source: 'global', prompt: 'Duplicate' },
      { name: '   ', description: 'blank', source: 'global', prompt: 'ignored' },
    ];

    const merged = mergeCommands(customs);
    expect(merged.length).toBe(BUILTIN_COMMANDS.length + 2);

    const deploy = merged.find((c) => c.name === '/deploy');
    expect(deploy).toEqual({
      name: '/deploy',
      usage: '/deploy [args]',
      desc: 'Deploy current branch',
      group: 'custom',
      source: 'project:.blirp/commands/deploy.md',
      prompt: 'Deploy $ARGUMENTS',
    });

    const lint = merged.find((c) => c.name === '/lint');
    expect(lint).toEqual({
      name: '/lint',
      usage: '/lint',
      desc: 'skill:lint',
      group: 'custom',
      source: 'skill:lint',
      prompt: 'Run linter',
    });
  });

  it('matches commands with name prefix first, alias prefix second, then substring', () => {
    const sample: SlashCommand[] = [
      { name: '/review', usage: '/review', desc: 'diffs', group: 'panels', aliases: ['/diff'] },
      { name: '/cost', usage: '/cost', desc: 'cost', group: 'popups', aliases: ['/usage', '/context'] },
      { name: '/context-dump', usage: '/context-dump', desc: 'custom', group: 'custom' },
      { name: '/my-context', usage: '/my-context', desc: 'custom', group: 'custom' },
    ];

    const matched = matchCommands(sample, '/con');
    expect(matched.map((c) => c.name)).toEqual(['/context-dump', '/cost', '/my-context']);

    expect(matchCommands(sample, '/diff').map((c) => c.name)).toEqual(['/review']);
    expect(matchCommands(sample, '/text').map((c) => c.name)).toEqual(['/cost', '/context-dump', '/my-context']);
    expect(matchCommands(sample, '/')).toEqual(sample);
    expect(matchCommands(sample, '')).toEqual(sample);
    // Single character does not trigger substring fallback
    expect(matchCommands(sample, '/c').map((c) => c.name)).toEqual(['/cost', '/context-dump']);
  });

  it('supports queries with or without leading slash and case-insensitively', () => {
    const merged = mergeCommands([]);
    expect(matchCommands(merged, '/USAGE').map((c) => c.name)).toEqual(['/cost']);
    expect(matchCommands(merged, 'perm').map((c) => c.name)).toEqual(['/mode']);
    expect(matchCommands(merged, '/mo').map((c) => c.name)).toEqual(['/model', '/mode', '/memory']);
  });

  it('prioritizes exact name and exact alias matches before prefix matches', () => {
    expect(matchCommands(mergeCommands([]), '/mode')[0]?.name).toBe('/mode');
    expect(matchCommands(mergeCommands([]), '/diff')[0]?.name).toBe('/review');
    const withPrefixCollision = mergeCommands([
      { name: 'diff-all', description: 'Diff all files', source: 'project', prompt: 'Diff all' },
    ]);
    expect(matchCommands(withPrefixCollision, '/diff')[0]?.name).toBe('/review');
  });

  it('parses slash input into lowercase command and trimmed argument', () => {
    expect(parseSlashInput('')).toEqual({ cmd: '', arg: '' });
    expect(parseSlashInput('   ')).toEqual({ cmd: '', arg: '' });
    expect(parseSlashInput('/Model')).toEqual({ cmd: '/model', arg: '' });
    expect(parseSlashInput('  /Rename   Fix Auth Bug  ')).toEqual({
      cmd: '/rename',
      arg: 'Fix Auth Bug',
    });
    expect(parseSlashInput('/effort\thigh')).toEqual({
      cmd: '/effort',
      arg: 'high',
    });
  });

  it('detects whether a command needs an argument via $ARGUMENTS', () => {
    const withArg: SlashCommand = {
      name: '/deploy',
      usage: '/deploy [args]',
      desc: 'Deploy',
      group: 'custom',
      prompt: 'Deploy target: $ARGUMENTS',
    };
    const withoutArg: SlashCommand = {
      name: '/lint',
      usage: '/lint',
      desc: 'Lint',
      group: 'custom',
      prompt: 'Run linter now',
    };
    const builtin: SlashCommand = BUILTIN_COMMANDS[0]!;

    expect(commandNeedsArg(withArg)).toBe(true);
    expect(commandNeedsArg(withoutArg)).toBe(false);
    expect(commandNeedsArg(builtin)).toBe(false);
  });

  it('parses /loop intervals, trailing every clauses, list, and stop', () => {
    expect(parseLoopCommandArg('5m check CI')).toEqual({
      action: 'create',
      intervalSecs: 300,
      prompt: 'check CI',
    });
    expect(parseLoopCommandArg('check deploy every 2 hours')).toEqual({
      action: 'create',
      intervalSecs: 7200,
      prompt: 'check deploy',
    });
    expect(parseLoopCommandArg('watch build')).toEqual({
      action: 'create',
      intervalSecs: 600,
      prompt: 'watch build',
    });
    expect(parseLoopCommandArg('')).toEqual({ action: 'list' });
    expect(parseLoopCommandArg('stop')).toEqual({ action: 'stop', loopId: null });
    expect(parseLoopCommandArg('stop abc123')).toEqual({ action: 'stop', loopId: 'abc123' });
    expect(formatLoopInterval(300)).toBe('5m');
    expect(formatLoopInterval(7200)).toBe('2h');
    expect(BUILTIN_COMMANDS.some((c) => c.name === '/hooks')).toBe(true);
    expect(BUILTIN_COMMANDS.some((c) => c.name === '/loop')).toBe(true);
  });
});
