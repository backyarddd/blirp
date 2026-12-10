//! Pure-Rust Myers line diff producing structured [`DiffHunk`]s with context
//! lines and added/removed counts.

use blirp_core::model::{DiffHunk, DiffLine, DiffLineKind};

/// Default number of unchanged context lines surrounding each diff hunk.
pub const DEFAULT_CONTEXT_LINES: usize = 3;

/// Maximum diff lines included in a streamed/persisted `HarnessEvent::FileDiff`.
/// Full diffs remain available on demand via `git diff` / Review drawer.
pub const STREAM_DIFF_MAX_LINES: usize = 400;

/// Maximum UTF-8 bytes of diff line text included in a streamed `FileDiff`.
pub const STREAM_DIFF_MAX_BYTES: usize = 48 * 1024;

/// Maximum Myers edit distance before falling back to a single replacement hunk
/// so huge generated files never stall the harness.
const MAX_MYERS_D: usize = 4096;

/// Structured diff output returned by [`compute_diff`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiffResult {
    pub hunks: Vec<DiffHunk>,
    pub lines_added: u32,
    pub lines_removed: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditOp {
    Equal { old_idx: usize, new_idx: usize },
    Delete { old_idx: usize },
    Insert { new_idx: usize },
}

/// Split text into logical lines, stripping a single trailing `\r` per line.
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

/// Compute a line-level diff with [`DEFAULT_CONTEXT_LINES`] (3) lines of context.
pub fn compute_diff_default(old: &str, new: &str) -> DiffResult {
    compute_diff(old, new, DEFAULT_CONTEXT_LINES)
}

/// Cap streamed `FileDiff` hunks by total line count and UTF-8 byte budget so
/// huge generated/scratch diffs never bloat SQLite `harness_events` or stall
/// the browser DOM. Always returns a contiguous prefix of the diff, truncates
/// any single oversized line on a UTF-8 char boundary, and preserves valid
/// `old_lines`/`new_lines` counts on any partially kept hunk.
pub fn cap_hunks_for_stream(
    hunks: Vec<DiffHunk>,
    max_lines: usize,
    max_bytes: usize,
) -> Vec<DiffHunk> {
    if max_lines == 0 || max_bytes == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut used_lines = 0usize;
    let mut used_bytes = 0usize;
    let mut hit_cap = false;

    for hunk in hunks {
        if hit_cap || used_lines >= max_lines || used_bytes >= max_bytes {
            break;
        }
        let mut kept = Vec::new();
        let mut old_lines = 0u32;
        let mut new_lines = 0u32;
        for mut line in hunk.lines {
            if used_lines >= max_lines || used_bytes >= max_bytes {
                hit_cap = true;
                break;
            }
            let remaining = max_bytes.saturating_sub(used_bytes);
            let line_bytes = line.text.len().saturating_add(1);
            if line_bytes > remaining {
                if used_lines == 0 {
                    // Always admit at least a UTF-8-safe prefix of the first line
                    // even if it is a single multi-megabyte minified line.
                    let cut = line.text.floor_char_boundary(remaining.saturating_sub(1));
                    line.text.truncate(cut);
                    hit_cap = true;
                } else {
                    hit_cap = true;
                    break;
                }
            }
            match line.kind {
                DiffLineKind::Context => {
                    old_lines = old_lines.saturating_add(1);
                    new_lines = new_lines.saturating_add(1);
                }
                DiffLineKind::Removed => {
                    old_lines = old_lines.saturating_add(1);
                }
                DiffLineKind::Added => {
                    new_lines = new_lines.saturating_add(1);
                }
            }
            used_lines += 1;
            used_bytes = used_bytes.saturating_add(line.text.len().saturating_add(1));
            kept.push(line);
            if hit_cap {
                break;
            }
        }
        if !kept.is_empty() {
            out.push(DiffHunk {
                old_start: hunk.old_start,
                old_lines,
                new_start: hunk.new_start,
                new_lines,
                lines: kept,
            });
        }
    }
    out
}

/// Compute a Myers line-level diff producing grouped [`DiffHunk`]s with
/// `context` unchanged lines around each change.
pub fn compute_diff(old: &str, new: &str, context: usize) -> DiffResult {
    if old == new {
        return DiffResult::default();
    }
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);

    // Strip common prefix and suffix to shrink the Myers search grid.
    let prefix_len = old_lines
        .iter()
        .zip(new_lines.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let old_rem = old_lines.len() - prefix_len;
    let new_rem = new_lines.len() - prefix_len;
    let suffix_len = old_lines[prefix_len..]
        .iter()
        .rev()
        .zip(new_lines[prefix_len..].iter().rev())
        .take(old_rem.min(new_rem))
        .take_while(|(a, b)| a == b)
        .count();

    let mid_old = &old_lines[prefix_len..old_lines.len() - suffix_len];
    let mid_new = &new_lines[prefix_len..new_lines.len() - suffix_len];

    let mut ops = Vec::with_capacity(old_lines.len() + new_lines.len());
    for i in 0..prefix_len {
        ops.push(EditOp::Equal {
            old_idx: i,
            new_idx: i,
        });
    }

    let mid_ops = myers_diff(mid_old, mid_new, prefix_len, prefix_len);
    ops.extend(mid_ops);

    let old_suffix_start = old_lines.len() - suffix_len;
    let new_suffix_start = new_lines.len() - suffix_len;
    for k in 0..suffix_len {
        ops.push(EditOp::Equal {
            old_idx: old_suffix_start + k,
            new_idx: new_suffix_start + k,
        });
    }

    build_hunks(&ops, &old_lines, &new_lines, context)
}

/// O((N + M) * D) Myers shortest edit script between `a` and `b`.
fn myers_diff(a: &[&str], b: &[&str], old_offset: usize, new_offset: usize) -> Vec<EditOp> {
    let n = a.len();
    let m = b.len();
    if n == 0 && m == 0 {
        return Vec::new();
    }
    if n == 0 {
        return (0..m)
            .map(|j| EditOp::Insert {
                new_idx: new_offset + j,
            })
            .collect();
    }
    if m == 0 {
        return (0..n)
            .map(|i| EditOp::Delete {
                old_idx: old_offset + i,
            })
            .collect();
    }

    let max_d = (n + m).min(MAX_MYERS_D);
    let offset = max_d as isize;
    let width = 2 * max_d + 1;
    let mut v: Vec<isize> = vec![0; width];
    let mut trace: Vec<Vec<isize>> = Vec::new();

    let mut found_d: Option<usize> = None;
    'outer: for d in 0..=max_d {
        trace.push(v.clone());
        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            let idx = (k + offset) as usize;
            let mut x = if k == -d_i
                || (k != d_i && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize])
            {
                v[(k + 1 + offset) as usize]
            } else {
                v[(k - 1 + offset) as usize] + 1
            };
            let mut y = x - k;
            while (x as usize) < n && (y as usize) < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if (x as usize) >= n && (y as usize) >= m {
                found_d = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }

    let Some(final_d) = found_d else {
        // Edit distance exceeded MAX_MYERS_D: emit delete-all then insert-all.
        let mut fallback = Vec::with_capacity(n + m);
        for i in 0..n {
            fallback.push(EditOp::Delete {
                old_idx: old_offset + i,
            });
        }
        for j in 0..m {
            fallback.push(EditOp::Insert {
                new_idx: new_offset + j,
            });
        }
        return fallback;
    };

    // Backtrack through saved V snapshots.
    let mut x = n as isize;
    let mut y = m as isize;
    let mut rev_ops: Vec<EditOp> = Vec::with_capacity(n + m);

    for d in (1..=final_d).rev() {
        let prev_v = &trace[d];
        let d_i = d as isize;
        let k = x - y;
        let prev_k = if k == -d_i
            || (k != d_i && prev_v[(k - 1 + offset) as usize] < prev_v[(k + 1 + offset) as usize])
        {
            k + 1
        } else {
            k - 1
        };
        let prev_x = prev_v[(prev_k + offset) as usize];
        let prev_y = prev_x - prev_k;

        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            rev_ops.push(EditOp::Equal {
                old_idx: old_offset + x as usize,
                new_idx: new_offset + y as usize,
            });
        }

        if x == prev_x {
            y -= 1;
            rev_ops.push(EditOp::Insert {
                new_idx: new_offset + y as usize,
            });
        } else {
            x -= 1;
            rev_ops.push(EditOp::Delete {
                old_idx: old_offset + x as usize,
            });
        }
    }

    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        rev_ops.push(EditOp::Equal {
            old_idx: old_offset + x as usize,
            new_idx: new_offset + y as usize,
        });
    }

    rev_ops.reverse();
    rev_ops
}

fn build_hunks(
    ops: &[EditOp],
    old_lines: &[&str],
    new_lines: &[&str],
    context: usize,
) -> DiffResult {
    let mut lines_added: u32 = 0;
    let mut lines_removed: u32 = 0;

    // Collect indices of changed operations.
    let changed: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| match op {
            EditOp::Equal { .. } => None,
            EditOp::Insert { .. } => {
                lines_added = lines_added.saturating_add(1);
                Some(idx)
            }
            EditOp::Delete { .. } => {
                lines_removed = lines_removed.saturating_add(1);
                Some(idx)
            }
        })
        .collect();

    if changed.is_empty() {
        return DiffResult::default();
    }

    // Group changed indices into hunk ranges [start..=end] with `context` lines
    // on each side, merging overlapping or adjacent ranges.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in changed {
        let start = idx.saturating_sub(context);
        let end = (idx + context).min(ops.len().saturating_sub(1));
        if let Some(last) = ranges.last_mut()
            && start <= last.1 + 1
        {
            last.1 = last.1.max(end);
            continue;
        }
        ranges.push((start, end));
    }

    let mut hunks = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        let slice = &ops[start..=end];
        let mut lines = Vec::with_capacity(slice.len());
        let mut first_old: Option<u32> = None;
        let mut first_new: Option<u32> = None;
        let mut old_count: u32 = 0;
        let mut new_count: u32 = 0;

        for op in slice {
            match *op {
                EditOp::Equal { old_idx, new_idx } => {
                    let old_ln = u32::try_from(old_idx + 1).unwrap_or(u32::MAX);
                    let new_ln = u32::try_from(new_idx + 1).unwrap_or(u32::MAX);
                    first_old.get_or_insert(old_ln);
                    first_new.get_or_insert(new_ln);
                    old_count = old_count.saturating_add(1);
                    new_count = new_count.saturating_add(1);
                    lines.push(DiffLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(old_ln),
                        new_line: Some(new_ln),
                        text: old_lines[old_idx].to_string(),
                    });
                }
                EditOp::Delete { old_idx } => {
                    let old_ln = u32::try_from(old_idx + 1).unwrap_or(u32::MAX);
                    first_old.get_or_insert(old_ln);
                    old_count = old_count.saturating_add(1);
                    lines.push(DiffLine {
                        kind: DiffLineKind::Removed,
                        old_line: Some(old_ln),
                        new_line: None,
                        text: old_lines[old_idx].to_string(),
                    });
                }
                EditOp::Insert { new_idx } => {
                    let new_ln = u32::try_from(new_idx + 1).unwrap_or(u32::MAX);
                    first_new.get_or_insert(new_ln);
                    new_count = new_count.saturating_add(1);
                    lines.push(DiffLine {
                        kind: DiffLineKind::Added,
                        old_line: None,
                        new_line: Some(new_ln),
                        text: new_lines[new_idx].to_string(),
                    });
                }
            }
        }

        let old_start = first_old.unwrap_or(0);
        let new_start = first_new.unwrap_or(0);

        hunks.push(DiffHunk {
            old_start,
            old_lines: old_count,
            new_start,
            new_lines: new_count,
            lines,
        });
    }

    DiffResult {
        hunks,
        lines_added,
        lines_removed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_inputs_produce_empty_diff() {
        let res = compute_diff_default("a\nb\nc", "a\nb\nc");
        assert!(res.hunks.is_empty());
        assert_eq!(res.lines_added, 0);
        assert_eq!(res.lines_removed, 0);
    }

    #[test]
    fn insertion_into_empty_file() {
        let res = compute_diff_default("", "hello\nworld");
        assert_eq!(res.lines_added, 2);
        assert_eq!(res.lines_removed, 0);
        assert_eq!(res.hunks.len(), 1);
        let h = &res.hunks[0];
        assert_eq!(h.old_start, 0);
        assert_eq!(h.old_lines, 0);
        assert_eq!(h.new_start, 1);
        assert_eq!(h.new_lines, 2);
        assert_eq!(h.lines[0].kind, DiffLineKind::Added);
        assert_eq!(h.lines[0].text, "hello");
        assert_eq!(h.lines[1].text, "world");
    }

    #[test]
    fn deletion_to_empty_file() {
        let res = compute_diff_default("one\ntwo", "");
        assert_eq!(res.lines_added, 0);
        assert_eq!(res.lines_removed, 2);
        assert_eq!(res.hunks.len(), 1);
        let h = &res.hunks[0];
        assert_eq!(h.old_start, 1);
        assert_eq!(h.old_lines, 2);
        assert_eq!(h.new_start, 0);
        assert_eq!(h.new_lines, 0);
        assert!(h.lines.iter().all(|l| l.kind == DiffLineKind::Removed));
    }

    #[test]
    fn replacement_with_context() {
        let old = "l1\nl2\nl3\nl4\nold\nl6\nl7\nl8\nl9";
        let new = "l1\nl2\nl3\nl4\nnew\nl6\nl7\nl8\nl9";
        let res = compute_diff_default(old, new);
        assert_eq!(res.lines_added, 1);
        assert_eq!(res.lines_removed, 1);
        assert_eq!(res.hunks.len(), 1);
        let h = &res.hunks[0];
        // Context of 3 around line 5 => lines 2..=8 (7 lines in old and new).
        assert_eq!(h.old_start, 2);
        assert_eq!(h.old_lines, 7);
        assert_eq!(h.new_start, 2);
        assert_eq!(h.new_lines, 7);
        assert!(
            h.lines
                .iter()
                .any(|l| l.kind == DiffLineKind::Removed && l.text == "old")
        );
        assert!(
            h.lines
                .iter()
                .any(|l| l.kind == DiffLineKind::Added && l.text == "new")
        );
    }

    #[test]
    fn multi_hunk_separation() {
        let mut old_vec: Vec<String> = (1..=20).map(|i| format!("line-{i}")).collect();
        let mut new_vec = old_vec.clone();
        new_vec[1] = "line-2-changed".into();
        new_vec[18] = "line-19-changed".into();
        // Ensure old_vec stays untouched
        let old = old_vec.join("\n");
        let new = new_vec.join("\n");
        old_vec.clear();

        let res = compute_diff_default(&old, &new);
        assert_eq!(res.hunks.len(), 2);
        assert_eq!(res.lines_added, 2);
        assert_eq!(res.lines_removed, 2);
        assert_eq!(res.hunks[0].old_start, 1);
        assert!(res.hunks[1].old_start > 10);
    }

    #[test]
    fn cap_hunks_for_stream_enforces_line_and_byte_limits() {
        let big_new: String = (0..600)
            .map(|i| format!("line-{i:04}-payload"))
            .collect::<Vec<_>>()
            .join("\n");
        let res = compute_diff_default("", &big_new);
        assert_eq!(res.lines_added, 600);

        let capped_lines = cap_hunks_for_stream(res.hunks.clone(), 50, 1024 * 1024);
        let kept_lines: usize = capped_lines.iter().map(|h| h.lines.len()).sum();
        assert_eq!(kept_lines, 50);
        assert_eq!(capped_lines[0].new_lines, 50);

        let capped_bytes = cap_hunks_for_stream(res.hunks, 500, 200);
        let kept_bytes: usize = capped_bytes
            .iter()
            .flat_map(|h| h.lines.iter())
            .map(|l| l.text.len() + 1)
            .sum();
        assert!(kept_bytes <= 200);
        assert!(!capped_bytes.is_empty());

        // Single huge multi-byte UTF-8 line must be truncated within max_bytes.
        let huge_single = "🦀".repeat(50_000);
        let single_res = compute_diff_default("", &huge_single);
        let capped_single = cap_hunks_for_stream(single_res.hunks, 100, 128);
        assert_eq!(capped_single.len(), 1);
        assert_eq!(capped_single[0].lines.len(), 1);
        assert!(capped_single[0].lines[0].text.len() < 128);
    }
}
