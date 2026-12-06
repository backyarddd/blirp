<script module lang="ts">
  import { SvelteSet } from 'svelte/reactivity';

  // Persists across single/split remounts so an ended PTY keeps showing its exit banner
  // until the user explicitly asks for the details view.
  const heldTerminals = new SvelteSet<string>();
</script>

<script lang="ts">
  import { untrack } from 'svelte';
  import type { ProvidersOverview, Session } from '../api/types.gen';
  import { hasTerminal, isHarnessSession, sessionTitle } from '../status';
  import type { UnifiedHeaderProps } from '../harness/HarnessHeader.svelte';
  import HarnessPane from '../harness/HarnessPane.svelte';
  import Terminal from '../terminal/Terminal.svelte';
  import SessionDetail from '../../screens/SessionDetail.svelte';

  let {
    session,
    autofocus = false,
    focused = true,
    inSplit = false,
    sharedOverview,
    unifiedHeader,
  }: {
    session: Session;
    autofocus?: boolean;
    focused?: boolean;
    inSplit?: boolean;
    sharedOverview?: ProvidersOverview | null;
    unifiedHeader?: UnifiedHeaderProps;
  } = $props();

  const harness = $derived(isHarnessSession(session));

  // A terminal that was on screen stays (with its exit banner) after the process ends, until
  // the user asks for the details view. Resuming it remounts the pane (`epoch`) so it attaches
  // to the new process.
  let epoch = $state(0);
  let wasLive = untrack(() => hasTerminal(session));
  $effect(() => {
    const id = session.id;
    const live = hasTerminal(session);
    untrack(() => {
      if (live) {
        if (!wasLive && heldTerminals.has(id)) epoch++;
        heldTerminals.add(id);
      }
    });
    wasLive = live;
  });
  const showTerminal = $derived(!harness && (hasTerminal(session) || heldTerminals.has(session.id)));
</script>

<div class="pane-body">
  {#if harness}
    {#key session.id}
      <HarnessPane {session} {autofocus} {focused} {inSplit} {sharedOverview} {unifiedHeader} />
    {/key}
  {:else if showTerminal}
    {#key `${session.id}:${epoch}`}
      <Terminal
        sessionId={session.id}
        label="Terminal: {sessionTitle(session)}"
        {autofocus}
        ondetails={() => heldTerminals.delete(session.id)}
      />
    {/key}
  {:else}
    <SessionDetail {session} />
  {/if}
</div>

<style>
  .pane-body {
    height: 100%;
    position: relative;
    min-height: 0;
  }
</style>
