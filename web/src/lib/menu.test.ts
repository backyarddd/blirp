import { describe, expect, it } from 'vitest';
import { anchorMoved } from './menu';

describe('anchorMoved', () => {
  const from = { top: 100, left: 50 };
  it('is false for the same position', () => {
    expect(anchorMoved(from, { top: 100, left: 50 })).toBe(false);
  });
  it('is false for a 1px shift on either axis', () => {
    expect(anchorMoved(from, { top: 101, left: 50 })).toBe(false);
    expect(anchorMoved(from, { top: 100, left: 49 })).toBe(false);
  });
  it('is true for a 2px shift of top', () => {
    expect(anchorMoved(from, { top: 102, left: 50 })).toBe(true);
  });
  it('is true for a 30px shift of left', () => {
    expect(anchorMoved(from, { top: 100, left: 80 })).toBe(true);
  });
});
