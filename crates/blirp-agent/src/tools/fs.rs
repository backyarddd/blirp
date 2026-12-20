//! Built-in filesystem tools (`read_file`, `edit_file`, `write_file`) and
//! pre-edit checkpoint revert support.

use crate::diff::{
    STREAM_DIFF_MAX_BYTES, STREAM_DIFF_MAX_LINES, cap_hunks_for_stream, compute_diff_default,
};
use crate::policy::{
    is_protected_git_path, is_safe_local_target, is_within_dir, normalize_lexical,
    resolve_against_cwd,
};
use crate::tools::{ToolContext, ToolOutput};
use blirp_core::model::{HarnessEvent, RevertCheckpointResponse};
use blirp_core::paths::path_key;
use blirp_core::store::{Store, StoredCheckpoint};
use serde_json::Value as JsonValue;
use std::io::Write as _;
use std::path::{Path, PathBuf};

const MAX_READ_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB
const DEFAULT_READ_LINES: usize = 400;
const MAX_READ_LINES: usize = 2000;
const MAX_OUTPUT_CHARS: usize = 48_000;

/// Make a display path relative to `cwd` with `/` separators when inside `cwd`.
pub fn display_rel_path(cwd: &Path, resolved: &Path) -> String {
    let base = dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let rel = resolved.strip_prefix(&base).unwrap_or(resolved);
    rel.to_string_lossy().replace('\\', "/")
}

fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Atomically write `bytes` to `path` (creating parent dirs if needed).
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    let suffix = blirp_core::random_hex::<6>().unwrap_or_else(|_| "tmp".into());
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = path.with_file_name(format!(".{file_name}.{suffix}.blirptmp"));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed to write {}: {e}", path.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        // On Windows `rename` can fail if destination exists and is open/read-only;
        // fall back to direct write after removing temp file.
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(path, bytes)
            .map_err(|e2| format!("failed to replace {} ({e}; fallback {e2})", path.display()))?;
    }
    Ok(())
}

/// Execute `read_file`: line-ranged UTF-8 text read with binary & size guards.
pub fn read_file(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(raw_path) = args.get("path").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `path`");
    };
    if !is_safe_local_target(Path::new(raw_path)) {
        return ToolOutput::err("refusing non-local or network path");
    }
    let resolved = resolve_against_cwd(&ctx.cwd, Path::new(raw_path));
    let meta = match std::fs::metadata(&resolved) {
        Ok(m) => m,
        Err(e) => {
            return ToolOutput::err(format!("cannot stat {}: {e}", resolved.display()));
        }
    };
    if meta.is_dir() {
        return ToolOutput::err(format!(
            "{} is a directory, not a file — use `glob` to list its contents",
            resolved.display()
        ));
    }
    if !meta.is_file() {
        return ToolOutput::err(format!("{} is not a regular file", resolved.display()));
    }
    if meta.len() > MAX_READ_BYTES {
        return ToolOutput::err(format!(
            "{} is {} bytes (exceeds {} byte limit)",
            resolved.display(),
            meta.len(),
            MAX_READ_BYTES
        ));
    }
    let bytes = match std::fs::read(&resolved) {
        Ok(b) => b,
        Err(e) => return ToolOutput::err(format!("cannot read {}: {e}", resolved.display())),
    };
    // Binary check: NUL byte in first 8 KiB.
    let probe_len = bytes.len().min(8192);
    if bytes[..probe_len].contains(&0) {
        return ToolOutput::err(format!(
            "{} appears to be a binary file ({} bytes)",
            resolved.display(),
            bytes.len()
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();

    let offset = args
        .get("offset")
        .or_else(|| args.get("start_line"))
        .and_then(JsonValue::as_u64)
        .map(|v| (v as usize).saturating_sub(1))
        .unwrap_or(0);
    let limit = args
        .get("limit")
        .and_then(JsonValue::as_u64)
        .map(|v| (v as usize).clamp(1, MAX_READ_LINES))
        .unwrap_or(DEFAULT_READ_LINES);

    if offset >= total_lines && total_lines > 0 {
        return ToolOutput::ok(
            format!(
                "File has {total_lines} lines (requested offset {}).",
                offset + 1
            ),
            format!("read {} (EOF)", display_rel_path(&ctx.cwd, &resolved)),
        );
    }

    let end = (offset + limit).min(total_lines);
    let mut out = String::new();
    for (idx, line) in lines[offset..end].iter().enumerate() {
        let ln = offset + idx + 1;
        out.push_str(&format!("{ln:>5} | {line}\n"));
        if out.len() >= MAX_OUTPUT_CHARS {
            out.push_str(&format!(
                "... [truncated at {MAX_OUTPUT_CHARS} chars; total {total_lines} lines]\n"
            ));
            break;
        }
    }
    if end < total_lines {
        out.push_str(&format!(
            "\n[Showing lines {}-{} of {total_lines}. Pass offset={} to continue.]\n",
            offset + 1,
            end,
            end + 1
        ));
    }

    let rel = display_rel_path(&ctx.cwd, &resolved);
    ToolOutput::ok(
        out,
        format!("read {rel} ({}-{} of {total_lines})", offset + 1, end),
    )
}

/// Execute `edit_file`: exact search/replace with ambiguity check, pre-edit
/// checkpoint, atomic write, and Myers `FileDiff` event emission.
pub fn edit_file(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(raw_path) = args.get("path").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `path`");
    };
    let Some(old_str) = args.get("old_string").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `old_string`");
    };
    let Some(new_str) = args.get("new_string").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `new_string`");
    };
    let replace_all = args
        .get("replace_all")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    if old_str.is_empty() {
        return ToolOutput::err("`old_string` must not be empty");
    }
    if old_str == new_str {
        return ToolOutput::err("`old_string` and `new_string` are identical");
    }
    if !is_safe_local_target(Path::new(raw_path)) {
        return ToolOutput::err("refusing non-local or network path");
    }

    let resolved = resolve_against_cwd(&ctx.cwd, Path::new(raw_path));
    let pre_bytes = match std::fs::read(&resolved) {
        Ok(b) => b,
        Err(e) => return ToolOutput::err(format!("cannot read {}: {e}", resolved.display())),
    };
    let pre_text = match String::from_utf8(pre_bytes.clone()) {
        Ok(s) => s,
        Err(_) => return ToolOutput::err(format!("{} is not valid UTF-8", resolved.display())),
    };

    let matches = pre_text.matches(old_str).count();
    if matches == 0 {
        return ToolOutput::err(format!(
            "`old_string` not found in {}",
            display_rel_path(&ctx.cwd, &resolved)
        ));
    }
    if matches > 1 && !replace_all {
        return ToolOutput::err(format!(
            "`old_string` matched {matches} times in {}; provide more surrounding context or pass `replace_all: true`",
            display_rel_path(&ctx.cwd, &resolved)
        ));
    }

    let post_text = if replace_all {
        pre_text.replace(old_str, new_str)
    } else {
        pre_text.replacen(old_str, new_str, 1)
    };
    let post_bytes = post_text.as_bytes();

    let rel_path = display_rel_path(&ctx.cwd, &resolved);
    let checkpoint_id = blirp_core::new_id();
    let cp = StoredCheckpoint {
        id: checkpoint_id.clone(),
        session_id: ctx.session_id.clone(),
        turn_seq: ctx.turn_seq,
        path: rel_path.clone(),
        pre_hash: Some(hash_bytes(&pre_bytes)),
        pre_blob: Some(pre_bytes),
        post_hash: Some(hash_bytes(post_bytes)),
        created_at: blirp_core::now_ms(),
    };
    if let Err(e) = ctx.store.insert_harness_checkpoint(&cp) {
        return ToolOutput::err(format!("failed to save pre-edit checkpoint: {e}"));
    }

    if let Err(e) = atomic_write(&resolved, post_bytes) {
        return ToolOutput::err(e);
    }

    let diff = compute_diff_default(&pre_text, &post_text);
    // Keep emitting FileDiff (with empty hunks for paths outside `cwd`) so
    // PostEdit hooks and checkpoint Revert stay intact without flooding SQLite
    // or the browser DOM with large scratch/external diffs.
    let hunks = if is_within_cwd(&ctx.cwd, &resolved) {
        cap_hunks_for_stream(diff.hunks, STREAM_DIFF_MAX_LINES, STREAM_DIFF_MAX_BYTES)
    } else {
        Vec::new()
    };
    let _ = ctx.tx.send(HarnessEvent::FileDiff {
        turn_id: ctx.turn_id.clone(),
        call_id: ctx.call_id.clone(),
        path: rel_path.clone(),
        hunks,
        checkpoint_id: checkpoint_id.clone(),
        lines_added: diff.lines_added,
        lines_removed: diff.lines_removed,
    });

    ToolOutput::ok(
        format!(
            "Edited {rel_path} (+{} -{} lines, checkpoint {checkpoint_id}).",
            diff.lines_added, diff.lines_removed
        ),
        format!(
            "edited {rel_path} (+{} -{})",
            diff.lines_added, diff.lines_removed
        ),
    )
}

/// Execute `write_file`: atomic write with pre-edit checkpoint and `FileDiff`.
pub fn write_file(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(raw_path) = args.get("path").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `path`");
    };
    let Some(content) = args.get("content").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `content`");
    };
    if !is_safe_local_target(Path::new(raw_path)) {
        return ToolOutput::err("refusing non-local or network path");
    }

    let resolved = resolve_against_cwd(&ctx.cwd, Path::new(raw_path));
    let rel_path = display_rel_path(&ctx.cwd, &resolved);

    let (pre_blob, pre_hash, pre_text) = match std::fs::read(&resolved) {
        Ok(b) => {
            let hash = hash_bytes(&b);
            let txt = String::from_utf8_lossy(&b).into_owned();
            (Some(b), Some(hash), txt)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None, String::new()),
        Err(e) => {
            return ToolOutput::err(format!("cannot read existing {}: {e}", resolved.display()));
        }
    };

    let post_bytes = content.as_bytes();
    let checkpoint_id = blirp_core::new_id();
    let cp = StoredCheckpoint {
        id: checkpoint_id.clone(),
        session_id: ctx.session_id.clone(),
        turn_seq: ctx.turn_seq,
        path: rel_path.clone(),
        pre_hash,
        pre_blob,
        post_hash: Some(hash_bytes(post_bytes)),
        created_at: blirp_core::now_ms(),
    };
    if let Err(e) = ctx.store.insert_harness_checkpoint(&cp) {
        return ToolOutput::err(format!("failed to save pre-write checkpoint: {e}"));
    }

    if let Err(e) = atomic_write(&resolved, post_bytes) {
        return ToolOutput::err(e);
    }

    let diff = compute_diff_default(&pre_text, content);
    let hunks = if is_within_cwd(&ctx.cwd, &resolved) {
        cap_hunks_for_stream(diff.hunks, STREAM_DIFF_MAX_LINES, STREAM_DIFF_MAX_BYTES)
    } else {
        Vec::new()
    };
    let _ = ctx.tx.send(HarnessEvent::FileDiff {
        turn_id: ctx.turn_id.clone(),
        call_id: ctx.call_id.clone(),
        path: rel_path.clone(),
        hunks,
        checkpoint_id: checkpoint_id.clone(),
        lines_added: diff.lines_added,
        lines_removed: diff.lines_removed,
    });

    ToolOutput::ok(
        format!(
            "Wrote {rel_path} ({} bytes, +{} -{} lines, checkpoint {checkpoint_id}).",
            post_bytes.len(),
            diff.lines_added,
            diff.lines_removed
        ),
        format!(
            "wrote {rel_path} (+{} -{})",
            diff.lines_added, diff.lines_removed
        ),
    )
}

/// Return true when `target` resolves inside `cwd` (excluding out-of-workspace
/// scratch/temp paths so writing large scratch artifacts does not flood the
/// project's Live Diffs and chat stream).
fn is_within_cwd(cwd: &Path, target: &Path) -> bool {
    let cwd_canon = dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let target_canon = dunce::canonicalize(target).unwrap_or_else(|_| {
        target
            .parent()
            .and_then(|p| dunce::canonicalize(p).ok())
            .and_then(|p| target.file_name().map(|n| p.join(n)))
            .unwrap_or_else(|| target.to_path_buf())
    });
    let cwd_key = blirp_core::paths::path_key(&cwd_canon);
    let target_key = blirp_core::paths::path_key(&target_canon);
    target_key.starts_with(&cwd_key)
}

/// Validate that `raw_path` is safe to restore (write or remove) under `cwd`.
///
/// Rejects non-local/network/NUL paths, paths lexically or canonically outside
/// `cwd`, protected git metadata (`.git/config`, `.git/hooks`), paths inside
/// `blirp_home`, and any target or existing ancestor between `cwd` and target
/// that is a symlink.
pub fn ensure_safe_restore_target(
    cwd: &Path,
    raw_path: &Path,
    blirp_home: &Path,
) -> Result<PathBuf, String> {
    if !is_safe_local_target(raw_path) {
        return Err(format!(
            "refusing unsafe restore path `{}`",
            raw_path.display()
        ));
    }

    let cwd_lex = normalize_lexical(cwd);
    let cwd_canon = dunce::canonicalize(cwd).map_err(|e| {
        format!(
            "failed to canonicalize working directory `{}`: {e}",
            cwd.display()
        )
    })?;

    let target_lex = if raw_path.is_absolute() {
        normalize_lexical(raw_path)
    } else {
        normalize_lexical(&cwd_canon.join(raw_path))
    };
    if !is_safe_local_target(&target_lex) {
        return Err(format!(
            "refusing unsafe resolved restore path `{}`",
            target_lex.display()
        ));
    }

    let rel = if let Ok(r) = target_lex.strip_prefix(&cwd_canon) {
        r.to_path_buf()
    } else if let Ok(r) = target_lex.strip_prefix(&cwd_lex) {
        r.to_path_buf()
    } else {
        let base_key = path_key(&cwd_canon);
        let cand_key = path_key(&target_lex);
        if let Ok(r) = cand_key.strip_prefix(&base_key) {
            r.to_path_buf()
        } else {
            return Err(format!(
                "refusing restore path `{}` outside working directory",
                raw_path.display()
            ));
        }
    };

    if rel.as_os_str().is_empty() {
        return Err("refusing restore targeting the working directory root".into());
    }

    let candidate = cwd_canon.join(&rel);
    if is_protected_git_path(&candidate) {
        return Err(format!(
            "refusing restore to protected git path `{}`",
            candidate.display()
        ));
    }

    let home_norm = normalize_lexical(blirp_home);
    if !home_norm.as_os_str().is_empty() && is_within_dir(&home_norm, &candidate) {
        return Err(format!(
            "refusing restore inside BLIRP_HOME `{}`",
            candidate.display()
        ));
    }

    // Walk every path component between `cwd_canon` and `candidate`, ensuring
    // neither any existing ancestor nor the target itself is a symlink.
    let mut cur = cwd_canon.clone();
    let mut deepest_existing_parent = cwd_canon.clone();
    let comps: Vec<_> = rel.components().collect();
    for (i, comp) in comps.iter().enumerate() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing restore through symlink `{}`",
                        cur.display()
                    ));
                }
                if i + 1 < comps.len() {
                    deepest_existing_parent = cur.clone();
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(format!(
                    "failed to inspect restore path `{}`: {e}",
                    cur.display()
                ));
            }
        }
    }

    let canon_parent = dunce::canonicalize(&deepest_existing_parent).map_err(|e| {
        format!(
            "failed to canonicalize restore parent `{}`: {e}",
            deepest_existing_parent.display()
        )
    })?;
    if !path_key(&canon_parent).starts_with(path_key(&cwd_canon)) {
        return Err(format!(
            "refusing restore path `{}` escaping working directory",
            raw_path.display()
        ));
    }

    if !is_within_dir(&cwd_canon, &candidate) {
        return Err(format!(
            "refusing restore path `{}` outside working directory",
            raw_path.display()
        ));
    }

    Ok(candidate)
}

/// Restore the pre-edit bytes of `checkpoint_id` (or remove the file if it did
/// not exist before the edit).
pub fn revert_checkpoint(
    store: &Store,
    session_id: &str,
    cwd: &Path,
    blirp_home: &Path,
    checkpoint_id: &str,
) -> Result<RevertCheckpointResponse, String> {
    let cp = store
        .get_harness_checkpoint(session_id, checkpoint_id)
        .map_err(|e| format!("failed to load checkpoint: {e}"))?
        .ok_or_else(|| format!("checkpoint `{checkpoint_id}` not found for session"))?;

    let target: PathBuf = ensure_safe_restore_target(cwd, Path::new(&cp.path), blirp_home)?;
    match cp.pre_blob {
        Some(bytes) => {
            atomic_write(&target, &bytes)?;
            Ok(RevertCheckpointResponse {
                checkpoint_id: cp.id,
                path: cp.path,
                restored: true,
            })
        }
        None => {
            match std::fs::remove_file(&target) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!("failed to remove {}: {e}", target.display()));
                }
            }
            Ok(RevertCheckpointResponse {
                checkpoint_id: cp.id,
                path: cp.path,
                restored: true,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blirp_core::paths::Paths;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    fn make_ctx(
        dir: &Path,
    ) -> (
        ToolContext,
        mpsc::UnboundedReceiver<HarnessEvent>,
        Arc<Store>,
    ) {
        let paths = Paths::at(dir.join("home"));
        std::fs::create_dir_all(paths.home()).unwrap();
        let store = Arc::new(Store::open(&paths.db_file()).unwrap());
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let ctx = ToolContext {
            session_id: "sess_1".into(),
            project_id: "proj_1".into(),
            turn_id: "turn_1".into(),
            call_id: "call_1".into(),
            cwd: work,
            blirp_home: paths.home().to_path_buf(),
            turn_seq: 1,
            store: store.clone(),
            tx,
            cancel: CancellationToken::new(),
            subagent_spawner: None,
            external_shell: None,
            register_bg_shell_cancel: None,
            http: reqwest::Client::new(),
            gate: None,
            extra_env: Vec::new(),
        };
        (ctx, rx, store)
    }

    #[test]
    fn edit_and_revert_restores_original_file() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, mut rx, store) = make_ctx(dir.path());
        let file = ctx.cwd.join("hello.txt");
        std::fs::write(&file, "line 1\nold value\nline 3\n").unwrap();

        // Ambiguity check: duplicate match fails when replace_all = false
        std::fs::write(&file, "dup\ndup\n").unwrap();
        let err = edit_file(
            &ctx,
            &json!({"path": "hello.txt", "old_string": "dup", "new_string": "x"}),
        );
        assert!(err.is_error);
        assert!(err.content.contains("matched 2 times"));

        // Clean edit + FileDiff + checkpoint revert
        std::fs::write(&file, "line 1\nold value\nline 3\n").unwrap();
        let ok = edit_file(
            &ctx,
            &json!({"path": "hello.txt", "old_string": "old value", "new_string": "new value"}),
        );
        assert!(!ok.is_error, "{}", ok.content);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "line 1\nnew value\nline 3\n"
        );

        let ev = rx.try_recv().unwrap();
        let cp_id = match ev {
            HarnessEvent::FileDiff {
                path,
                checkpoint_id,
                lines_added,
                lines_removed,
                ..
            } => {
                assert_eq!(path, "hello.txt");
                assert_eq!(lines_added, 1);
                assert_eq!(lines_removed, 1);
                checkpoint_id
            }
            other => panic!("expected FileDiff, got {other:?}"),
        };

        let home = dir.path().join("home");
        let reverted = revert_checkpoint(&store, "sess_1", &ctx.cwd, &home, &cp_id).unwrap();
        assert!(reverted.restored);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "line 1\nold value\nline 3\n"
        );
    }

    #[test]
    fn write_new_file_and_revert_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, mut rx, store) = make_ctx(dir.path());

        let ok = write_file(
            &ctx,
            &json!({"path": "sub/new.rs", "content": "pub fn hi() {}\n"}),
        );
        assert!(!ok.is_error, "{}", ok.content);
        let created = ctx.cwd.join("sub/new.rs");
        assert!(created.exists());

        let cp_id = match rx.try_recv().unwrap() {
            HarnessEvent::FileDiff { checkpoint_id, .. } => checkpoint_id,
            other => panic!("expected FileDiff, got {other:?}"),
        };

        let home = dir.path().join("home");
        revert_checkpoint(&store, "sess_1", &ctx.cwd, &home, &cp_id).unwrap();
        assert!(!created.exists());
    }

    #[test]
    fn revert_rejects_symlink_outside_cwd_and_protected_paths() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _rx, store) = make_ctx(dir.path());
        let home = dir.path().join("home");

        // Protected git path & outside cwd are rejected.
        assert!(ensure_safe_restore_target(&ctx.cwd, Path::new(".git/config"), &home).is_err());
        assert!(
            ensure_safe_restore_target(&ctx.cwd, Path::new(".git/hooks/pre-commit"), &home)
                .is_err()
        );
        assert!(ensure_safe_restore_target(&ctx.cwd, Path::new("../outside.txt"), &home).is_err());

        // Symlink target inside cwd pointing to an outside file must be rejected.
        let outside = dir.path().join("secret.txt");
        std::fs::write(&outside, "keep me").unwrap();
        let link_path = ctx.cwd.join("link.txt");

        #[cfg(unix)]
        let link_created = std::os::unix::fs::symlink(&outside, &link_path).is_ok();
        #[cfg(windows)]
        let link_created = std::os::windows::fs::symlink_file(&outside, &link_path).is_ok();

        if link_created {
            store
                .insert_harness_checkpoint(&StoredCheckpoint {
                    id: "cp_symlink".into(),
                    session_id: "sess_1".into(),
                    turn_seq: 1,
                    path: "link.txt".into(),
                    pre_hash: Some("h".into()),
                    pre_blob: Some(b"overwritten".to_vec()),
                    post_hash: None,
                    created_at: blirp_core::now_ms(),
                })
                .unwrap();

            let err = revert_checkpoint(&store, "sess_1", &ctx.cwd, &home, "cp_symlink");
            assert!(err.is_err(), "expected symlink revert to fail");
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep me");
        }
    }

    #[test]
    fn read_file_line_range_and_binary_guard() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _rx, _store) = make_ctx(dir.path());
        std::fs::write(ctx.cwd.join("lines.txt"), "a\nb\nc\nd\ne\n").unwrap();
        let out = read_file(&ctx, &json!({"path": "lines.txt", "offset": 2, "limit": 2}));
        assert!(!out.is_error);
        assert!(out.content.contains("2 | b"));
        assert!(out.content.contains("3 | c"));
        assert!(!out.content.contains("4 | d"));

        std::fs::write(ctx.cwd.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        let bin_err = read_file(&ctx, &json!({"path": "bin.dat"}));
        assert!(bin_err.is_error);
        assert!(bin_err.content.contains("binary"));
    }

    #[test]
    fn read_file_on_directory_suggests_glob() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _rx, _store) = make_ctx(dir.path());
        std::fs::create_dir_all(ctx.cwd.join("subdir")).unwrap();
        let out = read_file(&ctx, &json!({"path": "subdir"}));
        assert!(out.is_error);
        assert!(out.content.contains("directory"), "{}", out.content);
        assert!(out.content.contains("glob"), "{}", out.content);
    }

    #[test]
    fn write_outside_cwd_skips_file_diff_and_large_in_cwd_write_caps_hunks() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let (ctx, mut rx, _store) = make_ctx(dir.path());

        let outside_path = scratch.path().join("huge.diff");
        let out = write_file(
            &ctx,
            &json!({"path": outside_path.to_string_lossy(), "content": "a\nb\nc"}),
        );
        assert!(!out.is_error);
        let out_ev = rx
            .try_recv()
            .expect("outside-cwd write should still emit FileDiff metadata for hooks/revert");
        match out_ev {
            HarnessEvent::FileDiff {
                hunks,
                lines_added,
                checkpoint_id,
                ..
            } => {
                assert!(hunks.is_empty(), "outside-cwd FileDiff should omit hunks");
                assert_eq!(lines_added, 3);
                assert!(!checkpoint_id.is_empty());
            }
            other => panic!("expected FileDiff, got {other:?}"),
        }

        let big: String = (0..600)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out_in = write_file(&ctx, &json!({"path": "big.txt", "content": big}));
        assert!(!out_in.is_error);
        let ev = rx.try_recv().expect("in-cwd write should emit FileDiff");
        match ev {
            HarnessEvent::FileDiff {
                hunks, lines_added, ..
            } => {
                assert_eq!(lines_added, 600);
                let streamed_lines: usize = hunks.iter().map(|h| h.lines.len()).sum();
                assert_eq!(streamed_lines, crate::diff::STREAM_DIFF_MAX_LINES);
            }
            other => panic!("expected FileDiff, got {other:?}"),
        }
    }
}
