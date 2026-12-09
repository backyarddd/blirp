<script lang="ts">
  import Check from '@lucide/svelte/icons/check';
  import ChevronLeft from '@lucide/svelte/icons/chevron-left';
  import ChevronRight from '@lucide/svelte/icons/chevron-right';
  import MessageSquare from '@lucide/svelte/icons/message-square';
  import Send from '@lucide/svelte/icons/send';
  import X from '@lucide/svelte/icons/x';
  import { tick, untrack } from 'svelte';
  import {
    formatQuestionAnswers,
    type InteractiveQuestion,
    type QuestionAnswer,
  } from './questions';

  interface Props {
    questions: readonly InteractiveQuestion[];
    resetKey?: string;
    title?: string;
    subtitle?: string | null;
    disabled?: boolean;
    dismissible?: boolean;
    submitLabel?: string;
    onsubmit: (formattedAnswer: string, answers: readonly QuestionAnswer[]) => void;
    ondismiss?: () => void;
  }

  let {
    questions,
    resetKey,
    title,
    subtitle = null,
    disabled = false,
    dismissible = false,
    submitLabel,
    onsubmit,
    ondismiss,
  }: Props = $props();

  function emptyAnswers(count: number): QuestionAnswer[] {
    return Array.from({ length: count }, () => ({ selected: [], other: '' }));
  }

  function isAnswered(ans: QuestionAnswer | undefined): boolean {
    return Boolean(ans && (ans.selected.length > 0 || ans.other.trim().length > 0));
  }

  function optionLetter(index: number): string {
    return index < 26 ? String.fromCharCode(65 + index) : String(index + 1);
  }

  let activeIdx = $state(0);
  let answers = $state<QuestionAnswer[]>(untrack(() => emptyAnswers(questions.length)));
  let customInputEl: HTMLInputElement | undefined = $state();

  const effectiveResetKey = $derived(resetKey ?? JSON.stringify(questions));
  let prevKey: string | null = null;

  $effect(() => {
    const key = effectiveResetKey;
    const len = questions.length;
    if (prevKey === null) {
      prevKey = key;
      if (untrack(() => answers.length) !== len) {
        answers = emptyAnswers(len);
        activeIdx = 0;
      }
      return;
    }
    if (key !== prevKey || untrack(() => answers.length) !== len) {
      prevKey = key;
      answers = emptyAnswers(len);
      activeIdx = 0;
    }
  });

  const total = $derived(questions.length);
  const safeIdx = $derived(total === 0 ? 0 : Math.min(activeIdx, total - 1));
  const activeQuestion = $derived<InteractiveQuestion | null>(questions[safeIdx] ?? null);
  const activeAnswer = $derived<QuestionAnswer>(answers[safeIdx] ?? { selected: [], other: '' });
  const answeredCount = $derived(answers.reduce((acc, a) => acc + (isAnswered(a) ? 1 : 0), 0));
  const allAnswered = $derived(total > 0 && answeredCount === total);
  const canSubmit = $derived(total > 0 && answeredCount > 0);
  const resolvedTitle = $derived(
    title ?? (total > 1 ? 'Questions from agent' : 'Question from agent'),
  );
  const resolvedSubmitLabel = $derived.by(() => {
    const base = submitLabel ?? (total > 1 ? 'Send answers' : 'Send answer');
    return total > 1 ? `${base} (${answeredCount}/${total})` : base;
  });

  $effect(() => {
    if (!disabled && activeQuestion && activeQuestion.options.length === 0 && customInputEl) {
      void tick().then(() => {
        customInputEl?.focus();
      });
    }
  });

  function updateAnswer(idx: number, next: QuestionAnswer): void {
    const copy = answers.length === total ? [...answers] : emptyAnswers(total);
    copy[idx] = next;
    answers = copy;
  }

  function toggleOption(label: string): void {
    if (disabled || !activeQuestion) return;
    const current = activeAnswer;
    if (activeQuestion.multi_select) {
      const exists = current.selected.includes(label);
      const nextSelected = exists
        ? current.selected.filter((item) => item !== label)
        : [...current.selected, label];
      updateAnswer(safeIdx, { selected: nextSelected, other: current.other });
    } else {
      const isSelected = current.selected.length === 1 && current.selected[0] === label;
      updateAnswer(safeIdx, {
        selected: isSelected ? [] : [label],
        other: '',
      });
    }
  }

  function onOtherInput(value: string): void {
    if (disabled || !activeQuestion) return;
    const current = activeAnswer;
    if (activeQuestion.multi_select) {
      updateAnswer(safeIdx, { selected: current.selected, other: value });
    } else {
      updateAnswer(safeIdx, {
        selected: value.length > 0 ? [] : current.selected,
        other: value,
      });
    }
  }

  function findNextUnanswered(fromIdx: number): number {
    for (let i = fromIdx + 1; i < total; i++) {
      if (!isAnswered(answers[i])) return i;
    }
    for (let i = 0; i < fromIdx; i++) {
      if (!isAnswered(answers[i])) return i;
    }
    return -1;
  }

  function handleSubmit(): void {
    if (disabled || !canSubmit) return;
    const snapshot: QuestionAnswer[] = answers.map((a) => ({
      selected: [...a.selected],
      other: a.other,
    }));
    const formatted = formatQuestionAnswers(questions, snapshot);
    if (!formatted.trim()) return;
    onsubmit(formatted, snapshot);
  }

  function onOtherKeydown(e: KeyboardEvent): void {
    if (e.key !== 'Enter') return;
    e.preventDefault();
    if (disabled) return;
    if (total > 1 && safeIdx < total - 1) {
      const nextUnanswered = findNextUnanswered(safeIdx);
      if (nextUnanswered !== -1) {
        activeIdx = nextUnanswered;
        return;
      }
    }
    if (canSubmit) {
      handleSubmit();
    }
  }

  function onCardKeydown(e: KeyboardEvent): void {
    if (disabled) return;
    if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) {
      if (canSubmit) {
        e.preventDefault();
        handleSubmit();
      }
      return;
    }
    const target = e.target as HTMLElement | null;
    if (!target) return;
    const tag = target.tagName;
    if (tag === 'INPUT' || tag === 'TEXTAREA') return;

    if (!e.metaKey && !e.ctrlKey && !e.altKey && activeQuestion && activeQuestion.options.length > 0) {
      if (/^[1-9]$/.test(e.key)) {
        const idx = Number.parseInt(e.key, 10) - 1;
        const opt = activeQuestion.options[idx];
        if (opt) {
          e.preventDefault();
          toggleOption(opt.label);
          return;
        }
      } else if (/^[a-z]$/i.test(e.key) && tag !== 'BUTTON') {
        const idx = e.key.toLowerCase().charCodeAt(0) - 97;
        const opt = activeQuestion.options[idx];
        if (opt) {
          e.preventDefault();
          toggleOption(opt.label);
          return;
        }
      }
    }

    if (e.key !== 'Enter' || tag === 'BUTTON') return;
    if (total > 1 && safeIdx < total - 1) {
      const nextUnanswered = findNextUnanswered(safeIdx);
      if (nextUnanswered !== -1) {
        e.preventDefault();
        activeIdx = nextUnanswered;
        return;
      }
    }
    if (canSubmit) {
      e.preventDefault();
      handleSubmit();
    }
  }
</script>

{#if activeQuestion}
  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <section
    class="question-popup"
    class:is-disabled={disabled}
    aria-label={resolvedTitle}
    onkeydown={onCardKeydown}
  >
    <header class="q-head">
      <MessageSquare size={14} class="q-icon" aria-hidden="true" />
      <strong class="q-title">{resolvedTitle}</strong>
      {#if subtitle}
        <span class="q-sub faint small ellipsis" title={subtitle}>{subtitle}</span>
      {/if}
      <span class="spacer"></span>
      {#if total > 1}
        <span class="q-progress mono num small" aria-live="polite">
          <span>{safeIdx + 1} / {total}</span>
          <span class="q-progress-sep" aria-hidden="true">·</span>
          <span class:q-progress-done={allAnswered}>{answeredCount}/{total} answered</span>
        </span>
      {/if}
      {#if dismissible}
        <button
          type="button"
          class="icon-btn sm q-dismiss"
          aria-label="Dismiss questions"
          title="Dismiss"
          onclick={() => ondismiss?.()}
        >
          <X size={14} aria-hidden="true" />
        </button>
      {/if}
    </header>

    {#if total > 1}
      <div class="q-tabs" role="tablist" aria-label="Questions">
        {#each questions as q, idx (idx)}
          {@const answered = isAnswered(answers[idx])}
          {@const tabLabel = q.header?.trim() || `Q${idx + 1}`}
          <button
            type="button"
            role="tab"
            class="q-tab"
            class:active={idx === safeIdx}
            class:answered
            aria-selected={idx === safeIdx}
            onclick={() => {
              activeIdx = idx;
            }}
          >
            <span class="q-tab-text ellipsis">{idx + 1}. {tabLabel}</span>
            {#if answered}
              <span class="q-tab-check" aria-label="Answered">
                <Check size={11} aria-hidden="true" />
              </span>
            {/if}
          </button>
        {/each}
      </div>
    {/if}

    <div class="q-stage" role="tabpanel">
      <div class="q-prompt-row">
        {#if activeQuestion.header?.trim() && total === 1}
          <span class="q-header-chip mono">{activeQuestion.header.trim()}</span>
        {/if}
        <p class="q-prompt">{activeQuestion.question}</p>
        {#if activeQuestion.multi_select && activeQuestion.options.length > 0}
          <span class="q-mode-hint small faint">Select one or more</span>
        {/if}
      </div>

      {#if activeQuestion.options.length > 0}
        <div
          class="q-options"
          role={activeQuestion.multi_select ? 'group' : 'radiogroup'}
          aria-label={activeQuestion.question}
        >
          {#each activeQuestion.options as opt, optIdx (optIdx)}
            {@const selected = activeAnswer.selected.includes(opt.label)}
            <button
              type="button"
              class="q-opt"
              class:selected
              role={activeQuestion.multi_select ? 'checkbox' : 'radio'}
              aria-checked={selected}
              {disabled}
              onclick={() => toggleOption(opt.label)}
            >
              <span
                class="q-control"
                class:radio={!activeQuestion.multi_select}
                class:checkbox={activeQuestion.multi_select}
                class:checked={selected}
                aria-hidden="true"
              >
                {#if selected}
                  {#if activeQuestion.multi_select}
                    <Check size={11} strokeWidth={2.75} />
                  {:else}
                    <span class="q-radio-dot"></span>
                  {/if}
                {/if}
              </span>
              <span class="q-letter mono" aria-hidden="true">{optionLetter(optIdx)}</span>
              <span class="q-opt-body">
                <span class="q-opt-label">{opt.label}</span>
                {#if opt.description}
                  <span class="q-opt-desc">{opt.description}</span>
                {/if}
              </span>
            </button>
          {/each}
        </div>
      {/if}

      <div class="q-other-row" class:has-value={activeAnswer.other.trim().length > 0}>
        {#if activeQuestion.options.length > 0}
          <span class="q-other-tag small faint">Other</span>
        {/if}
        <input
          bind:this={customInputEl}
          class="input sm q-other-input"
          type="text"
          placeholder={activeQuestion.options.length === 0
            ? 'Type your answer…'
            : activeQuestion.multi_select
              ? 'Add a custom note or other option…'
              : 'Or type a custom answer…'}
          aria-label={activeQuestion.options.length === 0
            ? 'Type your answer'
            : 'Custom answer'}
          {disabled}
          value={activeAnswer.other}
          oninput={(e) => onOtherInput(e.currentTarget.value)}
          onkeydown={onOtherKeydown}
        />
      </div>
    </div>

    <footer class="q-foot">
      {#if total > 1}
        <div class="q-nav">
          <button
            type="button"
            class="btn sm"
            disabled={safeIdx === 0}
            onclick={() => {
              activeIdx = Math.max(0, safeIdx - 1);
            }}
          >
            <ChevronLeft size={13} aria-hidden="true" />Prev
          </button>
          <button
            type="button"
            class="btn sm"
            disabled={safeIdx >= total - 1}
            onclick={() => {
              activeIdx = Math.min(total - 1, safeIdx + 1);
            }}
          >
            Next<ChevronRight size={13} aria-hidden="true" />
          </button>
        </div>
      {/if}
      <span class="spacer"></span>
      <button
        type="button"
        class="btn sm primary q-submit"
        class:ready={allAnswered && !disabled}
        disabled={disabled || !canSubmit}
        onclick={handleSubmit}
      >
        <Send size={12} aria-hidden="true" />{resolvedSubmitLabel}
      </button>
    </footer>
  </section>
{/if}

<style>
  .question-popup {
    display: grid;
    gap: 10px;
    padding: 11px 13px;
    border-radius: var(--radius-md, var(--radius));
    border: 1px solid color-mix(in srgb, var(--focus) 50%, var(--border));
    background: color-mix(in srgb, var(--focus) 5%, var(--panel));
    box-shadow: var(--shadow-md, var(--shadow));
    color: var(--text);
    min-width: 0;
  }

  .question-popup.is-disabled {
    opacity: 0.78;
  }

  .q-head {
    display: flex;
    align-items: center;
    gap: 7px;
    flex-wrap: wrap;
    font-size: 12.5px;
    min-width: 0;
  }

  .q-head :global(.q-icon) {
    color: var(--focus);
    flex: none;
  }

  .q-title {
    font-weight: 600;
    color: var(--text);
    flex: none;
  }

  .q-sub {
    max-width: 320px;
  }

  .q-progress {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
    font-size: 11px;
    white-space: nowrap;
    flex: none;
  }

  .q-progress-sep {
    color: var(--text-3);
  }

  .q-progress-done {
    color: var(--completed);
    font-weight: 600;
  }

  .q-dismiss {
    color: var(--text-3);
  }

  .q-tabs {
    display: flex;
    align-items: center;
    gap: 5px;
    flex-wrap: wrap;
    min-width: 0;
  }

  .q-tab {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    max-width: 190px;
    height: 25px;
    padding: 0 9px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--panel);
    color: var(--text-2);
    font-size: 11.5px;
    font-weight: 500;
    cursor: pointer;
    transition:
      background-color 0.12s ease,
      border-color 0.12s ease,
      color 0.12s ease;
  }

  .q-tab:hover {
    background: var(--panel-2);
    border-color: var(--border-strong);
    color: var(--text);
  }

  .q-tab.answered {
    border-color: color-mix(in srgb, var(--completed) 42%, var(--border));
    background: color-mix(in srgb, var(--completed) 7%, var(--panel));
    color: var(--text);
  }

  .q-tab.active {
    border-color: color-mix(in srgb, var(--focus) 65%, var(--border));
    background: color-mix(in srgb, var(--focus) 14%, var(--panel));
    color: var(--text);
    font-weight: 600;
  }

  .q-tab-text {
    min-width: 0;
  }

  .q-tab-check {
    display: inline-grid;
    place-items: center;
    width: 14px;
    height: 14px;
    border-radius: 999px;
    background: var(--completed-bg);
    color: var(--completed);
    flex: none;
  }

  .q-stage {
    display: grid;
    gap: 8px;
    min-width: 0;
  }

  .q-prompt-row {
    display: flex;
    align-items: baseline;
    gap: 7px;
    flex-wrap: wrap;
  }

  .q-header-chip {
    font-size: 10.5px;
    font-weight: 600;
    padding: 1px 6px;
    border-radius: 999px;
    background: var(--panel-2);
    border: 1px solid var(--border);
    color: var(--text-2);
    flex: none;
  }

  .q-prompt {
    margin: 0;
    font-size: 13px;
    font-weight: 500;
    line-height: 1.45;
    color: var(--text);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .q-mode-hint {
    font-size: 11.5px;
    color: var(--text-3);
  }

  .q-options {
    display: grid;
    gap: 6px;
    min-width: 0;
  }

  .q-opt {
    display: flex;
    align-items: flex-start;
    gap: 9px;
    width: 100%;
    padding: 8px 10px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--panel);
    text-align: left;
    cursor: pointer;
    min-width: 0;
    transition:
      background-color 0.12s ease,
      border-color 0.12s ease,
      box-shadow 0.12s ease;
  }

  .q-opt:hover:not(:disabled) {
    background: var(--panel-2);
    border-color: var(--border-strong);
  }

  .q-opt.selected {
    border-color: color-mix(in srgb, var(--focus) 68%, var(--border));
    background: color-mix(in srgb, var(--focus) 11%, var(--panel));
    box-shadow: 0 0 0 1px color-mix(in srgb, var(--focus) 25%, transparent);
  }

  .q-opt:disabled {
    opacity: 0.55;
    cursor: not-allowed;
  }

  .q-control {
    display: inline-grid;
    place-items: center;
    width: 16px;
    height: 16px;
    margin-top: 2px;
    border: 1.5px solid var(--border-strong);
    background: var(--panel);
    color: var(--on-primary);
    flex: none;
    transition:
      background-color 0.12s ease,
      border-color 0.12s ease;
  }

  .q-control.radio {
    border-radius: 999px;
  }

  .q-control.checkbox {
    border-radius: 4px;
  }

  .q-control.checked {
    border-color: var(--primary);
    background: var(--primary);
    color: var(--on-primary);
  }

  .q-radio-dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: var(--on-primary);
  }

  .q-letter {
    display: inline-grid;
    place-items: center;
    min-width: 20px;
    height: 20px;
    padding: 0 5px;
    border-radius: 4px;
    border: 1px solid var(--border);
    background: var(--panel-2);
    color: var(--text-2);
    font-size: 11px;
    font-weight: 600;
    line-height: 1;
    flex: none;
  }

  .q-opt.selected .q-letter {
    border-color: color-mix(in srgb, var(--focus) 55%, var(--border));
    background: color-mix(in srgb, var(--focus) 18%, var(--panel));
    color: var(--text);
  }

  .q-opt-body {
    display: grid;
    gap: 2px;
    min-width: 0;
    flex: 1;
  }

  .q-opt-label {
    font-size: 13px;
    font-weight: 500;
    line-height: 1.35;
    color: var(--text);
    overflow-wrap: anywhere;
  }

  .q-opt-desc {
    font-size: 12px;
    line-height: 1.4;
    color: var(--text-2);
    overflow-wrap: anywhere;
  }

  .q-other-row {
    display: flex;
    align-items: center;
    gap: 7px;
    min-width: 0;
  }

  .q-other-tag {
    font-size: 11.5px;
    font-weight: 500;
    color: var(--text-3);
    white-space: nowrap;
    flex: none;
  }

  .q-other-row.has-value .q-other-tag {
    color: var(--focus);
    font-weight: 600;
  }

  .q-other-input {
    flex: 1;
    min-width: 0;
    background: var(--panel);
  }

  .q-other-row.has-value .q-other-input {
    border-color: color-mix(in srgb, var(--focus) 65%, var(--border-strong));
  }

  .q-foot {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    padding-top: 2px;
  }

  .q-nav {
    display: inline-flex;
    align-items: center;
    gap: 5px;
  }

  .q-submit.ready {
    box-shadow: 0 0 0 2px color-mix(in srgb, var(--focus) 32%, transparent);
  }

  @media (max-width: 640px) {
    .question-popup {
      padding: 10px;
      gap: 8px;
    }

    .q-tab {
      max-width: 150px;
    }

    .q-opt {
      padding: 7px 8px;
      gap: 7px;
    }
  }
</style>
