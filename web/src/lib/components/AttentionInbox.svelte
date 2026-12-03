<script lang="ts">
  import Bell from '@lucide/svelte/icons/bell';
  import Check from '@lucide/svelte/icons/check';
  import ExternalLink from '@lucide/svelte/icons/external-link';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Send from '@lucide/svelte/icons/send';
  import X from '@lucide/svelte/icons/x';
  import { api, errorMessage } from '../api/client';
  import type { ApprovalDecision, AttentionItem } from '../api/types.gen';
  import { app } from '../app.svelte';
  import { href } from '../router';
  import { navigate } from '../router.svelte';
  import { sessionTitle } from '../status';
  import { formatRelative } from '../time';

  const POLL_MS = 10_000;

  let open = $state(false);
  let loading = $state(false);
  let apiItems: AttentionItem[] = $state.raw([]);
  let resolvingId: string | null = $state(null);
  let answerDrafts: Record<string, string> = $state({});

  async function refreshAttention(): Promise<void> {
    if (app.auth !== 'ok') return;
    loading = true;
    try {
      apiItems = await api.attention();
    } catch {
      // Older or remote daemons may not expose /api/attention; fall back to app.sessions.
      apiItems = [];
    } finally {
      loading = false;
    }
  }

  const waitingSignature = $derived(
    app.sessions
      .filter((s) => s.status === 'waiting')
      .map((s) => `${s.id}:${s.last_activity_at}`)
      .join('|'),
  );

  // Refresh whenever the set of waiting sessions changes, plus a gentle poll.
  $effect(() => {
    void waitingSignature;
    if (app.auth !== 'ok') return;
    void refreshAttention();
  });

  $effect(() => {
    if (app.auth !== 'ok') return;
    const id = setInterval(() => void refreshAttention(), POLL_MS);
    return () => clearInterval(id);
  });

  const items: AttentionItem[] = $derived.by(() => {
    const bySession = new Map<string, AttentionItem>();
    for (const item of apiItems) {
      if (item.pending_approvals.length > 0 || item.status === 'waiting') {
        bySession.set(item.session_id, item);
      }
    }
    for (const s of app.sessions) {
      if (s.status !== 'waiting') continue;
      if (!bySession.has(s.id)) {
        bySession.set(s.id, {
          session_id: s.id,
          project_id: s.project_id,
          machine_id: s.machine_id,
          title: sessionTitle(s),
          status: s.status,
          pending_approvals: [],
          updated_at: s.last_activity_at,
        });
      }
    }
    return [...bySession.values()].sort((a, b) => b.updated_at - a.updated_at);
  });

  const badgeCount = $derived(
    items.reduce((acc, item) => acc + Math.max(1, item.pending_approvals.length), 0),
  );

  async function resolve(
    sessionId: string,
    requestId: string,
    decision: ApprovalDecision,
    message?: string,
  ): Promise<void> {
    if (!app.control || resolvingId) return;
    resolvingId = requestId;
    try {
      await api.sessions.resolveApproval(sessionId, requestId, decision, message);
      if (requestId in answerDrafts) {
        const next = { ...answerDrafts };
        delete next[requestId];
        answerDrafts = next;
      }
      apiItems = apiItems
        .map((it) =>
          it.session_id === sessionId
            ? { ...it, pending_approvals: it.pending_approvals.filter((a) => a.request_id !== requestId) }
            : it,
        )
        .filter((it) => it.pending_approvals.length > 0 || it.status === 'waiting');
      app.toast(
        message !== undefined
          ? 'Sent answer'
          : decision === 'deny'
            ? 'Denied approval request'
            : 'Approved request',
        'info',
      );
      void refreshAttention();
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Could not resolve approval: ${errorMessage(e)}`);
    } finally {
      resolvingId = null;
    }
  }

  function submitAnswer(sessionId: string, requestId: string): void {
    const answer = (answerDrafts[requestId] ?? '').trim();
    if (!answer) return;
    void resolve(sessionId, requestId, 'allow_once', answer);
  }

  function openSession(id: string): void {
    open = false;
    navigate(href.sessions(id));
  }

  function onWindowKeydown(e: KeyboardEvent): void {
    if (e.key === 'Escape' && open) open = false;
  }

  function onWindowPointerDown(e: PointerEvent): void {
    if (!open) return;
    const t = e.target instanceof Element ? e.target : null;
    if (!t || !t.closest('.attention-anchor')) {
      open = false;
    }
  }
</script>

<svelte:window onkeydown={onWindowKeydown} onpointerdown={onWindowPointerDown} />

{#if items.length > 0}
  <div class="attention-anchor">
    <button
      type="button"
      class="inbox-pill"
      aria-label="Needs attention ({badgeCount})"
      aria-expanded={open}
      title="Sessions needing attention (Alt+N to jump)"
      onclick={() => {
        open = !open;
        if (open) void refreshAttention();
      }}
    >
      <Bell size={13} aria-hidden="true" />
      <span class="inbox-cnt mono num">{badgeCount}</span>
    </button>

    {#if open}
      <div class="inbox-pop card" role="dialog" aria-label="Needs attention">
        <header class="inbox-head">
          <strong class="small">Needs attention</strong>
          <span class="badge mono num small">{items.length}</span>
          <span class="spacer"></span>
          <kbd class="small">Alt+N</kbd>
          <button
            type="button"
            class="icon-btn sm"
            aria-label="Refresh attention inbox"
            disabled={loading}
            onclick={() => void refreshAttention()}
          >
            <RefreshCw size={12} />
          </button>
        </header>

        <ul class="inbox-list">
          {#each items as item (item.session_id)}
            {@const remote = app.remote(item.machine_id)}
            <li class="inbox-item">
              <div class="item-top">
                <div class="item-meta">
                  <strong class="small ellipsis">{item.title}</strong>
                  <span class="faint small ellipsis">
                    {app.projectLabel(item.project_id)}{remote ? ` · ${remote.name}` : ''} · {formatRelative(item.updated_at)}
                  </span>
                </div>
                <button
                  type="button"
                  class="btn sm"
                  onclick={() => openSession(item.session_id)}
                >
                  Open <ExternalLink size={11} aria-hidden="true" />
                </button>
              </div>

              {#if item.pending_approvals.length > 0}
                <div class="ap-list">
                  {#each item.pending_approvals as ap (ap.request_id)}
                    {#if ap.tool === 'ask_user'}
                      <div class="ap-row ap-question">
                        <div class="ap-info">
                          <span class="mono small ap-tool">Question</span>
                          <span class="small ap-prompt" title={ap.command_or_path ?? ap.summary}>
                            {ap.command_or_path || ap.summary}
                          </span>
                        </div>
                        {#if app.control}
                          <div class="ap-answer">
                            <input
                              class="input sm ap-input"
                              type="text"
                              placeholder="Type your answer…"
                              aria-label="Answer agent question"
                              disabled={resolvingId === ap.request_id}
                              value={answerDrafts[ap.request_id] ?? ''}
                              oninput={(e) => {
                                answerDrafts = { ...answerDrafts, [ap.request_id]: e.currentTarget.value };
                              }}
                              onkeydown={(e) => {
                                if (e.key === 'Enter') {
                                  e.preventDefault();
                                  submitAnswer(item.session_id, ap.request_id);
                                }
                              }}
                            />
                            <button
                              type="button"
                              class="btn sm primary"
                              disabled={resolvingId === ap.request_id || !(answerDrafts[ap.request_id] ?? '').trim()}
                              onclick={() => submitAnswer(item.session_id, ap.request_id)}
                            >
                              <Send size={11} aria-hidden="true" />Send
                            </button>
                          </div>
                        {/if}
                      </div>
                    {:else}
                      <div class="ap-row">
                        <div class="ap-info">
                          <span class="mono small ap-tool">{ap.tool}</span>
                          <span class="mono small faint ellipsis" title={ap.command_or_path ?? ap.summary}>
                            {ap.command_or_path ?? ap.summary}
                          </span>
                        </div>
                        {#if app.control}
                          <div class="ap-btns">
                            <button
                              type="button"
                              class="btn sm primary"
                              disabled={resolvingId === ap.request_id}
                              onclick={() => void resolve(item.session_id, ap.request_id, 'allow_once')}
                            >
                              <Check size={11} aria-hidden="true" />Allow
                            </button>
                            <button
                              type="button"
                              class="btn sm danger"
                              disabled={resolvingId === ap.request_id}
                              onclick={() => void resolve(item.session_id, ap.request_id, 'deny')}
                            >
                              <X size={11} aria-hidden="true" />Deny
                            </button>
                          </div>
                        {/if}
                      </div>
                    {/if}
                  {/each}
                </div>
              {/if}
            </li>
          {/each}
        </ul>
      </div>
    {/if}
  </div>
{/if}

<style>
  .attention-anchor {
    position: relative;
    flex: none;
  }
  .inbox-pill {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    height: 26px;
    padding: 0 8px;
    border-radius: 999px;
    border: 1px solid color-mix(in srgb, var(--waiting) 45%, var(--border));
    background: var(--waiting-bg);
    color: var(--waiting);
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
    transition: border-color 0.12s ease;
  }
  .inbox-pill:hover {
    border-color: var(--waiting);
  }
  .inbox-cnt {
    font-size: 11px;
    line-height: 1;
  }
  .inbox-pop {
    position: absolute;
    top: calc(100% + 6px);
    right: 0;
    z-index: 60;
    width: min(390px, calc(100vw - 24px));
    max-height: min(440px, 70vh);
    display: flex;
    flex-direction: column;
    background: var(--panel);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius);
    box-shadow: var(--shadow-lg);
    overflow: hidden;
  }
  .inbox-head {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 8px 10px;
    border-bottom: 1px solid var(--border);
    background: var(--panel-2);
    flex: none;
  }
  .inbox-list {
    list-style: none;
    margin: 0;
    padding: 6px;
    overflow: auto;
    display: grid;
    gap: 6px;
  }
  .inbox-item {
    display: grid;
    gap: 6px;
    padding: 8px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
  }
  .item-top {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    min-width: 0;
  }
  .item-meta {
    display: grid;
    min-width: 0;
  }
  .ap-list {
    display: grid;
    gap: 5px;
    padding-top: 6px;
    border-top: 1px solid var(--border);
  }
  .ap-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    min-width: 0;
  }
  .ap-info {
    display: grid;
    min-width: 0;
    flex: 1;
  }
  .ap-tool {
    font-weight: 600;
    color: var(--text);
  }
  .ap-btns {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    flex: none;
  }
  .ap-question {
    flex-direction: column;
    align-items: stretch;
    gap: 6px;
  }
  .ap-prompt {
    color: var(--text);
    white-space: pre-wrap;
    word-break: break-word;
  }
  .ap-answer {
    display: flex;
    align-items: center;
    gap: 6px;
    width: 100%;
  }
  .ap-input {
    flex: 1;
    min-width: 0;
  }
</style>
