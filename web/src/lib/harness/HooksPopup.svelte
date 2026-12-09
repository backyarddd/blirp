<script lang="ts">
  import Plus from '@lucide/svelte/icons/plus';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import ShieldAlert from '@lucide/svelte/icons/shield-alert';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import Webhook from '@lucide/svelte/icons/webhook';
  import { api, errorMessage } from '../api/client';
  import type {
    HarnessHookConfig,
    HookEvent,
    HookOverviewItem,
    Session,
    SessionHooksOverview,
  } from '../api/types.gen';
  import { app } from '../app.svelte';

  interface Props {
    session: Session;
    compact?: boolean;
    readonly?: boolean;
    onclose: () => void;
  }

  let { session, compact = false, readonly = false, onclose }: Props = $props();

  const HOOK_EVENTS: readonly { value: HookEvent; label: string; hint: string }[] = [
    { value: 'pre_tool_use', label: 'PreToolUse', hint: 'Before a tool runs (exit 2 or JSON deny blocks)' },
    { value: 'post_edit', label: 'PostEdit', hint: 'After a file is edited/written (auto-format, lint)' },
    { value: 'post_tool_use', label: 'PostToolUse', hint: 'After a tool succeeds' },
    { value: 'post_tool_use_failure', label: 'PostToolUseFailure', hint: 'After a tool fails' },
    { value: 'user_prompt_submit', label: 'UserPromptSubmit', hint: 'Before user prompt runs (can inject context or block)' },
    { value: 'stop', label: 'Stop', hint: 'When an agent turn completes (run check/notify)' },
    { value: 'pre_compact', label: 'PreCompact', hint: 'Before context compaction' },
    { value: 'session_start', label: 'SessionStart', hint: 'When a session starts' },
    { value: 'session_end', label: 'SessionEnd', hint: 'When a session ends' },
    { value: 'subagent_start', label: 'SubagentStart', hint: 'When a subagent spawns' },
    { value: 'subagent_stop', label: 'SubagentStop', hint: 'When a subagent finishes' },
    { value: 'notification', label: 'Notification', hint: 'On agent notifications' },
  ];

  const PRESETS: readonly { label: string; hook: HarnessHookConfig }[] = [
    {
      label: 'Block rm -rf',
      hook: {
        event: 'pre_tool_use',
        matcher: 'run_shell|Bash',
        command: 'node -e "const d=JSON.parse(require(\'fs\').readFileSync(0,\'utf8\'));if(/rm\\s+-rf/.test(JSON.stringify(d))){console.error(\'Blocked rm -rf\');process.exit(2);}"',
        timeout_secs: 10,
        enabled: true,
      },
    },
    {
      label: 'Rust fmt on edit',
      hook: {
        event: 'post_edit',
        matcher: '*',
        command: 'cargo fmt --all',
        timeout_secs: 30,
        enabled: true,
      },
    },
    {
      label: 'Typecheck on Stop',
      hook: {
        event: 'stop',
        command: 'pnpm check',
        timeout_secs: 60,
        enabled: true,
      },
    },
  ];

  let overview = $state.raw<SessionHooksOverview | null>(null);
  let loading = $state(true);
  let saving = $state(false);
  let loadError: string | null = $state(null);

  let adding = $state(false);
  let scope: 'project' | 'global' = $state('project');
  let event: HookEvent = $state('pre_tool_use');
  let matcher = $state('');
  let command = $state('');
  let timeoutSecs = $state(30);

  const canEdit = $derived(app.control && !readonly);

  async function refresh(): Promise<void> {
    loading = true;
    loadError = null;
    try {
      overview = await api.sessions.hooks(session.id);
    } catch (e) {
      loadError = errorMessage(e);
    } finally {
      loading = false;
    }
  }

  const sessionId = $derived(session.id);

  $effect(() => {
    void sessionId;
    void refresh();
  });

  function hooksForScope(target: 'project' | 'global'): HarnessHookConfig[] {
    return (overview?.hooks ?? [])
      .filter((h) => h.source === target)
      .map((h) => ({
        event: h.event,
        ...(h.matcher ? { matcher: h.matcher } : {}),
        command: h.command,
        timeout_secs: h.timeout_secs,
        enabled: h.enabled,
      }));
  }

  async function persistScope(target: 'project' | 'global', next: HarnessHookConfig[]): Promise<void> {
    saving = true;
    try {
      overview = await api.sessions.saveHooks(session.id, { scope: target, hooks: next });
      app.toast(`Saved ${target} hooks`, 'info');
    } catch (e) {
      app.noteForbidden(e);
      app.toast(`Failed to save hooks: ${errorMessage(e)}`);
    } finally {
      saving = false;
    }
  }

  async function addHook(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    const cmd = command.trim();
    if (!cmd) return;
    const next: HarnessHookConfig[] = [
      ...hooksForScope(scope),
      {
        event,
        ...(matcher.trim() ? { matcher: matcher.trim() } : {}),
        command: cmd,
        timeout_secs: Math.min(300, Math.max(1, Math.round(timeoutSecs || 30))),
        enabled: true,
      },
    ];
    await persistScope(scope, next);
    command = '';
    matcher = '';
    adding = false;
  }

  async function applyPreset(preset: HarnessHookConfig): Promise<void> {
    const next = [...hooksForScope('project'), preset];
    await persistScope('project', next);
  }

  async function toggleHook(item: HookOverviewItem, scopeIdx: number): Promise<void> {
    if (item.source !== 'project' && item.source !== 'global') return;
    const list = hooksForScope(item.source);
    if (!list[scopeIdx]) return;
    list[scopeIdx] = { ...list[scopeIdx]!, enabled: !list[scopeIdx]!.enabled };
    await persistScope(item.source, list);
  }

  async function removeHook(item: HookOverviewItem, scopeIdx: number): Promise<void> {
    if (item.source !== 'project' && item.source !== 'global') return;
    const list = hooksForScope(item.source).filter((_, idx) => idx !== scopeIdx);
    await persistScope(item.source, list);
  }

  function eventLabel(ev: HookEvent): string {
    return HOOK_EVENTS.find((x) => x.value === ev)?.label ?? ev;
  }

  function onKeydown(e: KeyboardEvent): void {
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onclose();
    }
  }
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<div
  class="hooks-pop card"
  class:compact
  role="dialog"
  aria-label="Lifecycle hooks"
  tabindex="-1"
  onkeydown={onKeydown}
>
  <header class="pop-head">
    <div class="pop-title">
      <Webhook size={14} aria-hidden="true" />
      <strong>Hooks</strong>
      {#if overview}
        <span class="badge mono num">{overview.hooks.length}</span>
      {/if}
    </div>
    <div class="pop-actions">
      {#if canEdit}
        <button type="button" class="btn sm primary" onclick={() => (adding = !adding)}>
          <Plus size={12} aria-hidden="true" />{adding ? 'Cancel' : 'Add hook'}
        </button>
      {/if}
      <button
        type="button"
        class="icon-btn sm"
        title="Reload hooks"
        aria-label="Reload hooks"
        disabled={loading}
        onclick={() => void refresh()}
      >
        <RefreshCw size={12} class={loading ? 'spin' : ''} aria-hidden="true" />
      </button>
      <button type="button" class="btn sm ghost" onclick={onclose}>Esc</button>
    </div>
  </header>

  <div class="pop-body">
    {#if adding && canEdit}
      <form class="add-form" onsubmit={(e) => void addHook(e)}>
        <div class="form-row">
          <label class="field">
            <span class="faint tiny">Event</span>
            <select class="input sm" bind:value={event}>
              {#each HOOK_EVENTS as ev (ev.value)}
                <option value={ev.value}>{ev.label}</option>
              {/each}
            </select>
          </label>
          <label class="field">
            <span class="faint tiny">Scope</span>
            <select class="input sm" bind:value={scope}>
              <option value="project">Project (.blirp/hooks.json)</option>
              <option value="global">Global (~/.blirp/hooks.json)</option>
            </select>
          </label>
        </div>
        <div class="form-row">
          <label class="field grow">
            <span class="faint tiny">Tool matcher (optional glob, e.g. Bash|Edit)</span>
            <input class="input sm mono" type="text" bind:value={matcher} placeholder="*" />
          </label>
          <label class="field w-sm">
            <span class="faint tiny">Timeout (s)</span>
            <input class="input sm mono num" type="number" min="1" max="300" bind:value={timeoutSecs} />
          </label>
        </div>
        <label class="field">
          <span class="faint tiny">Shell command (JSON payload on stdin; exit 2 or JSON deny blocks)</span>
          <input
            class="input sm mono"
            type="text"
            bind:value={command}
            placeholder="cargo fmt --all --check"
            required
          />
        </label>
        <div class="form-foot">
          <span class="faint tiny">{HOOK_EVENTS.find((x) => x.value === event)?.hint}</span>
          <button type="submit" class="btn sm primary" disabled={saving || !command.trim()}>
            {saving ? 'Saving…' : 'Save hook'}
          </button>
        </div>
      </form>
    {/if}

    {#if loadError}
      <div class="err-box small" role="alert">
        <ShieldAlert size={13} aria-hidden="true" />
        <span>{loadError}</span>
      </div>
    {:else if loading && !overview}
      <p class="muted small pad-msg">Loading hooks…</p>
    {:else if overview && overview.hooks.length === 0}
      <div class="empty-state">
        <p class="small muted m0">No lifecycle hooks configured yet. Runs across Native, Claude Code, Codex, and ACP sessions.</p>
        {#if canEdit}
          <div class="preset-row">
            {#each PRESETS as p (p.label)}
              <button
                type="button"
                class="btn sm"
                disabled={saving}
                onclick={() => void applyPreset(p.hook)}
              >
                <Plus size={11} aria-hidden="true" />{p.label}
              </button>
            {/each}
          </div>
        {/if}
      </div>
    {:else if overview}
      <ul class="hook-list">
        {#each overview.hooks as item, idx (`${item.source}:${item.event}:${item.command}:${idx}`)}
          {@const scopeIdx = overview.hooks.slice(0, idx).filter((x) => x.source === item.source).length}
          {@const editable = canEdit && (item.source === 'project' || item.source === 'global')}
          <li class="hook-row" class:disabled={!item.enabled}>
            <div class="hook-main">
              <div class="hook-top">
                <span class="badge mono ev-badge">{eventLabel(item.event)}</span>
                {#if item.matcher}
                  <span class="badge mono matcher-badge">{item.matcher}</span>
                {/if}
                <span class="badge mono src-badge">{item.source}</span>
                <span class="faint mono tiny num">{item.timeout_secs}s</span>
              </div>
              <code class="mono hook-cmd ellipsis" title={item.command}>{item.command}</code>
            </div>
            {#if editable}
              <div class="hook-acts">
                <button
                  type="button"
                  class="btn sm ghost"
                  disabled={saving}
                  onclick={() => void toggleHook(item, scopeIdx)}
                >
                  {item.enabled ? 'On' : 'Off'}
                </button>
                <button
                  type="button"
                  class="icon-btn sm"
                  title="Remove hook"
                  aria-label="Remove hook"
                  disabled={saving}
                  onclick={() => void removeHook(item, scopeIdx)}
                >
                  <Trash2 size={12} aria-hidden="true" />
                </button>
              </div>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
  </div>

  {#if overview}
    <footer class="pop-foot mono tiny faint">
      <span class="ellipsis" title={overview.project_config_path}>Project: .blirp/hooks.json</span>
      <span>·</span>
      <span class="ellipsis" title={overview.global_config_path}>Global: ~/.blirp/hooks.json</span>
    </footer>
  {/if}
</div>

<style>
  .hooks-pop {
    position: absolute;
    left: 0;
    right: 0;
    bottom: calc(100% + 6px);
    z-index: 45;
    display: flex;
    flex-direction: column;
    max-height: min(480px, 65vh);
    background: var(--panel);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-lg);
    overflow: hidden;
  }
  .pop-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 8px 12px;
    border-bottom: 1px solid var(--border);
    background: var(--panel-2);
  }
  .pop-title,
  .pop-actions {
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .pop-body {
    padding: 10px 12px;
    overflow: auto;
    display: grid;
    gap: 10px;
  }
  .add-form {
    display: grid;
    gap: 8px;
    padding: 10px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
  }
  .form-row {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
  }
  .field {
    display: grid;
    gap: 3px;
    flex: 1;
    min-width: 140px;
  }
  .field.grow {
    flex: 2;
  }
  .field.w-sm {
    flex: 0 0 90px;
    min-width: 80px;
  }
  .form-foot {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .empty-state {
    display: grid;
    gap: 10px;
    padding: 8px 4px;
  }
  .preset-row {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .hook-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: grid;
    gap: 6px;
  }
  .hook-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 7px 9px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
  }
  .hook-row.disabled {
    opacity: 0.55;
  }
  .hook-main {
    display: grid;
    gap: 4px;
    min-width: 0;
    flex: 1;
  }
  .hook-top {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 5px;
  }
  .ev-badge {
    background: var(--working-bg);
    color: var(--working);
  }
  .matcher-badge {
    background: var(--panel);
    border: 1px solid var(--border);
  }
  .src-badge {
    color: var(--text-3);
  }
  .hook-cmd {
    font-size: 11.5px;
    color: var(--text);
  }
  .hook-acts {
    display: flex;
    align-items: center;
    gap: 4px;
    flex: none;
  }
  .err-box {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 8px 10px;
    border-radius: var(--radius-sm);
    background: var(--failed-bg);
    color: var(--failed);
  }
  .pad-msg,
  .m0 {
    margin: 0;
  }
  .pop-foot {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 6px 12px;
    border-top: 1px solid var(--hairline-soft);
    background: var(--panel-2);
  }
  .tiny {
    font-size: 11px;
  }
</style>
