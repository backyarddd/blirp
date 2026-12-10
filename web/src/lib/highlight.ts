import hljs from 'highlight.js/lib/core';
import bash from 'highlight.js/lib/languages/bash';
import c from 'highlight.js/lib/languages/c';
import cmake from 'highlight.js/lib/languages/cmake';
import cpp from 'highlight.js/lib/languages/cpp';
import csharp from 'highlight.js/lib/languages/csharp';
import css from 'highlight.js/lib/languages/css';
import dart from 'highlight.js/lib/languages/dart';
import diff from 'highlight.js/lib/languages/diff';
import dockerfile from 'highlight.js/lib/languages/dockerfile';
import dos from 'highlight.js/lib/languages/dos';
import elixir from 'highlight.js/lib/languages/elixir';
import go from 'highlight.js/lib/languages/go';
import graphql from 'highlight.js/lib/languages/graphql';
import http from 'highlight.js/lib/languages/http';
import ini from 'highlight.js/lib/languages/ini';
import java from 'highlight.js/lib/languages/java';
import javascript from 'highlight.js/lib/languages/javascript';
import json from 'highlight.js/lib/languages/json';
import kotlin from 'highlight.js/lib/languages/kotlin';
import latex from 'highlight.js/lib/languages/latex';
import lua from 'highlight.js/lib/languages/lua';
import makefile from 'highlight.js/lib/languages/makefile';
import markdown from 'highlight.js/lib/languages/markdown';
import nginx from 'highlight.js/lib/languages/nginx';
import nix from 'highlight.js/lib/languages/nix';
import objectivec from 'highlight.js/lib/languages/objectivec';
import perl from 'highlight.js/lib/languages/perl';
import php from 'highlight.js/lib/languages/php';
import plaintext from 'highlight.js/lib/languages/plaintext';
import powershell from 'highlight.js/lib/languages/powershell';
import protobuf from 'highlight.js/lib/languages/protobuf';
import python from 'highlight.js/lib/languages/python';
import r from 'highlight.js/lib/languages/r';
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
hljs.registerLanguage('cmake', cmake);
hljs.registerLanguage('cpp', cpp);
hljs.registerLanguage('csharp', csharp);
hljs.registerLanguage('css', css);
hljs.registerLanguage('dart', dart);
hljs.registerLanguage('diff', diff);
hljs.registerLanguage('dockerfile', dockerfile);
hljs.registerLanguage('dos', dos);
hljs.registerLanguage('elixir', elixir);
hljs.registerLanguage('go', go);
hljs.registerLanguage('graphql', graphql);
hljs.registerLanguage('http', http);
hljs.registerLanguage('ini', ini);
hljs.registerLanguage('java', java);
hljs.registerLanguage('javascript', javascript);
hljs.registerLanguage('json', json);
hljs.registerLanguage('kotlin', kotlin);
hljs.registerLanguage('latex', latex);
hljs.registerLanguage('lua', lua);
hljs.registerLanguage('makefile', makefile);
hljs.registerLanguage('markdown', markdown);
hljs.registerLanguage('nginx', nginx);
hljs.registerLanguage('nix', nix);
hljs.registerLanguage('objectivec', objectivec);
hljs.registerLanguage('perl', perl);
hljs.registerLanguage('php', php);
hljs.registerLanguage('plaintext', plaintext);
hljs.registerLanguage('powershell', powershell);
hljs.registerLanguage('protobuf', protobuf);
hljs.registerLanguage('python', python);
hljs.registerLanguage('r', r);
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
  'cmake',
  'cpp',
  'csharp',
  'css',
  'dart',
  'diff',
  'dockerfile',
  'dos',
  'elixir',
  'go',
  'graphql',
  'http',
  'ini',
  'java',
  'javascript',
  'json',
  'kotlin',
  'latex',
  'lua',
  'makefile',
  'markdown',
  'nginx',
  'nix',
  'objectivec',
  'perl',
  'php',
  'plaintext',
  'powershell',
  'protobuf',
  'python',
  'r',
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

const AUTO_SUBSET = [
  'typescript',
  'javascript',
  'rust',
  'python',
  'json',
  'bash',
  'go',
  'sql',
  'css',
  'xml',
  'yaml',
  'diff',
  'lua',
  'powershell',
  'c',
  'cpp',
  'java',
];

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
  ps1: 'powershell',
  pwsh: 'powershell',
  psm1: 'powershell',
  bat: 'dos',
  cmd: 'dos',
  luau: 'lua',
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
  objc: 'objectivec',
  mm: 'objectivec',
  proto: 'protobuf',
  ex: 'elixir',
  exs: 'elixir',
  mk: 'makefile',
  tex: 'latex',
  pl: 'perl',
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
  makefile: 'makefile',
  gnumakefile: 'makefile',
  'cmakelists.txt': 'cmake',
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

export function highlightCode(
  code: string,
  lang?: string | null,
  autoDetect = false,
): HighlightResult {
  const language = normalizeLang(lang);
  if (code.length > MAX_HIGHLIGHT_BYTES || language === 'plaintext') {
    return { html: escapeHtml(code), language };
  }
  if (!language) {
    if (autoDetect && !lang?.trim() && code.trim().length >= 16 && code.length <= 32_000) {
      try {
        const auto = hljs.highlightAuto(code, AUTO_SUBSET);
        if (auto.language && auto.relevance >= 5) {
          return { html: auto.value, language: auto.language };
        }
      } catch {
        // Fall through to escaped text.
      }
    }
    return { html: escapeHtml(code), language: null };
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

const MAX_LINE_CACHE = 4000;
const MAX_CACHED_LINE_CHARS = 512;
const lineHighlightCache = new Map<string, string>();

export function highlightLine(line: string, lang?: string | null): string {
  if (!line) return '';
  const language = normalizeLang(lang);
  if (line.length > MAX_LINE_BYTES || !language || language === 'plaintext') {
    return escapeHtml(line);
  }
  const cacheable = line.length <= MAX_CACHED_LINE_CHARS;
  const key = cacheable ? `${language}\0${line}` : '';
  if (cacheable) {
    const cached = lineHighlightCache.get(key);
    if (cached !== undefined) {
      return cached;
    }
  }
  let out: string;
  try {
    out = hljs.highlight(line, { language, ignoreIllegals: true }).value;
  } catch {
    out = escapeHtml(line);
  }
  if (cacheable) {
    if (lineHighlightCache.size >= MAX_LINE_CACHE) {
      // Evict oldest quarter to stay O(1) amortized.
      let drop = MAX_LINE_CACHE >> 2;
      for (const k of lineHighlightCache.keys()) {
        lineHighlightCache.delete(k);
        if (--drop <= 0) break;
      }
    }
    lineHighlightCache.set(key, out);
  }
  return out;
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
