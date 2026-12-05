import { describe, expect, it } from 'vitest';
import {
  escapeHtml,
  formatJsonHighlighted,
  highlightCode,
  highlightLine,
  highlightLines,
  langFromPath,
  normalizeLang,
} from './highlight';

function countMatches(str: string, re: RegExp): number {
  return (str.match(re) ?? []).length;
}

describe('escapeHtml', () => {
  it('escapes all HTML special characters', () => {
    expect(escapeHtml(`<script>alert("x" & 'y')</script>`)).toBe(
      '&lt;script&gt;alert(&quot;x&quot; &amp; &#39;y&#39;)&lt;/script&gt;',
    );
  });
});

describe('normalizeLang', () => {
  it('resolves aliases and first token', () => {
    expect(normalizeLang('ts')).toBe('typescript');
    expect(normalizeLang('TSX title=App.tsx')).toBe('typescript');
    expect(normalizeLang('rs,no_run')).toBe('rust');
    expect(normalizeLang('py')).toBe('python');
    expect(normalizeLang('sh')).toBe('bash');
    expect(normalizeLang('zsh')).toBe('bash');
    expect(normalizeLang('yml')).toBe('yaml');
    expect(normalizeLang('toml')).toBe('ini');
    expect(normalizeLang('svelte')).toBe('xml');
    expect(normalizeLang('md')).toBe('markdown');
    expect(normalizeLang('cs')).toBe('csharp');
    expect(normalizeLang('rb')).toBe('ruby');
    expect(normalizeLang('kt')).toBe('kotlin');
    expect(normalizeLang('hpp')).toBe('cpp');
    expect(normalizeLang('docker')).toBe('dockerfile');
    expect(normalizeLang('txt')).toBe('plaintext');
    expect(normalizeLang('console')).toBe('shell');
  });

  it('returns null for empty or unknown languages', () => {
    expect(normalizeLang(null)).toBeNull();
    expect(normalizeLang(undefined)).toBeNull();
    expect(normalizeLang('   ')).toBeNull();
    expect(normalizeLang('not-a-language')).toBeNull();
  });
});

describe('langFromPath', () => {
  it('detects languages from basenames and extensions', () => {
    expect(langFromPath('Dockerfile')).toBe('dockerfile');
    expect(langFromPath('deploy/Dockerfile.prod')).toBe('dockerfile');
    expect(langFromPath('Makefile')).toBe('makefile');
    expect(langFromPath('/home/u/.zshrc')).toBe('bash');
    expect(langFromPath('Cargo.lock')).toBe('ini');
    expect(langFromPath('web/src/App.svelte')).toBe('xml');
    expect(langFromPath('crates\\core\\src\\lib.rs')).toBe('rust');
    expect(langFromPath('Cargo.toml')).toBe('ini');
    expect(langFromPath('web/src/main.ts')).toBe('typescript');
    expect(langFromPath('README')).toBeNull();
    expect(langFromPath(null)).toBeNull();
  });
});

describe('highlightCode', () => {
  it('highlights known languages', () => {
    const res = highlightCode('const n: number = 42;', 'ts');
    expect(res.language).toBe('typescript');
    expect(res.html).toContain('hljs-keyword');
    expect(res.html).toContain('hljs-number');
  });

  it('escapes HTML for unknown and plaintext languages', () => {
    const unknown = highlightCode('<script>alert(1)</script>', 'unknown');
    expect(unknown.language).toBeNull();
    expect(unknown.html).toBe('&lt;script&gt;alert(1)&lt;/script&gt;');

    const plain = highlightCode('<b>hi</b>', 'plaintext');
    expect(plain.language).toBe('plaintext');
    expect(plain.html).toBe('&lt;b&gt;hi&lt;/b&gt;');
  });

  it('never emits raw script tags when highlighting HTML/XML or JS', () => {
    const xml = highlightCode('<script>alert(1)</script>', 'html');
    expect(xml.html).not.toContain('<script>');
    expect(xml.html).toContain('&lt;');

    const js = highlightCode('const s = "<img src=x onerror=alert(1)>";', 'js');
    expect(js.html).not.toContain('<img');
  });

  it('falls back to escaped text above size cap', () => {
    const big = `const x = "${'a'.repeat(120_005)}<script>";`;
    const res = highlightCode(big, 'ts');
    expect(res.language).toBe('typescript');
    expect(res.html).not.toContain('hljs-');
    expect(res.html).toContain('&lt;script&gt;');
  });
});

describe('highlightLines', () => {
  it('balances open span tags across multiline tokens', () => {
    const code = '/* first line\nsecond line\nthird line */\nconst x = 1;';
    const lines = highlightLines(code, 'ts');
    expect(lines).toHaveLength(4);
    for (const line of lines) {
      const opens = countMatches(line, /<span\b[^>]*>/g);
      const closes = countMatches(line, /<\/span>/g);
      expect(opens).toBe(closes);
    }
    expect(lines[0]).toContain('hljs-comment');
    expect(lines[1]).toContain('hljs-comment');
    expect(lines[1]).toContain('second line');
    expect(lines[2]).toContain('hljs-comment');
    expect(lines[3]).toContain('hljs-keyword');
  });
});

describe('highlightLine', () => {
  it('returns empty string for empty line and highlights short lines', () => {
    expect(highlightLine('', 'ts')).toBe('');
    const out = highlightLine('fn main() {}', 'rust');
    expect(out).toContain('hljs-keyword');
  });

  it('caps line length and escapes HTML', () => {
    const long = `const a = "${'x'.repeat(5000)}<tag>";`;
    const out = highlightLine(long, 'ts');
    expect(out).not.toContain('hljs-');
    expect(out).toContain('&lt;tag&gt;');
  });
});

describe('formatJsonHighlighted', () => {
  it('pretty-prints and highlights JSON', () => {
    const out = formatJsonHighlighted({ ok: true, count: 3, msg: '<b>hi</b>' });
    expect(out).toContain('hljs-attr');
    expect(out).toContain('hljs-literal');
    expect(out).toContain('hljs-number');
    expect(out).not.toContain('<b>');
  });

  it('handles unserializable values and enforces 64 KiB cap', () => {
    const circ: Record<string, unknown> = {};
    circ.self = circ;
    expect(formatJsonHighlighted(circ).replace(/<[^>]+>/g, '')).toBe('[object Object]');

    const huge = { data: 'a'.repeat(70_000), tag: '<script>' };
    const out = formatJsonHighlighted(huge);
    expect(out).not.toContain('hljs-');
    expect(out).toContain('&lt;script&gt;');
  });

  it('supports extended language aliases and auto-detects unlabeled code blocks', () => {
    expect(normalizeLang('luau')).toBe('lua');
    expect(normalizeLang('pwsh')).toBe('powershell');
    expect(normalizeLang('ps1')).toBe('powershell');
    const auto = highlightCode(
      'export async function loadData(id: string): Promise<number> {\n  const res = await fetch(id);\n  return res.status;\n}',
      null,
      true,
    );
    expect(auto.language).toBeTruthy();
    expect(auto.html).toContain('hljs-keyword');
  });
});
