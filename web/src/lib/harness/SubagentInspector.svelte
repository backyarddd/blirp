<script lang="ts">
  import ArrowUpRight from '@lucide/svelte/icons/arrow-up-right';
  import Bot from '@lucide/svelte/icons/bot';
  import Clock from '@lucide/svelte/icons/clock';
  import Columns2 from '@lucide/svelte/icons/columns-2';
  import Copy from '@lucide/svelte/icons/copy';
  import ExternalLink from '@lucide/svelte/icons/external-link';
  import type { JsonValue, Session } from '../api/types.gen';
  import Markdown from '../components/Markdown.svelte';
  import Modal from '../components/Modal.svelte';
  import { formatJsonHighlighted } from '../highlight';
  import { copyText } from '../manage';
  import { sessionTitle, statusInfo } from '../status';
  import { formatDurationMs, type StreamItem, type SubagentEntry } from './stream.svelte';

  interface Props {
    subagent: SubagentEntry | null;
    toolItem?: Extract<StreamItem, { kind: 'tool' }> | null;
    childSession?: Session | null;
    onclose: () => void;
    onjump?: (callId: string) => void;
    onopen?: (sessionId: string) => void;
    onsplit?: (sessionId: string) => void;
  }

  let {
    subagent,
    toolItem = null,
    childSession = null,
    onclose,
    onjump,
    onopen,
    onsplit,
  }: Props = $props();

  function asRecord(val: JsonValue | undefined): Record<string, JsonValue> | null {
    if (typeof val === 'object' && val !== null && !Array.isArray(val)) {
      return val as Record<string, JsonValue>;
    }
    return null;
  }

  function firstString(obj: Record<string, JsonValue> | null, keys: readonly string[]): string | null {
    if (!obj) return null;
    for (const k of keys) {
      const v = obj[k];
      if (typeof v === 'string' && v.trim()) return v.trim();
    }
    return null;
  }

  const inputObj = $derived(asRecord(toolItem?.inputPreview));

  const title = $derived(subagent ? `Subagent · ${subagent.role}` : 'Subagent');

  const statusMeta = $derived(subagent ? statusInfo(subagent.status) : null);

  const modelLabel = $derived.by(() => {
    const model =
      firstString(inputObj, ['model', 'Model', 'model_id']) ?? childSession?.model_id ?? null;
    const provider =
      firstString(inputObj, ['provider', 'Provider', 'provider_id']) ??
      childSession?.provider_id ??
      null;
    if (provider && model) return `${provider} · ${model}`;
    return model ?? provider;
  });

  const durationText = $derived.by(() => {
    if (toolItem && toolItem.durationMs !== null) {
      return formatDurationMs(toolItem.durationMs);
    }
    if (childSession && childSession.ended_at !== null && childSession.ended_at >= childSession.started_at) {
      return formatDurationMs(childSession.ended_at - childSession.started_at);
    }
    return null;
  });

  const promptText = $derived.by(() => {
    const extracted = firstString(inputObj, [
      'prompt',
      'Prompt',
      'task',
      'Task',
      'description',
      'Description',
      'instructions',
      'Instructions',
    ]);
    if (extracted) return extracted;
    if (typeof toolItem?.inputPreview === 'string' && toolItem.inputPreview.trim()) {
      return toolItem.inputPreview.trim();
    }
    if (childSession) return childSession.title?.trim() || sessionTitle(childSession);
    return null;
  });

  const rawInputHtml = $derived.by(() => {
    if (!toolItem || toolItem.inputPreview === null || toolItem.inputPreview === undefined) {
      return null;
    }
    return formatJsonHighlighted(toolItem.inputPreview);
  });

  const outputText = $derived.by(() => {
    const out = toolItem?.output?.trim();
    if (out) return out;
    const summary = toolItem?.summary?.trim();
    if (summary) return summary;
    return '';
  });

  const stderrText = $derived(toolItem?.stderr?.trim() ?? '');

  const isWorking = $derived(
    subagent !== null && (subagent.status === 'working' || subagent.status === 'starting'),
  );

  const targetSessionId = $derived(
    childSession?.id ?? (subagent?.kind === 'session' ? subagent.id : null),
  );

  const callId = $derived(subagent?.toolCallId ?? toolItem?.callId ?? null);
</script>

<Modal open={subagent !== null} {title} wide {onclose}>
  {#if subagent}
    <div class="insp">
      <div class="meta-bar">
        {#if statusMeta}
          <span class="chip {statusMeta.tone}">
            <span class="dot" class:pulse={statusMeta.pulse} aria-hidden="true"></span>
            {statusMeta.label}
          </span>
        {/if}
        <span class="pill mono">
          <Bot size={11} aria-hidden="true" />
          {subagent.kind}
        </span>
        {#if modelLabel}
          <span class="pill mono">{modelLabel}</span>
        {/if}
        {#if durationText}
          <span class="pill mono num">
            <Clock size={11} aria-hidden="true" />
            {durationText}
          </span>
        {/if}
      </div>

      <section class="sec">
        <div class="sec-head">
          <span class="sec-hdr">Prompt</span>
          {#if promptText}
            <button
              type="button"
              class="icon-btn sm"
              title="Copy prompt"
              aria-label="Copy prompt"
              onclick={() => void copyText(promptText, 'Prompt')}
            >
              <Copy size={12} aria-hidden="true" />
            </button>
          {/if}
        </div>
        {#if promptText}
          <div class="prompt-box">{promptText}</div>
        {:else}
          <p class="faint small m0">No prompt details recorded.</p>
        {/if}

        {#if rawInputHtml !== null}
          <details class="raw-details">
            <summary class="small muted">Raw tool input JSON</summary>
            <!-- formatJsonHighlighted escapes HTML before applying hljs spans -->
            <pre class="json-pre"><code>{@html rawInputHtml}</code></pre>
          </details>
        {/if}
      </section>

      <section class="sec">
        <div class="sec-head">
          <span class="sec-hdr">Output</span>
          {#if outputText}
            <button
              type="button"
              class="icon-btn sm"
              title="Copy output"
              aria-label="Copy output"
              onclick={() => void copyText(outputText, 'Output')}
            >
              <Copy size={12} aria-hidden="true" />
            </button>
          {/if}
        </div>

        {#if outputText}
          <div class="output-box">
            <Markdown source={outputText} />
          </div>
        {:else if isWorking}
          <p class="muted small m0">Waiting for subagent output…</p>
        {:else if subagent.kind === 'session' && !toolItem}
          <p class="muted small m0">
            This subagent runs as its own session. Open the session or view it in split pane to inspect its full stream.
          </p>
        {:else}
          <p class="faint small m0">No output recorded.</p>
        {/if}

        {#if stderrText}
          <div class="stderr-box">
            <span class="sec-hdr err-hdr">stderr</span>
            <pre class="stderr-pre">{stderrText}</pre>
          </div>
        {/if}
      </section>
    </div>
  {/if}

  {#snippet footer()}
    {#if callId && onjump}
      <button
        type="button"
        class="btn sm"
        onclick={() => {
          onjump(callId);
          onclose();
        }}
      >
        <ArrowUpRight size={13} aria-hidden="true" />Jump to call
      </button>
    {/if}
    {#if targetSessionId && onsplit}
      <button
        type="button"
        class="btn sm"
        onclick={() => {
          onsplit(targetSessionId);
          onclose();
        }}
      >
        <Columns2 size={13} aria-hidden="true" />Open in split
      </button>
    {/if}
    {#if targetSessionId && onopen}
      <button
        type="button"
        class="btn sm primary"
        onclick={() => {
          onopen(targetSessionId);
          onclose();
        }}
      >
        <ExternalLink size={13} aria-hidden="true" />Open session
      </button>
    {/if}
    <button type="button" class="btn sm" onclick={onclose}>Close</button>
  {/snippet}
</Modal>

<style>
  .insp {
    display: grid;
    gap: 14px;
  }
  .meta-bar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
  }
  .chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 22px;
    padding: 0 8px;
    border-radius: 999px;
    font-size: 11.5px;
    font-weight: 600;
    white-space: nowrap;
  }
  .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: currentColor;
  }
  .dot.pulse {
    animation: pulse 1.4s ease-in-out infinite;
  }
  .chip.working {
    color: var(--working);
    background: var(--working-bg);
  }
  .chip.idle {
    color: var(--idle);
    background: var(--idle-bg);
  }
  .chip.waiting {
    color: var(--waiting);
    background: var(--waiting-bg);
  }
  .chip.completed {
    color: var(--completed);
    background: var(--completed-bg);
  }
  .chip.failed {
    color: var(--failed);
    background: var(--failed-bg);
  }
  .chip.detached {
    color: var(--detached);
    background: var(--detached-bg);
  }
  .pill {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 22px;
    padding: 0 8px;
    border-radius: 999px;
    font-size: 11px;
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
  }
  .sec {
    display: grid;
    gap: 6px;
  }
  .sec-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .sec-hdr {
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--text-3);
  }
  .m0 {
    margin: 0;
  }
  .prompt-box {
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    font-size: 13px;
    line-height: 1.5;
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 200px;
    overflow: auto;
  }
  .raw-details {
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    padding: 6px 10px;
  }
  .raw-details summary {
    cursor: pointer;
    user-select: none;
  }
  .json-pre {
    margin: 8px 0 2px;
    padding: 8px 10px;
    border-radius: var(--radius-xs);
    background: var(--panel);
    border: 1px solid var(--border);
    overflow: auto;
    max-height: 220px;
    font-size: 12px;
    line-height: 1.45;
  }
  .output-box {
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--panel-2);
    max-height: 340px;
    overflow: auto;
  }
  .stderr-box {
    display: grid;
    gap: 4px;
    padding: 8px 10px;
    border: 1px solid color-mix(in srgb, var(--failed) 30%, var(--border));
    border-radius: var(--radius-sm);
    background: var(--failed-bg);
  }
  .err-hdr {
    color: var(--failed);
  }
  .stderr-pre {
    margin: 0;
    white-space: pre-wrap;
    word-break: break-word;
    font-size: 12px;
    color: var(--failed);
    max-height: 160px;
    overflow: auto;
  }
</style>
