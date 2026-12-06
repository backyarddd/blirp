import type { MediaKind } from './media';

export interface ComposerAttachment {
  name: string;
  path: string;
  kind: MediaKind;
  size: number;
  previewUrl: string | null;
  imageIndex?: number;
}

export interface ComposerDraft {
  text: string;
  attachments: ComposerAttachment[];
  nextImageIndex: number;
}

interface StoredDraftEntry {
  text: string;
  attachments: ComposerAttachment[];
  nextImageIndex: number;
  updatedAt: number;
}

interface PersistedAttachmentRecord {
  name: string;
  path: string;
  kind: MediaKind;
  size: number;
  imageIndex?: number;
}

interface PersistedDraftRecord {
  text: string;
  attachments?: PersistedAttachmentRecord[];
  nextImageIndex?: number;
  updatedAt: number;
}

function isMediaKind(v: unknown): v is MediaKind {
  return v === 'image' || v === 'video' || v === 'audio' || v === 'pdf' || v === 'file';
}

function parsePersistedAttachments(raw: unknown): PersistedAttachmentRecord[] {
  if (!Array.isArray(raw)) return [];
  const out: PersistedAttachmentRecord[] = [];
  for (const item of raw) {
    if (typeof item !== 'object' || item === null || Array.isArray(item)) continue;
    const rec = item as {
      name?: unknown;
      path?: unknown;
      kind?: unknown;
      size?: unknown;
      imageIndex?: unknown;
    };
    if (
      typeof rec.name !== 'string' ||
      typeof rec.path !== 'string' ||
      rec.path.length === 0 ||
      !isMediaKind(rec.kind) ||
      typeof rec.size !== 'number' ||
      !Number.isFinite(rec.size) ||
      rec.size < 0
    ) {
      continue;
    }
    const parsed: PersistedAttachmentRecord = {
      name: rec.name,
      path: rec.path,
      kind: rec.kind,
      size: rec.size,
    };
    if (
      typeof rec.imageIndex === 'number' &&
      Number.isInteger(rec.imageIndex) &&
      rec.imageIndex >= 1
    ) {
      parsed.imageIndex = rec.imageIndex;
    }
    out.push(parsed);
  }
  return out;
}

export const DRAFTS_STORAGE_KEY = 'blirp.composer.drafts.v1';
export const MAX_DRAFTS = 64;

function getSessionStorage(): Storage | null {
  try {
    if (typeof globalThis.sessionStorage === 'undefined') return null;
    return globalThis.sessionStorage;
  } catch {
    return null;
  }
}

function revokeAttachmentPreviews(attachments: readonly ComposerAttachment[]): void {
  if (typeof URL === 'undefined' || typeof URL.revokeObjectURL !== 'function') return;
  for (const att of attachments) {
    if (!att.previewUrl) continue;
    try {
      URL.revokeObjectURL(att.previewUrl);
    } catch {
      // Ignore already-revoked or invalid object URLs.
    }
  }
}

function parsePersistedDrafts(raw: string | null): Map<string, PersistedDraftRecord> {
  const result = new Map<string, PersistedDraftRecord>();
  if (!raw) return result;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
      return result;
    }
    const entries: [string, PersistedDraftRecord][] = [];
    for (const [sid, value] of Object.entries(parsed as Record<string, unknown>)) {
      if (!sid || typeof value !== 'object' || value === null || Array.isArray(value)) {
        continue;
      }
      const rec = value as {
        text?: unknown;
        attachments?: unknown;
        nextImageIndex?: unknown;
        updatedAt?: unknown;
      };
      if (typeof rec.text !== 'string') continue;
      const attachments = parsePersistedAttachments(rec.attachments);
      if (rec.text.length === 0 && attachments.length === 0) continue;
      const updatedAt =
        typeof rec.updatedAt === 'number' && Number.isFinite(rec.updatedAt) ? rec.updatedAt : 0;
      const maxImageIndex = attachments.reduce(
        (max, att) => (att.imageIndex !== undefined && att.imageIndex > max ? att.imageIndex : max),
        0,
      );
      const parsedNext =
        typeof rec.nextImageIndex === 'number' &&
        Number.isInteger(rec.nextImageIndex) &&
        rec.nextImageIndex >= 1
          ? rec.nextImageIndex
          : 1;
      const nextImageIndex = Math.max(1, maxImageIndex + 1, parsedNext);
      entries.push([
        sid,
        {
          text: rec.text,
          ...(attachments.length > 0 ? { attachments } : {}),
          nextImageIndex,
          updatedAt,
        },
      ]);
    }
    entries.sort((a, b) => a[1].updatedAt - b[1].updatedAt);
    const trimmed = entries.length > MAX_DRAFTS ? entries.slice(entries.length - MAX_DRAFTS) : entries;
    for (const [sid, rec] of trimmed) {
      result.set(sid, rec);
    }
  } catch {
    // Ignore corrupt JSON cleanly.
  }
  return result;
}

class ComposerDraftStore {
  #entries = new Map<string, StoredDraftEntry>();
  #hydrated = false;
  #lastTimestamp = 0;

  #nextTimestamp(): number {
    const now = Date.now();
    this.#lastTimestamp = now > this.#lastTimestamp ? now : this.#lastTimestamp + 1;
    return this.#lastTimestamp;
  }

  #ensureHydrated(): void {
    if (this.#hydrated) return;
    this.#hydrated = true;
    const storage = getSessionStorage();
    if (!storage) return;
    let raw: string | null = null;
    try {
      raw = storage.getItem(DRAFTS_STORAGE_KEY);
    } catch {
      return;
    }
    const loaded = parsePersistedDrafts(raw);
    for (const [sid, rec] of loaded) {
      if (rec.updatedAt > this.#lastTimestamp) {
        this.#lastTimestamp = rec.updatedAt;
      }
      if (!this.#entries.has(sid)) {
        const restoredAttachments: ComposerAttachment[] = (rec.attachments ?? []).map((att) => ({
          name: att.name,
          path: att.path,
          kind: att.kind,
          size: att.size,
          previewUrl: null,
          ...(att.imageIndex !== undefined ? { imageIndex: att.imageIndex } : {}),
        }));
        const maxImageIndex = restoredAttachments.reduce(
          (max, att) =>
            att.imageIndex !== undefined && att.imageIndex > max ? att.imageIndex : max,
          0,
        );
        this.#entries.set(sid, {
          text: rec.text,
          attachments: restoredAttachments,
          nextImageIndex: Math.max(1, maxImageIndex + 1, rec.nextImageIndex ?? 1),
          updatedAt: rec.updatedAt,
        });
      }
    }
  }

  #enforceCap(): void {
    if (this.#entries.size <= MAX_DRAFTS) return;
    const ordered = [...this.#entries.entries()].sort((a, b) => a[1].updatedAt - b[1].updatedAt);
    const evictCount = ordered.length - MAX_DRAFTS;
    for (let i = 0; i < evictCount; i++) {
      const pair = ordered[i];
      if (!pair) continue;
      const [sid, entry] = pair;
      revokeAttachmentPreviews(entry.attachments);
      this.#entries.delete(sid);
    }
  }

  #persist(): void {
    const storage = getSessionStorage();
    if (!storage) return;
    const persistable = [...this.#entries.entries()]
      .filter(([, entry]) => entry.text.length > 0 || entry.attachments.length > 0)
      .sort((a, b) => a[1].updatedAt - b[1].updatedAt);
    const bounded =
      persistable.length > MAX_DRAFTS
        ? persistable.slice(persistable.length - MAX_DRAFTS)
        : persistable;
    try {
      if (bounded.length === 0) {
        storage.removeItem(DRAFTS_STORAGE_KEY);
        return;
      }
      const payload: Record<string, PersistedDraftRecord> = {};
      for (const [sid, entry] of bounded) {
        const record: PersistedDraftRecord = {
          text: entry.text,
          updatedAt: entry.updatedAt,
        };
        if (entry.attachments.length > 0) {
          record.attachments = entry.attachments.map((att) => ({
            name: att.name,
            path: att.path,
            kind: att.kind,
            size: att.size,
            ...(att.imageIndex !== undefined ? { imageIndex: att.imageIndex } : {}),
          }));
        }
        if (entry.nextImageIndex > 1) {
          record.nextImageIndex = entry.nextImageIndex;
        }
        payload[sid] = record;
      }
      storage.setItem(DRAFTS_STORAGE_KEY, JSON.stringify(payload));
    } catch {
      // Gracefully ignore SecurityError / QuotaExceededError.
    }
  }

  load(sessionId: string): ComposerDraft {
    if (!sessionId) {
      return { text: '', attachments: [], nextImageIndex: 1 };
    }
    this.#ensureHydrated();
    const entry = this.#entries.get(sessionId);
    if (!entry) {
      return { text: '', attachments: [], nextImageIndex: 1 };
    }
    return {
      text: entry.text,
      attachments: [...entry.attachments],
      nextImageIndex: entry.nextImageIndex,
    };
  }

  saveText(sessionId: string, text: string): void {
    if (!sessionId) return;
    this.#ensureHydrated();
    const existing = this.#entries.get(sessionId);
    if (text.length === 0 && (!existing || existing.attachments.length === 0)) {
      if (existing) {
        this.#entries.delete(sessionId);
        this.#persist();
      }
      return;
    }
    this.#entries.set(sessionId, {
      text,
      attachments: existing ? existing.attachments : [],
      nextImageIndex: existing ? existing.nextImageIndex : 1,
      updatedAt: this.#nextTimestamp(),
    });
    this.#enforceCap();
    this.#persist();
  }

  saveAttachments(
    sessionId: string,
    attachments: ComposerAttachment[],
    nextImageIndex: number,
  ): void {
    if (!sessionId) return;
    this.#ensureHydrated();
    const existing = this.#entries.get(sessionId);
    const text = existing ? existing.text : '';
    if (text.length === 0 && attachments.length === 0) {
      if (existing) {
        this.#entries.delete(sessionId);
        this.#persist();
      }
      return;
    }
    this.#entries.set(sessionId, {
      text,
      attachments: [...attachments],
      nextImageIndex: Math.max(1, nextImageIndex),
      updatedAt: this.#nextTimestamp(),
    });
    this.#enforceCap();
    this.#persist();
  }

  clear(sessionId: string, revokePreviews = false): void {
    if (!sessionId) return;
    this.#ensureHydrated();
    const existing = this.#entries.get(sessionId);
    if (!existing) return;
    if (revokePreviews) {
      revokeAttachmentPreviews(existing.attachments);
    }
    this.#entries.delete(sessionId);
    this.#persist();
  }

  has(sessionId: string): boolean {
    if (!sessionId) return false;
    this.#ensureHydrated();
    const existing = this.#entries.get(sessionId);
    return Boolean(existing && (existing.text.length > 0 || existing.attachments.length > 0));
  }

  resetForTests(): void {
    this.#entries.clear();
    this.#hydrated = false;
    this.#lastTimestamp = 0;
    const storage = getSessionStorage();
    if (!storage) return;
    try {
      storage.removeItem(DRAFTS_STORAGE_KEY);
    } catch {
      // Ignore storage errors during test reset.
    }
  }
}

export function createDraftStore(): ComposerDraftStore {
  return new ComposerDraftStore();
}

export const draftStore: ComposerDraftStore = createDraftStore();
