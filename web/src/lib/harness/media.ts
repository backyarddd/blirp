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

const blobCache = new Map<string, Promise<string | null>>();

/**
 * Fetch a session media file with bearer auth and cache its `blob:` URL.
 * Returns `null` if the file does not exist or cannot be previewed.
 */
export function fetchSessionMedia(sessionId: string, filePath: string): Promise<string | null> {
  const key = `${sessionId}::${filePath}`;
  const existing = blobCache.get(key);
  if (existing) return existing;

  const task = (async (): Promise<string | null> => {
    try {
      const token = authToken();
      const url = `/api/sessions/${encodeURIComponent(sessionId)}/media?path=${encodeURIComponent(filePath)}`;
      const res = await fetch(url, {
        headers: token ? { Authorization: `Bearer ${token}` } : {},
      });
      if (!res.ok) return null;
      const blob = await res.blob();
      return URL.createObjectURL(blob);
    } catch {
      return null;
    }
  })();

  blobCache.set(key, task);
  // Keep cache bounded (evict oldest after 80 entries).
  if (blobCache.size > 80) {
    const first = blobCache.keys().next().value;
    if (first) {
      const old = blobCache.get(first);
      blobCache.delete(first);
      void old?.then((u) => {
        if (u) URL.revokeObjectURL(u);
      });
    }
  }
  return task;
}
