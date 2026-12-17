// The only module that talks HTTP to the daemon. Everything else imports `api`.
import type {
  AgentInfo,
  AppliedFiles,
  ApprovalDecision,
  ArchiveWorktreeRequest,
  ArchiveWorktreeResponse,
  AttentionItem,
  Automation,
  AutomationRun,
  Brief,
  BrowserInvite,
  CloneJob,
  CloneRepo,
  CreateAutomation,
  CreateProject,
  CreateRecord,
  CreateResource,
  CreateWikiPage,
  CrossModelReviewRequest,
  CrossModelReviewResponse,
  CustomCommandItem,
  Device,
  DirListing,
  DownloadJob,
  EventsPage,
  FileContent,
  FilesIncoming,
  FilesMode,
  FilesOverview,
  FilesPreview,
  HeldAction,
  GitBranchesResponse,
  GitCommitRequest,
  GitCommitResponse,
  GitCreatePrRequest,
  GitDiff,
  GitHubIssue,
  GitHubIssuesResponse,
  GitMergeRequest,
  GitMergeResponse,
  GitPrCommentsResponse,
  GitPrLogsResponse,
  GitPrMergeRequest,
  GitPrMergeResponse,
  GitPrStatus,
  GitPrWatchRequest,
  GitPrWatchStatus,
  GitRebaseRequest,
  GitRebaseResponse,
  GitStageRequest,
  GitStatus,
  Health,
  Injection,
  JoinHub,
  JoinPreview,
  LaunchSession,
  LocalCopy,
  LeftHub,
  MachineInfo,
  MachineDirs,
  MentionItem,
  OAuthStartResponse,
  OpenTarget,
  PatchAutomation,
  PatchDevice,
  PatchRecord,
  PatchResource,
  ProviderInfo,
  ProvidersOverview,
  PrunedWorktree,
  ProjectFiles,
  ProjectMemory,
  ProjectSummary,
  PutWikiPage,
  Record as MemoryRecord,
  Resource,
  RevertBrief,
  RevertCheckpointRequest,
  RevertCheckpointResponse,
  RewindRequest,
  RewindResponse,
  SearchHitKind,
  SaveHooksRequest,
  SaveSessionFileRequest,
  RotateWebhookSecretResponse,
  SearchResults,
  Session,
  SessionDetail,
  SessionDiff,
  SessionFileResponse,
  SessionHooksOverview,
  SessionMcpOverview,
  SessionStatus,
  SessionsPage,
  SetLocalBuildPathRequest,
  SetProviderSecret,
  SettingsPatch,
  SettingsView,
  SuggestPromptRequest,
  SuggestPromptResponse,
  Suggestion,
  SuggestionStatus,
  SummarizerPick,
  SyncInvite,
  SyncStatus,
  UpdateStatus,
  UploadedFile,
  TriggerAutomationResponse,
  UsageSummary,
  WikiPage,
  WorktreeInfo,
  WorktreeRecipeSummary,
  WorktreeScriptOutput,
  WsTicket,
} from './types.gen';
import { authToken } from './token';

export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
  ) {
    super(message);
    this.name = 'ApiError';
  }

  get unauthorized(): boolean {
    return this.status === 401;
  }
}

type Method = 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE';
type Query = Record<string, string | number | boolean | undefined | null>;

let unauthorizedHandler: (() => void) | null = null;

/** Called once per 401 so the app can switch to the "open from desktop" screen. */
export function onUnauthorized(handler: () => void): void {
  unauthorizedHandler = handler;
}

export function buildUrl(path: string, query?: Query): string {
  if (!query) return path;
  const params = new URLSearchParams();
  for (const [k, v] of Object.entries(query)) {
    if (v === undefined || v === null || v === '') continue;
    params.set(k, String(v));
  }
  const qs = params.toString();
  return qs ? `${path}?${qs}` : path;
}

function isErrorBody(v: unknown): v is { error: { code: string; message: string } } {
  if (typeof v !== 'object' || v === null || !('error' in v)) return false;
  const e = (v as { error: unknown }).error;
  return (
    typeof e === 'object' &&
    e !== null &&
    typeof (e as { code?: unknown }).code === 'string' &&
    typeof (e as { message?: unknown }).message === 'string'
  );
}

async function errorFrom(res: Response): Promise<ApiError> {
  const text = await res.text().catch(() => '');
  if (text) {
    try {
      const parsed: unknown = JSON.parse(text);
      if (isErrorBody(parsed)) return new ApiError(res.status, parsed.error.code, parsed.error.message);
    } catch {
      // Not JSON (e.g. a proxy error page); fall through to the raw text.
    }
  }
  const message = text.trim().slice(0, 300) || res.statusText || `HTTP ${res.status}`;
  return new ApiError(res.status, `http_${res.status}`, message);
}

export async function request<T>(
  method: Method,
  path: string,
  body?: unknown,
  query?: Query,
  signal?: AbortSignal,
): Promise<T> {
  const headers: Record<string, string> = { Accept: 'application/json' };
  // Local pages carry the runtime token; portal pages rely on their same-origin device cookie.
  const token = authToken();
  if (token !== null) headers.Authorization = `Bearer ${token}`;
  const init: RequestInit = { method, credentials: 'same-origin', headers, ...(signal ? { signal } : {}) };
  if (body instanceof Blob) {
    // File uploads go as the raw bytes.
    headers['Content-Type'] = 'application/octet-stream';
    init.body = body;
  } else if (body !== undefined) {
    headers['Content-Type'] = 'application/json';
    init.body = JSON.stringify(body);
  }
  let res: Response;
  try {
    res = await fetch(buildUrl(path, query), init);
  } catch (e) {
    const detail = e instanceof Error ? e.message : String(e);
    throw new ApiError(0, 'network', `Cannot reach the blirp daemon (${detail})`);
  }
  if (!res.ok) {
    const err = await errorFrom(res);
    if (err.unauthorized) unauthorizedHandler?.();
    throw err;
  }
  if (res.status === 204) return undefined as T;
  const text = await res.text();
  if (!text) return undefined as T;
  try {
    // Trust boundary note: the daemon is same-origin and its DTOs are generated from Rust;
    // shape validation happens there.
    return JSON.parse(text) as T;
  } catch {
    throw new ApiError(res.status, 'bad_json', 'The daemon returned an invalid response');
  }
}

export function errorMessage(e: unknown): string {
  if (e instanceof ApiError) return e.message;
  if (e instanceof Error) return e.message;
  return String(e);
}

/**
 * In the desktop app, let the webview hand foreground rights to the app the daemon is about to
 * launch, so it comes to the front instead of flashing in the taskbar.
 */
async function prepareDesktopOpen(): Promise<void> {
  if (typeof window === 'undefined') return;
  const invoke = window.__TAURI_INTERNALS__?.invoke;
  if (typeof invoke !== 'function') return;
  try {
    await invoke('allow_foreground');
  } catch {
    // Older desktop shell without `allow_foreground`; daemon foreground fallback still runs.
  }
}

const enc = encodeURIComponent;
const p = (id: string): string => `/api/projects/${enc(id)}`;
const s = (id: string): string => `/api/sessions/${enc(id)}`;

export interface SessionQuery {
  project?: string;
  status?: SessionStatus;
  agent?: string;
  machine?: string;
  q?: string;
  cursor?: string;
  limit?: number;
  /** Children (subagent sessions) of this session. */
  parent?: string;
}

export interface SearchQuery {
  q: string;
  project?: string;
  kind?: SearchHitKind;
  limit?: number;
}

/** Projects with several folders on this machine pick one with `root` (its absolute path). */
export interface Rooted {
  root?: string | undefined;
}

export const api = {
  health: () => request<Health>('GET', '/api/health'),
  /** Asks GitHub at most once a day. */
  update: () => request<UpdateStatus>('GET', '/api/update'),
  /** Admin: asks GitHub now, unless it was asked in the last minute. */
  updateCheck: () => request<UpdateStatus>('POST', '/api/update/check'),
  /** 202: the updater runs and restarts the daemon; loopback listener only (404 on the portal). */
  updateApply: () => request<void>('POST', '/api/update/apply'),
  /** Configure or clear `[update] local_path` (loopback-only, admin). */
  updateSetLocalPath: (body: SetLocalBuildPathRequest) =>
    request<UpdateStatus>('POST', '/api/update/local-path', body),
  /** 202: validate, back up current binary, install local build and restart daemon (loopback-only). */
  updateApplyLocal: () => request<void>('POST', '/api/update/apply-local'),
  /** 202: verify saved backup, restore previous binary and restart daemon (loopback-only). */
  updateRollback: () => request<void>('POST', '/api/update/rollback'),
  machines: {
    list: () => request<MachineInfo[]>('GET', '/api/machines'),
    revoke: (id: string) => request<void>('DELETE', `/api/machines/${enc(id)}`),
    /** Hub, admin: drop a revoked machine from the lists (409 `not_revoked`). */
    forget: (id: string) => request<void>('POST', `/api/machines/${enc(id)}/forget`),
    /** Another machine's answers are relayed through the hub. */
    health: (id: string) => request<Health>('GET', `/api/machines/${enc(id)}/health`),
    agents: (id: string) => request<AgentInfo[]>('GET', `/api/machines/${enc(id)}/agents`),
    providers: (id: string, refresh = false) =>
      request<ProvidersOverview>(
        'GET',
        `/api/machines/${enc(id)}/providers`,
        undefined,
        refresh ? { refresh: true } : undefined,
      ),
    /** Folders (never files) inside that machine's home; `path` is absolute, empty for home. */
    dirs: (id: string, path: string, hidden: boolean) =>
      request<MachineDirs>('GET', `/api/machines/${enc(id)}/dirs`, undefined, { path, hidden }),
    clone: (id: string, req: CloneRepo) => request<CloneJob>('POST', `/api/machines/${enc(id)}/clone`, req),
    cloneJob: (id: string, job: string) => request<CloneJob>('GET', `/api/machines/${enc(id)}/clone/${enc(job)}`),
  },
  projects: {
    list: () => request<ProjectSummary[]>('GET', '/api/projects'),
    /** Projects deleted by the user, most recently deleted first. */
    trash: () => request<ProjectSummary[]>('GET', '/api/projects', undefined, { deleted: true }),
    get: (id: string) => request<ProjectSummary>('GET', p(id)),
    /** Without `path` the project has no folder (`name` required); its sessions start in a blirp workspace. */
    create: (body: CreateProject) => request<ProjectSummary>('POST', '/api/projects', body),
    /** Register an existing folder on this machine (its git top level inside a repository). */
    addFolder: (id: string, path: string) => request<ProjectSummary>('POST', `${p(id)}/folders`, { path }),
    /** Unregister one of this machine's folders; the project stays, also with no folder left. */
    removeFolder: (id: string, path: string) => request<ProjectSummary>('POST', `${p(id)}/folders/remove`, { path }),
    /** Projects earlier versions made for plain folders that look like chats; empty once dismissed. */
    chatCandidates: () => request<ProjectSummary[]>('GET', '/api/projects/chat-candidates'),
    dismissChatCandidates: () => request<void>('POST', '/api/projects/chat-candidates/dismiss'),
    /** Sessions and records move to Chats; folders and brief stay with the removed project. */
    toChats: (id: string) => request<void>('POST', `${p(id)}/to-chats`),
    rename: (id: string, name: string) => request<ProjectSummary>('PATCH', p(id), { name }),
    /** Admin: to the Trash; its sessions are hidden until it is restored. */
    remove: (id: string) => request<void>('DELETE', p(id)),
    /** Admin: back from the Trash, with the folders it had on this machine. */
    restore: (id: string) => request<ProjectSummary>('POST', `${p(id)}/restore`),
    /** Admin: `path` is one of its folders on this machine or its blirp workspace. */
    open: async (id: string, target: OpenTarget, path: string): Promise<void> => {
      await prepareDesktopOpen();
      return request<void>('POST', `${p(id)}/open`, { target, path });
    },
    merge: (id: string, into: string) => request<ProjectSummary>('POST', `${p(id)}/merge`, { into }),
    memory: (id: string) => request<ProjectMemory>('GET', `${p(id)}/memory`),
    putBrief: (id: string, body_md: string) => request<Brief>('PUT', `${p(id)}/brief`, { body_md }),
    briefHistory: (id: string) => request<Brief[]>('GET', `${p(id)}/brief/history`),
    /** Prefer the history entry's `id`: versions written on another machine can shift the numbers. */
    revertBrief: (id: string, target: RevertBrief) => request<Brief>('POST', `${p(id)}/brief/revert`, target),
    records: (id: string) => request<MemoryRecord[]>('GET', `${p(id)}/records`),
    createRecord: (id: string, r: CreateRecord) => request<MemoryRecord>('POST', `${p(id)}/records`, r),
    updateRecord: (id: string, rid: string, r: PatchRecord) =>
      request<MemoryRecord>('PATCH', `${p(id)}/records/${enc(rid)}`, r),
    deleteRecord: (id: string, rid: string) => request<void>('DELETE', `${p(id)}/records/${enc(rid)}`),
    wiki: (id: string) => request<WikiPage[]>('GET', `${p(id)}/wiki`),
    wikiPage: (id: string, slug: string) => request<WikiPage>('GET', `${p(id)}/wiki/${enc(slug)}`),
    createWiki: (id: string, w: CreateWikiPage) => request<WikiPage>('POST', `${p(id)}/wiki`, w),
    updateWiki: (id: string, slug: string, w: PutWikiPage) =>
      request<WikiPage>('PUT', `${p(id)}/wiki/${enc(slug)}`, w),
    deleteWiki: (id: string, slug: string) => request<void>('DELETE', `${p(id)}/wiki/${enc(slug)}`),
    /** Deleted pages, most recently deleted first. */
    deletedWiki: (id: string) => request<WikiPage[]>('GET', `${p(id)}/wiki`, undefined, { deleted: true }),
    restoreWiki: (id: string, slug: string) => request<WikiPage>('POST', `${p(id)}/wiki/${enc(slug)}/restore`),
    /** 409 when another page, also a deleted one, holds `to`. */
    renameWiki: (id: string, slug: string, to: string) =>
      request<WikiPage>('POST', `${p(id)}/wiki/${enc(slug)}/rename`, { slug: to }),
    resources: (id: string) => request<Resource[]>('GET', `${p(id)}/resources`),
    createResource: (id: string, r: CreateResource) => request<Resource>('POST', `${p(id)}/resources`, r),
    updateResource: (id: string, rid: string, r: PatchResource) =>
      request<Resource>('PATCH', `${p(id)}/resources/${enc(rid)}`, r),
    deleteResource: (id: string, rid: string) => request<void>('DELETE', `${p(id)}/resources/${enc(rid)}`),
    suggestions: (id: string, status?: SuggestionStatus) =>
      request<Suggestion[]>('GET', `${p(id)}/suggestions`, undefined, { status }),
    git: (id: string, q: Rooted = {}) => request<GitStatus>('GET', `${p(id)}/git`, undefined, { root: q.root }),
    gitDiff: (id: string, path: string, q: Rooted = {}) =>
      request<GitDiff>('GET', `${p(id)}/git/diff`, undefined, { path, root: q.root }),
    branches: (id: string, q: Rooted = {}) =>
      request<GitBranchesResponse>('GET', `${p(id)}/branches`, undefined, { root: q.root }),
    /** Worktree lifecycle recipe summary and trust status for this project. */
    worktreeRecipe: (id: string): Promise<WorktreeRecipeSummary> =>
      request<WorktreeRecipeSummary>('GET', `${p(id)}/worktree-recipe`),
    issues: (id: string, q: Rooted = {}) =>
      request<GitHubIssuesResponse>('GET', `${p(id)}/issues`, undefined, { root: q.root }),
    issue: (id: string, number: number, q: Rooted = {}) =>
      request<GitHubIssue>('GET', `${p(id)}/issues/${number}`, undefined, { root: q.root }),
    files: (id: string, path: string, q: Rooted = {}) =>
      request<DirListing>('GET', `${p(id)}/files`, undefined, { path, root: q.root }),
    fileContent: (id: string, path: string, q: Rooted = {}) =>
      request<FileContent>('GET', `${p(id)}/files/content`, undefined, { path, root: q.root }),
  },
  /** Project file sync through the hub (docs/project-files.md). */
  files: {
    status: () => request<FilesOverview>('GET', '/api/files/status'),
    /** "Pause file sync" on this machine. */
    pause: (paused: boolean) => request<FilesOverview>('POST', '/api/files/pause', { paused }),
    /** End the first-run grace period now. */
    startNow: () => request<FilesOverview>('POST', '/api/files/start-now'),
    project: (id: string) => request<ProjectFiles>('GET', `${p(id)}/files-sync`),
    /** Default / On / Off, stored on the hub for every machine. */
    setMode: (id: string, mode: FilesMode) => request<ProjectFiles>('PUT', `${p(id)}/files-sync`, { mode }),
    /** Local dry run: what uploading this folder would send. */
    preview: (id: string, q: Rooted = {}) =>
      request<FilesPreview>('GET', `${p(id)}/files-sync/preview`, undefined, { root: q.root }),
    incoming: (id: string, root: string) =>
      request<FilesIncoming>('GET', `${p(id)}/files-sync/incoming`, undefined, { root }),
    /** "Update from hub" on a copy, "Bring changes here" on the origin folder. */
    apply: (id: string, root: string) => request<AppliedFiles>('POST', `${p(id)}/files-sync/apply`, { root }),
    /** After many files disappeared at once: "Delete on hub too" or "Restore from hub". */
    resolveHeld: (id: string, root: string, action: HeldAction) =>
      request<AppliedFiles>('POST', `${p(id)}/files-sync/held`, { root, action }),
    /** "Delete hub copy" (409 `files_on` unless the project's file sync is off). */
    deleteRoot: (id: string, rootId: string) => request<void>('DELETE', `${p(id)}/files-sync/roots/${enc(rootId)}`),
    /** A copy of a root on that machine (202; relayed for another machine). */
    download: (machine: string, rootId: string, parent?: string) =>
      request<DownloadJob>('POST', `/api/machines/${enc(machine)}/files/download`, {
        root_id: rootId,
        ...(parent ? { parent } : {}),
      }),
    /** This machine's downloaded copies of the project's folders. */
    copies: (id: string) => request<LocalCopy[]>('GET', `${p(id)}/files-sync/copies`),
    /** Stops syncing for good; the files and the folder's place in the project stay. */
    detachCopy: (id: string, path: string) => request<LocalCopy>('POST', `${p(id)}/files-sync/copies/detach`, { path }),
    /** Drops blirp's tracking and the folder from the project here; nothing on disk is deleted. */
    forgetCopy: (id: string, path: string) => request<void>('POST', `${p(id)}/files-sync/copies/forget`, { path }),
    downloadJob: (machine: string, job: string) =>
      request<DownloadJob>('GET', `/api/machines/${enc(machine)}/files/download/${enc(job)}`),
  },
  /** This machine's session worktrees (§7). */
  worktrees: {
    list: () => request<WorktreeInfo[]>('GET', '/api/worktrees'),
    /** Control: removes the worktrees of ended sessions without changes; says why the rest stay. */
    prune: () => request<PrunedWorktree[]>('POST', '/api/worktrees/prune'),
  },
  suggestions: {
    decide: (id: string, decision: 'accept' | 'reject' | 'dismiss') =>
      request<Suggestion>('POST', `/api/suggestions/${enc(id)}/${decision}`),
  },
  sessions: {
    list: (q: SessionQuery = {}) => request<SessionsPage>('GET', '/api/sessions', undefined, { ...q }),
    launch: (body: LaunchSession) => request<Session>('POST', '/api/sessions', body),
    get: (id: string) => request<SessionDetail>('GET', s(id)),
    events: (id: string, after: number, limit: number) =>
      request<EventsPage>('GET', `${s(id)}/events`, undefined, { after, limit }),
    /** 202: the kill is under way; the final status arrives as a `session_updated` event. */
    stop: (id: string) => request<void>('POST', `${s(id)}/stop`),
    resume: (id: string) => request<Session>('POST', `${s(id)}/resume`),
    distill: (id: string) => request<void>('POST', `${s(id)}/distill`),
    rename: (id: string, title: string | null) => request<Session>('PATCH', s(id), { title }),
    /** Into another project, or into Chats with `null`; subagents and the records it produced move along. */
    move: (id: string, project_id: string | null) => request<Session>('POST', `${s(id)}/move`, { project_id }),
    open: async (id: string, target: OpenTarget, path?: string, line?: number | null): Promise<void> => {
      await prepareDesktopOpen();
      return request<void>('POST', `${s(id)}/open`, {
        target,
        ...(path !== undefined ? { path } : {}),
        ...(line != null ? { line } : {}),
      });
    },
    /** Read a file or list a directory within the session's workspace. */
    file: (id: string, path?: string): Promise<SessionFileResponse> =>
      request<SessionFileResponse>('GET', `${s(id)}/file`, undefined, path ? { path } : undefined),
    /** Overwrite an existing UTF-8 text file within the session's workspace. */
    saveFile: (id: string, body: SaveSessionFileRequest): Promise<SessionFileResponse> =>
      request<SessionFileResponse>('PUT', `${s(id)}/file`, body),
    /** Ended sessions only (409 `session_live`); other clients hear `session_deleted`. */
    delete: (id: string) => request<void>('DELETE', s(id)),
    /** 409 `worktree_dirty` unless `force`; the `blirp/<name>` branch is kept. */
    removeWorktree: (id: string, force = false) => request<Session>('POST', `${s(id)}/worktree/remove`, { force }),
    /** Run optional archive lifecycle script (if trusted) and remove the session's worktree. */
    archiveWorktree: (id: string, body?: ArchiveWorktreeRequest): Promise<ArchiveWorktreeResponse> =>
      request<ArchiveWorktreeResponse>('POST', `${s(id)}/worktree/archive`, body ?? { force: false }),
    /** Run a named `[scripts.run]` script from the project's worktree recipe. */
    runWorktreeScript: (id: string, script: string): Promise<WorktreeScriptOutput> =>
      request<WorktreeScriptOutput>('POST', `${s(id)}/worktree/run/${enc(script)}`),
    /**
     * Save a pasted or dropped file on the machine running the session (control; 413 `file_too_large`
     * over 25 MB, 404 `terminal_not_found` when it is not running). Relayed for another machine.
     */
    upload: (id: string, file: File) =>
      request<UploadedFile>('POST', `${s(id)}/uploads`, file, { name: file.name }),
    /** Aggregated unified diffs for all files modified in a harness session. */
    diff: (id: string) => request<SessionDiff>('GET', `${s(id)}/diff`),
    /** Restore a file from a harness checkpoint. */
    revert: (id: string, body: RevertCheckpointRequest) =>
      request<RevertCheckpointResponse>('POST', `${s(id)}/revert`, body),
    /** Atomically rewind code and/or chat to an earlier turn (or fork from it). */
    rewind: (id: string, body: RewindRequest): Promise<RewindResponse> =>
      request<RewindResponse>('POST', `${s(id)}/rewind`, body),
    /** Run a 1-click cross-model code review child session. */
    review: (id: string, body: Partial<CrossModelReviewRequest> = {}): Promise<CrossModelReviewResponse> =>
      request<CrossModelReviewResponse>('POST', `${s(id)}/review`, {
        provider_id: body.provider_id ?? null,
        model_id: body.model_id ?? null,
        prompt: body.prompt ?? null,
      }),
    /** Predict a likely next user reply as ghost text in the empty composer. */
    suggestPrompt: (
      id: string,
      body: SuggestPromptRequest = {},
      signal?: AbortSignal,
    ): Promise<SuggestPromptResponse> =>
      request<SuggestPromptResponse>('POST', `${s(id)}/suggest-prompt`, body, undefined, signal),
    /** Current git working-tree status for the session's workspace. */
    gitStatus: (id: string): Promise<GitStatus> =>
      request<GitStatus>('GET', `${s(id)}/git/status`),
    /** Stage or unstage files in the session's working tree. */
    gitStage: (id: string, body: GitStageRequest): Promise<GitStatus> =>
      request<GitStatus>('POST', `${s(id)}/git/stage`, body),
    /** Commit (and optionally push) changes in the session's working tree. */
    gitCommit: (id: string, body: GitCommitRequest): Promise<GitCommitResponse> =>
      request<GitCommitResponse>('POST', `${s(id)}/git/commit`, body),
    /** Live GitHub CLI PR status for the session's branch. */
    gitPrStatus: (id: string): Promise<GitPrStatus> =>
      request<GitPrStatus>('GET', `${s(id)}/git/pr`),
    /** Create a GitHub PR for the session's branch via `gh`. */
    gitCreatePr: (id: string, body: GitCreatePrRequest): Promise<GitPrStatus> =>
      request<GitPrStatus>('POST', `${s(id)}/git/pr`, body),
    /** Merge the session's branch into a target branch. */
    gitMerge: (id: string, body: GitMergeRequest): Promise<GitMergeResponse> =>
      request<GitMergeResponse>('POST', `${s(id)}/git/merge`, body),
    /** Rebase the session's branch onto another branch. */
    gitRebase: (id: string, body: GitRebaseRequest): Promise<GitRebaseResponse> =>
      request<GitRebaseResponse>('POST', `${s(id)}/git/rebase`, body),
    /** Merge the session's GitHub PR via `gh`. */
    gitPrMerge: (id: string, body: GitPrMergeRequest): Promise<GitPrMergeResponse> =>
      request<GitPrMergeResponse>('POST', `${s(id)}/git/pr/merge`, body),
    /** Fetch redacted tail of failed CI logs for a PR check run. */
    gitPrLogs: (id: string, runId?: number): Promise<GitPrLogsResponse> =>
      request<GitPrLogsResponse>('GET', `${s(id)}/git/pr/logs`, undefined, runId !== undefined ? { run_id: runId } : undefined),
    /** Fetch PR review comments via `gh api --paginate --slurp`. */
    gitPrComments: (id: string): Promise<GitPrCommentsResponse> =>
      request<GitPrCommentsResponse>('GET', `${s(id)}/git/pr/comments`),
    /** Read PR watch loop status for a session. */
    gitPrWatchStatus: (id: string): Promise<GitPrWatchStatus> =>
      request<GitPrWatchStatus>('GET', `${s(id)}/git/pr/watch`),
    /** Enable or disable PR watch loop for a session. */
    gitPrWatch: (id: string, body: GitPrWatchRequest): Promise<GitPrWatchStatus> =>
      request<GitPrWatchStatus>('POST', `${s(id)}/git/pr/watch`, body),
    /** Autocomplete `@`-mentions (files, symbols, git refs) for a session. */
    mentions: (id: string, q?: string): Promise<MentionItem[]> =>
      request<MentionItem[]>('GET', `${s(id)}/mentions`, undefined, { q }),
    /** Custom slash commands and skills discovered for a session. */
    commands: (id: string): Promise<CustomCommandItem[]> =>
      request<CustomCommandItem[]>('GET', `${s(id)}/commands`),
    /** Lifecycle hooks effective for a session (config + global + project). */
    hooks: (id: string): Promise<SessionHooksOverview> =>
      request<SessionHooksOverview>('GET', `${s(id)}/hooks`),
    /** Save project or global hooks.json for a session. */
    saveHooks: (id: string, body: SaveHooksRequest): Promise<SessionHooksOverview> =>
      request<SessionHooksOverview>('PUT', `${s(id)}/hooks`, body),
    /** MCP servers and discovered tools visible to a session. */
    mcp: (id: string): Promise<SessionMcpOverview> =>
      request<SessionMcpOverview>('GET', `${s(id)}/mcp`),
    /** Reconnect MCP servers for a session and refresh discovered tools. */
    reconnectMcp: (id: string): Promise<SessionMcpOverview> =>
      request<SessionMcpOverview>('POST', `${s(id)}/mcp/reconnect`),
    /** Resolve a pending harness tool approval or ask_user prompt over HTTP. */
    resolveApproval: (
      id: string,
      requestId: string,
      decision: ApprovalDecision,
      message?: string,
    ): Promise<void> =>
      request<void>('POST', `${s(id)}/approvals/${enc(requestId)}`, {
        decision,
        message: message ?? null,
      }),
  },
  /** Aggregated spend across sessions plus live CLI/API quota windows. */
  usage: (refresh = false): Promise<UsageSummary> =>
    request<UsageSummary>('GET', '/api/usage', undefined, refresh ? { refresh: true } : undefined),
  /** Cross-project/machine sessions currently awaiting approval or user input. */
  attention: (): Promise<AttentionItem[]> => request<AttentionItem[]>('GET', '/api/attention'),
  automations: {
    list: (project?: string): Promise<Automation[]> =>
      request<Automation[]>('GET', '/api/automations', undefined, project ? { project } : undefined),
    get: (id: string): Promise<Automation> => request<Automation>('GET', `/api/automations/${enc(id)}`),
    create: (body: CreateAutomation): Promise<Automation> => request<Automation>('POST', '/api/automations', body),
    patch: (id: string, body: PatchAutomation): Promise<Automation> =>
      request<Automation>('PATCH', `/api/automations/${enc(id)}`, body),
    remove: (id: string): Promise<void> => request<void>('DELETE', `/api/automations/${enc(id)}`),
    runs: (id: string, limit = 25): Promise<AutomationRun[]> =>
      request<AutomationRun[]>('GET', `/api/automations/${enc(id)}/runs`, undefined, { limit }),
    runNow: (id: string): Promise<TriggerAutomationResponse> =>
      request<TriggerAutomationResponse>('POST', `/api/automations/${enc(id)}/run`),
    rotateWebhookSecret: (id: string): Promise<RotateWebhookSecretResponse> =>
      request<RotateWebhookSecretResponse>('POST', `/api/automations/${enc(id)}/webhook-secret`),
  },
  providers: {
    list: (refresh = false) =>
      request<ProvidersOverview>('GET', '/api/providers', undefined, refresh ? { refresh: true } : undefined),
    setSecret: (id: string, body: SetProviderSecret) =>
      request<ProviderInfo>('PUT', `/api/providers/${enc(id)}/secret`, body),
    clearSecret: (id: string) => request<ProviderInfo>('DELETE', `/api/providers/${enc(id)}/secret`),
    startOpenRouterOAuth: () => request<OAuthStartResponse>('POST', '/api/providers/openrouter/oauth/start'),
  },
  search: (q: SearchQuery) => request<SearchResults>('GET', '/api/search', undefined, { ...q }),
  agents: {
    list: () => request<AgentInfo[]>('GET', '/api/agents'),
    installHooks: (id: string) => request<AgentInfo>('POST', `/api/agents/${enc(id)}/hooks/install`),
    uninstallHooks: (id: string) => request<AgentInfo>('POST', `/api/agents/${enc(id)}/hooks/uninstall`),
    /** Admin, claude only: store a `claude setup-token` token; the answer never carries it. */
    setToken: (id: string, token: string) => request<AgentInfo>('PUT', `/api/agents/${enc(id)}/token`, { token }),
    clearToken: (id: string) => request<AgentInfo>('DELETE', `/api/agents/${enc(id)}/token`),
  },
  inject: (session: string) => request<Injection>('GET', '/api/inject', undefined, { session }),
  settings: {
    get: () => request<SettingsView>('GET', '/api/settings'),
    /**
     * `config` with `base` (the config it was edited from) applies only what changed; `sync.role` and
     * `sync.hub` are never written here. `values` keys are set (null deletes).
     */
    patch: (patch: SettingsPatch) => request<SettingsView>('PATCH', '/api/settings', patch),
    /** What `memory.summarizer = "auto"` resolves to now (runs local login probes, about a second). */
    summarizer: () => request<SummarizerPick>('GET', '/api/settings/summarizer'),
    /** Admin: read raw `config.toml` text and path. */
    getRaw: () => request<{ path: string; content: string }>('GET', '/api/settings/raw'),
    /** Admin: validate and save raw `config.toml` text. */
    saveRaw: (content: string) =>
      request<{ path: string; content: string }>('PUT', '/api/settings/raw', { content }),
  },
  voice: {
    cacheInfo: () => request<{ files: number; bytes: number; models: string[] }>('GET', '/api/voice/cache'),
    clearCache: () => request<{ cleared: boolean }>('DELETE', '/api/voice/cache'),
  },
  sync: {
    status: () => request<SyncStatus>('GET', '/api/sync/status'),
    enableHub: () => request<SyncStatus>('POST', '/api/sync/hub/enable'),
    disableHub: () => request<SyncStatus>('POST', '/api/sync/hub/disable'),
    invite: () => request<SyncInvite>('POST', '/api/sync/invite'),
    /** `invite` may be a `blirp://join` URI, or empty to find the hub on the local network. */
    join: (body: JoinHub) => request<SyncStatus>('POST', '/api/sync/join', body),
    /** The hub an invite points at, read from the invite alone (nothing is contacted). */
    previewJoin: (invite: string) => request<JoinPreview>('POST', '/api/sync/join/preview', { invite }),
    /** Node: pushes what is queued, has the hub revoke this machine and becomes standalone. */
    leave: () => request<LeftHub>('POST', '/api/sync/leave'),
  },
  devices: {
    list: () => request<Device[]>('GET', '/api/devices'),
    revoke: (id: string) => request<void>('DELETE', `/api/devices/${enc(id)}`),
    patch: (id: string, body: PatchDevice) => request<Device>('PATCH', `/api/devices/${enc(id)}`, body),
    browserInvite: () => request<BrowserInvite>('POST', '/api/devices/browser-invite'),
  },
  /** 202; loopback listener only (404 on the portal). */
  shutdown: () => request<void>('POST', '/api/daemon/shutdown'),
};

/** Absolute ws:// or wss:// URL for a same-origin path. */
export function wsUrl(path: string, loc: Pick<Location, 'protocol' | 'host'> = location): string {
  return `${loc.protocol === 'https:' ? 'wss:' : 'ws:'}//${loc.host}${path}`;
}

/**
 * URL to open a same-origin WebSocket with. A WebSocket cannot carry `Authorization`, so a
 * signed-in local page first trades its token for a single-use ticket bound to this path (valid
 * 30 s); portal pages send their device cookie with the upgrade instead.
 */
export async function socketUrl(path: string, loc: Pick<Location, 'protocol' | 'host'> = location): Promise<string> {
  const url = wsUrl(path, loc);
  if (authToken() === null) return url;
  const { ticket } = await request<WsTicket>('POST', '/api/ws-ticket', { path });
  return `${url}?ticket=${enc(ticket)}`;
}

export const terminalWsPath = (id: string): string => `/api/terminals/${enc(id)}/ws`;
export const harnessWsPath = (id: string): string => `/api/sessions/${enc(id)}/ws`;
export const eventsWsPath = '/api/events/ws';
