import { describe, expect, it } from 'vitest';
import type { BoardItem, BoardStatus } from '../api/types.gen';
import type { StreamItem } from './stream.svelte';
import { extractMarkdownChecklist, resolveStickyPlan } from './plan';

function makeBoard(entries: Array<[string, string, BoardStatus]>): BoardItem[] {
  return entries.map(([id, title, status]) => ({
    id,
    title,
    status,
    updated_at: 1,
  }));
}

describe('extractMarkdownChecklist', () => {
  it('parses markdown checkbox lists outside fenced code blocks', () => {
    const md = [
      'Here is the plan:',
      '- [x] Audit startup items',
      '- [~] Patch Chat mode',
      '- [ ] Add sticky plan box',
      '```md',
      '- [ ] Ignored inside fence',
      '- [ ] Also ignored',
      '```',
    ].join('\n');

    expect(extractMarkdownChecklist(md)).toEqual([
      { id: 'md-0', title: 'Audit startup items', status: 'done' },
      { id: 'md-1', title: 'Patch Chat mode', status: 'in_progress' },
      { id: 'md-2', title: 'Add sticky plan box', status: 'pending' },
    ]);
  });

  it('requires at least 2 items to avoid false positives', () => {
    expect(extractMarkdownChecklist('- [ ] Single checkbox')).toEqual([]);
  });
});

describe('resolveStickyPlan', () => {
  it('prefers live stream.board over tool calls and markdown checklists', () => {
    const board = makeBoard([
      ['1', 'Step A', 'done'],
      ['2', 'Step B', 'in_progress'],
      ['3', 'Step C', 'pending'],
    ]);
    const items: StreamItem[] = [
      {
        kind: 'assistant',
        id: 'a1',
        turnId: 't1',
        turnSeq: 1,
        ts: 1,
        text: '- [ ] Fallback 1\n- [ ] Fallback 2',
      },
    ];
    const plan = resolveStickyPlan(board, items);
    expect(plan).not.toBeNull();
    expect(plan?.source).toBe('board');
    expect(plan?.done).toBe(1);
    expect(plan?.inProgress).toBe(1);
    expect(plan?.pending).toBe(1);
    expect(plan?.total).toBe(3);
    expect(plan?.percent).toBe(33);
    expect(plan?.activeItem?.title).toBe('Step B');
    expect(plan?.allDone).toBe(false);
  });

  it('falls back to latest update_plan / update_steps tool call when board is empty', () => {
    const items: StreamItem[] = [
      {
        kind: 'tool',
        id: 't1',
        turnId: 'turn-1',
        turnSeq: 1,
        callId: 'c1',
        ts: 1,
        name: 'update_plan',
        category: 'plan',
        inputPreview: {
          plan: [
            { step: 'Read code', status: 'completed' },
            { step: 'Write fix', status: 'in_progress' },
          ],
        },
        output: '',
        stderr: '',
        ok: true,
        durationMs: 10,
        summary: null,
        finished: true,
      },
    ];
    const plan = resolveStickyPlan([], items);
    expect(plan?.source).toBe('tool');
    expect(plan?.items.map((i) => [i.title, i.status])).toEqual([
      ['Read code', 'done'],
      ['Write fix', 'in_progress'],
    ]);
  });

  it('falls back to markdown checklist in the latest turn only', () => {
    const oldTurnItems: StreamItem[] = [
      { kind: 'assistant', id: 'a1', turnId: 't1', turnSeq: 1, ts: 1, text: '- [ ] Old 1\n- [ ] Old 2' },
      { kind: 'user', id: 'u2', turnId: 't2', turnSeq: 2, ts: 2, text: 'Next question', attachments: [] },
      { kind: 'assistant', id: 'a2', turnId: 't2', turnSeq: 2, ts: 3, text: 'Plain reply without checklist.' },
    ];
    expect(resolveStickyPlan([], oldTurnItems)).toBeNull();

    const currentTurnItems: StreamItem[] = [
      { kind: 'user', id: 'u1', turnId: 't1', turnSeq: 1, ts: 1, text: 'Plan it', attachments: [] },
      { kind: 'assistant', id: 'a1', turnId: 't1', turnSeq: 1, ts: 2, text: '- [x] Done step\n- [ ] Next step' },
    ];
    const plan = resolveStickyPlan([], currentTurnItems);
    expect(plan?.source).toBe('markdown');
    expect(plan?.done).toBe(1);
    expect(plan?.total).toBe(2);
    expect(plan?.activeItem?.title).toBe('Next step');
  });
});
