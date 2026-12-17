/** Pure path helpers for the session file viewer's header breadcrumbs. */

export interface Breadcrumb {
  /** Text shown in the crumb. */
  label: string;
  /** Path to request when the crumb is clicked: workspace-relative, or absolute for external files. */
  path: string;
}

/** Forward slashes, no trailing slash (roots like `C:/` and `/` keep theirs). */
export function normalizeSlashes(p: string): string {
  const fwd = p.replaceAll('\\', '/');
  if (fwd === '/' || /^[A-Za-z]:\/$/.test(fwd)) return fwd;
  return fwd.replace(/\/+$/, '');
}

export function basenameOf(p: string): string {
  const clean = normalizeSlashes(p).replace(/\/+$/, '');
  if (!clean) return '';
  const idx = clean.lastIndexOf('/');
  return idx === -1 ? clean : clean.slice(idx + 1);
}

/** POSIX `/x`, Windows `C:\x` / `C:/x`, or UNC `\\server\share`. */
export function isAbsolutePath(p: string): boolean {
  return /^[A-Za-z]:[\\/]/.test(p) || p.startsWith('/') || p.startsWith('\\\\');
}

/** Home-relative `~`, `~/x`, or `~\\x`: the daemon expands these, so they must never join under the session folder. */
export function isHomePath(p: string): boolean {
  return p === '~' || p.startsWith('~/') || p.startsWith('~\\');
}

/** Crumbs for a home-relative path, rooted at `~` with `/`-joined segments. */
export function homeBreadcrumbs(homePath: string): Breadcrumb[] {
  const crumbs: Breadcrumb[] = [{ label: '~', path: '~' }];
  let acc = '~';
  for (const part of homePath.slice(1).split(/[\\/]/).filter(Boolean)) {
    acc = `${acc}/${part}`;
    crumbs.push({ label: part, path: acc });
  }
  return crumbs;
}

function isWindowsStyle(p: string): boolean {
  return /^[A-Za-z]:[\\/]/.test(p) || p.startsWith('\\\\') || p.startsWith('//');
}

/**
 * `abs` relative to `root` when it lies inside it (`''` for the root itself), else `null`.
 * Windows-style paths compare case-insensitively.
 */
export function relativeTo(root: string, abs: string): string | null {
  if (!root || !isAbsolutePath(abs)) return null;
  const r = normalizeSlashes(root).replace(/\/+$/, '');
  const a = normalizeSlashes(abs).replace(/\/+$/, '');
  const fold = isWindowsStyle(root) || isWindowsStyle(abs);
  const rc = fold ? r.toLowerCase() : r;
  const ac = fold ? a.toLowerCase() : a;
  if (ac === rc) return '';
  if (ac.startsWith(`${rc}/`)) return a.slice(r.length + 1);
  return null;
}

/** Crumbs for a path inside the session workspace: the workspace folder, then each segment. */
export function workspaceBreadcrumbs(relPath: string, cwd: string): Breadcrumb[] {
  const crumbs: Breadcrumb[] = [{ label: basenameOf(cwd) || 'workspace', path: '' }];
  const parts = normalizeSlashes(relPath).split('/').filter(Boolean);
  let acc = '';
  for (const part of parts) {
    acc = acc ? `${acc}/${part}` : part;
    crumbs.push({ label: part, path: acc });
  }
  return crumbs;
}

/**
 * Crumbs for an absolute path outside the workspace. Each crumb's `path` is an absolute directory
 * (or the file itself for the last one). A Windows drive root is `C:/`, never the drive-relative `C:`.
 */
export function absoluteBreadcrumbs(absPath: string): Breadcrumb[] | null {
  const fwd = absPath.replaceAll('\\', '/');
  let root: Breadcrumb;
  let rest: string;
  const drive = /^([A-Za-z]:)\//.exec(fwd);
  const unc = /^\/\/([^/]+)\/([^/]+)/.exec(fwd);
  if (drive) {
    const letter = drive[1]!.toUpperCase();
    root = { label: letter, path: `${letter}/` };
    rest = fwd.slice(drive[0].length);
  } else if (unc) {
    const base = `//${unc[1]}/${unc[2]}`;
    root = { label: base, path: `${base}/` };
    rest = fwd.slice(unc[0].length);
  } else if (fwd.startsWith('/')) {
    root = { label: '/', path: '/' };
    rest = fwd.slice(1);
  } else {
    return null;
  }
  const crumbs: Breadcrumb[] = [root];
  let acc = root.path.replace(/\/$/, '');
  for (const part of rest.split('/').filter(Boolean)) {
    acc = `${acc}/${part}`;
    crumbs.push({ label: part, path: acc });
  }
  return crumbs;
}

/**
 * Breadcrumbs for what the viewer shows. `relPath` is the backend's workspace-relative path
 * (`null` for files outside the workspace); `path` is the absolute or requested path.
 */
export function buildBreadcrumbs(relPath: string | null, path: string, cwd: string): Breadcrumb[] | null {
  if (relPath !== null) return workspaceBreadcrumbs(relPath, cwd);
  if (!path) return null;
  if (isHomePath(path)) return homeBreadcrumbs(path);
  if (!isAbsolutePath(path)) return workspaceBreadcrumbs(path, cwd);
  const inside = relativeTo(cwd, path);
  if (inside !== null) return workspaceBreadcrumbs(inside, cwd);
  return absoluteBreadcrumbs(path);
}

/** A requested path made absolute against the session folder, for copy / open actions. */
export function resolveAgainst(cwd: string, p: string): string {
  if (!p) return cwd;
  if (isAbsolutePath(p) || isHomePath(p) || !cwd) return p;
  const sep = isWindowsStyle(cwd) ? '\\' : '/';
  const base = cwd.replace(/[\\/]+$/, '');
  return `${base}${sep}${p.replace(/^[\\/]+/, '').replace(/[\\/]/g, sep)}`;
}
