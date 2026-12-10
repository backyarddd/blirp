<script lang="ts">
  import Plus from '@lucide/svelte/icons/plus';
  import Play from '@lucide/svelte/icons/play';
  import Trash from '@lucide/svelte/icons/trash-2';
  import KeyRound from '@lucide/svelte/icons/key-round';
  import Copy from '@lucide/svelte/icons/copy';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import Clock from '@lucide/svelte/icons/clock';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import { api } from '../../lib/api/client';
  import type {
    Automation,
    AutomationRun,
    AutomationRunStatus,
    PermissionMode,
    ProjectSummary,
    RotateWebhookSecretResponse,
  } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { dialogs } from '../../lib/dialogs.svelte';
  import { Resource } from '../../lib/resource.svelte';
  import { href } from '../../lib/router';
  import { formatDateTime, formatRelative } from '../../lib/time';
  import Loadable from '../../lib/components/Loadable.svelte';

  let { project }: { project: ProjectSummary } = $props();
  const pid = $derived(project.id);

  const list = new Resource(() => api.automations.list(pid));
  $effect(() => {
    void list.load();
  });

  const PRESETS: { label: string; value: string }[] = [
    { label: 'Every 1h', value: 'every 1h' },
    { label: 'Every 6h', value: 'every 6h' },
    { label: 'Daily 09:00 UTC', value: '0 9 * * *' },
    { label: 'Weekdays 09:00 UTC', value: '0 9 * * 1-5' },
  ];

  let showCreate = $state(false);
  let name = $state('');
  let prompt = $state('');
  let schedule = $state('every 1h');
  let permissionMode: PermissionMode = $state('auto_edit');
  let worktree = $state(true);
  let enabled = $state(true);
  let creating = $state(false);

  let busyIds: Record<string, boolean> = $state({});
  let expandedRuns: Record<string, boolean> = $state({});
  let runsByAuto: Record<string, AutomationRun[]> = $state({});
  let loadingRuns: Record<string, boolean> = $state({});
  let revealedSecrets: Record<string, RotateWebhookSecretResponse> = $state({});

  function resetForm(): void {
    name = '';
    prompt = '';
    schedule = 'every 1h';
    permissionMode = 'auto_edit';
    worktree = true;
    enabled = true;
  }

  function formatFuture(ts: number): string {
    const diff = ts - Date.now();
    if (diff <= 0) return 'due now';
    const mins = Math.round(diff / 60_000);
    if (mins < 60) return `in ${Math.max(1, mins)}m`;
    const hours = Math.round(mins / 60);
    if (hours < 48) return `in ${hours}h`;
    const days = Math.round(hours / 24);
    return `in ${days}d`;
  }

  function statusLabel(status: AutomationRunStatus): string {
    switch (status) {
      case 'running':
        return 'Running';
      case 'completed':
        return 'Completed';
      case 'failed':
        return 'Failed';
      case 'skipped_overlap':
        return 'Skipped (overlap)';
    }
  }

  function statusClass(status: AutomationRunStatus): string {
    switch (status) {
      case 'running':
        return 'badge info';
      case 'completed':
        return 'badge ok';
      case 'failed':
        return 'badge err';
      case 'skipped_overlap':
        return 'badge warn';
    }
  }

  async function createAutomation(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (creating) return;
    const trimmedName = name.trim();
    const trimmedPrompt = prompt.trim();
    const trimmedSchedule = schedule.trim();
    if (!trimmedName || !trimmedPrompt || !trimmedSchedule) return;
    creating = true;
    const created = await app.act(
      () =>
        api.automations.create({
          project_id: pid,
          name: trimmedName,
          prompt: trimmedPrompt,
          schedule: trimmedSchedule,
          permission_mode: permissionMode,
          worktree,
          enabled,
        }),
      'Automation created',
    );
    creating = false;
    if (created) {
      list.data = [created, ...(list.data ?? [])];
      resetForm();
      showCreate = false;
    }
  }

  async function toggleEnabled(a: Automation): Promise<void> {
    if (busyIds[a.id]) return;
    busyIds = { ...busyIds, [a.id]: true };
    const updated = await app.act(() => api.automations.patch(a.id, { enabled: !a.enabled }));
    busyIds = { ...busyIds, [a.id]: false };
    if (updated) {
      list.data = (list.data ?? []).map((item) => (item.id === updated.id ? updated : item));
    }
  }

  async function runNow(a: Automation): Promise<void> {
    if (busyIds[a.id]) return;
    busyIds = { ...busyIds, [a.id]: true };
    const resp = await app.act(() => api.automations.runNow(a.id));
    busyIds = { ...busyIds, [a.id]: false };
    if (resp) {
      if (resp.run.status === 'skipped_overlap') {
        app.toast('Previous run is still active; skipped overlap.', 'info');
      } else {
        app.toast(`Started "${a.name}"`, 'info');
      }
      expandedRuns = { ...expandedRuns, [a.id]: true };
      await loadRuns(a.id);
    }
  }

  async function rotateSecret(a: Automation): Promise<void> {
    if (busyIds[a.id]) return;
    busyIds = { ...busyIds, [a.id]: true };
    const resp = await app.act(
      () => api.automations.rotateWebhookSecret(a.id),
      'Webhook secret generated (shown once)',
    );
    busyIds = { ...busyIds, [a.id]: false };
    if (resp) {
      revealedSecrets = { ...revealedSecrets, [a.id]: resp };
      list.data = (list.data ?? []).map((item) =>
        item.id === a.id ? { ...item, webhook_enabled: true } : item,
      );
    }
  }

  async function removeAutomation(a: Automation): Promise<void> {
    if (busyIds[a.id]) return;
    const ok = await dialogs.confirm({
      title: 'Delete automation?',
      body: `Delete "${a.name}" and its run history? Any configured webhook secret will be removed.`,
      confirm: 'Delete',
      danger: true,
    });
    if (!ok) return;
    busyIds = { ...busyIds, [a.id]: true };
    const res = await app.act(async () => {
      await api.automations.remove(a.id);
      return true;
    }, 'Automation deleted');
    busyIds = { ...busyIds, [a.id]: false };
    if (res) {
      list.data = (list.data ?? []).filter((item) => item.id !== a.id);
    }
  }

  async function loadRuns(id: string): Promise<void> {
    loadingRuns = { ...loadingRuns, [id]: true };
    const runs = await app.act(() => api.automations.runs(id, 25));
    loadingRuns = { ...loadingRuns, [id]: false };
    if (runs) {
      runsByAuto = { ...runsByAuto, [id]: runs };
    }
  }

  async function toggleRuns(id: string): Promise<void> {
    const next = !expandedRuns[id];
    expandedRuns = { ...expandedRuns, [id]: next };
    if (next) {
      await loadRuns(id);
    }
  }

  async function copyText(text: string, label: string): Promise<void> {
    try {
      await navigator.clipboard.writeText(text);
      app.toast(`Copied ${label}`, 'info');
    } catch {
      app.toast(`Could not copy ${label}`);
    }
  }

  function curlSnippet(resp: RotateWebhookSecretResponse): string {
    const url = `${location.origin}${resp.webhook_path}`;
    return [
      `SECRET="${resp.secret}"`,
      `BODY='{"event":"trigger"}'`,
      `SIG=$(printf '%s' "$BODY" | openssl dgst -sha256 -hmac "$SECRET" | awk '{print $2}')`,
      `curl -X POST "${url}" -H "Content-Type: application/json" -H "X-Blirp-Signature-256: sha256=$SIG" -d "$BODY"`,
    ].join(' && \\\n  ');
  }
</script>

<div class="section">
  <div class="row wrap head">
    <div>
      <h2 class="section-title">Automations</h2>
      <p class="muted small">
        Scheduled daemon jobs and HMAC-authenticated webhooks that launch local harness sessions.
      </p>
    </div>
    <span class="spacer"></span>
    {#if app.control}
      <button
        type="button"
        class="btn primary sm"
        onclick={() => {
          showCreate = !showCreate;
        }}
      >
        <Plus size={15} aria-hidden="true" />
        {showCreate ? 'Close form' : 'New automation'}
      </button>
    {/if}
  </div>

  {#if showCreate && app.control}
    <form class="card panel-pad form-grid" onsubmit={createAutomation}>
      <label class="field">
        <span class="label">Name</span>
        <input
          class="input"
          bind:value={name}
          placeholder="Nightly test & triage"
          required
          disabled={creating}
        />
      </label>

      <label class="field">
        <span class="label">Prompt</span>
        <textarea
          class="input"
          rows="4"
          bind:value={prompt}
          placeholder="Run the test suite, inspect failures, and summarize findings."
          required
          disabled={creating}
        ></textarea>
      </label>

      <div class="field">
        <label class="label" for="auto-schedule">Schedule (interval or 5-field UTC cron)</label>
        <input
          id="auto-schedule"
          class="input mono"
          bind:value={schedule}
          placeholder="every 1h or 0 9 * * 1-5"
          required
          disabled={creating}
        />
        <div class="row wrap presets">
          {#each PRESETS as preset (preset.value)}
            <button
              type="button"
              class="btn ghost sm"
              disabled={creating}
              onclick={() => {
                schedule = preset.value;
              }}>{preset.label}</button
            >
          {/each}
        </div>
      </div>

      <div class="row wrap controls">
        <label class="field inline">
          <span class="label">Permission mode</span>
          <select class="input" bind:value={permissionMode} disabled={creating}>
            <option value="auto_edit">Auto-edit</option>
            <option value="plan">Plan (read-only)</option>
          </select>
        </label>

        <label class="check">
          <input type="checkbox" bind:checked={worktree} disabled={creating} />
          <span>Isolate in git worktree</span>
        </label>

        <label class="check">
          <input type="checkbox" bind:checked={enabled} disabled={creating} />
          <span>Enabled</span>
        </label>
      </div>

      <div class="row actions">
        <button
          type="submit"
          class="btn primary sm"
          disabled={creating || !name.trim() || !prompt.trim() || !schedule.trim()}
        >
          {creating ? 'Creating…' : 'Create automation'}
        </button>
        <button
          type="button"
          class="btn sm"
          disabled={creating}
          onclick={() => {
            showCreate = false;
            resetForm();
          }}>Cancel</button
        >
      </div>
    </form>
  {/if}

  <Loadable
    loading={list.loading}
    error={list.error}
    empty={(list.data?.length ?? 0) === 0}
    emptyText="No automations for this project yet."
    onretry={() => list.load()}
  >
    <div class="auto-list">
      {#each list.data ?? [] as a (a.id)}
          {@const latestRun = runsByAuto[a.id]?.[0] ?? null}
          {@const revealed = revealedSecrets[a.id] ?? null}
          <article class="card panel-pad auto-card">
            <div class="row wrap auto-head">
              <div class="auto-title">
                <strong>{a.name}</strong>
                <span class="badge mono">{a.schedule}</span>
                <span class="badge">{a.permission_mode === 'plan' ? 'Plan' : 'Auto-edit'}</span>
                {#if a.worktree}
                  <span class="badge">Worktree</span>
                {/if}
                {#if !a.enabled}
                  <span class="badge muted">Paused</span>
                {/if}
                {#if latestRun}
                  <span class={statusClass(latestRun.status)}>{statusLabel(latestRun.status)}</span>
                {/if}
              </div>
              <span class="spacer"></span>
              <div class="row wrap auto-actions">
                {#if app.control}
                  <button
                    type="button"
                    class="btn sm"
                    disabled={busyIds[a.id]}
                    onclick={() => toggleEnabled(a)}
                  >
                    {a.enabled ? 'Disable' : 'Enable'}
                  </button>
                  <button
                    type="button"
                    class="btn primary sm"
                    disabled={busyIds[a.id]}
                    onclick={() => runNow(a)}
                  >
                    <Play size={13} aria-hidden="true" />
                    Run now
                  </button>
                  <button
                    type="button"
                    class="btn ghost sm danger"
                    aria-label="Delete {a.name}"
                    disabled={busyIds[a.id]}
                    onclick={() => removeAutomation(a)}
                  >
                    <Trash size={14} aria-hidden="true" />
                  </button>
                {/if}
              </div>
            </div>

            <p class="prompt-preview small">{a.prompt}</p>

            <div class="row wrap meta small muted">
              <span class="row meta-item">
                <Clock size={13} aria-hidden="true" />
                {#if a.enabled && a.next_run_at !== null}
                  Next run: <span title={formatDateTime(a.next_run_at)}>{formatFuture(a.next_run_at)}</span>
                {:else}
                  Schedule paused
                {/if}
              </span>
              {#if a.last_run_at !== null}
                <span>
                  Last run: <span title={formatDateTime(a.last_run_at)}>{formatRelative(a.last_run_at)}</span>
                </span>
              {/if}
              <span>Webhook: {a.webhook_enabled ? 'enabled' : 'off'}</span>
            </div>

            {#if app.admin}
              <div class="webhook-bar row wrap">
                <span class="small muted mono">/api/automations/{a.id}/webhook</span>
                <span class="spacer"></span>
                <button
                  type="button"
                  class="btn ghost sm"
                  disabled={busyIds[a.id]}
                  onclick={() => rotateSecret(a)}
                >
                  <KeyRound size={13} aria-hidden="true" />
                  {a.webhook_enabled ? 'Rotate webhook secret' : 'Enable webhook & generate secret'}
                </button>
              </div>
            {/if}

            {#if revealed}
              <div class="secret-box">
                <div class="row wrap">
                  <strong class="small">Webhook secret (shown once)</strong>
                  <span class="spacer"></span>
                  <button
                    type="button"
                    class="btn ghost sm"
                    onclick={() => copyText(revealed.secret, 'webhook secret')}
                  >
                    <Copy size={13} aria-hidden="true" />
                    Copy secret
                  </button>
                  <button
                    type="button"
                    class="btn ghost sm"
                    onclick={() => copyText(curlSnippet(revealed), 'curl command')}
                  >
                    <Copy size={13} aria-hidden="true" />
                    Copy curl
                  </button>
                </div>
                <pre class="code-block mono small">{revealed.secret}</pre>
                <pre class="code-block mono small">{curlSnippet(revealed)}</pre>
              </div>
            {/if}

            <div class="runs-section">
              <div class="row">
                <button type="button" class="btn ghost sm" onclick={() => toggleRuns(a.id)}>
                  {#if expandedRuns[a.id]}
                    <ChevronDown size={14} aria-hidden="true" />
                  {:else}
                    <ChevronRight size={14} aria-hidden="true" />
                  {/if}
                  Run history
                </button>
                {#if expandedRuns[a.id]}
                  <button
                    type="button"
                    class="btn ghost sm"
                    aria-label="Refresh run history"
                    disabled={loadingRuns[a.id]}
                    onclick={() => loadRuns(a.id)}
                  >
                    <RefreshCw size={13} aria-hidden="true" />
                  </button>
                {/if}
              </div>

              {#if expandedRuns[a.id]}
                {#if loadingRuns[a.id] && !(runsByAuto[a.id]?.length)}
                  <p class="muted small">Loading runs…</p>
                {:else if !(runsByAuto[a.id]?.length)}
                  <p class="muted small">No runs recorded yet.</p>
                {:else}
                  <ul class="run-list">
                    {#each runsByAuto[a.id] as run (run.id)}
                      <li class="row wrap run-row small">
                        <span class={statusClass(run.status)}>{statusLabel(run.status)}</span>
                        <span class="badge mono">{run.trigger}</span>
                        <span class="muted" title={formatDateTime(run.started_at)}>
                          {formatRelative(run.started_at)}
                        </span>
                        {#if run.session_id}
                          <a class="link" href={href.sessions(run.session_id)}>Open session</a>
                        {/if}
                        {#if run.error}
                          <span class="err-text">{run.error}</span>
                        {:else if run.summary}
                          <span class="muted">{run.summary}</span>
                        {/if}
                      </li>
                    {/each}
                  </ul>
                {/if}
              {/if}
            </div>
          </article>
      {/each}
    </div>
  </Loadable>
</div>

<style>
  .section {
    display: flex;
    flex-direction: column;
    gap: 16px;
  }
  .section-title {
    margin: 0 0 4px;
    font-size: 1.05rem;
  }
  .form-grid {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }
  .field {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .field.inline {
    min-width: 180px;
  }
  .label {
    font-size: 0.82rem;
    color: var(--text-muted);
  }
  .presets {
    gap: 6px;
    margin-top: 2px;
  }
  .controls {
    gap: 16px;
    align-items: center;
  }
  .check {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: 0.88rem;
  }
  .actions {
    gap: 8px;
  }
  .auto-list {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }
  .auto-card {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .auto-head {
    gap: 8px;
    align-items: center;
  }
  .auto-title {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
  }
  .auto-actions {
    gap: 6px;
  }
  .prompt-preview {
    margin: 0;
    white-space: pre-wrap;
    color: var(--text-muted);
  }
  .meta {
    gap: 14px;
  }
  .meta-item {
    gap: 4px;
  }
  .webhook-bar {
    gap: 8px;
    padding-top: 8px;
    border-top: 1px solid var(--border);
    align-items: center;
  }
  .secret-box {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 10px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--bg-subtle, rgba(127, 127, 127, 0.08));
  }
  .code-block {
    margin: 0;
    padding: 8px;
    border-radius: 6px;
    overflow-x: auto;
    background: var(--bg, rgba(0, 0, 0, 0.15));
  }
  .runs-section {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding-top: 6px;
    border-top: 1px solid var(--border);
  }
  .run-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .run-row {
    gap: 8px;
    align-items: center;
  }
  .err-text {
    color: var(--danger, #e5534b);
  }
</style>
