import { marked, type Tokens } from 'marked';
import DOMPurify from 'dompurify';
import { escapeHtml, highlightCode } from './highlight';

let hooked = false;

function ensureHooks(): void {
  if (hooked) return;
  hooked = true;
  // Links from agent-written markdown open outside the app and never get the opener.
  DOMPurify.addHook('afterSanitizeAttributes', (node) => {
    const isFileLink =
      node.tagName === 'A' &&
      node.getAttribute('href') === '#blirp-file' &&
      node.classList.contains('md-file-link') &&
      node.hasAttribute('data-file-path');
    if (!isFileLink) {
      node.removeAttribute('data-file-path');
      node.removeAttribute('data-file-line');
      node.removeAttribute('data-file-end-line');
      if (node.tagName === 'A' && node.hasAttribute('href')) {
        node.setAttribute('target', '_blank');
        node.setAttribute('rel', 'noopener noreferrer');
      }
    }
  });
}

interface FenceSegment {
  text: string;
  fenced: boolean;
}

function splitFencedSegments(src: string): FenceSegment[] {
  const lines = src.match(/[^\n]*\n|[^\n]+$/g);
  if (!lines) return [];
  const segments: FenceSegment[] = [];
  let buf = '';
  let inFence = false;
  let fenceChar = '';
  let fenceLen = 0;

  const flush = (fenced: boolean): void => {
    if (buf) {
      segments.push({ text: buf, fenced });
      buf = '';
    }
  };

  for (const line of lines) {
    if (!inFence) {
      const openBacktick = /^[ \t]*(`{3,})[^`\r\n]*\r?\n?$/.exec(line);
      const openTilde = openBacktick ? null : /^[ \t]*(~{3,})[^\r\n]*\r?\n?$/.exec(line);
      const open = openBacktick ?? openTilde;
      if (open && open[1]) {
        flush(false);
        inFence = true;
        fenceChar = open[1][0] ?? '`';
        fenceLen = open[1].length;
        buf = line;
        continue;
      }
      buf += line;
    } else {
      buf += line;
      const closeRe =
        fenceChar === '`'
          ? new RegExp(`^[ \\t]*\`{${fenceLen},}[ \\t]*\\r?\\n?$`)
          : new RegExp(`^[ \\t]*~{${fenceLen},}[ \\t]*\\r?\\n?$`);
      if (closeRe.test(line)) {
        flush(true);
        inFence = false;
        fenceChar = '';
        fenceLen = 0;
      }
    }
  }
  flush(inFence);
  return segments;
}

const CLOSED_SYSTEM_RE = /(?:The following is a\s*)?<SYSTEM_MESSAGE>[\s\S]*?<\/SYSTEM_MESSAGE>/gi;
const CLOSED_METADATA_RE = /<ADDITIONAL_METADATA>[\s\S]*?<\/ADDITIONAL_METADATA>/gi;
const CLOSED_USER_REQ_RE = /(?:<USER_REQUEST>|USER_REQUEST:)[\s\S]*?<\/USER_REQUEST>/gi;
const UNCLOSED_SYSTEM_RE = /(?:The following is a\s*)?<SYSTEM_MESSAGE>[\s\S]*$/i;
const UNCLOSED_METADATA_RE = /<ADDITIONAL_METADATA>[\s\S]*$/i;

/**
 * Strips leaked model/harness prompt wrapper tags outside fenced code blocks.
 * Never alters text inside ``` or ~~~ fenced blocks.
 */
export function stripLeakedPromptTags(src: string): string {
  if (!src) return src;
  const segments = splitFencedSegments(src);
  let changed = false;
  const out: string[] = [];

  for (let i = 0; i < segments.length; i++) {
    const seg = segments[i]!;
    if (seg.fenced) {
      out.push(seg.text);
      continue;
    }
    let cleaned = seg.text
      .replace(CLOSED_SYSTEM_RE, '')
      .replace(CLOSED_METADATA_RE, '')
      .replace(CLOSED_USER_REQ_RE, '');

    if (i === segments.length - 1) {
      cleaned = cleaned.replace(UNCLOSED_SYSTEM_RE, '').replace(UNCLOSED_METADATA_RE, '');
    }

    if (cleaned !== seg.text) {
      changed = true;
      cleaned = cleaned.replace(/(?:\r?\n){3,}/g, '\n\n');
    }
    out.push(cleaned);
  }

  if (!changed) return src;
  let result = out.join('');
  result = result.replace(/(?:\r?\n[ \t]*)+$/, '');
  if (!/^[ \t]*\r?\n/.test(src)) {
    result = result.replace(/^(?:[ \t]*\r?\n)+/, '');
  }
  if (!result.trim()) return '';
  return result;
}

export interface ParsedFileLink {
  path: string;
  line: number | null;
  endLine: number | null;
}

const DISALLOWED_SCHEME_RE =
  /^(?:https?|mailto|tel|javascript|data|vbscript|blob|about|ftp|ftps|ws|wss|ssh|irc|news|urn):/i;
const KNOWN_FILE_EXTS = new Set([
  'ts',
  'tsx',
  'mts',
  'cts',
  'js',
  'jsx',
  'mjs',
  'cjs',
  'svelte',
  'vue',
  'astro',
  'rs',
  'py',
  'pyi',
  'go',
  'rb',
  'java',
  'kt',
  'kts',
  'c',
  'cc',
  'cpp',
  'cxx',
  'h',
  'hh',
  'hpp',
  'cs',
  'swift',
  'zig',
  'sh',
  'bash',
  'zsh',
  'fish',
  'ps1',
  'bat',
  'cmd',
  'md',
  'mdx',
  'txt',
  'rst',
  'adoc',
  'json',
  'jsonc',
  'json5',
  'yaml',
  'yml',
  'toml',
  'xml',
  'html',
  'htm',
  'css',
  'scss',
  'sass',
  'less',
  'sql',
  'graphql',
  'gql',
  'proto',
  'prisma',
  'env',
  'ini',
  'cfg',
  'conf',
  'lock',
  'csv',
  'tsv',
  'svg',
  'png',
  'jpg',
  'jpeg',
  'gif',
  'webp',
  'avif',
  'ico',
  'pdf',
  'wasm',
  'tf',
  'hcl',
  'nix',
  'lua',
  'r',
  'php',
  'ex',
  'exs',
  'erl',
  'hs',
  'ml',
  'clj',
  'scala',
  'dart',
  'groovy',
  'gradle',
  'cmake',
  'mk',
  'dockerfile',
  'gitignore',
  'npmrc',
  'editorconfig',
]);
const KNOWN_BASENAMES = new Set([
  'makefile',
  'dockerfile',
  'justfile',
  'procfile',
  'vagrantfile',
  'jenkinsfile',
  'license',
  'readme',
]);

function safeDecodeURIComponent(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

export function parseFileLinkHref(rawHref: string): ParsedFileLink | null {
  const trimmed = rawHref.trim();
  if (!trimmed || trimmed.includes('\0') || trimmed.startsWith('#')) return null;
  if (trimmed.startsWith('//')) return null;

  let isFileUri = false;
  let body = trimmed;

  if (/^file:/i.test(body)) {
    isFileUri = true;
    if (/^file:\/\/localhost(?=\/)/i.test(body)) {
      body = body.slice('file://localhost'.length);
    } else if (/^file:\/\//i.test(body)) {
      body = body.slice('file://'.length);
    } else {
      body = body.slice('file:'.length);
    }
    if (!body) return null;
  } else {
    if (DISALLOWED_SCHEME_RE.test(body)) return null;
    if (/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(body)) return null;
    const schemeLike = /^([a-zA-Z][a-zA-Z0-9+.-]*):(.*)$/.exec(body);
    if (schemeLike) {
      const prefix = schemeLike[1] ?? '';
      const rest = schemeLike[2] ?? '';
      const isWinDrive = prefix.length === 1 && /^[\\/]/.test(rest);
      const isLineSuffix = /^\d+(?:-\d+|:\d+)?$/.test(rest);
      if (!isWinDrive && !isLineSuffix) return null;
    }
  }

  let line: number | null = null;
  let endLine: number | null = null;

  const hashIdx = body.indexOf('#');
  if (hashIdx !== -1) {
    const fragment = body.slice(hashIdx + 1);
    body = body.slice(0, hashIdx);
    const lineMatch = /^L?(\d+)(?:-L?(\d+))?$/i.exec(fragment);
    if (lineMatch && lineMatch[1]) {
      const start = Number.parseInt(lineMatch[1], 10);
      if (start >= 1) {
        line = start;
        if (lineMatch[2]) {
          const end = Number.parseInt(lineMatch[2], 10);
          if (end >= 1) endLine = end;
        }
      }
    }
  }

  body = safeDecodeURIComponent(body);
  if (!body || body.includes('\0') || /[\x00-\x1f]/.test(body)) return null;

  if (isFileUri && /^\/[A-Za-z]:[\\/]/.test(body)) {
    body = body.slice(1);
  }

  if (line === null) {
    const rangeMatch = /^(.+?):(\d+)-(\d+)$/.exec(body);
    if (rangeMatch && rangeMatch[1] && rangeMatch[2] && rangeMatch[3]) {
      const start = Number.parseInt(rangeMatch[2], 10);
      const end = Number.parseInt(rangeMatch[3], 10);
      if (start >= 1 && end >= 1) {
        body = rangeMatch[1];
        line = start;
        endLine = end;
      }
    } else {
      const lineColMatch = /^(.+?):(\d+):(\d+)$/.exec(body);
      if (lineColMatch && lineColMatch[1] && lineColMatch[2]) {
        const start = Number.parseInt(lineColMatch[2], 10);
        if (start >= 1) {
          body = lineColMatch[1];
          line = start;
        }
      } else {
        const singleLineMatch = /^(.+?):(\d+)$/.exec(body);
        if (singleLineMatch && singleLineMatch[1] && singleLineMatch[2]) {
          const start = Number.parseInt(singleLineMatch[2], 10);
          if (start >= 1) {
            body = singleLineMatch[1];
            line = start;
          }
        }
      }
    }
  }

  if (!body || body === '/' || body === '\\') return null;

  if (!isFileUri) {
    const isWinDrive = /^[A-Za-z]:[\\/]/.test(body);
    const hasSlash = body.includes('/') || body.includes('\\');
    const dotIdx = body.lastIndexOf('.');
    const ext = dotIdx >= 0 ? body.slice(dotIdx + 1).toLowerCase() : '';
    const hasKnownExt = ext.length > 0 && KNOWN_FILE_EXTS.has(ext);
    const isKnownName = KNOWN_BASENAMES.has(body.toLowerCase());
    if (!isWinDrive && !hasSlash && !hasKnownExt && !isKnownName) {
      return null;
    }
  }

  return { path: body, line, endLine };
}

const renderer = new marked.Renderer();
renderer.code = ({ text, lang }: Tokens.Code): string => {
  const rawLang = (lang ?? '').trim().split(/\s+/)[0] ?? '';
  if (rawLang.toLowerCase() === 'blirp-questions') {
    return '<div class="md-q-callout">Interactive questions ready below</div>';
  }
  const { html, language } = highlightCode(text, rawLang, !rawLang);
  const label = escapeHtml(rawLang || language || 'text');
  return `<div class="code-block"><div class="code-head"><span class="code-lang mono">${label}</span></div><pre><code class="hljs${language ? ` language-${escapeHtml(language)}` : ''}">${html}</code></pre></div>`;
};
renderer.link = function ({ href, title, tokens }: Tokens.Link): string {
  const label = this.parser.parseInline(tokens);
  const parsed = parseFileLinkHref(href);
  if (parsed) {
    const loc =
      parsed.line !== null
        ? parsed.endLine !== null
          ? `:${parsed.line}-${parsed.endLine}`
          : `:${parsed.line}`
        : '';
    const tooltip = `${parsed.path}${loc} · Click to view/edit`;
    return `<a class="md-file-link" href="#blirp-file" data-file-path="${escapeHtml(parsed.path)}"${parsed.line !== null ? ` data-file-line="${parsed.line}"` : ''}${parsed.endLine !== null ? ` data-file-end-line="${parsed.endLine}"` : ''} title="${escapeHtml(tooltip)}">${label}</a>`;
  }
  return `<a href="${escapeHtml(href)}"${title ? ` title="${escapeHtml(title)}"` : ''}>${label}</a>`;
};

/** Markdown -> sanitized HTML. Safe to pass to {@html}. */
export function renderMarkdown(src: string): string {
  ensureHooks();
  const cleaned = stripLeakedPromptTags(src);
  const html = marked.parse(cleaned, { async: false, gfm: true, breaks: false, renderer });
  return DOMPurify.sanitize(html, {
    USE_PROFILES: { html: true },
    FORBID_TAGS: ['style', 'form', 'input', 'button', 'textarea', 'select'],
    FORBID_ATTR: ['style'],
    ADD_ATTR: ['data-file-path', 'data-file-line', 'data-file-end-line'],
  });
}

export interface SnippetPart {
  text: string;
  match: boolean;
}

/** Splits an FTS snippet whose matches are wrapped in U+0002 ... U+0003. Rendered as text, never HTML. */
export function splitSnippet(snippet: string): SnippetPart[] {
  const parts: SnippetPart[] = [];
  let match = false;
  let buf = '';
  for (const ch of snippet) {
    if (ch === '\u0002' || ch === '\u0003') {
      if (buf) parts.push({ text: buf, match });
      buf = '';
      match = ch === '\u0002';
    } else {
      buf += ch;
    }
  }
  if (buf) parts.push({ text: buf, match });
  return parts;
}

/** URL-safe wiki slug: lowercase ASCII words joined by dashes. */
export function slugify(title: string): string {
  return title
    .normalize('NFKD')
    .replace(/\p{M}/gu, '')
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 80);
}
