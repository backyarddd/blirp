const scrollPositions = new Map<string, number>();

export function saveScrollPos(sessionId: string, scrollTop: number): void {
  if (!sessionId) return;
  scrollPositions.set(sessionId, Math.max(0, scrollTop));
  if (scrollPositions.size > 64) {
    const first = scrollPositions.keys().next().value;
    if (first !== undefined) scrollPositions.delete(first);
  }
}

export function consumeScrollPos(sessionId: string): number | null {
  const pos = scrollPositions.get(sessionId);
  if (pos === undefined) return null;
  scrollPositions.delete(sessionId);
  return pos;
}

export function clearScrollPositions(): void {
  scrollPositions.clear();
}
