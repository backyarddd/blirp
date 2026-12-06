import { api, errorMessage } from '../api/client';
import type { ProviderQuota, QuotaWindow, UsageSummary } from '../api/types.gen';

const ENSURE_TTL_MS = 45_000;
const REFRESH_TTL_MS = 15_000;
const POLL_INTERVAL_MS = 60_000;

export function clampQuotaPct(pct: number): number {
  if (!Number.isFinite(pct)) return 0;
  return Math.min(100, Math.max(0, pct));
}

export function quotaMaxPct(q: ProviderQuota, modelId?: string | null): number {
  let max = 0;
  for (const w of selectQuotaWindows(q, modelId)) {
    const pct = clampQuotaPct(w.used_percent);
    if (pct > max) max = pct;
  }
  return max;
}

export function quotaTone(status: string, maxPct: number): 'ok' | 'warn' | 'crit' {
  const s = status.toLowerCase();
  if (s === 'rejected' || s === 'limited' || maxPct >= 95) return 'crit';
  if (s.includes('warn') || maxPct >= 80) return 'warn';
  return 'ok';
}

export function formatQuotaReset(resetsAt: number | null, nowMs: number = Date.now()): string {
  if (resetsAt === null || !Number.isFinite(resetsAt)) return '';
  const diffMs = resetsAt - nowMs;
  if (diffMs <= 0) return 'resetting';
  const totalMins = Math.max(1, Math.ceil(diffMs / 60_000));
  const days = Math.floor(totalMins / 1440);
  const hours = Math.floor((totalMins % 1440) / 60);
  const mins = totalMins % 60;
  if (days > 0) return `resets in ${days}d ${hours}h`;
  if (hours > 0) return `resets in ${hours}h ${mins}m`;
  return `resets in ${mins}m`;
}

function shortenWindowLabel(label: string): string {
  const dotIdx = label.lastIndexOf('·');
  const base = (dotIdx >= 0 ? label.slice(dotIdx + 1) : label).trim();
  const lower = base.toLowerCase();
  if (lower === '5-hour' || lower === '5 hour') return '5h';
  if (lower === '7-day' || lower === '7 day') return '7d';
  const hourMatch = /^(\d+)[\s-]?hours?$/i.exec(base);
  if (hourMatch) return `${hourMatch[1]}h`;
  const dayMatch = /^(\d+)[\s-]?days?$/i.exec(base);
  if (dayMatch) return `${dayMatch[1]}d`;
  return base;
}

export function selectQuotaWindows(
  q: ProviderQuota,
  modelId?: string | null,
): readonly QuotaWindow[] {
  const all = q.windows ?? [];
  if (q.provider_id === 'antigravity' && modelId) {
    const lowerModel = modelId.toLowerCase();
    const wantsClaudeGpt = lowerModel.includes('claude') || lowerModel.includes('gpt');
    const filtered = all.filter((w) => {
      const lowerLabel = w.label.toLowerCase();
      return wantsClaudeGpt
        ? lowerLabel.startsWith('claude/gpt')
        : lowerLabel.startsWith('gemini');
    });
    if (filtered.length > 0) return filtered;
  }
  return all;
}

export function formatCompactQuotaLabel(q: ProviderQuota, modelId?: string | null): string {
  if (q.windows.length > 0) {
    const windows = selectQuotaWindows(q, modelId).slice(0, 2);
    return windows
      .map((w) => {
        const short = shortenWindowLabel(w.label);
        const pct = Math.round(clampQuotaPct(w.used_percent));
        return short ? `${short} ${pct}%` : `${pct}%`;
      })
      .join(' · ');
  }
  if (q.balance_usd !== null) {
    return `$${q.balance_usd.toFixed(2)} left`;
  }
  const s = q.status.toLowerCase();
  if (q.detail) {
    if (s === 'allowed' && q.detail.toLowerCase().startsWith('overage:')) {
      return 'Within limits';
    }
    return q.detail;
  }
  return q.status;
}

function mergeQuotas(
  base: readonly ProviderQuota[],
  incoming: readonly ProviderQuota[],
): ProviderQuota[] {
  const byProvider = new Map<string, ProviderQuota>();
  for (const q of base) {
    byProvider.set(q.provider_id, q);
  }
  for (const q of incoming) {
    const existing = byProvider.get(q.provider_id);
    if (!existing || q.observed_at >= existing.observed_at) {
      byProvider.set(q.provider_id, q);
    }
  }
  return [...byProvider.values()].sort((a, b) => a.provider_id.localeCompare(b.provider_id));
}

function normalizeProviderId(providerId: string | null | undefined): string | null {
  if (!providerId) return null;
  const raw = providerId.trim().toLowerCase();
  if (!raw) return null;
  if (raw === 'claude') return 'claude_code';
  if (raw === 'agy') return 'antigravity';
  return raw;
}

export class UsageStore {
  summary: UsageSummary | null = $state.raw(null);
  quotas: ProviderQuota[] = $state.raw([]);
  loading = $state(false);
  error: string | null = $state(null);

  #inflight: Promise<void> | null = null;
  #lastFetchedAt = 0;
  #hasSummary = false;
  #subscribers = 0;
  #pollTimer: ReturnType<typeof setInterval> | null = null;

  async ensureLoaded(): Promise<void> {
    if (this.#hasSummary && Date.now() - this.#lastFetchedAt < ENSURE_TTL_MS) {
      return;
    }
    return this.refresh(false);
  }

  async refresh(force = true): Promise<void> {
    if (!force && this.#lastFetchedAt > 0 && Date.now() - this.#lastFetchedAt < REFRESH_TTL_MS) {
      return;
    }
    if (this.#inflight) return this.#inflight;
    this.loading = true;
    this.error = null;
    const task = (async () => {
      try {
        const fetched = await api.usage(force);
        const merged = mergeQuotas(this.quotas, fetched.quotas);
        this.quotas = merged;
        this.summary = { ...fetched, quotas: merged };
        this.#hasSummary = true;
        this.#lastFetchedAt = Date.now();
      } catch (e) {
        this.error = errorMessage(e);
      } finally {
        this.loading = false;
        this.#inflight = null;
      }
    })();
    this.#inflight = task;
    return task;
  }

  recordQuota(q: ProviderQuota): void {
    const existing = this.quotas.find((item) => item.provider_id === q.provider_id);
    if (existing && q.observed_at < existing.observed_at) {
      return;
    }
    const next = mergeQuotas(this.quotas, [q]);
    this.quotas = next;
    if (this.summary !== null) {
      this.summary = {
        ...this.summary,
        quotas: mergeQuotas(this.summary.quotas, [q]),
      };
    }
  }

  quotaForProvider(providerId: string | null | undefined): ProviderQuota | null {
    const normalized = normalizeProviderId(providerId);
    if (!normalized) return null;
    return this.quotas.find((q) => q.provider_id === normalized) ?? null;
  }

  startPolling(): void {
    if (this.#pollTimer !== null) return;
    this.#pollTimer = setInterval(() => {
      void this.refresh(false);
    }, POLL_INTERVAL_MS);
  }

  subscribe(): () => void {
    this.#subscribers += 1;
    this.startPolling();
    queueMicrotask(() => {
      if (this.#subscribers > 0) void this.ensureLoaded();
    });
    let active = true;
    return () => {
      if (!active) return;
      active = false;
      this.#subscribers = Math.max(0, this.#subscribers - 1);
      if (this.#subscribers === 0 && this.#pollTimer !== null) {
        clearInterval(this.#pollTimer);
        this.#pollTimer = null;
      }
    };
  }
}

export const usageStore = new UsageStore();
