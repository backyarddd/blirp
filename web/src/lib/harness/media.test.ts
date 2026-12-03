import { describe, expect, it } from 'vitest';
import { baseName, extractMediaPaths, formatFileSize, mediaKindFromMime, mediaKindFromPath } from './media';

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
});
