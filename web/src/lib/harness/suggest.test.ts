import { describe, expect, it } from 'vitest';
import { computeSuggestionTarget } from './suggest';
import type { StreamItem } from './stream.svelte';

function userItem(id: string, turnSeq: number, text = 'hello'): StreamItem {
  return {
    kind: 'user',
    id,
    turnId: `t-${turnSeq}`,
    turnSeq,
    ts: 1,
    text,
    attachments: [],
  };
}

function assistantItem(id: string, turnSeq: number, text = 'done'): StreamItem {
  return {
    kind: 'assistant',
    id,
    turnId: `t-${turnSeq}`,
    turnSeq,
    ts: 2,
    text,
  };
}

describe('computeSuggestionTarget', () => {
  it('returns null when there are no assistant items', () => {
    expect(computeSuggestionTarget('s1', [])).toBeNull();
    expect(computeSuggestionTarget('s1', [userItem('u1', 1)])).toBeNull();
  });

  it('returns null when the latest assistant text is blank', () => {
    expect(computeSuggestionTarget('s1', [assistantItem('a1', 1, '   ')])).toBeNull();
  });

  it('returns null when a user message follows the last assistant message', () => {
    expect(
      computeSuggestionTarget('s1', [
        userItem('u1', 1),
        assistantItem('a1', 1, 'Ready.'),
        userItem('u2', 2, 'Next'),
      ]),
    ).toBeNull();
  });

  it('builds a stable key for the latest completed assistant item', () => {
    const target = computeSuggestionTarget('sess-42', [
      userItem('u1', 1),
      assistantItem('a1', 1, 'First reply'),
      userItem('u2', 2),
      assistantItem('a2', 2, 'Would you like me to commit?'),
    ]);
    expect(target).toEqual({ key: 'sess-42:a2:2' });
  });
});
