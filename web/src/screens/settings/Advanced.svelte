<script lang="ts">
  import { untrack } from 'svelte';
  import FileCode from '@lucide/svelte/icons/file-code';
  import RefreshCw from '@lucide/svelte/icons/refresh-cw';
  import RotateCcw from '@lucide/svelte/icons/rotate-ccw';
  import Save from '@lucide/svelte/icons/save';
  import { api, errorMessage } from '../../lib/api/client';
  import type { Config, SettingsView } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { resetUiPrefs } from '../../lib/appearance.svelte';
  import { dialogs } from '../../lib/dialogs.svelte';
  import { resetTerminalSettings } from '../../lib/terminal/settings.svelte';

  let { settings, onsaved }: { settings: SettingsView; onsaved: (s: SettingsView) => void } = $props();

  let saving = $state(false);

  // Card 1: Daemon & Updates
  let portDraft = $state(untrack(() => settings.config.daemon.port));
  let syncedPort = $state(untrack(() => settings.config.daemon.port));
  let portError: string | null = $state(null);

  // Card 2: File Sync Quotas & Rate Limits
  let maxFileMb = $state(untrack(() => settings.config.files.max_file_mb));
  let maxRootGb = $state(untrack(() => settings.config.files.max_root_gb));
  let hubQuotaGb = $state(untrack(() => settings.config.files.hub_quota_gb));
  let uploadKbps = $state(untrack(() => settings.config.files.upload_kbps));
  let keepVersionsDays = $state(untrack(() => settings.config.files.keep_versions_days));
  let filesError: string | null = $state(null);

  let syncedFiles = $state(
    untrack(() => ({
      max_file_mb: settings.config.files.max_file_mb,
      max_root_gb: settings.config.files.max_root_gb,
      hub_quota_gb: settings.config.files.hub_quota_gb,
      upload_kbps: settings.config.files.upload_kbps,
      keep_versions_days: settings.config.files.keep_versions_days,
    })),
  );

  $effect(() => {
    const p = settings.config.daemon.port;
    if (p !== syncedPort) {
      syncedPort = p;
      portDraft = p;
    }
    const f = settings.config.files;
    if (
      f.max_file_mb !== syncedFiles.max_file_mb ||
      f.max_root_gb !== syncedFiles.max_root_gb ||
      f.hub_quota_gb !== syncedFiles.hub_quota_gb ||
      f.upload_kbps !== syncedFiles.upload_kbps ||
      f.keep_versions_days !== syncedFiles.keep_versions_days
    ) {
      syncedFiles = {
        max_file_mb: f.max_file_mb,
        max_root_gb: f.max_root_gb,
        hub_quota_gb: f.hub_quota_gb,
        upload_kbps: f.upload_kbps,
        keep_versions_days: f.keep_versions_days,
      };
      maxFileMb = f.max_file_mb;
      maxRootGb = f.max_root_gb;
      hubQuotaGb = f.hub_quota_gb;
      uploadKbps = f.upload_kbps;
      keepVersionsDays = f.keep_versions_days;
    }
  });

  const portDirty = $derived(Number(portDraft) !== settings.config.daemon.port);
  const filesDirty = $derived(
    Number(maxFileMb) !== settings.config.files.max_file_mb ||
      Number(maxRootGb) !== settings.config.files.max_root_gb ||
      Number(hubQuotaGb) !== settings.config.files.hub_quota_gb ||
      Number(uploadKbps) !== settings.config.files.upload_kbps ||
      Number(keepVersionsDays) !== settings.config.files.keep_versions_days,
  );

  async function saveConfig(mutate: (c: Config) => Config, msg = 'Saved'): Promise<boolean> {
    saving = true;
    try {
      const next = mutate(settings.config);
      const updated = await api.settings.patch({ config: next, base: settings.config });
      onsaved(updated);
      app.toast(msg, 'info');
      if (app.admin && !rawDirty) {
        void loadRaw();
      }
      return true;
    } catch (e) {
      app.noteForbidden(e);
      app.toast(errorMessage(e));
      return false;
    } finally {
      saving = false;
    }
  }

  async function savePort(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!app.admin || saving) return;
    portError = null;
    const p = Math.round(Number(portDraft));
    if (!Number.isFinite(p) || p < 1024 || p > 65535) {
      portError = 'Port must be an integer between 1024 and 65535.';
      return;
    }
    const ok = await saveConfig(
      (c) => ({ ...c, daemon: { ...c.daemon, port: p } }),
      `Daemon port set to ${p} (restart blirp to apply)`,
    );
    if (ok) {
      syncedPort = p;
      portDraft = p;
    }
  }

  async function saveFiles(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!app.admin || saving) return;
    filesError = null;
    const mf = Math.round(Number(maxFileMb));
    const mr = Math.round(Number(maxRootGb));
    const hq = Math.round(Number(hubQuotaGb));
    const uk = Math.round(Number(uploadKbps));
    const kv = Math.round(Number(keepVersionsDays));
    if (
      !Number.isFinite(mf) ||
      mf < 1 ||
      mf > 1024 ||
      !Number.isFinite(mr) ||
      mr < 1 ||
      mr > 1024 ||
      !Number.isFinite(hq) ||
      hq < 0 ||
      !Number.isFinite(uk) ||
      uk < 0 ||
      !Number.isFinite(kv) ||
      kv < 1
    ) {
      filesError =
        'Enter valid limits: Max file MB (1–1024), Max folder GB (1–1024), Keep versions days (≥ 1), and non-negative quota/bandwidth.';
      return;
    }
    await saveConfig(
      (c) => ({
        ...c,
        files: {
          ...c.files,
          max_file_mb: mf,
          max_root_gb: mr,
          hub_quota_gb: hq,
          upload_kbps: uk,
          keep_versions_days: kv,
        },
      }),
      'File sync quotas & limits saved',
    );
  }

  // Card 3: Raw config.toml Editor
  let rawPath = $state('');
  let rawContent = $state('');
  let rawOriginal = $state('');
  let rawLoading = $state(false);
  let rawSaving = $state(false);
  let rawError: string | null = $state(null);

  const rawDirty = $derived(rawContent !== rawOriginal);

  async function loadRaw(): Promise<void> {
    if (!app.admin) return;
    rawLoading = true;
    rawError = null;
    try {
      const res = await api.settings.getRaw();
      rawPath = res.path;
      rawContent = res.content;
      rawOriginal = res.content;
    } catch (e) {
      rawError = errorMessage(e);
    } finally {
      rawLoading = false;
    }
  }

  $effect(() => {
    if (app.admin) {
      void loadRaw();
    }
  });

  async function saveRaw(): Promise<void> {
    if (!app.admin || rawSaving) return;
    rawSaving = true;
    rawError = null;
    try {
      const res = await api.settings.saveRaw(rawContent);
      rawPath = res.path;
      rawContent = res.content;
      rawOriginal = res.content;
      const fresh = await api.settings.get();
      onsaved(fresh);
      app.toast('config.toml validated and applied', 'info');
    } catch (e) {
      app.noteForbidden(e);
      rawError = errorMessage(e);
    } finally {
      rawSaving = false;
    }
  }

  // Card 4: Reset all local browser UI preferences
  async function resetAllLocalPrefs(): Promise<void> {
    const ok = await dialogs.confirm({
      title: 'Reset all local browser preferences?',
      body: 'Resets appearance (surface, accent, layout, fonts, motion), composer/voice prefs, and terminal settings in this browser to defaults. Server config.toml is not modified.',
      confirm: 'Reset local preferences',
      danger: true,
    });
    if (!ok) return;
    resetUiPrefs();
    resetTerminalSettings();
    app.toast('All local appearance and terminal preferences reset', 'info');
  }
</script>

<section class="card panel-pad" aria-labelledby="adv-daemon-h">
  <div class="card-head">
    <div>
      <h2 class="h" id="adv-daemon-h">Daemon &amp; Updates</h2>
      <p class="hint sub-gap">Local listener port and background release checks.</p>
    </div>
    {#if !app.admin}
      <span class="badge">Read-only</span>
    {/if}
  </div>

  <form class="port-form top" onsubmit={savePort}>
    <label class="field m0" for="adv-port">
      <span>Local daemon port (<code>127.0.0.1</code>)</span>
      <div class="inline-form">
        <input
          id="adv-port"
          class="input mono num port-input"
          type="number"
          min={1024}
          max={65535}
          step={1}
          disabled={!app.admin || saving}
          bind:value={portDraft}
        />
        {#if app.admin}
          <button type="submit" class="btn primary" disabled={saving || !portDirty}>
            {saving ? 'Saving…' : 'Save port'}
          </button>
        {/if}
      </div>
      <span class="hint">Valid range: 1024–65535. A daemon restart is required before the new port takes effect.</span>
    </label>
    {#if portError}
      <p class="hint err m0" role="alert">{portError}</p>
    {/if}
  </form>

  <div class="divider">
    <label class="check">
      <input
        type="checkbox"
        disabled={!app.admin || saving}
        checked={settings.config.update.check}
        onchange={async (e) => {
          const el = e.currentTarget;
          const checked = el.checked;
          if (
            !(await saveConfig(
              (c) => ({ ...c, update: { ...c.update, check: checked } }),
              checked ? 'Daily update checks enabled' : 'Daily update checks disabled',
            ))
          ) {
            el.checked = settings.config.update.check;
          }
        }}
      />
      <span>Check GitHub once a day for newer blirp releases</span>
    </label>
  </div>
</section>

<section class="card panel-pad" aria-labelledby="adv-files-h">
  <div class="card-head">
    <div>
      <h2 class="h" id="adv-files-h">File Sync Quotas &amp; Rate Limits</h2>
      <p class="hint sub-gap">Caps for project file syncing through the hub.</p>
    </div>
  </div>

  <form class="top" onsubmit={saveFiles}>
    <div class="grid-2">
      <label class="field" for="adv-max-file">
        <span>Max single file size (MB)</span>
        <input
          id="adv-max-file"
          class="input mono num"
          type="number"
          min={1}
          max={1024}
          step={1}
          disabled={!app.admin || saving}
          bind:value={maxFileMb}
        />
        <span class="hint">Files larger than this are skipped and listed.</span>
      </label>

      <label class="field" for="adv-max-root">
        <span>Max folder size (GB)</span>
        <input
          id="adv-max-root"
          class="input mono num"
          type="number"
          min={1}
          max={1024}
          step={1}
          disabled={!app.admin || saving}
          bind:value={maxRootGb}
        />
        <span class="hint">Folders exceeding this cap pause until shrunk via <code>.blirpignore</code>.</span>
      </label>

      <label class="field" for="adv-hub-quota">
        <span>Hub storage quota (GB)</span>
        <input
          id="adv-hub-quota"
          class="input mono num"
          type="number"
          min={0}
          step={1}
          disabled={!app.admin || saving}
          bind:value={hubQuotaGb}
        />
        <span class="hint">0 = automatically use half of free disk space on first hub run.</span>
      </label>

      <label class="field" for="adv-upload-kbps">
        <span>Upload bandwidth limit (KB/s)</span>
        <input
          id="adv-upload-kbps"
          class="input mono num"
          type="number"
          min={0}
          step={100}
          disabled={!app.admin || saving}
          bind:value={uploadKbps}
        />
        <span class="hint">0 = unlimited upload rate per machine.</span>
      </label>

      <label class="field" for="adv-keep-days">
        <span>Keep replaced file versions (days)</span>
        <input
          id="adv-keep-days"
          class="input mono num"
          type="number"
          min={1}
          step={1}
          disabled={!app.admin || saving}
          bind:value={keepVersionsDays}
        />
        <span class="hint">Hub retention period for previous versions of synced files.</span>
      </label>
    </div>

    {#if filesError}
      <p class="hint err m0" role="alert">{filesError}</p>
    {/if}

    {#if app.admin}
      <div class="actions">
        <button type="submit" class="btn sm primary" disabled={saving || !filesDirty}>
          {saving ? 'Saving…' : 'Save file sync limits'}
        </button>
      </div>
    {/if}
  </form>
</section>

<section class="card panel-pad" aria-labelledby="adv-raw-h">
  <div class="card-head">
    <div>
      <div class="row wrap">
        <FileCode size={15} class="faint" aria-hidden="true" />
        <h2 class="h" id="adv-raw-h">Raw <code>config.toml</code> Editor</h2>
        {#if rawDirty}
          <span class="badge accent">Unsaved changes</span>
        {/if}
      </div>
      {#if rawPath}
        <p class="hint mono sub-gap">{rawPath}</p>
      {:else}
        <p class="hint sub-gap">Direct TOML editor with full schema validation on save.</p>
      {/if}
    </div>
    {#if app.admin}
      <div class="row">
        <button type="button" class="btn sm" disabled={rawLoading || rawSaving} onclick={() => void loadRaw()}>
          <RefreshCw size={12} aria-hidden="true" />{rawLoading ? 'Loading…' : 'Reload'}
        </button>
        <button
          type="button"
          class="btn sm primary"
          disabled={rawLoading || rawSaving || !rawDirty}
          onclick={() => void saveRaw()}
        >
          <Save size={12} aria-hidden="true" />{rawSaving ? 'Validating…' : 'Validate & Save'}
        </button>
      </div>
    {/if}
  </div>

  {#if !app.admin}
    <p class="muted small top m0">
      Raw <code>config.toml</code> editing is admin-only. Open Settings from this machine's desktop app or CLI to edit.
    </p>
  {:else}
    {#if rawError}
      <div class="error-banner top" role="alert">
        <strong>Validation / TOML error</strong>
        <pre class="mono m0">{rawError}</pre>
      </div>
    {/if}
    <textarea
      aria-label="Raw config.toml contents"
      class="textarea mono raw-editor top"
      rows={18}
      spellcheck="false"
      disabled={rawLoading || rawSaving}
      bind:value={rawContent}
    ></textarea>
    <p class="hint sub-gap">
      Saving validates TOML syntax and config schema before writing. All other Settings tabs refresh automatically.
    </p>
  {/if}
</section>

<section class="card panel-pad" aria-labelledby="adv-local-h">
  <div class="card-head">
    <div>
      <h2 class="h" id="adv-local-h">Local Browser Preferences</h2>
      <p class="hint sub-gap">
        Reset all visual appearance, composer/voice, and terminal preferences stored in this browser.
      </p>
    </div>
    <button type="button" class="btn sm danger" onclick={() => void resetAllLocalPrefs()}>
      <RotateCcw size={12} aria-hidden="true" />Reset local preferences
    </button>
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
    margin: 3px 0 0;
  }
  .top {
    margin-top: 12px;
  }
  .m0 {
    margin: 0;
  }
  .port-form {
    display: grid;
    gap: 6px;
  }
  .inline-form {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .port-input {
    width: 140px;
  }
  .divider {
    margin-top: 14px;
    padding-top: 14px;
    border-top: 1px solid var(--border);
  }
  .grid-2 {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 0 14px;
  }
  .actions {
    display: flex;
    gap: 8px;
    margin-top: 4px;
  }
  .raw-editor {
    min-height: 300px;
    font-size: 12.5px;
    line-height: 1.5;
    tab-size: 2;
  }
  .error-banner {
    padding: 10px 12px;
    border-radius: var(--radius-sm);
    border: 1px solid color-mix(in srgb, var(--danger) 35%, transparent);
    background: var(--failed-bg);
    color: var(--danger);
    display: grid;
    gap: 4px;
    font-size: 12.5px;
  }
  .error-banner pre {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-size: 12px;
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
