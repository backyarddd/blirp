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

function normalizeJsonOption(raw: unknown, splitStringOption = false): InteractiveQuestionOption | null {
  if (typeof raw === 'string') {
    if (splitStringOption) {
      return parseOptionText(raw, undefined);
    }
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

function normalizeJsonQuestion(raw: unknown, splitStringOption = false): InteractiveQuestion | null {
  const obj = asRecord(raw);
  if (!obj) return null;
  const question = typeof obj.question === 'string' ? obj.question.trim() : '';
  if (!question) return null;
  if (!Array.isArray(obj.options)) return null;

  const options: InteractiveQuestionOption[] = [];
  for (const item of obj.options) {
    const opt = normalizeJsonOption(item, splitStringOption);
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

export function isAskQuestionToolName(name: string): boolean {
  const norm = name.trim().toLowerCase();
  return (
    norm === 'ask_question' ||
    norm === 'ask_user' ||
    norm === 'askuserquestion' ||
    norm.endsWith(':ask_question') ||
    norm.endsWith(':ask_user') ||
    norm.endsWith('_ask_question') ||
    norm.endsWith('_ask_user')
  );
}

export function extractToolCallQuestions(input: unknown): InteractiveQuestion[] {
  let items: unknown[] | null = null;
  if (Array.isArray(input)) {
    items = input;
  } else {
    const rec = asRecord(input);
    if (rec) {
      if (Array.isArray(rec.questions)) {
        items = rec.questions;
      } else if (typeof rec.question === 'string') {
        items = [rec];
      }
    }
  }
  if (!items) return [];

  const out: InteractiveQuestion[] = [];
  for (const item of items) {
    const q = normalizeJsonQuestion(item, true);
    if (q) {
      out.push(q);
      if (out.length >= MAX_QUESTIONS) return out;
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
  const boldWithTag =
    /^(?:\*\*([^*\r\n]+?)\*\*|__([^_\r\n]+?)__)([ \t]*\([^)\r\n]{1,32}\))$/.exec(s);
  if (boldWithTag && (boldWithTag[1] || boldWithTag[2]) && boldWithTag[3]) {
    s = `${(boldWithTag[1] ?? boldWithTag[2] ?? '').trim()}${boldWithTag[3]}`;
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
  const boldColon = /^(?:\*\*([^*\r\n]+?):\*\*|__([^_\r\n]+?):__)[ \t]+(.+)$/.exec(text);
  if (boldColon && (boldColon[1] || boldColon[2]) && boldColon[3]) {
    const label = stripOuterEmphasis(boldColon[1] ?? boldColon[2] ?? '');
    const description = boldColon[3].trim();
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
const LETTER_BRACKET_OPT_RE = /^(\*\*|__)?\[(?:(\d+))?([A-Za-z])\](\*\*|__)?(?:[ \t]*\(([^)\r\n]{1,32})\))?(\*\*|__)?([.)])?(\*\*|__)?[ \t]+(.+)$/;
const LETTER_DELIM_OPT_RE = /^(\*\*|__)?(?:(\d+))?([A-Za-z])(\*\*|__)?(?:[ \t]*\(([^)\r\n]{1,32})\))?(\*\*|__)?([.):])(\*\*|__)?[ \t]+(.+)$/;
const LETTER_DASH_OPT_RE = /^(\*\*|__)?(?:(\d+))?([A-Za-z])(\*\*|__)?(?:[ \t]*\(([^)\r\n]{1,32})\))?(\*\*|__)?[ \t]+[—–-][ \t]+(.+)$/;
const NUM_BRACKET_OPT_RE = /^(\*\*|__)?\[(\d+)\](\*\*|__)?(?:[ \t]*\(([^)\r\n]{1,32})\))?(\*\*|__)?[ \t]+(.+)$/;
const NUM_DELIM_OPT_RE = /^(\*\*|__)?(\d+)(\*\*|__)?(?:[ \t]*\(([^)\r\n]{1,32})\))?(\*\*|__)?([.):])(\*\*|__)?[ \t]+(.+)$/;
const BULLET_OPT_RE = /^[ \t]*[-*+][ \t]+(?!\[[ xX~-]\][ \t])(.+)$/;
const EXPLICIT_OPTION_PREFIX_RE = /^(?:\*\*|__)?(?:option|choice|approach|path|way)\s+[A-Za-z0-9]+/i;
const STRUCTURED_BULLET_RE =
  /^(?:\*\*[^*\r\n]{1,60}\*\*|__[^_\r\n]{1,60}__)(?:[ \t]*\([^)\r\n]{1,32}\))?(?:\s*[:—–-]\s+|\s*$)|^(?:\*\*[^*\r\n]{1,60}:\*\*|__[^_\r\n]{1,60}:__)\s+/;
const MULTI_SELECT_HINT_RE = /(?:select|choose|pick)\s+(?:all|multiple|one or more)|multi[- ]?select/i;
const MAX_OPTIONS_PER_Q = 8;
const MAX_BULLET_OPT_LEN = 220;
const MAX_EXPLICIT_BULLET_OPT_LEN = 500;

interface MatchedLetteredOption {
  letterCode: number;
  qualifier: string | undefined;
  text: string;
  unclosedEm: string | undefined;
}

interface MatchedNumberedOption {
  num: number;
  qualifier: string | undefined;
  text: string;
  unclosedEm: string | undefined;
}

function applyQualifier(
  opt: InteractiveQuestionOption,
  qualifier: string | undefined,
): InteractiveQuestionOption {
  const q = qualifier?.trim();
  if (!q) return opt;
  if (opt.description) {
    return { label: `${opt.label} (${q})`, description: opt.description };
  }
  return { label: `(${q}) ${opt.label}`, description: null };
}

function matchLetteredOptionLine(line: string, questionNumber: number | null): MatchedLetteredOption | null {
  const body = line.replace(/^[ \t]*(?:[-*+][ \t]+)?/, '');
  let openEm: string | undefined;
  let numPrefix: string | undefined;
  let letter: string | undefined;
  let qualifier: string | undefined;
  let closeEm: string | undefined;
  let text: string | undefined;

  const bracket = LETTER_BRACKET_OPT_RE.exec(body);
  if (bracket && bracket[3] && bracket[9]) {
    openEm = bracket[1];
    numPrefix = bracket[2];
    letter = bracket[3];
    qualifier = bracket[5];
    closeEm = bracket[4] || bracket[6] || bracket[8];
    text = bracket[9];
  } else {
    const delim = LETTER_DELIM_OPT_RE.exec(body);
    if (delim && delim[3] && delim[9]) {
      openEm = delim[1];
      numPrefix = delim[2];
      letter = delim[3];
      qualifier = delim[5];
      closeEm = delim[4] || delim[6] || delim[8];
      text = delim[9];
    } else {
      const dash = LETTER_DASH_OPT_RE.exec(body);
      if (dash && dash[3] && dash[7]) {
        openEm = dash[1];
        numPrefix = dash[2];
        letter = dash[3];
        qualifier = dash[5];
        closeEm = dash[4] || dash[6];
        text = dash[7];
      }
    }
  }

  if (!letter || !text) return null;
  if (numPrefix !== undefined) {
    if (questionNumber === null || Number.parseInt(numPrefix, 10) !== questionNumber) {
      return null;
    }
  }
  const unclosedEm = openEm && !closeEm ? openEm : undefined;
  return {
    letterCode: letter.toLowerCase().charCodeAt(0),
    qualifier,
    text,
    unclosedEm,
  };
}

function matchNumberedOptionLine(line: string): MatchedNumberedOption | null {
  const body = line.replace(/^[ \t]*(?:[-*+][ \t]+)?/, '');
  let openEm: string | undefined;
  let numStr: string | undefined;
  let qualifier: string | undefined;
  let closeEm: string | undefined;
  let text: string | undefined;

  const bracket = NUM_BRACKET_OPT_RE.exec(body);
  if (bracket && bracket[2] && bracket[6]) {
    openEm = bracket[1];
    numStr = bracket[2];
    qualifier = bracket[4];
    closeEm = bracket[3] || bracket[5];
    text = bracket[6];
  } else {
    const delim = NUM_DELIM_OPT_RE.exec(body);
    if (delim && delim[2] && delim[8]) {
      openEm = delim[1];
      numStr = delim[2];
      qualifier = delim[4];
      closeEm = delim[3] || delim[5] || delim[7];
      text = delim[8];
    }
  }

  if (!numStr || !text) return null;
  const unclosedEm = openEm && !closeEm ? openEm : undefined;
  return {
    num: Number.parseInt(numStr, 10),
    qualifier,
    text,
    unclosedEm,
  };
}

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
  if (BULLET_OPT_RE.test(trimmed)) return null;
  const letterOpt = matchLetteredOptionLine(trimmed, null);
  if (letterOpt && letterOpt.letterCode >= 97 && letterOpt.letterCode < 97 + MAX_OPTIONS_PER_Q) {
    return null;
  }
  if (matchNumberedOptionLine(trimmed)) return null;
  const noHeading = trimmed.replace(/^#{1,6}[ \t]+/, '');
  const clean = stripOuterEmphasis(noHeading);
  if (clean.length < 2 || !clean.endsWith('?')) return null;
  return clean;
}

function collectLetteredOptions(
  lines: readonly string[],
  startIdx: number,
  questionNumber: number | null = null,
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

    const matched = matchLetteredOptionLine(line, questionNumber);
    if (!matched) break;

    const { letterCode } = matched;
    if (options.length === 0) {
      if (letterCode !== 97) break; // First option must be A/a.
    } else if (letterCode <= prevCode) {
      break;
    }

    const parsed = parseOptionText(matched.text, matched.unclosedEm);
    if (!parsed) break;

    options.push(applyQualifier(parsed, matched.qualifier));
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

    const matched = matchNumberedOptionLine(line);
    if (!matched) break;

    if (matched.num !== expectedNum) break;

    // If this numbered line is actually a numbered sub-question with lettered options underneath, abort.
    if (collectLetteredOptions(lines, j + 1, matched.num).options.length >= 2) {
      return { options: [], endIdx: startIdx - 1 };
    }

    const parsed = parseOptionText(matched.text, matched.unclosedEm);
    if (!parsed) break;

    options.push(applyQualifier(parsed, matched.qualifier));
    expectedNum = matched.num + 1;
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
  let baseIndent: number | null = null;

  for (let j = startIdx; j < lines.length; j++) {
    const line = lines[j] ?? '';
    if (!line.trim()) {
      if (sawBlank || rawItems.length > 0) break;
      sawBlank = true;
      continue;
    }
    sawBlank = false;

    const match = BULLET_OPT_RE.exec(line);
    if (!match || !match[1]) break;

    const indent = (line.match(/^[ \t]*/)?.[0] ?? '').replace(/\t/g, '  ').length;
    if (baseIndent !== null) {
      if (indent > baseIndent + 1) {
        return { options: [], endIdx: startIdx - 1 };
      }
      if (indent < baseIndent - 1) {
        break;
      }
    } else {
      baseIndent = indent;
    }

    const raw = match[1].trim();
    const isExplicit = EXPLICIT_OPTION_PREFIX_RE.test(raw) || STRUCTURED_BULLET_RE.test(raw);
    const maxLen = isExplicit ? MAX_EXPLICIT_BULLET_OPT_LEN : MAX_BULLET_OPT_LEN;
    if (!raw || raw.length > maxLen) {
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
    let questionNumber: number | null = null;

    const numbered = NUMBERED_Q_RE.exec(line);
    if (numbered && numbered[2] && numbered[4]) {
      const openEm = numbered[1];
      const closeEm = numbered[3];
      const unclosedEm = openEm && !closeEm ? openEm : undefined;
      questionText = cleanQuestionLine(numbered[4], unclosedEm);
      isNumberedQuestion = true;
      questionNumber = Number.parseInt(numbered[2], 10);
    } else {
      questionText = cleanSingleQuestionLine(line);
    }

    if (!questionText) continue;

    let collected = collectLetteredOptions(lines, i + 1, questionNumber);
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
