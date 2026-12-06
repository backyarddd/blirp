import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  HarnessEvent,
  HarnessServerMessage,
  ProviderQuota,
  SequencedHarnessEvent,
  Session,
} from '../api/types.gen';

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
vi.mock('../app.svelte', () => ({
  app: {
    control: true,
    sessionById: new Map<string, Session>(),
    toast: toastMock,
  },
}));

const {
  HarnessStreamStore,
  extractSubagentModel,
  extractSubagentPrompt,
  extractSubagentRole,
  isSubagentTool,
} = await import('./stream.svelte');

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

describe('subagent tool detection & role extraction', () => {
  it('detects subagent tools by category, name, or structured payload', () => {
    expect(isSubagentTool('invoke_subagent', 'mcp', null)).toBe(true);
    expect(isSubagentTool('spawn_subagent', 'mcp', null)).toBe(true);
    expect(isSubagentTool('Task', 'mcp', null)).toBe(true);
    expect(isSubagentTool('Agent', 'mcp', null)).toBe(true);
    expect(isSubagentTool('custom_subagent_runner', 'mcp', null)).toBe(true);
    expect(isSubagentTool('custom_tool', 'agent', null)).toBe(true);
    expect(
      isSubagentTool('delegate', 'mcp', { Role: 'Reviewer', TypeName: 'explore' }),
    ).toBe(true);
    expect(isSubagentTool('delegate', 'mcp', { subagent_type: 'research' })).toBe(true);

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
    expect(extractSubagentModel({ subagent_type: 'explore' })).toBe('explore');
    expect(extractSubagentModel({})).toBeUndefined();
  });
});

describe('HarnessStreamStore', () => {
  beforeEach(() => {
    FakeWebSocket.instances = [];
    toastMock.mockReset();
    untrackSpy.mockClear();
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
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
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
        }),
        seqEvent(2, 2000, {
          type: 'user_message',
          turn_id: 't1',
          turn_seq: 1,
          text: 'Pending prompt',
          attachments: [],
        }),
      ],
      last_seq: 2,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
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

  it('tracks runtime subagent tool calls in stream.subagents without duplicating spawn_subagent', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    // Runtime tool-backed subagent (invoke_subagent)
    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-sub-1',
        name: 'invoke_subagent',
        category: 'agent',
        input_preview: { Role: 'Explorer', TypeName: 'explore' },
      }),
    });
    expect(store.subagents).toEqual([
      {
        id: 'tool:call-sub-1',
        role: 'Explorer (explore)',
        status: 'working',
        ts: 1000,
        kind: 'tool',
        toolCallId: 'call-sub-1',
        turnSeq: 1,
      },
    ]);

    // Tool finishes successfully -> status transitions to completed
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 2000, {
        type: 'tool_call_finished',
        turn_id: 't1',
        call_id: 'call-sub-1',
        ok: true,
        duration_ms: 1000,
        summary: 'done',
      }),
    });
    expect(store.subagents[0]?.status).toBe('completed');

    // Failed Task subagent -> status transitions to failed
    ws.receive({
      type: 'event',
      entry: seqEvent(3, 3000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-sub-2',
        name: 'Task',
        category: 'mcp',
        input_preview: { description: 'Run security audit' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(4, 3500, {
        type: 'tool_call_finished',
        turn_id: 't1',
        call_id: 'call-sub-2',
        ok: false,
        duration_ms: 500,
        summary: 'timed out',
      }),
    });
    expect(store.subagents[1]).toMatchObject({
      id: 'tool:call-sub-2',
      role: 'Run security audit',
      status: 'failed',
      kind: 'tool',
      toolCallId: 'call-sub-2',
    });

    // Native spawn_subagent tool does not create a duplicate tool: entry; subagent_spawned creates session entry
    ws.receive({
      type: 'event',
      entry: seqEvent(5, 4000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-native-spawn',
        name: 'spawn_subagent',
        category: 'agent',
        input_preview: { role: 'Implementer' },
      }),
    });
    expect(store.subagents).toHaveLength(2);

    ws.receive({
      type: 'event',
      entry: seqEvent(6, 4100, {
        type: 'subagent_spawned',
        child_session_id: 'child-sess-9',
        role: 'Implementer',
        status: 'working',
      }),
    });
    expect(store.subagents).toHaveLength(3);
    expect(store.subagents[2]).toEqual({
      id: 'child-sess-9',
      role: 'Implementer',
      status: 'working',
      ts: 4100,
      kind: 'session',
    });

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
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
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
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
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
        }),
        seqEvent(2, 2000, {
          type: 'user_message',
          turn_id: 't2',
          turn_seq: 2,
          text: 'continue',
          attachments: [],
        }),
      ],
      last_seq: 2,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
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
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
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
        }),
        seqEvent(2, 2000, {
          type: 'user_message',
          turn_id: 't2',
          turn_seq: 2,
          text: '',
          attachments: ['/uploads/a.png'],
        }),
      ],
      last_seq: 2,
      queued_prompts: [],
      subagent_ids: [],
      loops: [],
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
      }),
    });
    expect(store.queuedPrompts).toEqual(['fix bug']);

    store.dispose();
  });

  it('updates existing subagent card in place on duplicate subagent_spawned events', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'subagent_spawned',
        child_session_id: 'child-1',
        role: 'Implementer',
        status: 'working',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 2500, {
        type: 'subagent_spawned',
        child_session_id: 'child-1',
        role: '',
        status: 'completed',
      }),
    });

    const subItems = store.items.filter((it) => it.kind === 'subagent');
    expect(subItems).toHaveLength(1);
    expect(subItems[0]).toMatchObject({
      kind: 'subagent',
      childSessionId: 'child-1',
      role: 'Implementer',
      status: 'completed',
    });

    expect(store.subagents).toEqual([
      {
        id: 'child-1',
        role: 'Implementer',
        status: 'completed',
        ts: 1000,
        kind: 'session',
      },
    ]);

    store.dispose();
  });

  it('enriches duplicate tool_call_started in place without duplicating tool items or audit entries', async () => {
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
    expect(store.subagents[0]).toMatchObject({
      id: 'tool:call-enrich-1',
      role: 'Agent',
      status: 'working',
      ts: 1000,
      turnSeq: 1,
    });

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
    expect(store.subagents).toEqual([
      {
        id: 'tool:call-enrich-1',
        role: 'Explorer (explore)',
        status: 'working',
        ts: 1000,
        kind: 'tool',
        toolCallId: 'call-enrich-1',
        turnSeq: 1,
        prompt: 'Inspect stream store',
        model: 'claude-sonnet',
      },
    ]);

    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1300, {
        type: 'tool_output_delta',
        turn_id: 't1',
        call_id: 'call-enrich-1',
        stream: 'stdout',
        chunk: 'line 1\n',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(4, 1500, {
        type: 'tool_output_delta',
        turn_id: 't1',
        call_id: 'call-enrich-1',
        stream: 'stdout',
        chunk: 'line 2',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(5, 2200, {
        type: 'tool_call_finished',
        turn_id: 't1',
        call_id: 'call-enrich-1',
        ok: true,
        duration_ms: 1200,
        summary: 'Found 2 items',
      }),
    });

    expect(store.subagents[0]).toEqual({
      id: 'tool:call-enrich-1',
      role: 'Explorer (explore)',
      status: 'completed',
      ts: 1000,
      kind: 'tool',
      toolCallId: 'call-enrich-1',
      turnSeq: 1,
      prompt: 'Inspect stream store',
      model: 'claude-sonnet',
      output: 'line 1\nline 2',
      summary: 'Found 2 items',
      durationMs: 1200,
    });

    store.dispose();
  });

  it('finalizes open tool-backed subagents on turn_finished, exit, and non-live snapshots', async () => {
    // 1) turn_finished: end_turn -> completed, error -> failed, cancelled -> detached
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'c-end',
        name: 'Task',
        category: 'agent',
        input_preview: { description: 'End turn worker' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1200, {
        type: 'turn_finished',
        turn_id: 't1',
        stop_reason: 'end_turn',
        duration_ms: 200,
      }),
    });
    expect(store.subagents[0]?.status).toBe('completed');

    ws.receive({
      type: 'event',
      entry: seqEvent(3, 2000, {
        type: 'tool_call_started',
        turn_id: 't2',
        call_id: 'c-err',
        name: 'Task',
        category: 'agent',
        input_preview: { description: 'Error worker' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(4, 2200, {
        type: 'turn_finished',
        turn_id: 't2',
        stop_reason: 'error',
        duration_ms: 200,
      }),
    });
    expect(store.subagents[1]?.status).toBe('failed');

    ws.receive({
      type: 'event',
      entry: seqEvent(5, 3000, {
        type: 'tool_call_started',
        turn_id: 't3',
        call_id: 'c-cancel',
        name: 'Task',
        category: 'agent',
        input_preview: { description: 'Cancelled worker' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(6, 3200, {
        type: 'turn_finished',
        turn_id: 't3',
        stop_reason: 'cancelled',
        duration_ms: 200,
      }),
    });
    expect(store.subagents[2]?.status).toBe('detached');

    // 2) exit frame finalizes lingering working tool subagent
    ws.receive({
      type: 'event',
      entry: seqEvent(7, 4000, {
        type: 'tool_call_started',
        turn_id: 't4',
        call_id: 'c-exit',
        name: 'Task',
        category: 'agent',
        input_preview: { description: 'Exit worker' },
      }),
    });
    expect(store.subagents[3]?.status).toBe('working');
    ws.receive({ type: 'exit', status: 'failed' });
    expect(store.subagents[3]?.status).toBe('failed');

    store.dispose();

    // 3) non-live snapshot finalizes lingering tool subagent and does not default subagent_ids to working
    const endedSession = makeSession({
      id: 'sess-ended',
      status: 'completed',
      ended_at: 5000,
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
          call_id: 'c-snap-open',
          name: 'Task',
          category: 'agent',
          input_preview: { description: 'Snapshot worker' },
        }),
      ],
      last_seq: 1,
      queued_prompts: [],
      subagent_ids: ['unknown-child-sess'],
      loops: [],
    });

    expect(snapStore.subagents.find((s) => s.id === 'tool:c-snap-open')?.status).toBe('completed');
    expect(snapStore.subagents.find((s) => s.id === 'unknown-child-sess')?.status).toBe('completed');

    snapStore.dispose();
  });

  it('prunes rewound tool-backed subagents on turn_rewound and keeps session subagent index in sync', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'user_message',
        turn_id: 't1',
        turn_seq: 1,
        text: 'Turn 1',
        attachments: [],
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1100, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-t1',
        name: 'Task',
        category: 'agent',
        input_preview: { description: 'Turn 1 subagent' },
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1200, {
        type: 'subagent_spawned',
        child_session_id: 'child-keep',
        role: 'Reviewer',
        status: 'working',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(4, 2000, {
        type: 'user_message',
        turn_id: 't2',
        turn_seq: 2,
        text: 'Turn 2',
        attachments: [],
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(5, 2100, {
        type: 'tool_call_started',
        turn_id: 't2',
        call_id: 'call-t2',
        name: 'Task',
        category: 'agent',
        input_preview: { description: 'Turn 2 subagent' },
      }),
    });

    expect(store.subagents.map((s) => s.id)).toEqual([
      'tool:call-t1',
      'child-keep',
      'tool:call-t2',
    ]);

    ws.receive({
      type: 'event',
      entry: seqEvent(6, 3000, {
        type: 'turn_rewound',
        target_turn_seq: 1,
        restored_files: [],
        removed_turns: 1,
      }),
    });

    expect(store.subagents.map((s) => s.id)).toEqual(['tool:call-t1', 'child-keep']);

    // Subsequent subagent_spawned for child-keep still updates in place after index rebuild
    ws.receive({
      type: 'event',
      entry: seqEvent(7, 3500, {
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

  it('accumulates subagent_event activity, coalesces consecutive text chunks, and caps at 200 items', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    // Arrives before any tool_call_started -> creates placeholder tool subagent.
    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'subagent_event',
        call_id: 'call-act-1',
        kind: 'text',
        text: 'Hello ',
        tool_name: 'Explorer',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(2, 1050, {
        type: 'subagent_event',
        call_id: 'call-act-1',
        kind: 'text',
        text: 'world',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1100, {
        type: 'subagent_event',
        call_id: 'call-act-1',
        kind: 'tool',
        text: 'read_file src/lib.rs',
        tool_name: 'read_file',
        ok: true,
      }),
    });

    expect(store.subagents).toHaveLength(1);
    expect(store.subagents[0]).toMatchObject({
      id: 'tool:call-act-1',
      role: 'Explorer',
      status: 'working',
      kind: 'tool',
      toolCallId: 'call-act-1',
    });
    expect(store.subagents[0]?.activity).toHaveLength(2);
    expect(store.subagents[0]?.activity?.[0]).toMatchObject({
      kind: 'text',
      text: 'Hello world',
    });
    expect(store.subagents[0]?.activity?.[1]).toMatchObject({
      kind: 'tool',
      text: 'read_file src/lib.rs',
      toolName: 'read_file',
      ok: true,
    });

    // Exceed 200 activity items -> keeps only the most recent 200.
    for (let i = 0; i < 205; i++) {
      ws.receive({
        type: 'event',
        entry: seqEvent(10 + i, 2000 + i, {
          type: 'subagent_event',
          call_id: 'call-act-1',
          kind: 'tool',
          text: `step-${i}`,
          tool_name: 'bash',
        }),
      });
    }
    expect(store.subagents[0]?.activity).toHaveLength(200);
    expect(store.subagents[0]?.activity?.[199]?.text).toBe('step-204');

    store.dispose();
  });

  it('coalesces consecutive thinking subagent events and keeps unique IDs past 200 cap', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(0, 1000, {
        type: 'subagent_event',
        call_id: 'call-think-1',
        kind: 'thinking',
        text: 'Step 1. ',
        tool_name: 'Planner',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(0, 1010, {
        type: 'subagent_event',
        call_id: 'call-think-1',
        kind: 'thinking',
        text: 'Step 2. ',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(0, 1020, {
        type: 'subagent_event',
        call_id: 'call-think-1',
        kind: 'thinking',
        text: 'Step 3.',
      }),
    });

    expect(store.subagents[0]?.activity).toHaveLength(1);
    expect(store.subagents[0]?.activity?.[0]).toMatchObject({
      kind: 'thinking',
      text: 'Step 1. Step 2. Step 3.',
    });

    for (let i = 0; i < 250; i++) {
      ws.receive({
        type: 'event',
        entry: seqEvent(0, 2000 + i, {
          type: 'subagent_event',
          call_id: 'call-think-1',
          kind: 'tool',
          text: `unseq-${i}`,
          tool_name: 'read_file',
        }),
      });
    }

    const activity = store.subagents[0]?.activity ?? [];
    expect(activity).toHaveLength(200);
    const ids = activity.map((item) => item.id);
    expect(new Set(ids).size).toBe(200);
    expect(activity[199]?.text).toBe('unseq-249');

    store.dispose();
  });

  it('links subagent_spawned call_id to spawn_subagent tool prompt/model/output/summary/durationMs and activity', async () => {
    const { store, ws } = await openStore(makeSession({ status: 'working' }));

    ws.receive({
      type: 'event',
      entry: seqEvent(1, 1000, {
        type: 'tool_call_started',
        turn_id: 't1',
        call_id: 'call-spawn-1',
        name: 'spawn_subagent',
        category: 'agent',
        input_preview: {
          role: 'Reviewer',
          prompt: 'Audit stream store',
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
      role: 'Reviewer',
      status: 'working',
      kind: 'session',
      toolCallId: 'call-spawn-1',
      prompt: 'Audit stream store',
      model: 'claude-sonnet-4',
    });

    // Live subagent_event, tool_output_delta, and tool_call_finished route to the linked session subagent.
    ws.receive({
      type: 'event',
      entry: seqEvent(3, 1200, {
        type: 'subagent_event',
        call_id: 'call-spawn-1',
        kind: 'text',
        text: 'Inspecting files...',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(4, 1300, {
        type: 'tool_output_delta',
        turn_id: 't1',
        call_id: 'call-spawn-1',
        stream: 'stdout',
        chunk: 'No issues found.',
      }),
    });
    ws.receive({
      type: 'event',
      entry: seqEvent(5, 2500, {
        type: 'tool_call_finished',
        turn_id: 't1',
        call_id: 'call-spawn-1',
        ok: true,
        duration_ms: 1500,
        summary: 'Review done',
      }),
    });

    expect(store.subagents[0]).toMatchObject({
      id: 'child-linked-1',
      status: 'working',
      output: 'No issues found.',
      summary: 'Review done',
      durationMs: 1500,
    });
    expect(store.subagents[0]?.activity).toHaveLength(1);
    expect(store.subagents[0]?.activity?.[0]?.text).toBe('Inspecting files...');

    // turn_finished cancelled does not mark kind: 'session' subagents as detached.
    ws.receive({
      type: 'event',
      entry: seqEvent(6, 2600, {
        type: 'turn_finished',
        turn_id: 't1',
        stop_reason: 'cancelled',
        duration_ms: 1600,
      }),
    });
    expect(store.subagents[0]?.status).toBe('working');

    // cancelSubagent sends cancel_subagent WS frame.
    expect(store.cancelSubagent('child-linked-1')).toBe(true);
    expect(ws.sent.map((raw) => JSON.parse(raw))).toEqual([
      { type: 'cancel_subagent', subagent_id: 'child-linked-1' },
    ]);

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
});
