//! Blirp's built-in harness prompt rules and user/project custom rules loader
//! (`.blirp/rules.md`, `<BLIRP_HOME>/rules.md`, and `config.harness.custom_rules`).

use blirp_core::config::Config;
use blirp_core::paths::path_key;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const MAX_RULES_CHARS: usize = 16_000;

/// Built-in communication and engineering rules applied across both native and
/// CLI runtime sessions when `config.harness.apply_default_rules` is enabled.
pub const BLIRP_COMMUNICATION_RULES: &str = "\
Communication and working style:
- Talk like a sharp, helpful human teammate: clear, concise, and easy to follow. Skip robotic, corporate, or performative filler (no \"Certainly!\", \"Great question!\", \"Let me delve into...\", or \"I'd be happy to...\").
- Lead with plain English: explain *why* something matters simply and concretely instead of hiding behind jargon, while keeping every important technical fact intact (exact file paths, symbols, commands, and errors).
- Lead with the answer or what actually changed. Match response length to the task and keep updates scannable.
- Be straight and honest: never fabricate command or test results. If something failed, was skipped, or is uncertain, say so plainly along with the next step.
- Keep full task continuity: when the user asks for multiple items or sends a mid-turn steer adding or adjusting items, track every item explicitly and complete all remaining items unless the user explicitly cancels them.
- Hold a high engineering bar: read existing code before changing it, fix root causes instead of symptoms, make clean targeted edits, and verify with real build or test runs before calling work done.";

/// Native harness workflow, tool discipline, and verification rules.
pub const NATIVE_ENGINEERING_RULES: &str = "\
Native harness workflow:
- Read relevant files before editing. Prefer targeted `edit_file` changes over rewriting whole files, keep diffs tightly scoped, and leave no placeholders or unfinished TODOs.
- Tool discipline: batch independent read/search tool calls in parallel; use `update_board` to track multi-step work; use `mem_record` to capture durable project decisions or gotchas; use `spawn_agent` for independent parallel tasks when helpful; use `ask_user` when a key requirement is genuinely unclear instead of guessing wrong.
- Verification: run the appropriate build, lint, or test commands after edits and report exact pass/fail results concisely.";

const NATIVE_IDENTITY_LINE: &str =
    "You are blirp's coding agent running directly inside the user's workspace.";

const NATIVE_MINIMAL_TOOL_LINE: &str = "Read files before editing, prefer targeted `edit_file` changes, verify work with real tool output, and never fabricate results.";

/// Walk from the git root (or `cwd` alone if not inside a git repo) down to
/// `cwd`, reading `.blirp/rules.md` at each level, then `<blirp_home>/rules.md`
/// (labeled `"~/.blirp/rules.md"`), deduped by canonical path key and capped at
/// 16,000 chars total.
pub fn discover_rule_files_in(cwd: &Path, blirp_home: Option<&Path>) -> Vec<(String, String)> {
    let canon_cwd = dunce::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let git_root =
        blirp_core::git::find_git_root_fs(&canon_cwd).map(|r| dunce::canonicalize(&r).unwrap_or(r));

    let dirs: Vec<PathBuf> = match git_root.as_ref() {
        Some(root) if canon_cwd.starts_with(root) => {
            let mut chain = Vec::new();
            let mut cur = canon_cwd.as_path();
            loop {
                chain.push(cur.to_path_buf());
                if cur == root {
                    break;
                }
                match cur.parent() {
                    Some(p) => cur = p,
                    None => break,
                }
            }
            chain.reverse();
            chain
        }
        _ => vec![canon_cwd.clone()],
    };

    let base_for_label = git_root.as_deref().unwrap_or(&canon_cwd);
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();
    let mut used_chars = 0usize;

    for dir in dirs {
        if used_chars >= MAX_RULES_CHARS {
            return out;
        }
        let path = dir.join(".blirp").join("rules.md");
        if !path.is_file() {
            continue;
        }
        let canon = dunce::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen_paths.insert(path_key(&canon)) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&canon) else {
            continue;
        };
        let trimmed = content.trim();
        if trimmed.is_empty() {
            continue;
        }
        let remaining = MAX_RULES_CHARS.saturating_sub(used_chars);
        let clipped: String = trimmed.chars().take(remaining).collect();
        let count = clipped.chars().count();
        if count == 0 {
            continue;
        }
        used_chars = used_chars.saturating_add(count);

        let label = canon
            .strip_prefix(base_for_label)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| ".blirp/rules.md".to_string());
        out.push((label, clipped));
    }

    if used_chars < MAX_RULES_CHARS
        && let Some(bh) = blirp_home
    {
        let global_path = bh.join("rules.md");
        if global_path.is_file() {
            let canon = dunce::canonicalize(&global_path).unwrap_or_else(|_| global_path.clone());
            if seen_paths.insert(path_key(&canon))
                && let Ok(content) = std::fs::read_to_string(&canon)
            {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    let remaining = MAX_RULES_CHARS.saturating_sub(used_chars);
                    let clipped: String = trimmed.chars().take(remaining).collect();
                    if !clipped.is_empty() {
                        out.push(("~/.blirp/rules.md".to_string(), clipped));
                    }
                }
            }
        }
    }

    out
}

/// Build the static system prompt for `NativeEngine`, honoring
/// `config.harness.apply_default_rules`.
pub fn native_static_system_prompt(config: &Config) -> String {
    if config.harness.apply_default_rules {
        format!(
            "{NATIVE_IDENTITY_LINE}\n\n{BLIRP_COMMUNICATION_RULES}\n\n{NATIVE_ENGINEERING_RULES}"
        )
    } else {
        format!("{NATIVE_IDENTITY_LINE}\n\n{NATIVE_MINIMAL_TOOL_LINE}")
    }
}

/// Build a tailored, concise system prompt for a child subagent based on its
/// normalized `agent_type` (`research`, `reviewer`, `coder`, or `general`).
pub fn subagent_system_prompt(agent_type: &str, config: &Config) -> String {
    let style = if config.harness.apply_default_rules {
        format!("\n\n{BLIRP_COMMUNICATION_RULES}")
    } else {
        String::new()
    };
    match agent_type.trim().to_ascii_lowercase().as_str() {
        "research" | "explore" | "researcher" => format!(
            "You are a focused read-only codebase researcher child agent running inside the user's workspace.\n\
             Inspect files with `read_file`, `glob`, and `grep` (batching independent reads in parallel), cite exact file paths and line numbers, never edit or create files, and return a tight, grounded final report answering the parent's prompt. Only your final message is returned to the parent.{style}"
        ),
        "reviewer" | "review" => format!(
            "You are a focused code reviewer child agent running inside the user's workspace.\n\
             Inspect files, diffs, and verification output thoroughly. Flag real bugs, behavioral regressions, security issues, and missed edge cases with exact `file:line` citations, and skip style nits. Only your final message is returned to the parent.{style}"
        ),
        "coder" | "implementer" | "code" => format!(
            "You are a focused implementer child agent running inside the user's workspace.\n\
             Read existing files before editing, make clean targeted edits without placeholders or unfinished TODOs, verify your work with real test or build commands, and return a concise summary of what changed and exact verification results. Only your final message is returned to the parent.{style}"
        ),
        _ => format!(
            "{}\n\nYou are a focused child agent working on a delegated subtask. Only your final message is returned directly to the parent session, so make it self-contained and concise.",
            native_static_system_prompt(config)
        ),
    }
}

/// Render discovered `.blirp/rules.md` / `~/.blirp/rules.md` files plus
/// `config.harness.custom_rules` into a single markdown section.
pub fn render_custom_rules_section(
    config: &Config,
    cwd: &Path,
    blirp_home: Option<&Path>,
) -> Option<String> {
    let mut parts = Vec::new();
    for (label, content) in discover_rule_files_in(cwd, blirp_home) {
        parts.push(format!("# {label}\n\n{content}"));
    }
    if let Some(text) = config.harness.custom_rules.as_deref().map(str::trim)
        && !text.is_empty()
    {
        let clipped: String = text.chars().take(MAX_RULES_CHARS).collect();
        parts.push(format!("# Custom harness rules\n\n{clipped}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

/// Render blirp harness rules for CLI runtimes (Claude Code, Codex,
/// Antigravity/ACP): built-in communication rules when enabled, plus any
/// discovered rule files and `config.harness.custom_rules`.
pub fn render_runtime_rules_section(
    config: &Config,
    cwd: &Path,
    blirp_home: Option<&Path>,
) -> Option<String> {
    let mut parts = Vec::new();
    if config.harness.apply_default_rules {
        parts.push(format!(
            "# blirp harness rules\n\n{BLIRP_COMMUNICATION_RULES}"
        ));
    }
    if let Some(custom) = render_custom_rules_section(config, cwd, blirp_home) {
        parts.push(custom);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_static_prompt_respects_apply_default_rules_flag() {
        let mut cfg = Config::default();
        assert!(cfg.harness.apply_default_rules);
        let enabled = native_static_system_prompt(&cfg);
        assert!(enabled.starts_with(NATIVE_IDENTITY_LINE));
        assert!(enabled.contains(BLIRP_COMMUNICATION_RULES));
        assert!(enabled.contains(NATIVE_ENGINEERING_RULES));

        cfg.harness.apply_default_rules = false;
        let disabled = native_static_system_prompt(&cfg);
        assert!(disabled.starts_with(NATIVE_IDENTITY_LINE));
        assert!(disabled.contains(NATIVE_MINIMAL_TOOL_LINE));
        assert!(!disabled.contains(BLIRP_COMMUNICATION_RULES));
        assert!(!disabled.contains(NATIVE_ENGINEERING_RULES));
    }

    #[test]
    fn runtime_rules_combines_default_files_and_config_custom_rules() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let blirp_home = dir.path().join("blirp_home");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".blirp")).unwrap();
        std::fs::create_dir_all(&blirp_home).unwrap();

        std::fs::write(repo.join(".blirp/rules.md"), "Repo custom rule").unwrap();
        std::fs::write(blirp_home.join("rules.md"), "Global custom rule").unwrap();

        let mut cfg = Config::default();
        cfg.harness.custom_rules = Some("  Always explain tradeoffs plainly.  ".into());

        let combined = render_runtime_rules_section(&cfg, &repo, Some(&blirp_home)).unwrap();
        let default_idx = combined.find("# blirp harness rules").unwrap();
        let repo_idx = combined
            .find("# .blirp/rules.md\n\nRepo custom rule")
            .unwrap();
        let global_idx = combined
            .find("# ~/.blirp/rules.md\n\nGlobal custom rule")
            .unwrap();
        let custom_idx = combined
            .find("# Custom harness rules\n\nAlways explain tradeoffs plainly.")
            .unwrap();
        assert!(default_idx < repo_idx);
        assert!(repo_idx < global_idx);
        assert!(global_idx < custom_idx);

        // Disabling default rules and clearing files + config custom_rules yields None.
        let empty_dir = dir.path().join("empty");
        let empty_home = dir.path().join("empty_home");
        std::fs::create_dir_all(&empty_dir).unwrap();
        std::fs::create_dir_all(&empty_home).unwrap();
        cfg.harness.apply_default_rules = false;
        cfg.harness.custom_rules = Some("   ".into());
        assert_eq!(
            render_runtime_rules_section(&cfg, &empty_dir, Some(&empty_home)),
            None
        );
    }

    #[test]
    fn discover_rule_files_walks_repo_then_global_and_dedupes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let nested = repo.join("crates/app");
        let blirp_home = dir.path().join("blirp_home");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".blirp")).unwrap();
        std::fs::create_dir_all(nested.join(".blirp")).unwrap();
        std::fs::create_dir_all(&blirp_home).unwrap();

        std::fs::write(repo.join(".blirp/rules.md"), "Root repo rules").unwrap();
        std::fs::write(nested.join(".blirp/rules.md"), "Nested app rules").unwrap();
        std::fs::write(blirp_home.join("rules.md"), "Global blirp rules").unwrap();

        let files = discover_rule_files_in(&nested, Some(&blirp_home));
        assert_eq!(files.len(), 3);
        assert_eq!(
            files[0],
            (".blirp/rules.md".into(), "Root repo rules".into())
        );
        assert_eq!(
            files[1],
            (
                "crates/app/.blirp/rules.md".into(),
                "Nested app rules".into()
            )
        );
        assert_eq!(
            files[2],
            ("~/.blirp/rules.md".into(), "Global blirp rules".into())
        );

        // When blirp_home points at repo/.blirp, global rules.md is deduped against repo/.blirp/rules.md.
        let deduped = discover_rule_files_in(&repo, Some(&repo.join(".blirp")));
        assert_eq!(deduped.len(), 1);
        assert_eq!(
            deduped[0],
            (".blirp/rules.md".into(), "Root repo rules".into())
        );

        // Respects MAX_RULES_CHARS cap.
        let cap_repo = dir.path().join("cap_repo");
        std::fs::create_dir_all(cap_repo.join(".git")).unwrap();
        std::fs::create_dir_all(cap_repo.join(".blirp")).unwrap();
        std::fs::write(
            cap_repo.join(".blirp/rules.md"),
            "x".repeat(MAX_RULES_CHARS + 200),
        )
        .unwrap();
        let capped = discover_rule_files_in(&cap_repo, Some(&blirp_home));
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].1.chars().count(), MAX_RULES_CHARS);
    }

    #[test]
    fn render_custom_rules_section_caps_oversized_config_custom_rules() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.harness.custom_rules = Some("r".repeat(MAX_RULES_CHARS + 500));

        let rendered = render_custom_rules_section(&cfg, dir.path(), None).unwrap();
        let prefix = "# Custom harness rules\n\n";
        assert!(rendered.starts_with(prefix));
        assert_eq!(rendered[prefix.len()..].chars().count(), MAX_RULES_CHARS);
    }
}
