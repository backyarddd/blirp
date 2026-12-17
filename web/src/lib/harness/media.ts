import { authToken } from '../api/token';

export type MediaKind = 'image' | 'video' | 'audio' | 'pdf' | 'file';

const IMAGE_EXTS = new Set(['png', 'jpg', 'jpeg', 'gif', 'webp', 'avif', 'bmp', 'ico', 'svg']);
const VIDEO_EXTS = new Set(['mp4', 'm4v', 'webm', 'mov', 'ogv']);
const AUDIO_EXTS = new Set(['mp3', 'wav', 'ogg', 'oga', 'm4a']);

export function mediaKindFromPath(path: string): MediaKind {
  const clean = path.split(/[?#]/)[0] ?? path;
  const dot = clean.lastIndexOf('.');
  if (dot === -1) return 'file';
  const ext = clean.slice(dot + 1).toLowerCase();
  if (IMAGE_EXTS.has(ext)) return 'image';
  if (VIDEO_EXTS.has(ext)) return 'video';
  if (AUDIO_EXTS.has(ext)) return 'audio';
  if (ext === 'pdf') return 'pdf';
  return 'file';
}

export function mediaKindFromMime(mime: string, name = ''): MediaKind {
  const m = mime.toLowerCase();
  if (m.startsWith('image/')) return 'image';
  if (m.startsWith('video/')) return 'video';
  if (m.startsWith('audio/')) return 'audio';
  if (m === 'application/pdf') return 'pdf';
  return mediaKindFromPath(name);
}

export function baseName(path: string): string {
  const clean = path.split(/[?#]/)[0] ?? path;
  const parts = clean.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? clean;
}

export function formatFileSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return '';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

export interface ExtractedMedia {
  path: string;
  alt: string;
  kind: MediaKind;
}

const MEDIA_EXT_RE = /\.(?:png|jpe?g|gif|webp|avif|bmp|svg|mp4|m4v|webm|mov|mp3|wav|ogg|m4a)$/i;

/**
 * Extract local image/video/audio paths mentioned in an assistant markdown reply
 * (markdown image tags `![alt](path)`, markdown links `[label](file:///...png)`,
 * or backticked file paths like `` `screenshots/out.png` ``).
 */
export function extractMediaPaths(markdown: string): ExtractedMedia[] {
  const seen = new Set<string>();
  const out: ExtractedMedia[] = [];

  const push = (raw: string, alt = ''): void => {
    let p = raw.trim().replace(/^["'<>]|["'<>]$/g, '');
    if (!p || /^https?:\/\//i.test(p) || /^data:/i.test(p)) return;
    if (p.toLowerCase().startsWith('file:///')) {
      p = decodeURIComponent(p.slice(8));
      // Restore leading `/` on POSIX paths (`file:///tmp/a.png` -> `/tmp/a.png`)
      if (!/^[a-zA-Z]:[\\/]/.test(p) && !p.startsWith('/')) p = `/${p}`;
    } else if (p.toLowerCase().startsWith('file://')) {
      p = decodeURIComponent(p.slice(7));
    }
    p = p.split(/[?#]/)[0] ?? p;
    if (!MEDIA_EXT_RE.test(p)) return;
    const kind = mediaKindFromPath(p);
    if (kind === 'file' || kind === 'pdf') return;
    const key = p.toLowerCase();
    if (seen.has(key)) return;
    seen.add(key);
    out.push({ path: p, alt: alt.trim() || baseName(p), kind });
  };

  // 1. Markdown images and links: ![alt](target) or [label](target)
  const mdLinkRe = /!?\[([^\]]*)\]\(([^)\s]+(?:\s[^)"]*)?)\)/g;
  for (const m of markdown.matchAll(mdLinkRe)) {
    const label = m[1] ?? '';
    const target = (m[2] ?? '').replace(/\s+"[^"]*"$/, '');
    push(target, label);
  }

  // 2. Backticked paths: `path/to/file.png` or `C:\path\clip.mp4`
  const codeRe = /`([^`\r\n]{2,260})`/g;
  for (const m of markdown.matchAll(codeRe)) {
    const candidate = (m[1] ?? '').trim();
    if (!candidate.includes(' ') || /^[a-zA-Z]:[\\/]/.test(candidate)) {
      push(candidate);
    }
  }

  return out;
}

interface MediaCacheEntry {
  url: string;
  etag: string | null;
  /** Canonical on-disk path the daemon served (`X-Blirp-Resolved-Path`), when it sent one. */
  resolvedPath: string | null;
}

/** Decode the percent-encoded `X-Blirp-Resolved-Path` header, or `null` when absent/empty. */
export function parseResolvedPathHeader(res: Response): string | null {
  const raw = res.headers.get('x-blirp-resolved-path')?.trim();
  if (!raw) return null;
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}

const MAX_MEDIA_CACHE_ENTRIES = 80;
const MAX_RETIRED_BLOB_URLS = 60;

const mediaCache = new Map<string, MediaCacheEntry>();
const inFlight = new Map<string, Promise<string | null>>();
const queuedRevalidate = new Map<string, Promise<string | null>>();
const retiredBlobUrls: string[] = [];

function isActiveBlobUrl(url: string): boolean {
  for (const entry of mediaCache.values()) {
    if (entry.url === url) return true;
  }
  return false;
}

function retireBlobUrl(url: string): void {
  if (isActiveBlobUrl(url)) return;
  retiredBlobUrls.push(url);
  while (retiredBlobUrls.length > MAX_RETIRED_BLOB_URLS) {
    const old = retiredBlobUrls.shift();
    if (old && !isActiveBlobUrl(old)) URL.revokeObjectURL(old);
  }
}

/**
 * Clear all cached media entries and revoke active and retired `blob:` URLs (for tests).
 */
export function clearMediaCache(): void {
  const urlsToRevoke = new Set<string>();
  for (const entry of mediaCache.values()) {
    urlsToRevoke.add(entry.url);
  }
  while (retiredBlobUrls.length > 0) {
    const old = retiredBlobUrls.shift();
    if (old) urlsToRevoke.add(old);
  }
  mediaCache.clear();
  inFlight.clear();
  queuedRevalidate.clear();
  for (const url of urlsToRevoke) {
    URL.revokeObjectURL(url);
  }
}

function runFetch(key: string, sessionId: string, filePath: string): Promise<string | null> {
  const task = (async (): Promise<string | null> => {
    const cached = mediaCache.get(key);
    try {
      const token = authToken();
      const headers: Record<string, string> = {};
      if (token) headers.Authorization = `Bearer ${token}`;
      if (cached?.etag) headers['If-None-Match'] = cached.etag;

      const url = `/api/sessions/${encodeURIComponent(sessionId)}/media?path=${encodeURIComponent(filePath)}`;
      const res = await fetch(url, { cache: 'no-cache', headers });

      if (res.status === 304 && cached) {
        cached.resolvedPath = parseResolvedPathHeader(res) ?? cached.resolvedPath;
        mediaCache.delete(key);
        mediaCache.set(key, cached);
        return cached.url;
      }
      if (!res.ok) {
        if (
          res.status === 404 ||
          res.status === 403 ||
          res.status === 410 ||
          res.status === 413
        ) {
          const prev = mediaCache.get(key);
          mediaCache.delete(key);
          if (prev) retireBlobUrl(prev.url);
          return null;
        }
        if (res.status >= 500) {
          return cached?.url ?? null;
        }
        return null;
      }

      const blob = await res.blob();
      const nextUrl = URL.createObjectURL(blob);
      const prev = mediaCache.get(key);
      mediaCache.delete(key);
      mediaCache.set(key, {
        url: nextUrl,
        etag: res.headers.get('etag'),
        resolvedPath: parseResolvedPathHeader(res),
      });
      if (prev && prev.url !== nextUrl) {
        retireBlobUrl(prev.url);
      }
      if (mediaCache.size > MAX_MEDIA_CACHE_ENTRIES) {
        const first = mediaCache.keys().next().value;
        if (first) {
          const evicted = mediaCache.get(first);
          mediaCache.delete(first);
          if (evicted) retireBlobUrl(evicted.url);
        }
      }
      return nextUrl;
    } catch {
      return cached?.url ?? null;
    }
  })();

  const tracked = task.finally(() => {
    if (inFlight.get(key) === tracked) {
      inFlight.delete(key);
    }
  });

  inFlight.set(key, tracked);
  return tracked;
}

/**
 * Fetch a session media file with bearer auth and ETag revalidation (`If-None-Match`).
 * Reuses the existing `blob:` URL on 304 and replaces it on 200.
 * Returns `null` if the file does not exist or cannot be previewed (never cached).
 */
export function fetchSessionMedia(sessionId: string, filePath: string): Promise<string | null> {
  const key = `${sessionId}::${filePath}`;
  const pending = inFlight.get(key);
  if (pending) {
    const queued = queuedRevalidate.get(key);
    if (queued) return queued;
    const followUp = pending
      .then(() => runFetch(key, sessionId, filePath))
      .finally(() => {
        if (queuedRevalidate.get(key) === followUp) {
          queuedRevalidate.delete(key);
        }
      });
    queuedRevalidate.set(key, followUp);
    return followUp;
  }

  return runFetch(key, sessionId, filePath);
}

/** The on-disk path the daemon resolved for a cached media fetch, or `null` if unknown. */
export function getMediaResolvedPath(sessionId: string, filePath: string): string | null {
  return mediaCache.get(`${sessionId}::${filePath}`)?.resolvedPath ?? null;
}

export type UserTextSegment =
  | { kind: 'text'; text: string }
  | { kind: 'image_ref'; index: number; label: string; path: string | null };

const INLINE_IMAGE_TOKEN_RE = /\[Image #(\d+)\]/g;

/**
 * Split user message text into plain text and inline `[Image #N]` reference segments,
 * resolving each 1-based `#N` strictly against image attachments.
 */
export function parseInlineImageTokens(
  text: string,
  attachments: readonly string[],
): UserTextSegment[] {
  if (!text) return [];
  const imageAttachments = attachments.filter((a) => mediaKindFromPath(a) === 'image');
  const out: UserTextSegment[] = [];
  let cursor = 0;

  for (const m of text.matchAll(INLINE_IMAGE_TOKEN_RE)) {
    const start = m.index ?? 0;
    if (start > cursor) {
      out.push({ kind: 'text', text: text.slice(cursor, start) });
    }
    const index = Number(m[1]);
    const path = index >= 1 ? (imageAttachments[index - 1] ?? null) : null;
    out.push({
      kind: 'image_ref',
      index,
      label: m[0],
      path,
    });
    cursor = start + m[0].length;
  }

  if (cursor < text.length) {
    out.push({ kind: 'text', text: text.slice(cursor) });
  }
  return out;
}

/**
 * Insert an inline token (such as `[Image #1]`) at `caret`, padding with single
 * spaces as needed and returning the updated text and next caret offset.
 */
export function insertInlineToken(
  draft: string,
  caret: number,
  token: string,
): { text: string; caret: number } {
  const pos = Math.min(Math.max(0, caret), draft.length);
  const before = draft.slice(0, pos);
  const after = draft.slice(pos);
  const lead = before.length > 0 && !/\s$/.test(before) ? ' ' : '';
  const trail = after.length === 0 || !/^\s/.test(after) ? ' ' : '';
  const prefix = `${before}${lead}${token}${trail}`;
  return { text: `${prefix}${after}`, caret: prefix.length };
}

/**
 * Remove `[Image #N]` tokens from a draft without mangling newlines or leaving
 * duplicate/stray horizontal spaces around the removed token.
 */
export function removeInlineImageToken(draft: string, imageIndex: number): string {
  const escaped = String(imageIndex).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const re = new RegExp(`([ \\t]*)\\[Image #${escaped}\\]([ \\t]*)`, 'g');
  return draft.replace(
    re,
    (match: string, beforeSpace: string, afterSpace: string, offset: number, full: string) => {
      const prevChar = offset > 0 ? full[offset - 1] : '';
      const nextChar = offset + match.length < full.length ? full[offset + match.length] : '';
      if (prevChar === '' || prevChar === '\n' || prevChar === '\r') return '';
      if (nextChar === '' || nextChar === '\n' || nextChar === '\r') return '';
      return beforeSpace.length > 0 || afterSpace.length > 0 ? ' ' : '';
    },
  );
}

/**
 * Remove `[Image #removedIndex]` and decrement every `[Image #k]` with `k > removedIndex`
 * to `[Image #(k - 1)]`.
 */
export function removeAndRenumberImageToken(draft: string, removedIndex: number): string {
  const without = removeInlineImageToken(draft, removedIndex);
  return without.replace(INLINE_IMAGE_TOKEN_RE, (match: string, num: string) => {
    const n = Number(num);
    return n > removedIndex ? `[Image #${n - 1}]` : match;
  });
}

export interface InlineTokenDeleteResult {
  text: string;
  caret: number;
  removedIndex: number;
}

/**
 * If a collapsed caret is adjacent to or inside an `[Image #N]` token, remove the
 * entire token atomically on Backspace (`backward`) or Delete (`forward`).
 * Also handles the single auto-inserted trailing space right after `[Image #N] `
 * on backward delete so backspacing right after pasting an image removes it in one keypress.
 */
export function deleteInlineImageTokenAtCaret(
  draft: string,
  selStart: number,
  selEnd: number,
  direction: 'backward' | 'forward',
): InlineTokenDeleteResult | null {
  if (selStart !== selEnd || !draft) return null;
  const pos = Math.min(Math.max(0, selStart), draft.length);

  let matched: { start: number; end: number; index: number } | null = null;
  for (const m of draft.matchAll(INLINE_IMAGE_TOKEN_RE)) {
    const start = m.index ?? 0;
    const end = start + m[0].length;
    const index = Number(m[1]);

    if (direction === 'backward') {
      // Strictly inside the token, immediately after `]`, or immediately after a single space following `]`.
      const singleTrailingSpace = end < draft.length && draft[end] === ' ' && pos === end + 1;
      if ((pos > start && pos <= end) || singleTrailingSpace) {
        matched = { start, end, index };
        break;
      }
    } else {
      // Strictly inside the token, or immediately before `[`.
      if (pos >= start && pos < end) {
        matched = { start, end, index };
        break;
      }
    }
  }

  if (!matched) return null;

  let cutStart = matched.start;
  let cutEnd = matched.end;
  // Consume the single trailing space if cursor was right after `[Image #N] ` on backward delete,
  // or clean up double horizontal spaces created when removing the token between words.
  if (direction === 'backward' && pos === matched.end + 1 && draft[matched.end] === ' ') {
    cutEnd = matched.end + 1;
  } else if (
    cutStart > 0 &&
    draft[cutStart - 1] === ' ' &&
    cutEnd < draft.length &&
    draft[cutEnd] === ' '
  ) {
    // Keep one space between surrounding words.
    cutEnd += 1;
  } else if (
    (cutStart === 0 || draft[cutStart - 1] === '\n' || draft[cutStart - 1] === '\r') &&
    draft[cutEnd] === ' '
  ) {
    cutEnd += 1;
  }

  const text = draft.slice(0, cutStart) + draft.slice(cutEnd);
  return { text, caret: cutStart, removedIndex: matched.index };
}

export function hasInlineImageToken(draft: string, imageIndex: number): boolean {
  for (const m of draft.matchAll(INLINE_IMAGE_TOKEN_RE)) {
    if (Number(m[1]) === imageIndex) return true;
  }
  return false;
}

export function renumberImageTokensAbove(
  draft: string,
  removedIndex: number,
  caret: number,
): { text: string; caret: number } {
  let delta = 0;
  const text = draft.replace(INLINE_IMAGE_TOKEN_RE, (match: string, num: string, offset: number) => {
    const n = Number(num);
    if (n <= removedIndex) return match;
    const replacement = `[Image #${n - 1}]`;
    const end = offset + match.length;
    if (end <= caret) {
      delta += replacement.length - match.length;
    }
    return replacement;
  });
  const nextCaret = Math.max(0, Math.min(text.length, caret + delta));
  return { text, caret: nextCaret };
}

/**
 * The preview kind for a file the viewer should render as media instead of text, or `null`.
 * An SVG opened at a line (`#L10`) is shown as source in the code editor.
 */
export function isPreviewableMedia(path: string, line: number | null): Exclude<MediaKind, 'file'> | null {
  const kind = mediaKindFromPath(path);
  if (kind === 'file') return null;
  if (line != null && (path.split(/[?#]/)[0] ?? path).toLowerCase().endsWith('.svg')) return null;
  return kind;
}
