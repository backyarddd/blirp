import { describe, expect, it } from 'vitest';
import {
  extractAssistantQuestions,
  formatQuestionAnswers,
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
