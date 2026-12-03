<script lang="ts">
  import { untrack } from 'svelte';
  import { api, errorMessage } from '../../lib/api/client';
  import type {
    BriefMode,
    DistillPause,
    HarnessConfig,
    MemoryConfig,
    ProvidersOverview,
    SettingsView,
    Summarizer,
    SummarizerPick,
  } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { describeAutoSummarizer } from '../../lib/memory';
  import { agentLabel } from '../../lib/status';
  import { formatElapsed, formatTime } from '../../lib/time';

  let { settings, onsaved }: { settings: SettingsView; onsaved: (s: SettingsView) => void } = $props();

  // Local draft, initialised once; saving replaces the parent's settings.
  let form: MemoryConfig = $state(
    untrack(() => ({ ...settings.config.memory, inject_disabled_agents: [...settings.config.memory.inject_disabled_agents] })),
  );
  let distillProvider = $state(untrack(() => settings.config.harness.distill_provider ?? ''));
  let distillModel = $state(untrack(() => settings.config.harness.distill_model ?? ''));
  let providersOverview = $state.raw<ProvidersOverview | null>(null);
  let providersRequested = false;
  let saving = $state(false);
  let formError: string | null = $state(null);

  $effect(() => {
    if (form.summarizer !== 'native' || providersRequested) return;
    providersRequested = true;
    api.providers
      .list()
      .then((o) => {
        providersOverview = o;
      })
      .catch(() => {
        // Provider catalog unavailable; selectors still keep current/default options.
      });
  });

  const distillProviders = $derived(
    (providersOverview?.providers ?? []).filter((p) => p.kind === 'native_api'),
  );
  const effectiveDistillProviderId = $derived(
    distillProvider.trim() || settings.config.harness.default_provider,
  );
  const selectedDistillProvider = $derived(
    (providersOverview?.providers ?? []).find((p) => p.id === effectiveDistillProviderId),
  );

  const isDirty = $derived.by(() => {
    const saved = settings.config.memory;
    const savedHarness = settings.config.harness;
    const normAgents = (list: readonly string[]): string => [...list].sort().join('\0');
    return (
      form.summarizer !== saved.summarizer ||
      form.ollama_model.trim() !== saved.ollama_model.trim() ||
      form.brief_mode !== saved.brief_mode ||
      form.inject !== saved.inject ||
      form.distill_idle_secs !== saved.distill_idle_secs ||
      form.daily_distill_limit !== saved.daily_distill_limit ||
      form.inject_max_chars !== saved.inject_max_chars ||
      form.distill_max_chars !== saved.distill_max_chars ||
      normAgents(form.inject_disabled_agents) !== normAgents(saved.inject_disabled_agents) ||
      distillProvider.trim() !== (savedHarness.distill_provider ?? '').trim() ||
      distillModel.trim() !== (savedHarness.distill_model ?? '').trim()
    );
  });

  const SUMMARIZERS: { id: Summarizer; label: string }[] = [
    { id: 'auto', label: 'Automatic (best ready CLI or native provider)' },
    { id: 'native', label: 'Native Harness provider (configured API key)' },
    { id: 'claude', label: 'Claude Code (Sonnet)' },
    { id: 'codex', label: 'Codex' },
    { id: 'ollama', label: 'Ollama (local model)' },
    { id: 'none', label: 'Off (no distilling)' },
  ];
  const MODES: { id: BriefMode; label: string; detail: string }[] = [
    {
      id: 'auto',
      label: 'Update the brief automatically (history kept)',
      detail: 'Applies distilled changes directly while keeping full revision history.',
    },
    {
      id: 'review',
      label: 'Propose changes as suggestions for me to review',
      detail: 'Queues brief edits as suggestions you approve before they take effect.',
    },
  ];

  const INTS: { key: 'distill_idle_secs' | 'daily_distill_limit' | 'inject_max_chars' | 'distill_max_chars'; label: string; hint: string; min: number }[] = [
    { key: 'distill_idle_secs', label: 'Distill after idle (seconds)', hint: 'How long a session sits idle before it is summarized.', min: 30 },
    { key: 'daily_distill_limit', label: 'Daily distill limit', hint: 'Caps summarizer runs per day.', min: 0 },
    { key: 'inject_max_chars', label: 'Injected memory size (characters)', hint: 'Hard cap on memory added to each new session.', min: 500 },
    { key: 'distill_max_chars', label: 'Transcript size sent to the summarizer (characters)', hint: 'Longer transcripts keep the head and tail.', min: 2000 },
  ];

  // Detected agents plus any configured id that is not detected here (kept, never dropped).
  const injectAgents = $derived([
    ...app.agents.map((a) => ({ id: a.id, label: a.display_name || agentLabel(a.id) })),
    ...form.inject_disabled_agents.filter((id) => !app.agents.some((a) => a.id === id)).map((id) => ({ id, label: agentLabel(id) })),
  ]);

  function setInjectFor(id: string, on: boolean): void {
    const rest = form.inject_disabled_agents.filter((x) => x !== id);
    form.inject_disabled_agents = on ? rest : [...rest, id];
  }

  const PAUSES: Record<DistillPause, string> = {
    auth: 'the summarizer is not signed in or its key is invalid',
    unavailable: 'the summarizer is not installed or not reachable',
    rate_limited: 'the summarizer hit a rate or usage limit',
  };
  const distill = $derived(settings.distill);
  let now = $state(Date.now());
  $effect(() => {
    if (!distill.paused) return;
    const t = setInterval(() => (now = Date.now()), 1000);
    return () => clearInterval(t);
  });

  // What `auto` resolves to on this machine: fetched when it is selected (the daemon runs local
  // login probes for it), again after a save.
  let autoPick: SummarizerPick | null = $state(null);
  let autoError: string | null = $state(null);
  // Bumped by every request and every save: an answer to an older one is dropped, so a reply
  // computed before a save never shows after it.
  let autoRequest = 0;
  let autoLoading = false;
  let autoRefresh = $state(0);
  $effect(() => {
    void autoRefresh; // a save asks again
    if (form.summarizer !== 'auto' || autoPick || autoError || autoLoading) return;
    const mine = ++autoRequest;
    autoLoading = true;
    api.settings
      .summarizer()
      .then(
        (p) => {
          if (mine === autoRequest) autoPick = p;
        },
        (e: unknown) => {
          if (mine === autoRequest) autoError = errorMessage(e);
        },
      )
      .finally(() => {
        if (mine === autoRequest) autoLoading = false;
      });
  });

  async function save(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    formError = null;
    for (const f of INTS) {
      const v = form[f.key];
      if (!Number.isInteger(v) || v < f.min) {
        formError = `${f.label} must be a whole number of at least ${f.min}.`;
        return;
      }
    }
    if (form.summarizer === 'ollama' && !form.ollama_model.trim()) {
      formError = 'Pick an Ollama model.';
      return;
    }
    saving = true;
    const nextHarness: HarnessConfig = { ...settings.config.harness };
    const dp = distillProvider.trim();
    const dm = distillModel.trim();
    if (dp) nextHarness.distill_provider = dp;
    else delete nextHarness.distill_provider;
    if (dm) nextHarness.distill_model = dm;
    else delete nextHarness.distill_model;
    const s = await app.saveSettings(
      {
        config: {
          ...settings.config,
          memory: { ...form, ollama_model: form.ollama_model.trim() },
          harness: nextHarness,
        },
        base: settings.config,
      },
      'Memory settings saved',
    );
    saving = false;
    if (s) {
      autoRequest++;
      autoLoading = false;
      autoPick = null;
      autoError = null;
      autoRefresh++;
      onsaved(s);
    }
  }
</script>

<form class="card panel-pad mem-card" onsubmit={save}>
  <div class="card-head">
    <div>
      <h2 class="h">Memory</h2>
      <p class="hint sub-gap">Summarizes finished or idle sessions into decisions, open threads, and a project brief.</p>
    </div>
    <span class="badge mono num">Distill jobs today: {distill.budget_used} / {distill.budget_limit}</span>
  </div>

  {#if !app.admin}
    <p class="small muted m0">Settings can only be changed from this machine's own desktop app or CLI.</p>
  {/if}

  <div class="status" class:paused={Boolean(distill.paused)} role="status" data-testid="distill-status">
    {#if distill.paused}
      <p class="warn">
        <strong>Automatic distilling is paused</strong>: {PAUSES[distill.paused]}.
        {#if distill.retry_at}
          blirp tries again at {formatTime(distill.retry_at)}{distill.retry_at > now ? ` (in ${formatElapsed(distill.retry_at - now)})` : ''}.
        {/if}
      </p>
      {#if distill.reason}<p class="mono small reason">{distill.reason}</p>{/if}
      <p class="small muted">
        It resumes by itself: each retry waits longer (up to 6 hours) and the first success resumes distilling. Fix the cause (sign
        in, install, or wait for the limit) to speed that up; "Distill now" on a session always tries right away.
      </p>
    {:else}
      <p class="small muted status-ok">Automatic distilling is running.</p>
    {/if}
    <p class="small muted">Distill jobs today: {distill.budget_used} of {distill.budget_limit}.</p>
  </div>

  <fieldset class="bare" disabled={!app.admin}>
    <!-- Section 1: Summarizer -->
    <div class="subsec first">
      <h3 class="sub-h">Summarizer</h3>
      <label class="field">
        <span>Summarizer</span>
        <select class="select" bind:value={form.summarizer}>
          {#each SUMMARIZERS as s (s.id)}<option value={s.id}>{s.label}</option>{/each}
        </select>
        {#if form.summarizer === 'auto'}
          <span class="hint" data-testid="auto-summarizer">
            {#if autoPick}{describeAutoSummarizer(autoPick)}{:else if autoError}Could not check which summarizer Automatic uses: {autoError}{:else}Checking which summarizer Automatic uses…{/if}
          </span>
        {/if}
      </label>

      {#if form.summarizer === 'native'}
        <div class="grid-2">
          <label class="field">
            <span>Distill provider</span>
            <select
              class="select"
              bind:value={distillProvider}
              onchange={() => {
                const targetId = distillProvider.trim() || settings.config.harness.default_provider;
                const p = (providersOverview?.providers ?? []).find((x) => x.id === targetId);
                if (distillModel && (!p || !p.models.some((m) => m.model_id === distillModel))) {
                  distillModel = '';
                }
              }}
            >
              <option value="">Default ({settings.config.harness.default_provider})</option>
              {#if distillProvider && !distillProviders.some((p) => p.id === distillProvider)}
                <option value={distillProvider}>{distillProvider}</option>
              {/if}
              {#each distillProviders as p (p.id)}
                <option value={p.id}>{p.display_name}{p.configured ? '' : ' (not configured)'}</option>
              {/each}
            </select>
            <span class="hint">Override the provider used for background memory distilling (e.g. a fast cheap model).</span>
          </label>

          <label class="field">
            <span>Distill model</span>
            <select class="select" bind:value={distillModel}>
              <option value="">
                {distillProvider ? 'Provider default' : `Default (${settings.config.harness.default_model})`}
              </option>
              {#if distillModel && !(selectedDistillProvider?.models ?? []).some((m) => m.model_id === distillModel)}
                <option value={distillModel}>{distillModel}</option>
              {/if}
              {#each selectedDistillProvider?.models ?? [] as m (m.model_id)}
                <option value={m.model_id}>{m.display_name}</option>
              {/each}
            </select>
            <span class="hint">Model used for summarizing sessions into project memory.</span>
          </label>
        </div>
      {/if}

      {#if form.summarizer === 'ollama' || form.summarizer === 'auto'}
        <label class="field m0">
          <span>Ollama model</span>
          <input class="input mono narrow" bind:value={form.ollama_model} placeholder="qwen2.5:7b" />
        </label>
      {/if}
    </div>

    <!-- Section 2: Brief & Injection -->
    <div class="subsec">
      <h3 class="sub-h">Brief &amp; Injection</h3>

      <fieldset class="field">
        <legend class="label">Brief updates</legend>
        <div class="radio-cards">
          {#each MODES as m (m.id)}
            <label class="radio-card" class:selected={form.brief_mode === m.id}>
              <input type="radio" name="brief_mode" value={m.id} bind:group={form.brief_mode} />
              <span class="radio-copy">
                <span class="radio-title">{m.label}</span>
                <span class="hint">{m.detail}</span>
              </span>
            </label>
          {/each}
        </div>
      </fieldset>

      <fieldset class="field m0">
        <legend class="label">Memory injection</legend>
        <label class="check">
          <input type="checkbox" bind:checked={form.inject} />
          <span>Give new sessions this project's memory when they start</span>
        </label>
        <span class="hint">Off: sessions start without memory. MCP tools and <code>blirp mem</code> still reach it on demand.</span>
        {#if form.inject && injectAgents.length > 0}
          <div class="agents" role="group" aria-label="Inject memory for these agents">
            {#each injectAgents as a (a.id)}
              {@const checked = !form.inject_disabled_agents.includes(a.id)}
              <label class="agent-chip" class:on={checked}>
                <input
                  type="checkbox"
                  {checked}
                  onchange={(e) => setInjectFor(a.id, e.currentTarget.checked)}
                />
                <span>{a.label}</span>
              </label>
            {/each}
          </div>
          <span class="hint">Unchecked agents never get memory injected.</span>
        {/if}
      </fieldset>
    </div>

    <!-- Section 3: Limits & Budgets -->
    <div class="subsec">
      <h3 class="sub-h">Limits &amp; Budgets</h3>
      <div class="grid-2">
        {#each INTS as f (f.key)}
          <label class="field">
            <span>{f.label}</span>
            <input class="input mono num" type="number" min={f.min} step="1" bind:value={form[f.key]} required />
            <span class="hint">{f.hint}</span>
          </label>
        {/each}
      </div>
    </div>

    {#if formError}<p class="err small m0" role="alert">{formError}</p>{/if}

    {#if app.admin}
      <div class="save-bar">
        {#if isDirty}
          <span class="badge dirty">Unsaved changes</span>
        {/if}
        <span class="spacer"></span>
        <button type="submit" class="btn primary" disabled={saving || !isDirty}>{saving ? 'Saving…' : 'Save'}</button>
      </div>
    {/if}
  </fieldset>
</form>

<style>
  .mem-card {
    display: grid;
    gap: 14px;
    min-width: 0;
  }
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
  .m0 {
    margin: 0;
  }
  .status {
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    display: grid;
    gap: 4px;
  }
  .status.paused {
    border-color: color-mix(in srgb, var(--waiting) 38%, var(--border));
  }
  .status p {
    margin: 0;
  }
  .status-ok {
    color: var(--completed);
    font-weight: 500;
  }
  .warn {
    color: var(--waiting);
  }
  .reason {
    overflow-wrap: anywhere;
    color: var(--text-2);
  }
  .bare {
    border: 0;
    padding: 0;
    margin: 0;
    display: grid;
    gap: 0;
    min-width: 0;
  }
  .subsec {
    padding: 14px 0;
    border-top: 1px solid var(--border);
    display: grid;
    gap: 10px;
    min-width: 0;
  }
  .subsec.first {
    padding-top: 2px;
    border-top: 0;
  }
  .sub-h {
    font-size: 11.5px;
    font-weight: 600;
    letter-spacing: 0.05em;
    text-transform: uppercase;
    color: var(--text-3);
    margin: 0;
  }
  fieldset.field {
    border: 0;
    padding: 0;
    margin: 0;
    display: grid;
    gap: 7px;
    min-width: 0;
  }
  fieldset.field legend {
    padding: 0;
    margin-bottom: 2px;
  }
  .radio-cards {
    display: grid;
    gap: 7px;
  }
  .radio-card {
    display: flex;
    align-items: flex-start;
    gap: 9px;
    padding: 9px 11px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel);
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease;
  }
  .radio-card:hover {
    border-color: var(--border-strong);
  }
  .radio-card.selected {
    border-color: var(--border-strong);
    background: var(--panel-2);
  }
  .radio-card input {
    accent-color: var(--primary);
    margin-top: 2px;
    flex: none;
  }
  .radio-copy {
    display: grid;
    gap: 2px;
    min-width: 0;
  }
  .radio-title {
    font-size: 13px;
    font-weight: 500;
    color: var(--text);
  }
  .agents {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 2px;
  }
  .agent-chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 4px 10px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--panel);
    font-size: 12.5px;
    color: var(--text-2);
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      background-color 0.12s ease,
      color 0.12s ease;
  }
  .agent-chip:hover {
    border-color: var(--border-strong);
    color: var(--text);
  }
  .agent-chip.on {
    border-color: var(--border-strong);
    background: var(--panel-2);
    color: var(--text);
    font-weight: 500;
  }
  .agent-chip input {
    accent-color: var(--primary);
    width: 14px;
    height: 14px;
    margin: 0;
  }
  .grid-2 {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 0 16px;
  }
  .narrow {
    max-width: 300px;
  }
  .save-bar {
    display: flex;
    align-items: center;
    gap: 10px;
    padding-top: 12px;
    border-top: 1px solid var(--border);
  }
  .badge.dirty {
    background: var(--waiting-bg);
    color: var(--waiting);
  }
  .err {
    color: var(--danger);
  }
  @media (max-width: 600px) {
    .grid-2 {
      grid-template-columns: minmax(0, 1fr);
    }
    .narrow {
      max-width: none;
    }
  }
</style>
