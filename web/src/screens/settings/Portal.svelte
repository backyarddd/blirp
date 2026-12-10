<script lang="ts">
  import { untrack } from 'svelte';
  import Copy from '@lucide/svelte/icons/copy';
  import { api, request } from '../../lib/api/client';
  import type { BrowserInvite, PortalConfig, SettingsView } from '../../lib/api/types.gen';
  import { app } from '../../lib/app.svelte';
  import { copyText } from '../../lib/manage';
  import QrCode from '../../lib/components/QrCode.svelte';
  import Expiry from '../../lib/components/Expiry.svelte';

  interface TailscaleStatus {
    installed: boolean;
    running: boolean;
    dns_name: string | null;
    serve_command: string;
    https_url: string | null;
  }

  let { settings, onsaved }: { settings: SettingsView; onsaved: (s: SettingsView) => void } = $props();

  const status = $derived(app.sync);
  const running = $derived(status?.portal_url != null);

  let port = $state(untrack(() => settings.config.portal.lan_port));
  let saving = $state(false);

  let ts = $state.raw<TailscaleStatus | null>(null);
  let loadingTs = $state(false);
  let tsError = $state<string | null>(null);

  const serveCommand = $derived(
    `tailscale serve --bg https+insecure://127.0.0.1:${settings.config.portal.lan_port}`,
  );
  const tsUrl = $derived.by(() => {
    const url = ts?.https_url;
    return url && url.startsWith('https://') ? url.replace(/\/+$/, '') : null;
  });

  async function refreshTailscale(): Promise<void> {
    if (!app.admin || loadingTs) return;
    loadingTs = true;
    tsError = null;
    try {
      ts = await request<TailscaleStatus>('GET', '/api/portal/tailscale');
    } catch (e) {
      tsError = e instanceof Error ? e.message : String(e);
    } finally {
      loadingTs = false;
    }
  }

  $effect(() => {
    if (app.admin) {
      void untrack(() => refreshTailscale());
    }
  });

  async function patchPortal(p: Partial<PortalConfig>): Promise<void> {
    saving = true;
    const config = { ...settings.config, portal: { ...settings.config.portal, ...p } };
    const s = await app.saveSettings({ config, base: settings.config }, 'Portal settings saved');
    saving = false;
    if (s) {
      onsaved(s);
      port = s.config.portal.lan_port;
      void app.refreshSync();
      void refreshTailscale();
    }
  }

  async function savePort(e: SubmitEvent): Promise<void> {
    e.preventDefault();
    if (!Number.isInteger(port) || port < 1024 || port > 65535) {
      app.toast('Pick a port between 1024 and 65535.');
      return;
    }
    await patchPortal({ lan_port: port });
  }

  let login = $state.raw<BrowserInvite | null>(null);
  let creatingLogin = $state(false);
  let linkMode = $state<'lan' | 'tailscale'>('lan');

  function swapOrigin(rawUrl: string, newOrigin: string): string {
    try {
      const parsed = new URL(rawUrl);
      return `${newOrigin}${parsed.pathname}${parsed.search}`;
    } catch {
      return rawUrl;
    }
  }

  const activeLoginUrl = $derived.by(() => {
    if (!login) return null;
    return linkMode === 'tailscale' && tsUrl ? swapOrigin(login.url, tsUrl) : login.url;
  });

  async function createLogin(): Promise<void> {
    if (creatingLogin) return;
    creatingLogin = true;
    login = (await app.act(() => api.devices.browserInvite())) ?? null;
    creatingLogin = false;
  }
</script>

<section class="card panel-pad">
  <h2 class="h">LAN portal</h2>
  <p class="hint">
    A hub can serve this UI over HTTPS on your local network so a phone or another computer can watch and steer sessions. Devices
    sign in by scanning a one-time QR code from a screen that is already signed in. Prefer <code>tailscale serve</code> for access
    from outside your network.
  </p>
  {#if app.admin}
    <label class="check">
      <input type="checkbox" checked={settings.config.portal.lan} disabled={saving} onchange={(e) => patchPortal({ lan: e.currentTarget.checked })} />
      <span>Serve the portal on the local network</span>
    </label>
    <form class="row wrap port" onsubmit={savePort}>
      <label class="field">
        <span>HTTPS port</span>
        <input class="input" type="number" min="1024" max="65535" bind:value={port} />
      </label>
      <button type="submit" class="btn" disabled={saving || port === settings.config.portal.lan_port}>Save port</button>
    </form>
    <p class="hint">The portal runs while this machine is the hub. Changes apply right away; if the port is taken the setting is kept and the portal stays off until you pick a free one.</p>
  {/if}
  {#if running && status}
    <dl class="facts">
      <dt>Address</dt>
      <dd class="copy-dd">
        <span class="mono small" data-testid="portal-url">{status.portal_url}</span>
        {#if status.portal_url}
          <button type="button" class="icon-btn sm" aria-label="Copy portal URL" title="Copy portal URL" onclick={() => status.portal_url && copyText(status.portal_url, 'Portal URL')}
            ><Copy size={13} /></button
          >
        {/if}
      </dd>
      <dt>Certificate fingerprint</dt>
      <dd class="copy-dd">
        <span class="mono small fp">{status.portal_cert_fingerprint ?? 'Not generated yet'}</span>
        {#if status.portal_cert_fingerprint}
          <button
            type="button"
            class="icon-btn sm"
            aria-label="Copy certificate fingerprint"
            title="Copy fingerprint"
            onclick={() => status.portal_cert_fingerprint && copyText(status.portal_cert_fingerprint, 'Certificate fingerprint')}
            ><Copy size={13} /></button
          >
        {/if}
      </dd>
    </dl>
    <p class="hint">The certificate is self-signed. Check the fingerprint when your browser asks you to trust it.</p>
  {:else if settings.config.portal.lan}
    <p class="small muted">The portal is not running.</p>
  {/if}
</section>

{#if running && app.admin}
  <section class="card panel-pad">
    <div class="row">
      <h2 class="h">Sign in a phone or browser</h2>
      <span class="spacer"></span>
      <button type="button" class="btn primary" disabled={creatingLogin} onclick={createLogin}
        >{creatingLogin ? 'Creating…' : login ? 'New code' : 'Show login QR'}</button
      >
    </div>
    <p class="hint">The code works once and expires after 5 minutes. New devices start view-only; allow terminal control under Devices.</p>
    {#if login && activeLoginUrl}
      {@const currentLogin = login}
      {@const currentUrl = activeLoginUrl}
      {#if tsUrl}
        <div class="pills link-toggle" role="group" aria-label="Login link origin">
          <button
            type="button"
            class="pill"
            class:active={linkMode === 'lan'}
            aria-pressed={linkMode === 'lan'}
            onclick={() => (linkMode = 'lan')}>LAN link</button
          >
          <button
            type="button"
            class="pill"
            class:active={linkMode === 'tailscale'}
            aria-pressed={linkMode === 'tailscale'}
            onclick={() => (linkMode = 'tailscale')}>Tailscale link</button
          >
        </div>
      {/if}
      <div class="row wrap qr">
        <QrCode text={currentUrl} label="Portal login QR code" size={200} />
        <div class="small login-info">
          <div class="row url-row">
            <p class="mono url">{currentUrl}</p>
            <button type="button" class="icon-btn sm" aria-label="Copy login link" title="Copy login link" onclick={() => copyText(currentUrl, 'Login link')}
              ><Copy size={14} /></button
            >
          </div>
          <Expiry at={currentLogin.expires_at} />
        </div>
      </div>
    {/if}
  </section>
{/if}

{#if app.admin}
  <section class="card panel-pad">
    <div class="row">
      <h2 class="h">Tailscale & mobile app</h2>
      <span class="spacer"></span>
      <button type="button" class="btn" disabled={loadingTs} onclick={refreshTailscale}>
        {loadingTs ? 'Checking…' : 'Refresh'}
      </button>
    </div>
    <p class="hint">
      Expose the LAN portal over trusted HTTPS on your tailnet so your phone can connect away from home and install blirp to the home screen.
    </p>

    {#if !settings.config.portal.lan}
      <p class="warn-note">Turn on Serve the portal on the local network above first.</p>
    {/if}

    {#if tsError}
      <p class="small muted">Could not check Tailscale status: {tsError}</p>
    {:else if ts}
      <dl class="facts">
        <dt>Tailscale</dt>
        <dd class="small">
          {#if !ts.installed}
            Not installed
          {:else if !ts.running}
            Installed, not running
          {:else}
            Running
          {/if}
        </dd>
        {#if ts.dns_name}
          <dt>MagicDNS</dt>
          <dd class="mono small">{ts.dns_name}</dd>
        {/if}
        {#if tsUrl}
          <dt>Tailscale URL</dt>
          <dd class="copy-dd">
            <a href={tsUrl} target="_blank" rel="noopener noreferrer" class="mono small ts-link">{tsUrl}</a>
            <button type="button" class="icon-btn sm" aria-label="Copy Tailscale URL" title="Copy Tailscale URL" onclick={() => copyText(tsUrl, 'Tailscale URL')}
              ><Copy size={13} /></button
            >
          </dd>
        {/if}
        <dt>Serve command</dt>
        <dd class="copy-dd">
          <code class="mono small cmd">{serveCommand}</code>
          <button type="button" class="icon-btn sm" aria-label="Copy Tailscale serve command" title="Copy command" onclick={() => copyText(serveCommand, 'Tailscale command')}
            ><Copy size={13} /></button
          >
        </dd>
      </dl>
      {#if !ts.installed}
        <p class="hint">Install Tailscale on this machine and your phone, enable HTTPS certificates in your tailnet DNS settings, then run the command above.</p>
      {:else if !ts.running}
        <p class="hint">Start and sign in to Tailscale on this machine, then click Refresh and run the command above.</p>
      {:else if !tsUrl}
        <p class="hint">Enable MagicDNS and HTTPS certificates in the Tailscale admin console, then click Refresh.</p>
      {/if}
    {:else if loadingTs}
      <p class="small muted">Checking Tailscale status…</p>
    {/if}

    <div class="install-help">
      <h3 class="sub-h">Install on your phone</h3>
      <ul class="small steps">
        <li>
          <strong>iPhone / iPad (Safari):</strong> Open your <code>https://*.ts.net</code> Tailscale URL (iOS requires trusted HTTPS via Tailscale; self-signed LAN certificates cannot be added as a home-screen app), sign in with the <strong>Tailscale link</strong> QR code, then tap <strong>Share → Add to Home Screen</strong>.
        </li>
        <li>
          <strong>Android (Chrome):</strong> Open the Tailscale or LAN URL, sign in with the QR code, then tap <strong>⋮ → Install app</strong> (or <strong>Add to Home screen</strong>).
        </li>
      </ul>
    </div>
  </section>
{/if}

<style>
  .h {
    margin: 0 0 4px;
  }
  .sub-h {
    margin: 12px 0 6px;
    font-size: 13px;
    font-weight: 600;
  }
  .port {
    align-items: flex-end;
    margin-top: 12px;
  }
  .port .btn {
    margin-bottom: 12px;
  }
  .port .field {
    width: 160px;
  }
  .facts {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: 6px 16px;
    margin: 4px 0 8px;
  }
  .facts dt {
    color: var(--text-2);
    font-size: 13px;
  }
  .facts dd {
    margin: 0;
  }
  .copy-dd {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }
  .fp,
  .cmd,
  .ts-link {
    overflow-wrap: anywhere;
  }
  .ts-link {
    color: var(--link);
    text-decoration: none;
  }
  .ts-link:hover {
    text-decoration: underline;
  }
  .warn-note {
    margin: 8px 0;
    padding: 8px 10px;
    border-radius: var(--radius);
    background: var(--waiting-bg);
    color: var(--warn);
    font-size: 13px;
  }
  .link-toggle {
    margin-top: 8px;
  }
  .qr {
    align-items: flex-start;
    gap: 20px;
    margin-top: 8px;
  }
  .login-info {
    display: grid;
    gap: 6px;
    min-width: 0;
  }
  .url-row {
    align-items: flex-start;
  }
  .url {
    margin: 0;
    overflow-wrap: anywhere;
    max-width: 360px;
  }
  .install-help {
    border-top: 1px solid var(--border);
    margin-top: 12px;
    padding-top: 4px;
  }
  .steps {
    margin: 0;
    padding-left: 18px;
    display: grid;
    gap: 6px;
    color: var(--text-2);
  }
</style>
