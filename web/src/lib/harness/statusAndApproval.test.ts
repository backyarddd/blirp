// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import { isImmutableHardGuard } from './HarnessStream.svelte';
import { providerTotalTokens, sessionTotalTokens } from './StatusPopup.svelte';

describe('StatusPopup token totals', () => {
  it('includes cache_read_tokens and cache_write_tokens in providerTotalTokens', () => {
    expect(
      providerTotalTokens({
        tokens_in: 42,
        tokens_out: 180,
        cache_read_tokens: 1_200_000,
        cache_write_tokens: 45_000,
      }),
    ).toBe(1_245_222);
  });

  it('includes cacheRead and cacheWrite in sessionTotalTokens', () => {
    expect(
      sessionTotalTokens({
        tokensIn: 12,
        tokensOut: 30,
        cacheRead: 850_000,
        cacheWrite: 15_000,
      }),
    ).toBe(865_042);
  });

  it('handles zero cache tokens cleanly', () => {
    expect(
      providerTotalTokens({
        tokens_in: 500,
        tokens_out: 250,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
      }),
    ).toBe(750);
    expect(
      sessionTotalTokens({
        tokensIn: 500,
        tokensOut: 250,
        cacheRead: 0,
        cacheWrite: 0,
      }),
    ).toBe(750);
  });
});

describe('isImmutableHardGuard', () => {
  it('matches all three immutable protected-path guard prefixes', () => {
    expect(
      isImmutableHardGuard({
        summary: 'Refusing silent write to protected path .env',
      }),
    ).toBe(true);
    expect(
      isImmutableHardGuard({
        summary: '  Shell command references protected path ~/.ssh/id_rsa  ',
      }),
    ).toBe(true);
    expect(
      isImmutableHardGuard({
        summary: 'Shell command mutates protected path .git/config',
      }),
    ).toBe(true);
  });

  it('returns false for normal tool approvals and empty summaries', () => {
    expect(isImmutableHardGuard({ summary: 'Run shell command' })).toBe(false);
    expect(isImmutableHardGuard({ summary: 'Write file src/app.ts' })).toBe(false);
    expect(isImmutableHardGuard({ summary: '' })).toBe(false);
  });
});
