import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  DRAFTS_STORAGE_KEY,
  MAX_DRAFTS,
  createDraftStore,
  draftStore,
  type ComposerAttachment,
} from './drafts.svelte';

function makeMemoryStorage(): Storage {
  const map = new Map<string, string>();
  return {
    get length(): number {
      return map.size;
    },
    clear(): void {
      map.clear();
    },
    getItem(key: string): string | null {
      return map.get(key) ?? null;
    },
    key(index: number): string | null {
      return [...map.keys()][index] ?? null;
    },
    removeItem(key: string): void {
      map.delete(key);
    },
    setItem(key: string, value: string): void {
      map.set(key, String(value));
    },
  };
}

function sampleAttachment(overrides: Partial<ComposerAttachment> = {}): ComposerAttachment {
  return {
    name: 'screenshot.png',
    path: '/tmp/screenshot.png',
    kind: 'image',
    size: 2048,
    previewUrl: 'blob:https://blirp.local/preview-1',
    imageIndex: 1,
    ...overrides,
  };
}

describe('composer draftStore', () => {
  beforeEach(() => {
    vi.stubGlobal('sessionStorage', makeMemoryStorage());
    draftStore.resetForTests();
  });

  afterEach(() => {
    draftStore.resetForTests();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it('saves and loads text independently per session ID', () => {
    draftStore.saveText('sess-a', 'Draft for session A');
    draftStore.saveText('sess-b', 'Draft for session B');

    expect(draftStore.has('sess-a')).toBe(true);
    expect(draftStore.has('sess-b')).toBe(true);
    expect(draftStore.has('sess-c')).toBe(false);

    expect(draftStore.load('sess-a')).toEqual({
      text: 'Draft for session A',
      attachments: [],
      nextImageIndex: 1,
    });
    expect(draftStore.load('sess-b')).toEqual({
      text: 'Draft for session B',
      attachments: [],
      nextImageIndex: 1,
    });
    expect(draftStore.load('sess-c')).toEqual({
      text: '',
      attachments: [],
      nextImageIndex: 1,
    });
  });

  it('persists text to sessionStorage and restores into a fresh store state', () => {
    draftStore.saveText('sess-persist', 'Keep this across reload');

    const raw = globalThis.sessionStorage.getItem(DRAFTS_STORAGE_KEY);
    expect(raw).not.toBeNull();
    expect(raw).toContain('Keep this across reload');

    const freshStore = createDraftStore();
    expect(freshStore.has('sess-persist')).toBe(true);
    expect(freshStore.load('sess-persist')).toEqual({
      text: 'Keep this across reload',
      attachments: [],
      nextImageIndex: 1,
    });
  });

  it('preserves attachments and nextImageIndex across unmount/remount cycles', () => {
    const att1 = sampleAttachment({
      name: 'one.png',
      path: '/tmp/one.png',
      previewUrl: 'blob:one',
      imageIndex: 1,
    });
    const att2 = sampleAttachment({
      name: 'two.png',
      path: '/tmp/two.png',
      previewUrl: 'blob:two',
      imageIndex: 2,
    });

    draftStore.saveText('sess-img', 'Check [Image #1] and [Image #2]');
    draftStore.saveAttachments('sess-img', [att1, att2], 3);

    // Simulate remounting the composer for the same session.
    const reloaded = draftStore.load('sess-img');
    expect(reloaded.text).toBe('Check [Image #1] and [Image #2]');
    expect(reloaded.attachments).toEqual([att1, att2]);
    expect(reloaded.nextImageIndex).toBe(3);

    // Mutating the returned array must not mutate store internals.
    reloaded.attachments.pop();
    expect(draftStore.load('sess-img').attachments).toHaveLength(2);
  });

  it('persists attachment metadata + nextImageIndex across reload and keeps attachment-only drafts', () => {
    const img1 = sampleAttachment({
      name: 'first.png',
      path: '/tmp/first.png',
      kind: 'image',
      size: 1024,
      previewUrl: 'blob:https://blirp.local/first',
      imageIndex: 1,
    });
    const doc = sampleAttachment({
      name: 'notes.pdf',
      path: '/tmp/notes.pdf',
      kind: 'pdf',
      size: 4096,
      previewUrl: null,
      imageIndex: undefined,
    });

    // Draft with text + attachments
    draftStore.saveText('sess-reload', 'Inspect [Image #1] and notes');
    draftStore.saveAttachments('sess-reload', [img1, doc], 2);

    // Attachment-only draft (empty text)
    const imgOnly = sampleAttachment({
      name: 'only.png',
      path: '/tmp/only.png',
      kind: 'image',
      size: 512,
      previewUrl: 'blob:https://blirp.local/only',
      imageIndex: 1,
    });
    draftStore.saveAttachments('sess-att-only-reload', [imgOnly], 2);

    // Verify blob URLs are NOT persisted into sessionStorage.
    const raw = globalThis.sessionStorage.getItem(DRAFTS_STORAGE_KEY);
    expect(raw).not.toBeNull();
    expect(raw).not.toContain('blob:');

    // Simulate full page reload with a fresh store instance.
    const reloadedStore = createDraftStore();
    expect(reloadedStore.has('sess-reload')).toBe(true);
    expect(reloadedStore.load('sess-reload')).toEqual({
      text: 'Inspect [Image #1] and notes',
      attachments: [
        {
          name: 'first.png',
          path: '/tmp/first.png',
          kind: 'image',
          size: 1024,
          previewUrl: null,
          imageIndex: 1,
        },
        {
          name: 'notes.pdf',
          path: '/tmp/notes.pdf',
          kind: 'pdf',
          size: 4096,
          previewUrl: null,
        },
      ],
      nextImageIndex: 2,
    });

    // Attachment-only draft survives reload too.
    expect(reloadedStore.has('sess-att-only-reload')).toBe(true);
    expect(reloadedStore.load('sess-att-only-reload')).toEqual({
      text: '',
      attachments: [
        {
          name: 'only.png',
          path: '/tmp/only.png',
          kind: 'image',
          size: 512,
          previewUrl: null,
          imageIndex: 1,
        },
      ],
      nextImageIndex: 2,
    });

    // Even if persisted nextImageIndex is missing or too low, hydration computes floor maxImageIndex + 1.
    globalThis.sessionStorage.setItem(
      DRAFTS_STORAGE_KEY,
      JSON.stringify({
        'sess-floor': {
          text: 'See [Image #2]',
          attachments: [
            { name: 'two.png', path: '/tmp/two.png', kind: 'image', size: 300, imageIndex: 2 },
          ],
          nextImageIndex: 1,
          updatedAt: 10,
        },
      }),
    );
    const floorStore = createDraftStore();
    expect(floorStore.load('sess-floor').nextImageIndex).toBe(3);
  });

  it('clears draft on send (revoking previews when requested) and prunes empty text without attachments', () => {
    const revokeSpy = vi.fn();
    vi.stubGlobal('URL', { ...URL, revokeObjectURL: revokeSpy });

    const att = sampleAttachment({ previewUrl: 'blob:to-revoke' });
    draftStore.saveText('sess-send', 'Ready to send');
    draftStore.saveAttachments('sess-send', [att], 2);

    draftStore.clear('sess-send', true);
    expect(revokeSpy).toHaveBeenCalledTimes(1);
    expect(revokeSpy).toHaveBeenCalledWith('blob:to-revoke');
    expect(draftStore.has('sess-send')).toBe(false);
    expect(draftStore.load('sess-send')).toEqual({
      text: '',
      attachments: [],
      nextImageIndex: 1,
    });
    expect(globalThis.sessionStorage.getItem(DRAFTS_STORAGE_KEY)).toBeNull();

    // Empty text with no attachments prunes the entry.
    draftStore.saveText('sess-empty', 'temporary');
    expect(draftStore.has('sess-empty')).toBe(true);
    draftStore.saveText('sess-empty', '');
    expect(draftStore.has('sess-empty')).toBe(false);
    expect(globalThis.sessionStorage.getItem(DRAFTS_STORAGE_KEY)).toBeNull();

    // Empty text WITH attachments keeps the entry alive.
    draftStore.saveAttachments('sess-att-only', [sampleAttachment({ previewUrl: 'blob:keep' })], 2);
    draftStore.saveText('sess-att-only', '');
    expect(draftStore.has('sess-att-only')).toBe(true);
    expect(draftStore.load('sess-att-only').attachments).toHaveLength(1);
  });

  it('handles corrupt sessionStorage JSON and storage errors cleanly without throwing', () => {
    globalThis.sessionStorage.setItem(DRAFTS_STORAGE_KEY, '{not-valid-json');
    const store = createDraftStore();
    expect(() => store.load('sess-1')).not.toThrow();
    expect(store.load('sess-1')).toEqual({ text: '', attachments: [], nextImageIndex: 1 });

    // Non-object JSON values should also be ignored cleanly.
    globalThis.sessionStorage.setItem(DRAFTS_STORAGE_KEY, JSON.stringify(['unexpected', 123]));
    const store2 = createDraftStore();
    expect(store2.load('sess-1')).toEqual({ text: '', attachments: [], nextImageIndex: 1 });

    // Storage throwing QuotaExceededError on setItem should not crash saveText.
    vi.stubGlobal('sessionStorage', {
      ...makeMemoryStorage(),
      setItem(): void {
        throw new Error('QuotaExceededError');
      },
    });
    const store3 = createDraftStore();
    expect(() => store3.saveText('sess-q', 'still kept in memory')).not.toThrow();
    expect(store3.load('sess-q').text).toBe('still kept in memory');
  });

  it('enforces the 64-session LRU cap and revokes evicted preview URLs', () => {
    const revokeSpy = vi.fn();
    vi.stubGlobal('URL', { ...URL, revokeObjectURL: revokeSpy });

    // Insert MAX_DRAFTS + 5 sessions; attach a preview to the oldest two.
    for (let i = 0; i < MAX_DRAFTS + 5; i++) {
      const sid = `sess-${i}`;
      draftStore.saveText(sid, `Draft #${i}`);
      if (i < 2) {
        draftStore.saveAttachments(
          sid,
          [sampleAttachment({ previewUrl: `blob:evicted-${i}` })],
          2,
        );
      }
    }

    // Touch sess-0? No, sess-0..4 were oldest -> evicted.
    for (let i = 0; i < 5; i++) {
      expect(draftStore.has(`sess-${i}`)).toBe(false);
    }
    for (let i = 5; i < MAX_DRAFTS + 5; i++) {
      expect(draftStore.has(`sess-${i}`)).toBe(true);
    }

    expect(revokeSpy).toHaveBeenCalledWith('blob:evicted-0');
    expect(revokeSpy).toHaveBeenCalledWith('blob:evicted-1');

    // Verify persisted storage also holds at most MAX_DRAFTS entries.
    const raw = globalThis.sessionStorage.getItem(DRAFTS_STORAGE_KEY);
    expect(raw).not.toBeNull();
    const parsed = JSON.parse(raw!) as Record<string, unknown>;
    expect(Object.keys(parsed)).toHaveLength(MAX_DRAFTS);
  });
});
