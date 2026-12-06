import { describe, expect, it } from 'vitest';
import {
  baseName,
  deleteInlineImageTokenAtCaret,
  extractMediaPaths,
  formatFileSize,
  hasInlineImageToken,
  insertInlineToken,
  mediaKindFromMime,
  mediaKindFromPath,
  parseInlineImageTokens,
  removeAndRenumberImageToken,
  removeInlineImageToken,
  renumberImageTokensAbove,
} from './media';

describe('harness media helpers', () => {
  it('classifies images, videos, audio, and pdfs by extension and mime', () => {
    expect(mediaKindFromPath('shot.png')).toBe('image');
    expect(mediaKindFromPath('/tmp/demo.mp4?v=1')).toBe('video');
    expect(mediaKindFromPath('clip.webm')).toBe('video');
    expect(mediaKindFromPath('voice.mp3')).toBe('audio');
    expect(mediaKindFromPath('doc.pdf')).toBe('pdf');
    expect(mediaKindFromPath('src/main.rs')).toBe('file');
    expect(mediaKindFromMime('image/webp')).toBe('image');
    expect(mediaKindFromMime('video/quicktime')).toBe('video');
    expect(mediaKindFromMime('application/octet-stream', 'photo.jpg')).toBe('image');
  });

  it('extracts local media paths from markdown images, links, and inline code', () => {
    const md = [
      'Saved chart at ![Architecture](diagrams/arch.png) and demo `out/recording.mp4`.',
      'Also see [Preview](file:///C:/Users/david/shot.webp) and https://example.com/remote.png.',
      'Duplicate `diagrams/arch.png` and non-media `src/app.ts` are ignored.',
    ].join('\n');
    const found = extractMediaPaths(md);
    expect(found).toEqual([
      { path: 'diagrams/arch.png', alt: 'Architecture', kind: 'image' },
      { path: 'C:/Users/david/shot.webp', alt: 'Preview', kind: 'image' },
      { path: 'out/recording.mp4', alt: 'recording.mp4', kind: 'video' },
    ]);
  });

  it('formats filenames and byte sizes', () => {
    expect(baseName('C:\\Users\\demo\\clip.mp4')).toBe('clip.mp4');
    expect(formatFileSize(512)).toBe('512 B');
    expect(formatFileSize(2048)).toBe('2.0 KB');
    expect(formatFileSize(3 * 1024 * 1024)).toBe('3.0 MB');
  });

  it('parses inline [Image #N] tokens and resolves them against image attachments', () => {
    const attachments = ['notes.txt', 'uploads/first.png', 'uploads/second.webp'];
    expect(parseInlineImageTokens('', attachments)).toEqual([]);
    expect(parseInlineImageTokens('plain text only', attachments)).toEqual([
      { kind: 'text', text: 'plain text only' },
    ]);
    expect(
      parseInlineImageTokens('Compare [Image #1] with [Image #2] and [Image #3].', attachments),
    ).toEqual([
      { kind: 'text', text: 'Compare ' },
      { kind: 'image_ref', index: 1, label: '[Image #1]', path: 'uploads/first.png' },
      { kind: 'text', text: ' with ' },
      { kind: 'image_ref', index: 2, label: '[Image #2]', path: 'uploads/second.webp' },
      { kind: 'text', text: ' and ' },
      { kind: 'image_ref', index: 3, label: '[Image #3]', path: null },
      { kind: 'text', text: '.' },
    ]);
    expect(parseInlineImageTokens('[Image #4]', ['uploads/only.png'])).toEqual([
      { kind: 'image_ref', index: 4, label: '[Image #4]', path: null },
    ]);
    // Out-of-range [Image #2] with 1 image + 1 PDF must never fall back to the PDF or duplicate image 1.
    expect(
      parseInlineImageTokens('[Image #1] and [Image #2]', ['uploads/only.png', 'docs/spec.pdf']),
    ).toEqual([
      { kind: 'image_ref', index: 1, label: '[Image #1]', path: 'uploads/only.png' },
      { kind: 'text', text: ' and ' },
      { kind: 'image_ref', index: 2, label: '[Image #2]', path: null },
    ]);
    expect(
      parseInlineImageTokens('[Image #1] and [Image #2]', ['docs/spec.pdf', 'uploads/only.png']),
    ).toEqual([
      { kind: 'image_ref', index: 1, label: '[Image #1]', path: 'uploads/only.png' },
      { kind: 'text', text: ' and ' },
      { kind: 'image_ref', index: 2, label: '[Image #2]', path: null },
    ]);
  });

  it('inserts inline tokens at clamped caret positions with clean spacing', () => {
    expect(insertInlineToken('', 0, '[Image #1]')).toEqual({
      text: '[Image #1] ',
      caret: 11,
    });
    expect(insertInlineToken('Look at', 7, '[Image #1]')).toEqual({
      text: 'Look at [Image #1] ',
      caret: 19,
    });
    expect(insertInlineToken('Look at this', 7, '[Image #1]')).toEqual({
      text: 'Look at [Image #1] this',
      caret: 18,
    });
    expect(insertInlineToken('Look at this', 8, '[Image #1]')).toEqual({
      text: 'Look at [Image #1] this',
      caret: 19,
    });
    expect(insertInlineToken('end', 999, '[Image #2]')).toEqual({
      text: 'end [Image #2] ',
      caret: 15,
    });
    expect(insertInlineToken('start', -5, '[Image #1]')).toEqual({
      text: '[Image #1] start',
      caret: 11,
    });
  });

  it('removes a specific [Image #N] token while keeping other tokens and newlines intact', () => {
    expect(removeInlineImageToken('[Image #1] ', 1)).toBe('');
    expect(removeInlineImageToken('Look at [Image #1] ', 1)).toBe('Look at');
    expect(removeInlineImageToken('[Image #1] hello', 1)).toBe('hello');
    expect(removeInlineImageToken('Compare [Image #1] and [Image #2] ', 1)).toBe(
      'Compare and [Image #2] ',
    );
    expect(removeInlineImageToken('Compare [Image #1] [Image #2]', 1)).toBe('Compare [Image #2]');
    expect(removeInlineImageToken('Compare [Image #1] [Image #2]', 2)).toBe('Compare [Image #1]');
    expect(removeInlineImageToken('Line 1\n[Image #1] \nLine 2', 1)).toBe('Line 1\n\nLine 2');
    expect(removeInlineImageToken('Check [Image #10] and [Image #1]', 1)).toBe('Check [Image #10] and');
  });

  it('removes a deleted [Image #N] token and renumbers higher image tokens sequentially', () => {
    expect(
      removeAndRenumberImageToken('Compare [Image #1] and [Image #2] with [Image #3]', 1),
    ).toBe('Compare and [Image #1] with [Image #2]');
    expect(
      removeAndRenumberImageToken('Compare [Image #1] and [Image #2] with [Image #3]', 2),
    ).toBe('Compare [Image #1] and with [Image #2]');
    expect(
      removeAndRenumberImageToken('Compare [Image #1] and [Image #2] with [Image #3]', 3),
    ).toBe('Compare [Image #1] and [Image #2] with');
  });

  it('atomically deletes inline [Image #N] tokens at the caret on Backspace and Delete', () => {
    // Backspace immediately after [Image #1]
    expect(deleteInlineImageTokenAtCaret('Check [Image #1]', 16, 16, 'backward')).toEqual({
      text: 'Check ',
      caret: 6,
      removedIndex: 1,
    });
    // Backspace immediately after auto-inserted trailing space
    expect(deleteInlineImageTokenAtCaret('[Image #1] ', 11, 11, 'backward')).toEqual({
      text: '',
      caret: 0,
      removedIndex: 1,
    });
    // Backspace right after "Look at [Image #1] "
    expect(deleteInlineImageTokenAtCaret('Look at [Image #1] ', 19, 19, 'backward')).toEqual({
      text: 'Look at ',
      caret: 8,
      removedIndex: 1,
    });
    // Backspace after TWO spaces returns null so native backspace removes only the extra space
    expect(deleteInlineImageTokenAtCaret('[Image #1]  ', 12, 12, 'backward')).toBeNull();
    // Backspace inside [Image #1]
    expect(deleteInlineImageTokenAtCaret('a [Image #1] b', 6, 6, 'backward')).toEqual({
      text: 'a b',
      caret: 2,
      removedIndex: 1,
    });
    // Backspace immediately after [Image #1] at line start consumes its trailing space
    expect(deleteInlineImageTokenAtCaret('[Image #1] hello', 10, 10, 'backward')).toEqual({
      text: 'hello',
      caret: 0,
      removedIndex: 1,
    });
    expect(deleteInlineImageTokenAtCaret('line1\n[Image #1] hello', 16, 16, 'backward')).toEqual({
      text: 'line1\nhello',
      caret: 6,
      removedIndex: 1,
    });
    // Forward Delete immediately before [Image #1]
    expect(deleteInlineImageTokenAtCaret('[Image #1] hello', 0, 0, 'forward')).toEqual({
      text: 'hello',
      caret: 0,
      removedIndex: 1,
    });
    // Forward Delete between words
    expect(deleteInlineImageTokenAtCaret('a [Image #1] b', 2, 2, 'forward')).toEqual({
      text: 'a b',
      caret: 2,
      removedIndex: 1,
    });
    // Non-collapsed selection returns null
    expect(deleteInlineImageTokenAtCaret('[Image #1] ', 5, 11, 'backward')).toBeNull();
    // Plain text returns null
    expect(deleteInlineImageTokenAtCaret('plain text', 10, 10, 'backward')).toBeNull();
    // Preserves surrounding newlines
    expect(deleteInlineImageTokenAtCaret('line1\n[Image #1]\nline2', 16, 16, 'backward')).toEqual({
      text: 'line1\n\nline2',
      caret: 6,
      removedIndex: 1,
    });
    expect(deleteInlineImageTokenAtCaret('line1\n[Image #1]\nline2', 6, 6, 'forward')).toEqual({
      text: 'line1\n\nline2',
      caret: 6,
      removedIndex: 1,
    });
  });

  it('checks exact inline image token presence without prefix collisions', () => {
    expect(hasInlineImageToken('See [Image #10] here', 1)).toBe(false);
    expect(hasInlineImageToken('See [Image #10] here', 10)).toBe(true);
    expect(hasInlineImageToken('See [Image #1] and [Image #10]', 1)).toBe(true);
    expect(hasInlineImageToken('plain text', 1)).toBe(false);
  });

  it('renumbers image tokens above removedIndex and adjusts caret accurately', () => {
    expect(renumberImageTokensAbove('Compare [Image #2] with [Image #10]', 1, 0)).toEqual({
      text: 'Compare [Image #1] with [Image #9]',
      caret: 0,
    });
    // Caret after [Image #10] (length shrinks by 1 when #10 becomes #9)
    const draft = '[Image #10] tail';
    expect(renumberImageTokensAbove(draft, 1, draft.length)).toEqual({
      text: '[Image #9] tail',
      caret: draft.length - 1,
    });
    // Caret after [Image #2] (same length when #2 becomes #1)
    expect(renumberImageTokensAbove('[Image #2] and [Image #10]', 1, 10)).toEqual({
      text: '[Image #1] and [Image #9]',
      caret: 10,
    });
  });
});
