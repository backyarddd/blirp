import hljs from 'highlight.js/lib/core';
import bash from 'highlight.js/lib/languages/bash';
import c from 'highlight.js/lib/languages/c';
import cpp from 'highlight.js/lib/languages/cpp';
import csharp from 'highlight.js/lib/languages/csharp';
import css from 'highlight.js/lib/languages/css';
import diff from 'highlight.js/lib/languages/diff';
import dockerfile from 'highlight.js/lib/languages/dockerfile';
import go from 'highlight.js/lib/languages/go';
import graphql from 'highlight.js/lib/languages/graphql';
import ini from 'highlight.js/lib/languages/ini';
import java from 'highlight.js/lib/languages/java';
import javascript from 'highlight.js/lib/languages/javascript';
import json from 'highlight.js/lib/languages/json';
import kotlin from 'highlight.js/lib/languages/kotlin';
import markdown from 'highlight.js/lib/languages/markdown';
import php from 'highlight.js/lib/languages/php';
import plaintext from 'highlight.js/lib/languages/plaintext';
import python from 'highlight.js/lib/languages/python';
import ruby from 'highlight.js/lib/languages/ruby';
import rust from 'highlight.js/lib/languages/rust';
import scss from 'highlight.js/lib/languages/scss';
import shell from 'highlight.js/lib/languages/shell';
import sql from 'highlight.js/lib/languages/sql';
import swift from 'highlight.js/lib/languages/swift';
import typescript from 'highlight.js/lib/languages/typescript';
import xml from 'highlight.js/lib/languages/xml';
import yaml from 'highlight.js/lib/languages/yaml';

hljs.registerLanguage('bash', bash);
hljs.registerLanguage('c', c);
hljs.registerLanguage('cpp', cpp);
hljs.registerLanguage('csharp', csharp);
hljs.registerLanguage('css', css);
hljs.registerLanguage('diff', diff);
hljs.registerLanguage('dockerfile', dockerfile);
hljs.registerLanguage('go', go);
hljs.registerLanguage('graphql', graphql);
hljs.registerLanguage('ini', ini);
hljs.registerLanguage('java', java);
hljs.registerLanguage('javascript', javascript);
hljs.registerLanguage('json', json);
hljs.registerLanguage('kotlin', kotlin);
hljs.registerLanguage('markdown', markdown);
hljs.registerLanguage('php', php);
hljs.registerLanguage('plaintext', plaintext);
hljs.registerLanguage('python', python);
hljs.registerLanguage('ruby', ruby);
hljs.registerLanguage('rust', rust);
hljs.registerLanguage('scss', scss);
hljs.registerLanguage('shell', shell);
hljs.registerLanguage('sql', sql);
hljs.registerLanguage('swift', swift);
hljs.registerLanguage('typescript', typescript);
hljs.registerLanguage('xml', xml);
hljs.registerLanguage('yaml', yaml);

const REGISTERED = new Set<string>([
  'bash',
  'c',
  'cpp',
  'csharp',
  'css',
  'diff',
  'dockerfile',
  'go',
  'graphql',
  'ini',
  'java',
  'javascript',
  'json',
  'kotlin',
  'markdown',
  'php',
  'plaintext',
  'python',
  'ruby',
  'rust',
  'scss',
  'shell',
  'sql',
  'swift',
  'typescript',
  'xml',
  'yaml',
]);

const ALIASES: Record<string, string> = {
  ts: 'typescript',
  tsx: 'typescript',
  mts: 'typescript',
  cts: 'typescript',
  js: 'javascript',
  jsx: 'javascript',
  mjs: 'javascript',
  cjs: 'javascript',
  rs: 'rust',
  py: 'python',
  sh: 'bash',
  zsh: 'bash',
  fish: 'bash',
  yml: 'yaml',
  toml: 'ini',
  html: 'xml',
  htm: 'xml',
  svg: 'xml',
  svelte: 'xml',
  vue: 'xml',
  astro: 'xml',
  xhtml: 'xml',
  md: 'markdown',
  mdx: 'markdown',
  cs: 'csharp',
  rb: 'ruby',
  kt: 'kotlin',
  kts: 'kotlin',
  h: 'cpp',
  hpp: 'cpp',
  cc: 'cpp',
  cxx: 'cpp',
  docker: 'dockerfile',
  txt: 'plaintext',
  text: 'plaintext',
  plain: 'plaintext',
  console: 'shell',
};

const EXT_EXTRA: Record<string, string> = {
  gql: 'graphql',
  patch: 'diff',
  cfg: 'ini',
  conf: 'ini',
};

const BASENAME_MAP: Record<string, string> = {
  dockerfile: 'dockerfile',
  makefile: 'bash',
  gnumakefile: 'bash',
  '.bashrc': 'bash',
  '.zshrc': 'bash',
  '.bash_profile': 'bash',
  '.zprofile': 'bash',
  '.profile': 'bash',
  'cargo.lock': 'ini',
};

const MAX_HIGHLIGHT_BYTES = 120_000;
const MAX_LINE_BYTES = 4096;
const MAX_JSON_BYTES = 65_536;

export interface HighlightResult {
  html: string;
  language: string | null;
}

export function escapeHtml(text: string): string {
  return text
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;');
}

export function normalizeLang(raw?: string | null): string | null {
  if (!raw) return null;
  const token = raw.trim().toLowerCase().split(/[\s,]+/)[0] ?? '';
  if (!token) return null;
  const mapped = ALIASES[token] ?? token;
  return REGISTERED.has(mapped) ? mapped : null;
}

export function langFromPath(path?: string | null): string | null {
  if (!path) return null;
  const base = path.split(/[/\\]/).pop() ?? '';
  if (!base) return null;
  const lower = base.toLowerCase();
  const byName = BASENAME_MAP[lower];
  if (byName) return byName;
  if (lower.startsWith('dockerfile.')) return 'dockerfile';
  const dot = lower.lastIndexOf('.');
  if (dot <= 0 || dot === lower.length - 1) return null;
  const ext = lower.slice(dot + 1);
  return EXT_EXTRA[ext] ?? normalizeLang(ext);
}

export function highlightCode(code: string, lang?: string | null): HighlightResult {
  const language = normalizeLang(lang);
  if (code.length > MAX_HIGHLIGHT_BYTES || !language || language === 'plaintext') {
    return { html: escapeHtml(code), language };
  }
  try {
    return {
      html: hljs.highlight(code, { language, ignoreIllegals: true }).value,
      language,
    };
  } catch {
    return { html: escapeHtml(code), language };
  }
}

const SPAN_TAG_RE = /<span\b[^>]*>|<\/span>/g;

export function highlightLines(code: string, lang?: string | null): string[] {
  const { html } = highlightCode(code, lang);
  const rawLines = html.split('\n');
  const openTags: string[] = [];
  const out: string[] = [];

  for (const raw of rawLines) {
    const prefix = openTags.join('');
    SPAN_TAG_RE.lastIndex = 0;
    let match: RegExpExecArray | null;
    while ((match = SPAN_TAG_RE.exec(raw)) !== null) {
      const tag = match[0];
      if (tag === '</span>') {
        openTags.pop();
      } else {
        openTags.push(tag);
      }
    }
    const suffix = openTags.length > 0 ? '</span>'.repeat(openTags.length) : '';
    out.push(prefix + raw + suffix);
  }

  return out;
}

export function highlightLine(line: string, lang?: string | null): string {
  if (!line) return '';
  const language = normalizeLang(lang);
  if (line.length > MAX_LINE_BYTES || !language || language === 'plaintext') {
    return escapeHtml(line);
  }
  try {
    return hljs.highlight(line, { language, ignoreIllegals: true }).value;
  } catch {
    return escapeHtml(line);
  }
}

export function formatJsonHighlighted(value: unknown): string {
  let str: string;
  try {
    const serialized = JSON.stringify(value, null, 2);
    str = serialized === undefined ? String(value) : serialized;
  } catch {
    str = String(value);
  }
  if (str.length > MAX_JSON_BYTES) {
    return escapeHtml(str);
  }
  return highlightCode(str, 'json').html;
}
