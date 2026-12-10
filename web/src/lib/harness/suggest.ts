import type { StreamItem } from './stream.svelte';

export interface SuggestionTarget {
  key: string;
  lastSeq?: number;
}

/**
 * Derive a stable cache/effect key for the most recent completed assistant turn.
 * Returns null if there is no non-empty assistant response or if a newer user message
 * follows it without an assistant reply yet.
 */
export function computeSuggestionTarget(
  sessionId: string,
  items: readonly StreamItem[],
): SuggestionTarget | null {
  let lastAssistant: Extract<StreamItem, { kind: 'assistant' }> | null = null;
  let lastAssistantIdx = -1;
  let maxTurnSeq = 0;

  for (let i = 0; i < items.length; i++) {
    const item = items[i];
    if (!item) continue;
    if ('turnSeq' in item && typeof item.turnSeq === 'number' && item.turnSeq > maxTurnSeq) {
      maxTurnSeq = item.turnSeq;
    }
    if (item.kind === 'assistant' && item.text.trim().length > 0) {
      lastAssistant = item;
      lastAssistantIdx = i;
    }
  }

  if (!lastAssistant) return null;

  for (let i = lastAssistantIdx + 1; i < items.length; i++) {
    if (items[i]?.kind === 'user') return null;
  }

  const seqMarker = maxTurnSeq > 0 ? maxTurnSeq : items.length;
  return {
    key: `${sessionId}:${lastAssistant.id}:${seqMarker}`,
  };
}
