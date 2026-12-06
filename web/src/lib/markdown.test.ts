// @vitest-environment jsdom
import { describe, expect, it } from 'vitest';
import {
  parseFileLinkHref,
  renderMarkdown,
  slugify,
  splitSnippet,
  stripLeakedPromptTags,
} from './markdown';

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
  it('strips leaked prompt tags before rendering markdown', () => {
    const src =
      'Answer ready.\n\nThe following is a <SYSTEM_MESSAGE>hidden prompt</SYSTEM_MESSAGE>\n\n<ADDITIONAL_METADATA>meta</ADDITIONAL_METADATA>';
    const html = renderMarkdown(src);
    expect(html).toContain('Answer ready.');
    expect(html).not.toContain('hidden prompt');
    expect(html).not.toContain('meta');
  });
  it('renders file links with data-file-* attributes and without target="_blank"', () => {
    const html = renderMarkdown('[app](file:///C:/a/b.ts#L10-L20) and [dir](web/src/lib/)');
    expect(html).toContain('class="md-file-link"');
    expect(html).toContain('href="#blirp-file"');
    expect(html).toContain('data-file-path="C:/a/b.ts"');
    expect(html).toContain('data-file-line="10"');
    expect(html).toContain('data-file-end-line="20"');
    expect(html).toContain('title="C:/a/b.ts:10-20 · Click to view/edit"');
    expect(html).toContain('data-file-path="web/src/lib/"');
    expect(html).toContain('title="web/src/lib/ · Click to view/edit"');
    expect(html).not.toContain('target="_blank"');
    expect(html).not.toContain('rel="noopener noreferrer"');
  });
  it('keeps target="_blank" and rel on external links alongside file links', () => {
    const html = renderMarkdown('[file](src/app.ts#L5) and [ext](https://example.com "Docs")');
    const div = document.createElement('div');
    div.innerHTML = html;
    const links = div.querySelectorAll('a');
    expect(links).toHaveLength(2);
    expect(links[0]?.getAttribute('data-file-path')).toBe('src/app.ts');
    expect(links[0]?.getAttribute('data-file-line')).toBe('5');
    expect(links[0]?.getAttribute('data-file-end-line')).toBeNull();
    expect(links[0]?.getAttribute('target')).toBeNull();
    expect(links[1]?.getAttribute('href')).toBe('https://example.com');
    expect(links[1]?.getAttribute('title')).toBe('Docs');
    expect(links[1]?.getAttribute('target')).toBe('_blank');
    expect(links[1]?.getAttribute('rel')).toBe('noopener noreferrer');
  });
  it('renders inline formatting inside file link labels', () => {
    const html = renderMarkdown('[`main.rs`](crates/blirp/src/main.rs:42:5)');
    expect(html).toContain('<code>main.rs</code>');
    expect(html).toContain('data-file-path="crates/blirp/src/main.rs"');
    expect(html).toContain('data-file-line="42"');
  });
  it('strips forged data-file-* attributes from raw HTML links and enforces target/rel', () => {
    const html = renderMarkdown(
      '<a href="https://evil.example" data-file-path="/etc/passwd" data-file-line="1" data-file-end-line="5">click</a>',
    );
    const div = document.createElement('div');
    div.innerHTML = html;
    const link = div.querySelector('a');
    expect(link).not.toBeNull();
    expect(link?.getAttribute('href')).toBe('https://evil.example');
    expect(link?.getAttribute('data-file-path')).toBeNull();
    expect(link?.getAttribute('data-file-line')).toBeNull();
    expect(link?.getAttribute('data-file-end-line')).toBeNull();
    expect(link?.getAttribute('target')).toBe('_blank');
    expect(link?.getAttribute('rel')).toBe('noopener noreferrer');
  });
  it('renders blirp-questions fence as a clean callout instead of raw JSON', () => {
    const html = renderMarkdown(
      '```blirp-questions\n{"questions":[{"question":"Pick one?","options":["A","B"]}]}\n```',
    );
    expect(html).toContain('<div class="md-q-callout">Interactive questions ready below</div>');
    expect(html).not.toContain('Pick one?');
    expect(html).not.toContain('code-block');
  });
});

describe('stripLeakedPromptTags', () => {
  it('strips closed SYSTEM_MESSAGE, ADDITIONAL_METADATA, and USER_REQUEST blocks case-insensitively', () => {
    const src = [
      'Before',
      'The following is a <system_message>secret\nmultiline</SYSTEM_MESSAGE>',
      '<ADDITIONAL_METADATA>{"k":"v"}</additional_metadata>',
      '<USER_REQUEST>wrapped</USER_REQUEST>',
      'USER_REQUEST: alt wrapped</user_request>',
      'After',
    ].join('\n\n');
    expect(stripLeakedPromptTags(src)).toBe('Before\n\nAfter');
  });
  it('strips trailing unclosed SYSTEM_MESSAGE and ADDITIONAL_METADATA tags', () => {
    expect(
      stripLeakedPromptTags('Done.\n\nThe following is a <SYSTEM_MESSAGE>partial streaming...'),
    ).toBe('Done.');
    expect(stripLeakedPromptTags('Done.\n\n<ADDITIONAL_METADATA>trailing...')).toBe('Done.');
  });
  it('preserves tags inside backtick and tilde fenced code blocks', () => {
    const src = [
      'Example:',
      '```xml',
      '<SYSTEM_MESSAGE>keep backtick</SYSTEM_MESSAGE>',
      '<ADDITIONAL_METADATA>keep</ADDITIONAL_METADATA>',
      '```',
      '~~~html',
      '<USER_REQUEST>keep tilde</USER_REQUEST>',
      '~~~',
      '<SYSTEM_MESSAGE>drop outside</SYSTEM_MESSAGE>',
    ].join('\n');
    const result = stripLeakedPromptTags(src);
    expect(result).toContain('<SYSTEM_MESSAGE>keep backtick</SYSTEM_MESSAGE>');
    expect(result).toContain('<ADDITIONAL_METADATA>keep</ADDITIONAL_METADATA>');
    expect(result).toContain('<USER_REQUEST>keep tilde</USER_REQUEST>');
    expect(result).not.toContain('drop outside');
  });
  it('returns empty string when only leaked tags remain and leaves clean text untouched', () => {
    expect(stripLeakedPromptTags('<SYSTEM_MESSAGE>only</SYSTEM_MESSAGE>\n\n')).toBe('');
    expect(stripLeakedPromptTags('Clean text\n\n')).toBe('Clean text\n\n');
  });
});

describe('parseFileLinkHref', () => {
  it('rejects empty strings, NUL bytes, fragments, and non-file URI schemes', () => {
    for (const bad of [
      '',
      '   ',
      'src/a\0b.ts',
      'file:///a%00b.ts',
      '#section',
      '#L10',
      '//example.com/app.ts',
      'http://example.com/a.ts',
      'https://example.com/a.ts',
      'mailto:user@example.com',
      'tel:+15551234',
      'javascript:alert(1)',
      'data:text/plain,hello',
      'vbscript:msgbox(1)',
      'blob:https://example.com/id',
      'about:blank',
      'example.com',
    ]) {
      expect(parseFileLinkHref(bad), `expected null for ${bad}`).toBeNull();
    }
  });
  it('parses file:// URIs with decoding and Windows drive normalization', () => {
    expect(parseFileLinkHref('file:///C:/a/b.ts#L10-L20')).toEqual({
      path: 'C:/a/b.ts',
      line: 10,
      endLine: 20,
    });
    expect(parseFileLinkHref('file:///Users/a/b.ts#L10')).toEqual({
      path: '/Users/a/b.ts',
      line: 10,
      endLine: null,
    });
    expect(parseFileLinkHref('file://localhost/Users/a/my%20file.ts')).toEqual({
      path: '/Users/a/my file.ts',
      line: null,
      endLine: null,
    });
  });
  it('parses Windows, Unix, relative, directory, and bare known-extension paths with line suffixes', () => {
    expect(parseFileLinkHref('C:/a/b.ts#L10-L20')).toEqual({
      path: 'C:/a/b.ts',
      line: 10,
      endLine: 20,
    });
    expect(parseFileLinkHref('C:\\a\\b.ts:10')).toEqual({
      path: 'C:\\a\\b.ts',
      line: 10,
      endLine: null,
    });
    expect(parseFileLinkHref('src/app.ts#L5')).toEqual({
      path: 'src/app.ts',
      line: 5,
      endLine: null,
    });
    expect(parseFileLinkHref('src/app.ts#L10-20')).toEqual({
      path: 'src/app.ts',
      line: 10,
      endLine: 20,
    });
    expect(parseFileLinkHref('src/app.ts#10')).toEqual({
      path: 'src/app.ts',
      line: 10,
      endLine: null,
    });
    expect(parseFileLinkHref('crates/blirp/src/main.rs:42:5')).toEqual({
      path: 'crates/blirp/src/main.rs',
      line: 42,
      endLine: null,
    });
    expect(parseFileLinkHref('crates/blirp/src/main.rs:10-20')).toEqual({
      path: 'crates/blirp/src/main.rs',
      line: 10,
      endLine: 20,
    });
    expect(parseFileLinkHref('docs/ARCHITECTURE.md')).toEqual({
      path: 'docs/ARCHITECTURE.md',
      line: null,
      endLine: null,
    });
    expect(parseFileLinkHref('web/src/lib/')).toEqual({
      path: 'web/src/lib/',
      line: null,
      endLine: null,
    });
    expect(parseFileLinkHref('package.json')).toEqual({
      path: 'package.json',
      line: null,
      endLine: null,
    });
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
