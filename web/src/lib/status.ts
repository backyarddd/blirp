import type { EngineKind, ProjectSummary, Session, SessionStatus } from './api/types.gen';

export type StatusTone = 'working' | 'idle' | 'waiting' | 'completed' | 'failed' | 'detached';

export interface StatusInfo {
  label: string;
  tone: StatusTone;
  pulse: boolean;
}

const INFO: Record<SessionStatus, StatusInfo> = {
  starting: { label: 'Starting', tone: 'working', pulse: true },
  working: { label: 'Working', tone: 'working', pulse: true },
  idle: { label: 'Idle', tone: 'idle', pulse: false },
  waiting: { label: 'Waiting', tone: 'waiting', pulse: false },
  completed: { label: 'Completed', tone: 'completed', pulse: false },
  failed: { label: 'Failed', tone: 'failed', pulse: false },
  detached: { label: 'Interrupted', tone: 'detached', pulse: false },
};

export function statusInfo(status: SessionStatus): StatusInfo {
  return INFO[status];
}

const STOPPED: StatusInfo = { label: 'Stopped', tone: 'idle', pulse: false };

/** Status chip for a session: an ended session the user stopped reads "Stopped". */
export function sessionStatusInfo(s: Pick<Session, 'status' | 'stopped_by_user'>): StatusInfo {
  return s.stopped_by_user && !isLive(s.status) ? STOPPED : INFO[s.status];
}

/**
 * Subagent sessions ingested from an agent's transcript (§8) or launched by blirp as
 * `subagent:*` / `review:*` children. `continue_from` sessions carry a parent with a normal
 * agent id and stay top-level.
 */
export function isSubagent(s: Pick<Session, 'origin' | 'parent_session_id' | 'agent'>): boolean {
  return (
    s.parent_session_id !== null &&
    (s.origin === 'external' || s.agent.startsWith('subagent:') || s.agent.startsWith('review:'))
  );
}

const LIVE: ReadonlySet<SessionStatus> = new Set(['starting', 'working', 'idle', 'waiting']);

/** The agent process is (as far as the daemon knows) still running. */
export function isLive(status: SessionStatus): boolean {
  return LIVE.has(status);
}

/** Native HTTP/SSE harness or headless subscription runtime session (structured stream, no PTY). */
export function isHarnessSession(s: Pick<Session, 'engine_kind'>): boolean {
  return s.engine_kind === 'native' || s.engine_kind === 'runtime';
}

/** A live PTY exists only for PTY sessions blirp launched itself. */
export function hasTerminal(s: Pick<Session, 'origin' | 'status'> & { engine_kind?: EngineKind }): boolean {
  return s.origin === 'blirp' && isLive(s.status) && (s.engine_kind ?? 'pty') === 'pty';
}

/**
 * Ended sessions can be resumed: with the agent's own session id the agent resumes its
 * conversation; blirp-launched sessions without one relaunch fresh in the same folder (§7).
 */
export function canResume(s: Pick<Session, 'status' | 'agent_session_id' | 'origin'>): boolean {
  return !isLive(s.status) && (s.agent_session_id !== null || s.origin === 'blirp');
}

/** Status transitions worth a browser notification when the tab is unfocused. */
export function notifiableTransition(prev: SessionStatus | undefined, next: SessionStatus): boolean {
  if (prev === next) return false;
  return next === 'waiting' || next === 'completed' || next === 'failed';
}

const AGENT_NAMES: Record<string, string> = {
  claude: 'Claude Code',
  claude_code: 'Claude Code',
  codex: 'Codex',
  opencode: 'opencode',
  pi: 'pi',
  gemini: 'Gemini CLI',
  gemini_cli: 'Gemini CLI',
  antigravity: 'Antigravity CLI',
  copilot: 'GitHub Copilot',
  cursor: 'Cursor CLI',
  amp: 'Amp',
  aider: 'Aider',
  dsh: 'DeepSeek Harness',
  anthropic: 'Anthropic',
  openai: 'OpenAI',
  deepseek: 'DeepSeek',
  openrouter: 'OpenRouter',
  ollama: 'Ollama',
  native: 'Native Harness',
  shell: 'Shell',
};

export function agentLabel(agent: string): string {
  if (agent.startsWith('custom:')) return agent.slice('custom:'.length);
  return AGENT_NAMES[agent] ?? agent;
}

export function basename(path: string): string {
  const parts = path.split(/[\\/]+/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

export function sessionTitle(s: Pick<Session, 'title' | 'agent' | 'cwd'>): string {
  return s.title?.trim() || `${agentLabel(s.agent)} in ${basename(s.cwd)}`;
}

export interface SessionGroup {
  /** The project's id; `chats` for the Chats group. */
  key: string;
  /** Null for Chats (its sessions can sit in several machines' Chats buckets). */
  projectId: string | null;
  name: string;
  project: ProjectSummary | undefined;
  sessions: Session[];
}

/** Sessions that belong to no project live in a machine's Chats bucket, never listed among projects. */
export function isChats(projectId: string, projects: ReadonlyMap<string, ProjectSummary>): boolean {
  return projects.get(projectId)?.chats === true;
}

/** Where a project's sessions start on this machine, for display. */
export function projectPlace(p: ProjectSummary): string {
  if (p.chats) return 'Sessions that belong to no project';
  if (p.workspace !== null) return 'No folder · sessions start in a blirp workspace';
  return p.paths.some((x) => x.local) ? '' : 'No folder on this machine';
}

/**
 * Groups sessions by project, preserving input order (groups ordered by their first session). Sessions in
 * any machine's Chats bucket form one Chats group.
 */
export function groupSessions(sessions: readonly Session[], projects: ReadonlyMap<string, ProjectSummary>): SessionGroup[] {
  const groups = new Map<string, SessionGroup>();
  for (const s of sessions) {
    const chats = isChats(s.project_id, projects);
    const key = chats ? 'chats' : s.project_id;
    let g = groups.get(key);
    if (!g) {
      const project = chats ? undefined : projects.get(s.project_id);
      g = { key, projectId: chats ? null : s.project_id, name: chats ? 'Chats' : (project?.name ?? 'Unknown project'), project, sessions: [] };
      groups.set(key, g);
    }
    g.sessions.push(s);
  }
  return [...groups.values()];
}

/**
 * With a machine's presence unknown (standalone, not connected to the hub, or an older hub), how
 * long its live session counts as live without a replicated update (the daemon's `REMOTE_LIVE_MS`).
 */
export const REMOTE_LIVE_MS = 30 * 60_000;

/** What decides whether another machine's live status is current. */
export interface LiveContext {
  selfId: string | null;
  /** Presence by machine id (`GET /api/machines`); `online` null or missing: unknown. */
  machines: ReadonlyMap<string, { online: boolean | null }>;
  now: number;
}

/**
 * Why another machine's live status cannot be trusted: `offline` (its machine is not connected to
 * the hub, so nothing corrects the last status it reported) or `stale` (presence unknown and no
 * update for `REMOTE_LIVE_MS`); null when it can, or the session is not live.
 */
export function remoteLiveState(
  s: Pick<Session, 'status' | 'machine_id' | 'last_activity_at'>,
  ctx: LiveContext,
): 'offline' | 'stale' | null {
  if (!isLive(s.status) || ctx.selfId === null || s.machine_id === ctx.selfId) return null;
  const online = ctx.machines.get(s.machine_id)?.online ?? null;
  if (online !== null) return online ? null : 'offline';
  return ctx.now - s.last_activity_at > REMOTE_LIVE_MS ? 'stale' : null;
}

/** Sorts first in lists: live, with a status that can be trusted. */
export function isPinned(s: Session, ctx: LiveContext): boolean {
  return isLive(s.status) && remoteLiveState(s, ctx) === null;
}

/** Ended sessions older than this leave the sidebar's Recent view. */
export const RECENT_MS = 3 * 24 * 60 * 60_000;

/** Shown in the Recent view: live with a trusted status, or active within RECENT_MS. */
export function isRecent(s: Session, ctx: LiveContext): boolean {
  return isPinned(s, ctx) || ctx.now - s.last_activity_at <= RECENT_MS;
}

/**
 * The list order: live sessions (with a status that can be trusted) first, oldest started first, so a
 * new session lands below the ones already running and no status change or new output moves a card;
 * ended ones last, most recent activity first. Ties by id. The daemon's order is only a start: the
 * client re-sorts every list with this.
 */
export function sessionOrder(ctx: LiveContext): (a: Session, b: Session) => number {
  return (a, b) => {
    const liveA = isPinned(a, ctx);
    const liveB = isPinned(b, ctx);
    if (liveA !== liveB) return liveA ? -1 : 1;
    if (liveA) {
      if (a.started_at !== b.started_at) return a.started_at - b.started_at;
      return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
    }
    if (a.last_activity_at !== b.last_activity_at) return b.last_activity_at - a.last_activity_at;
    return a.id < b.id ? 1 : a.id > b.id ? -1 : 0;
  };
}

/** Sessions a project group in the sidebar shows before "Show N more". */
export const GROUP_PREVIEW = 3;

/**
 * The first `limit` sessions of a group, plus any later live (pinned in the list order), `keepId`
 * (selected) or `keep` (pinned by the user) session, so one busy project does not push every other
 * project off screen. `hidden` is how many are left.
 */
export function previewSessions(
  sessions: readonly Session[],
  limit: number,
  keepId: string | null,
  ctx: LiveContext,
  keep: (s: Session) => boolean = () => false,
): { shown: Session[]; hidden: number } {
  const shown = sessions.filter((s, i) => i < limit || s.id === keepId || isPinned(s, ctx) || keep(s));
  return { shown, hidden: sessions.length - shown.length };
}
