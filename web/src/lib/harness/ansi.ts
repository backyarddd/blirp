/**
 * Lightweight, XSS-safe ANSI SGR parser for streaming shell output.
 * Produces structured text spans (never HTML); callers render `span.text` via text nodes.
 */

export type AnsiNamedColor =
  | 'black'
  | 'red'
  | 'green'
  | 'yellow'
  | 'blue'
  | 'magenta'
  | 'cyan'
  | 'white'
  | 'bright-black'
  | 'bright-red'
  | 'bright-green'
  | 'bright-yellow'
  | 'bright-blue'
  | 'bright-magenta'
  | 'bright-cyan'
  | 'bright-white';

export interface AnsiStyle {
  fg: string | null;
  fgNamed: AnsiNamedColor | null;
  bg: string | null;
  bgNamed: AnsiNamedColor | null;
  bold: boolean;
  dim: boolean;
  italic: boolean;
  underline: boolean;
  strikethrough: boolean;
}

export interface AnsiSpan {
  text: string;
  style: AnsiStyle;
}

const STANDARD_COLORS: readonly AnsiNamedColor[] = [
  'black',
  'red',
  'green',
  'yellow',
  'blue',
  'magenta',
  'cyan',
  'white',
];

const BRIGHT_COLORS: readonly AnsiNamedColor[] = [
  'bright-black',
  'bright-red',
  'bright-green',
  'bright-yellow',
  'bright-blue',
  'bright-magenta',
  'bright-cyan',
  'bright-white',
];

const EMPTY_STYLE: AnsiStyle = {
  fg: null,
  fgNamed: null,
  bg: null,
  bgNamed: null,
  bold: false,
  dim: false,
  italic: false,
  underline: false,
  strikethrough: false,
};

function cloneStyle(s: AnsiStyle): AnsiStyle {
  return { ...s };
}

function sameStyle(a: AnsiStyle, b: AnsiStyle): boolean {
  return (
    a.fg === b.fg &&
    a.fgNamed === b.fgNamed &&
    a.bg === b.bg &&
    a.bgNamed === b.bgNamed &&
    a.bold === b.bold &&
    a.dim === b.dim &&
    a.italic === b.italic &&
    a.underline === b.underline &&
    a.strikethrough === b.strikethrough
  );
}

function clampByte(n: number): number {
  if (!Number.isFinite(n)) return 0;
  return Math.max(0, Math.min(255, Math.trunc(n)));
}

/** Convert an xterm 256-color index (0..255) into a CSS color or named ANSI color. */
function color256(index: number): { named: AnsiNamedColor | null; rgb: string | null } {
  if (!Number.isInteger(index) || index < 0 || index > 255) return { named: null, rgb: null };
  if (index < 8) return { named: STANDARD_COLORS[index] ?? null, rgb: null };
  if (index < 16) return { named: BRIGHT_COLORS[index - 8] ?? null, rgb: null };
  if (index < 232) {
    const n = index - 16;
    const r = Math.floor(n / 36);
    const g = Math.floor((n % 36) / 6);
    const b = n % 6;
    const level = (v: number): number => (v === 0 ? 0 : 55 + v * 40);
    return { named: null, rgb: `rgb(${level(r)}, ${level(g)}, ${level(b)})` };
  }
  const gray = 8 + (index - 232) * 10;
  return { named: null, rgb: `rgb(${gray}, ${gray}, ${gray})` };
}

function applySgr(style: AnsiStyle, paramsRaw: string): AnsiStyle {
  const next = cloneStyle(style);
  const parts = paramsRaw === '' ? [0] : paramsRaw.split(';').map((p) => (p === '' ? 0 : Number.parseInt(p, 10)));
  for (let i = 0; i < parts.length; i++) {
    const code = parts[i];
    if (code === undefined || Number.isNaN(code)) continue;
    if (code === 0) {
      Object.assign(next, EMPTY_STYLE);
    } else if (code === 1) {
      next.bold = true;
    } else if (code === 2) {
      next.dim = true;
    } else if (code === 3) {
      next.italic = true;
    } else if (code === 4) {
      next.underline = true;
    } else if (code === 9) {
      next.strikethrough = true;
    } else if (code === 22) {
      next.bold = false;
      next.dim = false;
    } else if (code === 23) {
      next.italic = false;
    } else if (code === 24) {
      next.underline = false;
    } else if (code === 29) {
      next.strikethrough = false;
    } else if (code >= 30 && code <= 37) {
      next.fgNamed = STANDARD_COLORS[code - 30] ?? null;
      next.fg = null;
    } else if (code === 39) {
      next.fgNamed = null;
      next.fg = null;
    } else if (code >= 90 && code <= 97) {
      next.fgNamed = BRIGHT_COLORS[code - 90] ?? null;
      next.fg = null;
    } else if (code >= 40 && code <= 47) {
      next.bgNamed = STANDARD_COLORS[code - 40] ?? null;
      next.bg = null;
    } else if (code === 49) {
      next.bgNamed = null;
      next.bg = null;
    } else if (code >= 100 && code <= 107) {
      next.bgNamed = BRIGHT_COLORS[code - 100] ?? null;
      next.bg = null;
    } else if (code === 38 || code === 48) {
      const isFg = code === 38;
      const mode = parts[i + 1];
      if (mode === 5 && parts[i + 2] !== undefined) {
        const c = color256(parts[i + 2] ?? -1);
        if (isFg) {
          next.fgNamed = c.named;
          next.fg = c.rgb;
        } else {
          next.bgNamed = c.named;
          next.bg = c.rgb;
        }
        i += 2;
      } else if (mode === 2 && parts[i + 4] !== undefined) {
        const r = clampByte(parts[i + 2] ?? 0);
        const g = clampByte(parts[i + 3] ?? 0);
        const b = clampByte(parts[i + 4] ?? 0);
        const rgb = `rgb(${r}, ${g}, ${b})`;
        if (isFg) {
          next.fgNamed = null;
          next.fg = rgb;
        } else {
          next.bgNamed = null;
          next.bg = rgb;
        }
        i += 4;
      }
    }
  }
  return next;
}

// Matches:
// 1. CSI sequences: ESC [ <params> <intermediate> <final>
// 2. OSC sequences: ESC ] ... (BEL or ESC \)
// 3. Two-byte ESC sequences (charset, save/restore cursor, etc.)
const ESC_RE = /\x1b(?:\[([0-9;?]*)[ -/]*([@-~])|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])/g;

/**
 * Parses a string containing ANSI escape sequences into styled text spans.
 * Non-SGR CSI and OSC sequences are stripped; plain text is preserved verbatim.
 */
export function parseAnsi(input: string): AnsiSpan[] {
  const normalized = input.replace(/\r\n/g, '\n');
  const spans: AnsiSpan[] = [];
  let style: AnsiStyle = cloneStyle(EMPTY_STYLE);
  let lastIndex = 0;

  const pushText = (text: string): void => {
    if (!text) return;
    const prev = spans[spans.length - 1];
    if (prev && sameStyle(prev.style, style)) {
      prev.text += text;
    } else {
      spans.push({ text, style: cloneStyle(style) });
    }
  };

  ESC_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = ESC_RE.exec(normalized)) !== null) {
    if (match.index > lastIndex) {
      pushText(normalized.slice(lastIndex, match.index));
    }
    const csiParams = match[1];
    const csiFinal = match[2];
    if (csiFinal === 'm' && csiParams !== undefined && !csiParams.includes('?')) {
      style = applySgr(style, csiParams);
    }
    lastIndex = ESC_RE.lastIndex;
  }

  if (lastIndex < normalized.length) {
    pushText(normalized.slice(lastIndex));
  }

  return spans;
}

/** Strips all ANSI escape sequences and returns plain text. */
export function stripAnsi(input: string): string {
  return input.replace(/\r\n/g, '\n').replace(ESC_RE, '');
}

/** Formats an AnsiStyle into safe inline style declarations (only RGB colors & text decorations). */
export function ansiInlineStyle(style: AnsiStyle): string {
  const parts: string[] = [];
  if (style.fg) parts.push(`color:${style.fg}`);
  if (style.bg) parts.push(`background-color:${style.bg}`);
  if (style.bold) parts.push('font-weight:600');
  if (style.dim) parts.push('opacity:0.65');
  if (style.italic) parts.push('font-style:italic');
  const decos: string[] = [];
  if (style.underline) decos.push('underline');
  if (style.strikethrough) decos.push('line-through');
  if (decos.length > 0) parts.push(`text-decoration:${decos.join(' ')}`);
  return parts.join(';');
}

/** Returns space-separated CSS class names for named ANSI foreground/background colors. */
export function ansiClasses(style: AnsiStyle): string {
  const cls: string[] = [];
  if (style.fgNamed) cls.push(`ansi-fg-${style.fgNamed}`);
  if (style.bgNamed) cls.push(`ansi-bg-${style.bgNamed}`);
  return cls.join(' ');
}
