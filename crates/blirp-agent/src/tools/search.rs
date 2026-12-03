//! Built-in search tools (`glob` and `grep`) powered by `ignore::WalkBuilder`
//! and `regex::Regex`, with strict output caps to prevent context blowup.

use crate::policy::{is_safe_local_target, resolve_against_cwd};
use crate::tools::{ToolContext, ToolOutput};
use ignore::WalkBuilder;
use regex::{Regex, RegexBuilder};
use serde_json::Value as JsonValue;
use std::path::Path;

const MAX_GLOB_RESULTS: usize = 200;
const MAX_GREP_MATCHES: usize = 200;
const MAX_GREP_FILE_BYTES: u64 = 1024 * 1024; // 1 MiB
const MAX_LINE_CHARS: usize = 300;

/// Convert a glob pattern (`*`, `**`, `?`) into an anchored [`Regex`].
fn glob_to_regex(pattern: &str) -> Result<Regex, regex::Error> {
    let norm = pattern.replace('\\', "/");
    let mut re = String::from("^");
    let chars: Vec<char> = norm.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    i += 2;
                    if i < chars.len() && chars[i] == '/' {
                        i += 1;
                        re.push_str("(?:.*/)?");
                    } else {
                        re.push_str(".*");
                    }
                } else {
                    i += 1;
                    re.push_str("[^/]*");
                }
            }
            '?' => {
                i += 1;
                re.push_str("[^/]");
            }
            c => {
                i += 1;
                re.push_str(&regex::escape(&c.to_string()));
            }
        }
    }
    re.push('$');
    Regex::new(&re)
}

/// Execute `glob`: find files matching a glob pattern under `cwd` (or `path`).
pub fn glob_files(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(pattern) = args.get("pattern").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `pattern`");
    };
    let root = match args.get("path").and_then(JsonValue::as_str) {
        Some(sub) => {
            if !is_safe_local_target(Path::new(sub)) {
                return ToolOutput::err("refusing non-local or network path");
            }
            resolve_against_cwd(&ctx.cwd, Path::new(sub))
        }
        None => ctx.cwd.clone(),
    };
    let matcher = match glob_to_regex(pattern) {
        Ok(r) => r,
        Err(e) => return ToolOutput::err(format!("invalid glob pattern `{pattern}`: {e}")),
    };
    // Also match basename when pattern contains no `/` (e.g. `*.rs`).
    let basename_only = !pattern.contains('/') && !pattern.contains('\\');

    let mut matches = Vec::new();
    let mut truncated = false;
    let walker = WalkBuilder::new(&root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|e| e.file_name() != ".git")
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(&root)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        let candidate = if basename_only {
            entry.file_name().to_string_lossy().into_owned()
        } else {
            rel.clone()
        };
        if matcher.is_match(&candidate) {
            if matches.len() >= MAX_GLOB_RESULTS {
                truncated = true;
                break;
            }
            matches.push(rel);
        }
    }

    matches.sort();
    let count = matches.len();
    let mut content = if matches.is_empty() {
        format!("No files matched `{pattern}`.")
    } else {
        matches.join("\n")
    };
    if truncated {
        content.push_str(&format!("\n... [capped at {MAX_GLOB_RESULTS} files]"));
    }

    ToolOutput::ok(content, format!("glob `{pattern}` ({count} files)"))
}

/// Execute `grep`: regex search across text files under `cwd` (or `path`).
pub fn grep_files(ctx: &ToolContext, args: &JsonValue) -> ToolOutput {
    let Some(pattern) = args.get("pattern").and_then(JsonValue::as_str) else {
        return ToolOutput::err("missing required string argument `pattern`");
    };
    let case_insensitive = args
        .get("case_insensitive")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let re = match RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .build()
    {
        Ok(r) => r,
        Err(e) => return ToolOutput::err(format!("invalid regex `{pattern}`: {e}")),
    };

    let glob_filter = match args.get("glob").and_then(JsonValue::as_str) {
        Some(g) => match glob_to_regex(g) {
            Ok(r) => Some((r, !g.contains('/') && !g.contains('\\'))),
            Err(e) => return ToolOutput::err(format!("invalid glob `{g}`: {e}")),
        },
        None => None,
    };

    let root = match args.get("path").and_then(JsonValue::as_str) {
        Some(sub) => {
            if !is_safe_local_target(Path::new(sub)) {
                return ToolOutput::err("refusing non-local or network path");
            }
            resolve_against_cwd(&ctx.cwd, Path::new(sub))
        }
        None => ctx.cwd.clone(),
    };

    let mut lines_out = Vec::new();
    let mut truncated = false;

    let walker = WalkBuilder::new(&root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|e| e.file_name() != ".git")
        .build();

    'walk: for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");

        if let Some((ref gre, base_only)) = glob_filter {
            let cand = if base_only {
                entry.file_name().to_string_lossy().into_owned()
            } else {
                rel.clone()
            };
            if !gre.is_match(&cand) {
                continue;
            }
        }

        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() > MAX_GREP_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes[..bytes.len().min(4096)].contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };

        for (idx, line) in text.lines().enumerate() {
            if re.is_match(line) {
                if lines_out.len() >= MAX_GREP_MATCHES {
                    truncated = true;
                    break 'walk;
                }
                let clipped: String = line.chars().take(MAX_LINE_CHARS).collect();
                lines_out.push(format!("{rel}:{}:{clipped}", idx + 1));
            }
        }
    }

    let count = lines_out.len();
    let mut content = if lines_out.is_empty() {
        format!("No matches for `{pattern}`.")
    } else {
        lines_out.join("\n")
    };
    if truncated {
        content.push_str(&format!("\n... [capped at {MAX_GREP_MATCHES} matches]"));
    }

    ToolOutput::ok(content, format!("grep `{pattern}` ({count} matches)"))
}
