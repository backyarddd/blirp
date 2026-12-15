<script lang="ts">
  import ArrowUp from '@lucide/svelte/icons/arrow-up';
  import AtSign from '@lucide/svelte/icons/at-sign';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import Code2 from '@lucide/svelte/icons/code-2';
  import CornerDownRight from '@lucide/svelte/icons/corner-down-right';
  import Film from '@lucide/svelte/icons/film';
  import Gauge from '@lucide/svelte/icons/gauge';
  import Mic from '@lucide/svelte/icons/mic';
  import MicOff from '@lucide/svelte/icons/mic-off';
  import Paperclip from '@lucide/svelte/icons/paperclip';
  import Pencil from '@lucide/svelte/icons/pencil';
  import Play from '@lucide/svelte/icons/play';
  import Repeat from '@lucide/svelte/icons/repeat';
  import Shield from '@lucide/svelte/icons/shield';
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import Square from '@lucide/svelte/icons/square';
  import TerminalIcon from '@lucide/svelte/icons/terminal';
  import TriangleAlert from '@lucide/svelte/icons/triangle-alert';
  import X from '@lucide/svelte/icons/x';
  import { untrack } from 'svelte';
  import { api, errorMessage } from '../api/client';
  import type {
    CustomCommandItem,
    EffortLevel,
    MentionItem,
    ModelSpec,
    PermissionMode,
    ProvidersOverview,
    QuotaWindow,
    Session,
  } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { uiPrefs } from '../appearance.svelte';
  import { resumeSession, sessionOps } from '../manage';
  import { sessionKey } from '../marks';
  import { isMac } from '../prefs';
  import { href } from '../router';
  import { navigate } from '../router.svelte';
  import { canResume, isLive } from '../status';
  import { MAX_UPLOAD_BYTES, dropAction, pasteAction } from '../terminal/paste';
  import { createDictationController, formatElapsed } from '../voice/dictation.svelte';
  import {
    buildWorkflowPrompt,
    commandNeedsArg,
    formatLoopInterval,
    matchCommands,
    mergeCommands,
    parseLoopCommandArg,
    parseSlashInput,
    type ComposerPopup,
    type SlashCommand,
  } from './commands';
  import CommandsPopup from './CommandsPopup.svelte';
  import { draftStore, type ComposerAttachment } from './drafts.svelte';
  import type { DrawerTab } from './HarnessHeader.svelte';
  import HelpPopup from './HelpPopup.svelte';
  import HooksPopup from './HooksPopup.svelte';
  import McpPopup from './McpPopup.svelte';
  import {
    deleteInlineImageTokenAtCaret,
    formatFileSize,
    hasInlineImageToken,
    insertInlineToken,
    mediaKindFromMime,
    removeAndRenumberImageToken,
    renumberImageTokensAbove,
  } from './media';
  import type { LightboxItem } from './MediaLightbox.svelte';
  import ModelPicker from './ModelPicker.svelte';
  import RewindPopup from './RewindPopup.svelte';
  import ShellsPopup from './ShellsPopup.svelte';
  import StatusPopup from './StatusPopup.svelte';
  import { computeSuggestionTarget } from './suggest';
  import {
    EFFORT_ORDER,
    PERMISSION_ORDER,
    compactPermissionLabel,
    effortLabel,
    extractShellCommand,
    findModelSpec,
    formatCost,
    formatTokens,
    nextEffort,
    nextPermissionMode,
    permissionLabel,
    type HarnessStreamStore,
  } from './stream.svelte';
  import {
    clampQuotaPct,
    formatCompactQuotaLabel,
    formatQuotaReset,
    quotaMaxPct,
    quotaTone,
    selectQuotaWindows,
    usageStore,
  } from './usage.svelte';

  interface Props {
    session: Session;
    stream: HarnessStreamStore;
    overview: ProvidersOverview | null;
    autofocus?: boolean;
    compact?: boolean;
    isChildSession?: boolean;
    activePopup: ComposerPopup | null;
    onpopupchange: (popup: ComposerPopup | null) => void;
    ontoggledrawer: (tab: DrawerTab) => void;
    onopenmemory: () => void;
    ontoggleverbose: () => void;
    ontoggleterminal: () => void;
    ontoggleagents?: () => void;
    hasAuxShell?: boolean;
    auxShellRunning?: boolean;
    onfocuscall?: (callId: string) => void;
    onopenmedia?: (item: LightboxItem) => void;
    onreverted?: (restoredPrompt?: string) => void;
    onrefreshoverview?: () => void;
    onsent?: () => void;
    onfiledrop?: () => void;
  }

  let {
    session,
    stream,
    overview,
    autofocus = false,
    compact = false,
    isChildSession = false,
    activePopup,
    onpopupchange,
    ontoggledrawer,
    onopenmemory,
    ontoggleverbose,
    ontoggleterminal,
    ontoggleagents,
    hasAuxShell = false,
    auxShellRunning = false,
    onfocuscall,
    onopenmedia,
    onreverted,
    onrefreshoverview,
    onsent,
    onfiledrop,
  }: Props = $props();

  const initialDraft = untrack(() => draftStore.load(session.id));
  let loadedSessionId = untrack(() => session.id);

  let draft = $state(initialDraft.text);
  let caretPos = $state(initialDraft.text.length);
  let attachments: ComposerAttachment[] = $state(initialDraft.attachments);
  let nextImageIndex = $state(initialDraft.nextImageIndex);
  let uploading = $state(false);
  let dragOver = $state(false);
  let resuming = $state(false);
  let cmdIndex = $state(0);
  let textareaEl: HTMLTextAreaElement | undefined = $state();
  let fileInputEl: HTMLInputElement | undefined = $state();

  // Dynamic custom slash commands / skills
  let customCommands: CustomCommandItem[] = $state.raw([]);

  // @-mention autocomplete state
  let mentionItems: MentionItem[] = $state.raw([]);
  let mentionIndex = $state(0);
  let mentionDismissedAt: number | null = $state(null);

  // Voice dictation controller (local Whisper or Web Speech API)
  const dictation = createDictationController({
    onTranscript: (text) => insertDictatedText(text),
    onError: (msg) => app.toast(msg, 'error'),
  });

  const sessionId = $derived(session.id);

  // Hydrate persisted draft whenever the active session changes.
  $effect(() => {
    const sid = sessionId;
    if (sid !== loadedSessionId) {
      const loaded = draftStore.load(sid);
      loadedSessionId = sid;
      draft = loaded.text;
      attachments = loaded.attachments;
      nextImageIndex = loaded.nextImageIndex;
      caretPos = loaded.text.length;
    }
  });

  // Persist draft text changes for the currently hydrated session.
  $effect(() => {
    const currentDraft = draft;
    const sid = sessionId;
    if (loadedSessionId === sid) {
      draftStore.saveText(sid, currentDraft);
    }
  });

  let unmounted = false;
  let commandsReqSeq = 0;

  // Stop voice dictation on unmount; keep attachment preview URLs alive in draftStore.
  $effect(() => {
    return () => {
      unmounted = true;
      commandsReqSeq++;
      dictation.destroy();
    };
  });

  async function refreshCommands(): Promise<void> {
    const sid = session.id;
    const seq = ++commandsReqSeq;
    try {
      const list = await api.sessions.commands(sid);
      if (!unmounted && seq === commandsReqSeq && session.id === sid) {
        customCommands = list;
      }
    } catch {
      // Older or remote daemons may not expose /commands yet.
    }
  }

  // Load custom slash commands / skills for the active session and whenever the provider changes.
  $effect(() => {
    const sid = sessionId;
    void stream.providerId;
    const seq = ++commandsReqSeq;
    let cancelled = false;
    customCommands = [];
    api.sessions
      .commands(sid)
      .then((list) => {
        if (!cancelled && !unmounted && seq === commandsReqSeq) {
          customCommands = list;
        }
      })
      .catch(() => {
        // Older or remote daemons may not expose /commands yet.
      });
    return () => {
      cancelled = true;
      commandsReqSeq++;
    };
  });

  // Refresh CLI slash commands once after the first turn completes for a session/provider.
  let prevCommandsKey = untrack(() => `${session.id}::${stream.providerId}`);
  let prevWorking = untrack(() => stream.isWorking);
  let refreshedAfterTurn = false;
  $effect(() => {
    const key = `${sessionId}::${stream.providerId}`;
    const working = stream.isWorking;
    if (key !== prevCommandsKey) {
      prevCommandsKey = key;
      prevWorking = working;
      refreshedAfterTurn = false;
      return;
    }
    if (prevWorking && !working && !refreshedAfterTurn) {
      refreshedAfterTurn = true;
      void refreshCommands();
    }
    prevWorking = working;
  });

  const live = $derived(isLive(stream.status));
  const disabled = $derived(!app.control || stream.readonly || !live);

  let ghostSuggestion = $state<string | null>(null);
  let dismissedSuggestionKey = $state<string | null>(null);

  const suggestionTarget = $derived.by(() => {
    if (
      isChildSession ||
      !app.control ||
      stream.readonly ||
      !live ||
      stream.isWorking ||
      stream.items.length === 0
    ) {
      return null;
    }
    return computeSuggestionTarget(session.id, stream.items);
  });
  const suggestionKey = $derived(suggestionTarget?.key ?? null);

  $effect(() => {
    const key = suggestionKey;
    const sid = session.id;
    const lastSeq = suggestionTarget?.lastSeq;
    ghostSuggestion = null;
    if (!key || key === dismissedSuggestionKey) {
      return;
    }
    const ctrl = new AbortController();
    const timer = setTimeout(() => {
      void api.sessions
        .suggestPrompt(sid, lastSeq !== undefined ? { last_seq: lastSeq } : {}, ctrl.signal)
        .then((res) => {
          if (!ctrl.signal.aborted) {
            ghostSuggestion = res.suggestion ?? null;
          }
        })
        .catch(() => {
          // Silently ignore aborts or network errors for background ghost suggestions.
        });
    }, 250);
    return () => {
      clearTimeout(timer);
      ctrl.abort();
    };
  });

  function acceptGhostSuggestion(): void {
    if (!ghostSuggestion || disabled) return;
    const text = ghostSuggestion;
    ghostSuggestion = null;
    draft = text;
    caretPos = text.length;
    draftStore.saveText(session.id, draft);
    requestAnimationFrame(() => {
      textareaEl?.focus();
      textareaEl?.setSelectionRange(text.length, text.length);
    });
  }

  $effect(() => usageStore.subscribe());

  const activeModelId = $derived(stream.modelId || session.model_id || '');
  const activeQuota = $derived(
    usageStore.quotaForProvider(stream.providerId || session.provider_id),
  );
  const activeQuotaMaxPct = $derived(activeQuota ? quotaMaxPct(activeQuota, activeModelId) : 0);
  const activeQuotaTone = $derived(
    activeQuota ? quotaTone(activeQuota.status, activeQuotaMaxPct) : 'ok',
  );
  const activeQuotaLabel = $derived(
    activeQuota ? formatCompactQuotaLabel(activeQuota, activeModelId) : null,
  );
  const activeQuotaWindows = $derived(
    activeQuota ? selectQuotaWindows(activeQuota, activeModelId) : [],
  );
  let refreshingQuota = $state(false);
  async function refreshQuota(): Promise<void> {
    if (refreshingQuota) return;
    refreshingQuota = true;
    try {
      await usageStore.refresh(true);
    } finally {
      refreshingQuota = false;
    }
  }
  const highestQuotaWindow: QuotaWindow | null = $derived.by(() => {
    if (activeQuotaWindows.length === 0) return null;
    let best: QuotaWindow | null = null;
    for (const w of activeQuotaWindows) {
      if (!best || w.used_percent > best.used_percent) best = w;
    }
    return best;
  });
  const showQuotaWarning = $derived.by(() => {
    if (!live || !activeQuota) return false;
    const status = activeQuota.status.toLowerCase();
    return status === 'rejected' || status === 'limited' || activeQuotaMaxPct >= 85;
  });
  const quotaWarningText = $derived.by(() => {
    if (!activeQuota) return '';
    const name = activeQuota.display_name || activeQuota.provider_id;
    const pct = Math.round(activeQuotaMaxPct);
    const reset = highestQuotaWindow ? formatQuotaReset(highestQuotaWindow.resets_at) : '';
    const status = activeQuota.status.toLowerCase();
    if (status === 'rejected' || status === 'limited') {
      const suffix = reset || activeQuota.detail || '';
      return suffix ? `${name} limit reached · ${suffix}` : `${name} limit reached`;
    }
    return reset ? `${name} limit at ${pct}% · ${reset}` : `${name} limit at ${pct}%`;
  });
  const activeQuotaTooltip = $derived.by(() => {
    if (!activeQuota) return 'View CLI usage limits & quotas (/usage)';
    const name = activeQuota.display_name || activeQuota.provider_id;
    const reset = highestQuotaWindow ? formatQuotaReset(highestQuotaWindow.resets_at) : '';
    const label = activeQuotaLabel ?? activeQuota.status;
    return reset
      ? `${name}: ${label} (${reset}) · Click for all CLI limits (/usage)`
      : `${name}: ${label} · Click for all CLI limits (/usage)`;
  });

  let prevAutofocus = false;
  $effect(() => {
    const shouldFocus = autofocus && live;
    if (shouldFocus && !prevAutofocus) {
      const active =
        typeof document !== 'undefined' ? (document.activeElement as HTMLElement | null) : null;
      const paneRoot = textareaEl?.closest('.harness-root');
      const insideOtherControl =
        active &&
        active !== document.body &&
        paneRoot?.contains(active) &&
        active !== textareaEl;
      if (!insideOtherControl) textareaEl?.focus();
    }
    prevAutofocus = shouldFocus;
  });

  // Auto-grow textarea cleanly within layout bounds.
  $effect(() => {
    void draft;
    const el = textareaEl;
    if (!el) return;
    const minH = compact ? 24 : 28;
    const maxH = compact ? 120 : 200;
    el.style.height = 'auto';
    el.style.height = `${Math.min(maxH, Math.max(minH, el.scrollHeight))}px`;
  });

  const allCommands = $derived(mergeCommands(customCommands));

  // Slash command matching when typing a single-line leading `/`.
  const slashQuery = $derived.by(() => {
    if (!draft.startsWith('/') || draft.includes('\n')) return null;
    const firstSpace = draft.indexOf(' ');
    if (firstSpace !== -1) return null;
    return draft.toLowerCase();
  });

  const matchingCommands = $derived(
    slashQuery !== null ? matchCommands(allCommands, slashQuery) : [],
  );



  $effect(() => {
    void slashQuery;
    cmdIndex = 0;
  });

  // @-mention matching at current caret position.
  interface MentionMatch {
    start: number;
    end: number;
    query: string;
  }

  const mentionMatch: MentionMatch | null = $derived.by(() => {
    if (slashQuery !== null) return null;
    const pos = Math.min(Math.max(0, caretPos), draft.length);
    const before = draft.slice(0, pos);
    const m = /(?:^|\s)(@([^\s@]*))$/.exec(before);
    if (!m || !m[1]) return null;
    const start = pos - m[1].length;
    if (mentionDismissedAt === start) return null;
    return { start, end: pos, query: m[2] ?? '' };
  });

  const showGhost = $derived(
    Boolean(
      ghostSuggestion &&
        draft.length === 0 &&
        attachments.length === 0 &&
        !disabled &&
        !stream.isWorking &&
        !activePopup &&
        matchingCommands.length === 0 &&
        !(mentionMatch && mentionItems.length > 0),
    ),
  );

  $effect(() => {
    const match = mentionMatch;
    const sid = sessionId;
    if (!match || disabled) {
      mentionItems = [];
      return;
    }
    let cancelled = false;
    const timer = setTimeout(() => {
      api.sessions
        .mentions(sid, match.query || undefined)
        .then((items) => {
          if (!cancelled) {
            mentionItems = items.slice(0, 12);
            mentionIndex = 0;
          }
        })
        .catch(() => {
          if (!cancelled) mentionItems = [];
        });
    }, 150);
    return () => {
      cancelled = true;
      clearTimeout(timer);
    };
  });

  function syncCaret(): void {
    if (textareaEl) {
      caretPos = textareaEl.selectionStart ?? draft.length;
    } else {
      caretPos = draft.length;
    }
    if (mentionDismissedAt !== null && caretPos <= mentionDismissedAt) {
      mentionDismissedAt = null;
    }
  }

  function insertMention(item: MentionItem): void {
    const match = mentionMatch;
    if (!match) return;
    const inserted = `@${item.value} `;
    draft = draft.slice(0, match.start) + inserted + draft.slice(match.end);
    const nextPos = match.start + inserted.length;
    caretPos = nextPos;
    mentionItems = [];
    mentionDismissedAt = null;
    requestAnimationFrame(() => {
      if (!textareaEl) return;
      textareaEl.focus();
      textareaEl.setSelectionRange(nextPos, nextPos);
    });
  }

  function insertDictatedText(text: string): void {
    const cleaned = text.trim();
    if (!cleaned) return;
    const start = Math.max(0, Math.min(textareaEl?.selectionStart ?? caretPos, draft.length));
    const end = Math.max(start, Math.min(textareaEl?.selectionEnd ?? start, draft.length));
    const before = draft.slice(0, start);
    const after = draft.slice(end);
    const leadSpace = before.length > 0 && !/\s$/.test(before) ? ' ' : '';
    const trailSpace = after.length > 0 && !/^\s/.test(after) ? ' ' : '';
    const nextText = `${before}${leadSpace}${cleaned}${trailSpace}${after}`;
    const nextCaret = before.length + leadSpace.length + cleaned.length;
    draft = nextText;
    caretPos = nextCaret;
    draftStore.saveText(session.id, draft);
    requestAnimationFrame(() => {
      if (!textareaEl) return;
      textareaEl.focus();
      textareaEl.setSelectionRange(nextCaret, nextCaret);
    });
  }

  async function rewindFromSlash(targetTurnSeq: number): Promise<void> {
    try {
      const res = await api.sessions.rewind(session.id, {
        target_turn_seq: targetTurnSeq,
        restore_code: true,
        restore_chat: true,
        fork: false,
      });
      const parts: string[] = [];
      if (res.restored_files.length > 0) {
        parts.push(`restored ${res.restored_files.length} ${res.restored_files.length === 1 ? 'file' : 'files'}`);
      }
      if (res.removed_turns > 0) {
        parts.push(`removed ${res.removed_turns} ${res.removed_turns === 1 ? 'turn' : 'turns'}`);
      }
      app.toast(
        parts.length > 0 ? `Rewound to turn #${targetTurnSeq} (${parts.join(' · ')})` : `Rewound to turn #${targetTurnSeq}`,
        'info',
      );
      onreverted?.();
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not rewind: ${errorMessage(e)}`);
    }
  }

  async function renameFromSlash(title: string): Promise<void> {
    try {
      const updated = await api.sessions.rename(session.id, title);
      app.upsertSession(updated);
      app.toast(`Renamed session to "${updated.title ?? title}"`, 'info');
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not rename session: ${errorMessage(e)}`);
    }
  }

  // Active ModelSpec lookup from catalog.
  const activeModelSpec: ModelSpec | undefined = $derived(
    findModelSpec(overview, stream.providerId || session.provider_id, stream.modelId || session.model_id),
  );

  const showEffortControl = $derived(
    stream.capabilities?.supports_effort !== false &&
      (!activeModelSpec || activeModelSpec.effort_levels.length > 1),
  );

  const runningSubagentsTotal = $derived.by(() => {
    let n = 0;
    for (const s of stream.subagents) {
      if (!isLive(s.status)) continue;
      const known = app.sessionById.get(s.id);
      const st = known && !isLive(known.status) ? known.status : (known?.status ?? s.status);
      if (st === 'working' || st === 'starting' || st === 'waiting') n++;
    }
    return n;
  });

  const runningShellsTotal = $derived(
    stream.runningBackgroundShellsCount + stream.activeShellTools.length + (auxShellRunning ? 1 : 0),
  );
  const trackedShellsTotal = $derived(
    stream.backgroundShells.length + stream.activeShellTools.length + (hasAuxShell ? 1 : 0),
  );
  const latestShellPreview = $derived.by(() => {
    const liveBg = [...stream.backgroundShells].reverse().find((s) => s.status === 'running');
    if (liveBg) return liveBg.description || `$ ${liveBg.command}`;
    const liveFg = stream.activeShellTools[stream.activeShellTools.length - 1];
    if (liveFg) return `$ ${extractShellCommand(liveFg.inputPreview)}`;
    const recentBg = stream.backgroundShells[stream.backgroundShells.length - 1];
    if (recentBg) return recentBg.description || `$ ${recentBg.command}`;
    if (hasAuxShell) return 'Interactive terminal (/terminal)';
    return '';
  });

  const modelDisplayName = $derived(
    activeModelSpec?.display_name ??
      stream.modelId ??
      session.model_id ??
      'Select model',
  );

  // Linear Context Window Meter
  const ctxLimit = $derived(stream.contextLimit || activeModelSpec?.context_limit || 0);
  const ctxPct = $derived(ctxLimit > 0 ? Math.min(100, Math.round((stream.contextUsed / ctxLimit) * 100)) : 0);
  const ctxTone = $derived(ctxPct >= 90 ? 'crit' : ctxPct >= 75 ? 'warn' : 'ok');

  const cacheHitPct = $derived.by(() => {
    const total = stream.tokensIn + stream.cacheRead;
    if (total <= 0) return 0;
    return Math.round((stream.cacheRead / total) * 100);
  });

  type SlashCommandOutcome = 'unhandled' | 'failed' | 'ui' | 'sent';

  function runSlashCommand(raw: string, attachmentPaths: string[] = []): SlashCommandOutcome {
    const { cmd, arg } = parseSlashInput(raw);

    switch (cmd) {
      case '/mcp':
        onpopupchange({ kind: 'mcp' });
        return 'ui';
      case '/hooks':
        onpopupchange({ kind: 'hooks' });
        return 'ui';
      case '/shells':
      case '/tasks':
      case '/bashes':
        onpopupchange({ kind: 'shells' });
        return 'ui';
      case '/loop':
      case '/loops':
      case '/schedule': {
        const parsed = parseLoopCommandArg(arg);
        if (!parsed) {
          app.toast('Usage: /loop [interval] <prompt> · /loop list · /loop stop [id|all]');
          return 'ui';
        }
        if (parsed.action === 'list') {
          if (stream.loops.length === 0) {
            app.toast('No active loops. Start one with /loop 5m <prompt>', 'info');
          } else {
            const summary = stream.loops
              .map((l) => `${formatLoopInterval(l.interval_secs)}: ${l.prompt.slice(0, 40)}`)
              .join(' | ');
            app.toast(`${stream.loops.length} active loop(s): ${summary}`, 'info');
          }
          return 'ui';
        }
        if (parsed.action === 'stop') {
          if (!stream.cancelLoop(parsed.loopId ?? null)) return 'failed';
          app.toast(parsed.loopId ? 'Stopped loop' : 'Stopped all loops', 'info');
          return 'ui';
        }
        if (parsed.prompt) {
          if (!stream.createLoop(parsed.intervalSecs ?? 600, parsed.prompt)) return 'failed';
          app.toast(
            `Loop started (every ${formatLoopInterval(parsed.intervalSecs ?? 600)}): ${parsed.prompt.slice(0, 60)}`,
            'info',
          );
          onsent?.();
        }
        return 'ui';
      }
      case '/model': {
        if (arg && overview) {
          const q = arg.toLowerCase();
          const matches: { pid: string; mid: string; name: string }[] = [];
          for (const p of overview.providers) {
            for (const m of p.models) {
              const combo = `${p.id}/${m.model_id}`.toLowerCase();
              if (
                combo === q ||
                m.model_id.toLowerCase() === q ||
                combo.includes(q) ||
                m.display_name.toLowerCase().includes(q) ||
                p.id.toLowerCase() === q
              ) {
                matches.push({ pid: p.id, mid: m.model_id, name: m.display_name });
              }
            }
          }
          const exact = matches.find(
            (x) => `${x.pid}/${x.mid}`.toLowerCase() === q || x.mid.toLowerCase() === q,
          );
          if (exact) {
            if (!stream.switchModel(exact.pid, exact.mid)) return 'failed';
            app.toast(`Switched model to ${exact.name}`, 'info');
            return 'ui';
          }
          if (matches.length === 1 && matches[0]) {
            if (!stream.switchModel(matches[0].pid, matches[0].mid)) return 'failed';
            app.toast(`Switched model to ${matches[0].name}`, 'info');
            return 'ui';
          }
        }
        onpopupchange({ kind: 'model', query: arg || undefined });
        return 'ui';
      }
      case '/status':
        onpopupchange({ kind: 'status', tab: 'overview' });
        return 'ui';
      case '/cost':
      case '/usage':
      case '/context':
        onpopupchange({ kind: 'status', tab: 'cost' });
        return 'ui';
      case '/skills':
      case '/commands':
      case '/prompts':
        onpopupchange({ kind: 'commands' });
        return 'ui';
      case '/doctor': {
        onpopupchange({ kind: 'status', tab: 'overview' });
        const daemonState =
          app.auth === 'ok' && app.conn === 'open'
            ? 'daemon ok'
            : `daemon ${app.auth === 'offline' ? 'offline' : app.conn}`;
        const activeProvider = stream.providerId || session.provider_id || 'default';
        const activeModel = stream.modelId || session.model_id || 'unset';
        const installedClis = app.agents.filter((a) => a.installed).length;
        const quotaSummary = activeQuota
          ? activeQuotaLabel
            ? `quota ${activeQuotaLabel}`
            : `quota ${activeQuota.status}`
          : 'quota n/a';
        app.toast(
          `${daemonState} · ${activeProvider}/${activeModel} · ${installedClis} CLIs installed · ${quotaSummary}`,
          'info',
        );
        return 'ui';
      }
      case '/config':
      case '/settings':
        navigate(href.settings());
        return 'ui';
      case '/help':
        onpopupchange({ kind: 'help' });
        return 'ui';
      case '/rewind':
      case '/undo': {
        if (arg) {
          if (!/^\d+$/.test(arg)) {
            app.toast('Usage: /rewind [turn_number]');
            return 'ui';
          }
          const parsed = Number.parseInt(arg, 10);
          if (!Number.isInteger(parsed) || parsed < 0) {
            app.toast('Usage: /rewind [turn_number]');
            return 'ui';
          }
          void rewindFromSlash(parsed);
          return 'ui';
        }
        onpopupchange({ kind: 'rewind' });
        return 'ui';
      }
      case '/effort':
      case '/reasoning': {
        const allowedEfforts: readonly EffortLevel[] = activeModelSpec
          ? activeModelSpec.effort_levels
          : EFFORT_ORDER;
        if (allowedEfforts.length <= 1) {
          app.toast('This model does not support changing reasoning effort.', 'info');
          return 'ui';
        }
        if (arg) {
          const lower = arg.toLowerCase();
          if (!(allowedEfforts as readonly string[]).includes(lower)) {
            app.toast(`Unknown effort "${arg}". Use: ${allowedEfforts.join(', ')}`);
            return 'ui';
          }
          const target = lower as EffortLevel;
          if (!stream.setEffort(target)) return 'failed';
          app.toast(`Reasoning effort: ${effortLabel(target)}`, 'info');
          return 'ui';
        }
        const target = nextEffort(stream.effort, allowedEfforts);
        if (!stream.setEffort(target)) return 'failed';
        app.toast(`Reasoning effort: ${effortLabel(target)}`, 'info');
        return 'ui';
      }
      case '/fast': {
        const allowedEfforts: readonly EffortLevel[] = activeModelSpec
          ? activeModelSpec.effort_levels
          : EFFORT_ORDER;
        if (allowedEfforts.length <= 1) {
          app.toast('This model does not support changing reasoning effort.', 'info');
          return 'ui';
        }
        const fastLow: EffortLevel = allowedEfforts[0] ?? 'low';
        const fastHigh: EffortLevel = allowedEfforts.includes('high')
          ? 'high'
          : (allowedEfforts[allowedEfforts.length - 1] ?? 'high');
        const lower = arg.toLowerCase();
        let target: EffortLevel;
        if (lower === 'on') {
          target = fastLow;
        } else if (lower === 'off') {
          target = fastHigh;
        } else if (!lower) {
          target = stream.effort === fastLow ? fastHigh : fastLow;
        } else {
          app.toast('Usage: /fast [on|off]');
          return 'ui';
        }
        if (!stream.setEffort(target)) return 'failed';
        app.toast(
          target === fastLow
            ? `Fast mode enabled (effort: ${effortLabel(fastLow)})`
            : `Fast mode disabled (effort: ${effortLabel(fastHigh)})`,
          'info',
        );
        return 'ui';
      }
      case '/mode':
      case '/permissions': {
        if (arg) {
          const lower = arg.toLowerCase();
          if (!(PERMISSION_ORDER as readonly string[]).includes(lower)) {
            app.toast(`Unknown mode "${arg}". Use: ${PERMISSION_ORDER.join(', ')}`);
            return 'ui';
          }
          const target = lower as PermissionMode;
          if (!stream.setPermissionMode(target)) return 'failed';
          app.toast(`Permission mode: ${permissionLabel(target)}`, 'info');
          return 'ui';
        }
        const target = nextPermissionMode(stream.permissionMode);
        if (!stream.setPermissionMode(target)) return 'failed';
        app.toast(`Permission mode: ${permissionLabel(target)}`, 'info');
        return 'ui';
      }
      case '/codemode':
      case '/cm': {
        let next = !stream.codeMode;
        if (arg) {
          const lower = arg.toLowerCase();
          if (lower === 'on' || lower === 'true' || lower === '1') next = true;
          else if (lower === 'off' || lower === 'false' || lower === '0') next = false;
          else {
            app.toast(`Unknown value "${arg}". Use: /codemode on or /codemode off`);
            return 'ui';
          }
        }
        if (!stream.setCodeMode(next)) return 'failed';
        app.toast(next ? 'Code Mode enabled (JS REPL batching)' : 'Code Mode disabled', 'info');
        return 'ui';
      }
      case '/plan': {
        if (!arg) {
          const next: PermissionMode = stream.permissionMode === 'plan' ? 'ask' : 'plan';
          if (!stream.setPermissionMode(next)) return 'failed';
          app.toast(`Permission mode: ${permissionLabel(next)}`, 'info');
          return 'ui';
        }
        const activeProvider = stream.providerId || session.provider_id || '';
        const prompt = buildWorkflowPrompt('/plan', arg, activeProvider);
        if (!prompt) {
          app.toast('Usage: /plan [task]');
          return 'ui';
        }
        if (!stream.setPermissionMode('plan')) return 'failed';
        if (!stream.sendPrompt(prompt, attachmentPaths, 'queue')) return 'failed';
        onsent?.();
        return 'sent';
      }
      case '/compact':
        if (!stream.compact(arg || null)) return 'failed';
        app.toast('Compacting conversation context…', 'info');
        return 'ui';
      case '/verbose':
        ontoggleverbose();
        return 'ui';
      case '/review':
      case '/diff': {
        if (!arg) {
          ontoggledrawer('review');
          return 'ui';
        }
        const activeProvider = stream.providerId || session.provider_id || '';
        const prompt = buildWorkflowPrompt('/code-review', arg, activeProvider);
        if (!prompt) return 'ui';
        if (!stream.sendPrompt(prompt, attachmentPaths, 'queue')) return 'failed';
        onsent?.();
        return 'sent';
      }
      case '/init':
      case '/btw':
      case '/side':
      case '/code-review':
      case '/goal':
      case '/grill-me':
      case '/teamwork':
      case '/boost':
      case '/learn':
      case '/browser':
      case '/add-dir': {
        const activeProvider = stream.providerId || session.provider_id || '';
        const prompt = buildWorkflowPrompt(cmd, arg, activeProvider);
        if (!prompt) {
          const meta = allCommands.find(
            (c) => c.name === cmd || (c.aliases?.includes(cmd) ?? false),
          );
          app.toast(`Usage: ${meta?.usage ?? `${cmd} <args>`}`);
          return 'ui';
        }
        if (!stream.sendPrompt(prompt, attachmentPaths, 'queue')) return 'failed';
        onsent?.();
        return 'sent';
      }
      case '/files':
        ontoggledrawer('file');
        return 'ui';
      case '/audit':
        ontoggledrawer('audit');
        return 'ui';
      case '/board':
        ontoggledrawer('board');
        return 'ui';
      case '/details':
        ontoggledrawer('details');
        return 'ui';
      case '/memory':
        onopenmemory();
        return 'ui';
      case '/agents':
        ontoggleagents?.();
        return 'ui';
      case '/terminal':
        ontoggleterminal();
        return 'ui';
      case '/fork':
      case '/branch':
        sessionOps.fork(session);
        return 'ui';
      case '/new':
        app.openNewSession(session.project_id, session.machine_id);
        return 'ui';
      case '/rename':
        if (arg) void renameFromSlash(arg);
        else sessionOps.rename(session);
        return 'ui';
      case '/copy': {
        let nth = 1;
        if (arg) {
          if (!/^\d+$/.test(arg)) {
            app.toast('Usage: /copy [n]');
            return 'ui';
          }
          const parsed = Number.parseInt(arg, 10);
          if (!Number.isInteger(parsed) || parsed < 1) {
            app.toast('Usage: /copy [n]');
            return 'ui';
          }
          nth = parsed;
        }
        let foundCount = 0;
        let targetText: string | null = null;
        for (let i = stream.items.length - 1; i >= 0; i--) {
          const it = stream.items[i];
          if (it && it.kind === 'assistant' && it.text.trim()) {
            foundCount++;
            if (foundCount === nth) {
              targetText = it.text;
              break;
            }
          }
        }
        if (!targetText) {
          app.toast(
            nth > 1 ? `No assistant reply #${nth} found to copy.` : 'No assistant reply to copy yet.',
            'info',
          );
          return 'ui';
        }
        sessionOps.copy(targetText, nth > 1 ? `Reply #${nth}` : 'Last reply');
        return 'ui';
      }
      case '/pin': {
        const pinned = app.pinned.has(sessionKey(session.id));
        sessionOps.setPinned(session, !pinned);
        return 'ui';
      }
      case '/resume': {
        if (!live && canResume(session)) {
          void handleResume();
        } else {
          navigate(href.sessions());
        }
        return 'ui';
      }
      case '/worktree':
        app.openNewSession(session.project_id, session.machine_id);
        app.toast('Pick Worktree in New Session to start on an isolated branch', 'info');
        return 'ui';
      case '/export': {
        const fmt = arg.toLowerCase();
        if (!fmt || fmt === 'md' || fmt === 'markdown') {
          sessionOps.exportTranscript(session, 'markdown');
        } else if (fmt === 'json') {
          sessionOps.exportTranscript(session, 'json');
        } else {
          app.toast('Usage: /export [md|json]');
        }
        return 'ui';
      }
      case '/cancel':
        if (stream.isWorking) {
          if (!stream.cancelTurn()) return 'failed';
          app.toast('Cancelling active turn…', 'info');
        } else {
          app.toast('No active turn to cancel.', 'info');
        }
        return 'ui';
      case '/stop':
      case '/quit':
      case '/exit':
        sessionOps.stop(session);
        return 'ui';
      case '/clear':
        stream.clearLocalView();
        app.toast('Cleared viewport (history preserved on reload)', 'info');
        return 'ui';
      default: {
        const custom = customCommands.find((c) => {
          const rawName = c.name.trim();
          const normalized = (rawName.startsWith('/') ? rawName : `/${rawName}`).toLowerCase();
          return normalized === cmd;
        });
        if (!custom) return 'unhandled';
        const expanded = custom.prompt.includes('$ARGUMENTS')
          ? custom.prompt.replaceAll('$ARGUMENTS', arg)
          : arg
            ? `${custom.prompt}\n\n${arg}`
            : custom.prompt;
        if (!stream.sendPrompt(expanded, attachmentPaths, 'queue')) return 'failed';
        onsent?.();
        return 'sent';
      }
    }
  }

  function executePickedCommand(cmd: SlashCommand): void {
    if (commandNeedsArg(cmd)) {
      draft = `${cmd.name} `;
      caretPos = draft.length;
    } else {
      const outcome = runSlashCommand(cmd.name, []);
      if (outcome === 'sent' || outcome === 'ui') {
        draft = '';
        caretPos = 0;
      }
    }
    textareaEl?.focus();
  }

  function submit(steer = false): void {
    if (disabled) return;
    const text = draft.trim();
    if (!text && attachments.length === 0) return;

    const paths = attachments.map((a) => a.path);

    if (text.startsWith('/')) {
      const outcome = runSlashCommand(text, paths);
      if (outcome === 'sent') {
        draft = '';
        caretPos = 0;
        attachments = [];
        nextImageIndex = 1;
        draftStore.clear(session.id, true);
        return;
      }
      if (outcome === 'ui') {
        draft = '';
        caretPos = 0;
        return;
      }
      if (outcome === 'failed') {
        return;
      }
    }

    const mode = steer ? 'steer' : 'queue';
    if (stream.sendPrompt(text, paths, mode)) {
      draft = '';
      caretPos = 0;
      attachments = [];
      nextImageIndex = 1;
      draftStore.clear(session.id, true);
      onsent?.();
    }
  }

  function steerQueued(index: number): void {
    if (!stream.queuedPrompts[index]) return;
    stream.steerQueuedPrompt(index);
  }

  function editQueued(index: number): void {
    const text = stream.queuedPrompts[index];
    if (text === undefined) return;
    if (!stream.removeQueuedPrompt(index)) return;
    draft = draft.trim() ? `${draft.trimEnd()}\n${text}` : text;
    caretPos = draft.length;
    textareaEl?.focus();
  }

  function onKeydown(e: KeyboardEvent): void {
    if (mentionMatch && mentionItems.length > 0) {
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        mentionIndex = (mentionIndex + 1) % mentionItems.length;
        return;
      }
      if (e.key === 'ArrowUp') {
        e.preventDefault();
        mentionIndex = (mentionIndex - 1 + mentionItems.length) % mentionItems.length;
        return;
      }
      if (e.key === 'Tab' || (e.key === 'Enter' && !e.shiftKey)) {
        e.preventDefault();
        const picked = mentionItems[mentionIndex];
        if (picked) insertMention(picked);
        return;
      }
      if (e.key === 'Escape') {
        e.preventDefault();
        mentionDismissedAt = mentionMatch.start;
        mentionItems = [];
        return;
      }
    }

    if (matchingCommands.length > 0) {
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        cmdIndex = (cmdIndex + 1) % matchingCommands.length;
        return;
      }
      if (e.key === 'ArrowUp') {
        e.preventDefault();
        cmdIndex = (cmdIndex - 1 + matchingCommands.length) % matchingCommands.length;
        return;
      }
      if (e.key === 'Tab') {
        e.preventDefault();
        const picked = matchingCommands[cmdIndex];
        if (picked) {
          draft = `${picked.name} `;
          caretPos = draft.length;
        }
        return;
      }
      if (e.key === 'Escape') {
        e.preventDefault();
        draft = '';
        return;
      }
      if (e.key === 'Enter' && !e.shiftKey) {
        e.preventDefault();
        const picked = matchingCommands[cmdIndex];
        if (picked) executePickedCommand(picked);
        return;
      }
    }

    if (showGhost && ghostSuggestion && !e.isComposing) {
      if (
        (e.key === 'Tab' && !e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey) ||
        (e.key === 'ArrowRight' && !e.shiftKey && !e.ctrlKey && !e.metaKey && !e.altKey)
      ) {
        e.preventDefault();
        acceptGhostSuggestion();
        return;
      }
      if (e.key === 'Escape') {
        e.preventDefault();
        dismissedSuggestionKey = suggestionKey;
        ghostSuggestion = null;
        return;
      }
    }

    if ((e.key === 'Backspace' || e.key === 'Delete') && !e.altKey && !e.metaKey && !e.isComposing) {
      const selStart = textareaEl?.selectionStart ?? caretPos;
      const selEnd = textareaEl?.selectionEnd ?? caretPos;
      const res = deleteInlineImageTokenAtCaret(
        draft,
        selStart,
        selEnd,
        e.key === 'Backspace' ? 'backward' : 'forward',
      );
      if (res) {
        e.preventDefault();
        let nextText = res.text;
        let nextCaret = res.caret;
        if (!hasInlineImageToken(nextText, res.removedIndex)) {
          const attIdx = attachments.findIndex((a) => a.imageIndex === res.removedIndex);
          if (attIdx !== -1) {
            const target = attachments[attIdx];
            if (target?.previewUrl) URL.revokeObjectURL(target.previewUrl);
            attachments = attachments
              .filter((_, i) => i !== attIdx)
              .map((a) =>
                a.imageIndex !== undefined && a.imageIndex > res.removedIndex
                  ? { ...a, imageIndex: a.imageIndex - 1 }
                  : a,
              );
            nextImageIndex =
              attachments.reduce((cnt, a) => cnt + (a.kind === 'image' ? 1 : 0), 0) + 1;
            const renumbered = renumberImageTokensAbove(nextText, res.removedIndex, nextCaret);
            nextText = renumbered.text;
            nextCaret = renumbered.caret;
          }
        }
        if (textareaEl) {
          textareaEl.value = nextText;
          textareaEl.setSelectionRange(nextCaret, nextCaret);
        }
        draft = nextText;
        caretPos = nextCaret;
        draftStore.saveText(session.id, draft);
        draftStore.saveAttachments(session.id, attachments, nextImageIndex);
        requestAnimationFrame(() => textareaEl?.setSelectionRange(nextCaret, nextCaret));
        return;
      }
    }

    if (uiPrefs.sendKey === 'mod-enter') {
      if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
        e.preventDefault();
        submit(stream.isWorking);
      }
      return;
    }
    if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
      e.preventDefault();
      submit(true);
      return;
    }
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      submit(false);
    }
  }

  export async function attachFiles(files: File[], folders = 0): Promise<void> {
    await uploadFiles(files, folders);
  }

  export function fillPrompt(text: string): void {
    if (disabled) return;
    draft = text;
    caretPos = text.length;
    requestAnimationFrame(() => {
      textareaEl?.focus();
      textareaEl?.setSelectionRange(text.length, text.length);
    });
  }

  async function uploadFiles(files: File[], folders = 0): Promise<void> {
    if (folders > 0) app.toast("Folders aren't supported; drop the files inside instead.");
    if (files.length === 0 || disabled) return;
    const fits = files.filter((f) => {
      if (f.size <= MAX_UPLOAD_BYTES) return true;
      app.toast(`${f.name} is larger than 25 MB and was not uploaded.`);
      return false;
    });
    if (fits.length === 0) return;
    const targetSessionId = session.id;
    uploading = true;
    try {
      for (const rawFile of fits) {
        // Give clipboard screenshots without a unique name a clear filename.
        const fallbackExt = rawFile.type.startsWith('image/')
          ? rawFile.type.split('/')[1]?.replace('jpeg', 'jpg') || 'png'
          : rawFile.type.startsWith('video/')
            ? rawFile.type.split('/')[1] || 'mp4'
            : 'bin';
        const displayName =
          rawFile.name && rawFile.name !== 'image.png'
            ? rawFile.name
            : `pasted-${Date.now()}.${fallbackExt}`;
        const file =
          displayName === rawFile.name
            ? rawFile
            : new File([rawFile], displayName, { type: rawFile.type });
        try {
          const uploaded = await api.sessions.upload(targetSessionId, file);
          const kind = mediaKindFromMime(file.type, displayName);
          const previewUrl =
            kind === 'image' || kind === 'video' ? URL.createObjectURL(file) : null;
          if (unmounted || session.id !== targetSessionId) {
            const stored = draftStore.load(targetSessionId);
            let storedNextIdx = stored.nextImageIndex;
            let imageIndex: number | undefined;
            let nextText = stored.text;
            if (kind === 'image') {
              imageIndex = storedNextIdx++;
              const inserted = insertInlineToken(
                stored.text,
                stored.text.length,
                `[Image #${imageIndex}]`,
              );
              nextText = inserted.text;
            }
            draftStore.saveText(targetSessionId, nextText);
            draftStore.saveAttachments(
              targetSessionId,
              [
                ...stored.attachments,
                {
                  name: displayName,
                  path: uploaded.path,
                  kind,
                  size: file.size,
                  previewUrl,
                  imageIndex,
                },
              ],
              storedNextIdx,
            );
            continue;
          }
          let imageIndex: number | undefined;
          if (kind === 'image') {
            imageIndex = nextImageIndex++;
            const isFocused =
              typeof document !== 'undefined' && document.activeElement === textareaEl;
            const insertAt = isFocused ? caretPos : draft.length;
            const inserted = insertInlineToken(draft, insertAt, `[Image #${imageIndex}]`);
            draft = inserted.text;
            caretPos = inserted.caret;
            if (isFocused) {
              const targetCaret = inserted.caret;
              requestAnimationFrame(() => {
                if (textareaEl && document.activeElement === textareaEl) {
                  textareaEl.setSelectionRange(targetCaret, targetCaret);
                }
              });
            }
          }
          attachments = [
            ...attachments,
            {
              name: displayName,
              path: uploaded.path,
              kind,
              size: file.size,
              previewUrl,
              imageIndex,
            },
          ];
          draftStore.saveText(targetSessionId, draft);
          draftStore.saveAttachments(targetSessionId, attachments, nextImageIndex);
        } catch (e) {
          app.toast(`Could not upload ${displayName}: ${errorMessage(e)}`);
        }
      }
    } finally {
      if (!unmounted) uploading = false;
    }
  }

  function removeAttachment(idx: number): void {
    const target = attachments[idx];
    if (target?.previewUrl) URL.revokeObjectURL(target.previewUrl);
    const remaining = attachments.filter((_, i) => i !== idx);
    if (target?.imageIndex !== undefined) {
      const removedIndex = target.imageIndex;
      draft = removeAndRenumberImageToken(draft, removedIndex);
      attachments = remaining.map((a) =>
        a.imageIndex !== undefined && a.imageIndex > removedIndex
          ? { ...a, imageIndex: a.imageIndex - 1 }
          : a,
      );
      nextImageIndex = attachments.reduce((cnt, a) => cnt + (a.kind === 'image' ? 1 : 0), 0) + 1;
      caretPos = Math.min(caretPos, draft.length);
    } else {
      attachments = remaining;
      if (attachments.length === 0) {
        nextImageIndex = 1;
      }
    }
    draftStore.saveText(session.id, draft);
    draftStore.saveAttachments(session.id, attachments, nextImageIndex);
  }

  function onPaste(e: ClipboardEvent): void {
    const action = pasteAction(e.clipboardData);
    if (action.kind !== 'upload') return;
    e.preventDefault();
    void uploadFiles(action.files, action.folders);
  }

  function onDragOver(e: DragEvent): void {
    if (isChildSession) return;
    if (!e.dataTransfer?.types.includes('Files')) return;
    e.preventDefault();
    dragOver = true;
    e.dataTransfer.dropEffect = disabled ? 'none' : 'copy';
  }

  function onDrop(e: DragEvent): void {
    dragOver = false;
    if (isChildSession) return;
    const action = dropAction(e.dataTransfer);
    if (action.kind !== 'upload') return;
    e.preventDefault();
    e.stopPropagation();
    onfiledrop?.();
    void uploadFiles(action.files, action.folders);
  }

  const canControlChild = $derived(
    isLive(stream.status) && app.control && !stream.readonly && session.origin !== 'external',
  );

  const childReadonlyText = $derived.by(() => {
    if (stream.status === 'failed') return 'Failed · Read-only transcript';
    if (stream.status === 'detached' || session.stopped_by_user) {
      return 'Stopped · Partial transcript kept';
    }
    if (!live) return 'Completed · Read-only transcript';
    if (session.origin === 'external') return 'Running inside parent CLI · Live transcript';
    return 'Running · Read-only view';
  });

  function submitChildSteer(): void {
    if (!canControlChild) return;
    const text = draft.trim();
    if (!text) return;
    if (stream.sendPrompt(text, [], 'steer')) {
      draft = '';
      caretPos = 0;
      draftStore.clear(session.id, true);
      onsent?.();
    }
  }

  function onChildKeydown(e: KeyboardEvent): void {
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      submitChildSteer();
    }
  }

  function cycleEffort(): void {
    if (disabled) return;
    stream.setEffort(nextEffort(stream.effort, activeModelSpec?.effort_levels));
  }

  function cyclePermission(): void {
    if (disabled) return;
    stream.setPermissionMode(nextPermissionMode(stream.permissionMode));
  }

  function toggleCodeMode(): void {
    if (disabled) return;
    const next = !stream.codeMode;
    if (stream.setCodeMode(next)) {
      app.toast(next ? 'Code Mode enabled' : 'Code Mode disabled', 'info');
    }
  }

  async function handleResume(): Promise<void> {
    if (resuming) return;
    resuming = true;
    try {
      await resumeSession(session);
    } finally {
      resuming = false;
    }
  }
</script>

{#snippet ctxMeter()}
  <div class="ctx-anchor">
    <button
      type="button"
      class="ctx-pill tone-{ctxTone}"
      aria-label="Context window usage {ctxPct}%"
      onclick={() => onpopupchange({ kind: 'status', tab: 'cost' })}
    >
      <span class="ctx-track" aria-hidden="true">
        <span class="ctx-fill" style:width="{ctxPct}%"></span>
      </span>
      <span class="ctx-num num">{ctxPct}%</span>
    </button>
    <div class="ctx-popover" role="region" aria-label="Context window details">
      <div class="ctx-popover-card">
        <div class="ctx-pop-head">
          <span class="ctx-pop-title">Context window</span>
          <span class="ctx-pop-badge tone-{ctxTone} num">{ctxPct}%</span>
        </div>

        <div class="ctx-pop-bar tone-{ctxTone}" aria-hidden="true">
          <span class="ctx-pop-bar-fill" style:width="{ctxPct}%"></span>
        </div>

        <div class="ctx-pop-summary">
          <span class="mono num">
            {formatTokens(stream.contextUsed)} / {ctxLimit > 0 ? formatTokens(ctxLimit) : '—'} tokens
          </span>
          {#if ctxLimit > 0}
            <span class="faint num">{formatTokens(Math.max(0, ctxLimit - stream.contextUsed))} left</span>
          {/if}
        </div>

        <div class="ctx-pop-grid">
          <div class="ctx-pop-metric">
            <span class="ctx-pop-label">Input</span>
            <span class="ctx-pop-val mono num">{formatTokens(stream.tokensIn)}</span>
          </div>
          <div class="ctx-pop-metric">
            <span class="ctx-pop-label">Output</span>
            <span class="ctx-pop-val mono num">{formatTokens(stream.tokensOut)}</span>
          </div>
          <div class="ctx-pop-metric">
            <span class="ctx-pop-label">Cache read</span>
            <span class="ctx-pop-val mono num">
              {formatTokens(stream.cacheRead)}
              <span class="ctx-pop-sub">({cacheHitPct}% hit)</span>
            </span>
          </div>
          <div class="ctx-pop-metric">
            <span class="ctx-pop-label">Cache write</span>
            <span class="ctx-pop-val mono num">{formatTokens(stream.cacheWrite)}</span>
          </div>
          <div class="ctx-pop-metric">
            <span class="ctx-pop-label">Session cost</span>
            <span class="ctx-pop-val mono num">{formatCost(stream.costUsd)}</span>
          </div>
          <div class="ctx-pop-metric">
            <span class="ctx-pop-label">Model</span>
            <span class="ctx-pop-val ellipsis" title={modelDisplayName}>{modelDisplayName}</span>
          </div>
        </div>

        {#if live && app.control && !stream.readonly}
          <div class="ctx-pop-foot">
            <button
              type="button"
              class="btn sm ghost ctx-pop-btn"
              onclick={() => {
                stream.compact(null);
                app.toast('Compacting conversation context…', 'info');
              }}
            >
              Compact context
            </button>
            <button
              type="button"
              class="btn sm ghost ctx-pop-btn"
              onclick={() => onpopupchange({ kind: 'status', tab: 'cost' })}
            >
              Usage &amp; limits
            </button>
          </div>
        {/if}
      </div>
    </div>
  </div>
{/snippet}

{#snippet quotaPill()}
  {#if activeQuota && activeQuotaLabel}
    <div class="quota-anchor">
      <button
        type="button"
        class="quota-mini-pill tone-{activeQuotaTone}"
        aria-label={activeQuotaTooltip}
        onclick={() => onpopupchange({ kind: 'status', tab: 'cost' })}
      >
        {#if highestQuotaWindow !== null}
          <span class="quota-mini-track" aria-hidden="true">
            <span
              class="quota-mini-fill"
              style:width="{Math.min(100, Math.round(activeQuotaMaxPct))}%"
            ></span>
          </span>
        {:else}
          <Gauge size={11} aria-hidden="true" />
        {/if}
        <span class="quota-mini-text num">{activeQuotaLabel}</span>
      </button>
      <div class="quota-popover" role="region" aria-label="Usage limits details">
        <div class="ctx-popover-card">
          <div class="ctx-pop-head">
            <span class="ctx-pop-title ellipsis">{activeQuota.display_name || activeQuota.provider_id}</span>
            {#if activeQuota.plan_type}
              <span class="ctx-pop-badge tone-{activeQuotaTone}">{activeQuota.plan_type}</span>
            {:else if activeQuotaWindows.length > 0}
              <span class="ctx-pop-badge tone-{activeQuotaTone} num">{Math.round(activeQuotaMaxPct)}%</span>
            {:else}
              <span class="ctx-pop-badge tone-{activeQuotaTone}">{activeQuota.status}</span>
            {/if}
          </div>

          {#if activeQuotaWindows.length > 0}
            <div class="quota-pop-windows">
              {#each activeQuotaWindows as w, wIdx (`${w.label}-${wIdx}`)}
                {@const pct = Math.round(clampQuotaPct(w.used_percent))}
                {@const wTone = quotaTone(activeQuota.status, w.used_percent)}
                {@const resetText = formatQuotaReset(w.resets_at)}
                <div class="quota-pop-win">
                  <div class="quota-pop-win-head">
                    <span class="quota-pop-win-label ellipsis">{w.label}</span>
                    <span class="quota-pop-win-pct mono num tone-{wTone}">{pct}%</span>
                  </div>
                  <div class="ctx-pop-bar tone-{wTone}" aria-hidden="true">
                    <span class="ctx-pop-bar-fill" style:width="{pct}%"></span>
                  </div>
                  {#if resetText}
                    <span class="quota-pop-reset faint">{resetText}</span>
                  {/if}
                </div>
              {/each}
            </div>
          {/if}

          {#if activeQuota.balance_usd !== null || activeQuota.limit_usd !== null || activeQuota.usage_daily_usd !== null || activeQuota.usage_weekly_usd !== null}
            <div class="ctx-pop-grid">
              {#if activeQuota.balance_usd !== null}
                <div class="ctx-pop-metric">
                  <span class="ctx-pop-label">Balance</span>
                  <span class="ctx-pop-val mono num">{formatCost(activeQuota.balance_usd)}</span>
                </div>
              {/if}
              {#if activeQuota.limit_usd !== null}
                <div class="ctx-pop-metric">
                  <span class="ctx-pop-label">Limit</span>
                  <span class="ctx-pop-val mono num">{formatCost(activeQuota.limit_usd)}</span>
                </div>
              {/if}
              {#if activeQuota.usage_daily_usd !== null}
                <div class="ctx-pop-metric">
                  <span class="ctx-pop-label">Daily spend</span>
                  <span class="ctx-pop-val mono num">{formatCost(activeQuota.usage_daily_usd)}</span>
                </div>
              {/if}
              {#if activeQuota.usage_weekly_usd !== null}
                <div class="ctx-pop-metric">
                  <span class="ctx-pop-label">Weekly spend</span>
                  <span class="ctx-pop-val mono num">{formatCost(activeQuota.usage_weekly_usd)}</span>
                </div>
              {/if}
            </div>
          {/if}

          {#if activeQuota.detail}
            <div class="quota-pop-detail faint">{activeQuota.detail}</div>
          {/if}

          <div class="ctx-pop-foot">
            <button
              type="button"
              class="btn sm ghost ctx-pop-btn"
              disabled={refreshingQuota || usageStore.loading}
              onclick={() => void refreshQuota()}
            >
              {refreshingQuota || usageStore.loading ? 'Refreshing…' : 'Refresh'}
            </button>
            <button
              type="button"
              class="btn sm ghost ctx-pop-btn"
              onclick={() => onpopupchange({ kind: 'status', tab: 'cost' })}
            >
              Usage &amp; limits
            </button>
          </div>
        </div>
      </div>
    </div>
  {/if}
{/snippet}

<div
  class="composer-shell"
  class:compact
  class:drag-over={dragOver}
  role="region"
  aria-label="Prompt composer"
  ondragover={onDragOver}
  ondragleave={() => (dragOver = false)}
  ondrop={onDrop}
>
  <div class="composer-inner">
    {#if isChildSession}
      {#if canControlChild}
        <div class="child-steer-wrap">
          <div class="child-steer-frame">
            <textarea
              bind:this={textareaEl}
              class="child-steer-input"
              rows="1"
              bind:value={draft}
              placeholder="Steer this agent..."
              aria-label="Steer this agent"
              onkeydown={onChildKeydown}
            ></textarea>
            <button
              type="button"
              class="child-steer-send"
              title="Send steering message (Enter)"
              aria-label="Send steering message"
              disabled={!draft.trim()}
              onclick={submitChildSteer}
            >
              <ArrowUp size={14} aria-hidden="true" />
            </button>
          </div>
          <p class="child-steer-hint">
            Delivered at its next turn. The parent keeps waiting and is not interrupted.
          </p>
        </div>
      {:else}
        <div class="child-readonly-bar" role="status">
          <span class="muted small">{childReadonlyText}</span>
        </div>
      {/if}
    {:else}
    {#if showQuotaWarning && activeQuota}
      <div
        class="quota-warn-banner tone-{activeQuotaTone === 'crit' ? 'crit' : 'warn'}"
        role="alert"
      >
        <TriangleAlert size={13} class="quota-warn-icon" aria-hidden="true" />
        <span class="small ellipsis quota-warn-text">{quotaWarningText}</span>
        <span class="spacer"></span>
        <button
          type="button"
          class="btn sm ghost quota-warn-btn"
          onclick={() => onpopupchange({ kind: 'status', tab: 'cost' })}
        >
          View limits
        </button>
      </div>
    {/if}

    {#if trackedShellsTotal > 0}
      <div
        class="shells-bar"
        class:running={runningShellsTotal > 0}
        role="status"
        aria-label="Session shells"
      >
        <button
          type="button"
          class="shells-bar-btn"
          aria-expanded={activePopup?.kind === 'shells'}
          onclick={() => onpopupchange(activePopup?.kind === 'shells' ? null : { kind: 'shells' })}
        >
          <TerminalIcon size={12} class="shells-icon" aria-hidden="true" />
          {#if runningShellsTotal > 0}
            <span class="shells-dot pulse" aria-hidden="true"></span>
            <span class="mono small shells-count">
              {runningShellsTotal} {runningShellsTotal === 1 ? 'shell' : 'shells'} running
            </span>
          {:else}
            <span class="mono small shells-count muted">
              {trackedShellsTotal} {trackedShellsTotal === 1 ? 'shell' : 'shells'}
            </span>
          {/if}
          {#if latestShellPreview}
            <span class="mono small ellipsis shells-preview" title={latestShellPreview}>
              {latestShellPreview}
            </span>
          {/if}
          <span class="spacer"></span>
          <span class="mono tiny shells-hint">
            {activePopup?.kind === 'shells' ? 'Hide' : 'Inspect'}
          </span>
        </button>
      </div>
    {/if}

    {#if stream.loops.length > 0 && live}
      <div class="loop-list" role="status" aria-label="Active loops">
        {#each stream.loops as lp (lp.id)}
          <div class="loop-row">
            <Repeat size={12} class="loop-icon" aria-hidden="true" />
            <span class="mono small loop-cadence">every {formatLoopInterval(lp.interval_secs)}</span>
            <span class="small ellipsis loop-prompt" title={lp.prompt}>{lp.prompt}</span>
            <span class="faint mono tiny num">#{lp.run_count}</span>
            <button
              type="button"
              class="btn sm ghost loop-stop"
              title="Stop this loop"
              {disabled}
              onclick={() => stream.cancelLoop(lp.id)}
            >
              <X size={11} aria-hidden="true" />
              <span>Stop</span>
            </button>
          </div>
        {/each}
      </div>
    {/if}

    {#if stream.queuedPrompts.length > 0 && live}
      <div class="queue-list" role="status">
        <div class="queue-header">
          <span class="mono small queue-tag">Queued ({stream.queuedPrompts.length})</span>
        </div>
        {#each stream.queuedPrompts as text, idx (idx)}
          <div class="queue-row">
            <span class="mono small queue-idx">#{idx + 1}</span>
            <span class="queue-text ellipsis small" title={text}>{text}</span>
            <div class="queue-actions">
              <button
                type="button"
                class="btn sm ghost queue-act"
                title="Steer current turn with this prompt"
                {disabled}
                onclick={() => steerQueued(idx)}
              >
                <CornerDownRight size={11} aria-hidden="true" />
                <span>Steer</span>
              </button>
              <button
                type="button"
                class="btn sm ghost queue-act"
                title="Load into composer to edit"
                {disabled}
                onclick={() => editQueued(idx)}
              >
                <Pencil size={11} aria-hidden="true" />
                <span>Edit</span>
              </button>
              <button
                type="button"
                class="btn sm ghost queue-act"
                title="Remove from queue"
                {disabled}
                onclick={() => stream.removeQueuedPrompt(idx)}
              >
                <X size={11} aria-hidden="true" />
                <span>Remove</span>
              </button>
            </div>
          </div>
        {/each}
      </div>
    {/if}

    <div class="popup-anchor">
      {#if activePopup}
        {#if activePopup.kind === 'mcp'}
          <McpPopup
            {session}
            {compact}
            readonly={stream.readonly}
            onclose={() => onpopupchange(null)}
            {onrefreshoverview}
          />
        {:else if activePopup.kind === 'hooks'}
          <HooksPopup
            {session}
            {compact}
            readonly={stream.readonly}
            onclose={() => onpopupchange(null)}
          />
        {:else if activePopup.kind === 'shells'}
          <ShellsPopup
            {stream}
            {compact}
            readonly={stream.readonly}
            {hasAuxShell}
            {auxShellRunning}
            onclose={() => onpopupchange(null)}
            {ontoggleterminal}
            {onfocuscall}
          />
        {:else if activePopup.kind === 'status'}
          <StatusPopup
            {session}
            {stream}
            {overview}
            initialTab={activePopup.tab}
            {compact}
            onclose={() => onpopupchange(null)}
            onopenmodel={!disabled ? () => onpopupchange({ kind: 'model' }) : undefined}
            onopenmcp={() => onpopupchange({ kind: 'mcp' })}
            oncompact={!disabled
              ? () => {
                  onpopupchange(null);
                  stream.compact(null);
                  app.toast('Compacting conversation context…', 'info');
                }
              : undefined}
          />
        {:else if activePopup.kind === 'help'}
          <HelpPopup
            commands={allCommands}
            {compact}
            onclose={() => onpopupchange(null)}
            onrun={(cmd) => {
              onpopupchange(null);
              executePickedCommand(cmd);
            }}
          />
        {:else if !disabled}
          {#if activePopup.kind === 'model'}
            <ModelPicker
              {overview}
              providerId={stream.providerId || session.provider_id || ''}
              modelId={stream.modelId || session.model_id || ''}
              initialQuery={activePopup.query ?? ''}
              {compact}
              onselect={(pid, mid) => stream.switchModel(pid, mid)}
              onclose={() => onpopupchange(null)}
            />
          {:else if activePopup.kind === 'rewind'}
            <RewindPopup
              {session}
              {stream}
              {compact}
              onclose={() => onpopupchange(null)}
              {onreverted}
            />
          {:else if activePopup.kind === 'commands'}
            <CommandsPopup
              {session}
              {customCommands}
              {compact}
              onclose={() => onpopupchange(null)}
              onrun={(cmd) => {
                onpopupchange(null);
                executePickedCommand(cmd);
              }}
              onrefresh={refreshCommands}
            />
          {/if}
        {/if}
      {/if}

      {#if !live}
        <div class="ended-bar">
          <span class="muted small">Session has ended ({stream.status}).</span>
          <div class="ended-actions">
            {#if ctxLimit > 0 || stream.contextUsed > 0}
              {@render ctxMeter()}
            {/if}
            {@render quotaPill()}
            {#if app.control && canResume(session)}
              <button type="button" class="btn sm primary" disabled={resuming} onclick={handleResume}>
                <Play size={11} fill="currentColor" aria-hidden="true" />{resuming ? 'Resuming…' : 'Resume session'}
              </button>
            {/if}
          </div>
        </div>
      {:else}
        <div class="prompt-frame">
        {#if matchingCommands.length > 0}
          <div class="slash-popup card" role="listbox" aria-label="Slash commands">
            {#each matchingCommands as cmd, idx (cmd.name)}
              <button
                type="button"
                class="slash-item"
                class:active={idx === cmdIndex}
                role="option"
                aria-selected={idx === cmdIndex}
                onmouseenter={() => (cmdIndex = idx)}
                onclick={() => executePickedCommand(cmd)}
              >
                <span class="slash-left">
                  <span class="mono slash-name">{cmd.usage}</span>
                  {#if cmd.source}
                    <span class="badge mono cmd-src">{cmd.source}</span>
                  {/if}
                </span>
                <span class="faint small ellipsis slash-desc">{cmd.desc}</span>
              </button>
            {/each}
          </div>
        {:else if mentionMatch && mentionItems.length > 0}
          <div class="slash-popup mention-popup card" role="listbox" aria-label="Mention suggestions">
            {#each mentionItems as item, idx (item.kind + ':' + item.value)}
              <button
                type="button"
                class="slash-item"
                class:active={idx === mentionIndex}
                role="option"
                aria-selected={idx === mentionIndex}
                onmouseenter={() => (mentionIndex = idx)}
                onclick={() => insertMention(item)}
              >
                <span class="slash-left ellipsis">
                  <AtSign size={11} class="faint" aria-hidden="true" />
                  <span class="mono slash-name ellipsis">{item.label}</span>
                  <span class="badge mono cmd-src">{item.kind}</span>
                </span>
                {#if item.detail}
                  <span class="faint small ellipsis slash-desc">{item.detail}</span>
                {/if}
              </button>
            {/each}
          </div>
        {/if}

        {#if attachments.length > 0}
          <div class="att-list">
            {#each attachments as att, idx (att.path + idx)}
              {#if att.kind === 'image' && att.previewUrl}
                <div class="att-thumb">
                  <button
                    type="button"
                    class="thumb-open"
                    title="Preview {att.name}"
                    onclick={() =>
                      onopenmedia?.({ url: att.previewUrl!, path: att.path, alt: att.name, kind: 'image' })}
                  >
                    <img src={att.previewUrl} alt={att.name} />
                  </button>
                  <span class="att-meta mono ellipsis" title={att.name}>
                    {#if att.imageIndex}#{att.imageIndex} · {/if}{att.name}{#if att.size > 0} · {formatFileSize(att.size)}{/if}
                  </span>
                  <button
                    type="button"
                    class="att-rm thumb-rm"
                    aria-label="Remove {att.name}"
                    onclick={() => removeAttachment(idx)}
                  >
                    <X size={11} />
                  </button>
                </div>
              {:else if att.kind === 'video' && att.previewUrl}
                <div class="att-thumb video">
                  <button
                    type="button"
                    class="thumb-open"
                    title="Preview video {att.name}"
                    onclick={() =>
                      onopenmedia?.({ url: att.previewUrl!, path: att.path, alt: att.name, kind: 'video' })}
                  >
                    <!-- svelte-ignore a11y_media_has_caption -->
                    <video src={att.previewUrl} muted preload="metadata" playsinline></video>
                    <span class="vid-badge"><Film size={11} aria-hidden="true" /></span>
                  </button>
                  <span class="att-meta mono ellipsis" title={att.name}>
                    {att.name}{#if att.size > 0} · {formatFileSize(att.size)}{/if}
                  </span>
                  <button
                    type="button"
                    class="att-rm thumb-rm"
                    aria-label="Remove {att.name}"
                    onclick={() => removeAttachment(idx)}
                  >
                    <X size={11} />
                  </button>
                </div>
              {:else}
                <span class="att-chip mono">
                  <Paperclip size={11} aria-hidden="true" />
                  <span class="ellipsis">{att.name}</span>
                  {#if att.size > 0}<span class="faint">{formatFileSize(att.size)}</span>{/if}
                  <button
                    type="button"
                    class="att-rm"
                    aria-label="Remove {att.name}"
                    onclick={() => removeAttachment(idx)}
                  >
                    <X size={11} />
                  </button>
                </span>
              {/if}
            {/each}
          </div>
        {/if}

        <div class="prompt-input-wrap">
          <textarea
            bind:this={textareaEl}
            class="prompt-input"
            rows="1"
            bind:value={draft}
            {disabled}
            placeholder={showGhost ? '' : 'Ask anything, @ to mention files, or / for commands…'}
            aria-label="Prompt input"
            oninput={syncCaret}
            onclick={syncCaret}
            onkeyup={syncCaret}
            onkeydown={onKeydown}
            onpaste={onPaste}
          ></textarea>
          {#if showGhost && ghostSuggestion}
            <div class="ghost-overlay" aria-hidden="true">
              <span class="ghost-text">{ghostSuggestion}</span>
              <button
                type="button"
                class="ghost-tab-chip mono"
                tabindex="-1"
                onclick={acceptGhostSuggestion}
              >
                Tab
              </button>
            </div>
          {/if}
        </div>

        <div class="composer-bar">
          <div class="bar-left">
            <button
              type="button"
              class="ctrl-pill model-pill"
              {disabled}
              aria-expanded={activePopup?.kind === 'model'}
              title="Switch model or provider (Ctrl+M / /model)"
              onclick={() => onpopupchange(activePopup?.kind === 'model' ? null : { kind: 'model' })}
            >
              <Sparkles size={12} aria-hidden="true" />
              <span class="ellipsis">{modelDisplayName}</span>
              <ChevronDown size={12} class="faint" aria-hidden="true" />
            </button>

            {#if showEffortControl}
              <button
                type="button"
                class="ctrl-pill"
                {disabled}
                title="Cycle reasoning effort (/effort)"
                onclick={cycleEffort}
              >
                <Gauge size={12} aria-hidden="true" />
                <span>{effortLabel(stream.effort)}</span>
              </button>
            {/if}

            <button
              type="button"
              class="ctrl-pill perm-pill"
              class:bypass={stream.permissionMode === 'bypass'}
              {disabled}
              title="{permissionLabel(stream.permissionMode)} (Shift+Tab)"
              onclick={cyclePermission}
            >
              <Shield size={12} aria-hidden="true" />
              <span class="ellipsis">{compactPermissionLabel(stream.permissionMode)}</span>
            </button>

            {#if stream.capabilities?.supports_code_mode !== false}
              <button
                type="button"
                class="ctrl-pill code-pill"
                class:active={stream.codeMode}
                aria-pressed={stream.codeMode}
                {disabled}
                title={stream.codeMode
                  ? 'Code Mode on: JS REPL tool batching (/codemode)'
                  : 'Enable Code Mode: JS REPL tool batching (/codemode)'}
                onclick={toggleCodeMode}
              >
                <Code2 size={12} aria-hidden="true" />
                <span>Code{stream.codeMode ? ' on' : ''}</span>
              </button>
            {/if}
          </div>

          <div class="bar-right">
            {@render ctxMeter()}

            {@render quotaPill()}

            <input
              bind:this={fileInputEl}
              type="file"
              multiple
              class="sr-only"
              onchange={(e) => {
                const fl = e.currentTarget.files;
                if (fl && fl.length > 0) void uploadFiles(Array.from(fl));
                e.currentTarget.value = '';
              }}
            />
            {#if uiPrefs.voiceEngine !== 'off'}
              {@const voiceBusy = dictation.phase === 'loading-model' || dictation.phase === 'transcribing'}
              {@const voiceRecording = dictation.phase === 'recording'}
              {#if voiceBusy && dictation.statusLabel}
                <span class="voice-status" role="status" aria-live="polite">{dictation.statusLabel}</span>
              {/if}
              <button
                type="button"
                class="icon-btn sm mic-btn"
                class:recording={voiceRecording}
                class:busy={voiceBusy}
                title={voiceRecording
                  ? 'Stop voice dictation'
                  : voiceBusy
                    ? dictation.statusLabel
                    : 'Voice dictation'}
                aria-label={voiceRecording
                  ? 'Stop voice dictation'
                  : voiceBusy
                    ? dictation.statusLabel
                    : 'Voice dictation'}
                aria-pressed={voiceRecording}
                disabled={disabled || voiceBusy}
                onclick={() => {
                  if (!disabled) dictation.toggle();
                }}
              >
                {#if voiceRecording}
                  <span class="mic-dot" aria-hidden="true"></span>
                  <MicOff size={14} />
                  <span class="mic-timer">{formatElapsed(dictation.elapsedSecs)}</span>
                {:else}
                  <Mic size={14} />
                {/if}
              </button>
            {/if}
            <button
              type="button"
              class="icon-btn sm"
              title="Attach files"
              aria-label="Attach files"
              disabled={disabled || uploading}
              onclick={() => fileInputEl?.click()}
            >
              <Paperclip size={14} />
            </button>

            {#if runningSubagentsTotal > 0}
              <span
                class="agents-running-note"
                title="{runningSubagentsTotal} {runningSubagentsTotal === 1 ? 'agent' : 'agents'} running"
              >
                {runningSubagentsTotal} {runningSubagentsTotal === 1 ? 'agent' : 'agents'}<span class="agents-running-suffix">&nbsp;running</span>
              </span>
            {/if}

            {#if stream.isWorking}
              <button
                type="button"
                class="btn sm danger stop-btn"
                title="Cancel active turn"
                aria-label="Cancel active turn"
                disabled={!app.control || stream.readonly}
                onclick={() => stream.cancelTurn()}
              >
                <Square size={10} fill="currentColor" aria-hidden="true" />
                <span>Stop</span>
              </button>
              <button
                type="button"
                class="btn sm steer-btn"
                title="Steer current turn without restarting ({isMac ? '⌘' : 'Ctrl+'}Enter)"
                aria-label="Steer current turn"
                disabled={disabled || (!draft.trim() && attachments.length === 0)}
                onclick={() => submit(true)}
              >
                <CornerDownRight size={12} aria-hidden="true" />
                <span>Steer</span>
              </button>
            {/if}

            <button
              type="button"
              class="btn sm primary send-btn"
              title={uiPrefs.sendKey === 'mod-enter'
                ? stream.isWorking
                  ? `Click to queue · ${isMac ? '⌘' : 'Ctrl+'}Enter to steer`
                  : `Send prompt (${isMac ? '⌘' : 'Ctrl+'}Enter)`
                : stream.isWorking
                  ? `Enter to queue · ${isMac ? '⌘' : 'Ctrl+'}Enter to steer`
                  : 'Send prompt (Enter)'}
              disabled={disabled || (!draft.trim() && attachments.length === 0)}
              onclick={() => submit(false)}
            >
              <ArrowUp size={13} aria-hidden="true" />
              <span>{stream.isWorking ? 'Queue' : 'Send'}</span>
            </button>
          </div>
        </div>
      </div>
      {/if}
    </div>
    {/if}
  </div>
</div>

<style>
  .popup-anchor {
    position: relative;
  }
  .composer-shell {
    flex: none;
    background: var(--bg);
    padding: 0 var(--harness-pad-right, 20px) 14px var(--harness-pad-left, 28px);
    display: flex;
    flex-direction: column;
  }
  .composer-inner {
    width: 100%;
    max-width: var(--harness-content-max-w, 1120px);
    margin: var(--harness-content-margin, 0 auto 0 0);
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .composer-shell.drag-over .prompt-frame {
    background: color-mix(in srgb, var(--focus) 7%, var(--panel-2));
    border-color: var(--focus);
  }
  .quota-warn-banner {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 5px 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--panel);
    box-shadow: var(--shadow);
    min-width: 0;
  }
  .quota-warn-banner.tone-warn {
    border-color: color-mix(in srgb, var(--warn) 45%, var(--border));
    background: var(--waiting-bg);
    color: var(--warn);
  }
  .quota-warn-banner.tone-crit {
    border-color: color-mix(in srgb, var(--failed) 50%, var(--border));
    background: var(--failed-bg);
    color: var(--failed);
  }
  .quota-warn-banner :global(.quota-warn-icon) {
    flex: none;
  }
  .quota-warn-text {
    font-weight: 500;
    min-width: 0;
  }
  .quota-warn-btn {
    flex: none;
    height: 22px;
    padding: 0 8px;
    font-size: 11px;
    color: inherit;
    border-color: color-mix(in srgb, currentColor 32%, transparent);
  }
  .quota-warn-btn:hover {
    background: color-mix(in srgb, currentColor 12%, transparent);
    border-color: color-mix(in srgb, currentColor 50%, transparent);
  }

  .shells-bar {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel);
  }
  .shells-bar.running {
    border-color: color-mix(in srgb, var(--working) 34%, var(--border));
    background: var(--working-bg);
  }
  .shells-bar-btn {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 7px;
    padding: 5px 9px;
    background: transparent;
    border: 0;
    color: var(--text);
    cursor: pointer;
    text-align: left;
    min-width: 0;
  }
  .shells-bar-btn:hover {
    background: color-mix(in srgb, var(--text) 4%, transparent);
  }
  .shells-bar-btn :global(.shells-icon) {
    color: var(--text-2);
    flex: none;
  }
  .shells-bar.running .shells-bar-btn :global(.shells-icon) {
    color: var(--working);
  }
  .shells-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--working);
    flex: none;
  }
  .shells-dot.pulse {
    animation: shells-pulse 1.6s ease-in-out infinite;
  }
  @keyframes shells-pulse {
    0%, 100% { opacity: 1; }
    50% { opacity: 0.35; }
  }
  .shells-count {
    font-weight: 600;
    color: var(--text);
    flex: none;
  }
  .shells-bar.running .shells-count {
    color: var(--working);
  }
  .shells-preview {
    flex: 1 1 0;
    min-width: 0;
    color: var(--text-2);
  }
  .shells-hint {
    color: var(--text-3);
    flex: none;
  }

  .loop-list {
    display: grid;
    gap: 4px;
    padding: 6px 8px;
    border: 1px solid color-mix(in srgb, var(--working) 30%, var(--border));
    border-radius: var(--radius-sm);
    background: var(--working-bg);
  }
  .loop-row {
    display: flex;
    align-items: center;
    gap: 7px;
    min-width: 0;
  }
  .loop-row :global(.loop-icon) {
    color: var(--working);
    flex: none;
  }
  .loop-cadence {
    color: var(--working);
    font-weight: 600;
    flex: none;
  }
  .loop-prompt {
    flex: 1;
    min-width: 0;
    color: var(--text);
  }
  .loop-stop {
    height: 22px;
    padding: 0 6px;
    font-size: 11px;
    flex: none;
  }
  .tiny {
    font-size: 11px;
  }
  .queue-list {
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding: 6px 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--panel);
    box-shadow: var(--shadow);
  }
  .queue-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
  }
  .queue-tag {
    font-weight: 600;
    color: var(--working);
    flex: none;
  }
  .queue-row {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    padding: 2px 0;
    border-top: 1px solid var(--hairline-soft);
  }
  .queue-idx {
    flex: none;
    color: var(--text-3);
    font-size: 11px;
    min-width: 20px;
  }
  .queue-text {
    flex: 1 1 0;
    min-width: 0;
    color: var(--text-2);
  }
  .queue-actions {
    display: inline-flex;
    align-items: center;
    gap: 2px;
    flex: none;
  }
  .queue-act {
    height: 22px;
    padding: 0 6px;
    font-size: 11px;
    gap: 3px;
  }
  .ended-bar {
    position: relative;
    container-type: inline-size;
    container-name: composer;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
    padding: 10px 14px;
    border: 1px solid var(--border);
    border-radius: 10px;
    background: var(--panel-2);
    box-shadow: var(--shadow);
  }
  .ended-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }

  .prompt-frame {
    position: relative;
    container-type: inline-size;
    container-name: composer;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    padding: 10px 12px 8px;
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 6px;
    background: var(--panel);
    box-shadow: 0 2px 10px rgb(0 0 0 / 0.08);
    transition:
      border-color 0.14s ease,
      box-shadow 0.14s ease;
  }
  .prompt-frame:focus-within {
    border-color: color-mix(in srgb, var(--focus) 55%, var(--border-strong));
    box-shadow:
      0 2px 12px rgb(0 0 0 / 0.1),
      0 0 0 2px color-mix(in srgb, var(--focus) 14%, transparent);
  }
  .slash-popup {
    position: absolute;
    left: 0;
    right: 0;
    bottom: calc(100% + 8px);
    z-index: 40;
    max-width: 520px;
    max-height: 260px;
    overflow: auto;
    padding: 4px;
    background: color-mix(in srgb, var(--panel) 95%, transparent);
    backdrop-filter: blur(14px);
    -webkit-backdrop-filter: blur(14px);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-lg);
  }
  .slash-item {
    width: 100%;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 5px 8px;
    border: 0;
    border-radius: var(--radius-xs);
    background: transparent;
    text-align: left;
    cursor: pointer;
    font-size: 12.5px;
  }
  .slash-item.active,
  .slash-item:hover {
    background: var(--selected);
  }
  .slash-left {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    flex: 0 1 auto;
    max-width: 58%;
    overflow: hidden;
  }
  .slash-name {
    font-weight: 600;
    color: var(--text);
    white-space: nowrap;
    flex: 0 1 auto;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .cmd-src {
    font-size: 10px;
    padding: 0 5px;
    height: 16px;
    line-height: 16px;
    flex: none;
    max-width: 120px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .slash-desc {
    flex: 1 1 0;
    min-width: 0;
    text-align: right;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .mic-btn.recording {
    width: auto;
    padding: 0 7px;
    gap: 5px;
    color: var(--accent);
    background: var(--accent-soft);
    border-color: color-mix(in srgb, var(--accent) 45%, var(--border));
  }
  .mic-btn.busy {
    opacity: 0.65;
  }
  .mic-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--danger, #e5484d);
    flex: none;
    animation: pulse 1.2s ease-in-out infinite;
  }
  .mic-timer {
    font-family: var(--mono);
    font-size: 11px;
    font-variant-numeric: tabular-nums;
    line-height: 1;
  }
  .voice-status {
    display: inline-flex;
    align-items: center;
    padding: 2px 6px;
    border-radius: var(--radius-xs);
    border: 1px solid var(--border);
    background: var(--panel);
    color: var(--muted);
    font-size: 11px;
    line-height: 1.3;
    white-space: nowrap;
  }

  .att-list {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .att-chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    max-width: 220px;
    padding: 2px 6px;
    border-radius: var(--radius-xs);
    border: 1px solid var(--border-strong);
    background: var(--panel);
    font-size: 11.5px;
  }
  .att-rm {
    display: inline-grid;
    place-items: center;
    border: 0;
    background: transparent;
    padding: 0;
    cursor: pointer;
    color: var(--text-3);
  }
  .att-rm:hover {
    color: var(--text);
  }
  .att-thumb {
    position: relative;
    display: flex;
    flex-direction: column;
    width: 112px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel);
    overflow: hidden;
  }
  .thumb-open {
    position: relative;
    display: block;
    padding: 0;
    border: 0;
    background: #000;
    height: 68px;
    width: 100%;
    cursor: zoom-in;
    overflow: hidden;
  }
  .thumb-open img,
  .thumb-open video {
    display: block;
    width: 100%;
    height: 100%;
    object-fit: cover;
  }
  .vid-badge {
    position: absolute;
    left: 4px;
    bottom: 4px;
    display: inline-grid;
    place-items: center;
    width: 18px;
    height: 18px;
    border-radius: 4px;
    background: rgba(0, 0, 0, 0.72);
    color: #fff;
  }
  .att-meta {
    padding: 2px 5px;
    font-size: 10px;
    color: var(--text-2);
    border-top: 1px solid var(--border);
  }
  .thumb-rm {
    position: absolute;
    top: 3px;
    right: 3px;
    width: 18px;
    height: 18px;
    border-radius: 50%;
    background: rgba(0, 0, 0, 0.72);
    color: #fff;
  }
  .thumb-rm:hover {
    background: var(--danger);
    color: #fff;
  }

  .prompt-input-wrap {
    position: relative;
    width: 100%;
    min-width: 0;
  }

  .prompt-input {
    width: 100%;
    min-width: 0;
    min-height: 28px;
    max-height: 200px;
    padding: 2px 2px 6px;
    border: 0;
    background: transparent;
    resize: none;
    outline: none;
    font-size: 14px;
    line-height: 1.5;
    color: var(--text);
  }
  .prompt-input::placeholder {
    color: var(--text-3);
  }

  .ghost-overlay {
    position: absolute;
    inset: 0;
    display: flex;
    align-items: flex-start;
    gap: 8px;
    padding: 2px 2px 6px;
    pointer-events: none;
    font-family: inherit;
    font-size: 14px;
    line-height: 1.5;
    overflow: hidden;
  }

  .ghost-text {
    color: var(--text-3);
    opacity: 0.65;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }

  .ghost-tab-chip {
    pointer-events: auto;
    flex: 0 0 auto;
    align-self: center;
    padding: 0 5px;
    border-radius: 4px;
    border: 1px solid var(--hairline-strong, var(--hairline));
    background: var(--surface-2, transparent);
    color: var(--text-3);
    font-size: 10px;
    line-height: 16px;
    cursor: pointer;
    opacity: 0.85;
  }
  .ghost-tab-chip:hover {
    color: var(--text);
    border-color: var(--text-3);
    opacity: 1;
  }

  .composer-bar {
    position: relative;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
    flex-wrap: wrap;
    min-width: 0;
    padding-top: 6px;
    border-top: 1px solid var(--hairline-soft);
  }
  .bar-left {
    display: flex;
    align-items: center;
    gap: 4px;
    flex: 1 1 auto;
    flex-wrap: wrap;
    min-width: 0;
  }
  .bar-right {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 4px;
    flex: 0 1 auto;
    min-width: 0;
    max-width: 100%;
    flex-wrap: wrap;
    margin-left: auto;
  }
  .ctrl-pill {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    flex: none;
    height: 26px;
    padding: 0 7px;
    border: 1px solid transparent;
    border-radius: var(--radius-sm);
    background: transparent;
    color: var(--text-2);
    font-size: 12px;
    font-weight: 500;
    cursor: pointer;
    max-width: 220px;
    overflow: hidden;
    white-space: nowrap;
    transition:
      background-color 0.12s ease,
      border-color 0.12s ease,
      color 0.12s ease;
  }
  .ctrl-pill:hover:not(:disabled) {
    background: var(--panel-2);
    border-color: var(--border);
    color: var(--text);
  }
  .ctrl-pill:disabled {
    opacity: 0.55;
    cursor: default;
  }
  .model-pill {
    flex: 0 1 auto;
    min-width: 60px;
    max-width: 165px;
    background: var(--panel-2);
    border-color: var(--border);
    color: var(--text);
  }
  .model-pill:hover:not(:disabled) {
    border-color: var(--border-strong);
    background: var(--panel-3);
  }
  .perm-pill.bypass {
    color: var(--accent);
    background: var(--accent-soft);
    border-color: color-mix(in srgb, var(--accent) 35%, var(--border));
    font-weight: 600;
  }
  .perm-pill.bypass:hover:not(:disabled) {
    border-color: color-mix(in srgb, var(--accent) 60%, var(--border));
    background: var(--accent-soft);
    color: var(--accent);
  }
  .code-pill.active {
    color: var(--accent);
    background: var(--accent-soft);
    border-color: color-mix(in srgb, var(--accent) 45%, var(--border));
    font-weight: 600;
  }
  .code-pill.active:hover:not(:disabled) {
    border-color: color-mix(in srgb, var(--accent) 65%, var(--border));
    background: var(--accent-soft);
    color: var(--accent);
  }

  .ctx-anchor {
    position: relative;
    display: inline-flex;
    align-items: center;
    flex: none;
  }
  .quota-anchor {
    position: relative;
    display: inline-flex;
    align-items: center;
    flex: 0 1 auto;
    min-width: 0;
    max-width: 100%;
  }
  .ctx-pill {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    flex: none;
    height: 28px;
    padding: 0 7px;
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    border: 1px solid var(--hairline-soft);
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease;
  }
  .ctx-pill:hover,
  .ctx-pill:focus-visible {
    border-color: var(--border-strong);
    background: var(--panel-3);
  }
  .ctx-track {
    width: 30px;
    height: 5px;
    border-radius: 999px;
    background: var(--panel-3);
    overflow: hidden;
    flex: none;
  }
  .ctx-fill {
    display: block;
    height: 100%;
    border-radius: 999px;
    background: var(--text-2);
    transition: width 0.2s ease;
  }
  .ctx-pill.tone-warn .ctx-fill {
    background: var(--waiting);
  }
  .ctx-pill.tone-crit .ctx-fill {
    background: var(--failed);
  }
  .ctx-num {
    font-size: 12px;
    font-weight: 500;
    color: var(--text-2);
    white-space: nowrap;
  }
  .ctx-pill.tone-warn .ctx-num {
    color: var(--waiting);
  }
  .ctx-pill.tone-crit .ctx-num {
    color: var(--failed);
  }

  .ctx-popover,
  .quota-popover {
    position: absolute;
    left: 50%;
    right: auto;
    bottom: calc(100% - 2px);
    padding-bottom: 10px;
    width: 268px;
    max-width: calc(100vw - 24px);
    z-index: 45;
    opacity: 0;
    visibility: hidden;
    pointer-events: none;
    transform: translateX(-50%) translateY(4px);
    transition:
      opacity 0.14s ease,
      transform 0.14s ease,
      visibility 0.14s ease;
  }
  .ended-bar .ctx-anchor,
  .ended-bar .quota-anchor {
    position: static;
  }
  .ended-bar .ctx-popover,
  .ended-bar .quota-popover {
    left: auto;
    right: 0;
    bottom: calc(100% - 2px);
    padding-bottom: 10px;
    max-width: 100%;
    transform: translateY(4px);
  }
  .ctx-anchor:hover .ctx-popover,
  .ctx-anchor:focus-within .ctx-popover,
  .quota-anchor:hover .quota-popover,
  .quota-anchor:focus-within .quota-popover {
    opacity: 1;
    visibility: visible;
    pointer-events: auto;
    transform: translateX(-50%) translateY(0);
  }
  .ended-bar .ctx-anchor:hover .ctx-popover,
  .ended-bar .ctx-anchor:focus-within .ctx-popover,
  .ended-bar .quota-anchor:hover .quota-popover,
  .ended-bar .quota-anchor:focus-within .quota-popover {
    transform: translateY(0);
  }
  .ctx-popover-card {
    background: var(--panel);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-lg);
    padding: 11px 12px;
    display: grid;
    gap: 9px;
  }
  .ctx-pop-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .ctx-pop-title {
    font-size: 12px;
    font-weight: 600;
    color: var(--text);
  }
  .ctx-pop-badge {
    font-size: 11.5px;
    font-weight: 600;
    padding: 1px 6px;
    border-radius: 999px;
    background: var(--panel-2);
    color: var(--text-2);
    border: 1px solid var(--hairline-soft);
  }
  .ctx-pop-badge.tone-warn {
    background: var(--waiting-bg);
    color: var(--waiting);
    border-color: color-mix(in srgb, var(--waiting) 35%, transparent);
  }
  .ctx-pop-badge.tone-crit {
    background: var(--failed-bg);
    color: var(--failed);
    border-color: color-mix(in srgb, var(--failed) 40%, transparent);
  }
  .ctx-pop-bar {
    width: 100%;
    height: 6px;
    border-radius: 999px;
    background: var(--panel-3);
    overflow: hidden;
  }
  .ctx-pop-bar-fill {
    display: block;
    height: 100%;
    border-radius: 999px;
    background: var(--text-2);
    transition: width 0.2s ease;
  }
  .ctx-pop-bar.tone-warn .ctx-pop-bar-fill {
    background: var(--waiting);
  }
  .ctx-pop-bar.tone-crit .ctx-pop-bar-fill {
    background: var(--failed);
  }
  .ctx-pop-summary {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    font-size: 11.5px;
    color: var(--text-2);
  }
  .ctx-pop-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 7px 10px;
    padding-top: 8px;
    border-top: 1px solid var(--hairline-soft);
  }
  .ctx-pop-metric {
    display: flex;
    flex-direction: column;
    gap: 1px;
    min-width: 0;
  }
  .ctx-pop-label {
    font-size: 10.5px;
    color: var(--text-3);
  }
  .ctx-pop-val {
    font-size: 11.5px;
    font-weight: 500;
    color: var(--text);
    min-width: 0;
  }
  .ctx-pop-sub {
    font-size: 10.5px;
    font-weight: 400;
    color: var(--text-3);
    margin-left: 2px;
  }
  .ctx-pop-foot {
    display: flex;
    align-items: center;
    gap: 6px;
    padding-top: 8px;
    border-top: 1px solid var(--hairline-soft);
  }
  .ctx-pop-btn {
    flex: 1 1 0;
    justify-content: center;
    height: 24px;
    padding: 0 8px;
    font-size: 11px;
    border-color: var(--border);
  }

  .quota-mini-pill {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 28px;
    padding: 0 7px;
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    border: 1px solid var(--hairline-soft);
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
    white-space: nowrap;
    flex: 0 1 auto;
    min-width: 0;
    max-width: 155px;
    overflow: hidden;
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease,
      color 0.12s ease;
  }
  .quota-mini-pill:hover {
    border-color: var(--border-strong);
    background: var(--panel-3);
    color: var(--text);
  }
  .quota-mini-track {
    width: 20px;
    height: 5px;
    border-radius: 999px;
    background: var(--panel-3);
    overflow: hidden;
    flex: none;
  }
  .quota-mini-fill {
    display: block;
    height: 100%;
    border-radius: 999px;
    background: var(--text-2);
    transition: width 0.2s ease;
  }
  .quota-mini-text {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    min-width: 0;
  }
  .quota-mini-pill.tone-warn {
    border-color: color-mix(in srgb, var(--warn) 45%, var(--border));
    background: var(--waiting-bg);
    color: var(--warn);
  }
  .quota-mini-pill.tone-warn .quota-mini-fill {
    background: var(--waiting);
  }
  .quota-mini-pill.tone-crit {
    border-color: color-mix(in srgb, var(--failed) 50%, var(--border));
    background: var(--failed-bg);
    color: var(--failed);
  }
  .quota-mini-pill.tone-crit .quota-mini-fill {
    background: var(--failed);
  }
  .quota-pop-windows {
    display: grid;
    gap: 8px;
  }
  .quota-pop-win {
    display: grid;
    gap: 4px;
  }
  .quota-pop-win-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    min-width: 0;
  }
  .quota-pop-win-label {
    font-size: 11.5px;
    color: var(--text-2);
    min-width: 0;
  }
  .quota-pop-win-pct {
    font-size: 11.5px;
    font-weight: 600;
    color: var(--text);
    flex: none;
  }
  .quota-pop-win-pct.tone-warn {
    color: var(--waiting);
  }
  .quota-pop-win-pct.tone-crit {
    color: var(--failed);
  }
  .quota-pop-reset {
    font-size: 10.5px;
  }
  .quota-pop-detail {
    font-size: 11px;
    line-height: 1.4;
    padding-top: 6px;
    border-top: 1px solid var(--hairline-soft);
    overflow-wrap: anywhere;
  }

  .bar-right :global(.icon-btn) {
    flex: none;
  }
  .agents-running-note {
    font-size: 11.5px;
    color: var(--text-3);
    white-space: nowrap;
    flex: none;
    margin-right: 2px;
  }
  .child-steer-wrap {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .child-steer-frame {
    display: flex;
    align-items: flex-end;
    gap: 8px;
    padding: 8px 8px 8px 12px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    background: var(--panel);
    box-shadow: 0 2px 10px rgb(0 0 0 / 0.08);
    transition:
      border-color 0.14s ease,
      box-shadow 0.14s ease;
  }
  .child-steer-frame:focus-within {
    border-color: color-mix(in srgb, var(--focus) 55%, var(--border-strong));
    box-shadow:
      0 2px 12px rgb(0 0 0 / 0.1),
      0 0 0 2px color-mix(in srgb, var(--focus) 14%, transparent);
  }
  .child-steer-input {
    flex: 1;
    min-width: 0;
    min-height: 24px;
    max-height: 160px;
    padding: 2px 0;
    border: 0;
    background: transparent;
    resize: none;
    outline: none;
    font-size: 13.5px;
    line-height: 1.45;
    color: var(--text);
  }
  .child-steer-input::placeholder {
    color: var(--text-3);
  }
  .child-steer-send {
    flex: none;
    width: 28px;
    height: 28px;
    padding: 0;
    border: 0;
    border-radius: var(--radius-sm);
    background: var(--primary);
    color: var(--on-primary);
    display: inline-grid;
    place-items: center;
    cursor: pointer;
    transition:
      background-color 0.12s ease,
      opacity 0.12s ease;
  }
  .child-steer-send:hover:not(:disabled) {
    background: var(--primary-hover);
  }
  .child-steer-send:disabled {
    opacity: 0.32;
    cursor: default;
  }
  .child-steer-hint {
    margin: 0;
    padding: 0 4px;
    font-size: 11.5px;
    color: var(--text-3);
  }
  .child-readonly-bar {
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 9px 14px;
    border: 1px solid var(--hairline-soft);
    border-radius: var(--radius);
    background: var(--panel-2);
  }
  .send-btn,
  .steer-btn,
  .stop-btn {
    flex: none;
    height: 28px;
    padding: 0 9px;
    border-radius: var(--radius-sm);
    font-size: 12px;
  }
  .steer-btn {
    border-color: color-mix(in srgb, var(--accent) 40%, var(--border));
    background: var(--accent-soft);
    color: var(--accent);
    font-weight: 500;
  }
  .steer-btn:hover:not(:disabled) {
    border-color: color-mix(in srgb, var(--accent) 65%, var(--border));
    background: color-mix(in srgb, var(--accent) 18%, var(--panel));
  }
  .steer-btn:disabled {
    opacity: 0.45;
  }

  .composer-shell.compact {
    padding: 0 8px 8px;
  }
  .composer-shell.compact .prompt-frame {
    padding: 7px 9px 6px;
    border-radius: 10px;
    gap: 4px;
  }
  .composer-shell.compact .prompt-input {
    font-size: 13px;
    min-height: 24px;
    max-height: 120px;
    padding: 1px 2px 4px;
  }
  .composer-shell.compact .ghost-overlay {
    font-size: 13px;
    padding: 1px 2px 4px;
  }
  .composer-shell.compact .composer-bar {
    padding-top: 4px;
    gap: 5px;
    flex-wrap: wrap;
  }
  .composer-shell.compact .bar-left {
    overflow: visible;
    flex-wrap: wrap;
  }
  .composer-shell.compact .ctrl-pill {
    height: 22px;
    padding: 0 7px;
    font-size: 11px;
    max-width: 150px;
    overflow: hidden;
  }
  .composer-shell.compact .slash-popup {
    max-height: min(200px, 44vh);
  }
  .composer-shell.compact .ctx-pill {
    height: 24px;
    padding: 0 7px;
    gap: 5px;
  }
  .composer-shell.compact .ctx-track {
    width: 42px;
    height: 5px;
  }
  .composer-shell.compact .quota-mini-pill {
    height: 22px;
    padding: 0 7px;
    font-size: 11px;
    border-radius: 999px;
    max-width: 150px;
  }
  .composer-shell.compact .quota-mini-track {
    display: none;
  }
  .composer-shell.compact .send-btn,
  .composer-shell.compact .steer-btn,
  .composer-shell.compact .stop-btn {
    height: 24px;
    padding: 0 9px;
    font-size: 11.5px;
  }

  @container composer (max-width: 960px) {
    .agents-running-suffix {
      display: none;
    }
  }

  @container composer (max-width: 900px) {
    .ctx-track {
      width: 24px;
    }
    .quota-mini-track {
      display: none;
    }
  }

  @container composer (max-width: 680px) {
    .ctrl-pill {
      padding: 0 6px;
      font-size: 11.5px;
    }
    .model-pill {
      max-width: 135px;
    }
  }

  @container composer (max-width: 580px) {
    .composer-shell:not(.compact) .steer-btn span,
    .composer-shell:not(.compact) .stop-btn span {
      display: none;
    }
    .composer-shell:not(.compact) .steer-btn,
    .composer-shell:not(.compact) .stop-btn {
      padding: 0 7px;
    }
    .composer-shell:not(.compact) .send-btn {
      padding: 0 8px;
    }
    .composer-shell:not(.compact) .ctrl-pill {
      padding: 0 5px;
    }
    .composer-shell:not(.compact) .quota-mini-pill {
      max-width: 115px;
    }
    .ctx-anchor,
    .quota-anchor {
      position: static;
    }
    .ctx-popover,
    .quota-popover {
      left: auto;
      right: 0;
      max-width: 100%;
      transform: translateY(4px);
    }
    .ctx-anchor:hover .ctx-popover,
    .ctx-anchor:focus-within .ctx-popover,
    .quota-anchor:hover .quota-popover,
    .quota-anchor:focus-within .quota-popover {
      transform: translateY(0);
    }
  }

  @container composer (max-width: 440px) {
    .composer-bar {
      flex-wrap: wrap;
    }
    .bar-left {
      overflow: visible;
      flex-wrap: wrap;
    }
    .bar-right {
      margin-left: auto;
    }
  }

  @media (max-width: 640px) {
    .composer-shell {
      padding: 0 10px 10px;
    }
  }
  @media (max-width: 440px) {
    .composer-bar {
      flex-wrap: wrap;
    }
    .bar-left {
      overflow: visible;
      flex-wrap: wrap;
    }
  }
</style>
