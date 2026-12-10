import { describe, expect, it } from 'vitest';
import {
  extractAssistantQuestions,
  extractToolCallQuestions,
  formatQuestionAnswers,
  isAskQuestionToolName,
  type InteractiveQuestion,
} from './questions';

describe('extractAssistantQuestions', () => {
  it('parses fenced blirp-questions JSON object blocks with string and object options', () => {
    const md = [
      'Please clarify:',
      '```blirp-questions',
      JSON.stringify({
        questions: [
          {
            header: 'Database',
            question: 'Which database should we target?',
            options: [
              { label: 'Postgres', description: 'Production relational DB' },
              { label: 'SQLite' },
            ],
            multi_select: false,
          },
          {
            question: 'Which platforms?',
            options: ['macOS', 'Linux', 'Windows'],
            multiSelect: true,
          },
          {
            question: 'Which checks?',
            options: ['Lint', 'Tests'],
            is_multi_select: true,
          },
        ],
      }),
      '```',
    ].join('\n');

    expect(extractAssistantQuestions(md)).toEqual([
      {
        header: 'Database',
        question: 'Which database should we target?',
        options: [
          { label: 'Postgres', description: 'Production relational DB' },
          { label: 'SQLite', description: null },
        ],
        multi_select: false,
      },
      {
        header: null,
        question: 'Which platforms?',
        options: [
          { label: 'macOS', description: null },
          { label: 'Linux', description: null },
          { label: 'Windows', description: null },
        ],
        multi_select: true,
      },
      {
        header: null,
        question: 'Which checks?',
        options: [
          { label: 'Lint', description: null },
          { label: 'Tests', description: null },
        ],
        multi_select: true,
      },
    ]);
  });

  it('accepts top-level JSON array inside blirp-questions block and ignores malformed blocks', () => {
    const valid = '```blirp-questions\n[{"question":"Ship now?","options":["Yes","No"]}]\n```';
    expect(extractAssistantQuestions(valid)).toEqual([
      {
        header: null,
        question: 'Ship now?',
        options: [
          { label: 'Yes', description: null },
          { label: 'No', description: null },
        ],
        multi_select: false,
      },
    ]);

    const invalid = '```blirp-questions\n{not valid json\n```';
    expect(extractAssistantQuestions(invalid)).toEqual([]);
  });

  it('parses numbered markdown questions in multiple formatting styles', () => {
    const md = [
      'A few quick questions:',
      '',
      '1. Which runtime should we use?',
      'A) Node.js — Standard LTS',
      'B) Bun: Fast all-in-one runtime',
      '',
      '**2. How should we style it?**',
      '- **A.** Minimal — Keep existing tokens',
      '- **B.** Bold — Higher contrast',
      '',
      '### 3. Deploy target?',
      '**A)** Vercel',
      '**B)** Fly.io',
      'c) Self-hosted',
    ].join('\n');

    expect(extractAssistantQuestions(md)).toEqual([
      {
        header: null,
        question: 'Which runtime should we use?',
        options: [
          { label: 'Node.js', description: 'Standard LTS' },
          { label: 'Bun', description: 'Fast all-in-one runtime' },
        ],
        multi_select: false,
      },
      {
        header: null,
        question: 'How should we style it?',
        options: [
          { label: 'Minimal', description: 'Keep existing tokens' },
          { label: 'Bold', description: 'Higher contrast' },
        ],
        multi_select: false,
      },
      {
        header: null,
        question: 'Deploy target?',
        options: [
          { label: 'Vercel', description: null },
          { label: 'Fly.io', description: null },
          { label: 'Self-hosted', description: null },
        ],
        multi_select: false,
      },
    ]);
  });

  it('parses a single unnumbered question ending with ? followed by lettered options', () => {
    const md = [
      'Which approach do you prefer?',
      '',
      '- A) Quick fix',
      '- B) Full refactor',
    ].join('\n');

    expect(extractAssistantQuestions(md)).toEqual([
      {
        header: null,
        question: 'Which approach do you prefer?',
        options: [
          { label: 'Quick fix', description: null },
          { label: 'Full refactor', description: null },
        ],
        multi_select: false,
      },
    ]);
  });

  it('strips fenced code blocks before checking markdown questions', () => {
    const md = [
      'Here is an example template:',
      '```md',
      '1. Should this be parsed?',
      'A) Yes',
      'B) No',
      '```',
    ].join('\n');
    expect(extractAssistantQuestions(md)).toEqual([]);
  });

  it('requires at least 2 options per question and caps at 8 questions', () => {
    const singleOption = '1. Only one?\nA) Lone choice';
    expect(extractAssistantQuestions(singleOption)).toEqual([]);

    const tenQuestions = Array.from({ length: 10 }, (_, i) => `${i + 1}. Question ${i + 1}?\nA) Yes\nB) No`).join(
      '\n\n',
    );
    const parsed = extractAssistantQuestions(tenQuestions);
    expect(parsed).toHaveLength(8);
    expect(parsed[0]?.question).toBe('Question 1?');
    expect(parsed[7]?.question).toBe('Question 8?');
  });

  it('keeps long colon sentences whole instead of splitting non-concise labels', () => {
    const md = [
      'What next?',
      'A) This is a deliberately very long option label exceeding sixty characters in total: with trailing detail',
      'B) Short: concise detail',
    ].join('\n');
    const parsed = extractAssistantQuestions(md);
    expect(parsed[0]?.options).toEqual([
      {
        label:
          'This is a deliberately very long option label exceeding sixty characters in total: with trailing detail',
        description: null,
      },
      { label: 'Short', description: 'concise detail' },
    ]);
  });

  it('parses numbered options under an unnumbered question', () => {
    const md = [
      'Which approach should we take?',
      '1. **Fast**: Apply the minimal patch right away',
      '2. **Safe**: Run a full audit first',
    ].join('\n');

    expect(extractAssistantQuestions(md)).toEqual([
      {
        header: null,
        question: 'Which approach should we take?',
        options: [
          { label: 'Fast', description: 'Apply the minimal patch right away' },
          { label: 'Safe', description: 'Run a full audit first' },
        ],
        multi_select: false,
      },
    ]);
  });

  it('parses bulleted options under a question while ignoring markdown task checklists', () => {
    const bulletOptions = [
      '### Want me to apply these or catch the exact flash first?',
      '- **Option 1**: Apply direct node.exe and StudioMCP.exe configs now',
      '- **Option 2**: Run a 2-minute Win32 watcher before touching configs',
    ].join('\n');

    expect(extractAssistantQuestions(bulletOptions)).toEqual([
      {
        header: null,
        question: 'Want me to apply these or catch the exact flash first?',
        options: [
          { label: 'Option 1', description: 'Apply direct node.exe and StudioMCP.exe configs now' },
          { label: 'Option 2', description: 'Run a 2-minute Win32 watcher before touching configs' },
        ],
        multi_select: false,
      },
    ]);

    const checklist = [
      'Ready to track progress?',
      '- [ ] Step one',
      '- [x] Step two',
    ].join('\n');
    expect(extractAssistantQuestions(checklist)).toEqual([]);
  });

  it('parses Promptly-style multi-question markdown with indented - A (recommended): options', () => {
    const md = [
      'Before I draft the plan, four quick questions:',
      '',
      '1. Which deployment target should we prioritize?',
      '   - A (recommended): Vercel Preview — Automatic PR environments',
      '   - B: Fly.io — Dedicated regional containers',
      '   - C: Self-hosted Docker',
      '',
      '2. How strict should validation be?',
      '   - A (recommended): Strict Zod schemas at every boundary',
      '   - B: Light checks on public routes only',
      '   - C: Defer validation for now',
      '',
      '3. Should we include dark mode tokens?',
      '   - A: Yes, wire both themes now',
      '   - B (recommended): Light only — Ship faster first',
      '   - C: Follow system preference later',
      '',
      '4. Do you want migration scripts included?',
      '   - [A] Yes, full SQL migration',
      '   - [B] No, schema notes only',
      '   - [C] Skip database changes',
      '',
      'Answer like 1A 2A 3B 4A or write your own preferences.',
    ].join('\n');

    expect(extractAssistantQuestions(md)).toEqual([
      {
        header: null,
        question: 'Which deployment target should we prioritize?',
        options: [
          { label: 'Vercel Preview (recommended)', description: 'Automatic PR environments' },
          { label: 'Fly.io', description: 'Dedicated regional containers' },
          { label: 'Self-hosted Docker', description: null },
        ],
        multi_select: false,
      },
      {
        header: null,
        question: 'How strict should validation be?',
        options: [
          { label: '(recommended) Strict Zod schemas at every boundary', description: null },
          { label: 'Light checks on public routes only', description: null },
          { label: 'Defer validation for now', description: null },
        ],
        multi_select: false,
      },
      {
        header: null,
        question: 'Should we include dark mode tokens?',
        options: [
          { label: 'Yes, wire both themes now', description: null },
          { label: 'Light only (recommended)', description: 'Ship faster first' },
          { label: 'Follow system preference later', description: null },
        ],
        multi_select: false,
      },
      {
        header: null,
        question: 'Do you want migration scripts included?',
        options: [
          { label: 'Yes, full SQL migration', description: null },
          { label: 'No, schema notes only', description: null },
          { label: 'Skip database changes', description: null },
        ],
        multi_select: false,
      },
    ]);
  });

  it('parses Antigravity bracketed numbered options and rejects markdown link definitions', () => {
    const longQuestion =
      'Given the current monorepo workspace layout, shared TypeScript strict configuration, existing CI caching rules, and our upcoming release timeline next Tuesday, which rollout strategy should we adopt across all client packages?';
    const opt1Body =
      'Incremental canary rollout: ' +
      'enable the new parser behind a workspace flag first, collect telemetry across staging runs for 48 hours, verify zero regressions in existing stream transcripts, and promote to production once error rates stay flat.';
    const opt2Body =
      'Immediate full cutover: ' +
      'replace the legacy markdown scanner directly in the main bundle, run the full vitest and svelte-check suite locally and in CI, and publish the release tag immediately without maintaining dual code paths.';
    const opt3Body =
      'Shadow comparison mode: ' +
      'run both parsers side by side in development builds only, log every discrepancy to the browser console for manual inspection, and hold off on switching the production question popup until next sprint.';

    expect(longQuestion.length).toBeGreaterThan(180);
    expect(opt1Body.length).toBeGreaterThan(220);
    expect(opt2Body.length).toBeGreaterThan(220);

    const md = [
      longQuestion,
      `- [1] (Recommended) ${opt1Body}`,
      `- [2] ${opt2Body}`,
      `- [3] ${opt3Body}`,
    ].join('\n');

    expect(extractAssistantQuestions(md)).toEqual([
      {
        header: null,
        question: longQuestion,
        options: [
          {
            label: 'Incremental canary rollout (Recommended)',
            description:
              'enable the new parser behind a workspace flag first, collect telemetry across staging runs for 48 hours, verify zero regressions in existing stream transcripts, and promote to production once error rates stay flat.',
          },
          {
            label: 'Immediate full cutover',
            description:
              'replace the legacy markdown scanner directly in the main bundle, run the full vitest and svelte-check suite locally and in CI, and publish the release tag immediately without maintaining dual code paths.',
          },
          {
            label: 'Shadow comparison mode',
            description:
              'run both parsers side by side in development builds only, log every discrepancy to the browser console for manual inspection, and hold off on switching the production question popup until next sprint.',
          },
        ],
        multi_select: false,
      },
    ]);

    const linkDefs = [
      'Which reference docs should we cite?',
      '[1]: https://example.com/one',
      '[2]: https://example.org/two',
    ].join('\n');
    expect(extractAssistantQuestions(linkDefs)).toEqual([]);
  });

  it('parses long explicit bulleted options over 220 chars and uniformly indented bullets, while rejecting long unstructured bullets and nested sub-bullets', () => {
    const desc1 =
      'Apply the updated harness configuration directly to both the local desktop settings and workspace MCP manifests, restart the active bridge listeners so the new handlers bind cleanly, and verify incoming tool payloads end-to-end across a full session.';
    const desc2 =
      'Keep the existing configuration files untouched for now, attach a temporary diagnostic trace logger around the active tool dispatcher for two minutes to capture the exact timing of every incoming event, and only patch the manifest afterward once confirmed.';

    expect(`**Option 1**: ${desc1}`.length).toBeGreaterThan(220);
    expect(`**Option 2**: ${desc2}`.length).toBeGreaterThan(220);

    const longExplicit = [
      'How should we proceed?',
      `- **Option 1**: ${desc1}`,
      `- **Option 2**: ${desc2}`,
    ].join('\n');

    expect(extractAssistantQuestions(longExplicit)).toEqual([
      {
        header: null,
        question: 'How should we proceed?',
        options: [
          { label: 'Option 1', description: desc1 },
          { label: 'Option 2', description: desc2 },
        ],
        multi_select: false,
      },
    ]);

    const uniformlyIndented = [
      '1. Which path should we take?',
      '   - **Option 1**: Keep it minimal',
      '   - **Option 2**: Expand coverage',
    ].join('\n');
    expect(extractAssistantQuestions(uniformlyIndented)).toEqual([
      {
        header: null,
        question: 'Which path should we take?',
        options: [
          { label: 'Option 1', description: 'Keep it minimal' },
          { label: 'Option 2', description: 'Expand coverage' },
        ],
        multi_select: false,
      },
    ]);

    const nestedSubBullets = [
      'Which approach works best?',
      '- Choice 1',
      '  - Detail about choice 1',
      '- Choice 2',
    ].join('\n');
    expect(extractAssistantQuestions(nestedSubBullets)).toEqual([]);

    const longUnstructured = [
      'Which note makes sense?',
      `- ${'a'.repeat(230)}`,
      `- ${'b'.repeat(230)}`,
    ].join('\n');
    expect(extractAssistantQuestions(longUnstructured)).toEqual([]);
  });

  it('parses question-numbered 1A:/1B: options, rejects mismatched prefixes, and cleans bold+qualifier labels', () => {
    const matching = [
      '1. Which release cadence?',
      '1A: Weekly cuts — Smaller diffs',
      '1B: Monthly cuts — Batch changelog',
      '',
      '2. Wrong prefix should not match?',
      '1A: Mismatched question number',
      '1B: Still mismatched',
    ].join('\n');

    expect(extractAssistantQuestions(matching)).toEqual([
      {
        header: null,
        question: 'Which release cadence?',
        options: [
          { label: 'Weekly cuts', description: 'Smaller diffs' },
          { label: 'Monthly cuts', description: 'Batch changelog' },
        ],
        multi_select: false,
      },
    ]);

    const boldQualifier = [
      'Ready to publish?',
      '1. **Release `v0.6.1` now** (Recommended): Ship the bugfix immediately',
      '2. **Wait for `v0.7.0`** (Optional): Bundle with upcoming features',
    ].join('\n');

    expect(extractAssistantQuestions(boldQualifier)).toEqual([
      {
        header: null,
        question: 'Ready to publish?',
        options: [
          { label: 'Release `v0.6.1` now (Recommended)', description: 'Ship the bugfix immediately' },
          { label: 'Wait for `v0.7.0` (Optional)', description: 'Bundle with upcoming features' },
        ],
        multi_select: false,
      },
    ]);
  });

  it('ignores rhetorical headings followed by prose and bullets, and plain numbered questions with no options', () => {
    const rhetorical = [
      '### 3. Can we implement Code Mode?',
      '',
      '**Yes, we can implement it with two small changes:**',
      '- item 1',
      '- item 2',
    ].join('\n');
    expect(extractAssistantQuestions(rhetorical)).toEqual([]);

    const plainNumbered = [
      'Open questions for later:',
      '1. Should we support offline sync?',
      '2. What is the retention window?',
      '3. Who owns alerts?',
    ].join('\n');
    expect(extractAssistantQuestions(plainNumbered)).toEqual([]);
  });

  it('allows Q:/bold Q: prefixed questions while still rejecting A-H lettered option lines as questions', () => {
    const plainQ = [
      'Q: Which database should we use?',
      'A) Postgres',
      'B) SQLite',
    ].join('\n');
    expect(extractAssistantQuestions(plainQ)).toEqual([
      {
        header: null,
        question: 'Q: Which database should we use?',
        options: [
          { label: 'Postgres', description: null },
          { label: 'SQLite', description: null },
        ],
        multi_select: false,
      },
    ]);

    const boldQ = [
      '**Q:** Which database should we use?',
      'A) Postgres',
      'B) SQLite',
    ].join('\n');
    expect(extractAssistantQuestions(boldQ)).toEqual([
      {
        header: null,
        question: '**Q:** Which database should we use?',
        options: [
          { label: 'Postgres', description: null },
          { label: 'SQLite', description: null },
        ],
        multi_select: false,
      },
    ]);

    const optionLikeA = [
      'A: Wait what?',
      'A) Yes',
      'B) No',
    ].join('\n');
    expect(extractAssistantQuestions(optionLikeA)).toEqual([]);
  });

  it('rejects sibling bullets ending with ? so following sibling bullets are not parsed as options', () => {
    const siblingBullets = [
      'Before shipping, please double check these settings:',
      '   - `waystones.generatedWaystonePolicy: "no_drop"` is currently enabled. Keep `no_drop`?',
      '   - `bookshelves.fillEmptySlots: true` is active in the preset',
      "   - Confirm you're okay shipping **RC4** with these defaults",
    ].join('\n');
    expect(extractAssistantQuestions(siblingBullets)).toEqual([]);
  });

  it('stops collecting indented bullet options when a subsequent bullet dedents', () => {
    const dedentedTrailing = [
      '1. Which release channel should we target?',
      '   - **Stable**: Proven production build',
      '   - **Canary**: Early preview build',
      '- Also note: rollback takes under two minutes',
    ].join('\n');
    expect(extractAssistantQuestions(dedentedTrailing)).toEqual([
      {
        header: null,
        question: 'Which release channel should we target?',
        options: [
          { label: 'Stable', description: 'Proven production build' },
          { label: 'Canary', description: 'Early preview build' },
        ],
        multi_select: false,
      },
    ]);
  });

  it('parses bold labels containing underscores with qualifiers, colon-inside-bold, and >220-char descriptions', () => {
    const desc1 =
      'Invoke the structured tool handler directly whenever the model emits a pending question payload, keeping the dismissal key pinned to the tool item id so follow-up assistant prose never invalidates the user state or causes duplicate prompts.';
    const desc2 =
      'Enable strict validation across all markdown extraction regexes so paired bold delimiters preserve snake_case identifiers while applying the extended five-hundred-character cap to long structured option descriptions in real transcripts.';

    expect(desc1.length).toBeGreaterThan(220);
    expect(desc2.length).toBeGreaterThan(220);

    const longUnderscoreStructured = [
      'Which handler mode should we enable?',
      `- **ask_question** (Recommended): ${desc1}`,
      `- **use_strict_mode**: ${desc2}`,
    ].join('\n');

    expect(extractAssistantQuestions(longUnderscoreStructured)).toEqual([
      {
        header: null,
        question: 'Which handler mode should we enable?',
        options: [
          { label: 'ask_question (Recommended)', description: desc1 },
          { label: 'use_strict_mode', description: desc2 },
        ],
        multi_select: false,
      },
    ]);

    const boldColonUnderscore = [
      'Which tool should run?',
      '- **ask_question:** Direct tool call',
      '- **read_file:** Inspect source first',
    ].join('\n');

    expect(extractAssistantQuestions(boldColonUnderscore)).toEqual([
      {
        header: null,
        question: 'Which tool should run?',
        options: [
          { label: 'ask_question', description: 'Direct tool call' },
          { label: 'read_file', description: 'Inspect source first' },
        ],
        multi_select: false,
      },
    ]);
  });
});

describe('isAskQuestionToolName and extractToolCallQuestions', () => {
  it('recognizes ask-question tool names and rejects unrelated tools', () => {
    expect(isAskQuestionToolName('ask_question')).toBe(true);
    expect(isAskQuestionToolName('ASK_USER')).toBe(true);
    expect(isAskQuestionToolName('AskUserQuestion')).toBe(true);
    expect(isAskQuestionToolName('mcp:ask_question')).toBe(true);
    expect(isAskQuestionToolName('antigravity:ask_user')).toBe(true);
    expect(isAskQuestionToolName('blirp_ask_question')).toBe(true);
    expect(isAskQuestionToolName('tool_ask_user')).toBe(true);

    expect(isAskQuestionToolName('read_file')).toBe(false);
    expect(isAskQuestionToolName('ask_question_log')).toBe(false);
    expect(isAskQuestionToolName('')).toBe(false);
  });

  it('extracts structured questions from tool call inputs and splits string options', () => {
    const antigravityInput = {
      questions: [
        {
          question: 'Which test suites should run?',
          header: 'Testing',
          options: [
            '**Unit tests** (Recommended): Fast vitest checks',
            'Integration tests — Full harness run',
          ],
          is_multi_select: true,
        },
      ],
    };

    expect(extractToolCallQuestions(antigravityInput)).toEqual([
      {
        question: 'Which test suites should run?',
        header: 'Testing',
        options: [
          { label: 'Unit tests (Recommended)', description: 'Fast vitest checks' },
          { label: 'Integration tests', description: 'Full harness run' },
        ],
        multi_select: true,
      },
    ]);

    const singleQuestionInput = {
      question: 'Proceed with deploy?',
      options: ['Yes: Deploy now', 'No: Cancel'],
    };

    expect(extractToolCallQuestions(singleQuestionInput)).toEqual([
      {
        question: 'Proceed with deploy?',
        header: null,
        options: [
          { label: 'Yes', description: 'Deploy now' },
          { label: 'No', description: 'Cancel' },
        ],
        multi_select: false,
      },
    ]);

    const arrayInput = [
      {
        question: 'Pick a branch?',
        options: [{ label: 'main', description: 'Stable' }, { label: 'dev' }],
      },
    ];
    expect(extractToolCallQuestions(arrayInput)).toEqual([
      {
        question: 'Pick a branch?',
        header: null,
        options: [
          { label: 'main', description: 'Stable' },
          { label: 'dev', description: null },
        ],
        multi_select: false,
      },
    ]);

    expect(extractToolCallQuestions(null)).toEqual([]);
    expect(extractToolCallQuestions({})).toEqual([]);
    expect(extractToolCallQuestions({ questions: [{ question: 'x', options: ['only one'] }] })).toEqual([]);
  });
});

describe('formatQuestionAnswers', () => {
  const single: InteractiveQuestion[] = [
    {
      question: 'Which DB?',
      header: 'Database',
      options: [
        { label: 'Postgres', description: null },
        { label: 'SQLite', description: null },
      ],
      multi_select: false,
    },
  ];

  const multi: InteractiveQuestion[] = [
    ...single,
    {
      question: 'Enable caching?',
      header: null,
      options: [
        { label: 'Yes', description: null },
        { label: 'No', description: null },
      ],
      multi_select: false,
    },
  ];

  it('formats a single-question reply concisely', () => {
    expect(formatQuestionAnswers(single, [{ selected: ['Postgres'], other: '' }])).toBe('Postgres');
    expect(formatQuestionAnswers(single, [{ selected: [], other: 'DuckDB' }])).toBe('DuckDB');
    expect(formatQuestionAnswers(single, [{ selected: ['Postgres', 'SQLite'], other: 'plus Redis' }])).toBe(
      'Postgres, SQLite, plus Redis',
    );
    expect(formatQuestionAnswers([], [])).toBe('');
  });

  it('formats multi-question replies as numbered lines using header or question', () => {
    expect(
      formatQuestionAnswers(multi, [
        { selected: ['Postgres'], other: '' },
        { selected: [], other: 'Redis only' },
      ]),
    ).toBe('1. Database: Postgres\n2. Enable caching?: Redis only');
  });

  it('skips unanswered entries in multi-question replies', () => {
    expect(
      formatQuestionAnswers(multi, [
        { selected: [], other: '' },
        { selected: ['Yes'], other: '' },
      ]),
    ).toBe('2. Enable caching?: Yes');
  });
});
