<script lang="ts">
  import { untrack } from 'svelte';
  import Pencil from '@lucide/svelte/icons/pencil';
  import Plus from '@lucide/svelte/icons/plus';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import X from '@lucide/svelte/icons/x';
  import { api, errorMessage } from '../../lib/api/client';
  import type {
    Config,
    EffortLevel,
    HarnessConfig,
    HarnessHookConfig,
    HookEvent,
    PermissionMode,
    ProviderInfo,
    SessionPreset,
    SettingsView,
  } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { EFFORT_ORDER, PERMISSION_ORDER, effortLabel, permissionLabel } from '../../lib/harness/stream.svelte';

  let { settings, onsaved }: { settings: SettingsView; onsaved: (s: SettingsView) => void } = $props();

  const HOOK_EVENTS: readonly { id: HookEvent; label: string }[] = [
    { id: 'session_start', label: 'Session start' },
    { id: 'user_prompt_submit', label: 'User prompt submit' },
    { id: 'pre_tool_use', label: 'Pre tool use' },
    { id: 'post_edit', label: 'Post edit' },
    { id: 'post_tool_use', label: 'Post tool use' },
    { id: 'post_tool_use_failure', label: 'Post tool use failure' },
    { id: 'notification', label: 'Notification' },
    { id: 'subagent_start', label: 'Subagent start' },
    { id: 'subagent_stop', label: 'Subagent stop' },
    { id: 'pre_compact', label: 'Pre compact' },
    { id: 'stop', label: 'Stop' },
    { id: 'session_end', label: 'Session end' },
  ];

  const HOOK_LABELS: Record<HookEvent, string> = Object.fromEntries(
    HOOK_EVENTS.map((e) => [e.id, e.label]),
  ) as Record<HookEvent, string>;

  let saving = $state(false);
  let providers: ProviderInfo[] = $state.raw([]);

  $effect(() => {
    void api.providers
      .list(false)
      .then((res) => {
        providers = res.providers;
      })
      .catch(() => {
        // Optional provider/model hints
      });
  });

  async function saveConfig(mutate: (c: Config) => Config, msg = 'Saved'): Promise<boolean> {
    saving = true;
    try {
      const next = mutate(settings.config);
      const updated = await api.settings.patch({ config: next, base: settings.config });
      onsaved(updated);
      app.toast(msg, 'info');
      return true;
    } catch (e) {
      app.noteForbidden(e);
      app.toast(errorMessage(e));
      return false;
    } finally {
      saving = false;
    }
  }

  // Card 1: Custom rules & allow/deny glob chips
  let customRulesDraft = $state(untrack(() => settings.config.harness.custom_rules ?? ''));
  let syncedCustomRules = $state(untrack(() => settings.config.harness.custom_rules ?? ''));
  let allowInput = $state('');
  let denyInput = $state('');

  // Card 4: Webhook URL
  let webhookDraft = $state(untrack(() => settings.config.harness.webhook_url ?? ''));
  let syncedWebhook = $state(untrack(() => settings.config.harness.webhook_url ?? ''));
  let webhookError: string | null = $state(null);

  $effect(() => {
    const sr = settings.config.harness.custom_rules ?? '';
    if (sr !== syncedCustomRules) {
      syncedCustomRules = sr;
      customRulesDraft = sr;
    }
    const sw = settings.config.harness.webhook_url ?? '';
    if (sw !== syncedWebhook) {
      syncedWebhook = sw;
      webhookDraft = sw;
    }
  });

  const customRulesDirty = $derived(
    customRulesDraft.trim() !== (settings.config.harness.custom_rules ?? '').trim(),
  );
  const webhookDirty = $derived(
    webhookDraft.trim() !== (settings.config.harness.webhook_url ?? '').trim(),
  );

  async function saveCustomRules(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!app.admin || saving) return;
    const trimmed = customRulesDraft.trim();
    const ok = await saveConfig((c) => {
      const nextHarness: HarnessConfig = { ...c.harness };
      if (trimmed) nextHarness.custom_rules = trimmed;
      else delete nextHarness.custom_rules;
      return { ...c, harness: nextHarness };
    }, 'Custom system rules saved');
    if (ok) {
      syncedCustomRules = trimmed;
      customRulesDraft = trimmed;
    }
  }

  async function addRule(kind: 'allow' | 'deny', e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!app.admin || saving) return;
    const value = (kind === 'allow' ? allowInput : denyInput).trim();
    if (!value) return;
    const existing = kind === 'allow' ? settings.config.harness.allow_rules : settings.config.harness.deny_rules;
    if (existing.includes(value)) {
      app.toast(`Rule "${value}" is already in the ${kind} list.`);
      return;
    }
    const ok = await saveConfig((c) => ({
      ...c,
      harness:
        kind === 'allow'
          ? { ...c.harness, allow_rules: [...c.harness.allow_rules, value] }
          : { ...c.harness, deny_rules: [...c.harness.deny_rules, value] },
    }), `Added ${kind} rule`);
    if (ok) {
      if (kind === 'allow') allowInput = '';
      else denyInput = '';
    }
  }

  async function removeRule(kind: 'allow' | 'deny', rule: string): Promise<void> {
    if (!app.admin || saving) return;
    await saveConfig((c) => ({
      ...c,
      harness:
        kind === 'allow'
          ? { ...c.harness, allow_rules: c.harness.allow_rules.filter((r) => r !== rule) }
          : { ...c.harness, deny_rules: c.harness.deny_rules.filter((r) => r !== rule) },
    }), `Removed ${kind} rule`);
  }

  // Card 2: Lifecycle Shell Hooks CRUD
  let hookFormOpen = $state(false);
  let editingHookIndex: number | null = $state(null);
  let hookEvent: HookEvent = $state('post_edit');
  let hookMatcher = $state('');
  let hookCommand = $state('');
  let hookTimeout = $state(30);
  let hookEnabled = $state(true);

  function openAddHook(): void {
    editingHookIndex = null;
    hookEvent = 'post_edit';
    hookMatcher = '';
    hookCommand = '';
    hookTimeout = 30;
    hookEnabled = true;
    hookFormOpen = true;
  }

  function openEditHook(idx: number, h: HarnessHookConfig): void {
    editingHookIndex = idx;
    hookEvent = h.event;
    hookMatcher = h.matcher ?? '';
    hookCommand = h.command;
    hookTimeout = h.timeout_secs;
    hookEnabled = h.enabled;
    hookFormOpen = true;
  }

  function cancelHookForm(): void {
    hookFormOpen = false;
    editingHookIndex = null;
  }

  async function submitHook(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!app.admin || saving) return;
    const cmd = hookCommand.trim();
    if (!cmd) return;
    const matcher = hookMatcher.trim();
    const timeout = Math.min(300, Math.max(1, Math.round(Number(hookTimeout) || 30)));
    const entry: HarnessHookConfig = {
      event: hookEvent,
      command: cmd,
      timeout_secs: timeout,
      enabled: hookEnabled,
      ...(matcher ? { matcher } : {}),
    };
    const editIdx = editingHookIndex;
    const ok = await saveConfig((c) => {
      const nextHooks =
        editIdx === null
          ? [...c.harness.hooks, entry]
          : c.harness.hooks.map((item, i) => (i === editIdx ? entry : item));
      return { ...c, harness: { ...c.harness, hooks: nextHooks } };
    }, editIdx === null ? 'Hook added' : 'Hook updated');
    if (ok) {
      cancelHookForm();
    }
  }

  async function toggleHook(idx: number, enabled: boolean): Promise<void> {
    if (!app.admin || saving) return;
    await saveConfig(
      (c) => ({
        ...c,
        harness: {
          ...c.harness,
          hooks: c.harness.hooks.map((h, i) => (i === idx ? { ...h, enabled } : h)),
        },
      }),
      enabled ? 'Hook enabled' : 'Hook disabled',
    );
  }

  async function deleteHook(idx: number): Promise<void> {
    if (!app.admin || saving) return;
    const ok = await saveConfig(
      (c) => ({
        ...c,
        harness: {
          ...c.harness,
          hooks: c.harness.hooks.filter((_, i) => i !== idx),
        },
      }),
      'Hook removed',
    );
    if (!ok) return;
    if (editingHookIndex === idx) {
      cancelHookForm();
    } else if (editingHookIndex !== null && idx < editingHookIndex) {
      editingHookIndex -= 1;
    }
  }

  // Card 3: Session Presets CRUD
  let presetFormOpen = $state(false);
  let presetName = $state('');
  let presetProvider = $state(untrack(() => settings.config.harness.default_provider));
  let presetModel = $state(untrack(() => settings.config.harness.default_model));
  let presetEffort: EffortLevel = $state(untrack(() => settings.config.harness.default_effort));
  let presetPermission: PermissionMode = $state(untrack(() => settings.config.harness.default_permission_mode));
  let presetWorktree = $state(untrack(() => settings.config.sessions.worktree_default));

  const presetProviderObj = $derived(providers.find((p) => p.id === presetProvider));

  function openAddPreset(): void {
    presetName = '';
    presetProvider = settings.config.harness.default_provider;
    presetModel = settings.config.harness.default_model;
    presetEffort = settings.config.harness.default_effort;
    presetPermission = settings.config.harness.default_permission_mode;
    presetWorktree = settings.config.sessions.worktree_default;
    presetFormOpen = true;
  }

  async function submitPreset(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!app.admin || saving) return;
    const name = presetName.trim();
    const providerId = presetProvider.trim();
    const modelId = presetModel.trim();
    if (!name || !providerId || !modelId) return;
    if (settings.config.harness.presets.some((p) => p.name === name)) {
      app.toast(`A preset named "${name}" already exists.`);
      return;
    }
    const entry: SessionPreset = {
      name,
      provider_id: providerId,
      model_id: modelId,
      effort: presetEffort,
      permission_mode: presetPermission,
      worktree: presetWorktree,
    };
    const ok = await saveConfig(
      (c) => ({ ...c, harness: { ...c.harness, presets: [...c.harness.presets, entry] } }),
      `Preset "${name}" added`,
    );
    if (ok) {
      presetName = '';
      presetFormOpen = false;
    }
  }

  async function deletePreset(name: string): Promise<void> {
    if (!app.admin || saving) return;
    await saveConfig(
      (c) => ({
        ...c,
        harness: { ...c.harness, presets: c.harness.presets.filter((p) => p.name !== name) },
      }),
      `Preset "${name}" removed`,
    );
  }

  // Card 4: Trusted Projects & Webhook
  async function revokeTrustedMcp(project: string): Promise<void> {
    if (!app.admin || saving) return;
    await saveConfig(
      (c) => ({
        ...c,
        harness: {
          ...c.harness,
          trusted_mcp_projects: c.harness.trusted_mcp_projects.filter((p) => p !== project),
        },
      }),
      'Revoked project MCP trust',
    );
  }

  async function revokeTrustedWorktree(project: string): Promise<void> {
    if (!app.admin || saving) return;
    await saveConfig(
      (c) => ({
        ...c,
        harness: {
          ...c.harness,
          trusted_worktree_projects: c.harness.trusted_worktree_projects.filter((p) => p !== project),
        },
      }),
      'Revoked worktree script trust',
    );
  }

  async function saveWebhook(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!app.admin || saving) return;
    webhookError = null;
    const trimmed = webhookDraft.trim();
    if (trimmed && !/^https?:\/\//i.test(trimmed)) {
      webhookError = 'Webhook URL must start with http:// or https://.';
      return;
    }
    const ok = await saveConfig((c) => {
      const nextHarness: HarnessConfig = { ...c.harness };
      if (trimmed) nextHarness.webhook_url = trimmed;
      else delete nextHarness.webhook_url;
      return { ...c, harness: nextHarness };
    }, trimmed ? 'Webhook URL saved' : 'Webhook URL cleared');
    if (ok) {
      syncedWebhook = trimmed;
      webhookDraft = trimmed;
    }
  }
</script>

<section class="card panel-pad" aria-labelledby="rules-system-h">
  <div class="card-head">
    <div>
      <h2 class="h" id="rules-system-h">System Rules &amp; Permissions</h2>
      <p class="hint sub-gap">Custom instructions injected into every session and global tool allow/deny glob patterns.</p>
    </div>
    {#if !app.admin}
      <span class="badge">Read-only</span>
    {/if}
  </div>

  <form class="top" onsubmit={saveCustomRules}>
    <label class="field" for="rules-custom-text">
      <span>Custom system rules</span>
      <textarea
        id="rules-custom-text"
        class="textarea"
        rows={4}
        placeholder="e.g. Always run tests after editing. Prefer concise commit messages."
        disabled={!app.admin || saving}
        bind:value={customRulesDraft}
      ></textarea>
      <span class="hint">Appended to every harness session prompt alongside project instructions.</span>
    </label>
    {#if app.admin}
      <button type="submit" class="btn sm primary" disabled={saving || !customRulesDirty}>
        {saving ? 'Saving…' : 'Save rules'}
      </button>
    {/if}
  </form>

  <div class="rules-grid">
    <div class="rule-col">
      <div class="label">Permission allow rules</div>
      <p class="hint m0">Glob patterns automatically approved without prompting (e.g. <code>bash:git status*</code>, <code>read:*</code>).</p>
      {#if settings.config.harness.allow_rules.length > 0}
        <div class="chips">
          {#each settings.config.harness.allow_rules as rule (rule)}
            <span class="chip ok">
              <code class="mono">{rule}</code>
              {#if app.admin}
                <button
                  type="button"
                  class="chip-x"
                  aria-label="Remove allow rule {rule}"
                  disabled={saving}
                  onclick={() => void removeRule('allow', rule)}
                >
                  <X size={11} aria-hidden="true" />
                </button>
              {/if}
            </span>
          {/each}
        </div>
      {:else}
        <p class="hint m0">No global allow rules configured.</p>
      {/if}
      {#if app.admin}
        <form class="inline-form" onsubmit={(e) => void addRule('allow', e)}>
          <input
            class="input sm mono grow"
            type="text"
            aria-label="Add allow rule"
            placeholder="tool:pattern"
            disabled={saving}
            bind:value={allowInput}
            spellcheck="false"
          />
          <button type="submit" class="btn sm" disabled={saving || !allowInput.trim()}>
            <Plus size={12} aria-hidden="true" />Add
          </button>
        </form>
      {/if}
    </div>

    <div class="rule-col">
      <div class="label">Permission deny rules</div>
      <p class="hint m0">Glob patterns always blocked before execution (e.g. <code>bash:rm -rf *</code>).</p>
      {#if settings.config.harness.deny_rules.length > 0}
        <div class="chips">
          {#each settings.config.harness.deny_rules as rule (rule)}
            <span class="chip bad">
              <code class="mono">{rule}</code>
              {#if app.admin}
                <button
                  type="button"
                  class="chip-x"
                  aria-label="Remove deny rule {rule}"
                  disabled={saving}
                  onclick={() => void removeRule('deny', rule)}
                >
                  <X size={11} aria-hidden="true" />
                </button>
              {/if}
            </span>
          {/each}
        </div>
      {:else}
        <p class="hint m0">No global deny rules configured.</p>
      {/if}
      {#if app.admin}
        <form class="inline-form" onsubmit={(e) => void addRule('deny', e)}>
          <input
            class="input sm mono grow"
            type="text"
            aria-label="Add deny rule"
            placeholder="tool:pattern"
            disabled={saving}
            bind:value={denyInput}
            spellcheck="false"
          />
          <button type="submit" class="btn sm" disabled={saving || !denyInput.trim()}>
            <Plus size={12} aria-hidden="true" />Add
          </button>
        </form>
      {/if}
    </div>
  </div>
</section>

<section class="card panel-pad" aria-labelledby="rules-hooks-h">
  <div class="card-head">
    <div>
      <h2 class="h" id="rules-hooks-h">Lifecycle Shell Hooks</h2>
      <p class="hint sub-gap">Run shell commands automatically on session lifecycle events (non-zero exit can block pre-hooks).</p>
    </div>
    {#if app.admin && !hookFormOpen}
      <button type="button" class="btn sm primary" onclick={openAddHook}>
        <Plus size={13} aria-hidden="true" />Add hook
      </button>
    {/if}
  </div>

  {#if settings.config.harness.hooks.length === 0 && !hookFormOpen}
    <p class="muted small top m0">No lifecycle hooks configured in <code>config.toml</code>.</p>
  {:else if settings.config.harness.hooks.length > 0}
    <ul class="list top">
      {#each settings.config.harness.hooks as h, idx (`${h.event}-${h.command}-${idx}`)}
        <li class="item-row" class:disabled-row={!h.enabled}>
          <div class="item-main">
            <div class="row wrap">
              <label class="check m0">
                <input
                  type="checkbox"
                  aria-label="Enable hook for {HOOK_LABELS[h.event]}"
                  disabled={!app.admin || saving}
                  checked={h.enabled}
                  onchange={(e) => void toggleHook(idx, e.currentTarget.checked)}
                />
                <span class="badge accent">{HOOK_LABELS[h.event]}</span>
              </label>
              {#if h.matcher}
                <span class="badge mono" title="Matcher">{h.matcher}</span>
              {/if}
              <span class="badge mono num">{h.timeout_secs}s</span>
            </div>
            <code class="cmd-line mono">{h.command}</code>
          </div>
          {#if app.admin}
            <div class="row">
              <button
                type="button"
                class="btn sm"
                disabled={saving}
                onclick={() => openEditHook(idx, h)}
              >
                <Pencil size={12} aria-hidden="true" />Edit
              </button>
              <button
                type="button"
                class="btn sm danger"
                aria-label="Delete hook"
                disabled={saving}
                onclick={() => void deleteHook(idx)}
              >
                <Trash2 size={12} aria-hidden="true" />
              </button>
            </div>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}

  {#if hookFormOpen && app.admin}
    <form class="sub-form top" onsubmit={submitHook}>
      <div class="sub-form-title">{editingHookIndex === null ? 'Add lifecycle hook' : 'Edit lifecycle hook'}</div>
      <div class="grid-3">
        <label class="field" for="hook-event">
          <span>Event</span>
          <select id="hook-event" class="select" bind:value={hookEvent}>
            {#each HOOK_EVENTS as ev (ev.id)}
              <option value={ev.id}>{ev.label}</option>
            {/each}
          </select>
        </label>

        <label class="field" for="hook-matcher">
          <span>Matcher (optional)</span>
          <input
            id="hook-matcher"
            class="input mono"
            type="text"
            placeholder="e.g. bash or *.rs"
            bind:value={hookMatcher}
            spellcheck="false"
          />
        </label>

        <label class="field" for="hook-timeout">
          <span>Timeout (secs)</span>
          <input
            id="hook-timeout"
            class="input mono num"
            type="number"
            min={1}
            max={300}
            bind:value={hookTimeout}
          />
        </label>
      </div>

      <label class="field" for="hook-command">
        <span>Shell command</span>
        <input
          id="hook-command"
          class="input mono"
          type="text"
          required
          placeholder="e.g. cargo fmt --check"
          bind:value={hookCommand}
          spellcheck="false"
        />
      </label>

      <div class="row wrap">
        <label class="check">
          <input type="checkbox" bind:checked={hookEnabled} />
          <span>Enabled</span>
        </label>
        <span class="spacer"></span>
        <button type="button" class="btn sm" onclick={cancelHookForm}>Cancel</button>
        <button type="submit" class="btn sm primary" disabled={saving || !hookCommand.trim()}>
          {saving ? 'Saving…' : editingHookIndex === null ? 'Add hook' : 'Update hook'}
        </button>
      </div>
    </form>
  {/if}
</section>

<section class="card panel-pad" aria-labelledby="rules-presets-h">
  <div class="card-head">
    <div>
      <h2 class="h" id="rules-presets-h">Session Presets</h2>
      <p class="hint sub-gap">Reusable provider, model, effort, permission, and worktree combinations.</p>
    </div>
    {#if app.admin && !presetFormOpen}
      <button type="button" class="btn sm primary" onclick={openAddPreset}>
        <Plus size={13} aria-hidden="true" />Add preset
      </button>
    {/if}
  </div>

  {#if settings.config.harness.presets.length === 0 && !presetFormOpen}
    <p class="muted small top m0">No session presets saved yet.</p>
  {:else if settings.config.harness.presets.length > 0}
    <ul class="list top">
      {#each settings.config.harness.presets as preset (preset.name)}
        <li class="item-row">
          <div class="item-main">
            <div class="row wrap">
              <strong>{preset.name}</strong>
              <span class="badge mono">{preset.provider_id} / {preset.model_id}</span>
            </div>
            <div class="row wrap">
              <span class="badge">Effort: {effortLabel(preset.effort)}</span>
              <span class="badge">Permissions: {permissionLabel(preset.permission_mode)}</span>
              {#if preset.worktree}
                <span class="badge accent">Worktree</span>
              {/if}
            </div>
          </div>
          {#if app.admin}
            <button
              type="button"
              class="btn sm danger"
              aria-label="Delete preset {preset.name}"
              disabled={saving}
              onclick={() => void deletePreset(preset.name)}
            >
              <Trash2 size={12} aria-hidden="true" />Delete
            </button>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}

  {#if presetFormOpen && app.admin}
    <form class="sub-form top" onsubmit={submitPreset}>
      <div class="sub-form-title">Add session preset</div>
      <div class="grid-3">
        <label class="field" for="preset-name">
          <span>Preset name</span>
          <input
            id="preset-name"
            class="input"
            type="text"
            required
            placeholder="e.g. Fast Review"
            bind:value={presetName}
          />
        </label>

        <label class="field" for="preset-provider">
          <span>Provider ID</span>
          <input
            id="preset-provider"
            class="input mono"
            type="text"
            list="preset-provider-list"
            required
            bind:value={presetProvider}
            spellcheck="false"
          />
          <datalist id="preset-provider-list">
            {#each providers as p (p.id)}
              <option value={p.id}>{p.display_name}</option>
            {/each}
          </datalist>
        </label>

        <label class="field" for="preset-model">
          <span>Model ID</span>
          <input
            id="preset-model"
            class="input mono"
            type="text"
            list="preset-model-list"
            required
            bind:value={presetModel}
            spellcheck="false"
          />
          <datalist id="preset-model-list">
            {#each presetProviderObj?.models ?? [] as m (m.model_id)}
              <option value={m.model_id}>{m.display_name}</option>
            {/each}
          </datalist>
        </label>
      </div>

      <div class="grid-2">
        <label class="field" for="preset-effort">
          <span>Reasoning effort</span>
          <select id="preset-effort" class="select" bind:value={presetEffort}>
            {#each EFFORT_ORDER as ef (ef)}
              <option value={ef}>{effortLabel(ef)}</option>
            {/each}
          </select>
        </label>

        <label class="field" for="preset-perm">
          <span>Permission mode</span>
          <select id="preset-perm" class="select" bind:value={presetPermission}>
            {#each PERMISSION_ORDER as pm (pm)}
              <option value={pm}>{permissionLabel(pm)}</option>
            {/each}
          </select>
        </label>
      </div>

      <div class="row wrap">
        <label class="check">
          <input type="checkbox" bind:checked={presetWorktree} />
          <span>Start in a new git worktree</span>
        </label>
        <span class="spacer"></span>
        <button type="button" class="btn sm" onclick={() => (presetFormOpen = false)}>Cancel</button>
        <button
          type="submit"
          class="btn sm primary"
          disabled={saving || !presetName.trim() || !presetProvider.trim() || !presetModel.trim()}
        >
          {saving ? 'Saving…' : 'Save preset'}
        </button>
      </div>
    </form>
  {/if}
</section>

<section class="card panel-pad" aria-labelledby="rules-trust-h">
  <div class="card-head">
    <div>
      <h2 class="h" id="rules-trust-h">Trusted Projects &amp; Webhooks</h2>
      <p class="hint sub-gap">Revoke project-scoped MCP/worktree trust or configure completion webhook notifications.</p>
    </div>
  </div>

  <div class="trust-grid top">
    <div class="trust-box">
      <div class="label">Trusted MCP projects ({settings.config.harness.trusted_mcp_projects.length})</div>
      {#if settings.config.harness.trusted_mcp_projects.length === 0}
        <p class="hint m0">No projects have trusted <code>.mcp.json</code> configs.</p>
      {:else}
        <ul class="list">
          {#each settings.config.harness.trusted_mcp_projects as proj (proj)}
            <li class="trust-item">
              <span class="mono small ellipsis" title={proj}>{proj}</span>
              {#if app.admin}
                <button
                  type="button"
                  class="btn sm danger"
                  disabled={saving}
                  onclick={() => void revokeTrustedMcp(proj)}
                >
                  Revoke
                </button>
              {/if}
            </li>
          {/each}
        </ul>
      {/if}
    </div>

    <div class="trust-box">
      <div class="label">Trusted worktree script projects ({settings.config.harness.trusted_worktree_projects.length})</div>
      {#if settings.config.harness.trusted_worktree_projects.length === 0}
        <p class="hint m0">No projects have trusted worktree lifecycle scripts.</p>
      {:else}
        <ul class="list">
          {#each settings.config.harness.trusted_worktree_projects as proj (proj)}
            <li class="trust-item">
              <span class="mono small ellipsis" title={proj}>{proj}</span>
              {#if app.admin}
                <button
                  type="button"
                  class="btn sm danger"
                  disabled={saving}
                  onclick={() => void revokeTrustedWorktree(proj)}
                >
                  Revoke
                </button>
              {/if}
            </li>
          {/each}
        </ul>
      {/if}
    </div>
  </div>

  <form class="webhook-form" onsubmit={saveWebhook}>
    <label class="field m0" for="rules-webhook">
      <span>Webhook notifications URL</span>
      <div class="inline-form">
        <input
          id="rules-webhook"
          class="input mono grow"
          type="url"
          placeholder="https://example.com/webhooks/blirp"
          disabled={!app.admin || saving}
          bind:value={webhookDraft}
          spellcheck="false"
        />
        {#if app.admin}
          <button type="submit" class="btn primary" disabled={saving || !webhookDirty}>
            {saving ? 'Saving…' : 'Save'}
          </button>
        {/if}
      </div>
      <span class="hint">Receives JSON POST payloads when sessions finish or require approval. Leave blank to disable.</span>
    </label>
    {#if webhookError}
      <p class="hint err m0" role="alert">{webhookError}</p>
    {/if}
  </form>
</section>

<style>
  .card-head {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }
  .h {
    font-size: 15px;
    margin: 0;
  }
  .sub-gap {
    margin: 2px 0 0;
  }
  .top {
    margin-top: 12px;
  }
  .m0 {
    margin: 0;
  }
  .rules-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 14px;
    margin-top: 16px;
    padding-top: 14px;
    border-top: 1px solid var(--border);
  }
  .rule-col {
    display: grid;
    gap: 8px;
    align-content: start;
    min-width: 0;
  }
  .chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 2px 7px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--panel-2);
    font-size: 12px;
    max-width: 100%;
  }
  .chip.ok {
    background: var(--completed-bg);
    border-color: color-mix(in srgb, var(--completed) 30%, transparent);
    color: var(--completed);
  }
  .chip.bad {
    background: var(--failed-bg);
    border-color: color-mix(in srgb, var(--danger) 30%, transparent);
    color: var(--danger);
  }
  .chip code {
    overflow-wrap: anywhere;
  }
  .chip-x {
    display: inline-grid;
    place-items: center;
    border: 0;
    background: transparent;
    color: inherit;
    padding: 0;
    cursor: pointer;
    opacity: 0.75;
  }
  .chip-x:hover {
    opacity: 1;
  }
  .inline-form {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }
  .grow {
    flex: 1 1 160px;
    min-width: 0;
  }
  .item-row {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 10px;
    padding: 10px 0;
    flex-wrap: wrap;
  }
  .disabled-row {
    opacity: 0.6;
  }
  .item-main {
    display: grid;
    gap: 5px;
    min-width: 0;
    flex: 1 1 240px;
  }
  .cmd-line {
    font-size: 12.5px;
    color: var(--text-2);
    background: var(--panel-2);
    border: 1px solid var(--border);
    border-radius: var(--radius-xs);
    padding: 4px 8px;
    overflow-wrap: anywhere;
  }
  .sub-form {
    padding: 12px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border-strong);
    background: var(--panel-2);
    display: grid;
    gap: 4px;
  }
  .sub-form-title {
    font-size: 13px;
    font-weight: 600;
    margin-bottom: 8px;
  }
  .grid-2 {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 0 12px;
  }
  .grid-3 {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 0 12px;
  }
  .trust-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 14px;
  }
  .trust-box {
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    display: grid;
    gap: 8px;
    align-content: start;
    min-width: 0;
  }
  .trust-item {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 6px 0;
    min-width: 0;
  }
  .webhook-form {
    margin-top: 14px;
    padding-top: 14px;
    border-top: 1px solid var(--border);
    display: grid;
    gap: 6px;
  }
  .err {
    color: var(--danger);
  }
  @media (max-width: 640px) {
    .rules-grid,
    .grid-2,
    .grid-3,
    .trust-grid {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
