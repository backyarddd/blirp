export interface InteractiveQuestionOption {
  label: string;
  description?: string | null;
}

export interface InteractiveQuestion {
  question: string;
  header?: string | null;
  options: InteractiveQuestionOption[];
  multi_select: boolean;
}

export interface QuestionAnswer {
  selected: string[];
  other: string;
}

const MAX_QUESTIONS = 8;
const MAX_CONCISE_LABEL_LEN = 60;

interface FencedBlock {
  lang: string;
  body: string;
}

function scanFences(markdown: string): { blocks: FencedBlock[]; stripped: string } {
  const lines = markdown.split(/\r?\n/);
  const blocks: FencedBlock[] = [];
  const outside: string[] = [];

  let inFence = false;
  let fenceChar = '';
  let fenceLen = 0;
  let currentLang = '';
  let currentBody: string[] = [];

  for (const line of lines) {
    if (!inFence) {
      const openBacktick = /^[ \t]*(`{3,})([^`]*)$/.exec(line);
      const openTilde = openBacktick ? null : /^[ \t]*(~{3,})(.*)$/.exec(line);
      const open = openBacktick ?? openTilde;
      if (open && open[1]) {
        inFence = true;
        fenceChar = open[1][0] ?? '`';
        fenceLen = open[1].length;
        currentLang = (open[2] ?? '').trim().split(/\s+/)[0]?.toLowerCase() ?? '';
        currentBody = [];
        outside.push('');
        continue;
      }
      outside.push(line);
    } else {
      const closeRe =
        fenceChar === '`'
          ? new RegExp(`^[ \\t]*\`{${fenceLen},}[ \\t]*$`)
          : new RegExp(`^[ \\t]*~{${fenceLen},}[ \\t]*$`);
      if (closeRe.test(line)) {
        blocks.push({ lang: currentLang, body: currentBody.join('\n') });
        inFence = false;
        fenceChar = '';
        fenceLen = 0;
        currentLang = '';
        currentBody = [];
      } else {
        currentBody.push(line);
      }
    }
  }

  return { blocks, stripped: outside.join('\n') };
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) return null;
  return value as Record<string, unknown>;
}

function normalizeJsonOption(raw: unknown): InteractiveQuestionOption | null {
  if (typeof raw === 'string') {
    const label = raw.trim();
    return label ? { label, description: null } : null;
  }
  const obj = asRecord(raw);
  if (!obj) return null;
  const label = typeof obj.label === 'string' ? obj.label.trim() : '';
  if (!label) return null;
  const description = typeof obj.description === 'string' && obj.description.trim() ? obj.description.trim() : null;
  return { label, description };
}

function normalizeJsonQuestion(raw: unknown): InteractiveQuestion | null {
  const obj = asRecord(raw);
  if (!obj) return null;
  const question = typeof obj.question === 'string' ? obj.question.trim() : '';
  if (!question) return null;
  if (!Array.isArray(obj.options)) return null;

  const options: InteractiveQuestionOption[] = [];
  for (const item of obj.options) {
    const opt = normalizeJsonOption(item);
    if (opt) options.push(opt);
  }
  if (options.length < 2) return null;

  const header = typeof obj.header === 'string' && obj.header.trim() ? obj.header.trim() : null;
  const multiRaw = obj.multi_select ?? obj.multiSelect ?? obj.is_multi_select;
  const multi_select = multiRaw === true;

  return { question, header, options, multi_select };
}

function extractFromJsonBlocks(blocks: readonly FencedBlock[]): InteractiveQuestion[] {
  const out: InteractiveQuestion[] = [];
  for (const block of blocks) {
    if (block.lang !== 'blirp-questions') continue;
    let parsed: unknown;
    try {
      parsed = JSON.parse(block.body);
    } catch {
      continue;
    }

    let items: unknown[] | null = null;
    if (Array.isArray(parsed)) {
      items = parsed;
    } else {
      const rec = asRecord(parsed);
      if (rec && Array.isArray(rec.questions)) {
        items = rec.questions;
      }
    }
    if (!items) continue;

    for (const item of items) {
      const q = normalizeJsonQuestion(item);
      if (q) {
        out.push(q);
        if (out.length >= MAX_QUESTIONS) return out;
      }
    }
  }
  return out;
}

function stripOuterEmphasis(text: string): string {
  let s = text.trim();
  while (
    (s.startsWith('**') && s.endsWith('**') && s.length > 4) ||
    (s.startsWith('__') && s.endsWith('__') && s.length > 4)
  ) {
    s = s.slice(2, -2).trim();
  }
  if (s.startsWith('`') && s.endsWith('`') && s.length > 2 && !s.slice(1, -1).includes('`')) {
    s = s.slice(1, -1).trim();
  }
  return s;
}

function parseOptionText(raw: string, unclosedEm: string | undefined): InteractiveQuestionOption | null {
  let text = raw.trim();
  if (unclosedEm) {
    const idx = text.indexOf(unclosedEm);
    if (idx !== -1) {
      text = text.slice(0, idx) + text.slice(idx + unclosedEm.length);
    }
  }
  text = text.trim();
  if (!text) return null;

  // Handle bolded label with colon inside emphasis, e.g. `**Fast:** Skips rebuild`.
  const boldColon = /^(?:\*\*|__)([^*_\r\n]+?):(?:\*\*|__)[ \t]+(.+)$/.exec(text);
  if (boldColon && boldColon[1] && boldColon[2]) {
    const label = stripOuterEmphasis(boldColon[1]);
    const description = boldColon[2].trim();
    if (label && label.length <= MAX_CONCISE_LABEL_LEN && description) {
      return { label, description };
    }
  }

  // Handle em-dash / en-dash / spaced-hyphen separator: `Label — Description`.
  const dashSplit = /^(.+?)[ \t]+[—–-][ \t]+(.+)$/.exec(text);
  if (dashSplit && dashSplit[1] && dashSplit[2]) {
    const label = stripOuterEmphasis(dashSplit[1]);
    const description = dashSplit[2].trim();
    if (label && label.length <= MAX_CONCISE_LABEL_LEN && description) {
      return { label, description };
    }
  }

  // Handle colon separator: `Label: Description` (avoiding URL schemes like `https://`).
  const colonSplit = /^(.+?):[ \t]+(.+)$/.exec(text);
  if (colonSplit && colonSplit[1] && colonSplit[2] && !/:\/\//.test(colonSplit[1])) {
    const label = stripOuterEmphasis(colonSplit[1]);
    const description = colonSplit[2].trim();
    if (label && label.length <= MAX_CONCISE_LABEL_LEN && description) {
      return { label, description };
    }
  }

  const clean = stripOuterEmphasis(text);
  return clean ? { label: clean, description: null } : null;
}

const NUMBERED_Q_RE = /^[ \t]*(?:#{1,6}[ \t]+)?(\*\*|__)?(\d+)[.)](\*\*|__)?[ \t]+(.+)$/;
const OPTION_LINE_RE = /^[ \t]*(?:[-*+][ \t]+)?(\*\*|__)?([A-Za-z])([.)])(\*\*|__)?[ \t]+(.+)$/;
const NUMBERED_OPT_RE = /^[ \t]*(?:[-*+][ \t]+)?(\*\*|__)?(\d+)([.)])(\*\*|__)?[ \t]+(.+)$/;
const BULLET_OPT_RE = /^[ \t]*[-*+][ \t]+(?!\[[ xX~-]\][ \t])(.+)$/;
const EXPLICIT_OPTION_PREFIX_RE = /^(?:\*\*|__)?(?:option|choice|approach|path|way)\s+[A-Za-z0-9]+/i;
const STRUCTURED_BULLET_RE = /^(?:\*\*|__)[^*_\r\n]{1,60}(?:\*\*|__)(?:\s*[:—–-]\s+|\s*$)|^(?:\*\*|__)[^*_\r\n]{1,60}:(?:\*\*|__)\s+/;
const MULTI_SELECT_HINT_RE = /(?:select|choose|pick)\s+(?:all|multiple|one or more)|multi[- ]?select/i;
const MAX_OPTIONS_PER_Q = 8;
const MAX_BULLET_OPT_LEN = 220;

function cleanQuestionLine(raw: string, unclosedEm: string | undefined): string {
  let text = raw.trim();
  if (unclosedEm && text.endsWith(unclosedEm)) {
    text = text.slice(0, -unclosedEm.length).trim();
  }
  return stripOuterEmphasis(text);
}

function cleanSingleQuestionLine(line: string): string | null {
  const trimmed = line.trim();
  if (!trimmed) return null;
  if (OPTION_LINE_RE.test(trimmed)) return null;
  const noHeading = trimmed.replace(/^#{1,6}[ \t]+/, '');
  const clean = stripOuterEmphasis(noHeading);
  if (clean.length < 2 || !clean.endsWith('?')) return null;
  return clean;
}

function collectLetteredOptions(
  lines: readonly string[],
  startIdx: number,
): { options: InteractiveQuestionOption[]; endIdx: number } {
  const options: InteractiveQuestionOption[] = [];
  let lastOptionIdx = startIdx - 1;
  let prevCode = -1;
  let sawBlank = false;

  for (let j = startIdx; j < lines.length; j++) {
    const line = lines[j] ?? '';
    if (!line.trim()) {
      // Allow a single blank line before the first option or between options.
      if (sawBlank) break;
      sawBlank = true;
      continue;
    }
    sawBlank = false;

    if (NUMBERED_Q_RE.test(line)) break;

    const match = OPTION_LINE_RE.exec(line);
    if (!match || !match[2] || !match[5]) break;

    const letterCode = match[2].toLowerCase().charCodeAt(0);
    if (options.length === 0) {
      if (letterCode !== 97) break; // First option must be A/a.
    } else if (letterCode <= prevCode) {
      break;
    }

    const openEm = match[1];
    const closeEm = match[4];
    const unclosedEm = openEm && !closeEm ? openEm : undefined;
    const parsed = parseOptionText(match[5], unclosedEm);
    if (!parsed) break;

    options.push(parsed);
    prevCode = letterCode;
    lastOptionIdx = j;
    if (options.length >= MAX_OPTIONS_PER_Q) break;
  }

  return { options, endIdx: lastOptionIdx };
}

function collectNumberedOptions(
  lines: readonly string[],
  startIdx: number,
): { options: InteractiveQuestionOption[]; endIdx: number } {
  const options: InteractiveQuestionOption[] = [];
  let lastOptionIdx = startIdx - 1;
  let expectedNum = 1;
  let sawBlank = false;

  for (let j = startIdx; j < lines.length; j++) {
    const line = lines[j] ?? '';
    if (!line.trim()) {
      if (sawBlank) break;
      sawBlank = true;
      continue;
    }
    sawBlank = false;

    const match = NUMBERED_OPT_RE.exec(line);
    if (!match || !match[2] || !match[5]) break;

    const num = Number.parseInt(match[2], 10);
    if (num !== expectedNum) break;

    // If this numbered line is actually a numbered sub-question with lettered options underneath, abort.
    if (collectLetteredOptions(lines, j + 1).options.length >= 2) {
      return { options: [], endIdx: startIdx - 1 };
    }

    const openEm = match[1];
    const closeEm = match[4];
    const unclosedEm = openEm && !closeEm ? openEm : undefined;
    const parsed = parseOptionText(match[5], unclosedEm);
    if (!parsed) break;

    options.push(parsed);
    expectedNum = num + 1;
    lastOptionIdx = j;
    if (options.length >= MAX_OPTIONS_PER_Q) break;
  }

  return { options, endIdx: lastOptionIdx };
}

function collectBulletedOptions(
  lines: readonly string[],
  startIdx: number,
  questionText: string,
): { options: InteractiveQuestionOption[]; endIdx: number } {
  const rawItems: Array<{ raw: string; parsed: InteractiveQuestionOption; lineIdx: number }> = [];
  let sawBlank = false;

  for (let j = startIdx; j < lines.length; j++) {
    const line = lines[j] ?? '';
    if (!line.trim()) {
      if (sawBlank || rawItems.length > 0) break;
      sawBlank = true;
      continue;
    }
    sawBlank = false;

    // Skip indented nested sub-bullets; they indicate prose documentation rather than flat choices.
    if (/^[ \t]{2,}[-*+][ \t]+/.test(line)) {
      return { options: [], endIdx: startIdx - 1 };
    }

    const match = BULLET_OPT_RE.exec(line);
    if (!match || !match[1]) break;
    const raw = match[1].trim();
    if (!raw || raw.length > MAX_BULLET_OPT_LEN) {
      return { options: [], endIdx: startIdx - 1 };
    }

    const parsed = parseOptionText(raw, undefined);
    if (!parsed) break;

    rawItems.push({ raw, parsed, lineIdx: j });
    if (rawItems.length >= MAX_OPTIONS_PER_Q) break;
  }

  if (rawItems.length < 2) {
    return { options: [], endIdx: startIdx - 1 };
  }

  const explicitCount = rawItems.filter(
    (it) => EXPLICIT_OPTION_PREFIX_RE.test(it.raw) || STRUCTURED_BULLET_RE.test(it.raw),
  ).length;
  const allConcise =
    questionText.length <= 180 &&
    rawItems.length <= 6 &&
    rawItems.every((it) => it.raw.length <= 140);

  if (explicitCount < 2 && !allConcise) {
    return { options: [], endIdx: startIdx - 1 };
  }

  const lastIdx = rawItems[rawItems.length - 1]?.lineIdx ?? startIdx - 1;
  return {
    options: rawItems.map((it) => it.parsed),
    endIdx: lastIdx,
  };
}

function extractFromMarkdown(stripped: string): InteractiveQuestion[] {
  const lines = stripped.split('\n');
  const out: InteractiveQuestion[] = [];

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i] ?? '';
    let questionText: string | null = null;
    let isNumberedQuestion = false;

    const numbered = NUMBERED_Q_RE.exec(line);
    if (numbered && numbered[4]) {
      const openEm = numbered[1];
      const closeEm = numbered[3];
      const unclosedEm = openEm && !closeEm ? openEm : undefined;
      questionText = cleanQuestionLine(numbered[4], unclosedEm);
      isNumberedQuestion = true;
    } else {
      questionText = cleanSingleQuestionLine(line);
    }

    if (!questionText) continue;

    let collected = collectLetteredOptions(lines, i + 1);
    if (collected.options.length < 2 && !isNumberedQuestion) {
      collected = collectNumberedOptions(lines, i + 1);
    }
    if (collected.options.length < 2 && questionText.endsWith('?')) {
      collected = collectBulletedOptions(lines, i + 1, questionText);
    }
    if (collected.options.length < 2) continue;

    out.push({
      question: questionText,
      header: null,
      options: collected.options,
      multi_select: MULTI_SELECT_HINT_RE.test(questionText),
    });
    i = collected.endIdx;
    if (out.length >= MAX_QUESTIONS) break;
  }

  return out;
}

/**
 * Extracts structured multiple-choice questions from an assistant markdown reply.
 * Prefers fenced ```blirp-questions JSON blocks, falling back to numbered/lettered markdown questions.
 */
export function extractAssistantQuestions(markdown: string): InteractiveQuestion[] {
  if (!markdown.trim()) return [];
  const { blocks, stripped } = scanFences(markdown);
  const fromJson = extractFromJsonBlocks(blocks);
  if (fromJson.length > 0) return fromJson;
  return extractFromMarkdown(stripped);
}

function formatSingleAnswer(answer: QuestionAnswer | undefined): string {
  if (!answer) return '';
  const parts: string[] = [];
  for (const item of answer.selected) {
    const trimmed = item.trim();
    if (trimmed) parts.push(trimmed);
  }
  const other = answer.other.trim();
  if (other) parts.push(other);
  return parts.join(', ');
}

/**
 * Formats user answers to interactive questions into a clean reply string.
 */
export function formatQuestionAnswers(
  questions: readonly InteractiveQuestion[],
  answers: readonly QuestionAnswer[],
): string {
  if (questions.length === 0) return '';
  if (questions.length === 1) {
    return formatSingleAnswer(answers[0]);
  }

  const lines: string[] = [];
  for (let i = 0; i < questions.length; i++) {
    const q = questions[i];
    if (!q) continue;
    const value = formatSingleAnswer(answers[i]);
    if (!value) continue;
    const label = q.header?.trim() || q.question.trim();
    lines.push(`${i + 1}. ${label}: ${value}`);
  }
  return lines.join('\n');
}
