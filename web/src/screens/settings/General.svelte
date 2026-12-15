<script lang="ts">
  import { untrack } from 'svelte';
  import Mic from '@lucide/svelte/icons/mic';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import Trash2 from '@lucide/svelte/icons/trash-2';
  import { api, errorMessage } from '../../lib/api/client';
  import type { Config, HarnessConfig, ProviderInfo, SessionsConfig, SettingsView } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { dialogs } from '../../lib/dialogs.svelte';
  import {
    SEND_KEY_OPTIONS,
    VOICE_LANGUAGE_OPTIONS,
    VOICE_MODEL_OPTIONS,
    setUiPrefs,
    uiPrefs,
    type VoiceEnginePref,
    type VoiceModelId,
  } from '../../lib/appearance.svelte';

  let { settings, onsaved }: { settings: SettingsView; onsaved: (s: SettingsView) => void } = $props();

  let saving = $state(false);
  let providers: ProviderInfo[] = $state.raw([]);

  // Draft state for numeric/text harness fields, synced from server config
  let compactPct = $state(untrack(() => Math.round(settings.config.harness.auto_compact_threshold * 100)));
  let maxSubagents = $state(untrack(() => settings.config.harness.max_subagents));
  let distillProvider = $state(untrack(() => settings.config.harness.distill_provider ?? ''));
  let distillModel = $state(untrack(() => settings.config.harness.distill_model ?? ''));

  let syncedCompactPct = $state(untrack(() => Math.round(settings.config.harness.auto_compact_threshold * 100)));
  let syncedMaxSubagents = $state(untrack(() => settings.config.harness.max_subagents));
  let syncedDistillProvider = $state(untrack(() => settings.config.harness.distill_provider ?? ''));
  let syncedDistillModel = $state(untrack(() => settings.config.harness.distill_model ?? ''));

  $effect(() => {
    const h = settings.config.harness;
    const nextCompact = Math.round(h.auto_compact_threshold * 100);
    if (nextCompact !== syncedCompactPct) {
      syncedCompactPct = nextCompact;
      compactPct = nextCompact;
    }
    if (h.max_subagents !== syncedMaxSubagents) {
      syncedMaxSubagents = h.max_subagents;
      maxSubagents = h.max_subagents;
    }
    const nextDp = h.distill_provider ?? '';
    if (nextDp !== syncedDistillProvider) {
      syncedDistillProvider = nextDp;
      distillProvider = nextDp;
    }
    const nextDm = h.distill_model ?? '';
    if (nextDm !== syncedDistillModel) {
      syncedDistillModel = nextDm;
      distillModel = nextDm;
    }
  });

  $effect(() => {
    void api.providers
      .list(false)
      .then((res) => {
        providers = res.providers;
      })
      .catch(() => {
        // Optional suggestions only
      });
  });

  const selectedDistillProviderObj = $derived(providers.find((p) => p.id === distillProvider));
  const harnessFormDirty = $derived(
    compactPct !== Math.round(settings.config.harness.auto_compact_threshold * 100) ||
      maxSubagents !== settings.config.harness.max_subagents ||
      distillProvider.trim() !== (settings.config.harness.distill_provider ?? '').trim() ||
      distillModel.trim() !== (settings.config.harness.distill_model ?? '').trim(),
  );

  type KeepAwakeChoice = 'auto' | 'on' | 'off';
  const keepAwakeChoice: KeepAwakeChoice = $derived(
    settings.config.sessions.keep_awake === true
      ? 'on'
      : settings.config.sessions.keep_awake === false
        ? 'off'
        : 'auto',
  );

  const KEEP_AWAKE_OPTIONS: readonly { id: KeepAwakeChoice; label: string }[] = [
    { id: 'auto', label: 'Auto' },
    { id: 'on', label: 'Always on' },
    { id: 'off', label: 'Off' },
  ];

  const VOICE_ENGINES: readonly { id: VoiceEnginePref; label: string; hint: string }[] = [
    { id: 'local', label: 'Local Whisper (Free)', hint: 'Runs offline in your browser via cached ONNX Whisper weights' },
    { id: 'webspeech', label: 'Browser Web Speech', hint: 'Uses the browser built-in SpeechRecognition API' },
    { id: 'off', label: 'Off', hint: 'Hides the voice dictation microphone button' },
  ];

  async function saveConfig(mutate: (c: Config) => Config, successMsg = 'Saved'): Promise<boolean> {
    saving = true;
    try {
      const next = mutate(settings.config);
      const updated = await api.settings.patch({ config: next, base: settings.config });
      onsaved(updated);
      app.toast(successMsg, 'info');
      return true;
    } catch (e) {
      app.noteForbidden(e);
      app.toast(errorMessage(e));
      return false;
    } finally {
      saving = false;
    }
  }

  async function setKeepAwake(choice: KeepAwakeChoice): Promise<void> {
    if (!app.admin || saving || choice === keepAwakeChoice) return;
    await saveConfig((c) => {
      const nextSessions: SessionsConfig = { ...c.sessions };
      if (choice === 'auto') delete nextSessions.keep_awake;
      else nextSessions.keep_awake = choice === 'on';
      return { ...c, sessions: nextSessions };
    }, 'Keep-awake preference updated');
  }

  async function saveHarnessTuning(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!app.admin || saving) return;
    const pct = Math.min(98, Math.max(50, Math.round(Number(compactPct) || 85)));
    const subs = Math.min(32, Math.max(1, Math.round(Number(maxSubagents) || 4)));
    const dp = distillProvider.trim();
    const dm = distillModel.trim();
    const ok = await saveConfig((c) => {
      const nextHarness: HarnessConfig = {
        ...c.harness,
        auto_compact_threshold: Math.round(pct) / 100,
        max_subagents: subs,
      };
      if (dp) nextHarness.distill_provider = dp;
      else delete nextHarness.distill_provider;
      if (dm) nextHarness.distill_model = dm;
      else delete nextHarness.distill_model;
      return { ...c, harness: nextHarness };
    }, 'Harness settings saved');
    if (ok) {
      compactPct = pct;
      maxSubagents = subs;
      distillProvider = dp;
      distillModel = dm;
    }
  }

  // Voice cache stats
  type VoiceCacheInfo = { files: number; bytes: number; models: string[] };
  let voiceCache: VoiceCacheInfo | null = $state.raw(null);
  let voiceCacheLoading = $state(false);
  let voiceCacheError: string | null = $state(null);
  let clearingVoiceCache = $state(false);

  async function loadVoiceCache(): Promise<void> {
    voiceCacheLoading = true;
    voiceCacheError = null;
    try {
      voiceCache = await api.voice.cacheInfo();
    } catch (e) {
      voiceCacheError = errorMessage(e);
    } finally {
      voiceCacheLoading = false;
    }
  }

  $effect(() => {
    void loadVoiceCache();
  });

  async function clearVoiceCache(): Promise<void> {
    const ok = await dialogs.confirm({
      title: 'Clear voice model cache?',
      body: 'Removes cached Whisper ONNX model files from this machine. Models will be re-downloaded on next dictation.',
      confirm: 'Clear cache',
      danger: true,
    });
    if (!ok) return;
    clearingVoiceCache = true;
    try {
      await api.voice.clearCache();
      app.toast('Voice model cache cleared', 'info');
      await loadVoiceCache();
    } catch (e) {
      app.noteForbidden(e);
      app.toast(errorMessage(e));
    } finally {
      clearingVoiceCache = false;
    }
  }

  function formatMb(bytes: number): string {
    if (!Number.isFinite(bytes) || bytes <= 0) return '0 MB';
    const mb = bytes / (1024 * 1024);
    return mb < 0.1 ? `${(bytes / 1024).toFixed(0)} KB` : `${mb.toFixed(1)} MB`;
  }

  const selectedVoiceModel = $derived(VOICE_MODEL_OPTIONS.find((m) => m.id === uiPrefs.voiceModel));
</script>

<section class="card panel-pad" aria-labelledby="general-session-h">
  <div class="card-head">
    <div>
      <h2 class="h" id="general-session-h">Session &amp; Harness Behavior</h2>
      <p class="hint sub-gap">Defaults for new sessions, context compaction, subagents, and utility models.</p>
    </div>
    {#if !app.admin}
      <span class="badge">Read-only</span>
    {/if}
  </div>

  <div class="section-block">
    <div class="sub-label">Session defaults</div>
    <div class="toggle-stack">
      <label class="check">
        <input
          type="checkbox"
          disabled={!app.admin || saving}
          checked={settings.config.sessions.worktree_default}
          onchange={async (e) => {
            const el = e.currentTarget;
            const checked = el.checked;
            if (!(await saveConfig((c) => ({ ...c, sessions: { ...c.sessions, worktree_default: checked } })))) {
              el.checked = settings.config.sessions.worktree_default;
            }
          }}
        />
        <span>Start sessions in git projects in a new worktree by default</span>
      </label>
    </div>

    <div class="field top-sm m0">
      <span>Keep machine awake during live sessions</span>
      <div class="pills" role="radiogroup" aria-label="Keep machine awake">
        {#each KEEP_AWAKE_OPTIONS as opt (opt.id)}
          <button
            type="button"
            class="pill"
            role="radio"
            aria-checked={keepAwakeChoice === opt.id}
            class:active={keepAwakeChoice === opt.id}
            disabled={!app.admin || saving}
            onclick={() => void setKeepAwake(opt.id)}
          >
            {opt.label}
          </button>
        {/each}
      </div>
      <span class="hint">Auto enables wake-lock on hub machines and leaves it off on standalone/node machines.</span>
    </div>
  </div>

  <div class="section-block">
    <div class="sub-label">Harness toggles</div>
    <div class="toggle-stack">
      <label class="check">
        <input
          type="checkbox"
          disabled={!app.admin || saving}
          checked={settings.config.harness.code_mode}
          onchange={async (e) => {
            const el = e.currentTarget;
            const checked = el.checked;
            if (!(await saveConfig((c) => ({ ...c, harness: { ...c.harness, code_mode: checked } })))) {
              el.checked = settings.config.harness.code_mode;
            }
          }}
        />
        <span>Enable Code Mode (JS REPL tool batching) by default</span>
      </label>

      <label class="check">
        <input
          type="checkbox"
          disabled={!app.admin || saving}
          checked={settings.config.harness.verbose_stream}
          onchange={async (e) => {
            const el = e.currentTarget;
            const checked = el.checked;
            if (!(await saveConfig((c) => ({ ...c, harness: { ...c.harness, verbose_stream: checked } })))) {
              el.checked = settings.config.harness.verbose_stream;
            }
          }}
        />
        <span>Show full verbose tool calls and diffs in the stream by default</span>
      </label>

      <label class="check">
        <input
          type="checkbox"
          disabled={!app.admin || saving}
          checked={settings.config.harness.prompt_suggestions}
          onchange={async (e) => {
            const el = e.currentTarget;
            const checked = el.checked;
            if (!(await saveConfig((c) => ({ ...c, harness: { ...c.harness, prompt_suggestions: checked } })))) {
              el.checked = settings.config.harness.prompt_suggestions;
            }
          }}
        />
        <span>Suggest likely next replies as ghost text in the empty composer</span>
      </label>

      <label class="check">
        <input
          type="checkbox"
          disabled={!app.admin || saving}
          checked={settings.config.harness.apply_default_rules}
          onchange={async (e) => {
            const el = e.currentTarget;
            const checked = el.checked;
            if (!(await saveConfig((c) => ({ ...c, harness: { ...c.harness, apply_default_rules: checked } })))) {
              el.checked = settings.config.harness.apply_default_rules;
            }
          }}
        />
        <span>Apply blirp built-in harness rules across native and runtime sessions</span>
      </label>
    </div>
  </div>

  <form class="section-block" onsubmit={saveHarnessTuning}>
    <div class="sub-label">Limits &amp; utility model overrides</div>
    <div class="grid-2">
      <label class="field" for="gen-compact">
        <span>Auto-compact threshold (%)</span>
        <input
          id="gen-compact"
          class="input mono num"
          type="number"
          min={50}
          max={98}
          step={1}
          disabled={!app.admin || saving}
          bind:value={compactPct}
        />
        <span class="hint">Compacts context automatically when usage crosses 50–98%.</span>
      </label>

      <label class="field" for="gen-subagents">
        <span>Max concurrent subagents</span>
        <input
          id="gen-subagents"
          class="input mono num"
          type="number"
          min={1}
          max={32}
          step={1}
          disabled={!app.admin || saving}
          bind:value={maxSubagents}
        />
        <span class="hint">Maximum parallel child sessions spawned by one parent.</span>
      </label>

      <label class="field" for="gen-distill-provider">
        <span>Utility / distillation provider</span>
        <input
          id="gen-distill-provider"
          class="input mono"
          type="text"
          list="gen-provider-list"
          placeholder="Inherit default provider"
          disabled={!app.admin || saving}
          bind:value={distillProvider}
          spellcheck="false"
        />
        <datalist id="gen-provider-list">
          {#each providers as p (p.id)}
            <option value={p.id}>{p.display_name}</option>
          {/each}
        </datalist>
        <span class="hint">Optional fast/cheap provider for summaries, titles, and prompt suggestions.</span>
      </label>

      <label class="field" for="gen-distill-model">
        <span>Utility / distillation model</span>
        <input
          id="gen-distill-model"
          class="input mono"
          type="text"
          list="gen-model-list"
          placeholder="Inherit provider default"
          disabled={!app.admin || saving}
          bind:value={distillModel}
          spellcheck="false"
        />
        <datalist id="gen-model-list">
          {#each selectedDistillProviderObj?.models ?? [] as m (m.model_id)}
            <option value={m.model_id}>{m.display_name}</option>
          {/each}
        </datalist>
        <span class="hint">Leave blank to use the provider's default lightweight model.</span>
      </label>
    </div>

    {#if app.admin}
      <div class="actions">
        <button type="submit" class="btn sm primary" disabled={saving || !harnessFormDirty}>
          {saving ? 'Saving…' : 'Save harness behavior'}
        </button>
      </div>
    {/if}
  </form>
</section>

<section class="card panel-pad" aria-labelledby="general-composer-h">
  <div class="card-head">
    <div class="row wrap">
      <h2 class="h" id="general-composer-h">Composer &amp; Stream</h2>
      <span class="badge">Browser only</span>
    </div>
  </div>

  <div class="field top">
    <span>Send message shortcut</span>
    <div class="pills" role="radiogroup" aria-label="Send message shortcut">
      {#each SEND_KEY_OPTIONS as opt (opt.id)}
        <button
          type="button"
          class="pill"
          role="radio"
          aria-checked={uiPrefs.sendKey === opt.id}
          class:active={uiPrefs.sendKey === opt.id}
          onclick={() => setUiPrefs({ sendKey: opt.id })}
        >
          {opt.label}
        </button>
      {/each}
    </div>
    <span class="hint">
      {SEND_KEY_OPTIONS.find((o) => o.id === uiPrefs.sendKey)?.description ?? ''}
    </span>
  </div>

  <div class="toggle-stack">
    <label class="check">
      <input
        type="checkbox"
        checked={uiPrefs.showTimestamps}
        onchange={(e) => setUiPrefs({ showTimestamps: e.currentTarget.checked })}
      />
      <span>Show message timestamps in the conversation stream</span>
    </label>

    <label class="check">
      <input
        type="checkbox"
        checked={uiPrefs.expandThinking}
        onchange={(e) => setUiPrefs({ expandThinking: e.currentTarget.checked })}
      />
      <span>Expand reasoning / thinking blocks automatically</span>
    </label>
  </div>

  <div class="grid-2 top">
    <label class="field m0" for="gen-diff-collapse">
      <span>Auto-collapse file diffs over (lines)</span>
      <input
        id="gen-diff-collapse"
        class="input mono num"
        type="number"
        min={0}
        max={500}
        step={5}
        value={uiPrefs.diffCollapseLines}
        onchange={(e) => {
          const n = e.currentTarget.valueAsNumber;
          if (Number.isFinite(n)) setUiPrefs({ diffCollapseLines: n });
        }}
      />
      <span class="hint">Set to 0 to never auto-collapse diffs (0–500 lines).</span>
    </label>
  </div>
</section>

<section class="card panel-pad" aria-labelledby="general-voice-h">
  <div class="card-head">
    <div class="row wrap">
      <Mic size={15} class="faint" aria-hidden="true" />
      <h2 class="h" id="general-voice-h">Voice Dictation (Offline &amp; Free)</h2>
      <span class="badge">Browser only</span>
    </div>
  </div>
  <p class="hint sub-gap">Dictate prompts directly into the composer using on-device Whisper or browser speech recognition.</p>

  <div class="field top">
    <span>Dictation engine</span>
    <div class="pills" role="radiogroup" aria-label="Voice dictation engine">
      {#each VOICE_ENGINES as eng (eng.id)}
        <button
          type="button"
          class="pill"
          role="radio"
          aria-checked={uiPrefs.voiceEngine === eng.id}
          class:active={uiPrefs.voiceEngine === eng.id}
          onclick={() => setUiPrefs({ voiceEngine: eng.id })}
        >
          {eng.label}
        </button>
      {/each}
    </div>
    <span class="hint">{VOICE_ENGINES.find((e) => e.id === uiPrefs.voiceEngine)?.hint ?? ''}</span>
  </div>

  {#if uiPrefs.voiceEngine === 'local'}
    <div class="grid-2 top-sm">
      <label class="field" for="gen-voice-model">
        <span>Whisper model</span>
        <select
          id="gen-voice-model"
          class="select"
          value={uiPrefs.voiceModel}
          onchange={(e) => setUiPrefs({ voiceModel: e.currentTarget.value as VoiceModelId })}
        >
          {#each VOICE_MODEL_OPTIONS as m (m.id)}
            <option value={m.id}>{m.label} ({m.sizeHint})</option>
          {/each}
        </select>
        {#if selectedVoiceModel}
          <span class="hint">{selectedVoiceModel.description}</span>
        {/if}
      </label>

      <label class="field" for="gen-voice-lang">
        <span>Spoken language</span>
        <select
          id="gen-voice-lang"
          class="select"
          value={uiPrefs.voiceLanguage}
          onchange={(e) => setUiPrefs({ voiceLanguage: e.currentTarget.value })}
        >
          {#each VOICE_LANGUAGE_OPTIONS as lang (lang.id)}
            <option value={lang.id}>{lang.label}</option>
          {/each}
        </select>
        {#if selectedVoiceModel && !selectedVoiceModel.multilingual}
          <span class="hint">English-only model selected; switch to a Multilingual model for other languages.</span>
        {/if}
      </label>
    </div>
  {/if}

  <div class="cache-box">
    <div class="cache-head">
      <div class="row wrap">
        <strong class="small">Daemon voice model cache</strong>
        {#if voiceCache}
          <span class="badge mono num">{voiceCache.files} file{voiceCache.files === 1 ? '' : 's'} · {formatMb(voiceCache.bytes)}</span>
        {/if}
      </div>
      <div class="row">
        <button type="button" class="btn sm" disabled={voiceCacheLoading} onclick={() => void loadVoiceCache()}>
          <RefreshCw size={12} aria-hidden="true" />
          {voiceCacheLoading ? 'Checking…' : 'Refresh'}
        </button>
        <button
          type="button"
          class="btn sm danger"
          disabled={clearingVoiceCache || !voiceCache || voiceCache.files === 0}
          onclick={() => void clearVoiceCache()}
        >
          <Trash2 size={12} aria-hidden="true" />
          {clearingVoiceCache ? 'Clearing…' : 'Clear voice model cache'}
        </button>
      </div>
    </div>

    {#if voiceCacheError}
      <p class="hint err m0">{voiceCacheError}</p>
    {:else if voiceCache}
      {#if voiceCache.models.length > 0}
        <div class="chip-row">
          {#each voiceCache.models as model (model)}
            <span class="badge mono">{model}</span>
          {/each}
        </div>
      {:else}
        <p class="hint m0">No Whisper models cached on disk yet. Models download automatically on first use.</p>
      {/if}
    {:else if voiceCacheLoading}
      <p class="hint m0">Reading voice cache status…</p>
    {/if}
  </div>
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
  .top-sm {
    margin-top: 10px;
  }
  .m0 {
    margin: 0;
  }
  .section-block {
    margin-top: 14px;
    padding-top: 14px;
    border-top: 1px solid var(--border);
  }
  .sub-label {
    font-size: 11.5px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.05em;
    color: var(--text-3);
    margin-bottom: 10px;
  }
  .toggle-stack {
    display: grid;
    gap: 9px;
  }
  .grid-2 {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 0 14px;
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 4px;
  }
  .cache-box {
    margin-top: 14px;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    display: grid;
    gap: 8px;
  }
  .cache-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
  }
  .chip-row {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .err {
    color: var(--danger);
  }
  @media (max-width: 600px) {
    .grid-2 {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
