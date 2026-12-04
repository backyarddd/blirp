// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import { renderMarkdown, slugify, splitSnippet } from './markdown';

describe('renderMarkdown', () => {
  it('renders GFM', () => {
    const html = renderMarkdown('# Brief\n\n- [x] done\n\n`code`');
    expect(html).toContain('<h1>Brief</h1>');
    expect(html).toContain('<code>code</code>');
  });
  it('strips scripts, handlers, javascript: urls and inline styles', () => {
    const html = renderMarkdown(
      '<script>alert(1)</script>\n\n<img src=x onerror="alert(1)">\n\n' +
        '[x](javascript:alert(1)) and <a href="javascript:alert(2)">y</a>\n\n<div style="color:red">s</div>',
    );
    expect(html).not.toMatch(/<script|onerror|javascript:|style=/i);
  });
  it('opens links in a new context without opener', () => {
    const html = renderMarkdown('[docs](https://example.com)');
    expect(html).toContain('target="_blank"');
    expect(html).toContain('rel="noopener noreferrer"');
  });
  it('renders highlighted fenced code blocks with a language header', () => {
    const html = renderMarkdown('```ts\nconst answer = 42;\n```');
    expect(html).toContain('class="code-block"');
    expect(html).toContain('class="code-head"');
    expect(html).toContain('<span class="code-lang mono">ts</span>');
    expect(html).toContain('class="hljs language-typescript"');
    expect(html).toContain('hljs-keyword');
    expect(html).toContain('hljs-number');
  });
  it('falls back to text label for unlabeled fences and escapes XSS inside code', () => {
    const html = renderMarkdown('```\n<script>alert(1)</script>\n```');
    expect(html).toContain('<span class="code-lang mono">text</span>');
    expect(html).not.toContain('<script>');
    expect(html).toContain('&lt;script&gt;alert(1)&lt;/script&gt;');
  });
  it('strips raw button elements and never emits buttons before mount', () => {
    const html = renderMarkdown('<button onclick="alert(1)">Click</button>\n\n```js\nconst a = 1;\n```');
    expect(html).not.toMatch(/<button\b/i);
    expect(html).not.toMatch(/onclick/i);
  });
});

describe('splitSnippet', () => {
  it('splits on FTS markers', () => {
    expect(splitSnippet('a \u0002hit\u0003 b')).toEqual([
      { text: 'a ', match: false },
      { text: 'hit', match: true },
      { text: ' b', match: false },
    ]);
  });
  it('keeps HTML as literal text', () => {
    expect(splitSnippet('<b>\u0002x\u0003')).toEqual([
      { text: '<b>', match: false },
      { text: 'x', match: true },
    ]);
  });
});

describe('slugify', () => {
  it('makes URL-safe slugs', () => {
    expect(slugify('  Déploiement & Setup Notes! ')).toBe('deploiement-setup-notes');
    expect(slugify('***')).toBe('');
  });
});
