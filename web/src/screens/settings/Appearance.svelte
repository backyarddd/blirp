<script lang="ts">
  import { app } from '../../lib/app.svelte';
  import { setTheme, theme, type ThemePref } from '../../lib/theme.svelte';
  import { NOTIFY_EVENTS, permissionHint, primeSound, type NotifyPrefs } from '../../lib/notify';
  import { isMac } from '../../lib/prefs';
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

  const prefs = $derived(app.notifyPrefs);
  const perm = $derived(app.notifyPermission);
  let test: { ok: boolean; detail: string } | null = $state(null);
  let testing = $state(false);

  const terminalAtDefaults = $derived(
    terminalSettings.fontSize === TERMINAL_DEFAULTS.fontSize &&
      terminalSettings.lineHeight === TERMINAL_DEFAULTS.lineHeight &&
      terminalSettings.letterSpacing === TERMINAL_DEFAULTS.letterSpacing &&
      terminalSettings.cursorStyle === TERMINAL_DEFAULTS.cursorStyle &&
      terminalSettings.cursorBlink === TERMINAL_DEFAULTS.cursorBlink &&
      (!isMac || terminalSettings.macOptionIsMeta === TERMINAL_DEFAULTS.macOptionIsMeta),
  );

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
  .m0 {
    margin: 0;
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
