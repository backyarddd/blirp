<script lang="ts">
  import Check from '@lucide/svelte/icons/check';
  import { app } from '../../lib/app.svelte';
  import { setTheme, theme, type ThemePref } from '../../lib/theme.svelte';
  import { NOTIFY_EVENTS, permissionHint, primeSound, type NotifyPrefs } from '../../lib/notify';
  import { isMac } from '../../lib/prefs';
  import {
    ACCENT_OPTIONS,
    DENSITY_OPTIONS,
    MONO_FONT_OPTIONS,
    SURFACE_OPTIONS,
    UI_FONT_OPTIONS,
    isUiPrefsAtDefaults,
    resetUiPrefs,
    setUiPrefs,
    uiPrefs,
    type AccentPreset,
    type ChatAlignPreset,
    type ChatWidthPreset,
    type MonoFontPreset,
    type MotionPref,
    type SurfacePreset,
    type UiFontPreset,
  } from '../../lib/appearance.svelte';
  import {
    LIMITS,
    TERMINAL_DEFAULTS,
    resetTerminalSettings,
    setTerminalSettings,
    terminalSettings,
    type CursorStyle,
  } from '../../lib/terminal/settings.svelte';

  const OPTIONS: { id: ThemePref; label: string }[] = [
    { id: 'system', label: 'Match system' },
    { id: 'light', label: 'Light' },
    { id: 'dark', label: 'Dark' },
  ];

  const SURFACE_LABELS: Record<SurfacePreset, string> = {
    default: 'Default',
    oled: 'True Black OLED',
    midnight: 'Midnight',
    graphite: 'Graphite',
    paper: 'Warm Paper',
  };

  const ACCENT_LABELS: Record<AccentPreset, string> = {
    red: 'Blirp Red',
    blue: 'Electric Blue',
    violet: 'Violet',
    emerald: 'Emerald',
    amber: 'Amber',
    rose: 'Rose',
    mono: 'Monochrome',
  };

  const CHAT_WIDTHS: readonly { id: ChatWidthPreset; label: string }[] = [
    { id: 'compact', label: 'Compact (860px)' },
    { id: 'standard', label: 'Standard (1120px)' },
    { id: 'wide', label: 'Wide (1440px)' },
    { id: 'full', label: 'Full' },
  ];

  const CHAT_ALIGNS: readonly { id: ChatAlignPreset; label: string }[] = [
    { id: 'left', label: 'Left' },
    { id: 'center', label: 'Centered' },
  ];

  const MOTION_PREFS: readonly { id: MotionPref; label: string }[] = [
    { id: 'system', label: 'Match system' },
    { id: 'reduce', label: 'Reduce motion' },
    { id: 'normal', label: 'Full motion' },
  ];

  const prefs = $derived(app.notifyPrefs);
  const perm = $derived(app.notifyPermission);
  let test: { ok: boolean; detail: string } | null = $state(null);
  let testing = $state(false);

  const appearanceAtDefaults = $derived(isUiPrefsAtDefaults());

  const terminalAtDefaults = $derived(
    terminalSettings.fontSize === TERMINAL_DEFAULTS.fontSize &&
      terminalSettings.lineHeight === TERMINAL_DEFAULTS.lineHeight &&
      terminalSettings.letterSpacing === TERMINAL_DEFAULTS.letterSpacing &&
      terminalSettings.cursorStyle === TERMINAL_DEFAULTS.cursorStyle &&
      terminalSettings.cursorBlink === TERMINAL_DEFAULTS.cursorBlink &&
      (!isMac || terminalSettings.macOptionIsMeta === TERMINAL_DEFAULTS.macOptionIsMeta),
  );

  function resetAppearance(): void {
    resetUiPrefs();
    app.toast('Appearance settings reset to defaults', 'info');
  }

  function resetTerminal(): void {
    resetTerminalSettings();
    app.toast('Terminal settings reset to defaults', 'info');
  }

  function update(patch: Partial<NotifyPrefs>): void {
    app.setNotifyPrefs({ ...prefs, ...patch });
  }

  function setSound(on: boolean): void {
    if (on) primeSound(); // a click: lets later chimes play
    update({ sound: on });
  }

  async function sendTest(): Promise<void> {
    testing = true;
    test = null;
    try {
      test = await app.testNotification();
    } finally {
      testing = false;
    }
  }
</script>

<section class="card panel-pad">
  <div class="card-head">
    <div class="row wrap">
      <h2 class="h">Theme</h2>
      <span class="badge">Browser only</span>
    </div>
    <button type="button" class="btn sm" disabled={appearanceAtDefaults} onclick={resetAppearance}>Reset appearance</button>
  </div>
  <div class="pills top" role="radiogroup" aria-label="Theme">
    {#each OPTIONS as o (o.id)}
      <button
        type="button"
        class="pill"
        role="radio"
        aria-checked={theme.pref === o.id}
        class:active={theme.pref === o.id}
        onclick={() => setTheme(o.id)}
      >
        {o.label}
      </button>
    {/each}
  </div>

  <div class="sub-section">
    <div class="sub-head">
      <span class="label">Surface palette</span>
      <span class="hint">
        {SURFACE_OPTIONS.find((s) => s.id === uiPrefs.surface)?.description ?? ''}
      </span>
    </div>
    <div class="surface-grid" role="radiogroup" aria-label="Surface palette">
      {#each SURFACE_OPTIONS as s (s.id)}
        {@const active = uiPrefs.surface === s.id}
        <button
          type="button"
          class="surface-card"
          class:active
          role="radio"
          aria-checked={active}
          onclick={() => setUiPrefs({ surface: s.id })}
        >
          <span class="swatch-strip" aria-hidden="true">
            <span class="swatch-seg" style="background: {s.swatches[0]}"></span>
            <span class="swatch-seg" style="background: {s.swatches[1]}"></span>
            <span class="swatch-seg" style="background: {s.swatches[2]}"></span>
          </span>
          <span class="surface-meta">
            <span class="surface-name">{SURFACE_LABELS[s.id]}</span>
            {#if s.theme !== 'any'}
              <span class="surface-mode">{s.theme}</span>
            {/if}
          </span>
        </button>
      {/each}
    </div>
  </div>

  <div class="sub-section">
    <div class="sub-head">
      <span class="label">Accent color</span>
      <span class="hint">{ACCENT_LABELS[uiPrefs.accent]}</span>
    </div>
    <div class="accent-row" role="radiogroup" aria-label="Accent color">
      {#each ACCENT_OPTIONS as a (a.id)}
        {@const active = uiPrefs.accent === a.id}
        {@const color = theme.resolved === 'dark' ? a.swatchDark : a.swatchLight}
        <button
          type="button"
          class="accent-chip"
          class:active
          role="radio"
          aria-checked={active}
          title={ACCENT_LABELS[a.id]}
          onclick={() => setUiPrefs({ accent: a.id })}
        >
          <span class="accent-dot" style="background: {color}">
            {#if active}
              <Check size={11} strokeWidth={3} aria-hidden="true" />
            {/if}
          </span>
          <span class="accent-name">{ACCENT_LABELS[a.id]}</span>
        </button>
      {/each}
    </div>
  </div>

  <div class="preview-strip" aria-label="Live appearance preview">
    <div class="preview-main">
      <span class="badge accent">Accent</span>
      <span class="preview-text">Live surface &amp; typography preview</span>
      <code class="preview-code mono">fn main() -&gt; Result&lt;()&gt;</code>
    </div>
    <span class="preview-btn">Action</span>
  </div>
</section>

<section class="card panel-pad" aria-labelledby="layout-type-h">
  <div class="card-head">
    <div class="row wrap">
      <h2 class="h" id="layout-type-h">Layout, Typography &amp; Motion</h2>
      <span class="badge">Browser only</span>
    </div>
  </div>

  <div class="field top">
    <span>Chat width</span>
    <div class="pills wrap-pills" role="radiogroup" aria-label="Chat width">
      {#each CHAT_WIDTHS as w (w.id)}
        <button
          type="button"
          class="pill"
          role="radio"
          aria-checked={uiPrefs.chatWidth === w.id}
          class:active={uiPrefs.chatWidth === w.id}
          onclick={() => setUiPrefs({ chatWidth: w.id })}
        >
          {w.label}
        </button>
      {/each}
    </div>
  </div>

  <div class="grid-2">
    <div class="field">
      <span>Chat alignment</span>
      <div class="pills" role="radiogroup" aria-label="Chat alignment">
        {#each CHAT_ALIGNS as a (a.id)}
          <button
            type="button"
            class="pill"
            role="radio"
            aria-checked={uiPrefs.chatAlign === a.id}
            class:active={uiPrefs.chatAlign === a.id}
            onclick={() => setUiPrefs({ chatAlign: a.id })}
          >
            {a.label}
          </button>
        {/each}
      </div>
    </div>

    <div class="field">
      <span>UI density</span>
      <div class="pills" role="radiogroup" aria-label="UI density">
        {#each DENSITY_OPTIONS as d (d.id)}
          <button
            type="button"
            class="pill"
            role="radio"
            aria-checked={uiPrefs.density === d.id}
            class:active={uiPrefs.density === d.id}
            onclick={() => setUiPrefs({ density: d.id })}
          >
            {d.label}
          </button>
        {/each}
      </div>
    </div>
  </div>

  <div class="toggle-row bottom-sm">
    <label class="check">
      <input
        type="checkbox"
        checked={uiPrefs.gridCenterSpan}
        onchange={(e) => setUiPrefs({ gridCenterSpan: e.currentTarget.checked })}
      />
      <span>Center chat content inside wide spanning Grid View tiles</span>
    </label>
  </div>

  <div class="field top-sm">
    <div class="range-head">
      <label class="label" for="ui-font-scale">Font scale</label>
      <span class="badge mono num">{uiPrefs.fontScale}%</span>
    </div>
    <input
      id="ui-font-scale"
      class="range"
      type="range"
      min={85}
      max={125}
      step={5}
      value={uiPrefs.fontScale}
      oninput={(e) => setUiPrefs({ fontScale: e.currentTarget.valueAsNumber })}
    />
    <div class="range-ticks mono">
      <span>85%</span>
      <span>100%</span>
      <span>125%</span>
    </div>
  </div>

  <div class="grid-2">
    <label class="field" for="ui-font-select">
      <span>UI font family</span>
      <select
        id="ui-font-select"
        class="select"
        value={uiPrefs.uiFont}
        onchange={(e) => setUiPrefs({ uiFont: e.currentTarget.value as UiFontPreset })}
      >
        {#each UI_FONT_OPTIONS as f (f.id)}
          <option value={f.id}>{f.label}{f.description ? ` — ${f.description}` : ''}</option>
        {/each}
      </select>
    </label>

    <label class="field" for="mono-font-select">
      <span>Code / monospace font</span>
      <select
        id="mono-font-select"
        class="select"
        value={uiPrefs.monoFont}
        onchange={(e) => setUiPrefs({ monoFont: e.currentTarget.value as MonoFontPreset })}
      >
        {#each MONO_FONT_OPTIONS as f (f.id)}
          <option value={f.id}>{f.label}{f.description ? ` — ${f.description}` : ''}</option>
        {/each}
      </select>
    </label>
  </div>

  <div class="field m0">
    <span>Motion &amp; animations</span>
    <div class="pills" role="radiogroup" aria-label="Motion preference">
      {#each MOTION_PREFS as m (m.id)}
        <button
          type="button"
          class="pill"
          role="radio"
          aria-checked={uiPrefs.motion === m.id}
          class:active={uiPrefs.motion === m.id}
          onclick={() => setUiPrefs({ motion: m.id })}
        >
          {m.label}
        </button>
      {/each}
    </div>
  </div>
</section>

<section class="card panel-pad" aria-labelledby="terminal-h">
  <div class="card-head">
    <div class="row wrap">
      <h2 class="h" id="terminal-h">Terminal</h2>
      <span class="badge">Browser only</span>
    </div>
    <button type="button" class="btn sm" disabled={terminalAtDefaults} onclick={resetTerminal}>Reset to defaults</button>
  </div>

  <div class="grid-2 top">
    <label class="field" for="term-font">
      <span>Font size</span>
      <input
        id="term-font"
        class="input mono num"
        type="number"
        min={LIMITS.fontSize.min}
        max={LIMITS.fontSize.max}
        step={LIMITS.fontSize.step}
        value={terminalSettings.fontSize}
        onchange={(e) => setTerminalSettings({ fontSize: e.currentTarget.valueAsNumber })}
      />
    </label>
    <label class="field" for="term-line">
      <span>Line height</span>
      <input
        id="term-line"
        class="input mono num"
        type="number"
        min={LIMITS.lineHeight.min}
        max={LIMITS.lineHeight.max}
        step={LIMITS.lineHeight.step}
        value={terminalSettings.lineHeight}
        onchange={(e) => setTerminalSettings({ lineHeight: e.currentTarget.valueAsNumber })}
      />
    </label>
    <label class="field" for="term-spacing">
      <span>Letter spacing (px)</span>
      <input
        id="term-spacing"
        class="input mono num"
        type="number"
        min={LIMITS.letterSpacing.min}
        max={LIMITS.letterSpacing.max}
        step={LIMITS.letterSpacing.step}
        value={terminalSettings.letterSpacing}
        onchange={(e) => setTerminalSettings({ letterSpacing: e.currentTarget.valueAsNumber })}
      />
    </label>
    <label class="field" for="term-cursor">
      <span>Cursor</span>
      <select
        id="term-cursor"
        class="select"
        value={terminalSettings.cursorStyle}
        onchange={(e) => setTerminalSettings({ cursorStyle: e.currentTarget.value as CursorStyle })}
      >
        <option value="block">Block</option>
        <option value="underline">Underline</option>
        <option value="bar">Bar</option>
      </select>
    </label>
  </div>

  <div class="toggle-row">
    <label class="check">
      <input
        type="checkbox"
        checked={terminalSettings.cursorBlink}
        onchange={(e) => setTerminalSettings({ cursorBlink: e.currentTarget.checked })}
      />
      <span>Blinking cursor</span>
    </label>
    {#if isMac}
      <label class="check">
        <input
          type="checkbox"
          checked={terminalSettings.macOptionIsMeta}
          onchange={(e) => setTerminalSettings({ macOptionIsMeta: e.currentTarget.checked })}
        />
        <span>Use Option as Meta (Alt for Option+Enter / Option+letter)</span>
      </label>
    {/if}
  </div>
</section>

<section class="card panel-pad" aria-labelledby="notify-h">
  <div class="card-head">
    <h2 class="h" id="notify-h">Notifications</h2>
  </div>

  <label class="check top">
    <input type="checkbox" checked={prefs.enabled} onchange={(e) => update({ enabled: e.currentTarget.checked })} />
    <span>Notify when a background session needs attention</span>
  </label>

  <fieldset class="events" disabled={!prefs.enabled}>
    <legend class="muted small">Notify when a session</legend>
    <div class="events-grid">
      {#each NOTIFY_EVENTS as ev (ev.id)}
        <label class="check">
          <input
            type="checkbox"
            checked={prefs.events[ev.id]}
            onchange={(e) => update({ events: { ...prefs.events, [ev.id]: e.currentTarget.checked } })}
          />
          <span>{ev.label}</span>
        </label>
      {/each}
    </div>
    <label class="check sound-check">
      <input type="checkbox" checked={prefs.sound} onchange={(e) => setSound(e.currentTarget.checked)} />
      <span>Play a sound</span>
    </label>
  </fieldset>

  <p class="hint perm-line">
    {#if perm === 'desktop'}
      Sends a system notification from the desktop app (plus taskbar/dock attention).
    {:else if perm === 'granted'}
      Browser notifications enabled for background tabs.
    {:else}
      {permissionHint(perm)}
    {/if}
  </p>

  {#if perm === 'denied'}
    <p class="hint bad m0" role="status">
      Desktop notifications are blocked for this site. Re-enable them in your browser's site permissions.
    </p>
  {/if}

  <div class="actions">
    {#if perm === 'default'}
      <button type="button" class="btn sm" onclick={() => app.enableBrowserNotifications()}>Enable desktop notifications</button>
    {/if}
    <button type="button" class="btn sm" disabled={testing || !prefs.enabled} onclick={sendTest}>Send test notification</button>
  </div>

  {#if test}
    <p class="hint test-msg" class:bad={!test.ok} role="status">
      {test.ok ? '' : 'Not shown:'}
      {test.detail}
      {#if test.ok}
        Nothing appeared? Check Do not disturb / Focus settings for your OS.
      {/if}
    </p>
  {/if}
</section>

<style>
  .card-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }
  .h {
    font-size: 15px;
    margin: 0;
  }
  .top {
    margin-top: 12px;
  }
  .top-sm {
    margin-top: 8px;
  }
  .bottom-sm {
    margin-bottom: 6px;
  }
  .m0 {
    margin: 0;
  }
  .sub-section {
    margin-top: 14px;
    padding-top: 14px;
    border-top: 1px solid var(--border);
    display: grid;
    gap: 8px;
  }
  .sub-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
  }
  .surface-grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(136px, 1fr));
    gap: 8px;
  }
  .surface-card {
    display: grid;
    gap: 6px;
    padding: 8px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--panel-2);
    text-align: left;
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      box-shadow 0.12s ease;
  }
  .surface-card:hover {
    border-color: var(--border-strong);
  }
  .surface-card.active {
    border-color: var(--accent);
    box-shadow: 0 0 0 1px var(--accent);
  }
  .swatch-strip {
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    height: 20px;
    border-radius: var(--radius-xs);
    overflow: hidden;
    border: 1px solid var(--border-strong);
  }
  .swatch-seg {
    display: block;
    height: 100%;
  }
  .surface-meta {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 4px;
  }
  .surface-name {
    font-size: 12px;
    font-weight: 600;
    color: var(--text);
  }
  .surface-mode {
    font-size: 10px;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-3);
  }
  .accent-row {
    display: flex;
    flex-wrap: wrap;
    gap: 7px;
  }
  .accent-chip {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    padding: 4px 10px 4px 6px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 12.5px;
    font-weight: 500;
    cursor: pointer;
    transition:
      border-color 0.12s ease,
      color 0.12s ease,
      background-color 0.12s ease;
  }
  .accent-chip:hover {
    border-color: var(--border-strong);
    color: var(--text);
  }
  .accent-chip.active {
    border-color: var(--accent);
    background: var(--panel);
    color: var(--text);
    font-weight: 600;
  }
  .accent-dot {
    width: 16px;
    height: 16px;
    border-radius: 999px;
    display: inline-grid;
    place-items: center;
    color: var(--accent-contrast);
    border: 1px solid rgb(0 0 0 / 0.16);
    flex: none;
  }
  .preview-strip {
    margin-top: 14px;
    padding: 10px 12px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--bg);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
  }
  .preview-main {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    min-width: 0;
  }
  .preview-text {
    font-size: 13px;
    color: var(--text);
    font-weight: 500;
  }
  .preview-code {
    font-size: 11.5px;
    padding: 2px 6px;
    border-radius: var(--radius-xs);
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
  }
  .preview-btn {
    display: inline-flex;
    align-items: center;
    height: 24px;
    padding: 0 10px;
    border-radius: var(--radius-sm);
    background: var(--accent);
    color: var(--accent-contrast);
    font-size: 12px;
    font-weight: 600;
    user-select: none;
  }
  .wrap-pills {
    flex-wrap: wrap;
  }
  .range-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .range {
    width: 100%;
    accent-color: var(--accent);
    cursor: pointer;
  }
  .range-ticks {
    display: flex;
    justify-content: space-between;
    font-size: 11px;
    color: var(--text-3);
  }
  .grid-2 {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 0 14px;
  }
  .toggle-row {
    display: flex;
    flex-wrap: wrap;
    gap: 10px 20px;
    padding-top: 4px;
  }
  .events {
    border: 0;
    margin: 12px 0 0;
    padding: 12px 0 0;
    border-top: 1px solid var(--border);
    display: grid;
    gap: 8px;
  }
  .events legend {
    padding: 0;
    margin-bottom: 6px;
    float: left;
    width: 100%;
  }
  .events-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px 14px;
  }
  .sound-check {
    padding-top: 4px;
  }
  .perm-line {
    margin: 12px 0 0;
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 10px;
  }
  .test-msg {
    margin: 8px 0 0;
  }
  .bad {
    color: var(--danger);
  }
  @media (max-width: 600px) {
    .grid-2,
    .events-grid {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
