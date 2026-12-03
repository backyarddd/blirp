import { describe, expect, it } from 'vitest';
import { ansiClasses, ansiInlineStyle, parseAnsi, stripAnsi } from './ansi';

describe('ansi parser', () => {
  it('returns plain text as a single unstyled span', () => {
    const spans = parseAnsi('hello world');
    expect(spans).toHaveLength(1);
    expect(spans[0]?.text).toBe('hello world');
    expect(spans[0]?.style.fgNamed).toBeNull();
    expect(spans[0]?.style.bold).toBe(false);
  });

  it('parses standard, bright, bold, dim, italic, underline, and reset codes', () => {
    const spans = parseAnsi('\x1b[1;32mPASS\x1b[0m \x1b[2;3;4;91merr\x1b[22;23;24;39m plain');
    expect(spans.map((s) => s.text)).toEqual(['PASS', ' ', 'err', ' plain']);
    expect(spans[0]?.style).toMatchObject({ bold: true, fgNamed: 'green' });
    expect(spans[1]?.style).toMatchObject({ bold: false, fgNamed: null });
    expect(spans[2]?.style).toMatchObject({ dim: true, italic: true, underline: true, fgNamed: 'bright-red' });
    expect(spans[3]?.style).toMatchObject({ dim: false, italic: false, underline: false, fgNamed: null });
    expect(ansiClasses(spans[0]!.style)).toBe('ansi-fg-green');
    expect(ansiInlineStyle(spans[2]!.style)).toContain('font-style:italic');
    expect(ansiInlineStyle(spans[2]!.style)).toContain('text-decoration:underline');
  });

  it('parses 256-color and 24-bit RGB foreground and background codes', () => {
    const spans = parseAnsi('\x1b[38;5;196mred256\x1b[48;2;10;20;30mrgb\x1b[0m');
    expect(spans).toHaveLength(2);
    expect(spans[0]?.style.fg).toBe('rgb(255, 0, 0)');
    expect(spans[1]?.style.fg).toBe('rgb(255, 0, 0)');
    expect(spans[1]?.style.bg).toBe('rgb(10, 20, 30)');
  });

  it('strips non-SGR CSI and OSC sequences without leaking escapes', () => {
    const raw = '\x1b]0;Window Title\x07\x1b[2K\x1b[1G\x1b[36mcompiling\x1b[0m\r\ndone';
    expect(stripAnsi(raw)).toBe('compiling\ndone');
    const spans = parseAnsi(raw);
    expect(spans.map((s) => s.text)).toEqual(['compiling', '\ndone']);
    expect(spans[0]?.style.fgNamed).toBe('cyan');
  });

  it('keeps HTML metacharacters as literal text (XSS-safe)', () => {
    const raw = '\x1b[31m<img src=x onerror=alert(1)>\x1b[0m';
    const spans = parseAnsi(raw);
    expect(spans).toHaveLength(1);
    expect(spans[0]?.text).toBe('<img src=x onerror=alert(1)>');
  });
});
