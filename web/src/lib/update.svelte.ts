// Release status shown in the top bar, the update banner and Settings > About, and the
// "Update now" flow: the daemon starts `blirp update`, which stops it, replaces blirp and
// starts it again; this page waits for that and reloads.
import { ApiError, api, errorMessage } from './api/client';
import { app } from './app.svelte';
import { dialogs } from './dialogs.svelte';
import type { UpdateStatus } from './api/types.gen';
import {
  DESKTOP_RESTART_PATH,
  bannerVersion,
  clearPending,
  desktopVersion,
  loadPending,
  localBannerSha,
  readDismissed,
  readLocalDismissed,
  savePending,
  restartStep,
  staleNotice,
  writeDismissed,
  writeLocalDismissed,
  type Probe,
} from './update';

/** The daemon's cache decides when GitHub is actually asked (at most daily). */
const POLL_MS = 3 * 60 * 60 * 1000;
const RESTART_POLL_MS = 2000;
/** Downloads on a slow connection plus a restart; after this the page says what to do. */
const RESTART_TIMEOUT_MS = 10 * 60 * 1000;
/** After the reload the updater may still be writing its log entry (it restarts the daemon first). */
const AFTER_RELOAD_MS = 2 * 60 * 1000;
/** This window's own session: survives the reload that follows an update. */
const windowStorage = (): Storage => sessionStorage;

export type UpdatePhase = 'idle' | 'updating' | 'failed' | 'stuck';

class UpdateState {
  status: UpdateStatus | null = $state.raw(null);
  /** The daemon could not be asked (not: GitHub could not; that is `status.error`). */
  loadError: string | null = $state(null);
  checking = $state(false);
  /** "Update now" was clicked and the daemon has not answered yet. */
  starting = $state(false);
  phase: UpdatePhase = $state('idle');
  /** Why the last "Update now" failed (from the updater's log). */
  failure: string | null = $state(null);
  /** The release being installed. */
  target: string | null = $state(null);
  #dismissed: string | null = $state(readDismissed());
  #localDismissed: string | null = $state(readLocalDismissed());
  banner: string | null = $derived(bannerVersion(this.status, this.#dismissed));
  localBanner: string | null = $derived(localBannerSha(this.status, this.#localDismissed));
  /**
   * The daemon was updated past what shows it: relaunch the desktop app, or reload this page.
   * Recomputed when health changes (sessionStorage is read then, after main.ts filled it).
   */
  stale: 'restart' | 'reload' | null = $derived(
    staleNotice(app.health?.version, __APP_VERSION__, desktopVersion(() => sessionStorage)),
  );
  /** Hidden for this page only; it comes back after a reload while still stale. */
  staleDismissed = $state(false);
  #timer: ReturnType<typeof setInterval> | undefined;

  /** Polls while the app shell is shown; returns the stop function. */
  start(): () => void {
    const pending = loadPending(windowStorage);
    if (pending && this.phase === 'idle') void this.#afterReload(pending.before);
    else void this.refresh();
    clearInterval(this.#timer);
    this.#timer = setInterval(() => void this.refresh(), POLL_MS);
    return () => clearInterval(this.#timer);
  }

  async refresh(): Promise<void> {
    try {
      this.status = await api.update();
      this.loadError = null;
    } catch (e) {
      this.loadError = errorMessage(e);
    }
  }

  /** "Check now" (admin): the daemon asks GitHub unless it did in the last minute. */
  async check(): Promise<void> {
    this.checking = true;
    try {
      this.status = await api.updateCheck();
      this.loadError = null;
    } catch (e) {
      this.loadError = errorMessage(e);
    } finally {
      this.checking = false;
    }
  }

  /** "Restart app": the desktop shell relaunches itself on this navigation (and cancels it). */
  restartApp(): void {
    location.assign(DESKTOP_RESTART_PATH);
  }

  dismiss(): void {
    const v = this.status?.latest;
    if (!v) return;
    this.#dismissed = v;
    writeDismissed(v);
  }

  dismissLocal(): void {
    const sha = this.status?.local_build?.sha256;
    if (!sha) return;
    this.#localDismissed = sha;
    writeLocalDismissed(sha);
  }

  async setLocalPath(path: string | null): Promise<boolean> {
    try {
      this.status = await api.updateSetLocalPath({ path });
      this.loadError = null;
      return true;
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not save local build path: ${errorMessage(e)}`);
      return false;
    }
  }

  /** "Update now" (local clients of a script install), after a confirmation. */
  async updateNow(): Promise<void> {
    const version = this.status?.latest;
    if (!version || this.starting || this.phase === 'updating') return;
    const ok = await dialogs.confirm({
      title: `Update blirp to ${version}?`,
      body: 'The daemon restarts, so running sessions end (you can resume them).',
      confirm: 'Update now',
    });
    if (!ok) return;
    await this.#beginApply(version, () => api.updateApply());
  }

  /** "Install local build": validates, backs up current binary, installs local build and restarts. */
  async applyLocal(): Promise<void> {
    const lb = this.status?.local_build;
    if (!lb?.exists || this.starting || this.phase === 'updating') return;
    const shortSha = lb.sha256 ? lb.sha256.slice(0, 7) : 'local';
    const label = lb.version ? `${lb.version} (${shortSha})` : `local build (${shortSha})`;
    const ok = await dialogs.confirm({
      title: `Install local build ${label}?`,
      body: 'Your current blirp binary will be backed up for one-click rollback. The daemon restarts, so running sessions end (you can resume them).',
      confirm: 'Install local build',
    });
    if (!ok) return;
    await this.#beginApply(label, () => api.updateApplyLocal());
  }

  /** "Roll back": restores the verified backup saved before the last local install. */
  async rollback(): Promise<void> {
    const lb = this.status?.local_build;
    if (!lb?.can_rollback || this.starting || this.phase === 'updating') return;
    const label = lb.rollback_version ? `${lb.rollback_version} (rollback)` : 'previous build';
    const ok = await dialogs.confirm({
      title: `Roll back blirp to ${lb.rollback_version ?? 'previous version'}?`,
      body: 'Verifies the saved backup checksum, restores the previous binary, and restarts the daemon.',
      confirm: 'Roll back',
    });
    if (!ok) return;
    await this.#beginApply(label, () => api.updateRollback());
  }

  async #beginApply(target: string, trigger: () => Promise<void>): Promise<void> {
    const before = this.status?.last_update?.finished_at ?? null;
    this.starting = true;
    try {
      await trigger();
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not start the update: ${errorMessage(e)}`);
      return;
    } finally {
      this.starting = false;
    }
    this.failure = null;
    this.target = target;
    this.phase = 'updating';
    savePending({ before, target, startedAt: Date.now() }, windowStorage);
    void this.#waitForRestart(before);
  }

  /** The page reloaded after an update this window started: show its result if it failed. */
  async #afterReload(before: number | null): Promise<void> {
    const deadline = Date.now() + AFTER_RELOAD_MS;
    for (;;) {
      await this.refresh();
      const status = this.status;
      const step = status ? restartStep({ kind: 'status', status }, false, before) : 'wait';
      if (step !== 'wait' || Date.now() > deadline) {
        clearPending(windowStorage);
        if (typeof step === 'object') {
          this.failure = step.failed;
          this.phase = 'failed';
        }
        return;
      }
      await new Promise((r) => setTimeout(r, RESTART_POLL_MS));
    }
  }

  async #waitForRestart(before: number | null): Promise<void> {
    const deadline = Date.now() + RESTART_TIMEOUT_MS;
    let wentDown = false;
    while (Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, RESTART_POLL_MS));
      let probe: Probe;
      try {
        probe = { kind: 'status', status: await api.update() };
      } catch (e) {
        if (e instanceof ApiError && e.unauthorized) probe = { kind: 'unauthorized' };
        else if (e instanceof ApiError && e.status === 0) probe = { kind: 'unreachable' };
        // Anything else (a 5xx while shutting down): not decisive, ask again.
        else continue;
      }
      if (probe.kind === 'unreachable') wentDown = true;
      const step = restartStep(probe, wentDown, before);
      if (step === 'wait') continue;
      if (step === 'reload') {
        // The desktop app signs a reloaded page in to the new daemon; a browser tab shows
        // "Sign in required" (run `blirp open`).
        location.reload();
        return;
      }
      if (probe.kind === 'status') this.status = probe.status;
      clearPending(windowStorage);
      this.failure = step.failed;
      this.phase = 'failed';
      return;
    }
    this.phase = 'stuck';
  }
}

export const updates = new UpdateState();
