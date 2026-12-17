import { describe, expect, it } from 'vitest';
import {
  absoluteBreadcrumbs,
  buildBreadcrumbs,
  isAbsolutePath,
  isHomePath,
  relativeTo,
  resolveAgainst,
  workspaceBreadcrumbs,
} from './fileBreadcrumbs';
import { isPreviewableMedia } from './media';

describe('file viewer breadcrumbs', () => {
  it('builds workspace-relative crumbs rooted at the session folder', () => {
    expect(buildBreadcrumbs('src/lib/app.ts', 'C:/Users/david/proj/src/lib/app.ts', 'C:\\Users\\david\\proj')).toEqual([
      { label: 'proj', path: '' },
      { label: 'src', path: 'src' },
      { label: 'lib', path: 'src/lib' },
      { label: 'app.ts', path: 'src/lib/app.ts' },
    ]);
    expect(buildBreadcrumbs('', '/home/me/proj', '/home/me/proj')).toEqual([{ label: 'proj', path: '' }]);
    expect(workspaceBreadcrumbs('a\\b', '')).toEqual([
      { label: 'workspace', path: '' },
      { label: 'a', path: 'a' },
      { label: 'b', path: 'a/b' },
    ]);
  });

  it('builds clickable crumbs for external Windows paths with a C:/ root', () => {
    const crumbs = buildBreadcrumbs(
      null,
      'C:\\Users\\david\\.gemini\\antigravity-cli\\brain\\0abc\\plan.md',
      'C:\\Users\\david\\blirp',
    );
    expect(crumbs).toEqual([
      { label: 'C:', path: 'C:/' },
      { label: 'Users', path: 'C:/Users' },
      { label: 'david', path: 'C:/Users/david' },
      { label: '.gemini', path: 'C:/Users/david/.gemini' },
      { label: 'antigravity-cli', path: 'C:/Users/david/.gemini/antigravity-cli' },
      { label: 'brain', path: 'C:/Users/david/.gemini/antigravity-cli/brain' },
      { label: '0abc', path: 'C:/Users/david/.gemini/antigravity-cli/brain/0abc' },
      { label: 'plan.md', path: 'C:/Users/david/.gemini/antigravity-cli/brain/0abc/plan.md' },
    ]);
    expect(absoluteBreadcrumbs('c:/')).toEqual([{ label: 'C:', path: 'C:/' }]);
  });

  it('builds clickable crumbs for external POSIX paths with a / root', () => {
    expect(buildBreadcrumbs(null, '/Users/david/.gemini/plan.md', '/Users/david/blirp')).toEqual([
      { label: '/', path: '/' },
      { label: 'Users', path: '/Users' },
      { label: 'david', path: '/Users/david' },
      { label: '.gemini', path: '/Users/david/.gemini' },
      { label: 'plan.md', path: '/Users/david/.gemini/plan.md' },
    ]);
  });

  it('handles UNC roots and media paths given relative or inside the workspace', () => {
    expect(absoluteBreadcrumbs('\\\\srv\\share\\docs\\a.pdf')).toEqual([
      { label: '//srv/share', path: '//srv/share/' },
      { label: 'docs', path: '//srv/share/docs' },
      { label: 'a.pdf', path: '//srv/share/docs/a.pdf' },
    ]);
    expect(buildBreadcrumbs(null, 'assets/logo.png', '/repo')).toEqual([
      { label: 'repo', path: '' },
      { label: 'assets', path: 'assets' },
      { label: 'logo.png', path: 'assets/logo.png' },
    ]);
    expect(buildBreadcrumbs(null, 'c:\\Repo\\img\\a.png', 'C:\\repo')?.map((c) => c.path)).toEqual([
      '',
      'img',
      'img/a.png',
    ]);
    expect(buildBreadcrumbs(null, '', '/repo')).toBeNull();
  });

  it('classifies absolute paths and resolves relative ones against the session folder', () => {
    expect(isAbsolutePath('C:\\x')).toBe(true);
    expect(isAbsolutePath('/x')).toBe(true);
    expect(isAbsolutePath('src/x')).toBe(false);
    expect(relativeTo('/repo', '/repository/x')).toBeNull();
    expect(resolveAgainst('C:\\repo', 'img/a.png')).toBe('C:\\repo\\img\\a.png');
    expect(resolveAgainst('/repo/', 'img/a.png')).toBe('/repo/img/a.png');
    expect(resolveAgainst('/repo', '/abs/a.png')).toBe('/abs/a.png');
  });

  it('keeps home-relative paths out of the session folder', () => {
    expect(isHomePath('~')).toBe(true);
    expect(isHomePath('~/shots/a.png')).toBe(true);
    expect(isHomePath('~\\shots\\a.png')).toBe(true);
    expect(isHomePath('~shots/a.png')).toBe(false);
    expect(resolveAgainst('/proj', '~/shots/a.png')).toBe('~/shots/a.png');
    expect(resolveAgainst('C:\\proj', '~\\shots\\a.png')).toBe('~\\shots\\a.png');
    expect(resolveAgainst('/proj', '~')).toBe('~');
    const expected = [
      { label: '~', path: '~' },
      { label: 'shots', path: '~/shots' },
      { label: 'a.png', path: '~/shots/a.png' },
    ];
    expect(buildBreadcrumbs(null, '~/shots/a.png', 'C:\\proj')).toEqual(expected);
    expect(buildBreadcrumbs(null, '~\\shots\\a.png', '/proj')).toEqual(expected);
    expect(buildBreadcrumbs(null, '~', '/proj')).toEqual([{ label: '~', path: '~' }]);
  });
});

describe('isPreviewableMedia', () => {
  it('previews images, video, audio, and pdf files', () => {
    expect(isPreviewableMedia('a.png', null)).toBe('image');
    expect(isPreviewableMedia('C:\\x\\photo.JPG', null)).toBe('image');
    expect(isPreviewableMedia('clip.mp4', null)).toBe('video');
    expect(isPreviewableMedia('song.mp3', null)).toBe('audio');
    expect(isPreviewableMedia('doc.pdf', 3)).toBe('pdf');
  });

  it('opens SVG source in the editor when a line is requested', () => {
    expect(isPreviewableMedia('icon.svg', null)).toBe('image');
    expect(isPreviewableMedia('icon.SVG', 10)).toBeNull();
  });

  it('leaves text and archives to the editor', () => {
    expect(isPreviewableMedia('main.ts', null)).toBeNull();
    expect(isPreviewableMedia('README.md', null)).toBeNull();
    expect(isPreviewableMedia('bundle.zip', null)).toBeNull();
  });
});
