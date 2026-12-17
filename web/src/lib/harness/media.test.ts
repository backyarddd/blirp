import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  baseName,
  clearMediaCache,
  deleteInlineImageTokenAtCaret,
  extractMediaPaths,
  fetchSessionMedia,
  formatFileSize,
  getMediaResolvedPath,
  hasInlineImageToken,
  insertInlineToken,
  mediaKindFromMime,
  mediaKindFromPath,
  parseInlineImageTokens,
  removeAndRenumberImageToken,
  removeInlineImageToken,
  renumberImageTokensAbove,
} from './media';

describe('harness media helpers', () => {
  it('classifies images, videos, audio, and pdfs by extension and mime', () => {
    expect(mediaKindFromPath('shot.png')).toBe('image');
    expect(mediaKindFromPath('/tmp/demo.mp4?v=1')).toBe('video');
    expect(mediaKindFromPath('clip.webm')).toBe('video');
    expect(mediaKindFromPath('voice.mp3')).toBe('audio');
    expect(mediaKindFromPath('doc.pdf')).toBe('pdf');
    expect(mediaKindFromPath('src/main.rs')).toBe('file');
    expect(mediaKindFromMime('image/webp')).toBe('image');
    expect(mediaKindFromMime('video/quicktime')).toBe('video');
    expect(mediaKindFromMime('application/octet-stream', 'photo.jpg')).toBe('image');
  });

  it('extracts local media paths from markdown images, links, and inline code', () => {
    const md = [
      'Saved chart at ![Architecture](diagrams/arch.png) and demo `out/recording.mp4`.',
      'Also see [Preview](file:///C:/Users/david/shot.webp) and https://example.com/remote.png.',
      'Duplicate `diagrams/arch.png` and non-media `src/app.ts` are ignored.',
    ].join('\n');
    const found = extractMediaPaths(md);
    expect(found).toEqual([
      { path: 'diagrams/arch.png', alt: 'Architecture', kind: 'image' },
      { path: 'C:/Users/david/shot.webp', alt: 'Preview', kind: 'image' },
      { path: 'out/recording.mp4', alt: 'recording.mp4', kind: 'video' },
    ]);
  });

  it('formats filenames and byte sizes', () => {
    expect(baseName('C:\\Users\\demo\\clip.mp4')).toBe('clip.mp4');
    expect(formatFileSize(512)).toBe('512 B');
    expect(formatFileSize(2048)).toBe('2.0 KB');
    expect(formatFileSize(3 * 1024 * 1024)).toBe('3.0 MB');
  });

  it('parses inline [Image #N] tokens and resolves them against image attachments', () => {
    const attachments = ['notes.txt', 'uploads/first.png', 'uploads/second.webp'];
    expect(parseInlineImageTokens('', attachments)).toEqual([]);
    expect(parseInlineImageTokens('plain text only', attachments)).toEqual([
      { kind: 'text', text: 'plain text only' },
    ]);
    expect(
      parseInlineImageTokens('Compare [Image #1] with [Image #2] and [Image #3].', attachments),
    ).toEqual([
      { kind: 'text', text: 'Compare ' },
      { kind: 'image_ref', index: 1, label: '[Image #1]', path: 'uploads/first.png' },
      { kind: 'text', text: ' with ' },
      { kind: 'image_ref', index: 2, label: '[Image #2]', path: 'uploads/second.webp' },
      { kind: 'text', text: ' and ' },
      { kind: 'image_ref', index: 3, label: '[Image #3]', path: null },
      { kind: 'text', text: '.' },
    ]);
    expect(parseInlineImageTokens('[Image #4]', ['uploads/only.png'])).toEqual([
      { kind: 'image_ref', index: 4, label: '[Image #4]', path: null },
    ]);
    // Out-of-range [Image #2] with 1 image + 1 PDF must never fall back to the PDF or duplicate image 1.
    expect(
      parseInlineImageTokens('[Image #1] and [Image #2]', ['uploads/only.png', 'docs/spec.pdf']),
    ).toEqual([
      { kind: 'image_ref', index: 1, label: '[Image #1]', path: 'uploads/only.png' },
      { kind: 'text', text: ' and ' },
      { kind: 'image_ref', index: 2, label: '[Image #2]', path: null },
    ]);
    expect(
      parseInlineImageTokens('[Image #1] and [Image #2]', ['docs/spec.pdf', 'uploads/only.png']),
    ).toEqual([
      { kind: 'image_ref', index: 1, label: '[Image #1]', path: 'uploads/only.png' },
      { kind: 'text', text: ' and ' },
      { kind: 'image_ref', index: 2, label: '[Image #2]', path: null },
    ]);
  });

  it('inserts inline tokens at clamped caret positions with clean spacing', () => {
    expect(insertInlineToken('', 0, '[Image #1]')).toEqual({
      text: '[Image #1] ',
      caret: 11,
    });
    expect(insertInlineToken('Look at', 7, '[Image #1]')).toEqual({
      text: 'Look at [Image #1] ',
      caret: 19,
    });
    expect(insertInlineToken('Look at this', 7, '[Image #1]')).toEqual({
      text: 'Look at [Image #1] this',
      caret: 18,
    });
    expect(insertInlineToken('Look at this', 8, '[Image #1]')).toEqual({
      text: 'Look at [Image #1] this',
      caret: 19,
    });
    expect(insertInlineToken('end', 999, '[Image #2]')).toEqual({
      text: 'end [Image #2] ',
      caret: 15,
    });
    expect(insertInlineToken('start', -5, '[Image #1]')).toEqual({
      text: '[Image #1] start',
      caret: 11,
    });
  });

  it('removes a specific [Image #N] token while keeping other tokens and newlines intact', () => {
    expect(removeInlineImageToken('[Image #1] ', 1)).toBe('');
    expect(removeInlineImageToken('Look at [Image #1] ', 1)).toBe('Look at');
    expect(removeInlineImageToken('[Image #1] hello', 1)).toBe('hello');
    expect(removeInlineImageToken('Compare [Image #1] and [Image #2] ', 1)).toBe(
      'Compare and [Image #2] ',
    );
    expect(removeInlineImageToken('Compare [Image #1] [Image #2]', 1)).toBe('Compare [Image #2]');
    expect(removeInlineImageToken('Compare [Image #1] [Image #2]', 2)).toBe('Compare [Image #1]');
    expect(removeInlineImageToken('Line 1\n[Image #1] \nLine 2', 1)).toBe('Line 1\n\nLine 2');
    expect(removeInlineImageToken('Check [Image #10] and [Image #1]', 1)).toBe('Check [Image #10] and');
  });

  it('removes a deleted [Image #N] token and renumbers higher image tokens sequentially', () => {
    expect(
      removeAndRenumberImageToken('Compare [Image #1] and [Image #2] with [Image #3]', 1),
    ).toBe('Compare and [Image #1] with [Image #2]');
    expect(
      removeAndRenumberImageToken('Compare [Image #1] and [Image #2] with [Image #3]', 2),
    ).toBe('Compare [Image #1] and with [Image #2]');
    expect(
      removeAndRenumberImageToken('Compare [Image #1] and [Image #2] with [Image #3]', 3),
    ).toBe('Compare [Image #1] and [Image #2] with');
  });

  it('atomically deletes inline [Image #N] tokens at the caret on Backspace and Delete', () => {
    // Backspace immediately after [Image #1]
    expect(deleteInlineImageTokenAtCaret('Check [Image #1]', 16, 16, 'backward')).toEqual({
      text: 'Check ',
      caret: 6,
      removedIndex: 1,
    });
    // Backspace immediately after auto-inserted trailing space
    expect(deleteInlineImageTokenAtCaret('[Image #1] ', 11, 11, 'backward')).toEqual({
      text: '',
      caret: 0,
      removedIndex: 1,
    });
    // Backspace right after "Look at [Image #1] "
    expect(deleteInlineImageTokenAtCaret('Look at [Image #1] ', 19, 19, 'backward')).toEqual({
      text: 'Look at ',
      caret: 8,
      removedIndex: 1,
    });
    // Backspace after TWO spaces returns null so native backspace removes only the extra space
    expect(deleteInlineImageTokenAtCaret('[Image #1]  ', 12, 12, 'backward')).toBeNull();
    // Backspace inside [Image #1]
    expect(deleteInlineImageTokenAtCaret('a [Image #1] b', 6, 6, 'backward')).toEqual({
      text: 'a b',
      caret: 2,
      removedIndex: 1,
    });
    // Backspace immediately after [Image #1] at line start consumes its trailing space
    expect(deleteInlineImageTokenAtCaret('[Image #1] hello', 10, 10, 'backward')).toEqual({
      text: 'hello',
      caret: 0,
      removedIndex: 1,
    });
    expect(deleteInlineImageTokenAtCaret('line1\n[Image #1] hello', 16, 16, 'backward')).toEqual({
      text: 'line1\nhello',
      caret: 6,
      removedIndex: 1,
    });
    // Forward Delete immediately before [Image #1]
    expect(deleteInlineImageTokenAtCaret('[Image #1] hello', 0, 0, 'forward')).toEqual({
      text: 'hello',
      caret: 0,
      removedIndex: 1,
    });
    // Forward Delete between words
    expect(deleteInlineImageTokenAtCaret('a [Image #1] b', 2, 2, 'forward')).toEqual({
      text: 'a b',
      caret: 2,
      removedIndex: 1,
    });
    // Non-collapsed selection returns null
    expect(deleteInlineImageTokenAtCaret('[Image #1] ', 5, 11, 'backward')).toBeNull();
    // Plain text returns null
    expect(deleteInlineImageTokenAtCaret('plain text', 10, 10, 'backward')).toBeNull();
    // Preserves surrounding newlines
    expect(deleteInlineImageTokenAtCaret('line1\n[Image #1]\nline2', 16, 16, 'backward')).toEqual({
      text: 'line1\n\nline2',
      caret: 6,
      removedIndex: 1,
    });
    expect(deleteInlineImageTokenAtCaret('line1\n[Image #1]\nline2', 6, 6, 'forward')).toEqual({
      text: 'line1\n\nline2',
      caret: 6,
      removedIndex: 1,
    });
  });

  it('checks exact inline image token presence without prefix collisions', () => {
    expect(hasInlineImageToken('See [Image #10] here', 1)).toBe(false);
    expect(hasInlineImageToken('See [Image #10] here', 10)).toBe(true);
    expect(hasInlineImageToken('See [Image #1] and [Image #10]', 1)).toBe(true);
    expect(hasInlineImageToken('plain text', 1)).toBe(false);
  });

  it('renumbers image tokens above removedIndex and adjusts caret accurately', () => {
    expect(renumberImageTokensAbove('Compare [Image #2] with [Image #10]', 1, 0)).toEqual({
      text: 'Compare [Image #1] with [Image #9]',
      caret: 0,
    });
    // Caret after [Image #10] (length shrinks by 1 when #10 becomes #9)
    const draft = '[Image #10] tail';
    expect(renumberImageTokensAbove(draft, 1, draft.length)).toEqual({
      text: '[Image #9] tail',
      caret: draft.length - 1,
    });
    // Caret after [Image #2] (same length when #2 becomes #1)
    expect(renumberImageTokensAbove('[Image #2] and [Image #10]', 1, 10)).toEqual({
      text: '[Image #1] and [Image #9]',
      caret: 10,
    });
  });
});

describe('fetchSessionMedia ETag revalidation', () => {
  afterEach(() => {
    clearMediaCache();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it('revalidates via ETag, reuses blob URL on 304, replaces on 200, and never caches 404', async () => {
    let urlCounter = 0;
    const createObjectURL = vi.spyOn(URL, 'createObjectURL').mockImplementation(() => {
      urlCounter += 1;
      return `blob:url-${urlCounter}`;
    });
    const revokeObjectURL = vi.spyOn(URL, 'revokeObjectURL').mockImplementation(() => {});

    const fetchMock = vi.fn<typeof fetch>();
    vi.stubGlobal('fetch', fetchMock);

    // 1. First fetch: cache: 'no-cache', no If-None-Match -> 200 with "etag-1" -> blob:url-1
    fetchMock.mockResolvedValueOnce(
      new Response(new Uint8Array([1, 2, 3]), {
        status: 200,
        headers: { etag: '"etag-1"', 'content-type': 'image/png' },
      }),
    );

    const first = await fetchSessionMedia('sess-1', 'out/chart.png');
    expect(first).toBe('blob:url-1');
    expect(createObjectURL).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenNthCalledWith(
      1,
      '/api/sessions/sess-1/media?path=out%2Fchart.png',
      {
        cache: 'no-cache',
        headers: {},
      },
    );

    // 2. Second fetch: sends If-None-Match: "etag-1" -> 304 -> reuses blob:url-1 without creating new blob
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 304 }));

    const second = await fetchSessionMedia('sess-1', 'out/chart.png');
    expect(second).toBe('blob:url-1');
    expect(createObjectURL).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      '/api/sessions/sess-1/media?path=out%2Fchart.png',
      {
        cache: 'no-cache',
        headers: { 'If-None-Match': '"etag-1"' },
      },
    );

    // 3. Third fetch: sends If-None-Match: "etag-1" -> 200 with new bytes & "etag-2" -> blob:url-2
    fetchMock.mockResolvedValueOnce(
      new Response(new Uint8Array([4, 5, 6, 7]), {
        status: 200,
        headers: { etag: '"etag-2"', 'content-type': 'image/png' },
      }),
    );

    const third = await fetchSessionMedia('sess-1', 'out/chart.png');
    expect(third).toBe('blob:url-2');
    expect(createObjectURL).toHaveBeenCalledTimes(2);
    expect(fetchMock).toHaveBeenNthCalledWith(
      3,
      '/api/sessions/sess-1/media?path=out%2Fchart.png',
      {
        cache: 'no-cache',
        headers: { 'If-None-Match': '"etag-1"' },
      },
    );

    // Confirm updated ETag ("etag-2") is sent on subsequent request
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 304 }));
    const fourth = await fetchSessionMedia('sess-1', 'out/chart.png');
    expect(fourth).toBe('blob:url-2');
    expect(fetchMock).toHaveBeenNthCalledWith(
      4,
      '/api/sessions/sess-1/media?path=out%2Fchart.png',
      {
        cache: 'no-cache',
        headers: { 'If-None-Match': '"etag-2"' },
      },
    );

    // 4. 404 response returns null and is NOT cached; subsequent 200 returns valid blob URL
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 404 }));
    const missing = await fetchSessionMedia('sess-1', 'out/later.png');
    expect(missing).toBeNull();

    fetchMock.mockResolvedValueOnce(
      new Response(new Uint8Array([9, 9]), {
        status: 200,
        headers: { etag: '"etag-later"', 'content-type': 'image/png' },
      }),
    );
    const appeared = await fetchSessionMedia('sess-1', 'out/later.png');
    expect(appeared).toBe('blob:url-3');
    expect(createObjectURL).toHaveBeenCalledTimes(3);

    // Deleting a previously cached file (404) evicts it from cache
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 404 }));
    const deleted = await fetchSessionMedia('sess-1', 'out/chart.png');
    expect(deleted).toBeNull();

    clearMediaCache();
    expect(revokeObjectURL).toHaveBeenCalledTimes(3);
  });

  it('never revokes an active cached image URL when another image is replaced >120 times or cache churns', async () => {
    let urlCounter = 0;
    const revoked = new Set<string>();
    vi.spyOn(URL, 'createObjectURL').mockImplementation(() => {
      urlCounter += 1;
      return `blob:url-${urlCounter}`;
    });
    vi.spyOn(URL, 'revokeObjectURL').mockImplementation((u) => {
      revoked.add(u);
    });

    const fetchMock = vi.fn<typeof fetch>();
    vi.stubGlobal('fetch', fetchMock);

    // 1. Cache pinned image
    fetchMock.mockResolvedValueOnce(
      new Response(new Uint8Array([1]), {
        status: 200,
        headers: { etag: '"etag-pinned"', 'content-type': 'image/png' },
      }),
    );
    const pinnedUrl = await fetchSessionMedia('sess-1', 'out/pinned.png');
    expect(pinnedUrl).toBe('blob:url-1');

    // 2. Replace another image >120 times to force retired blob URL eviction
    for (let i = 0; i < 130; i += 1) {
      fetchMock.mockResolvedValueOnce(
        new Response(new Uint8Array([i & 0xff]), {
          status: 200,
          headers: { etag: `"etag-churn-${i}"`, 'content-type': 'image/png' },
        }),
      );
      await fetchSessionMedia('sess-1', 'out/churn.png');
    }

    expect(revoked.size).toBeGreaterThan(0);
    expect(revoked.has(pinnedUrl!)).toBe(false);

    // 3. Fill mediaCache across 100 distinct keys while refreshing pinned via 304 midway (LRU)
    for (let i = 0; i < 50; i += 1) {
      fetchMock.mockResolvedValueOnce(
        new Response(new Uint8Array([2]), {
          status: 200,
          headers: { etag: `"etag-a-${i}"`, 'content-type': 'image/png' },
        }),
      );
      await fetchSessionMedia('sess-1', `out/a-${i}.png`);
    }

    fetchMock.mockResolvedValueOnce(new Response(null, { status: 304 }));
    const midCheck = await fetchSessionMedia('sess-1', 'out/pinned.png');
    expect(midCheck).toBe(pinnedUrl);
    expect(revoked.has(pinnedUrl!)).toBe(false);

    for (let i = 0; i < 50; i += 1) {
      fetchMock.mockResolvedValueOnce(
        new Response(new Uint8Array([3]), {
          status: 200,
          headers: { etag: `"etag-b-${i}"`, 'content-type': 'image/png' },
        }),
      );
      await fetchSessionMedia('sess-1', `out/b-${i}.png`);
    }

    fetchMock.mockResolvedValueOnce(new Response(null, { status: 304 }));
    const finalCheck = await fetchSessionMedia('sess-1', 'out/pinned.png');
    expect(finalCheck).toBe(pinnedUrl);
    expect(revoked.has(pinnedUrl!)).toBe(false);
    expect(fetchMock).toHaveBeenLastCalledWith(
      '/api/sessions/sess-1/media?path=out%2Fpinned.png',
      {
        cache: 'no-cache',
        headers: { 'If-None-Match': '"etag-pinned"' },
      },
    );
  });

  it('preserves and returns cached URL on transient 503 or network errors, while 404 clears it', async () => {
    let urlCounter = 0;
    vi.spyOn(URL, 'createObjectURL').mockImplementation(() => {
      urlCounter += 1;
      return `blob:url-${urlCounter}`;
    });
    const revokeObjectURL = vi.spyOn(URL, 'revokeObjectURL').mockImplementation(() => {});

    const fetchMock = vi.fn<typeof fetch>();
    vi.stubGlobal('fetch', fetchMock);

    // Uncached 503 and network failure return null
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 503 }));
    expect(await fetchSessionMedia('sess-1', 'out/empty.png')).toBeNull();
    fetchMock.mockRejectedValueOnce(new Error('offline'));
    expect(await fetchSessionMedia('sess-1', 'out/empty.png')).toBeNull();

    // Populate cache
    fetchMock.mockResolvedValueOnce(
      new Response(new Uint8Array([1, 2]), {
        status: 200,
        headers: { etag: '"etag-1"', 'content-type': 'image/png' },
      }),
    );
    const cachedUrl = await fetchSessionMedia('sess-1', 'out/chart.png');
    expect(cachedUrl).toBe('blob:url-1');

    // Transient 503 keeps cached URL intact
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 503 }));
    expect(await fetchSessionMedia('sess-1', 'out/chart.png')).toBe('blob:url-1');

    // Transient network rejection keeps cached URL intact
    fetchMock.mockRejectedValueOnce(new Error('network blip'));
    expect(await fetchSessionMedia('sess-1', 'out/chart.png')).toBe('blob:url-1');
    expect(revokeObjectURL).not.toHaveBeenCalled();

    // Next request still sends the preserved ETag, and 404 clears the cache and returns null
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 404 }));
    expect(await fetchSessionMedia('sess-1', 'out/chart.png')).toBeNull();
    expect(fetchMock).toHaveBeenLastCalledWith(
      '/api/sessions/sess-1/media?path=out%2Fchart.png',
      {
        cache: 'no-cache',
        headers: { 'If-None-Match': '"etag-1"' },
      },
    );

    // Subsequent fetch after 404 does NOT send stale If-None-Match
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 503 }));
    expect(await fetchSessionMedia('sess-1', 'out/chart.png')).toBeNull();
    expect(fetchMock).toHaveBeenLastCalledWith(
      '/api/sessions/sess-1/media?path=out%2Fchart.png',
      {
        cache: 'no-cache',
        headers: {},
      },
    );
  });

  it('queues one follow-up revalidation when called mid-flight and resolves second caller with v2 URL', async () => {
    let urlCounter = 0;
    vi.spyOn(URL, 'createObjectURL').mockImplementation(() => {
      urlCounter += 1;
      return `blob:url-${urlCounter}`;
    });
    vi.spyOn(URL, 'revokeObjectURL').mockImplementation(() => {});

    let resolveFirst!: (res: Response) => void;
    const firstResponse = new Promise<Response>((resolve) => {
      resolveFirst = resolve;
    });

    const fetchMock = vi.fn<typeof fetch>();
    fetchMock.mockReturnValueOnce(firstResponse);
    fetchMock.mockResolvedValueOnce(
      new Response(new Uint8Array([2, 2]), {
        status: 200,
        headers: { etag: '"etag-v2"', 'content-type': 'image/png' },
      }),
    );
    vi.stubGlobal('fetch', fetchMock);

    // Start first request
    const p1 = fetchSessionMedia('sess-1', 'out/live.png');
    // Two concurrent callers arrive while first request is still in flight
    const p2 = fetchSessionMedia('sess-1', 'out/live.png');
    const p3 = fetchSessionMedia('sess-1', 'out/live.png');

    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Settle first request with v1
    resolveFirst(
      new Response(new Uint8Array([1, 1]), {
        status: 200,
        headers: { etag: '"etag-v1"', 'content-type': 'image/png' },
      }),
    );

    const [r1, r2, r3] = await Promise.all([p1, p2, p3]);
    expect(r1).toBe('blob:url-1');
    expect(r2).toBe('blob:url-2');
    expect(r3).toBe('blob:url-2');
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(fetchMock).toHaveBeenNthCalledWith(
      2,
      '/api/sessions/sess-1/media?path=out%2Flive.png',
      {
        cache: 'no-cache',
        headers: { 'If-None-Match': '"etag-v1"' },
      },
    );
  });

  it('tracks the daemon-resolved path from X-Blirp-Resolved-Path across 200 and 304', async () => {
    let n = 0;
    vi.spyOn(URL, 'createObjectURL').mockImplementation(() => `blob:url-${++n}`);
    vi.spyOn(URL, 'revokeObjectURL').mockImplementation(() => {});
    const fetchMock = vi.fn<typeof fetch>();
    vi.stubGlobal('fetch', fetchMock);

    expect(getMediaResolvedPath('sess-1', 'shot.png')).toBeNull();

    // 200 with a percent-encoded path (non-ASCII + space) is decoded and stored.
    const uploads = 'C:\\Users\\me\\.blirp\\sessions\\s1\\uploads\\été shot.png';
    fetchMock.mockResolvedValueOnce(
      new Response(new Uint8Array([1]), {
        status: 200,
        headers: { etag: '"e1"', 'x-blirp-resolved-path': encodeURIComponent(uploads) },
      }),
    );
    await fetchSessionMedia('sess-1', 'shot.png');
    expect(getMediaResolvedPath('sess-1', 'shot.png')).toBe(uploads);
    expect(getMediaResolvedPath('sess-2', 'shot.png')).toBeNull();

    // 304 without the header keeps the previous resolved path.
    fetchMock.mockResolvedValueOnce(new Response(null, { status: 304 }));
    await fetchSessionMedia('sess-1', 'shot.png');
    expect(getMediaResolvedPath('sess-1', 'shot.png')).toBe(uploads);

    // 304 with the header updates it.
    fetchMock.mockResolvedValueOnce(
      new Response(null, { status: 304, headers: { 'x-blirp-resolved-path': ' %2Fhome%2Fme%2Fproj%2Fshot.png ' } }),
    );
    await fetchSessionMedia('sess-1', 'shot.png');
    expect(getMediaResolvedPath('sess-1', 'shot.png')).toBe('/home/me/proj/shot.png');

    // 200 without the header (older daemon / remote portal) clears it.
    fetchMock.mockResolvedValueOnce(new Response(new Uint8Array([2]), { status: 200, headers: { etag: '"e2"' } }));
    await fetchSessionMedia('sess-1', 'shot.png');
    expect(getMediaResolvedPath('sess-1', 'shot.png')).toBeNull();

    // Malformed percent-encoding falls back to the raw value.
    fetchMock.mockResolvedValueOnce(
      new Response(new Uint8Array([3]), { status: 200, headers: { 'x-blirp-resolved-path': '/tmp/100%.png' } }),
    );
    await fetchSessionMedia('sess-1', 'shot.png');
    expect(getMediaResolvedPath('sess-1', 'shot.png')).toBe('/tmp/100%.png');
  });
});
