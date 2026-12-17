<script lang="ts">
  import AlertTriangle from '@lucide/svelte/icons/alert-triangle';
  import Check from '@lucide/svelte/icons/check';
  import CheckCircle2 from '@lucide/svelte/icons/check-circle-2';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import Circle from '@lucide/svelte/icons/circle';
  import CircleAlert from '@lucide/svelte/icons/circle-alert';
  import Columns2 from '@lucide/svelte/icons/columns-2';
  import ExternalLink from '@lucide/svelte/icons/external-link';
  import Eye from '@lucide/svelte/icons/eye';
  import FileCode from '@lucide/svelte/icons/file-code';
  import GitCommitHorizontal from '@lucide/svelte/icons/git-commit-horizontal';
  import GitMerge from '@lucide/svelte/icons/git-merge';
  import GitPullRequest from '@lucide/svelte/icons/git-pull-request';
  import LoaderCircle from '@lucide/svelte/icons/loader-circle';
  import MessageSquare from '@lucide/svelte/icons/message-square';
  import MessageSquarePlus from '@lucide/svelte/icons/message-square-plus';
  import Plug from '@lucide/svelte/icons/plug';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import RotateCcw from '@lucide/svelte/icons/rotate-ccw';
  import Rows2 from '@lucide/svelte/icons/rows-2';
  import Send from '@lucide/svelte/icons/send';
  import Sparkles from '@lucide/svelte/icons/sparkles';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import X from '@lucide/svelte/icons/x';
  import { SvelteSet } from 'svelte/reactivity';
  import { api, errorMessage } from '../api/client';
  import type {
    CrossModelReviewResponse,
    DiffLine,
    GitBranchesResponse,
    GitCommitResponse,
    GitMergeStrategy,
    GitPrCheck,
    GitPrMergeStrategy,
    GitPrReviewComment,
    GitPrStatus,
    GitPrWatchStatus,
    GitStatus,
    ModelSpec,
    ProvidersOverview,
    Session,
    SessionDiff,
    SessionDiffFile,
    SessionStatus,
  } from '../api/types.gen';
  import { app } from '../app.svelte';
  import Markdown from '../components/Markdown.svelte';
  import MemoryPanel from '../components/MemoryPanel.svelte';
  import { dialogs } from '../dialogs.svelte';
  import { highlightLine, langFromPath } from '../highlight';
  import { href } from '../router';
  import { navigate } from '../router.svelte';
  import { isLive } from '../status';
  import { formatTime } from '../time';
  import FileEditorTab, { type OpenFileTarget } from './FileEditorTab.svelte';
  import type { LightboxItem } from './MediaLightbox.svelte';
  import type { DrawerTab } from './HarnessHeader.svelte';
  import SubagentMiniSession from './SubagentMiniSession.svelte';
  import {
    effortLabel,
    engineBadgeLabel,
    findModelSpec,
    formatCost,
    formatDurationMs,
    formatTokens,
    permissionLabel,
    type HarnessStreamStore,
    type SubagentEntry,
  } from './stream.svelte';
  import {
    clampQuotaPct,
    formatQuotaReset,
    quotaMaxPct,
    quotaTone,
    usageStore,
  } from './usage.svelte';

  interface Props {
    session: Session;
    stream: HarnessStreamStore;
    overview: ProvidersOverview | null;
    tab: DrawerTab;
    diffTick: number;
    compact?: boolean;
    showHeader?: boolean;
    inSplit?: boolean;
    focusMemoryTick?: number;
    fileTarget?: OpenFileTarget | null;
    customWidth?: number | null;
    resizing?: boolean;
    onstartresize?: (e: PointerEvent, currentWidth: number) => void;
    onresetwidth?: () => void;
    onselecttab: (tab: DrawerTab) => void;
    onclose: () => void;
    onopenmcp?: () => void;
    onopensubagent?: (childSessionId: string) => void;
    onnavigatefile?: (next: OpenFileTarget) => void;
    onopenmedia?: (item: LightboxItem) => void;
  }

  let {
    session,
    stream,
    overview,
    tab,
    diffTick,
    compact = false,
    showHeader = compact,
    inSplit = false,
    focusMemoryTick = 0,
    fileTarget = null,
    customWidth = null,
    resizing = false,
    onstartresize,
    onresetwidth,
    onselecttab,
    onclose,
    onopenmcp,
    onopensubagent,
    onnavigatefile,
    onopenmedia,
  }: Props = $props();

  interface ReviewComment {
    id: string;
    path: string;
    line: number;
    side: 'old' | 'new';
    code: string;
    body: string;
  }

  interface CommentTarget {
    path: string;
    line: number;
    side: 'old' | 'new';
    code: string;
  }

  interface SplitDiffRow {
    left: DiffLine | null;
    right: DiffLine | null;
  }

  let fetchedDiff: SessionDiff | null = $state.raw(null);
  let diffLoading = $state(false);
  let diffError: string | null = $state(null);
  let revertingId: string | null = $state(null);
  let selectedFile: string | null = $state(null);
  let memEmbedEl: HTMLDivElement | undefined = $state();
  let drawerEl: HTMLElement | undefined = $state();

  $effect(() => {
    if (focusMemoryTick > 0 && tab === 'details') {
      requestAnimationFrame(() => memEmbedEl?.scrollIntoView({ behavior: 'smooth', block: 'start' }));
    }
  });

  $effect(() => {
    if (tab === 'details') return usageStore.subscribe();
  });

  // Interactive Review-to-Ship state
  let diffMode: 'unified' | 'split' = $state('unified');
  let reviewComments: ReviewComment[] = $state([]);
  let commentTarget: CommentTarget | null = $state(null);
  let commentDraft = $state('');
  let commentSeq = 0;

  // Stage / Commit / Push / PR state
  const stagedPaths = new SvelteSet<string>();
  let stagingPath: string | null = $state(null);
  let shipOpen = $state(false);
  let commitMessage = $state('');
  let committing = $state(false);
  let commitError: string | null = $state(null);
  let lastCommit: GitCommitResponse | null = $state.raw(null);

  let prStatus: GitPrStatus | null = $state.raw(null);
  let prLoading = $state(false);
  let prError: string | null = $state(null);
  let createPrOpen = $state(false);
  let prTitle = $state('');
  let prBody = $state('');
  let prBase = $state('');
  let prDraft = $state(false);
  let creatingPr = $state(false);

  // PR checks, logs, review comments & Watch PR state
  let prChecksOpen = $state(false);
  let sendingCheckLog: string | null = $state(null);
  let prComments: GitPrReviewComment[] = $state.raw([]);
  let prCommentsLoaded = $state(false);
  let prCommentsLoading = $state(false);
  let prCommentsError: string | null = $state(null);
  let prCommentsOpen = $state(false);
  let prWatch: GitPrWatchStatus | null = $state.raw(null);
  let prWatchBusy = $state(false);

  // Merge / Rebase / PR Merge / Discard / Conflicts state
  let branches: GitBranchesResponse | null = $state.raw(null);
  let mergeTarget = $state('');
  let mergeStrategy: GitMergeStrategy = $state('merge');
  let mergeDeleteBranch = $state(false);
  let merging = $state(false);
  let rebasing = $state(false);
  let mergeError: string | null = $state(null);
  let prMergeStrategy: GitPrMergeStrategy = $state('squash');
  let prMergeDeleteBranch = $state(true);
  let prMerging = $state(false);
  let discardingWorktree = $state(false);
  let conflictFiles: string[] = $state.raw([]);
  let conflictKind: 'merge' | 'rebase' | null = $state(null);

  const trustedPrComments = $derived(prComments.filter((c) => c.trusted && !c.is_bot));
  const failingPrChecks: GitPrCheck[] = $derived.by(() => {
    const st: GitPrStatus | null = prStatus;
    return (st?.checks ?? []).filter((c) => c.state === 'failing');
  });

  function safeHttpUrl(url: string | null | undefined): string | null {
    if (!url) return null;
    try {
      const parsed = new URL(url);
      return parsed.protocol === 'http:' || parsed.protocol === 'https:' ? parsed.href : null;
    } catch {
      return null;
    }
  }

  // Cross-Model Review state
  let reviewing = $state(false);
  let reviewResult: CrossModelReviewResponse | null = $state.raw(null);
  let reviewError: string | null = $state(null);

  const sessionId = $derived(session.id);

  let auditFilter: 'all' | 'tool' | 'approval' | 'error' = $state('all');
  let auditQuery = $state('');
  let diffReqGen = 0;

  async function refreshGitStatus(sid = session.id): Promise<void> {
    try {
      const st = await api.sessions.gitStatus(sid);
      if (session.id !== sid) return;
      applyGitStatus(st);
    } catch {
      // Ignore non-git or transient status errors here.
    }
  }

  async function loadDiff(): Promise<void> {
    const sid = sessionId;
    const gen = ++diffReqGen;
    diffLoading = true;
    diffError = null;
    try {
      const res = await api.sessions.diff(sid);
      if (gen === diffReqGen && session.id === sid) {
        fetchedDiff = res;
      }
      if (conflictFiles.length > 0 && session.id === sid) {
        await refreshGitStatus(sid);
      }
    } catch (e) {
      if (gen === diffReqGen && session.id === sid) {
        diffError = errorMessage(e);
      }
    } finally {
      if (gen === diffReqGen) {
        diffLoading = false;
      }
    }
  }

  async function loadPrStatus(): Promise<void> {
    const sid = session.id;
    prLoading = true;
    prError = null;
    try {
      const res = await api.sessions.gitPrStatus(sid);
      if (session.id !== sid) return;
      prStatus = res;
    } catch (e) {
      if (session.id !== sid) return;
      prError = errorMessage(e);
    } finally {
      if (session.id === sid) {
        prLoading = false;
      }
    }
  }

  async function loadPrComments(): Promise<void> {
    const sid = session.id;
    prCommentsLoading = true;
    prCommentsError = null;
    try {
      const res = await api.sessions.gitPrComments(sid);
      if (session.id !== sid) return;
      prComments = res.comments;
      prCommentsLoaded = true;
    } catch (e) {
      if (session.id !== sid) return;
      prCommentsError = errorMessage(e);
    } finally {
      if (session.id === sid) {
        prCommentsLoading = false;
      }
    }
  }

  async function loadPrWatch(): Promise<void> {
    const sid = session.id;
    try {
      const res = await api.sessions.gitPrWatchStatus(sid);
      if (session.id !== sid) return;
      prWatch = res;
    } catch {
      // Optional; ignore if unavailable.
    }
  }

  async function loadBranches(): Promise<void> {
    const pid = session.project_id;
    const sid = session.id;
    if (!pid) return;
    try {
      const res = await api.projects.branches(pid);
      if (session.id !== sid) return;
      branches = res;
      if (!mergeTarget) {
        mergeTarget = res.default_branch ?? res.branches.find((b) => b !== prStatus?.branch) ?? 'main';
      }
    } catch {
      // Optional; user can still type target branch manually.
    }
  }

  function applyGitStatus(st: GitStatus): void {
    stagedPaths.clear();
    const conflicts: string[] = [];
    for (const entry of st.entries) {
      if (entry.index !== '.' && entry.index !== '?') {
        stagedPaths.add(entry.path);
      }
      if (entry.conflicted) {
        conflicts.push(entry.path);
      }
    }
    if (conflictKind === 'merge' && conflicts.length === 0) {
      return;
    }
    conflictFiles = conflicts;
    if (conflicts.length === 0) {
      conflictKind = null;
    }
  }

  // Reset per-session transient review state BEFORE any load effects run.
  $effect(() => {
    void sessionId;
    diffReqGen++;
    fetchedDiff = null;
    diffError = null;
    reviewComments = [];
    commentTarget = null;
    commentDraft = '';
    stagedPaths.clear();
    lastCommit = null;
    prStatus = null;
    prLoading = false;
    prError = null;
    prChecksOpen = false;
    sendingCheckLog = null;
    prComments = [];
    prCommentsLoaded = false;
    prCommentsLoading = false;
    prCommentsError = null;
    prCommentsOpen = false;
    prWatch = null;
    prWatchBusy = false;
    branches = null;
    mergeTarget = '';
    mergeError = null;
    conflictFiles = [];
    conflictKind = null;
    reviewResult = null;
    reviewError = null;
  });

  $effect(() => {
    void sessionId;
    void diffTick;
    void stream.liveDiffs;
    void stream.fileActivityTick;
    if (tab === 'review') {
      void loadDiff();
    }
  });

  $effect(() => {
    if (tab === 'review' && shipOpen && !prStatus && !prLoading && !prError) {
      void loadPrStatus();
      void loadPrWatch();
      if (!branches && session.project_id) {
        void loadBranches();
      }
    }
  });

  function buildSplitRows(lines: readonly DiffLine[]): SplitDiffRow[] {
    const rows: SplitDiffRow[] = [];
    let i = 0;
    while (i < lines.length) {
      const cur = lines[i]!;
      if (cur.kind === 'context') {
        rows.push({ left: cur, right: cur });
        i++;
        continue;
      }
      const removed: DiffLine[] = [];
      const added: DiffLine[] = [];
      while (i < lines.length && lines[i]!.kind === 'removed') {
        removed.push(lines[i]!);
        i++;
      }
      while (i < lines.length && lines[i]!.kind === 'added') {
        added.push(lines[i]!);
        i++;
      }
      const n = Math.max(removed.length, added.length);
      for (let j = 0; j < n; j++) {
        rows.push({ left: removed[j] ?? null, right: added[j] ?? null });
      }
    }
    return rows;
  }

  function lineNumberFor(line: DiffLine, preferSide?: 'old' | 'new'): { line: number; side: 'old' | 'new' } | null {
    if (preferSide === 'old') {
      return line.old_line !== null ? { line: line.old_line, side: 'old' } : null;
    }
    if (preferSide === 'new') {
      return line.new_line !== null ? { line: line.new_line, side: 'new' } : null;
    }
    if (line.kind === 'removed' && line.old_line !== null) {
      return { line: line.old_line, side: 'old' };
    }
    if (line.new_line !== null) return { line: line.new_line, side: 'new' };
    if (line.old_line !== null) return { line: line.old_line, side: 'old' };
    return null;
  }

  function startComment(path: string, line: DiffLine, preferSide?: 'old' | 'new'): void {
    if (!app.control || stream.readonly) return;
    const loc = lineNumberFor(line, preferSide);
    if (!loc) return;
    if (
      commentTarget &&
      commentTarget.path === path &&
      commentTarget.line === loc.line &&
      commentTarget.side === loc.side
    ) {
      commentTarget = null;
      commentDraft = '';
      return;
    }
    commentTarget = { path, line: loc.line, side: loc.side, code: line.text };
    commentDraft = '';
  }

  function isTargetLine(path: string, line: DiffLine | null, preferSide?: 'old' | 'new'): boolean {
    if (!commentTarget || !line) return false;
    const loc = lineNumberFor(line, preferSide);
    if (!loc) return false;
    return commentTarget.path === path && commentTarget.line === loc.line && commentTarget.side === loc.side;
  }

  function commentsForLine(path: string, line: DiffLine | null, preferSide?: 'old' | 'new'): ReviewComment[] {
    if (!line || reviewComments.length === 0) return [];
    if (preferSide === undefined && line.kind === 'context') {
      return reviewComments.filter(
        (c) =>
          c.path === path &&
          ((c.side === 'old' && line.old_line !== null && c.line === line.old_line) ||
            (c.side === 'new' && line.new_line !== null && c.line === line.new_line)),
      );
    }
    const loc = lineNumberFor(line, preferSide);
    if (!loc) return [];
    return reviewComments.filter((c) => c.path === path && c.line === loc.line && c.side === loc.side);
  }

  function addReviewComment(): void {
    if (!commentTarget) return;
    const body = commentDraft.trim();
    if (!body) return;
    reviewComments = [
      ...reviewComments,
      {
        id: `rc-${++commentSeq}`,
        path: commentTarget.path,
        line: commentTarget.line,
        side: commentTarget.side,
        code: commentTarget.code,
        body,
      },
    ];
    commentTarget = null;
    commentDraft = '';
  }

  function removeReviewComment(id: string): void {
    reviewComments = reviewComments.filter((c) => c.id !== id);
  }

  function sendReviewComments(): void {
    if (reviewComments.length === 0) return;
    const formatted = reviewComments.map((c) => {
      const snippet = c.code.trim();
      const loc = `${c.path}:${c.line}`;
      return snippet ? `- \`${loc}\` (\`${snippet.slice(0, 80)}\`): ${c.body}` : `- \`${loc}\`: ${c.body}`;
    });
    const prompt = `Please address these inline code review comments:\n\n${formatted.join('\n')}`;
    if (stream.sendPrompt(prompt)) {
      const count = reviewComments.length;
      reviewComments = [];
      commentTarget = null;
      commentDraft = '';
      app.toast(`Sent ${count} review ${count === 1 ? 'comment' : 'comments'} to agent`, 'info');
    }
  }

  async function toggleStageFile(path: string): Promise<void> {
    if (stagingPath) return;
    const unstage = stagedPaths.has(path);
    stagingPath = path;
    try {
      const st = await api.sessions.gitStage(session.id, { paths: [path], unstage });
      applyGitStatus(st);
      app.toast(unstage ? `Unstaged ${path}` : `Staged ${path}`, 'info');
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not ${unstage ? 'unstage' : 'stage'} ${path}: ${errorMessage(e)}`);
    } finally {
      stagingPath = null;
    }
  }

  async function runCommit(push: boolean): Promise<void> {
    const msg = commitMessage.trim();
    if (!msg) {
      commitError = 'Enter a commit message.';
      return;
    }
    committing = true;
    commitError = null;
    try {
      const res = await api.sessions.gitCommit(session.id, {
        message: msg,
        paths: [],
        push,
      });
      lastCommit = res;
      commitMessage = '';
      stagedPaths.clear();
      app.toast(
        res.pushed
          ? `Committed ${res.commit_sha.slice(0, 7)} and pushed${res.branch ? ` to ${res.branch}` : ''}`
          : `Committed ${res.commit_sha.slice(0, 7)}`,
        'info',
      );
      await Promise.all([loadDiff(), loadPrStatus()]);
    } catch (e) {
      app.noteForbidden(e);
      commitError = errorMessage(e);
    } finally {
      committing = false;
    }
  }

  async function submitCreatePr(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    const title = prTitle.trim();
    if (!title) {
      prError = 'Enter a pull request title.';
      return;
    }
    const sid = session.id;
    creatingPr = true;
    prError = null;
    try {
      const res = await api.sessions.gitCreatePr(sid, {
        title,
        body: prBody.trim(),
        draft: prDraft,
        base: prBase.trim() || null,
      });
      if (session.id !== sid) return;
      prStatus = res;
      createPrOpen = false;
      prTitle = '';
      prBody = '';
      prBase = '';
      prDraft = false;
      app.toast(prStatus.number ? `Created PR #${prStatus.number}` : 'Pull request created', 'info');
    } catch (e) {
      if (session.id !== sid) return;
      app.noteForbidden(e);
      prError = errorMessage(e);
    } finally {
      if (session.id === sid) {
        creatingPr = false;
      }
    }
  }

  async function sendCheckLogToAgent(check: GitPrCheck): Promise<void> {
    if (sendingCheckLog) return;
    const sid = session.id;
    sendingCheckLog = check.name;
    try {
      let logBlock = '';
      if (check.run_id !== null) {
        const res = await api.sessions.gitPrLogs(sid, check.run_id);
        if (session.id !== sid) return;
        if (res.logs.trim()) {
          logBlock = `\n\nFailed CI log tail (run ${check.run_id}${res.truncated ? ', truncated to 16 KiB' : ''}):\n\`\`\`\n${res.logs}\n\`\`\``;
        }
      }
      const safeUrl = safeHttpUrl(check.url);
      const header = safeUrl ? `CI check **${check.name}** failed (${safeUrl}).` : `CI check **${check.name}** failed.`;
      const prompt = `${header}${logBlock}\n\nPlease investigate the failure and fix it.`;
      if (stream.sendPrompt(prompt)) {
        app.toast(`Sent CI log for ${check.name} to agent`, 'info');
      }
    } catch (e) {
      if (session.id !== sid) return;
      app.toast(`Could not fetch CI log: ${errorMessage(e)}`);
    } finally {
      if (session.id === sid) {
        sendingCheckLog = null;
      }
    }
  }

  async function sendCiFailureToAgent(): Promise<void> {
    const failed = failingPrChecks;
    if (failed.length === 0) return;
    const firstWithRun = failed.find((c) => c.run_id !== null);
    if (firstWithRun) {
      await sendCheckLogToAgent(firstWithRun);
      return;
    }
    const list = failed
      .map((c) => {
        const u = safeHttpUrl(c.url);
        return u ? `- **${c.name}** (${u})` : `- **${c.name}**`;
      })
      .join('\n');
    const prompt = `The following CI checks are failing on PR #${prStatus?.number ?? ''}:\n\n${list}\n\nPlease investigate and fix these CI failures.`;
    if (stream.sendPrompt(prompt)) {
      app.toast('Sent CI failure summary to agent', 'info');
    }
  }

  async function fixPrCommentsWithAgent(): Promise<void> {
    if (!prCommentsLoaded && !prCommentsLoading) {
      await loadPrComments();
    }
    const trusted = trustedPrComments;
    if (trusted.length === 0) {
      app.toast('No trusted non-bot PR comments found to send.', 'info');
      return;
    }
    const formatted = trusted.map((c) => {
      const loc = c.path ? (c.line !== null ? ` (\`${c.path}:${c.line}\`)` : ` (\`${c.path}\`)`) : '';
      return `- **@${c.author}**${loc}: ${c.body.trim()}`;
    });
    const prompt = `Please address these PR review comments on PR #${prStatus?.number ?? ''}:\n\n${formatted.join('\n')}`;
    if (stream.sendPrompt(prompt)) {
      app.toast(`Sent ${trusted.length} trusted PR ${trusted.length === 1 ? 'comment' : 'comments'} to agent`, 'info');
    }
  }

  async function togglePrWatch(): Promise<void> {
    if (prWatchBusy) return;
    const sid = session.id;
    const nextEnabled = !(prWatch?.enabled ?? false);
    prWatchBusy = true;
    try {
      const res = await api.sessions.gitPrWatch(sid, {
        enabled: nextEnabled,
        max_wakes: null,
        poll_interval_secs: null,
      });
      if (session.id !== sid) return;
      prWatch = res;
      app.toast(res.enabled ? `Watching PR (0/${res.max_wakes} wakes)` : 'Stopped PR watch', 'info');
    } catch (e) {
      if (session.id !== sid) return;
      app.noteForbidden(e);
      app.toast(`PR Watch failed: ${errorMessage(e)}`);
    } finally {
      if (session.id === sid) {
        prWatchBusy = false;
      }
    }
  }

  async function runGitMerge(): Promise<void> {
    const target = mergeTarget.trim();
    if (!target || merging) return;
    const sid = session.id;
    merging = true;
    mergeError = null;
    try {
      const res = await api.sessions.gitMerge(sid, {
        target,
        strategy: mergeStrategy,
        delete_branch: mergeDeleteBranch,
        message: null,
      });
      if (session.id !== sid) return;
      if (res.ok) {
        conflictFiles = [];
        conflictKind = null;
        app.toast(
          `Merged into ${target}${res.commit_sha ? ` (${res.commit_sha.slice(0, 7)})` : ''}${res.deleted_branch ? ' · branch deleted' : ''}`,
          'info',
        );
        await Promise.all([loadDiff(), loadPrStatus(), loadBranches()]);
      } else {
        conflictFiles = res.conflicted_files;
        conflictKind = 'merge';
        mergeError = res.message ?? `Merge into ${target} conflicted (${res.conflicted_files.length} files).`;
      }
    } catch (e) {
      if (session.id !== sid) return;
      app.noteForbidden(e);
      mergeError = errorMessage(e);
    } finally {
      if (session.id === sid) {
        merging = false;
      }
    }
  }

  async function runGitRebase(): Promise<void> {
    const onto = mergeTarget.trim();
    if (!onto || rebasing) return;
    const sid = session.id;
    rebasing = true;
    mergeError = null;
    try {
      const res = await api.sessions.gitRebase(sid, { onto });
      if (session.id !== sid) return;
      if (res.ok) {
        conflictFiles = [];
        conflictKind = null;
        app.toast(`Rebased onto ${onto}${res.head_sha ? ` (${res.head_sha.slice(0, 7)})` : ''}`, 'info');
        await Promise.all([loadDiff(), loadPrStatus()]);
      } else {
        conflictFiles = res.conflicted_files;
        conflictKind = 'rebase';
        mergeError = res.message ?? `Rebase onto ${onto} paused on conflicts (${res.conflicted_files.length} files).`;
      }
    } catch (e) {
      if (session.id !== sid) return;
      app.noteForbidden(e);
      mergeError = errorMessage(e);
    } finally {
      if (session.id === sid) {
        rebasing = false;
      }
    }
  }

  async function runPrMerge(): Promise<void> {
    if (prMerging) return;
    const sid = session.id;
    prMerging = true;
    prError = null;
    try {
      const res = await api.sessions.gitPrMerge(sid, {
        strategy: prMergeStrategy,
        delete_branch: prMergeDeleteBranch,
      });
      if (session.id !== sid) return;
      prStatus = res.pr;
      app.toast(
        `Merged PR #${res.pr.number ?? ''}${res.deleted_branch ? ' · branch deleted' : ''}`,
        'info',
      );
      await loadBranches();
    } catch (e) {
      if (session.id !== sid) return;
      app.noteForbidden(e);
      prError = errorMessage(e);
    } finally {
      if (session.id === sid) {
        prMerging = false;
      }
    }
  }

  async function discardWorktree(): Promise<void> {
    if (discardingWorktree) return;
    const ok = await dialogs.confirm({
      title: 'Discard worktree',
      body: `Remove this session's linked worktree${session.branch ? ` (${session.branch})` : ''}? Uncommitted changes will be lost if forced.`,
      confirm: 'Discard worktree',
      danger: true,
    });
    if (!ok) return;
    const sid = session.id;
    discardingWorktree = true;
    mergeError = null;
    try {
      await api.sessions.removeWorktree(sid, false);
      if (session.id !== sid) return;
      app.toast('Removed session worktree', 'info');
    } catch (e) {
      if (session.id !== sid) return;
      const msg = errorMessage(e);
      if (msg.toLowerCase().includes('dirty') || msg.toLowerCase().includes('worktree_dirty')) {
        const forceOk = await dialogs.confirm({
          title: 'Worktree has uncommitted changes',
          body: 'Force-remove the dirty worktree anyway? All uncommitted changes in this worktree will be deleted.',
          confirm: 'Force discard',
          danger: true,
        });
        if (forceOk) {
          try {
            await api.sessions.removeWorktree(sid, true);
            if (session.id !== sid) return;
            app.toast('Force-removed session worktree', 'info');
            return;
          } catch (e2) {
            if (session.id !== sid) return;
            mergeError = errorMessage(e2);
            return;
          }
        }
      }
      app.noteForbidden(e);
      mergeError = msg;
    } finally {
      if (session.id === sid) {
        discardingWorktree = false;
      }
    }
  }

  function resolveConflictsWithAgent(): void {
    const filesList = conflictFiles.map((f) => `- \`${f}\``).join('\n');
    let prompt: string;
    if (conflictKind === 'rebase') {
      prompt = `A git rebase paused with conflicts in:\n\n${filesList}\n\nPlease resolve all conflict markers in these files, stage them with \`git add\`, and finish with \`git rebase --continue\`.`;
    } else if (conflictKind === 'merge') {
      prompt = `Merging this branch into \`${mergeTarget.trim() || 'the target branch'}\` had conflicts in:\n\n${filesList}\n\nPlease rebase or merge the target branch here, resolve all conflict markers cleanly, verify tests pass, and commit.`;
    } else {
      prompt = `There are git conflicts in the working tree:\n\n${filesList}\n\nPlease resolve all conflict markers in these files, stage the resolved files, and continue any in-progress git operation if applicable.`;
    }
    if (stream.sendPrompt(prompt)) {
      app.toast('Sent conflict resolution task to agent', 'info');
    }
  }

  async function runCrossModelReview(): Promise<void> {
    if (reviewing) return;
    reviewing = true;
    reviewError = null;
    try {
      reviewResult = await api.sessions.review(session.id, {});
      app.toast(`Cross-model review completed (${reviewResult.model_id})`, 'info');
    } catch (e) {
      app.noteForbidden(e);
      reviewError = errorMessage(e);
    } finally {
      reviewing = false;
    }
  }

  // Merge server-computed session diff with live stream file_diff events.
  const mergedFiles: SessionDiffFile[] = $derived.by(() => {
    const byPath = new Map<string, SessionDiffFile>();
    for (const f of fetchedDiff?.files ?? []) {
      byPath.set(f.path, f);
    }
    for (const f of stream.liveDiffs) {
      if (!byPath.has(f.path)) {
        byPath.set(f.path, f);
      } else {
        const cur = byPath.get(f.path)!;
        if (!cur.checkpoint_id && f.checkpoint_id) {
          byPath.set(f.path, { ...cur, checkpoint_id: f.checkpoint_id });
        }
      }
    }
    return [...byPath.values()];
  });

  const totalAdded = $derived(mergedFiles.reduce((acc, f) => acc + f.lines_added, 0));
  const totalRemoved = $derived(mergedFiles.reduce((acc, f) => acc + f.lines_removed, 0));

  async function revertFile(f: SessionDiffFile): Promise<void> {
    if (!f.checkpoint_id) return;
    const ok = await dialogs.confirm({
      title: `Revert ${f.path}?`,
      body: `Restore ${f.path} to its checkpointed content?`,
      confirm: 'Revert file',
      danger: true,
    });
    if (!ok) return;
    revertingId = f.checkpoint_id;
    try {
      const res = await api.sessions.revert(session.id, { checkpoint_id: f.checkpoint_id });
      stream.markReverted(f.checkpoint_id);
      app.toast(res.restored ? `Reverted ${res.path}` : `Removed ${res.path}`, 'info');
      await loadDiff();
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not revert ${f.path}: ${errorMessage(e)}`);
    } finally {
      revertingId = null;
    }
  }

  const filteredAudit = $derived.by(() => {
    const q = auditQuery.trim().toLowerCase();
    return [...stream.auditLog]
      .reverse()
      .filter((entry) => {
        if (auditFilter !== 'all' && entry.kind !== auditFilter) return false;
        if (!q) return true;
        return entry.title.toLowerCase().includes(q) || entry.detail.toLowerCase().includes(q);
      });
  });

  const activeModelSpec: ModelSpec | undefined = $derived(
    findModelSpec(overview, stream.providerId || session.provider_id, stream.modelId || session.model_id),
  );

  function effectiveSubagentStatus(s: SubagentEntry): Session['status'] {
    if (!isLive(s.status)) return s.status;
    const known = app.sessionById.get(s.id);
    if (known && !isLive(known.status)) return known.status;
    return known?.status ?? s.status;
  }

  function isSubagentWorking(s: SubagentEntry): boolean {
    const st = effectiveSubagentStatus(s);
    return st === 'working' || st === 'starting' || st === 'waiting';
  }

  const workingAgents = $derived(
    stream.subagents
      .filter(isSubagentWorking)
      .sort((a, b) => b.startedAt - a.startedAt),
  );
  const previousAgents = $derived(
    stream.subagents
      .filter((s) => !isSubagentWorking(s))
      .sort((a, b) => (b.endedAt ?? b.startedAt) - (a.endedAt ?? a.startedAt)),
  );
  const hasLiveSubagent = $derived(workingAgents.length > 0);

  const expandedAgents = new SvelteSet<string>();

  function isAgentExpanded(subId: string): boolean {
    return expandedAgents.has(subId);
  }

  function toggleAgentBubble(subId: string, currentlyExpanded: boolean): void {
    if (currentlyExpanded) {
      expandedAgents.delete(subId);
    } else {
      expandedAgents.add(subId);
    }
  }

  const REVIEW_AUTO_EXPAND_MAX_FILES = 3;
  const REVIEW_AUTO_EXPAND_MAX_LINES = 120;
  const expandedReviewFiles = new SvelteSet<string>();
  const collapsedReviewFiles = new SvelteSet<string>();

  function reviewFileLineCount(f: SessionDiffFile): number {
    let n = 0;
    for (const h of f.hunks) n += h.lines.length;
    return n;
  }

  function isReviewFileExpanded(f: SessionDiffFile, idx: number): boolean {
    if (selectedFile !== null) return selectedFile === f.path;
    if (expandedReviewFiles.has(f.path)) return true;
    if (collapsedReviewFiles.has(f.path)) return false;
    return idx < REVIEW_AUTO_EXPAND_MAX_FILES && reviewFileLineCount(f) <= REVIEW_AUTO_EXPAND_MAX_LINES;
  }

  function toggleReviewFile(path: string, currentlyExpanded: boolean): void {
    if (selectedFile !== null) {
      selectedFile = selectedFile === path ? null : path;
      return;
    }
    if (currentlyExpanded) {
      expandedReviewFiles.delete(path);
      collapsedReviewFiles.add(path);
    } else {
      collapsedReviewFiles.delete(path);
      expandedReviewFiles.add(path);
    }
  }

  $effect(() => {
    void sessionId;
    expandedAgents.clear();
    expandedReviewFiles.clear();
    collapsedReviewFiles.clear();
  });

  const doneBoardCount = $derived(stream.board.filter((b) => b.status === 'done').length);
  const effectiveCtxLimit = $derived(stream.contextLimit || activeModelSpec?.context_limit || 0);
  const ctxPct = $derived(
    effectiveCtxLimit > 0 ? Math.min(100, Math.round((stream.contextUsed / effectiveCtxLimit) * 100)) : 0,
  );
  const cacheHitPct = $derived.by(() => {
    const tot = stream.tokensIn + stream.cacheRead;
    return tot > 0 ? Math.round((stream.cacheRead / tot) * 100) : 0;
  });
</script>

<aside
  bind:this={drawerEl}
  class="drawer"
  class:wide={(tab === 'review' && diffMode === 'split') || tab === 'file'}
  class:compact
  class:overlay={compact || inSplit}
  class:resizing
  style:--drawer-w={!compact && !inSplit && customWidth ? `${customWidth}px` : undefined}
  aria-label="Harness inspector"
>
  {#if !compact && !inSplit && onstartresize}
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <div
      class="drawer-resize-handle"
      class:active={resizing}
      role="separator"
      aria-orientation="vertical"
      aria-label="Resize inspector drawer"
      title="Drag to resize panel (double-click to reset)"
      onpointerdown={(e) => onstartresize(e, drawerEl?.getBoundingClientRect().width ?? 440)}
      ondblclick={() => onresetwidth?.()}
    ></div>
  {/if}

  {#if showHeader}
    <header class="drawer-head">
      <div class="drawer-tabs" role="tablist">
        <button type="button" role="tab" class="dtab" aria-selected={tab === 'review'} class:on={tab === 'review'} onclick={() => onselecttab('review')}>
          Review{#if mergedFiles.length > 0}<span class="cnt mono num">{mergedFiles.length}</span>{/if}
        </button>
        <button type="button" role="tab" class="dtab" aria-selected={tab === 'agents'} class:on={tab === 'agents'} onclick={() => onselecttab('agents')}>
          Agents{#if hasLiveSubagent}<span class="dtab-live-dot" aria-hidden="true"></span>{/if}{#if stream.subagents.length > 0}<span class="cnt mono num">{stream.subagents.length}</span>{/if}
        </button>
        <button type="button" role="tab" class="dtab" aria-selected={tab === 'file'} class:on={tab === 'file'} onclick={() => onselecttab('file')}>
          Files
        </button>
        <button type="button" role="tab" class="dtab" aria-selected={tab === 'board'} class:on={tab === 'board'} onclick={() => onselecttab('board')}>
          Board{#if stream.board.length > 0}<span class="cnt mono num">{doneBoardCount}/{stream.board.length}</span>{/if}
        </button>
        <button type="button" role="tab" class="dtab" aria-selected={tab === 'audit'} class:on={tab === 'audit'} onclick={() => onselecttab('audit')}>
          Audit
        </button>
        <button type="button" role="tab" class="dtab" aria-selected={tab === 'details'} class:on={tab === 'details'} onclick={() => onselecttab('details')}>
          Details
        </button>
      </div>
      <button type="button" class="icon-btn sm" aria-label="Close inspector" onclick={onclose}>
        <X size={14} />
      </button>
    </header>
  {/if}

  <div class="drawer-body" class:file-mode={tab === 'file'}>
    {#if tab === 'file' || fileTarget !== null}
      <div class="file-tab-wrap" class:hidden-tab={tab !== 'file'}>
        <FileEditorTab
          {session}
          target={fileTarget ?? null}
          readonly={stream.readonly}
          active={tab === 'file'}
          refreshTick={diffTick + stream.fileActivityTick}
          onnavigate={onnavigatefile}
          {onopenmedia}
        />
      </div>
    {/if}
    {#if tab === 'review'}
      <div class="pad">
        <div class="row wrap review-bar">
          <span class="small muted">
            {mergedFiles.length} {mergedFiles.length === 1 ? 'file' : 'files'}
            {#if mergedFiles.length > 0}
              · <span class="add mono num">+{totalAdded}</span> <span class="del mono num">-{totalRemoved}</span>
            {/if}
          </span>
          <span class="spacer"></span>
          <div class="diff-mode-toggle" role="radiogroup" aria-label="Diff layout">
            <button
              type="button"
              role="radio"
              class="mode-btn"
              aria-checked={diffMode === 'unified'}
              class:active={diffMode === 'unified'}
              title="Unified diff"
              onclick={() => (diffMode = 'unified')}
            >
              <Rows2 size={11} aria-hidden="true" />Unified
            </button>
            <button
              type="button"
              role="radio"
              class="mode-btn"
              aria-checked={diffMode === 'split'}
              class:active={diffMode === 'split'}
              title="Side-by-side split diff"
              onclick={() => (diffMode = 'split')}
            >
              <Columns2 size={11} aria-hidden="true" />Split
            </button>
          </div>
          <button type="button" class="btn sm ghost" disabled={diffLoading} onclick={() => void loadDiff()}>
            <RefreshCw size={12} aria-hidden="true" />{diffLoading ? 'Loading…' : 'Refresh'}
          </button>
        </div>

        {#if app.control && !stream.readonly}
          <div class="row wrap action-strip">
            <button
              type="button"
              class="btn sm"
              disabled={reviewing}
              onclick={() => void runCrossModelReview()}
            >
              <Sparkles size={12} aria-hidden="true" />
              {reviewing ? 'Reviewing…' : 'Cross-Model Review'}
            </button>
            <button
              type="button"
              class="btn sm"
              aria-expanded={shipOpen}
              onclick={() => (shipOpen = !shipOpen)}
            >
              {#if shipOpen}<ChevronDown size={12} aria-hidden="true" />{:else}<ChevronRight size={12} aria-hidden="true" />{/if}
              <GitCommitHorizontal size={12} aria-hidden="true" />
              <span>Ship (Commit / Push / PR)</span>
            </button>
            {#if prStatus?.number}
              {@const safePrPillUrl = safeHttpUrl(prStatus.url)}
              {#if safePrPillUrl}
                <a
                  class="pr-pill mono small"
                  href={safePrPillUrl}
                  target="_blank"
                  rel="noopener noreferrer"
                  title={prStatus.title ?? `PR #${prStatus.number}`}
                >
                  <GitPullRequest size={11} aria-hidden="true" />
                  <span>#{prStatus.number}</span>
                  {#if prStatus.state}<span class="faint">{prStatus.state.toLowerCase()}</span>{/if}
                  <ExternalLink size={10} aria-hidden="true" />
                </a>
              {:else}
                <span class="pr-pill mono small" title={prStatus.title ?? `PR #${prStatus.number}`}>
                  <GitPullRequest size={11} aria-hidden="true" />
                  <span>#{prStatus.number}</span>
                  {#if prStatus.state}<span class="faint">{prStatus.state.toLowerCase()}</span>{/if}
                </span>
              {/if}
            {/if}
          </div>
        {/if}

        {#if reviewError}
          <p class="err small" role="alert">{reviewError}</p>
        {/if}

        {#if reviewResult}
          <section class="review-card card" aria-label="Cross-model review summary">
            <header class="review-card-head">
              <Sparkles size={12} aria-hidden="true" />
              <strong class="small">Cross-Model Review</strong>
              <span class="badge mono small">{reviewResult.provider_id}/{reviewResult.model_id}</span>
              <span class="spacer"></span>
              <button
                type="button"
                class="btn sm ghost"
                onclick={() => navigate(href.sessions(reviewResult!.child_session_id))}
              >
                Open reviewer →
              </button>
              <button
                type="button"
                class="icon-btn sm"
                aria-label="Dismiss review summary"
                onclick={() => (reviewResult = null)}
              >
                <X size={12} />
              </button>
            </header>
            <div class="review-card-body small">
              <Markdown source={reviewResult.summary} />
            </div>
          </section>
        {/if}

        {#if shipOpen && app.control && !stream.readonly}
          <section class="ship-panel" aria-label="Ship changes">
            <div class="ship-sec">
              <div class="row">
                <strong class="small">Commit &amp; Push</strong>
                <span class="spacer"></span>
                {#if stagedPaths.size > 0}
                  <span class="badge ok mono small">{stagedPaths.size} staged</span>
                {/if}
                {#if lastCommit}
                  <span class="badge mono small">
                    {lastCommit.commit_sha.slice(0, 7)}{lastCommit.pushed ? ' · pushed' : ''}
                  </span>
                {/if}
              </div>
              <input
                class="input sm"
                type="text"
                bind:value={commitMessage}
                placeholder="Commit message…"
                aria-label="Commit message"
                onkeydown={(e) => {
                  if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
                    e.preventDefault();
                    void runCommit(false);
                  }
                }}
              />
              <div class="row wrap">
                <button
                  type="button"
                  class="btn sm primary"
                  disabled={committing || !commitMessage.trim()}
                  onclick={() => void runCommit(false)}
                >
                  <GitCommitHorizontal size={12} aria-hidden="true" />
                  {committing ? 'Committing…' : 'Commit'}
                </button>
                <button
                  type="button"
                  class="btn sm"
                  disabled={committing || !commitMessage.trim()}
                  onclick={() => void runCommit(true)}
                >
                  Commit &amp; Push
                </button>
              </div>
              {#if commitError}<p class="err small" role="alert">{commitError}</p>{/if}
            </div>

            <div class="ship-sec ship-pr">
              <div class="row wrap">
                <strong class="small">Pull Request</strong>
                {#if prStatus?.branch}
                  <span class="mono small faint">{prStatus.branch}</span>
                {/if}
                <span class="spacer"></span>
                <button type="button" class="btn sm ghost rev-btn" disabled={prLoading} onclick={() => void loadPrStatus()}>
                  <RefreshCw size={11} aria-hidden="true" />{prLoading ? 'Checking…' : 'Status'}
                </button>
              </div>
              {#if prError}
                <p class="err small" role="alert">{prError}</p>
              {:else if prStatus && !prStatus.installed}
                <p class="faint small m0">GitHub CLI (<code>gh</code>) is not installed on this machine.</p>
              {:else if prStatus?.number}
                {@const safePrUrl = safeHttpUrl(prStatus.url)}
                <div class="pr-summary">
                  <div class="row wrap">
                    <GitPullRequest size={13} aria-hidden="true" />
                    <strong class="mono small">#{prStatus.number}</strong>
                    <span class="small ellipsis">{prStatus.title ?? ''}</span>
                    <span class="spacer"></span>
                    {#if prStatus.state}
                      <span class="badge mono small" class:ok={prStatus.state === 'OPEN' || prStatus.state === 'MERGED'}>
                        {prStatus.state}
                      </span>
                    {/if}
                    {#if prStatus.checks_state}
                      <button
                        type="button"
                        class="badge mono small check-toggle"
                        class:ok={prStatus.checks_state === 'passing'}
                        class:fail={prStatus.checks_state === 'failing'}
                        aria-expanded={prChecksOpen}
                        onclick={() => (prChecksOpen = !prChecksOpen)}
                      >
                        {prStatus.checks_state} ({prStatus.checks.length})
                      </button>
                    {/if}
                  </div>
                  <div class="row wrap pr-actions">
                    {#if safePrUrl}
                      <a class="small pr-link" href={safePrUrl} target="_blank" rel="noopener noreferrer">
                        View on GitHub <ExternalLink size={11} aria-hidden="true" />
                      </a>
                    {/if}
                    {#if prStatus.checks.length > 0}
                      <button
                        type="button"
                        class="btn sm ghost rev-btn"
                        aria-expanded={prChecksOpen}
                        onclick={() => (prChecksOpen = !prChecksOpen)}
                      >
                        {#if prChecksOpen}<ChevronDown size={11} aria-hidden="true" />{:else}<ChevronRight size={11} aria-hidden="true" />{/if}
                        Checks ({prStatus.checks.length})
                      </button>
                    {/if}
                    {#if failingPrChecks.length > 0}
                      <button
                        type="button"
                        class="btn sm"
                        disabled={sendingCheckLog !== null}
                        onclick={() => void sendCiFailureToAgent()}
                      >
                        <Send size={11} aria-hidden="true" />Send CI failure to agent
                      </button>
                    {/if}
                    <button
                      type="button"
                      class="btn sm ghost rev-btn"
                      disabled={prCommentsLoading}
                      onclick={() => {
                        prCommentsOpen = !prCommentsOpen;
                        if (prCommentsOpen && !prCommentsLoaded) void loadPrComments();
                      }}
                    >
                      <MessageSquare size={11} aria-hidden="true" />
                      Comments{prCommentsLoaded ? ` (${prComments.length})` : ''}
                    </button>
                    <button
                      type="button"
                      class="btn sm"
                      disabled={prCommentsLoading}
                      onclick={() => void fixPrCommentsWithAgent()}
                    >
                      Fix PR comments
                    </button>
                    <button
                      type="button"
                      class="btn sm"
                      class:primary={prWatch?.enabled}
                      disabled={prWatchBusy || !isLive(session.status)}
                      title={prWatch?.last_event ?? 'Auto-wake agent on new CI failures or trusted PR comments'}
                      onclick={() => void togglePrWatch()}
                    >
                      <Eye size={11} aria-hidden="true" />
                      {prWatch?.enabled ? 'Watching PR' : 'Watch PR'}
                      {#if prWatch}
                        <span class="mono">({prWatch.wakes_used}/{prWatch.max_wakes})</span>
                      {/if}
                    </button>
                  </div>

                  {#if prChecksOpen && prStatus.checks.length > 0}
                    <ul class="pr-checks-list">
                      {#each prStatus.checks as c (c.name + (c.url ?? ''))}
                        {@const safeCheckUrl = safeHttpUrl(c.url)}
                        <li class="row wrap pr-check-item">
                          <span
                            class="badge mono small"
                            class:ok={c.state === 'passing'}
                            class:fail={c.state === 'failing'}
                          >
                            {c.state}
                          </span>
                          {#if safeCheckUrl}
                            <a class="small ellipsis pr-link" href={safeCheckUrl} target="_blank" rel="noopener noreferrer">
                              {c.name} <ExternalLink size={10} aria-hidden="true" />
                            </a>
                          {:else}
                            <span class="small ellipsis">{c.name}</span>
                          {/if}
                          <span class="spacer"></span>
                          {#if c.state === 'failing' && c.run_id !== null}
                            <button
                              type="button"
                              class="btn sm ghost rev-btn"
                              disabled={sendingCheckLog === c.name}
                              onclick={() => void sendCheckLogToAgent(c)}
                            >
                              <Send size={10} aria-hidden="true" />{sendingCheckLog === c.name ? 'Loading…' : 'Send log'}
                            </button>
                          {/if}
                        </li>
                      {/each}
                    </ul>
                  {/if}

                  {#if prCommentsOpen}
                    <div class="pr-comments-box">
                      {#if prCommentsLoading}
                        <p class="faint small m0">Loading PR comments…</p>
                      {:else if prCommentsError}
                        <p class="err small m0" role="alert">{prCommentsError}</p>
                      {:else if prComments.length === 0}
                        <p class="faint small m0">No PR review comments yet.</p>
                      {:else}
                        <ul class="pr-checks-list">
                          {#each prComments as comment (comment.id)}
                            {@const safeCommentUrl = safeHttpUrl(comment.url)}
                            <li class="pr-comment-item">
                              <div class="row wrap">
                                <strong class="small mono">@{comment.author}</strong>
                                <span class="badge mono small">{comment.author_association}</span>
                                {#if comment.is_bot}<span class="badge mono small">bot</span>{/if}
                                {#if !comment.trusted}<span class="faint small">untrusted</span>{/if}
                                {#if comment.path}
                                  <span class="mono small faint ellipsis">
                                    {comment.path}{comment.line !== null ? `:${comment.line}` : ''}
                                  </span>
                                {/if}
                                <span class="spacer"></span>
                                {#if safeCommentUrl}
                                  <a class="small pr-link" href={safeCommentUrl} target="_blank" rel="noopener noreferrer">
                                    Open <ExternalLink size={10} aria-hidden="true" />
                                  </a>
                                {/if}
                              </div>
                              <p class="small m0 pr-comment-body">{comment.body}</p>
                            </li>
                          {/each}
                        </ul>
                      {/if}
                    </div>
                  {/if}

                  {#if prStatus.state === 'OPEN'}
                    <div class="row wrap pr-merge-row">
                      <select class="select sm" aria-label="PR merge strategy" bind:value={prMergeStrategy}>
                        <option value="squash">Squash</option>
                        <option value="merge">Merge</option>
                        <option value="rebase">Rebase</option>
                      </select>
                      <label class="check small">
                        <input type="checkbox" bind:checked={prMergeDeleteBranch} />
                        <span>Delete branch</span>
                      </label>
                      <span class="spacer"></span>
                      <button
                        type="button"
                        class="btn sm primary"
                        disabled={!app.control || prMerging}
                        onclick={() => void runPrMerge()}
                      >
                        <GitMerge size={11} aria-hidden="true" />{prMerging ? 'Merging PR…' : 'Merge PR'}
                      </button>
                    </div>
                  {/if}
                </div>
              {:else}
                {#if !createPrOpen}
                  <button
                    type="button"
                    class="btn sm"
                    onclick={() => {
                      createPrOpen = true;
                      if (!prTitle) prTitle = session.title ?? '';
                    }}
                  >
                    <GitPullRequest size={12} aria-hidden="true" />Create PR
                  </button>
                {:else}
                  <form class="pr-form" onsubmit={(e) => void submitCreatePr(e)}>
                    <input
                      class="input sm"
                      type="text"
                      bind:value={prTitle}
                      placeholder="PR title"
                      aria-label="Pull request title"
                      required
                    />
                    <textarea
                      class="textarea sm"
                      rows="3"
                      bind:value={prBody}
                      placeholder="Summary of changes…"
                      aria-label="Pull request body"
                    ></textarea>
                    <div class="row wrap">
                      <input
                        class="input sm pr-base"
                        type="text"
                        bind:value={prBase}
                        placeholder="Base branch (optional)"
                        aria-label="Base branch"
                      />
                      <label class="check small">
                        <input type="checkbox" bind:checked={prDraft} />
                        <span>Draft</span>
                      </label>
                      <span class="spacer"></span>
                      <button type="button" class="btn sm ghost" onclick={() => (createPrOpen = false)}>Cancel</button>
                      <button type="submit" class="btn sm primary" disabled={creatingPr || !prTitle.trim()}>
                        {creatingPr ? 'Creating…' : 'Create PR'}
                      </button>
                    </div>
                  </form>
                {/if}
              {/if}
            </div>

            <div class="ship-sec ship-pr">
              <div class="row wrap">
                <strong class="small">Branch &amp; Worktree</strong>
                <span class="spacer"></span>
                {#if session.worktree}
                  <button
                    type="button"
                    class="btn sm ghost rev-btn"
                    disabled={!app.control || discardingWorktree}
                    onclick={() => void discardWorktree()}
                  >
                    <Trash2 size={11} aria-hidden="true" />{discardingWorktree ? 'Discarding…' : 'Discard'}
                  </button>
                {/if}
              </div>
              <div class="row wrap">
                {#if branches && branches.branches.length > 0}
                  <select class="select sm pr-base" aria-label="Target branch" bind:value={mergeTarget}>
                    {#each branches.branches as b (b)}
                      <option value={b}>{b}</option>
                    {/each}
                  </select>
                {:else}
                  <input
                    class="input sm pr-base"
                    type="text"
                    bind:value={mergeTarget}
                    placeholder="Target branch (e.g. main)"
                    aria-label="Target branch"
                  />
                {/if}
                <select class="select sm" aria-label="Merge strategy" bind:value={mergeStrategy}>
                  <option value="merge">Merge</option>
                  <option value="squash">Squash</option>
                  <option value="ff">Fast-forward</option>
                </select>
                <label class="check small">
                  <input type="checkbox" bind:checked={mergeDeleteBranch} />
                  <span>Delete branch</span>
                </label>
              </div>
              <div class="row wrap">
                <button
                  type="button"
                  class="btn sm"
                  disabled={!app.control || merging || rebasing || !mergeTarget.trim()}
                  onclick={() => void runGitMerge()}
                >
                  <GitMerge size={11} aria-hidden="true" />{merging ? 'Merging…' : `Merge into ${mergeTarget.trim() || 'branch'}`}
                </button>
                <button
                  type="button"
                  class="btn sm"
                  disabled={!app.control || merging || rebasing || !mergeTarget.trim()}
                  onclick={() => void runGitRebase()}
                >
                  {rebasing ? 'Rebasing…' : `Rebase onto ${mergeTarget.trim() || 'branch'}`}
                </button>
              </div>
              {#if mergeError}<p class="err small m0" role="alert">{mergeError}</p>{/if}
              {#if conflictFiles.length > 0}
                <div class="conflict-bar" role="alert">
                  <div class="row wrap">
                    <AlertTriangle size={12} aria-hidden="true" />
                    <strong class="small">{conflictFiles.length} conflicted {conflictFiles.length === 1 ? 'file' : 'files'}</strong>
                    <span class="spacer"></span>
                    <button type="button" class="btn sm primary" onclick={resolveConflictsWithAgent}>
                      <Send size={11} aria-hidden="true" />Resolve conflicts with agent
                    </button>
                  </div>
                  <p class="mono small faint m0">{conflictFiles.join(', ')}</p>
                </div>
              {/if}
            </div>
          </section>
        {/if}

        {#if reviewComments.length > 0}
          <div class="comment-queue-bar" role="status">
            <div class="row wrap">
              <MessageSquarePlus size={13} aria-hidden="true" />
              <span class="small">
                <strong>{reviewComments.length}</strong> inline {reviewComments.length === 1 ? 'comment' : 'comments'} queued
              </span>
              <span class="spacer"></span>
              <button type="button" class="btn sm ghost rev-btn" onclick={() => (reviewComments = [])}>Clear</button>
              <button
                type="button"
                class="btn sm primary"
                disabled={!app.control || stream.readonly}
                onclick={sendReviewComments}
              >
                <Send size={11} aria-hidden="true" />
                Send {reviewComments.length} review {reviewComments.length === 1 ? 'comment' : 'comments'} to agent
              </button>
            </div>
          </div>
        {/if}

        {#if diffError}
          <p class="err small" role="alert">{diffError}</p>
        {/if}

        {#if mergedFiles.length === 0 && !diffLoading}
          <p class="muted small empty-msg">No file edits recorded in this session yet.</p>
        {:else}
          <div class="file-list">
            {#each mergedFiles as f, fIdx (f.path)}
              {@const expanded = isReviewFileExpanded(f, fIdx)}
              {@const totalLines = reviewFileLineCount(f)}
              {@const isStaged = stagedPaths.has(f.path)}
              {@const diffLang = langFromPath(f.path)}
              <section class="rfile">
                <header class="rfile-head">
                  <button
                    type="button"
                    class="rfile-toggle mono ellipsis"
                    aria-expanded={expanded}
                    onclick={() => toggleReviewFile(f.path, expanded)}
                    title={f.path}
                  >
                    {f.path}
                  </button>
                  <span class="mono num small">
                    <span class="add">+{f.lines_added}</span>
                    <span class="del">-{f.lines_removed}</span>
                  </span>
                  <button
                    type="button"
                    class="btn sm ghost rev-btn"
                    title="View or edit file"
                    onclick={() => {
                      onnavigatefile?.({ path: f.path });
                      onselecttab('file');
                    }}
                  >
                    <FileCode size={11} aria-hidden="true" />Edit
                  </button>
                  {#if app.control && !stream.readonly}
                    <button
                      type="button"
                      class="btn sm ghost rev-btn"
                      class:staged-btn={isStaged}
                      disabled={stagingPath === f.path}
                      title={isStaged ? 'Unstage file' : 'Stage file'}
                      onclick={() => void toggleStageFile(f.path)}
                    >
                      {#if isStaged}<Check size={11} aria-hidden="true" />Staged{:else}Stage{/if}
                    </button>
                  {/if}
                  {#if app.control && !stream.readonly && f.checkpoint_id}
                    <button
                      type="button"
                      class="btn sm ghost rev-btn"
                      disabled={revertingId === f.checkpoint_id}
                      onclick={() => void revertFile(f)}
                    >
                      <RotateCcw size={11} aria-hidden="true" />Revert
                    </button>
                  {/if}
                </header>
                {#if expanded && f.hunks.length > 0}
                  <div class="rdiff mono" class:split={diffMode === 'split'}>
                    {#each f.hunks as hunk, hIdx (hIdx)}
                      <div class="rhunk faint">@@ -{hunk.old_start},{hunk.old_lines} +{hunk.new_start},{hunk.new_lines} @@</div>
                      {#if diffMode === 'unified'}
                        {#each hunk.lines as line, lIdx (lIdx)}
                          {@const lineComments = commentsForLine(f.path, line)}
                          {@const editingHere = isTargetLine(f.path, line)}
                          <button
                            type="button"
                            class="rline kind-{line.kind}"
                            class:clickable={app.control && !stream.readonly}
                            class:commented={lineComments.length > 0 || editingHere}
                            title="Click to add an inline review comment"
                            onclick={() => startComment(f.path, line)}
                          >
                            <span class="ln num">{line.old_line ?? ''}</span>
                            <span class="ln num">{line.new_line ?? ''}</span>
                            <span class="sig">{line.kind === 'added' ? '+' : line.kind === 'removed' ? '-' : ' '}</span>
                            <span class="code hljs">{@html highlightLine(line.text, diffLang)}</span>
                          </button>
                          {#each lineComments as c (c.id)}
                            <div class="inline-comment">
                              <span class="ic-loc mono faint">{c.path}:{c.line}</span>
                              <span class="ic-body">{c.body}</span>
                              <button
                                type="button"
                                class="icon-btn sm"
                                aria-label="Remove review comment"
                                onclick={() => removeReviewComment(c.id)}
                              >
                                <X size={11} />
                              </button>
                            </div>
                          {/each}
                          {#if editingHere && commentTarget}
                            <div class="inline-comment-box">
                              <div class="row small">
                                <span class="mono faint">{commentTarget.path}:{commentTarget.line}</span>
                                <span class="spacer"></span>
                                <button
                                  type="button"
                                  class="btn sm ghost rev-btn"
                                  onclick={() => {
                                    commentTarget = null;
                                    commentDraft = '';
                                  }}
                                >
                                  Cancel
                                </button>
                              </div>
                              <div class="row">
                                <input
                                  class="input sm grow"
                                  type="text"
                                  bind:value={commentDraft}
                                  placeholder="Add review comment for agent…"
                                  aria-label="Review comment"
                                  onkeydown={(e) => {
                                    if (e.key === 'Enter') {
                                      e.preventDefault();
                                      addReviewComment();
                                    } else if (e.key === 'Escape') {
                                      e.preventDefault();
                                      commentTarget = null;
                                      commentDraft = '';
                                    }
                                  }}
                                />
                                <button
                                  type="button"
                                  class="btn sm primary"
                                  disabled={!commentDraft.trim()}
                                  onclick={addReviewComment}
                                >
                                  Add
                                </button>
                              </div>
                            </div>
                          {/if}
                        {/each}
                      {:else}
                        {#each buildSplitRows(hunk.lines) as row, rIdx (rIdx)}
                          {@const leftComments = commentsForLine(f.path, row.left, 'old')}
                          {@const rightComments = commentsForLine(f.path, row.right, 'new')}
                          {@const editingLeft = isTargetLine(f.path, row.left, 'old')}
                          {@const editingRight = isTargetLine(f.path, row.right, 'new')}
                          <div class="rline-split">
                            {#if row.left}
                              <button
                                type="button"
                                class="scell kind-{row.left.kind}"
                                class:clickable={app.control && !stream.readonly}
                                class:commented={leftComments.length > 0 || editingLeft}
                                title="Click to comment on old line"
                                onclick={() => startComment(f.path, row.left!, 'old')}
                              >
                                <span class="ln num">{row.left.old_line ?? ''}</span>
                                <span class="code hljs">{@html highlightLine(row.left.text, diffLang)}</span>
                              </button>
                            {:else}
                              <div class="scell empty"></div>
                            {/if}
                            {#if row.right}
                              <button
                                type="button"
                                class="scell kind-{row.right.kind}"
                                class:clickable={app.control && !stream.readonly}
                                class:commented={rightComments.length > 0 || editingRight}
                                title="Click to comment on new line"
                                onclick={() => startComment(f.path, row.right!, 'new')}
                              >
                                <span class="ln num">{row.right.new_line ?? ''}</span>
                                <span class="code hljs">{@html highlightLine(row.right.text, diffLang)}</span>
                              </button>
                            {:else}
                              <div class="scell empty"></div>
                            {/if}
                          </div>
                          {#each [...leftComments, ...rightComments] as c (c.id)}
                            <div class="inline-comment">
                              <span class="ic-loc mono faint">{c.path}:{c.line}</span>
                              <span class="ic-body">{c.body}</span>
                              <button
                                type="button"
                                class="icon-btn sm"
                                aria-label="Remove review comment"
                                onclick={() => removeReviewComment(c.id)}
                              >
                                <X size={11} />
                              </button>
                            </div>
                          {/each}
                          {#if (editingLeft || editingRight) && commentTarget}
                            <div class="inline-comment-box">
                              <div class="row small">
                                <span class="mono faint">{commentTarget.path}:{commentTarget.line}</span>
                                <span class="spacer"></span>
                                <button
                                  type="button"
                                  class="btn sm ghost rev-btn"
                                  onclick={() => {
                                    commentTarget = null;
                                    commentDraft = '';
                                  }}
                                >
                                  Cancel
                                </button>
                              </div>
                              <div class="row">
                                <input
                                  class="input sm grow"
                                  type="text"
                                  bind:value={commentDraft}
                                  placeholder="Add review comment for agent…"
                                  aria-label="Review comment"
                                  onkeydown={(e) => {
                                    if (e.key === 'Enter') {
                                      e.preventDefault();
                                      addReviewComment();
                                    } else if (e.key === 'Escape') {
                                      e.preventDefault();
                                      commentTarget = null;
                                      commentDraft = '';
                                    }
                                  }}
                                />
                                <button
                                  type="button"
                                  class="btn sm primary"
                                  disabled={!commentDraft.trim()}
                                  onclick={addReviewComment}
                                >
                                  Add
                                </button>
                              </div>
                            </div>
                          {/if}
                        {/each}
                      {/if}
                    {/each}
                  </div>
                {:else if !expanded && f.hunks.length > 0}
                  <button
                    type="button"
                    class="rfile-collapsed-hint mono"
                    onclick={() => toggleReviewFile(f.path, expanded)}
                  >
                    {totalLines} {totalLines === 1 ? 'line' : 'lines'} hidden — click to expand
                  </button>
                {/if}
              </section>
            {/each}
          </div>
        {/if}
      </div>
    {:else if tab === 'agents'}
      <div class="agents-panel">
        <div class="agents-panel-head">
          <div class="agents-panel-title-group">
            <span class="agents-panel-title">Agents</span>
            <span class="agents-panel-count mono num">{stream.subagents.length}</span>
          </div>
          {#if stream.subagents.length > 1}
            <span class="spacer"></span>
            <button
              type="button"
              class="agents-bulk-btn mono"
              onclick={() => {
                const anyCollapsed = stream.subagents.some((s) => !isAgentExpanded(s.id));
                expandedAgents.clear();
                if (anyCollapsed) {
                  for (const s of stream.subagents) expandedAgents.add(s.id);
                }
              }}
            >
              Toggle all
            </button>
          {/if}
        </div>

        {#if stream.subagents.length === 0}
          <p class="muted small agents-empty">No subagents spawned yet.</p>
        {:else}
          <div class="agents-sections">
            {#if workingAgents.length > 0}
              <section class="agents-section" aria-label="Working agents">
                <div class="agents-section-head">
                  <span class="agents-section-title working">Working</span>
                  <span class="agents-section-badge working mono num">{workingAgents.length}</span>
                </div>
                <div class="agents-bubbles">
                  {#each workingAgents as sub (sub.id)}
                    {@const isOpen = isAgentExpanded(sub.id)}
                    <SubagentMiniSession
                      subagent={sub}
                      expanded={isOpen}
                      canControl={app.control && !stream.readonly}
                      ontoggle={() => toggleAgentBubble(sub.id, isOpen)}
                      onopen={(id) => onopensubagent?.(id)}
                      oncancel={(id) => stream.cancelSubagent(id)}
                      onsendmessage={(id, text) => stream.sendSubagentMessage(id, text)}
                    />
                  {/each}
                </div>
              </section>
            {/if}

            {#if previousAgents.length > 0}
              <section class="agents-section" aria-label="Previous agents">
                <div class="agents-section-head">
                  <span class="agents-section-title">Previous</span>
                  <span class="agents-section-badge mono num">{previousAgents.length}</span>
                </div>
                <div class="agents-bubbles">
                  {#each previousAgents as sub (sub.id)}
                    {@const isOpen = isAgentExpanded(sub.id)}
                    <SubagentMiniSession
                      subagent={sub}
                      expanded={isOpen}
                      canControl={app.control && !stream.readonly}
                      ontoggle={() => toggleAgentBubble(sub.id, isOpen)}
                      onopen={(id) => onopensubagent?.(id)}
                      oncancel={(id) => stream.cancelSubagent(id)}
                      onsendmessage={(id, text) => stream.sendSubagentMessage(id, text)}
                    />
                  {/each}
                </div>
              </section>
            {/if}
          </div>
        {/if}
      </div>
    {:else if tab === 'audit'}
      <div class="pad audit-wrap">
        <div class="row wrap">
          <div class="pills" role="radiogroup" aria-label="Filter audit events">
            {#each ['all', 'tool', 'approval', 'error'] as kind (kind)}
              <button
                type="button"
                class="pill sm-pill"
                role="radio"
                aria-checked={auditFilter === kind}
                class:active={auditFilter === kind}
                onclick={() => (auditFilter = kind as typeof auditFilter)}
              >
                {kind}
              </button>
            {/each}
          </div>
        </div>
        <input
          class="input sm"
          type="search"
          bind:value={auditQuery}
          placeholder="Filter tool or permission log…"
          aria-label="Filter audit log"
        />
        {#if filteredAudit.length === 0}
          <p class="muted small empty-msg">No matching audit entries.</p>
        {:else}
          <ul class="audit-list">
            {#each filteredAudit as entry (entry.id)}
              <li class="audit-item">
                <div class="row">
                  <span
                    class="adot"
                    class:ok={entry.ok === true}
                    class:fail={entry.ok === false}
                    class:pending={entry.ok === null}
                  ></span>
                  <span class="mono small atitle ellipsis">{entry.title}</span>
                  <span class="spacer"></span>
                  {#if entry.durationMs !== null}
                    <span class="faint mono num small">{formatDurationMs(entry.durationMs)}</span>
                  {/if}
                  <span class="faint mono num small">{formatTime(entry.ts)}</span>
                </div>
                {#if entry.detail}
                  <div class="adetail mono faint">{entry.detail}</div>
                {/if}
              </li>
            {/each}
          </ul>
        {/if}
      </div>
    {:else if tab === 'board'}
      <div class="pad board-wrap">
        <section>
          <h3 class="section-title">Task checklist ({doneBoardCount}/{stream.board.length})</h3>
          {#if stream.board.length === 0}
            <p class="muted small">No active tasks on the board yet.</p>
          {:else}
            <ul class="board-list">
              {#each stream.board as item (item.id)}
                <li class="board-item st-{item.status}">
                  <span class="bicon" aria-hidden="true">
                    {#if item.status === 'done'}
                      <CheckCircle2 size={14} />
                    {:else if item.status === 'in_progress'}
                      <LoaderCircle size={14} class="spin" />
                    {:else if item.status === 'blocked'}
                      <CircleAlert size={14} />
                    {:else}
                      <Circle size={14} />
                    {/if}
                  </span>
                  <span class="btitle">{item.title}</span>
                  <span class="faint mono small">{item.status.replace('_', ' ')}</span>
                </li>
              {/each}
            </ul>
          {/if}
        </section>
      </div>
    {:else if tab === 'details'}
      <div class="details-wrap">
        <section class="pad meta-sec">
          <h3 class="section-title">Session Telemetry</h3>
          <dl class="meta-grid small">
            <dt>Engine</dt>
            <dd class="mono">{engineBadgeLabel({ engine_kind: session.engine_kind, provider_id: stream.providerId || session.provider_id })}</dd>
            <dt>Provider</dt>
            <dd class="mono">{stream.providerId || session.provider_id || '—'}</dd>
            <dt>Model</dt>
            <dd class="mono ellipsis">{activeModelSpec?.display_name ?? (stream.modelId || session.model_id || '—')}</dd>
            {#if !activeModelSpec || activeModelSpec.effort_levels.length > 1}
              <dt>Effort</dt>
              <dd class="mono">{effortLabel(stream.effort)}</dd>
            {/if}
            <dt>Permissions</dt>
            <dd class="mono">{permissionLabel(stream.permissionMode)}</dd>
            <dt>Cost</dt>
            <dd class="mono num">{formatCost(stream.costUsd)}</dd>
          </dl>

          <div class="ctx-box">
            <div class="row small">
              <span>Context window</span>
              <span class="spacer"></span>
              <span class="mono num">
                {ctxPct}% ({formatTokens(stream.contextUsed)}{effectiveCtxLimit > 0 ? ` / ${formatTokens(effectiveCtxLimit)}` : ''})
              </span>
            </div>
            <div class="ctx-track">
              <div class="ctx-fill" class:warn={ctxPct >= 75} class:crit={ctxPct >= 90} style:width="{ctxPct}%"></div>
            </div>
            <div class="tok-row mono small faint num">
              <span>in {formatTokens(stream.tokensIn)}</span>
              <span>out {formatTokens(stream.tokensOut)}</span>
              <span>cache {formatTokens(stream.cacheRead)} ({cacheHitPct}%)</span>
              <span>write {formatTokens(stream.cacheWrite)}</span>
            </div>
          </div>

          <div class="quota-sec">
            <div class="row quota-head">
              <h3 class="section-title m0">CLI Quotas</h3>
              <span class="spacer"></span>
              <button
                type="button"
                class="btn sm ghost rev-btn"
                disabled={usageStore.loading}
                onclick={() => void usageStore.refresh(true)}
              >
                <RefreshCw size={11} class={usageStore.loading ? 'spin' : ''} aria-hidden="true" />
                {usageStore.loading ? 'Refreshing…' : 'Refresh'}
              </button>
            </div>
            {#if usageStore.quotas.length > 0}
              <div class="quota-list">
                {#each usageStore.quotas as q (q.provider_id)}
                  {@const qTone = quotaTone(q.status, quotaMaxPct(q))}
                  <div class="quota-item">
                    <div class="row small">
                      <strong class="ellipsis">{q.display_name || q.provider_id}</strong>
                      {#if q.plan_type}
                        <span class="badge mono">{q.plan_type}</span>
                      {/if}
                      <span class="spacer"></span>
                      <span class="badge q-status q-{qTone}">{q.status.replace(/_/g, ' ')}</span>
                    </div>
                    {#if (q.windows ?? []).length > 0}
                      <div class="q-wins">
                        {#each q.windows ?? [] as w, i (`${w.label}:${i}`)}
                          {@const pct = clampQuotaPct(w.used_percent)}
                          {@const wTone = quotaTone(
                            q.status.toLowerCase() === 'rejected' || q.status.toLowerCase() === 'limited'
                              ? q.status
                              : '',
                            pct,
                          )}
                          {@const resetText = formatQuotaReset(w.resets_at)}
                          <div class="q-win">
                            <div class="row q-win-meta">
                              <span class="faint">{w.label}</span>
                              <span class="spacer"></span>
                              <span class="mono num">
                                <span class="q-pct-{wTone}">{Math.round(pct)}%</span>
                                {#if resetText}
                                  <span class="faint"> · {resetText}</span>
                                {/if}
                              </span>
                            </div>
                            <div class="ctx-track q-track">
                              <div
                                class="ctx-fill"
                                class:warn={wTone === 'warn'}
                                class:crit={wTone === 'crit'}
                                style:width="{pct.toFixed(1)}%"
                              ></div>
                            </div>
                          </div>
                        {/each}
                      </div>
                    {:else if q.balance_usd !== null}
                      <div class="mono num small faint">
                        Balance {formatCost(q.balance_usd)}{q.limit_usd !== null ? ` / ${formatCost(q.limit_usd)}` : ''}
                      </div>
                    {:else if q.detail}
                      <p class="faint small m0">{q.detail}</p>
                    {/if}
                  </div>
                {/each}
              </div>
            {:else}
              <p class="muted small m0">No CLI quotas reported yet.</p>
            {/if}
          </div>

          <div class="mcp-sec">
            <div class="row mcp-head">
              <h3 class="section-title m0">MCP Servers</h3>
              <span class="spacer"></span>
              {#if onopenmcp}
                <button type="button" class="btn sm ghost" onclick={onopenmcp}>Manage…</button>
              {/if}
            </div>
            {#if overview && overview.mcp_servers.length > 0}
              <ul class="mcp-list">
                {#each overview.mcp_servers as srv (srv.name)}
                  <li class="mcp-item small">
                    <Plug size={12} class="faint" aria-hidden="true" />
                    <span class="mono">{srv.name}</span>
                    <span class="spacer"></span>
                    {#if srv.connected}
                      <span class="badge ok mono num">{srv.tool_count} tools</span>
                    {:else}
                      <span class="badge">{srv.enabled ? 'offline' : 'disabled'}</span>
                    {/if}
                  </li>
                {/each}
              </ul>
            {:else}
              <p class="muted small m0">No MCP servers configured. Click Manage or run /mcp.</p>
            {/if}
          </div>
        </section>

        <div class="mem-embed" bind:this={memEmbedEl}>
          <MemoryPanel {session} />
        </div>
      </div>
    {/if}
  </div>
</aside>

<style>
  .drawer {
    position: relative;
    width: var(--drawer-w, min(440px, 48vw));
    min-width: 290px;
    max-width: calc(100% - 320px);
    border-left: 1px solid var(--border);
    background: var(--panel);
    display: flex;
    flex-direction: column;
    min-height: 0;
    flex: none;
    transition: width 0.14s ease;
  }
  .drawer.resizing {
    transition: none;
    contain: layout style;
  }
  .drawer.wide {
    width: var(--drawer-w, min(680px, 60vw));
  }
  .drawer-resize-handle {
    position: absolute;
    top: 0;
    bottom: 0;
    left: -4px;
    width: 8px;
    cursor: col-resize;
    z-index: 25;
    background: transparent;
    touch-action: none;
  }
  .drawer-resize-handle::after {
    content: '';
    position: absolute;
    top: 0;
    bottom: 0;
    left: 3px;
    width: 2px;
    background: transparent;
    transition: background-color 0.12s ease;
  }
  .drawer-resize-handle:hover::after,
  .drawer-resize-handle.active::after {
    background: var(--focus);
  }
  .drawer.compact,
  .drawer.wide.compact,
  .drawer.overlay,
  .drawer.wide.overlay {
    position: absolute;
    inset: 0;
    width: 100%;
    max-width: 100%;
    min-width: 0;
    border-left: 0;
    z-index: 20;
    box-shadow: var(--shadow-lg);
  }
  .drawer-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
    padding: 4px 8px;
    border-bottom: 1px solid var(--border);
    background: var(--panel-2);
    flex: none;
    overflow-x: auto;
    scrollbar-width: none;
  }
  .drawer-tabs {
    display: flex;
    align-items: center;
    gap: 2px;
  }
  .dtab {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 24px;
    padding: 0 8px;
    border: 0;
    border-radius: var(--radius-xs);
    background: transparent;
    color: var(--text-2);
    font-size: 12px;
    font-weight: 500;
    cursor: pointer;
  }
  .dtab:hover {
    color: var(--text);
  }
  .dtab.on {
    background: var(--panel);
    color: var(--text);
    font-weight: 600;
    box-shadow: var(--shadow);
  }
  .cnt {
    font-size: 10px;
    padding: 0 4px;
    border-radius: 999px;
    background: var(--panel-3);
    color: var(--text-2);
  }
  .dtab-live-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--waiting, #eab308);
    animation: pulse 1.4s ease-in-out infinite;
    flex: none;
  }
  .drawer-body {
    flex: 1;
    min-height: 0;
    overflow: auto;
  }
  .drawer-body.file-mode {
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }
  .file-tab-wrap {
    height: 100%;
    min-height: 0;
    display: flex;
    flex-direction: column;
  }
  .file-tab-wrap.hidden-tab {
    display: none;
  }
  .pad {
    padding: 12px;
    display: grid;
    gap: 10px;
  }
  .empty-msg {
    margin: 8px 0;
  }
  .err {
    color: var(--danger);
    margin: 0;
  }
  .add {
    color: var(--completed);
  }
  .del {
    color: var(--failed);
  }

  /* Review */
  .file-list {
    display: grid;
    gap: 8px;
  }
  .rfile {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    overflow: hidden;
    content-visibility: auto;
    contain-intrinsic-size: auto 64px;
  }
  .rfile-collapsed-hint {
    width: 100%;
    border: 0;
    background: var(--bg);
    color: var(--text-3);
    font-size: 11px;
    padding: 6px 10px;
    text-align: left;
    cursor: pointer;
  }
  .rfile-collapsed-hint:hover {
    color: var(--text-2);
    background: var(--panel-2);
  }
  .rfile-head {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 5px 8px;
    background: var(--panel-2);
    border-bottom: 1px solid var(--border);
  }
  .rfile-toggle {
    flex: 1;
    min-width: 0;
    border: 0;
    background: transparent;
    padding: 0;
    text-align: left;
    font-size: 11.5px;
    font-weight: 600;
    cursor: pointer;
  }
  .rev-btn {
    height: 20px;
    padding: 0 6px;
    font-size: 11px;
  }
  .staged-btn {
    color: var(--completed);
  }
  .m0 {
    margin: 0;
  }
  .grow {
    flex: 1;
    min-width: 0;
  }
  .review-bar {
    gap: 6px;
  }
  .action-strip {
    gap: 6px;
  }
  .diff-mode-toggle {
    display: inline-flex;
    align-items: center;
    padding: 2px;
    border-radius: var(--radius-xs);
    border: 1px solid var(--border);
    background: var(--panel-2);
    gap: 2px;
  }
  .mode-btn {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 20px;
    padding: 0 6px;
    border: 0;
    border-radius: var(--radius-xs);
    background: transparent;
    color: var(--text-2);
    font-size: 11px;
    cursor: pointer;
  }
  .mode-btn.active {
    background: var(--panel);
    color: var(--text);
    font-weight: 600;
    box-shadow: var(--shadow);
  }
  .pr-pill {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 24px;
    padding: 0 8px;
    border-radius: 999px;
    border: 1px solid var(--border-strong);
    background: var(--panel-2);
    text-decoration: none;
    color: var(--text);
  }
  .pr-pill:hover {
    border-color: var(--focus);
  }
  .review-card {
    border: 1px solid color-mix(in srgb, var(--focus) 35%, var(--border));
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    overflow: hidden;
  }
  .review-card-head {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
    padding: 6px 8px;
    border-bottom: 1px solid var(--border);
    background: var(--panel);
  }
  .review-card-body {
    padding: 8px 10px;
    max-height: 240px;
    overflow: auto;
  }
  .ship-panel {
    display: grid;
    gap: 10px;
    padding: 10px;
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
  }
  .ship-sec {
    display: grid;
    gap: 6px;
  }
  .ship-pr {
    padding-top: 8px;
    border-top: 1px solid var(--border);
  }
  .pr-summary {
    display: grid;
    gap: 4px;
    padding: 6px 8px;
    border-radius: var(--radius-xs);
    background: var(--panel);
    border: 1px solid var(--border);
  }
  .pr-link {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    color: var(--link);
    text-decoration: none;
    width: fit-content;
  }
  .pr-link:hover {
    text-decoration: underline;
  }
  .pr-form {
    display: grid;
    gap: 6px;
  }
  .pr-base {
    width: 140px;
  }
  .pr-actions {
    gap: 6px;
    margin-top: 2px;
  }
  .pr-checks-list {
    list-style: none;
    margin: 4px 0 0;
    padding: 4px 0 0;
    border-top: 1px solid var(--border);
    display: grid;
    gap: 4px;
  }
  .pr-check-item {
    gap: 6px;
  }
  .pr-comments-box {
    margin-top: 4px;
    padding-top: 4px;
    border-top: 1px solid var(--border);
  }
  .pr-comment-item {
    display: grid;
    gap: 3px;
    padding: 4px 0;
    border-bottom: 1px solid var(--border);
  }
  .pr-comment-item:last-child {
    border-bottom: 0;
  }
  .pr-comment-body {
    white-space: pre-wrap;
    word-break: break-word;
  }
  .pr-merge-row {
    gap: 6px;
    margin-top: 4px;
    padding-top: 6px;
    border-top: 1px solid var(--border);
  }
  .check-toggle {
    cursor: pointer;
    border: 1px solid var(--border);
  }
  .badge.fail {
    color: var(--failed);
    background: var(--failed-bg);
  }
  .conflict-bar {
    display: grid;
    gap: 4px;
    padding: 6px 8px;
    border-radius: var(--radius-xs);
    border: 1px solid color-mix(in srgb, var(--failed) 45%, var(--border));
    background: var(--failed-bg);
  }
  .m0 {
    margin: 0;
  }
  .comment-queue-bar {
    padding: 7px 9px;
    border-radius: var(--radius-sm);
    border: 1px solid color-mix(in srgb, var(--focus) 45%, var(--border));
    background: color-mix(in srgb, var(--focus) 8%, var(--panel));
  }
  .rdiff {
    font-size: 11px;
    line-height: 1.42;
    overflow: auto;
    max-height: 320px;
  }
  .rhunk {
    padding: 2px 8px;
    background: var(--panel-2);
    font-size: 10.5px;
  }
  .rline {
    width: 100%;
    border: 0;
    background: transparent;
    text-align: left;
    display: grid;
    grid-template-columns: 30px 30px 12px minmax(0, 1fr);
    padding: 0 6px 0 2px;
    white-space: pre;
    font: inherit;
    color: inherit;
  }
  .rline.clickable,
  .scell.clickable {
    cursor: pointer;
  }
  .rline.clickable:hover,
  .scell.clickable:hover {
    box-shadow: inset 2px 0 0 var(--focus);
  }
  .rline.commented,
  .scell.commented {
    box-shadow: inset 3px 0 0 var(--focus);
  }
  .rline.kind-added,
  .scell.kind-added {
    background: #e6f7ed;
  }
  .rline.kind-removed,
  .scell.kind-removed {
    background: #fde8e8;
  }
  :global(:root[data-theme='dark']) .rline.kind-added,
  :global(:root[data-theme='dark']) .scell.kind-added {
    background: rgba(89, 212, 153, 0.12);
  }
  :global(:root[data-theme='dark']) .rline.kind-removed,
  :global(:root[data-theme='dark']) .scell.kind-removed {
    background: rgba(255, 97, 97, 0.12);
  }
  .rline .ln,
  .scell .ln {
    text-align: right;
    padding-right: 4px;
    color: var(--text-3);
    user-select: none;
  }
  .rline .sig {
    text-align: center;
    color: var(--text-3);
    user-select: none;
  }
  .rline-split {
    display: grid;
    grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
    border-bottom: 1px solid var(--hairline-soft);
  }
  .scell {
    width: 100%;
    border: 0;
    border-right: 1px solid var(--border);
    background: transparent;
    text-align: left;
    display: grid;
    grid-template-columns: 28px minmax(0, 1fr);
    padding: 0 5px 0 2px;
    white-space: pre;
    overflow: hidden;
    font: inherit;
    color: inherit;
  }
  .scell:last-child {
    border-right: 0;
  }
  .scell.empty {
    background: var(--panel-2);
    opacity: 0.5;
  }
  .inline-comment {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 4px 8px;
    background: color-mix(in srgb, var(--focus) 10%, var(--panel));
    border-top: 1px solid var(--border);
    border-bottom: 1px solid var(--border);
    font-family: var(--font);
    font-size: 11.5px;
    white-space: normal;
  }
  .ic-loc {
    font-size: 10.5px;
    flex: none;
  }
  .ic-body {
    flex: 1;
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .inline-comment-box {
    display: grid;
    gap: 5px;
    padding: 6px 8px;
    background: var(--panel-2);
    border-top: 1px solid var(--border-strong);
    border-bottom: 1px solid var(--border-strong);
    font-family: var(--font);
    white-space: normal;
  }

  /* Audit */
  .sm-pill {
    height: 22px;
    padding: 0 8px;
    font-size: 11.5px;
    text-transform: capitalize;
  }
  .audit-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    gap: 6px;
  }
  .audit-item {
    padding: 6px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    display: grid;
    gap: 3px;
  }
  .adot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    flex: none;
  }
  .adot.ok {
    background: var(--completed);
  }
  .adot.fail {
    background: var(--failed);
  }
  .adot.pending {
    background: var(--working);
  }
  .atitle {
    font-weight: 600;
  }
  .adetail {
    font-size: 11px;
    overflow-wrap: anywhere;
    white-space: pre-wrap;
    max-height: 70px;
    overflow: auto;
  }

  /* Board */
  .board-wrap {
    gap: 16px;
  }
  .board-list,
  .mcp-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    gap: 6px;
  }
  .board-item {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    font-size: 12.5px;
  }
  .board-item.st-done {
    color: var(--text-3);
  }
  .board-item.st-done .btitle {
    text-decoration: line-through;
  }
  .board-item.st-done .bicon {
    color: var(--completed);
  }
  .board-item.st-in_progress .bicon {
    color: var(--working);
  }
  .board-item.st-blocked .bicon {
    color: var(--failed);
  }
  .bicon {
    display: inline-grid;
    place-items: center;
    flex: none;
    color: var(--text-3);
  }
  .bicon :global(.spin) {
    animation: spin 1.2s linear infinite;
  }
  .btitle {
    flex: 1;
    min-width: 0;
  }
  /* Agents (dense borderless sidebar) */
  .agents-panel {
    display: flex;
    flex-direction: column;
    padding: 10px 8px;
    gap: 6px;
  }
  .agents-panel-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 2px 8px 4px;
  }
  .agents-panel-title-group {
    display: inline-flex;
    align-items: baseline;
    gap: 6px;
  }
  .agents-panel-title {
    font-size: 12px;
    font-weight: 600;
    color: var(--text-2);
  }
  .agents-panel-count {
    font-size: 11.5px;
    color: var(--text-3);
  }
  .agents-bulk-btn {
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    background: var(--bg);
    color: var(--text-3);
    font-size: 10.5px;
    padding: 2px 7px;
    cursor: pointer;
  }
  .agents-bulk-btn:hover {
    color: var(--text);
    border-color: var(--border-strong);
  }
  .agents-empty {
    margin: 6px 8px;
  }
  .agents-sections {
    display: flex;
    flex-direction: column;
    gap: 14px;
    padding: 4px 2px 12px;
  }
  .agents-section {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .agents-section-head {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 0 6px;
  }
  .agents-section-title {
    font-size: 10.5px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.05em;
    color: var(--text-3);
  }
  .agents-section-title.working {
    color: var(--waiting, #eab308);
  }
  .agents-section-badge {
    font-size: 10px;
    line-height: 1.4;
    padding: 0 6px;
    border-radius: 999px;
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-3);
  }
  .agents-section-badge.working {
    background: color-mix(in srgb, var(--waiting, #eab308) 14%, var(--panel-2));
    border-color: color-mix(in srgb, var(--waiting, #eab308) 40%, var(--border));
    color: var(--waiting, #eab308);
  }
  .agents-bubbles {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  /* Details */
  .details-wrap {
    display: flex;
    flex-direction: column;
    min-height: 100%;
  }
  .meta-sec {
    border-bottom: 1px solid var(--border);
  }
  .meta-grid {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: 4px 12px;
    margin: 0;
  }
  .meta-grid dt {
    color: var(--text-3);
  }
  .meta-grid dd {
    margin: 0;
  }
  .ctx-box {
    display: grid;
    gap: 5px;
    padding-top: 6px;
    border-top: 1px solid var(--border);
  }
  .ctx-track {
    height: 6px;
    border-radius: 999px;
    background: var(--panel-3);
    overflow: hidden;
  }
  .ctx-fill {
    height: 100%;
    background: var(--focus);
    transition: width 0.2s ease;
  }
  .ctx-fill.warn {
    background: var(--waiting);
  }
  .ctx-fill.crit {
    background: var(--failed);
  }
  .tok-row {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
  .quota-sec {
    padding-top: 8px;
    border-top: 1px solid var(--border);
    display: grid;
    gap: 6px;
  }
  .quota-head :global(.spin) {
    animation: spin 1.2s linear infinite;
  }
  .quota-list {
    display: grid;
    gap: 6px;
  }
  .quota-item {
    display: grid;
    gap: 5px;
    padding: 6px 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    background: var(--panel-2);
  }
  .q-wins {
    display: grid;
    gap: 4px;
  }
  .q-win {
    display: grid;
    gap: 2px;
  }
  .q-win-meta {
    font-size: 11px;
  }
  .q-track {
    height: 4px;
  }
  .q-status {
    font-size: 10px;
  }
  .q-status.q-ok {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .q-status.q-warn {
    background: var(--waiting-bg);
    color: var(--waiting);
  }
  .q-status.q-crit {
    background: var(--failed-bg);
    color: var(--failed);
  }
  .q-pct-ok {
    color: var(--text);
  }
  .q-pct-warn {
    color: var(--waiting);
  }
  .q-pct-crit {
    color: var(--failed);
  }
  .mcp-sec {
    padding-top: 8px;
    border-top: 1px solid var(--border);
  }
  .mcp-head {
    margin-bottom: 6px;
  }
  .mcp-item {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .badge.ok {
    background: var(--completed-bg);
    color: var(--completed);
  }
  .mem-embed {
    flex: 1;
    min-height: 320px;
  }

  @media (max-width: 900px) {
    .drawer,
    .drawer.wide {
      position: absolute;
      right: 0;
      top: 0;
      bottom: 0;
      z-index: 25;
      width: min(380px, 92vw);
      max-width: 92vw;
      box-shadow: var(--shadow-lg);
    }
    .drawer-resize-handle {
      display: none;
    }
  }
</style>
