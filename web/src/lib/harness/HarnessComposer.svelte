<script lang="ts">
  import ArrowUp from '@lucide/svelte/icons/arrow-up';
  import AtSign from '@lucide/svelte/icons/at-sign';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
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
  import TriangleAlert from '@lucide/svelte/icons/triangle-alert';
  import X from '@lucide/svelte/icons/x';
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
  import { resumeSession, sessionOps } from '../manage';
  import { isMac } from '../prefs';
  import { canResume, isLive } from '../status';
  import { MAX_UPLOAD_BYTES, dropAction, pasteAction } from '../terminal/paste';
  import {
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
  import type { DrawerTab } from './HarnessHeader.svelte';
  import HelpPopup from './HelpPopup.svelte';
  import HooksPopup from './HooksPopup.svelte';
  import McpPopup from './McpPopup.svelte';
  import {
    formatFileSize,
    insertInlineToken,
    mediaKindFromMime,
    removeAndRenumberImageToken,
    type MediaKind,
  } from './media';
  import type { LightboxItem } from './MediaLightbox.svelte';
  import ModelPicker from './ModelPicker.svelte';
  import RewindPopup from './RewindPopup.svelte';
  import StatusPopup from './StatusPopup.svelte';
  import {
    EFFORT_ORDER,
    PERMISSION_ORDER,
    formatCost,
    formatTokens,
    nextEffort,
    nextPermissionMode,
    permissionLabel,
    type HarnessStreamStore,
  } from './stream.svelte';
  import {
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
    activePopup: ComposerPopup | null;
    onpopupchange: (popup: ComposerPopup | null) => void;
    ontoggledrawer: (tab: DrawerTab) => void;
    onopenmemory: () => void;
    ontoggleverbose: () => void;
    ontoggleterminal: () => void;
    ontoggleagents?: () => void;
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
    activePopup,
    onpopupchange,
    ontoggledrawer,
    onopenmemory,
    ontoggleverbose,
    ontoggleterminal,
    ontoggleagents,
    onopenmedia,
    onreverted,
    onrefreshoverview,
    onsent,
    onfiledrop,
  }: Props = $props();

  interface SpeechRecognitionResultItem {
    readonly transcript: string;
  }

  interface SpeechRecognitionResultLike {
    readonly isFinal: boolean;
    readonly length: number;
    readonly [index: number]: SpeechRecognitionResultItem | undefined;
  }

  interface SpeechRecognitionResultListLike {
    readonly length: number;
    readonly [index: number]: SpeechRecognitionResultLike | undefined;
  }

  interface SpeechRecognitionEventLike {
    readonly resultIndex: number;
    readonly results: SpeechRecognitionResultListLike;
  }

  interface SpeechRecognitionLike {
    continuous: boolean;
    interimResults: boolean;
    lang: string;
    onresult: ((ev: SpeechRecognitionEventLike) => void) | null;
    onerror: (() => void) | null;
    onend: (() => void) | null;
    start(): void;
    stop(): void;
  }

  type SpeechRecognitionCtor = new () => SpeechRecognitionLike;

  function getSpeechRecognitionCtor(): SpeechRecognitionCtor | null {
    if (typeof window === 'undefined') return null;
    const raw: unknown =
      Reflect.get(window, 'SpeechRecognition') ?? Reflect.get(window, 'webkitSpeechRecognition');
    return typeof raw === 'function' ? (raw as SpeechRecognitionCtor) : null;
  }

  const speechCtor = getSpeechRecognitionCtor();

  interface ComposerAttachment {
    name: string;
    path: string;
    kind: MediaKind;
    size: number;
    previewUrl: string | null;
    imageIndex?: number;
  }

  let draft = $state('');
  let caretPos = $state(0);
  let attachments: ComposerAttachment[] = $state([]);
  let nextImageIndex = $state(1);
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

  // Voice dictation state
  let listening = $state(false);
  let recognition: SpeechRecognitionLike | null = null;

  function revokeAttachments(list: readonly ComposerAttachment[]): void {
    for (const a of list) {
      if (a.previewUrl) URL.revokeObjectURL(a.previewUrl);
    }
  }

  $effect(() => {
    return () => {
      revokeAttachments(attachments);
      if (recognition) {
        recognition.stop();
        recognition = null;
      }
    };
  });

  async function refreshCommands(): Promise<void> {
    try {
      customCommands = await api.sessions.commands(session.id);
    } catch {
      // Older or remote daemons may not expose /commands yet.
    }
  }

  // Load custom slash commands / skills for the active session.
  $effect(() => {
    const sid = session.id;
    let cancelled = false;
    customCommands = [];
    api.sessions
      .commands(sid)
      .then((list) => {
        if (!cancelled) customCommands = list;
      })
      .catch(() => {
        // Older or remote daemons may not expose /commands yet.
      });
    return () => {
      cancelled = true;
    };
  });

  const live = $derived(isLive(stream.status));
  const disabled = $derived(!app.control || stream.readonly || !live);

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
  const highestQuotaWindow: QuotaWindow | null = $derived.by(() => {
    if (!activeQuota) return null;
    const windows = selectQuotaWindows(activeQuota, activeModelId);
    if (windows.length === 0) return null;
    let best: QuotaWindow | null = null;
    for (const w of windows) {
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

  $effect(() => {
    const match = mentionMatch;
    const sid = session.id;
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

  function toggleVoice(): void {
    if (!speechCtor || disabled) return;
    if (listening && recognition) {
      recognition.stop();
      recognition = null;
      listening = false;
      return;
    }
    try {
      const rec = new speechCtor();
      rec.continuous = true;
      rec.interimResults = false;
      rec.lang = navigator.language || 'en-US';
      rec.onresult = (ev: SpeechRecognitionEventLike) => {
        let spoken = '';
        for (let i = ev.resultIndex; i < ev.results.length; i++) {
          const res = ev.results[i];
          if (res?.isFinal && res[0]?.transcript) {
            spoken += res[0].transcript;
          }
        }
        const cleaned = spoken.trim();
        if (cleaned) {
          const sep = draft.length > 0 && !/\s$/.test(draft) ? ' ' : '';
          draft = `${draft}${sep}${cleaned}`;
          caretPos = draft.length;
        }
      };
      rec.onerror = () => {
        listening = false;
        recognition = null;
      };
      rec.onend = () => {
        listening = false;
        recognition = null;
      };
      recognition = rec;
      listening = true;
      rec.start();
    } catch (e) {
      listening = false;
      recognition = null;
      app.toast(`Could not start voice dictation: ${errorMessage(e)}`);
    }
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
  const activeModelSpec: ModelSpec | undefined = $derived.by(() => {
    const pid = stream.providerId || session.provider_id;
    const mid = stream.modelId || session.model_id;
    if (!overview || !mid) return undefined;
    for (const p of overview.providers) {
      if (pid && p.id !== pid) continue;
      const found = p.models.find((m) => m.model_id === mid);
      if (found) return found;
    }
    return undefined;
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

  function compactPermissionLabel(mode: PermissionMode): string {
    switch (mode) {
      case 'bypass':
        return 'bypass';
      case 'auto_edit':
        return 'auto edit';
      case 'plan':
        return 'plan';
      case 'ask':
        return 'ask';
    }
  }

  function runSlashCommand(raw: string): boolean {
    const { cmd, arg } = parseSlashInput(raw);

    switch (cmd) {
      case '/mcp':
        onpopupchange({ kind: 'mcp' });
        return true;
      case '/hooks':
        onpopupchange({ kind: 'hooks' });
        return true;
      case '/loop':
      case '/loops': {
        const parsed = parseLoopCommandArg(arg);
        if (!parsed) {
          app.toast('Usage: /loop [interval] <prompt> · /loop list · /loop stop [id|all]');
          return true;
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
          return true;
        }
        if (parsed.action === 'stop') {
          stream.cancelLoop(parsed.loopId ?? null);
          app.toast(parsed.loopId ? 'Stopped loop' : 'Stopped all loops', 'info');
          return true;
        }
        if (parsed.prompt) {
          stream.createLoop(parsed.intervalSecs ?? 600, parsed.prompt);
          app.toast(
            `Loop started (every ${formatLoopInterval(parsed.intervalSecs ?? 600)}): ${parsed.prompt.slice(0, 60)}`,
            'info',
          );
          onsent?.();
        }
        return true;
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
            stream.switchModel(exact.pid, exact.mid);
            app.toast(`Switched model to ${exact.name}`, 'info');
            return true;
          }
          if (matches.length === 1 && matches[0]) {
            stream.switchModel(matches[0].pid, matches[0].mid);
            app.toast(`Switched model to ${matches[0].name}`, 'info');
            return true;
          }
        }
        onpopupchange({ kind: 'model', query: arg || undefined });
        return true;
      }
      case '/status':
        onpopupchange({ kind: 'status', tab: 'overview' });
        return true;
      case '/cost':
      case '/usage':
      case '/context':
        onpopupchange({ kind: 'status', tab: 'cost' });
        return true;
      case '/skills':
      case '/commands':
        onpopupchange({ kind: 'commands' });
        return true;
      case '/help':
        onpopupchange({ kind: 'help' });
        return true;
      case '/rewind': {
        if (arg) {
          if (!/^\d+$/.test(arg)) {
            app.toast('Usage: /rewind [turn_number]');
            return true;
          }
          const parsed = Number.parseInt(arg, 10);
          if (!Number.isInteger(parsed) || parsed < 0) {
            app.toast('Usage: /rewind [turn_number]');
            return true;
          }
          void rewindFromSlash(parsed);
          return true;
        }
        onpopupchange({ kind: 'rewind' });
        return true;
      }
      case '/effort': {
        if (arg) {
          const lower = arg.toLowerCase();
          if (!(EFFORT_ORDER as readonly string[]).includes(lower)) {
            app.toast(`Unknown effort "${arg}". Use: ${EFFORT_ORDER.join(', ')}`);
            return true;
          }
          const target = lower as EffortLevel;
          stream.setEffort(target);
          app.toast(`Reasoning effort: ${target}`, 'info');
          return true;
        }
        const target = nextEffort(stream.effort, activeModelSpec?.effort_levels);
        stream.setEffort(target);
        app.toast(`Reasoning effort: ${target}`, 'info');
        return true;
      }
      case '/mode':
      case '/permissions': {
        if (arg) {
          const lower = arg.toLowerCase();
          if (!(PERMISSION_ORDER as readonly string[]).includes(lower)) {
            app.toast(`Unknown mode "${arg}". Use: ${PERMISSION_ORDER.join(', ')}`);
            return true;
          }
          const target = lower as PermissionMode;
          stream.setPermissionMode(target);
          app.toast(`Permission mode: ${permissionLabel(target)}`, 'info');
          return true;
        }
        const target = nextPermissionMode(stream.permissionMode);
        stream.setPermissionMode(target);
        app.toast(`Permission mode: ${permissionLabel(target)}`, 'info');
        return true;
      }
      case '/plan': {
        const next: PermissionMode = stream.permissionMode === 'plan' ? 'ask' : 'plan';
        stream.setPermissionMode(next);
        app.toast(`Permission mode: ${permissionLabel(next)}`, 'info');
        return true;
      }
      case '/compact':
        stream.compact(arg || null);
        app.toast('Compacting conversation context…', 'info');
        return true;
      case '/verbose':
        ontoggleverbose();
        return true;
      case '/review':
      case '/diff':
        ontoggledrawer('review');
        return true;
      case '/audit':
        ontoggledrawer('audit');
        return true;
      case '/board':
        ontoggledrawer('board');
        return true;
      case '/details':
        ontoggledrawer('details');
        return true;
      case '/memory':
        onopenmemory();
        return true;
      case '/agents':
        ontoggleagents?.();
        return true;
      case '/terminal':
        ontoggleterminal();
        return true;
      case '/fork':
        sessionOps.fork(session);
        return true;
      case '/new':
        app.openNewSession(session.project_id, session.machine_id);
        return true;
      case '/rename':
        if (arg) void renameFromSlash(arg);
        else sessionOps.rename(session);
        return true;
      case '/export': {
        const fmt = arg.toLowerCase();
        if (!fmt || fmt === 'md' || fmt === 'markdown') {
          sessionOps.exportTranscript(session, 'markdown');
        } else if (fmt === 'json') {
          sessionOps.exportTranscript(session, 'json');
        } else {
          app.toast('Usage: /export [md|json]');
        }
        return true;
      }
      case '/cancel':
        if (stream.isWorking) {
          stream.cancelTurn();
          app.toast('Cancelling active turn…', 'info');
        } else {
          app.toast('No active turn to cancel.', 'info');
        }
        return true;
      case '/stop':
        sessionOps.stop(session);
        return true;
      case '/clear':
        stream.clearLocalView();
        app.toast('Cleared viewport (history preserved on reload)', 'info');
        return true;
      default: {
        const custom = customCommands.find((c) => {
          const rawName = c.name.trim();
          const normalized = (rawName.startsWith('/') ? rawName : `/${rawName}`).toLowerCase();
          return normalized === cmd;
        });
        if (!custom) return false;
        const expanded = custom.prompt.includes('$ARGUMENTS')
          ? custom.prompt.replaceAll('$ARGUMENTS', arg)
          : arg
            ? `${custom.prompt}\n\n${arg}`
            : custom.prompt;
        if (stream.sendPrompt(expanded, [], 'queue')) {
          onsent?.();
          return true;
        }
        return false;
      }
    }
  }

  function executePickedCommand(cmd: SlashCommand): void {
    if (commandNeedsArg(cmd)) {
      draft = `${cmd.name} `;
      caretPos = draft.length;
    } else {
      draft = '';
      runSlashCommand(cmd.name);
    }
    textareaEl?.focus();
  }

  function submit(steer = false): void {
    if (disabled) return;
    const text = draft.trim();
    if (!text && attachments.length === 0) return;

    if (text.startsWith('/') && attachments.length === 0) {
      if (runSlashCommand(text)) {
        draft = '';
        return;
      }
    }

    const paths = attachments.map((a) => a.path);
    const mode = steer ? 'steer' : 'queue';
    if (stream.sendPrompt(text, paths, mode)) {
      draft = '';
      caretPos = 0;
      revokeAttachments(attachments);
      attachments = [];
      nextImageIndex = 1;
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
          const uploaded = await api.sessions.upload(session.id, file);
          const kind = mediaKindFromMime(file.type, displayName);
          const previewUrl =
            kind === 'image' || kind === 'video' ? URL.createObjectURL(file) : null;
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
        } catch (e) {
          app.toast(`Could not upload ${displayName}: ${errorMessage(e)}`);
        }
      }
    } finally {
      uploading = false;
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
  }

  function onPaste(e: ClipboardEvent): void {
    const action = pasteAction(e.clipboardData);
    if (action.kind !== 'upload') return;
    e.preventDefault();
    void uploadFiles(action.files, action.folders);
  }

  function onDragOver(e: DragEvent): void {
    if (!e.dataTransfer?.types.includes('Files')) return;
    e.preventDefault();
    dragOver = true;
    e.dataTransfer.dropEffect = disabled ? 'none' : 'copy';
  }

  function onDrop(e: DragEvent): void {
    dragOver = false;
    const action = dropAction(e.dataTransfer);
    if (action.kind !== 'upload') return;
    e.preventDefault();
    e.stopPropagation();
    onfiledrop?.();
    void uploadFiles(action.files, action.folders);
  }

  function cycleEffort(): void {
    if (disabled) return;
    stream.setEffort(nextEffort(stream.effort, activeModelSpec?.effort_levels));
  }

  function cyclePermission(): void {
    if (disabled) return;
    stream.setPermissionMode(nextPermissionMode(stream.permissionMode));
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
            {#if compact && activeQuotaLabel}
              <button
                type="button"
                class="quota-mini-pill tone-{activeQuotaTone}"
                title={activeQuotaTooltip}
                onclick={() => onpopupchange({ kind: 'status', tab: 'cost' })}
              >
                <Gauge size={11} aria-hidden="true" />
                <span class="num">{activeQuotaLabel}</span>
              </button>
            {/if}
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

        <textarea
          bind:this={textareaEl}
          class="prompt-input"
          rows="1"
          bind:value={draft}
          {disabled}
          placeholder="Ask anything, @ to mention files, or / for commands…"
          aria-label="Prompt input"
          oninput={syncCaret}
          onclick={syncCaret}
          onkeyup={syncCaret}
          onkeydown={onKeydown}
          onpaste={onPaste}
        ></textarea>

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

            <button
              type="button"
              class="ctrl-pill"
              {disabled}
              title="Cycle reasoning effort (/effort)"
              onclick={cycleEffort}
            >
              <Gauge size={12} aria-hidden="true" />
              <span>{stream.effort}</span>
            </button>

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
          </div>

          <div class="bar-right">
            {@render ctxMeter()}

            {#if compact && activeQuotaLabel}
              <button
                type="button"
                class="quota-mini-pill tone-{activeQuotaTone}"
                title={activeQuotaTooltip}
                onclick={() => onpopupchange({ kind: 'status', tab: 'cost' })}
              >
                <Gauge size={11} aria-hidden="true" />
                <span class="num">{activeQuotaLabel}</span>
              </button>
            {/if}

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
            {#if speechCtor}
              <button
                type="button"
                class="icon-btn sm mic-btn"
                class:listening
                title={listening ? 'Stop voice dictation' : 'Voice dictation'}
                aria-label={listening ? 'Stop voice dictation' : 'Voice dictation'}
                aria-pressed={listening}
                {disabled}
                onclick={toggleVoice}
              >
                {#if listening}<MicOff size={14} />{:else}<Mic size={14} />{/if}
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

            {#if stream.isWorking}
              <button
                type="button"
                class="btn sm danger stop-btn"
                title="Cancel active turn"
                disabled={!app.control || stream.readonly}
                onclick={() => stream.cancelTurn()}
              >
                <Square size={10} fill="currentColor" aria-hidden="true" />Stop
              </button>
              <button
                type="button"
                class="btn sm steer-btn"
                title="Steer current turn without restarting ({isMac ? '⌘' : 'Ctrl+'}Enter)"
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
              title={stream.isWorking ? `Enter to queue · ${isMac ? '⌘' : 'Ctrl+'}Enter to steer` : 'Send prompt (Enter)'}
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
  </div>
</div>

<style>
  .popup-anchor {
    position: relative;
  }
  .composer-shell {
    flex: none;
    background: var(--bg);
    padding: 0 20px 14px;
    display: flex;
    flex-direction: column;
  }
  .composer-inner {
    width: 100%;
    max-width: 880px;
    margin: 0 auto;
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
  .mic-btn.listening {
    color: var(--accent);
    background: var(--accent-soft);
    border-color: color-mix(in srgb, var(--accent) 45%, var(--border));
    animation: pulse 1.2s ease-in-out infinite;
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

  .composer-bar {
    position: relative;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
    flex-wrap: nowrap;
    min-width: 0;
    padding-top: 6px;
    border-top: 1px solid var(--hairline-soft);
  }
  .bar-left {
    display: flex;
    align-items: center;
    gap: 4px;
    flex: 1 1 auto;
    flex-wrap: nowrap;
    min-width: 0;
    overflow: hidden;
  }
  .bar-right {
    display: flex;
    align-items: center;
    gap: 5px;
    flex: 0 0 auto;
    flex-wrap: nowrap;
  }
  .ctrl-pill {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    flex: none;
    height: 26px;
    padding: 0 8px;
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
    min-width: 72px;
    max-width: 210px;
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

  .ctx-anchor {
    position: static;
    display: inline-flex;
    align-items: center;
    flex: none;
  }
  .ctx-pill {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    height: 28px;
    padding: 0 10px;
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
    width: 64px;
    height: 6px;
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

  .ctx-popover {
    position: absolute;
    right: 0;
    left: auto;
    bottom: calc(100% - 6px);
    padding-bottom: 14px;
    width: 268px;
    max-width: 100%;
    z-index: 45;
    opacity: 0;
    visibility: hidden;
    pointer-events: none;
    transform: translateY(4px);
    transition:
      opacity 0.14s ease,
      transform 0.14s ease,
      visibility 0.14s ease;
  }
  .ended-bar .ctx-popover {
    bottom: calc(100% - 10px);
    padding-bottom: 18px;
  }
  .ctx-anchor:hover .ctx-popover,
  .ctx-anchor:focus-within .ctx-popover {
    opacity: 1;
    visibility: visible;
    pointer-events: auto;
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
    gap: 4px;
    height: 22px;
    padding: 0 7px;
    border-radius: 999px;
    background: var(--panel);
    border: 1px solid var(--hairline-soft);
    color: var(--text-2);
    font-size: 11px;
    white-space: nowrap;
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease,
      color 0.12s ease;
  }
  .quota-mini-pill:hover {
    border-color: var(--border-strong);
    background: var(--panel-2);
    color: var(--text);
  }
  .quota-mini-pill.tone-warn {
    border-color: color-mix(in srgb, var(--warn) 45%, var(--border));
    background: var(--waiting-bg);
    color: var(--warn);
  }
  .quota-mini-pill.tone-crit {
    border-color: color-mix(in srgb, var(--failed) 50%, var(--border));
    background: var(--failed-bg);
    color: var(--failed);
  }

  .send-btn,
  .steer-btn,
  .stop-btn {
    height: 28px;
    padding: 0 11px;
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
  .composer-shell.compact .send-btn,
  .composer-shell.compact .steer-btn,
  .composer-shell.compact .stop-btn {
    height: 24px;
    padding: 0 9px;
    font-size: 11.5px;
  }

  @container composer (max-width: 540px) {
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
  @media (max-width: 520px) {
    .composer-bar {
      flex-wrap: wrap;
    }
    .bar-left {
      overflow: visible;
      flex-wrap: wrap;
    }
  }
</style>
