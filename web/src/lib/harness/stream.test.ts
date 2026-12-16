import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  EngineCapabilities,
  HarnessEvent,
  HarnessServerMessage,
  ProviderQuota,
  SequencedHarnessEvent,
  Session,
} from '../api/types.gen';

const DEFAULT_CAPS: EngineCapabilities = {
  steer_mode: 'inject',
  supports_effort: true,
  supports_cost_usd: true,
  supports_code_rewind: true,
  supports_ask_user: true,
  supports_background_shells: true,
  supports_subagent_control: true,
  supports_native_compact: true,
  supports_code_mode: true,
  supported_permission_modes: ['ask', 'auto_edit', 'plan', 'bypass'],
};

const FakeWebSocket = vi.hoisted(() => {
  class MockWebSocket {
    static readonly CONNECTING = 0;
    static readonly OPEN = 1;
    static readonly CLOSING = 2;
    static readonly CLOSED = 3;
    static instances: MockWebSocket[] = [];

    readonly url: string;
    readyState = MockWebSocket.CONNECTING;
    sent: string[] = [];
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: unknown }) => void) | null = null;
    onclose: (() => void) | null = null;

    constructor(url: string) {
      this.url = url;
      MockWebSocket.instances.push(this);
    }

    open(): void {
      this.readyState = MockWebSocket.OPEN;
      this.onopen?.();
    }

    receive(msg: HarnessServerMessage): void {
      this.onmessage?.({ data: JSON.stringify(msg) });
    }

    send(data: string): void {
      this.sent.push(data);
    }

    close(): void {
      this.readyState = MockWebSocket.CLOSED;
      this.onclose?.();
    }
  }

  const g = globalThis as Record<string, unknown>;
  g.WebSocket = MockWebSocket;
  return MockWebSocket;
});

type FakeWebSocketInstance = InstanceType<typeof FakeWebSocket>;

vi.mock('../api/client', () => ({
  api: {
    usage: vi.fn(),
  },
  errorMessage: (e: unknown) => (e instanceof Error ? e.message : String(e)),
  harnessWsPath: (id: string) => `/api/sessions/${id}/ws`,
  socketUrl: async (path: string) => `ws://127.0.0.1${path}`,
}));

const untrackSpy = vi.hoisted(() => vi.fn(<T>(fn: () => T): T => fn()));
vi.mock('svelte', () => ({
  untrack: untrackSpy,
}));

const toastMock = vi.hoisted(() => vi.fn());
const sessionByIdMock = vi.hoisted(() => new Map<string, Session>());
vi.mock('../app.svelte', () => ({
  app: {
    control: true,
    sessionById: sessionByIdMock,
    toast: toastMock,
  },
}));

const {
  HarnessStreamStore,
  compactPermissionLabel,
  effortLabel,
  engineBadgeLabel,
  extractCodeExecDetails,
  extractPlanSteps,
  extractShellCommand,
  extractSubagentModel,
  extractSubagentPrompt,
  extractSubagentRole,
  formatMinSec,
  formatSubagentToolLine,
  formatTokens,
  formatWholeSeconds,
  isBlirpMcpSpawnTool,
  isCodeExecTool,
  isSubagentTool,
  permissionLabel,
  shortModelLabel,
} = await import('./stream.svelte');

const { clearScrollPositions, consumeScrollPos, saveScrollPos } = await import('./nav.svelte');

const {
  clampQuotaPct,
  formatCompactQuotaLabel,
  formatQuotaReset,
  quotaMaxPct,
  quotaTone,
  selectQuotaWindows,
  usageStore,
} = await import('./usage.svelte');

function makeSession(overrides: Partial<Session> = {}): Session {
  return {
    id: 'sess-1',
    project_id: 'proj-1',
    machine_id: 'mach-1',
    agent: 'codex',
    agent_session_id: null,
    origin: 'blirp',
    cwd: '/repo',
    title: 'Test session',
    status: 'idle',
    branch: 'main',
    worktree: null,
    transcript_path: null,
    started_at: 1000,
    ended_at: null,
    last_activity_at: 1000,
    exit_code: null,
    summary: null,
    distilled_through_seq: 0,
    tokens_in: 0,
    tokens_out: 0,
    cost_usd: 0,
    parent_session_id: null,
    stopped_by_user: false,
    title_updated_at: 0,
    project_updated_at: 0,
    compacted_at: null,
    context_near_full_at: null,
    engine_kind: 'runtime',
    provider_id: 'codex',
    model_id: 'gpt-5',
    effort: 'medium',
    permission_mode: 'ask',
    context_used: 0,
    context_limit: 200_000,
    cache_read_tokens: 0,
    cache_write_tokens: 0,
    code_mode: false,
    ...overrides,
  };
}

function seqEvent(seq: number, ts: number, event: HarnessEvent): SequencedHarnessEvent {
  return { seq, ts, event };
}

async function openStore(
  session: Session = makeSession(),
): Promise<{ store: InstanceType<typeof HarnessStreamStore>; ws: FakeWebSocketInstance }> {
  const store = new HarnessStreamStore(session);
  store.connect();
  await Promise.resolve();
  await Promise.resolve();
  const ws = FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  if (!ws) throw new Error('expected FakeWebSocket to be created');
  ws.open();
  return { store, ws };
}

describe('subagent tool detection, formatters & nav scroll store', () => {
  it('strictly matches only exact spawn tool names in isSubagentTool', () => {
    expect(isSubagentTool('spawn_agent', 'agent', null)).toBe(true);
    expect(isSubagentTool('spawn_subagent', 'mcp', null)).toBe(true);
    expect(isSubagentTool('invoke_subagent', 'mcp', null)).toBe(true);
    expect(isSubagentTool('Task', 'mcp', null)).toBe(true);
    expect(isSubagentTool('Agent', 'mcp', null)).toBe(true);

    // Never falsely classify arbitrary tools, substrings, or category === 'agent' file reads.
    expect(isSubagentTool('custom_subagent_runner', 'mcp', null)).toBe(false);
    expect(isSubagentTool('custom_tool', 'agent', null)).toBe(false);
    expect(isSubagentTool('Read crates/blirp-agent/src/quota.rs', 'agent', null)).toBe(false);
    expect(isSubagentTool('delegate', 'mcp', { Role: 'Reviewer', TypeName: 'explore' })).toBe(
      false,
    );
    expect(isSubagentTool('delegate', 'mcp', { subagent_type: 'research' })).toBe(false);
    expect(isSubagentTool('read_file', 'read', { path: 'src/main.ts' })).toBe(false);
    expect(isSubagentTool('bash', 'shell', { command: 'ls' })).toBe(false);
    expect(isSubagentTool('search', 'search', ['a', 'b'])).toBe(false);
    expect(isSubagentTool('search', 'search', null)).toBe(false);
  });

  it('extracts readable subagent roles with truncation and fallback', () => {
    expect(
      extractSubagentRole('invoke_subagent', { Role: 'Code Reviewer', TypeName: 'reviewer' }),
    ).toBe('Code Reviewer (reviewer)');
    expect(extractSubagentRole('Task', { description: '  Audit API routes  ' })).toBe(
      'Audit API routes',
    );
    expect(extractSubagentRole('Agent', { subagent_type: 'explore' })).toBe('explore');
    expect(extractSubagentRole('Agent', { agent: 'planner' })).toBe('planner');
    expect(extractSubagentRole('Task', {})).toBe('Task');
    expect(extractSubagentRole('Task', null)).toBe('Task');

    const longDesc = 'A'.repeat(80);
    const extracted = extractSubagentRole('Task', { description: longDesc });
    expect(extracted.length).toBeLessThanOrEqual(60);
    expect(extracted.endsWith('…')).toBe(true);
  });

  it('extracts subagent prompt and model from input previews', () => {
    expect(extractSubagentPrompt({ Prompt: '  Investigate bug  ', description: 'fallback' })).toBe(
      'Investigate bug',
    );
    expect(extractSubagentPrompt({ task: 'Audit auth' })).toBe('Audit auth');
    expect(extractSubagentPrompt({ instructions: 'Run checks' })).toBe('Run checks');
    expect(extractSubagentPrompt({ description: 'Check API' })).toBe('Check API');
    expect(extractSubagentPrompt({})).toBeUndefined();
    expect(extractSubagentPrompt(null)).toBeUndefined();

    expect(extractSubagentModel({ Model: 'claude-opus', subagent_type: 'explore' })).toBe(
      'claude-opus',
    );
    expect(extractSubagentModel({ model_id: 'gpt-5' })).toBe('gpt-5');
    expect(extractSubagentModel({ subagent_type: 'explore' })).toBeUndefined();
    expect(extractSubagentModel({})).toBeUndefined();
  });

  it('formats durations as m:ss and whole seconds without ever showing ms', () => {
    expect(formatMinSec(0)).toBe('0:00');
    expect(formatMinSec(500)).toBe('0:00');
    expect(formatMinSec(-5000)).toBe('0:00');
    expect(formatMinSec(42_000)).toBe('0:42');
    expect(formatMinSec(74_000)).toBe('1:14');
    expect(formatMinSec(244_000)).toBe('4:04');
    for (const ms of [0, 120, 999, 42_000, 74_000, 244_000]) {
      expect(formatMinSec(ms)).not.toContain('ms');
    }

    expect(formatWholeSeconds(150)).toBe('1s');
    expect(formatWholeSeconds(3_000)).toBe('3s');
    expect(formatWholeSeconds(3_400)).toBe('3s');
    expect(formatWholeSeconds(72_000)).toBe('1m 12s');
    expect(formatWholeSeconds(120_000)).toBe('2m');
    for (const ms of [0, 50, 499, 3_000, 72_000]) {
      expect(formatWholeSeconds(ms)).not.toContain('ms');
    }
  });

  it('formats token counts cleanly with one decimal below 100k', () => {
    expect(formatTokens(420)).toBe('420');
    expect(formatTokens(4_100)).toBe('4.1k');
    expect(formatTokens(11_000)).toBe('11.0k');
    expect(formatTokens(18_200)).toBe('18.2k');
    expect(formatTokens(31_500)).toBe('31.5k');
    expect(formatTokens(125_000)).toBe('125k');
    expect(formatTokens(1_500_000)).toBe('1.5M');
    expect(formatTokens(120_000_000)).toBe('120M');
  });

  it('formats subagent tool lines cleanly across common tool names', () => {
    expect(
      formatSubagentToolLine('read_file', { path: 'crates/blirp-agent/src/quota.rs' }),
    ).toEqual({
      verb: 'Read',
      target: 'crates/blirp-agent/src/quota.rs',
    });
    expect(formatSubagentToolLine('Read', { file_path: 'src/lib.rs' })).toEqual({
      verb: 'Read',
      target: 'src/lib.rs',
    });
    expect(formatSubagentToolLine('grep', { pattern: 'fetchQuota', path: 'crates/blirp-agent' })).toEqual({
      verb: 'Grep',
      target: '"fetchQuota" in crates/blirp-agent',
    });
    expect(formatSubagentToolLine('Grep', { pattern: 'subagent_spawned' })).toEqual({
      verb: 'Grep',
      target: '"subagent_spawned"',
    });
    expect(formatSubagentToolLine('glob', { pattern: '**/*.rs', path: 'crates' })).toEqual({
      verb: 'Glob',
      target: '**/*.rs in crates',
    });
    expect(formatSubagentToolLine('glob', { pattern: 'web/src/**/*.svelte' })).toEqual({
      verb: 'Glob',
      target: 'web/src/**/*.svelte',
    });
    expect(formatSubagentToolLine('edit_file', { path: 'web/src/app.css' })).toEqual({
      verb: 'Edit',
      target: 'web/src/app.css',
    });
    expect(formatSubagentToolLine('write_file', { path: 'notes.md' })).toEqual({
      verb: 'Write',
      target: 'notes.md',
    });
    expect(formatSubagentToolLine('run_shell', { command: 'cargo test -p blirp-agent' })).toEqual({
      verb: 'Run',
      target: 'cargo test -p blirp-agent',
    });
    const longCmd = 'cargo test --workspace ' + 'a'.repeat(100);
    const formattedLong = formatSubagentToolLine('run_shell', { command: longCmd });
    expect(formattedLong.verb).toBe('Run');
    expect(formattedLong.target.length).toBeLessThanOrEqual(72);
    expect(formattedLong.target.endsWith('…')).toBe(true);
    expect(formatSubagentToolLine('web_fetch', { url: 'https://example.com' })).toEqual({
      verb: 'Fetch',
      target: 'https://example.com',
    });
    expect(formatSubagentToolLine('web_search', { query: 'svelte runes' })).toEqual({
      verb: 'Search',
      target: 'svelte runes',
    });
    expect(formatSubagentToolLine('load_skill', { name: 'rust-audit' })).toEqual({
      verb: 'Skill',
      target: 'rust-audit',
    });
    expect(formatSubagentToolLine('spawn_agent', { description: 'Audit auth' })).toEqual({
      verb: 'Spawn',
      target: 'Audit auth',
    });
  });

  it('saves, consumes once, and clears scroll positions in nav store', () => {
    clearScrollPositions();
    saveScrollPos('sess-a', 420);
    saveScrollPos('sess-b', -15);
    expect(consumeScrollPos('sess-a')).toBe(420);
    expect(consumeScrollPos('sess-a')).toBeNull();
    expect(consumeScrollPos('sess-b')).toBe(0);
    expect(consumeScrollPos('missing')).toBeNull();
  });

  it('formats shortModelLabel across bare IDs, provider prefixes, date suffixes, and empty values', () => {
    expect(shortModelLabel('gpt-5')).toBe('gpt-5');
    expect(shortModelLabel('claude-sonnet-4-20250514')).toBe('claude-sonnet-4');
    expect(shortModelLabel('anthropic/claude-opus-4-20250514')).toBe('claude-opus-4');
    expect(shortModelLabel('openrouter/google/gemini-2.5-pro')).toBe('gemini-2.5-pro');
    expect(shortModelLabel('  openai/gpt-5-mini  ')).toBe('gpt-5-mini');
    expect(shortModelLabel('')).toBe('');
    expect(shortModelLabel('   ')).toBe('');
    expect(shortModelLabel(undefined)).toBe('');
    expect(shortModelLabel(null)).toBe('');
  });

  it('identifies blirp MCP spawn_agent tools without matching unrelated tools', () => {
    expect(isBlirpMcpSpawnTool('mcp__blirp__spawn_agent', 'mcp')).toBe(true);
    expect(isBlirpMcpSpawnTool('mcp_blirp_spawn_agent', 'mcp')).toBe(true);
    expect(isBlirpMcpSpawnTool('Run mcp_blirp_spawn_agent', 'mcp')).toBe(true);
    expect(isBlirpMcpSpawnTool('mcp__blirp_harness__spawn_agent', 'other')).toBe(true);
    expect(isBlirpMcpSpawnTool('blirp:spawn_agent')).toBe(true);
    expect(
      isBlirpMcpSpawnTool('MCP Tool spawn_agent', 'mcp', {
        ServerName: 'blirp',
        ToolName: 'spawn_agent',
        Arguments: {},
      }),
    ).toBe(true);
    expect(
      isBlirpMcpSpawnTool('MCP Tool spawn_agent', 'mcp', {
        ServerName: 'blirp_harness',
        ToolName: 'spawn_agent',
        Arguments: {},
      }),
    ).toBe(true);
    expect(
      isBlirpMcpSpawnTool('MCP Tool spawn_agent', 'mcp', {
        ServerName: 'other',
        ToolName: 'spawn_agent',
        Arguments: {},
      }),
    ).toBe(false);

    expect(isBlirpMcpSpawnTool('spawn_agent', 'mcp')).toBe(false);
    expect(isBlirpMcpSpawnTool('mcp__other__spawn_agent', 'mcp')).toBe(false);
    expect(isBlirpMcpSpawnTool('mcp__github__list_prs', 'mcp')).toBe(false);
    expect(isBlirpMcpSpawnTool('spawn_agent', 'agent')).toBe(false);
    expect(isBlirpMcpSpawnTool('invoke_subagent', 'mcp')).toBe(false);
    expect(isBlirpMcpSpawnTool('bash', 'shell')).toBe(false);
  });
});

describe('HarnessStreamStore', () => {
  beforeEach(() => {
    FakeWebSocket.instances = [];
    toastMock.mockReset();
    untrackSpy.mockClear();
    sessionByIdMock.clear();
  });

  afterEach(() => {
    for (const ws of FakeWebSocket.instances) {
      if (ws.readyState === FakeWebSocket.OPEN) ws.close();
    }
  });

  it('shows optimistic user messages immediately and reconciles with server user_message', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'idle' }));

    const sent = store.sendPrompt('Check [Image #1]', ['/uploads/shot.png'], 'queue');
    expect(sent).toBe(true);
    expect(store.items).toHaveLength(1);
    expect(store.items[0]).toMatchObject({
      kind: 'user',
      text: 'Check [Image #1]',
      attachments: ['/uploads/shot.png'],
      pending: true,
      turnSeq: -1,
    });

    // Authoritative event replaces the pending item in-place without duplicating.
    ws.receive({
      type: 'event',
      entry: seqEvent(1, 2000, {
        type: 'user_message',
        turn_id: 't1',
        turn_seq: 1,
        text: 'Check [Image #1]',
        attachments: ['/uploads/shot.png'],
        source: 'user',
      }),
    });
    expect(store.items).toHaveLength(1);
    expect(store.items[0]).toMatchObject({
      kind: 'user',
      id: 'u-1',
      turnId: 't1',
      turnSeq: 1,
      text: 'Check [Image #1]',
    });
    expect('pending' in store.items[0]!).toBe(false);

    store.dispose();
  });

  it('preserves pending optimistic user messages across reconnect snapshots until echoed', async () => {
    const session = makeSession({ status: 'idle' });
    const { store, ws } = await openStore(session);

    store.sendPrompt('Pending prompt', [], 'queue');
    expect(store.items).toHaveLength(1);

    // Snapshot arrives without the just-sent prompt yet -> preserved at the end.
    ws.receive({
      type: 'snapshot',
      session,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 1000, {
          type: 'user_message',
          turn_id: 't0',
          turn_seq: 0,
          text: 'Earlier prompt',
          attachments: [],
          source: 'user',
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });
    expect(store.items.map((it) => (it.kind === 'user' ? it.text : ''))).toEqual([
      'Earlier prompt',
      'Pending prompt',
    ]);
    expect(store.items[1]).toMatchObject({ kind: 'user', pending: true });

    // Later snapshot includes the authoritative message -> no duplicate.
    ws.receive({
      type: 'snapshot',
      session,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 1000, {
          type: 'user_message',
          turn_id: 't0',
          turn_seq: 0,
          text: 'Earlier prompt',
          attachments: [],
          source: 'user',
        }),
        seqEvent(2, 2000, {
          type: 'user_message',
          turn_id: 't1',
          turn_seq: 1,
          text: 'Pending prompt',
          attachments: [],
          source: 'user',
        }),
      ],
      last_seq: 2,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });
    expect(store.items).toHaveLength(2);
    expect(store.items[1]).toMatchObject({ kind: 'user', id: 'u-2', turnSeq: 1 });
    expect('pending' in store.items[1]!).toBe(false);

    store.dispose();
  });

  it('queues queued prompts while working and sends runtime steer in-turn without queuing', async () => {
    const { store, ws } = await openStore(
      makeSession({ status: 'working', engine_kind: 'runtime' }),
    );

    expect(store.isWorking).toBe(true);
    expect(store.sendPrompt('Follow-up steer', [], 'steer')).toBe(true);
    expect(store.sendPrompt('', ['/uploads/a.png'], 'queue')).toBe(true);
    // In-turn runtime steer does not push onto queuedPrompts; only 'queue' does.
    expect(store.queuedPrompts).toEqual(['[1 attachment(s)]']);
    // Working prompts do not add pending user bubbles directly into the active turn.
    expect(store.items).toHaveLength(0);

    // When the queued attachment prompt starts executing, it pops from queuedPrompts.
    ws.receive({
      type: 'event',
      entry: seqEvent(1, 3000, {
        type: 'user_message',
        turn_id: 't2',
        turn_seq: 2,
        text: '',
        attachments: ['/uploads/a.png'],
        source: 'user',
      }),
    });
    expect(store.queuedPrompts).toEqual([]);

    store.dispose();
  });

  it('auto-finalizes open thinking blocks on text, tool, diff, new turn, error, and exit', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    // Thinking #1 -> finalized by text_delta
    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, { type: 'thinking_delta', turn_id: 't1', text: 'First thought' }),
    });
    expect(store.items[0]).toMatchObject({ kind: 'thinking', done: false, durationMs: null });

    ws.receive({
      type: 'event',
      entry: seqEvent(2, 2500, { type: 'text_delta', turn_id: 't1', text: 'Answer' }),
    });
    expect(store.items[0]).toMatchObject({ kind: 'thinking', done: true, durationMs: 1500 });

    // Thinking #2 in same turn -> finalized by tool_call_started
    ws.receive({
      type: 'event',
      entry: seqEvent(3, 3000, { type: 'thinking_delta', turn_id: 't1', text: 'Second thought' }),
    });
    expect(store.items[2]).toMatchObject({ kind: 'thinking', done: false });

    ws.receive({
      type: 'event',
      entry: seqEvent(4, 3800, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'c1',
        name: 'read_file',
        category: 'read',
        input_preview: { path: 'a.ts' },
      }),
    });
    expect(store.items[2]).toMatchObject({ kind: 'thinking', done: true, durationMs: 800 });

    // Thinking #3 -> finalized by file_diff
    ws.receive({
      type: 'event',
      entry: seqEvent(5, 4000, { type: 'thinking_delta', turn_id: 't1', text: 'Third thought' }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(6, 4400, {
        type: 'file_diff',
        turn_id: 't1',
        call_id: 'c2',
        path: 'a.ts',
        hunks: [],
        checkpoint_id: 'cp1',
        lines_added: 1,
        lines_removed: 0,
      }),
    });
    expect(store.items[4]).toMatchObject({ kind: 'thinking', done: true, durationMs: 400 });

    // Thinking #4 -> finalized by thinking_delta for a new turn
    ws.receive({
      type: 'event',
      entry: seqEvent(7, 5000, { type: 'thinking_delta', turn_id: 't1', text: 'Fourth thought' }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(8, 5600, { type: 'thinking_delta', turn_id: 't2', text: 'Turn 2 thought' }),
    });
    expect(store.items[6]).toMatchObject({ kind: 'thinking', done: true, durationMs: 600 });
    expect(store.items[7]).toMatchObject({ kind: 'thinking', done: false });

    // Thinking #5 -> finalized by turn_finished
    ws.receive({
      type: 'event',
      entry: seqEvent(9, 6100, {
        type: 'turn_finished',
        turn_id: 't2',
        stop_reason: 'end_turn',
        duration_ms: 500,
      }),
    });
    expect(store.items[7]).toMatchObject({ kind: 'thinking', done: true, durationMs: 500 });

    // Thinking #6 -> finalized by error
    ws.receive({
      type: 'event',
      entry: seqEvent(10, 7000, { type: 'thinking_delta', turn_id: 't3', text: 'Will error' }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(11, 7250, {
        type: 'error',
        code: 'rate_limit',
        message: 'slow down',
        retryable: true,
      }),
    });
    expect(store.items[8]).toMatchObject({ kind: 'thinking', done: true, durationMs: 250 });

    // Thinking #7 -> finalized by server exit frame
    ws.receive({
      type: 'event',
      entry: seqEvent(12, Date.now() - 500, {
        type: 'thinking_delta',
        turn_id: 't4',
        text: 'Exiting mid-thought',
      }),
    });
    expect(store.items[10]).toMatchObject({ kind: 'thinking', done: false });
    ws.receive({ type: 'exit', status: 'completed' });
    expect(store.items[10]).toMatchObject({ kind: 'thinking', done: true });
    expect(
      store.items[10]?.kind === 'thinking' && (store.items[10].durationMs ?? -1) >= 0,
    ).toBe(true);

    store.dispose();
  });

  it('never creates fake tool-based subagents for file reads, grep, shell, or raw tool calls', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-read-1',
        name: 'Read crates/blirp-agent/src/quota.rs',
        category: 'agent',
        input_preview: { path: 'crates/blirp-agent/src/quota.rs' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-grep-1',
        name: 'grep',
        category: 'search',
        input_preview: { pattern: 'quota', path: 'crates/' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1200, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-shell-1',
        name: 'run_shell',
        category: 'shell',
        input_preview: { command: 'cargo test' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(4, 1300, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-invoke-1',
        name: 'invoke_subagent',
        category: 'agent',
        input_preview: { Role: 'Explorer', TypeName: 'explore' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(5, 1400, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-task-1',
        name: 'Task',
        category: 'agent',
        input_preview: { description: 'Run security audit' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(6, 1500, {
        type: 'subagent_event',
        call_id: 'call-task-1',
        kind: 'text',
        text: 'Legacy tool event',
        tool_name: 'Explorer',
      }),
    });

    expect(store.subagents).toEqual([]);
    expect(store.runningSubagentsCount).toBe(0);

    // Real child session via subagent_spawned creates a real SubagentEntry.
    ws.receive({
      type: 'event',
      entry: seqEvent(7, 4100, {
        type: 'subagent_spawned',
        child_session_id: 'child-sess-9',
        role: 'Implementer',
        description: 'Implement quota parser',
        agent_type: 'coder',
        model_id: 'claude-sonnet-4',
        status: 'working',
        started_at: 4050,
      }),
    });
    expect(store.subagents).toEqual([
      {
        id: 'child-sess-9',
        description: 'Implement quota parser',
        agentType: 'coder',
        model: 'claude-sonnet-4',
        status: 'working',
        startedAt: 4050,
        endedAt: null,
        tokensUsed: 0,
        toolUses: 0,
      },
    ]);
    expect(store.runningSubagentsCount).toBe(1);

    store.dispose();
  });

  it('reconciles repeat prompts using sentAfterSeq without dropping or duplicating pending messages', async () => {
    const session = makeSession({ status: 'idle' });
    const { store, ws } = await openStore(session);

    // Initial snapshot already has an earlier "continue" user message at seq 1.
    ws.receive({
      type: 'snapshot',
      session,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 1000, {
          type: 'user_message',
          turn_id: 't1',
          turn_seq: 1,
          text: 'continue',
          attachments: [],
          source: 'user',
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });

    // User sends another "continue" prompt after seq 1.
    expect(store.sendPrompt('continue', [], 'queue')).toBe(true);
    expect(store.items).toHaveLength(2);
    expect(store.items[1]).toMatchObject({
      kind: 'user',
      text: 'continue',
      pending: true,
      sentAfterSeq: 1,
    });

    // Reconnect snapshot BEFORE the new prompt is echoed must preserve the pending item.
    ws.receive({
      type: 'snapshot',
      session,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 1000, {
          type: 'user_message',
          turn_id: 't1',
          turn_seq: 1,
          text: 'continue',
          attachments: [],
          source: 'user',
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });
    expect(store.items).toHaveLength(2);
    expect(store.items[0]).toMatchObject({ kind: 'user', id: 'u-1', text: 'continue' });
    expect(store.items[1]).toMatchObject({
      kind: 'user',
      text: 'continue',
      pending: true,
      sentAfterSeq: 1,
    });

    // Snapshot with the echoed prompt at seq 2 (> sentAfterSeq) reconciles cleanly without duplication.
    ws.receive({
      type: 'snapshot',
      session,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 1000, {
          type: 'user_message',
          turn_id: 't1',
          turn_seq: 1,
          text: 'continue',
          attachments: [],
          source: 'user',
        }),
        seqEvent(2, 2000, {
          type: 'user_message',
          turn_id: 't2',
          turn_seq: 2,
          text: 'continue',
          attachments: [],
          source: 'user',
        }),
      ],
      last_seq: 2,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });
    expect(store.items).toHaveLength(2);
    expect(store.items[0]).toMatchObject({ kind: 'user', id: 'u-1', turnSeq: 1, text: 'continue' });
    expect(store.items[1]).toMatchObject({ kind: 'user', id: 'u-2', turnSeq: 2, text: 'continue' });
    expect('pending' in store.items[1]!).toBe(false);

    store.dispose();
  });

  it('reconciles distinct empty-text image-only prompts strictly by exact attachment equality', async () => {
    const session = makeSession({ status: 'idle' });
    const { store, ws } = await openStore(session);

    // Send two distinct image-only prompts with empty text.
    expect(store.sendPrompt('', ['/uploads/a.png'], 'queue')).toBe(true);
    expect(store.sendPrompt('', ['/uploads/b.png'], 'queue')).toBe(true);
    expect(store.items).toHaveLength(2);

    // Live echo for b.png must match b.png, NOT falsely match a.png.
    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1500, {
        type: 'user_message',
        turn_id: 't1',
        turn_seq: 1,
        text: '',
        attachments: ['/uploads/b.png'],
        source: 'user',
      }),
    });
    expect(store.items).toHaveLength(2);
    expect(store.items[0]).toMatchObject({
      kind: 'user',
      text: '',
      attachments: ['/uploads/a.png'],
      pending: true,
    });
    expect(store.items[1]).toMatchObject({
      kind: 'user',
      id: 'u-1',
      text: '',
      attachments: ['/uploads/b.png'],
    });
    expect('pending' in store.items[1]!).toBe(false);

    // Snapshot containing only b.png must preserve pending a.png.
    ws.receive({
      type: 'snapshot',
      session,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 1500, {
          type: 'user_message',
          turn_id: 't1',
          turn_seq: 1,
          text: '',
          attachments: ['/uploads/b.png'],
          source: 'user',
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });
    expect(store.items).toHaveLength(2);
    expect(store.items[0]).toMatchObject({
      kind: 'user',
      id: 'u-1',
      attachments: ['/uploads/b.png'],
    });
    expect(store.items[1]).toMatchObject({
      kind: 'user',
      attachments: ['/uploads/a.png'],
      pending: true,
    });

    // Snapshot containing both reconciles a.png as well.
    ws.receive({
      type: 'snapshot',
      session,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 1500, {
          type: 'user_message',
          turn_id: 't1',
          turn_seq: 1,
          text: '',
          attachments: ['/uploads/b.png'],
          source: 'user',
        }),
        seqEvent(2, 2000, {
          type: 'user_message',
          turn_id: 't2',
          turn_seq: 2,
          text: '',
          attachments: ['/uploads/a.png'],
          source: 'user',
        }),
      ],
      last_seq: 2,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });
    expect(store.items).toHaveLength(2);
    expect(store.items[1]).toMatchObject({
      kind: 'user',
      id: 'u-2',
      attachments: ['/uploads/a.png'],
    });
    expect('pending' in store.items[1]!).toBe(false);

    store.dispose();
  });

  it('finalizes unclosed thinking blocks when rebuilding a non-live session snapshot', async () => {
    const endedSession = makeSession({
      status: 'completed',
      started_at: 1000,
      last_activity_at: 3000,
      ended_at: 4500,
    });
    const { store, ws } = await openStore(endedSession);

    ws.receive({
      type: 'snapshot',
      session: endedSession,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 2000, {
          type: 'thinking_delta',
          turn_id: 't1',
          text: 'Still thinking when session ended',
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });

    expect(store.items).toHaveLength(1);
    expect(store.items[0]).toMatchObject({
      kind: 'thinking',
      text: 'Still thinking when session ended',
      done: true,
      durationMs: 2500,
    });

    store.dispose();
  });

  it('syncs queuedPrompts from server queue_updated events', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'queue_updated',
        queued_prompts: ['a', 'b'],
      }),
    });
    expect(store.queuedPrompts).toEqual(['a', 'b']);

    ws.receive({
      type: 'event',
      entry: seqEvent(2, 2000, {
        type: 'queue_updated',
        queued_prompts: [],
      }),
    });
    expect(store.queuedPrompts).toEqual([]);

    store.dispose();
  });

  it('dispatches remove_queued_prompt over WS and optimistically removes the entry', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'queue_updated',
        queued_prompts: ['first', 'second'],
      }),
    });

    expect(store.removeQueuedPrompt(0)).toBe(true);
    expect(store.queuedPrompts).toEqual(['second']);
    expect(ws.sent.map((raw) => JSON.parse(raw))).toEqual([
      { type: 'remove_queued_prompt', index: 0 },
    ]);

    store.dispose();
  });

  it('dispatches only steer_queued_prompt over WS without duplicate send_prompt frames', async () => {
    const { store: runtimeStore, ws: runtimeWs } = await openStore(
      makeSession({ status: 'working', engine_kind: 'runtime' }),
    );

    runtimeWs.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'queue_updated',
        queued_prompts: ['first', 'second', 'third'],
      }),
    });

    expect(runtimeStore.steerQueuedPrompt(1)).toBe(true);
    expect(runtimeStore.queuedPrompts).toEqual(['first', 'third']);
    const runtimeFrames = runtimeWs.sent.map((raw) => JSON.parse(raw) as { type: string });
    expect(runtimeFrames).toEqual([{ type: 'steer_queued_prompt', index: 1 }]);
    expect(runtimeFrames.some((f) => f.type === 'send_prompt')).toBe(false);

    runtimeStore.dispose();

    const { store: nativeStore, ws: nativeWs } = await openStore(
      makeSession({ id: 'sess-native', status: 'working', engine_kind: 'native' }),
    );

    nativeWs.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'queue_updated',
        queued_prompts: ['first', 'second'],
      }),
    });

    expect(nativeStore.steerQueuedPrompt(1)).toBe(true);
    expect(nativeStore.queuedPrompts).toEqual(['first']);
    const nativeFrames = nativeWs.sent.map((raw) => JSON.parse(raw) as { type: string });
    expect(nativeFrames).toEqual([{ type: 'steer_queued_prompt', index: 1 }]);
    expect(nativeFrames.some((f) => f.type === 'send_prompt')).toBe(false);

    nativeStore.dispose();
  });

  it('does not double-pop identical queued prompts after server queue_updated', async () => {
    const { store, ws } = await openStore(
      makeSession({ status: 'working', engine_kind: 'runtime' }),
    );

    expect(store.sendPrompt('run tests', [], 'queue')).toBe(true);
    expect(store.sendPrompt('run tests', [], 'queue')).toBe(true);
    expect(store.queuedPrompts).toEqual(['run tests', 'run tests']);

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'queue_updated',
        queued_prompts: ['run tests'],
      }),
    });
    expect(store.queuedPrompts).toEqual(['run tests']);

    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'user_message',
        turn_id: 't1',
        turn_seq: 1,
        text: 'run tests',
        attachments: [],
        source: 'user',
      }),
    });
    expect(store.queuedPrompts).toEqual(['run tests']);

    store.dispose();
  });

  it('does not pop queuedPrompts on Native direct steer user_message with turn_seq null', async () => {
    const session = makeSession({ status: 'working', engine_kind: 'native' });
    const { store, ws } = await openStore(session);

    ws.receive({
      type: 'snapshot',
      session,
      board: [],
      pending_approvals: [],
      events: [],
      last_seq: 0,
      queued_prompts: ['fix bug'],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });
    expect(store.queuedPrompts).toEqual(['fix bug']);

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'user_message',
        turn_id: 't1',
        turn_seq: null,
        text: 'fix bug',
        attachments: [],
        source: 'user',
      }),
    });
    expect(store.queuedPrompts).toEqual(['fix bug']);

    store.dispose();
  });

  it('creates and updates real SubagentEntry records with rich fields and tracks runningSubagentsCount', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'subagent_spawned',
        child_session_id: 'child-1',
        role: 'Audit quota providers',
        description: 'Audit quota providers',
        agent_type: 'research',
        model_id: 'claude-sonnet-4',
        status: 'working',
        started_at: 1000,
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1500, {
        type: 'subagent_spawned',
        child_session_id: 'child-2',
        role: 'Check tests (reviewer)',
        status: 'starting',
      }),
    });

    expect(store.runningSubagentsCount).toBe(2);

    ws.receive({
      type: 'event',
      entry: seqEvent(3, 45_000, {
        type: 'subagent_spawned',
        child_session_id: 'child-1',
        role: '',
        status: 'completed',
        tokens_used: 18_200,
        tool_uses: 9,
        summary: 'Found 3 quota endpoints across providers.',
        ended_at: 45_000,
      }),
    });

    const subItems = store.items.filter((it) => it.kind === 'subagent');
    expect(subItems).toHaveLength(2);
    expect(subItems[0]).toMatchObject({
      kind: 'subagent',
      id: 'sub-child-1',
      childSessionId: 'child-1',
      role: 'Audit quota providers',
      status: 'completed',
    });

    expect(store.subagents[0]).toEqual({
      id: 'child-1',
      description: 'Audit quota providers',
      agentType: 'research',
      model: 'claude-sonnet-4',
      status: 'completed',
      startedAt: 1000,
      endedAt: 45_000,
      tokensUsed: 18_200,
      toolUses: 9,
      summary: 'Found 3 quota endpoints across providers.',
    });
    expect(store.subagents[1]).toEqual({
      id: 'child-2',
      description: 'Check tests',
      agentType: 'reviewer',
      status: 'starting',
      startedAt: 1500,
      endedAt: null,
      tokensUsed: 0,
      toolUses: 0,
    });
    expect(store.runningSubagentsCount).toBe(1);

    store.dispose();
  });

  it('enriches duplicate tool_call_started in place without duplicating tool items or creating fake subagents', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-enrich-1',
        name: 'Agent',
        category: 'agent',
        input_preview: {},
      }),
    });
    expect(store.items).toHaveLength(1);
    expect(store.auditLog).toHaveLength(1);
    expect(store.subagents).toEqual([]);

    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-enrich-1',
        name: 'Agent',
        category: 'agent',
        input_preview: {
          Role: 'Explorer',
          TypeName: 'explore',
          Prompt: 'Inspect stream store',
          Model: 'claude-sonnet',
        },
      }),
    });

    expect(store.items).toHaveLength(1);
    expect(store.auditLog).toHaveLength(1);
    expect(store.items[0]).toMatchObject({
      kind: 'tool',
      callId: 'call-enrich-1',
      inputPreview: {
        Role: 'Explorer',
        TypeName: 'explore',
        Prompt: 'Inspect stream store',
        Model: 'claude-sonnet',
      },
    });
    expect(store.auditLog[0]?.detail).toContain('Explorer');
    expect(store.subagents).toEqual([]);

    store.dispose();
  });

  it('hydrates real child sessions from snapshot.subagent_ids via app.sessionById', async () => {
    const childSession = makeSession({
      id: 'child-snap-1',
      parent_session_id: 'sess-ended',
      title: 'Verify auth routes',
      agent: 'subagent:reviewer',
      agent_type: 'reviewer',
      model_id: 'claude-sonnet-4',
      status: 'completed',
      started_at: 2000,
      ended_at: 64_000,
      tokens_in: 12_000,
      tokens_out: 6_200,
      stopped_by_user: false,
      spawned_by_tool_call_id: 'call-snap-1',
    });
    sessionByIdMock.set(childSession.id, childSession);

    const endedSession = makeSession({
      id: 'sess-ended',
      status: 'completed',
      ended_at: 70_000,
    });
    const { store: snapStore, ws: snapWs } = await openStore(endedSession);

    snapWs.receive({
      type: 'snapshot',
      session: endedSession,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 1000, {
          type: 'tool_call_started',
          turn_id: 't1',
          call_id: 'call-read-snap',
          name: 'read_file',
          category: 'read',
          input_preview: { path: 'src/auth.rs' },
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: ['child-snap-1'],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });

    expect(snapStore.subagents).toEqual([
      {
        id: 'child-snap-1',
        description: 'Verify auth routes',
        agentType: 'reviewer',
        model: 'claude-sonnet-4',
        status: 'completed',
        startedAt: 2000,
        endedAt: 64_000,
        toolCallId: 'call-snap-1',
        tokensUsed: 18_200,
        toolUses: 0,
      },
    ]);
    expect(snapStore.runningSubagentsCount).toBe(0);

    snapStore.dispose();
  });

  it('keeps real session subagent index in sync on turn_rewound', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'user_message',
        turn_id: 't1',
        turn_seq: 1,
        text: 'Turn 1',
        attachments: [],
        source: 'user',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1200, {
        type: 'subagent_spawned',
        child_session_id: 'child-keep',
        role: 'Reviewer',
        status: 'working',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(3, 2000, {
        type: 'user_message',
        turn_id: 't2',
        turn_seq: 2,
        text: 'Turn 2',
        attachments: [],
        source: 'user',
      }),
    });

    ws.receive({
      type: 'event',
      entry: seqEvent(4, 3000, {
        type: 'turn_rewound',
        target_turn_seq: 1,
        restored_files: [],
        removed_turns: 1,
      }),
    });

    expect(store.subagents.map((s) => s.id)).toEqual(['child-keep']);

    // Subsequent subagent_spawned for child-keep still updates in place after index rebuild
    ws.receive({
      type: 'event',
      entry: seqEvent(5, 3500, {
        type: 'subagent_spawned',
        child_session_id: 'child-keep',
        role: 'Reviewer',
        status: 'completed',
      }),
    });
    const subItems = store.items.filter((it) => it.kind === 'subagent');
    expect(subItems).toHaveLength(1);
    expect(subItems[0]).toMatchObject({
      childSessionId: 'child-keep',
      status: 'completed',
    });

    store.dispose();
  });

  it('links spawn_agent tool call_id to real SubagentEntry and captures summary, error, and stopped state', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    // 1) Successful spawn_agent captures tool output as summary
    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-spawn-1',
        name: 'spawn_agent',
        category: 'agent',
        input_preview: {
          description: 'Audit stream store',
          agent_type: 'reviewer',
          prompt: 'Check for edge cases',
          model: 'claude-sonnet-4',
        },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'subagent_spawned',
        child_session_id: 'child-linked-1',
        role: 'Reviewer',
        status: 'working',
        call_id: 'call-spawn-1',
      }),
    });
    expect(store.subagents).toHaveLength(1);
    expect(store.subagents[0]).toMatchObject({
      id: 'child-linked-1',
      description: 'Audit stream store',
      agentType: 'reviewer',
      status: 'working',
      toolCallId: 'call-spawn-1',
      prompt: 'Check for edge cases',
      model: 'claude-sonnet-4',
    });

    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1300, {
        type: 'tool_output_delta',
        turn_id: 't1',
        call_id: 'call-spawn-1',
        stream: 'stdout',
        chunk: 'No issues found.',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(4, 2500, {
        type: 'tool_call_finished',
        turn_id: 't1',
        call_id: 'call-spawn-1',
        ok: true,
        duration_ms: 1500,
        summary: 'Review done',
      }),
    });
    expect(store.subagents[0]?.summary).toBe('No issues found.');

    // 2) Failed spawn_agent captures error
    ws.receive({
      type: 'event',
      entry: seqEvent(5, 3000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-spawn-fail',
        name: 'spawn_agent',
        category: 'agent',
        input_preview: { description: 'Failing task', agent_type: 'coder' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(6, 3050, {
        type: 'subagent_spawned',
        child_session_id: 'child-fail-1',
        role: 'Failing task',
        status: 'working',
        call_id: 'call-spawn-fail',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(7, 3500, {
        type: 'tool_call_finished',
        turn_id: 't1',
        call_id: 'call-spawn-fail',
        ok: false,
        duration_ms: 450,
        summary: 'Rate limit exceeded',
      }),
    });
    expect(store.subagents[1]?.error).toBe('Rate limit exceeded');

    // 3) Stopped spawn_agent does NOT treat "Subagent was stopped by user." as summary
    ws.receive({
      type: 'event',
      entry: seqEvent(8, 4000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-spawn-stop',
        name: 'spawn_agent',
        category: 'agent',
        input_preview: { description: 'Stopped task', agent_type: 'research' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(9, 4050, {
        type: 'subagent_spawned',
        child_session_id: 'child-stop-1',
        role: 'Stopped task',
        status: 'working',
        call_id: 'call-spawn-stop',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(10, 4100, {
        type: 'tool_output_delta',
        turn_id: 't1',
        call_id: 'call-spawn-stop',
        stream: 'stdout',
        chunk: 'Subagent was stopped by user.',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(11, 4200, {
        type: 'tool_call_finished',
        turn_id: 't1',
        call_id: 'call-spawn-stop',
        ok: true,
        duration_ms: 200,
        summary: 'stopped',
      }),
    });
    expect(store.subagents[2]?.summary).toBeUndefined();
    expect(store.subagents[2]?.stoppedByUser).toBe(true);

    // cancelSubagent sends cancel_subagent WS frame.
    expect(store.cancelSubagent('child-linked-1')).toBe(true);
    expect(ws.sent.map((raw) => JSON.parse(raw))).toEqual([
      { type: 'cancel_subagent', subagent_id: 'child-linked-1' },
    ]);

    store.dispose();
  });

  it('reports isStreamingAssistant only while working with an assistant tail item', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));
    expect(store.isStreamingAssistant).toBe(false);

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, { type: 'text_delta', turn_id: 't1', text: 'Working...' }),
    });
    expect(store.isStreamingAssistant).toBe(true);

    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'c-1',
        name: 'read_file',
        category: 'read',
        input_preview: { path: 'a.rs' },
      }),
    });
    expect(store.isStreamingAssistant).toBe(false);

    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1200, { type: 'text_delta', turn_id: 't1', text: 'Done.' }),
    });
    expect(store.isStreamingAssistant).toBe(true);

    ws.receive({
      type: 'event',
      entry: seqEvent(4, 1300, {
        type: 'turn_finished',
        turn_id: 't1',
        stop_reason: 'end_turn',
        duration_ms: 300,
      }),
    });
    expect(store.isStreamingAssistant).toBe(false);

    store.dispose();
  });

  it('updates and resets contextLimit on model_switched events', async () => {
    const { store, ws } = await openStore(makeSession({ context_limit: 200_000 }));
    expect(store.contextLimit).toBe(200_000);

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'model_switched',
        from_provider: 'codex',
        from_model: 'gpt-5',
        to_provider: 'anthropic',
        to_model: 'claude-opus-4',
        mode: 'native_ir',
        to_context_limit: 1_000_000,
      }),
    });
    expect(store.providerId).toBe('anthropic');
    expect(store.modelId).toBe('claude-opus-4');
    expect(store.contextLimit).toBe(1_000_000);

    ws.receive({
      type: 'event',
      entry: seqEvent(2, 2000, {
        type: 'model_switched',
        from_provider: 'anthropic',
        from_model: 'claude-opus-4',
        to_provider: 'antigravity',
        to_model: 'gemini-4-neon-high',
        mode: 'handoff_bridge',
        to_context_limit: 0,
      }),
    });
    expect(store.contextLimit).toBe(0);

    store.dispose();
  });

  it('records live quota_updated events into usageStore', async () => {
    const { store, ws } = await openStore(makeSession());
    const quota: ProviderQuota = {
      provider_id: 'claude_code',
      display_name: 'Claude Code',
      status: 'allowed',
      plan_type: 'max',
      windows: [
        { label: '5-hour', used_percent: 22, resets_at: 1_700_000_000_000, window_mins: 300 },
        { label: '7-day', used_percent: 45, resets_at: 1_700_500_000_000, window_mins: 10080 },
      ],
      balance_usd: null,
      limit_usd: null,
      usage_daily_usd: null,
      usage_weekly_usd: null,
      detail: null,
      observed_at: 9_999_999_999,
    };

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'quota_updated',
        quota,
      }),
    });

    expect(usageStore.quotaForProvider('claude')).toEqual(quota);
    expect(usageStore.quotaForProvider('claude_code')).toEqual(quota);

    store.dispose();
  });

  it('reconnects cleanly and sends prompts after resuming an exited session', async () => {
    const detached = makeSession({ status: 'detached' });
    const { store, ws: ws1 } = await openStore(detached);

    ws1.receive({
      type: 'snapshot',
      session: detached,
      board: [],
      pending_approvals: [],
      events: [],
      last_seq: 3,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });
    ws1.receive({ type: 'exit', status: 'detached' });
    ws1.close();
    expect(store.conn).toBe('exited');

    store.updateSessionMeta(makeSession({ status: 'idle' }));
    await Promise.resolve();
    await Promise.resolve();

    expect(FakeWebSocket.instances).toHaveLength(2);
    const ws2 = FakeWebSocket.instances[1]!;
    expect(ws2.url).toBe('ws://127.0.0.1/api/sessions/sess-1/ws');

    ws2.open();
    expect(store.conn).toBe('open');
    expect(store.sendPrompt('hello after resume')).toBe(true);
    expect(ws2.sent).toHaveLength(1);
    expect(JSON.parse(ws2.sent[0]!)).toMatchObject({
      type: 'send_prompt',
      text: 'hello after resume',
    });
    expect(toastMock).not.toHaveBeenCalled();

    store.dispose();
  });

  it('replaces an in-flight historical socket and ignores its late exit when resumed quickly', async () => {
    const { store, ws: ws1 } = await openStore(makeSession({ status: 'detached' }));

    store.updateSessionMeta(makeSession({ status: 'idle' }));
    await Promise.resolve();
    await Promise.resolve();

    expect(ws1.readyState).toBe(FakeWebSocket.CLOSED);
    expect(FakeWebSocket.instances).toHaveLength(2);
    const ws2 = FakeWebSocket.instances[1]!;

    ws1.receive({ type: 'exit', status: 'detached' });
    expect(store.status).toBe('idle');
    expect(store.conn).not.toBe('exited');

    ws2.open();
    expect(store.conn).toBe('open');
    expect(store.sendPrompt('hi')).toBe(true);

    store.dispose();
  });

  it('resets lastSeq across stop and resume so lower reconstructed sequences are not dropped', async () => {
    const idleSession = makeSession({ status: 'idle' });
    const { store, ws: ws1 } = await openStore(idleSession);

    ws1.receive({
      type: 'snapshot',
      session: idleSession,
      board: [],
      pending_approvals: [],
      events: [],
      last_seq: 50,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });
    ws1.receive({ type: 'exit', status: 'detached' });
    ws1.close();

    store.updateSessionMeta(makeSession({ status: 'detached' }));
    store.updateSessionMeta(makeSession({ status: 'idle' }));
    await Promise.resolve();
    await Promise.resolve();

    expect(FakeWebSocket.instances).toHaveLength(2);
    const ws2 = FakeWebSocket.instances[1]!;
    expect(ws2.url).toBe('ws://127.0.0.1/api/sessions/sess-1/ws');

    ws2.open();
    ws2.receive({
      type: 'snapshot',
      session: makeSession({ status: 'idle' }),
      board: [],
      pending_approvals: [],
      events: [],
      last_seq: 2,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });
    ws2.receive({
      type: 'event',
      entry: seqEvent(3, 2000, {
        type: 'text_delta',
        turn_id: 't2',
        text: 'resumed reply',
      }),
    });

    expect(store.items).toContainEqual(
      expect.objectContaining({
        kind: 'assistant',
        text: 'resumed reply',
      }),
    );

    store.dispose();
  });

  it('does not double-connect on initial mount or reconnect on non-live metadata updates', async () => {
    const store = new HarnessStreamStore(makeSession({ status: 'idle' }));
    store.updateSessionMeta(makeSession({ status: 'idle' }));
    store.connect();
    await Promise.resolve();
    await Promise.resolve();

    expect(FakeWebSocket.instances).toHaveLength(1);
    const ws1 = FakeWebSocket.instances[0]!;
    ws1.open();

    store.updateSessionMeta(makeSession({ status: 'working' }));
    await Promise.resolve();
    await Promise.resolve();
    expect(FakeWebSocket.instances).toHaveLength(1);

    ws1.receive({ type: 'exit', status: 'detached' });
    ws1.close();
    expect(store.conn).toBe('exited');

    store.updateSessionMeta(makeSession({ status: 'detached', title: 'Renamed' }));
    await Promise.resolve();
    await Promise.resolve();
    expect(FakeWebSocket.instances).toHaveLength(1);

    store.dispose();
  });

  it('wraps updateSessionMeta state reads in svelte untrack to prevent $effect feedback loops', async () => {
    const { store, ws: ws1 } = await openStore(makeSession({ status: 'idle' }));
    untrackSpy.mockClear();

    store.updateSessionMeta(makeSession({ status: 'working' }));
    expect(untrackSpy).toHaveBeenCalledTimes(1);

    ws1.receive({ type: 'exit', status: 'detached' });
    ws1.close();
    expect(store.conn).toBe('exited');
    untrackSpy.mockClear();

    store.updateSessionMeta(makeSession({ status: 'idle' }));
    await Promise.resolve();
    await Promise.resolve();
    expect(untrackSpy).toHaveBeenCalledTimes(1);
    expect(FakeWebSocket.instances).toHaveLength(2);
    const ws2 = FakeWebSocket.instances[1];
    if (!ws2) throw new Error('expected reconnect FakeWebSocket');
    ws2.open();
    expect(store.conn).toBe('open');

    store.updateSessionMeta(makeSession({ id: 'other-session', status: 'idle' }));
    expect(untrackSpy).toHaveBeenCalledTimes(1);

    store.dispose();
  });

  it('transitions child sessions to terminal status on turn_finished and never reverts terminal status to idle', async () => {
    // 1) stop_reason: 'error' -> 'failed' and never reverts on later turn_finished
    const errChild = makeSession({
      id: 'child-err',
      agent: 'subagent:research',
      parent_session_id: 'parent-1',
      status: 'working',
    });
    const { store: errStore, ws: errWs } = await openStore(errChild);
    errWs.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'turn_finished',
        turn_id: 't1',
        stop_reason: 'error',
        duration_ms: 400,
      }),
    });
    expect(errStore.status).toBe('failed');

    // Subsequent turn_finished must not revert terminal 'failed' back to 'idle' or 'completed'
    errWs.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'turn_finished',
        turn_id: 't1',
        stop_reason: 'end_turn',
        duration_ms: 400,
      }),
    });
    expect(errStore.status).toBe('failed');
    errStore.dispose();

    // 2) stop_reason: 'cancelled' -> 'detached'
    const cancelChild = makeSession({
      id: 'child-cancel',
      agent: 'subagent:research',
      parent_session_id: 'parent-1',
      status: 'working',
    });
    const { store: cancelStore, ws: cancelWs } = await openStore(cancelChild);
    cancelWs.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'turn_finished',
        turn_id: 't1',
        stop_reason: 'cancelled',
        duration_ms: 250,
      }),
    });
    expect(cancelStore.status).toBe('detached');
    cancelStore.dispose();

    // 3) stop_reason: 'end_turn' -> 'completed'
    const okChild = makeSession({
      id: 'child-ok',
      agent: 'subagent:research',
      parent_session_id: 'parent-1',
      status: 'working',
    });
    const { store: okStore, ws: okWs } = await openStore(okChild);
    okWs.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'turn_finished',
        turn_id: 't1',
        stop_reason: 'end_turn',
        duration_ms: 800,
      }),
    });
    expect(okStore.status).toBe('completed');
    okStore.dispose();

    // 4) Non-subagent main session already terminal ('failed') is not clobbered to 'idle'
    const failedMain = makeSession({
      id: 'main-failed',
      agent: 'codex',
      parent_session_id: null,
      status: 'failed',
    });
    const { store: mainStore, ws: mainWs } = await openStore(failedMain);
    mainWs.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'turn_finished',
        turn_id: 't1',
        stop_reason: 'error',
        duration_ms: 300,
      }),
    });
    expect(mainStore.status).toBe('failed');
    mainStore.dispose();
  });

  it('prefers the longer non-stopped report when merging subagent_spawned and tool_call_finished', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));
    const shortPreview = 'Short preview of findings.';
    const fullReport =
      'Complete detailed audit report covering every endpoint, edge case, and follow-up recommendation across all modules.';

    // Case A: short preview arrives first in subagent_spawned, then full report in tool_call_finished
    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-a',
        name: 'spawn_agent',
        category: 'agent',
        input_preview: { description: 'Audit A', agent_type: 'research' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'subagent_spawned',
        child_session_id: 'child-a',
        role: 'Audit A',
        status: 'completed',
        call_id: 'call-a',
        summary: shortPreview,
      }),
    });
    expect(store.subagents[0]?.summary).toBe(shortPreview);

    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1200, {
        type: 'tool_output_delta',
        turn_id: 't1',
        call_id: 'call-a',
        stream: 'stdout',
        chunk: fullReport,
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(4, 1300, {
        type: 'tool_call_finished',
        turn_id: 't1',
        call_id: 'call-a',
        ok: true,
        duration_ms: 300,
        summary: 'done',
      }),
    });
    expect(store.subagents[0]?.summary).toBe(fullReport);

    // Case B: full report arrives first in tool_call_finished, then short preview in subagent_spawned
    ws.receive({
      type: 'event',
      entry: seqEvent(5, 2000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-b',
        name: 'spawn_agent',
        category: 'agent',
        input_preview: { description: 'Audit B', agent_type: 'research' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(6, 2050, {
        type: 'subagent_spawned',
        child_session_id: 'child-b',
        role: 'Audit B',
        status: 'working',
        call_id: 'call-b',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(7, 2100, {
        type: 'tool_output_delta',
        turn_id: 't1',
        call_id: 'call-b',
        stream: 'stdout',
        chunk: fullReport,
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(8, 2200, {
        type: 'tool_call_finished',
        turn_id: 't1',
        call_id: 'call-b',
        ok: true,
        duration_ms: 200,
        summary: 'done',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(9, 2300, {
        type: 'subagent_spawned',
        child_session_id: 'child-b',
        role: 'Audit B',
        status: 'completed',
        call_id: 'call-b',
        summary: shortPreview,
      }),
    });
    expect(store.subagents[1]?.summary).toBe(fullReport);

    store.dispose();
  });

  it('hydrates and updates MCP subagent_spawned without a matching tool_call_started', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'mcp-transport-call-1',
        name: 'mcp__blirp__spawn_agent',
        category: 'mcp',
        input_preview: { description: 'Cross-model review', model: 'anthropic/claude-opus-4-20250514' },
      }),
    });

    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'subagent_spawned',
        child_session_id: 'child-mcp-1',
        role: 'Reviewer',
        description: 'Cross-model review',
        agent_type: 'reviewer',
        model_id: 'anthropic/claude-opus-4-20250514',
        status: 'working',
        call_id: 'unmatched-mcp-call-id',
        started_at: 1050,
      }),
    });

    expect(store.subagents).toEqual([
      {
        id: 'child-mcp-1',
        description: 'Cross-model review',
        agentType: 'reviewer',
        model: 'anthropic/claude-opus-4-20250514',
        status: 'working',
        startedAt: 1050,
        endedAt: null,
        toolCallId: 'unmatched-mcp-call-id',
        tokensUsed: 0,
        toolUses: 0,
      },
    ]);
    const subItemsInitial = store.items.filter((it) => it.kind === 'subagent');
    expect(subItemsInitial).toEqual([
      {
        kind: 'subagent',
        id: 'sub-child-mcp-1',
        ts: 1050,
        childSessionId: 'child-mcp-1',
        role: 'Reviewer',
        status: 'working',
      },
    ]);

    ws.receive({
      type: 'event',
      entry: seqEvent(3, 5200, {
        type: 'subagent_spawned',
        child_session_id: 'child-mcp-1',
        role: 'Reviewer',
        description: 'Cross-model review',
        agent_type: 'reviewer',
        model_id: 'anthropic/claude-opus-4-20250514',
        status: 'completed',
        call_id: 'unmatched-mcp-call-id',
        started_at: 1050,
        ended_at: 5150,
        tokens_used: 14_200,
        tool_uses: 6,
        summary: 'All checks passed with zero issues.',
      }),
    });

    expect(store.subagents).toHaveLength(1);
    expect(store.subagents[0]).toEqual({
      id: 'child-mcp-1',
      description: 'Cross-model review',
      agentType: 'reviewer',
      model: 'anthropic/claude-opus-4-20250514',
      status: 'completed',
      startedAt: 1050,
      endedAt: 5150,
      toolCallId: 'unmatched-mcp-call-id',
      tokensUsed: 14_200,
      toolUses: 6,
      summary: 'All checks passed with zero issues.',
    });
    const subItemsFinal = store.items.filter((it) => it.kind === 'subagent');
    expect(subItemsFinal).toHaveLength(1);
    expect(subItemsFinal[0]).toEqual({
      kind: 'subagent',
      id: 'sub-child-mcp-1',
      ts: 1050,
      childSessionId: 'child-mcp-1',
      role: 'Reviewer',
      status: 'completed',
    });

    store.dispose();
  });
});

describe('usage quota helpers', () => {
  const antigravityQuota: ProviderQuota = {
    provider_id: 'antigravity',
    display_name: 'Antigravity',
    status: 'allowed',
    plan_type: 'pro',
    windows: [
      { label: 'Gemini · 5-hour', used_percent: 8, resets_at: null, window_mins: 300 },
      { label: 'Gemini · 7-day', used_percent: 58, resets_at: null, window_mins: 10080 },
      { label: 'Claude/GPT · 5-hour', used_percent: 31, resets_at: null, window_mins: 300 },
      { label: 'Claude/GPT · 7-day', used_percent: 74, resets_at: null, window_mins: 10080 },
    ],
    balance_usd: null,
    limit_usd: null,
    usage_daily_usd: null,
    usage_weekly_usd: null,
    detail: null,
    observed_at: 1000,
  };

  it('clamps quota percentages, computes max pct, tone, and reset strings', () => {
    expect(clampQuotaPct(Number.NaN)).toBe(0);
    expect(clampQuotaPct(-10)).toBe(0);
    expect(clampQuotaPct(140)).toBe(100);
    expect(clampQuotaPct(42.5)).toBe(42.5);

    expect(quotaMaxPct(antigravityQuota)).toBe(74);
    expect(quotaTone('allowed', 40)).toBe('ok');
    expect(quotaTone('allowed_warning', 50)).toBe('warn');
    expect(quotaTone('allowed', 85)).toBe('warn');
    expect(quotaTone('allowed', 95)).toBe('crit');
    expect(quotaTone('rejected', 10)).toBe('crit');
    expect(quotaTone('limited', 10)).toBe('crit');

    const now = 1_700_000_000_000;
    expect(formatQuotaReset(null, now)).toBe('');
    expect(formatQuotaReset(now - 1000, now)).toBe('resetting');
    expect(formatQuotaReset(now + 45 * 60_000, now)).toBe('resets in 45m');
    expect(formatQuotaReset(now + (2 * 60 + 15) * 60_000, now)).toBe('resets in 2h 15m');
    expect(formatQuotaReset(now + (26 * 60) * 60_000, now)).toBe('resets in 1d 2h');
  });

  it('formats Antigravity compact quota labels by active model family and handles fallbacks', () => {
    expect(formatCompactQuotaLabel(antigravityQuota, 'gemini-4-neon-high')).toBe('5h 8% · 7d 58%');
    expect(formatCompactQuotaLabel(antigravityQuota, 'claude-opus-5-5-high')).toBe(
      '5h 31% · 7d 74%',
    );
    expect(formatCompactQuotaLabel(antigravityQuota, 'gpt-5-codex')).toBe('5h 31% · 7d 74%');

    const openrouterQuota: ProviderQuota = {
      ...antigravityQuota,
      provider_id: 'openrouter',
      windows: [],
      balance_usd: 12.5,
      detail: 'API credits',
    };
    expect(formatCompactQuotaLabel(openrouterQuota)).toBe('$12.50 left');
    expect(formatCompactQuotaLabel({ ...openrouterQuota, balance_usd: null })).toBe('API credits');
    expect(
      formatCompactQuotaLabel({ ...openrouterQuota, balance_usd: null, detail: null }),
    ).toBe('allowed');

    usageStore.recordQuota(antigravityQuota);
    expect(usageStore.quotaForProvider('agy')?.provider_id).toBe('antigravity');
  });

  it('quotaMaxPct scopes Antigravity utilization to active model family', () => {
    const skewedAntigravity: ProviderQuota = {
      ...antigravityQuota,
      windows: [
        { label: 'Gemini · 5-hour', used_percent: 8, resets_at: null, window_mins: 300 },
        { label: 'Gemini · 7-day', used_percent: 58, resets_at: null, window_mins: 10080 },
        { label: 'Claude/GPT · 5-hour', used_percent: 92, resets_at: null, window_mins: 300 },
        { label: 'Claude/GPT · 7-day', used_percent: 96, resets_at: null, window_mins: 10080 },
      ],
    };

    expect(selectQuotaWindows(skewedAntigravity, 'gemini-4-neon-high').map((w) => w.label)).toEqual([
      'Gemini · 5-hour',
      'Gemini · 7-day',
    ]);
    expect(
      selectQuotaWindows(skewedAntigravity, 'claude-opus-5-5-high').map((w) => w.label),
    ).toEqual(['Claude/GPT · 5-hour', 'Claude/GPT · 7-day']);

    const geminiMax = quotaMaxPct(skewedAntigravity, 'gemini-4-neon-high');
    expect(geminiMax).toBe(58);
    expect(quotaTone(skewedAntigravity.status, geminiMax)).toBe('ok');

    const claudeMax = quotaMaxPct(skewedAntigravity, 'claude-opus-5-5-high');
    expect(claudeMax).toBe(96);
    expect(quotaTone(skewedAntigravity.status, claudeMax)).toBe('crit');

    expect(quotaMaxPct(skewedAntigravity)).toBe(96);
  });

  it('normalizes legacy PascalCase ACP tool inputs and tracks background shells', () => {
    expect(
      extractShellCommand({ CommandLine: 'cargo test --workspace', WaitMsBeforeAsync: 5000 }),
    ).toBe('cargo test --workspace');
    expect(
      formatSubagentToolLine('File crates/blirp-agent/src/runtimes/acp.rs', {
        Path: 'C:\\Users\\david\\blirp\\crates\\blirp-agent\\src\\runtimes\\acp.rs',
        StartLine: 1,
      }),
    ).toEqual({
      verb: 'Read',
      target: 'C:\\Users\\david\\blirp\\crates\\blirp-agent\\src\\runtimes\\acp.rs',
    });
    expect(
      formatSubagentToolLine('Run update_steps', {
        steps: [
          { title: 'One', status: 'done' },
          { title: 'Two', status: 'in_progress' },
        ],
      }),
    ).toEqual({
      verb: 'Plan',
      target: '2 steps',
    });
    expect(engineBadgeLabel({ engine_kind: 'runtime', provider_id: 'antigravity' })).toBe(
      'Antigravity',
    );
  });

  it('tracks Code Mode toggle state and parses code_exec tool details', async () => {
    const { store, ws } = await openStore(makeSession({ code_mode: false }));
    expect(store.codeMode).toBe(false);

    expect(store.setCodeMode(true)).toBe(true);
    expect(store.codeMode).toBe(true);
    expect(JSON.parse(ws.sent.at(-1)!)).toEqual({ type: 'set_code_mode', enabled: true });

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, { type: 'code_mode_changed', enabled: false }),
    });
    expect(store.codeMode).toBe(false);

    expect(isCodeExecTool('code_exec')).toBe(true);
    expect(isCodeExecTool('mcp__blirp__code_exec')).toBe(true);
    expect(isCodeExecTool('mcp_code_mode_code_exec')).toBe(true);
    expect(isCodeExecTool('MCP Tool code_exec')).toBe(true);
    expect(isCodeExecTool('blirp:code_exec')).toBe(true);
    expect(isCodeExecTool('blirp.code_exec')).toBe(true);
    expect(isCodeExecTool('Run code_exec')).toBe(true);
    expect(isCodeExecTool('REPL')).toBe(true);
    expect(isCodeExecTool('read_file')).toBe(false);
    expect(isCodeExecTool('exec_command')).toBe(false);

    expect(
      extractCodeExecDetails({
        code: 'const x = 1;\nconst y = 2;\n({ x, y })',
        description: 'Compute sum',
      }),
    ).toEqual({
      code: 'const x = 1;\nconst y = 2;\n({ x, y })',
      description: 'Compute sum',
      lineCount: 3,
    });

    expect(
      extractCodeExecDetails({
        ServerName: 'blirp',
        ToolName: 'code_exec',
        Arguments: {
          code: "await glob('*')\n1",
          description: 'list',
        },
      }),
    ).toEqual({
      code: "await glob('*')\n1",
      description: 'list',
      lineCount: 2,
    });

    store.dispose();
  });

  it('keeps isWorking true during waiting status after approval_requested', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));
    expect(store.isWorking).toBe(true);

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'approval_requested',
        approval: {
          request_id: 'req-1',
          call_id: 'call-1',
          tool: 'run_shell',
          summary: 'Run tests',
          command_or_path: 'cargo test',
          risk: 'medium',
          created_at: 1000,
        },
      }),
    });

    expect(store.status).toBe('waiting');
    expect(store.isWorking).toBe(true);

    store.dispose();
  });

  it('keeps status working on turn_finished while queuedPrompts is non-empty and flips idle when empty', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'queue_updated',
        queued_prompts: ['Next queued prompt'],
      }),
    });
    expect(store.queuedPrompts).toEqual(['Next queued prompt']);

    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'turn_finished',
        turn_id: 't1',
        stop_reason: 'end_turn',
        duration_ms: 500,
      }),
    });
    expect(store.status).toBe('working');
    expect(store.isWorking).toBe(true);

    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1200, {
        type: 'queue_updated',
        queued_prompts: [],
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(4, 1300, {
        type: 'turn_finished',
        turn_id: 't2',
        stop_reason: 'end_turn',
        duration_ms: 400,
      }),
    });
    expect(store.status).toBe('idle');
    expect(store.isWorking).toBe(false);

    store.dispose();
  });

  it('populates source subagent on user_message without swallowing a pending user prompt', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'idle' }));

    const promptText = '[Background subagent finished]\nDone';
    expect(store.sendPrompt(promptText, [], 'queue')).toBe(true);
    expect(store.items).toHaveLength(1);
    expect(store.items[0]).toMatchObject({ kind: 'user', text: promptText, pending: true });

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 2000, {
        type: 'user_message',
        turn_id: 't1',
        turn_seq: 1,
        text: promptText,
        attachments: [],
        source: 'subagent',
      }),
    });

    expect(store.items).toHaveLength(2);
    expect(store.items[0]).toMatchObject({
      kind: 'user',
      text: promptText,
      pending: true,
    });
    expect(store.items[1]).toMatchObject({
      kind: 'user',
      id: 'u-1',
      text: promptText,
      source: 'subagent',
    });

    store.dispose();
  });

  it('keeps waiting status and isWorking true on turn_finished when pendingApprovals is non-empty', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'approval_requested',
        approval: {
          request_id: 'req-sub-1',
          call_id: 'call-sub-1',
          tool: 'run_shell',
          summary: 'Run tests in subagent',
          command_or_path: 'cargo test',
          risk: 'medium',
          created_at: 1000,
        },
      }),
    });
    expect(store.status).toBe('waiting');
    expect(store.pendingApprovals).toHaveLength(1);

    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'turn_finished',
        turn_id: 't1',
        stop_reason: 'end_turn',
        duration_ms: 500,
      }),
    });
    expect(store.status).toBe('waiting');
    expect(store.isWorking).toBe(true);

    store.dispose();
  });

  it('preserves working status when replaying a snapshot containing an older turn_finished event', async () => {
    const workingSession = makeSession({ status: 'working' });
    const { store, ws } = await openStore(workingSession);

    ws.receive({
      type: 'snapshot',
      session: workingSession,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 1000, {
          type: 'user_message',
          turn_id: 't1',
          turn_seq: 1,
          text: 'First turn',
          attachments: [],
          source: 'user',
        }),
        seqEvent(2, 1500, {
          type: 'turn_finished',
          turn_id: 't1',
          stop_reason: 'end_turn',
          duration_ms: 500,
        }),
        seqEvent(3, 2000, {
          type: 'user_message',
          turn_id: 't2',
          turn_seq: 2,
          text: 'Second turn still working',
          attachments: [],
          source: 'user',
        }),
      ],
      last_seq: 3,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });

    expect(store.status).toBe('working');
    expect(store.isWorking).toBe(true);

    store.dispose();
  });

  it('preserves pending optimistic user prompt when snapshot contains matching subagent user_message', async () => {
    const session = makeSession({ status: 'idle' });
    const { store, ws } = await openStore(session);

    const promptText = '[Background subagent finished]\nDone';
    expect(store.sendPrompt(promptText, [], 'queue')).toBe(true);
    expect(store.items).toHaveLength(1);
    expect(store.items[0]).toMatchObject({ kind: 'user', text: promptText, pending: true });

    ws.receive({
      type: 'snapshot',
      session,
      board: [],
      pending_approvals: [],
      events: [
        seqEvent(1, 2000, {
          type: 'user_message',
          turn_id: 't1',
          turn_seq: 1,
          text: promptText,
          attachments: [],
          source: 'subagent',
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
    });

    expect(store.items).toHaveLength(2);
    expect(store.items[0]).toMatchObject({
      kind: 'user',
      id: 'u-1',
      text: promptText,
      source: 'subagent',
    });
    expect(store.items[1]).toMatchObject({
      kind: 'user',
      text: promptText,
      pending: true,
    });

    store.dispose();
  });

  it('formats effort and permission labels in Title Case', () => {
    expect(effortLabel('low')).toBe('Low');
    expect(effortLabel('medium')).toBe('Medium');
    expect(effortLabel('high')).toBe('High');
    expect(effortLabel('xhigh')).toBe('Extra High');
    expect(effortLabel('max')).toBe('Max');
    expect(effortLabel(' XHigh ')).toBe('Extra High');
    expect(effortLabel('custom')).toBe('Custom');
    expect(effortLabel('')).toBe('');

    expect(permissionLabel('ask')).toBe('Ask Permissions');
    expect(permissionLabel('auto_edit')).toBe('Auto-Edit On');
    expect(permissionLabel('plan')).toBe('Plan Mode');
    expect(permissionLabel('bypass')).toBe('Bypass Permissions');

    expect(compactPermissionLabel('ask')).toBe('Ask');
    expect(compactPermissionLabel('auto_edit')).toBe('Auto Edit');
    expect(compactPermissionLabel('plan')).toBe('Plan');
    expect(compactPermissionLabel('bypass')).toBe('Bypass');
  });

  it('extracts plan steps from update_steps, TodoWrite, and update_board tools', () => {
    expect(
      extractPlanSteps('update_steps', {
        steps: [
          { title: 'Inspect files', status: 'completed' },
          { title: 'Implement popovers', status: 'in_progress' },
          { title: 'Run checks', status: 'pending' },
          { title: 'Blocked step', status: 'blocked' },
        ],
      }),
    ).toEqual([
      { title: 'Inspect files', status: 'done' },
      { title: 'Implement popovers', status: 'in_progress' },
      { title: 'Run checks', status: 'pending' },
      { title: 'Blocked step', status: 'blocked' },
    ]);

    expect(
      extractPlanSteps('Run update_steps', {
        steps: [
          { step: 'Step A', status: 'done' },
          { step: 'Step B', status: 'working' },
          { step: 'Step C', status: 'skipped' },
        ],
      }),
    ).toEqual([
      { title: 'Step A', status: 'done' },
      { title: 'Step B', status: 'in_progress' },
      { title: 'Step C', status: 'blocked' },
    ]);

    expect(
      extractPlanSteps('TodoWrite', {
        todos: [
          { content: 'Write tests', status: 'completed' },
          { activeForm: 'Verifying build', status: 'active' },
          { content: 'Ship change' },
        ],
      }),
    ).toEqual([
      { title: 'Write tests', status: 'done' },
      { title: 'Verifying build', status: 'in_progress' },
      { title: 'Ship change', status: 'pending' },
    ]);

    expect(
      extractPlanSteps('update_board', {
        items: [
          { title: 'Fix timer', status: 'done' },
          { title: 'Failed task', status: 'failed' },
          { title: '   ', status: 'pending' },
        ],
      }),
    ).toEqual([
      { title: 'Fix timer', status: 'done' },
      { title: 'Failed task', status: 'blocked' },
    ]);

    expect(extractPlanSteps('read_file', { steps: [{ title: 'Not a plan' }] })).toBeNull();
    expect(extractPlanSteps('bash', { todos: [{ content: 'Not a plan' }] })).toBeNull();
    expect(extractPlanSteps('update_steps', { steps: [] })).toBeNull();
    expect(extractPlanSteps('TodoWrite', null)).toBeNull();
    expect(extractPlanSteps('update_board', ['a', 'b'])).toBeNull();
    expect(extractPlanSteps('plan', { steps: [{ status: 'pending' }] })).toBeNull();
  });

  it('extracts PascalCase Antigravity plan steps and hyphenated/compact in-progress statuses', () => {
    expect(
      extractPlanSteps('update_steps', {
        Steps: [
          { Title: 'Inspect ACP payload', Status: 'Completed' },
          { Title: 'Render plan checklist', Status: 'InProgress' },
          { Content: 'Verify narrow popovers', Status: 'in-progress' },
          { Step: 'Ship polish', Status: 'Pending' },
        ],
      }),
    ).toEqual([
      { title: 'Inspect ACP payload', status: 'done' },
      { title: 'Render plan checklist', status: 'in_progress' },
      { title: 'Verify narrow popovers', status: 'in_progress' },
      { title: 'Ship polish', status: 'pending' },
    ]);

    expect(
      extractPlanSteps('update_board', {
        Items: [{ Title: 'Item A', Status: 'Done' }],
      }),
    ).toEqual([{ title: 'Item A', status: 'done' }]);

    expect(
      extractPlanSteps('TodoWrite', {
        Todos: [{ Content: 'Todo B', Status: 'Blocked' }],
      }),
    ).toEqual([{ title: 'Todo B', status: 'blocked' }]);
  });

  it('formats permission_mode_changed audit title in Title Case', async () => {
    const { store, ws } = await openStore(makeSession({ permission_mode: 'ask' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'permission_mode_changed',
        mode: 'auto_edit',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 2000, {
        type: 'permission_mode_changed',
        mode: 'bypass',
      }),
    });

    expect(store.permissionMode).toBe('bypass');
    expect(store.auditLog).toMatchObject([
      {
        kind: 'mode',
        title: 'Permission mode: Auto Edit',
        detail: 'Auto-Edit On',
        ok: true,
      },
      {
        kind: 'mode',
        title: 'Permission mode: Bypass',
        detail: 'Bypass Permissions',
        ok: true,
      },
    ]);

    store.dispose();
  });

  it('preserves authoritative idle/waiting snapshot status across replayed historical turns', async () => {
    const idleSession = makeSession({ status: 'idle' });
    const { store, ws } = await openStore(idleSession);

    ws.receive({
      type: 'snapshot',
      session: idleSession,
      events: [
        seqEvent(1, 1000, {
          type: 'user_message',
          turn_id: 't1',
          turn_seq: 1,
          text: 'hello',
          attachments: [],
          source: 'user',
        }),
        seqEvent(2, 1010, {
          type: 'turn_started',
          turn_id: 't1',
          provider_id: 'anthropic',
          model_id: 'claude-sonnet-4-6',
          effort: 'medium',
        }),
        seqEvent(3, 1020, { type: 'text_delta', turn_id: 't1', text: 'hi' }),
        seqEvent(4, 1030, {
          type: 'turn_finished',
          turn_id: 't1',
          stop_reason: 'end_turn',
          duration_ms: 30,
        }),
      ],
      board: [],
      pending_approvals: [],
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
      last_seq: 4,
    });

    expect(store.status).toBe('idle');
    expect(store.isWorking).toBe(false);
    expect(store.activeTurnId).toBeNull();
    store.dispose();

    const waitingSession = makeSession({ id: 'sess-wait', status: 'waiting' });
    const { store: waitStore, ws: waitWs } = await openStore(waitingSession);
    waitWs.receive({
      type: 'snapshot',
      session: waitingSession,
      events: [
        seqEvent(1, 1000, {
          type: 'turn_started',
          turn_id: 't1',
          provider_id: 'anthropic',
          model_id: 'claude-sonnet-4-6',
          effort: 'medium',
        }),
      ],
      board: [],
      pending_approvals: [],
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
      last_seq: 1,
    });

    expect(waitStore.status).toBe('waiting');
    expect(waitStore.isWorking).toBe(true);
    waitStore.dispose();
  });

  it('counts waiting subagents as running, hydrates subagent_ids without events, clamps clearedBeforeIndex, and queues rapid double-send', async () => {
    const sess = makeSession({ status: 'idle' });
    const { store, ws } = await openStore(sess);

    ws.receive({
      type: 'snapshot',
      session: sess,
      events: [
        seqEvent(1, 1000, {
          type: 'subagent_spawned',
          child_session_id: 'child-wait',
          role: 'research',
          status: 'waiting',
        }),
      ],
      board: [],
      pending_approvals: [],
      queued_prompts: [],
      subagent_ids: ['child-wait', 'child-no-event'],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
      last_seq: 1,
    });

    // Both child-wait ('waiting') and child-no-event (default 'working' while parent live) count as running.
    expect(store.runningSubagentsCount).toBe(2);
    expect(store.items).toContainEqual(
      expect.objectContaining({ kind: 'subagent', childSessionId: 'child-no-event' }),
    );

    // Clear local view, then receive a shorter snapshot after lag_reset: stream must not stay blank.
    store.clearLocalView();
    expect(store.visibleItems).toHaveLength(0);
    ws.receive({ type: 'lag_reset' });
    ws.receive({
      type: 'snapshot',
      session: sess,
      events: [seqEvent(2, 2000, { type: 'text_delta', turn_id: 't2', text: 'fresh' })],
      board: [],
      pending_approvals: [],
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
      last_seq: 2,
    });
    expect(store.visibleItems).toHaveLength(1);

    // Rapid double-send before turn_started: when server queues the 2nd prompt,
    // queue_updated drops the duplicate pending bubble so removing it leaves no ghost item.
    store.sendPrompt('first');
    store.sendPrompt('second');
    ws.receive({
      type: 'event',
      entry: seqEvent(3, 2100, {
        type: 'queue_updated',
        queued_prompts: ['second'],
      }),
    });
    const pendingUsers = store.items.filter((it) => it.kind === 'user' && it.pending === true);
    expect(pendingUsers).toHaveLength(1);
    expect(pendingUsers[0]).toMatchObject({ kind: 'user', text: 'first' });
    expect(store.queuedPrompts).toEqual(['second']);
    store.removeQueuedPrompt(0);
    expect(store.items.some((it) => it.kind === 'user' && it.text === 'second')).toBe(false);

    store.dispose();
  });

  it('coalesces rapid live events into one batch per animation frame and flushes interactive events immediately', async () => {
    const rafQueue: FrameRequestCallback[] = [];
    const cancelSpy = vi.fn();
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    vi.stubGlobal('cancelAnimationFrame', cancelSpy);
    try {
      const sess = makeSession({ id: 'sess-raf' });
      const store = new HarnessStreamStore(sess);
      store.connect();
      await Promise.resolve();
      const ws = FakeWebSocket.instances[FakeWebSocket.instances.length - 1]!;
      ws.open();

      // Send 5 rapid deltas; none should mutate items until the single rAF fires.
      for (let i = 1; i <= 5; i++) {
        ws.receive({
          type: 'event',
          entry: seqEvent(i, 1000 + i, {
            type: 'text_delta',
            turn_id: 't1',
            text: `chunk-${i} `,
          }),
        });
      }
      expect(rafQueue).toHaveLength(1);
      expect(store.items).toHaveLength(0);

      rafQueue.shift()!(16);
      expect(store.items).toHaveLength(1);
      expect(store.items[0]).toMatchObject({
        kind: 'assistant',
        text: 'chunk-1 chunk-2 chunk-3 chunk-4 chunk-5 ',
      });

      // Interactive/terminal events flush queued deltas immediately without waiting for rAF.
      ws.receive({
        type: 'event',
        entry: seqEvent(6, 1010, { type: 'text_delta', turn_id: 't1', text: 'done' }),
      });
      expect(rafQueue).toHaveLength(1);
      ws.receive({
        type: 'event',
        entry: seqEvent(7, 1011, {
          type: 'turn_finished',
          turn_id: 't1',
          stop_reason: 'end_turn',
          duration_ms: 10,
        }),
      });
      expect(cancelSpy).toHaveBeenCalled();
      expect(store.items[0]).toMatchObject({
        kind: 'assistant',
        text: 'chunk-1 chunk-2 chunk-3 chunk-4 chunk-5 done',
      });

      store.dispose();
    } finally {
      vi.unstubAllGlobals();
      (globalThis as Record<string, unknown>).WebSocket = FakeWebSocket;
    }
  });

  it('keeps items and auditLog references stable on usage_updated and unchanged subagent progress ticks', async () => {
    const sess = makeSession({ id: 'sess-stable-refs' });
    const store = new HarnessStreamStore(sess);
    store.connect();
    await Promise.resolve();
    const ws = FakeWebSocket.instances[FakeWebSocket.instances.length - 1]!;
    ws.open();

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'subagent_spawned',
        child_session_id: 'sub-1',
        role: 'Worker',
        status: 'working',
        tokens_used: 100,
        tool_uses: 1,
      }),
    });

    const itemsBefore = store.items;
    const auditBefore = store.auditLog;

    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1001, {
        type: 'usage_updated',
        turn_id: 't1',
        tokens_in: 500,
        tokens_out: 120,
        cache_read: 50,
        cache_write: 10,
        context_used: 680,
        context_limit: 200000,
        cost_usd: 0.01,
      }),
    });

    expect(store.tokensIn).toBe(500);
    expect(store.items).toBe(itemsBefore);
    expect(store.auditLog).toBe(auditBefore);

    // Progress tick with same role/status updates subagents metadata without cloning items.
    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1002, {
        type: 'subagent_spawned',
        child_session_id: 'sub-1',
        role: 'Worker',
        status: 'working',
        tokens_used: 250,
        tool_uses: 3,
      }),
    });

    expect(store.subagents[0]?.tokensUsed).toBe(250);
    expect(store.subagents[0]?.toolUses).toBe(3);
    expect(store.items).toBe(itemsBefore);
    expect(store.auditLog).toBe(auditBefore);

    store.dispose();
  });

  it('increments fileActivityTick on live file_diff, tool_call_finished, turn_finished, and turn_rewound only (not snapshot replay)', async () => {
    const sess = makeSession({ id: 'sess-file-activity' });
    const { store, ws } = await openStore(sess);
    expect(store.fileActivityTick).toBe(0);

    // Snapshot replay containing all 4 event types must NOT bump fileActivityTick.
    ws.receive({
      type: 'snapshot',
      session: sess,
      last_seq: 4,
      board: [],
      pending_approvals: [],
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
      background_shells: [],
      capabilities: DEFAULT_CAPS,
      events: [
        seqEvent(1, 1000, {
          type: 'file_diff',
          turn_id: 't1',
          call_id: 'c1',
          path: 'img.png',
          hunks: [],
          checkpoint_id: 'cp-1',
          lines_added: 1,
          lines_removed: 0,
        }),
        seqEvent(2, 1001, {
          type: 'tool_call_finished',
          turn_id: 't1',
          call_id: 'c1',
          ok: true,
          duration_ms: 10,
          summary: 'wrote img.png',
        }),
        seqEvent(3, 1002, {
          type: 'turn_finished',
          turn_id: 't1',
          stop_reason: 'end_turn',
          duration_ms: 20,
        }),
        seqEvent(4, 1003, {
          type: 'turn_rewound',
          target_turn_seq: 1,
          restored_files: ['img.png'],
          removed_turns: 0,
        }),
      ],
    });
    expect(store.fileActivityTick).toBe(0);

    // Non-file-activity live event must not increment fileActivityTick.
    ws.receive({
      type: 'event',
      entry: seqEvent(5, 2000, {
        type: 'text_delta',
        turn_id: 't2',
        text: 'working on image',
      }),
    });
    expect(store.fileActivityTick).toBe(0);

    // Live file_diff -> 1
    ws.receive({
      type: 'event',
      entry: seqEvent(6, 2001, {
        type: 'file_diff',
        turn_id: 't2',
        call_id: 'c2',
        path: 'img.png',
        hunks: [],
        checkpoint_id: 'cp-2',
        lines_added: 2,
        lines_removed: 1,
      }),
    });
    expect(store.fileActivityTick).toBe(1);

    // Live tool_call_finished -> 2
    ws.receive({
      type: 'event',
      entry: seqEvent(7, 2002, {
        type: 'tool_call_finished',
        turn_id: 't2',
        call_id: 'c2',
        ok: true,
        duration_ms: 12,
        summary: 'updated img.png',
      }),
    });
    expect(store.fileActivityTick).toBe(2);

    // Live turn_finished -> 3
    ws.receive({
      type: 'event',
      entry: seqEvent(8, 2003, {
        type: 'turn_finished',
        turn_id: 't2',
        stop_reason: 'end_turn',
        duration_ms: 30,
      }),
    });
    expect(store.fileActivityTick).toBe(3);

    // Live turn_rewound -> 4
    ws.receive({
      type: 'event',
      entry: seqEvent(9, 2004, {
        type: 'turn_rewound',
        target_turn_seq: 1,
        restored_files: ['img.png'],
        removed_turns: 1,
      }),
    });
    expect(store.fileActivityTick).toBe(4);

    store.dispose();
  });

  it('hides model_switch divider for initial or empty-session switches while showing it after conversation', async () => {
    const { store, ws } = await openStore(makeSession({ id: 'sess-model-switch' }));

    // 1. Initial selection on empty session updates metadata and audit log, but adds no model_switch item.
    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'model_switched',
        from_provider: 'codex',
        from_model: 'gpt-5',
        to_provider: 'anthropic',
        to_model: 'claude-sonnet-4',
        mode: 'initial',
        to_context_limit: 200_000,
      }),
    });
    expect(store.providerId).toBe('anthropic');
    expect(store.modelId).toBe('claude-sonnet-4');
    expect(store.contextLimit).toBe(200_000);
    expect(store.items.filter((it) => it.kind === 'model_switch')).toHaveLength(0);
    expect(store.auditLog[0]).toMatchObject({
      kind: 'model',
      detail: 'codex/gpt-5 -> anthropic/claude-sonnet-4 (initial selection)',
    });

    // 2. Non-initial switch before any conversation entries also skips adding a divider item.
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'model_switched',
        from_provider: 'anthropic',
        from_model: 'claude-sonnet-4',
        to_provider: 'openai',
        to_model: 'gpt-5.4',
        mode: 'handoff_bridge',
        to_context_limit: 400_000,
      }),
    });
    expect(store.providerId).toBe('openai');
    expect(store.modelId).toBe('gpt-5.4');
    expect(store.contextLimit).toBe(400_000);
    expect(store.items.filter((it) => it.kind === 'model_switch')).toHaveLength(0);

    // 3. After a user_message, a handoff_bridge switch DOES add a model_switch item.
    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1200, {
        type: 'user_message',
        turn_id: 't1',
        turn_seq: 1,
        text: 'hello',
        attachments: [],
        source: 'user',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(4, 1300, {
        type: 'model_switched',
        from_provider: 'openai',
        from_model: 'gpt-5.4',
        to_provider: 'anthropic',
        to_model: 'claude-opus-4',
        mode: 'handoff_bridge',
        to_context_limit: 1_000_000,
      }),
    });
    expect(store.providerId).toBe('anthropic');
    expect(store.modelId).toBe('claude-opus-4');
    expect(store.contextLimit).toBe(1_000_000);
    const switches = store.items.filter((it) => it.kind === 'model_switch');
    expect(switches).toHaveLength(1);
    expect(switches[0]).toMatchObject({
      kind: 'model_switch',
      fromModel: 'gpt-5.4',
      toModel: 'claude-opus-4',
      mode: 'handoff_bridge',
    });

    store.dispose();
  });
});
