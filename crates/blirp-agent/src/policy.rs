//! Tool permission policy engine and interactive approval gate.
//!
//! Enforces [`PermissionMode`] (`Ask`, `AutoEdit`, `Plan`, `Bypass`), checks
//! persisted project/session allowlists in [`Store`], and applies non-bypassable
//! safety guards for sensitive paths (`.git/config`, `BLIRP_HOME`).

use blirp_core::model::{
    ApprovalDecision, PendingApproval, PermissionMode, RiskLevel, ToolCategory,
};
use blirp_core::paths::{Paths, path_key};
use blirp_core::store::Store;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use tokio::sync::oneshot;

/// Return the stricter (lower-privilege) of two [`PermissionMode`] values.
///
/// Privilege order: `Plan < Ask < AutoEdit < Bypass`.
pub fn min_permission_mode(a: PermissionMode, b: PermissionMode) -> PermissionMode {
    fn rank(m: PermissionMode) -> u8 {
        match m {
            PermissionMode::Plan => 0,
            PermissionMode::Ask => 1,
            PermissionMode::AutoEdit => 2,
            PermissionMode::Bypass => 3,
        }
    }
    if rank(a) <= rank(b) { a } else { b }
}

/// Match `text` against a glob `pattern` supporting `*` (any chars), `**` (any
/// chars, with `**/` matching zero or more directories), and `?` (single char).
///
/// Case-sensitive on Unix; case-insensitive (and treating `\` as `/`) on Windows.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let plen = pat.len();
    let tlen = txt.len();

    let mut dp = vec![vec![false; tlen + 1]; plen + 1];
    dp[plen][tlen] = true;

    for p in (0..plen).rev() {
        let is_double_star_slash =
            p + 2 < plen && pat[p] == '*' && pat[p + 1] == '*' && is_glob_sep(pat[p + 2]);

        if is_double_star_slash {
            let mut any_after_sep = false;
            for t in (0..=tlen).rev() {
                if t < tlen && is_glob_sep(txt[t]) && dp[p][t + 1] {
                    any_after_sep = true;
                }
                dp[p][t] = dp[p + 3][t] || any_after_sep;
            }
        } else if pat[p] == '*' {
            for t in (0..=tlen).rev() {
                dp[p][t] = dp[p + 1][t] || (t < tlen && dp[p][t + 1]);
            }
        } else if pat[p] == '?' {
            for t in (0..tlen).rev() {
                dp[p][t] = dp[p + 1][t + 1];
            }
        } else {
            for t in (0..tlen).rev() {
                dp[p][t] = glob_chars_eq(pat[p], txt[t]) && dp[p + 1][t + 1];
            }
        }
    }

    dp[0][0]
}

fn is_glob_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

fn has_shell_metacharacters(cmd: &str) -> bool {
    cmd.contains([';', '&', '|', '`', '>', '<', '\n', '\r']) || cmd.contains("$(")
}

fn glob_chars_eq(a: char, b: char) -> bool {
    #[cfg(windows)]
    {
        let norm = |c: char| {
            if c == '\\' {
                '/'
            } else {
                c.to_ascii_lowercase()
            }
        };
        norm(a) == norm(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Evaluate whether a policy rule matches a tool invocation.
///
/// Supported rule forms:
/// - `tool:<glob>` matches `tool`
/// - `shell:<glob>` matches `run_shell` commands (plus legacy first-token `shell:cargo`)
/// - `edit:<glob>` matches `edit_file` / `write_file` target paths
/// - `mcp:<glob>` matches `mcp__*` tool names
pub fn matches_rule(rule: &str, tool: &str, command_or_path: Option<&str>) -> bool {
    let rule = rule.trim();
    if rule.is_empty() {
        return false;
    }
    if let Some(pat) = rule.strip_prefix("tool:") {
        return glob_match(pat, tool);
    }
    if let Some(pat) = rule.strip_prefix("shell:") {
        if tool != "run_shell" {
            return false;
        }
        let Some(cmd) = command_or_path.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        if glob_match(pat, cmd) {
            return true;
        }
        if !pat.contains([' ', '*', '?'])
            && !has_shell_metacharacters(cmd)
            && let Some(first) = cmd.split_whitespace().next()
        {
            return if cfg!(windows) {
                first.eq_ignore_ascii_case(pat)
            } else {
                first == pat
            };
        }
        return false;
    }
    if let Some(pat) = rule.strip_prefix("edit:") {
        if tool != "edit_file" && tool != "write_file" {
            return false;
        }
        let Some(path_str) = command_or_path.filter(|s| !s.is_empty()) else {
            return false;
        };
        return glob_match(pat, path_str);
    }
    if let Some(pat) = rule.strip_prefix("mcp:") {
        if !tool.starts_with("mcp__") {
            return false;
        }
        if glob_match(pat, tool) {
            return true;
        }
        if !pat.starts_with("mcp__")
            && let Some(rest) = tool.strip_prefix("mcp__")
        {
            return glob_match(pat, rest);
        }
        return false;
    }
    false
}

/// Outcome of evaluating a tool call against [`PolicyEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    Prompt { risk: RiskLevel, reason: String },
    Deny { reason: String },
}

/// Request parameters evaluated by [`PolicyEngine::evaluate`].
#[derive(Debug, Clone)]
pub struct PolicyCheck<'a> {
    pub mode: PermissionMode,
    pub tool: &'a str,
    pub category: ToolCategory,
    pub target_path: Option<&'a Path>,
    pub command: Option<&'a str>,
    pub cwd: &'a Path,
    pub project_id: &'a str,
    pub session_id: &'a str,
}

/// Evaluates whether a tool invocation is allowed, requires user approval, or
/// is blocked under the active [`PermissionMode`].
#[derive(Debug, Clone)]
pub struct PolicyEngine {
    blirp_home: PathBuf,
}

impl PolicyEngine {
    pub fn new(paths: &Paths) -> Self {
        Self {
            blirp_home: normalize_lexical(paths.home()),
        }
    }

    /// Build a canonical allowlist rule string for persisting `AllowSession` /
    /// `AllowProject` approvals.
    pub fn allow_pattern(tool: &str, command_or_path: Option<&str>) -> String {
        if tool == "run_shell"
            && let Some(cmd) = command_or_path
            && let Some(first) = cmd.split_whitespace().next()
        {
            return format!("shell:{first}");
        }
        format!("tool:{tool}")
    }

    /// Persist an allow rule for `AllowSession` or `AllowProject`.
    pub fn record_allow(
        store: &Store,
        decision: ApprovalDecision,
        project_id: &str,
        session_id: &str,
        tool: &str,
        command_or_path: Option<&str>,
    ) {
        let scope = match decision {
            ApprovalDecision::AllowSession => format!("session:{session_id}"),
            ApprovalDecision::AllowProject => format!("project:{project_id}"),
            ApprovalDecision::AllowOnce | ApprovalDecision::Deny => return,
        };
        let pattern = Self::allow_pattern(tool, command_or_path);
        if let Err(e) = store.add_harness_allow_rule(&scope, &pattern) {
            tracing::warn!(error = %e, %scope, %pattern, "failed to persist harness allow rule");
        }
    }

    /// Evaluate a tool invocation against hard safety guards, permission mode,
    /// workspace boundary, and persisted allowlists.
    pub fn evaluate(&self, store: &Store, req: &PolicyCheck<'_>) -> PolicyDecision {
        self.evaluate_with_rules(store, req, &[], &[])
    }

    /// Evaluate a tool invocation against hard safety guards, configured deny/allow
    /// glob rules, permission mode, workspace boundary, and persisted allowlists.
    pub fn evaluate_with_rules(
        &self,
        store: &Store,
        req: &PolicyCheck<'_>,
        allow_rules: &[String],
        deny_rules: &[String],
    ) -> PolicyDecision {
        let is_mutating = matches!(
            req.category,
            ToolCategory::Edit | ToolCategory::Shell | ToolCategory::Mcp | ToolCategory::Agent
        );

        // Hard safety guards FIRST: never silently write inside `.git/config`,
        // `.git/hooks`, or `BLIRP_HOME`, even under `Bypass` or allow rules.
        if is_mutating {
            if let Some(target) = req.target_path {
                let resolved = resolve_against_cwd(req.cwd, target);
                if is_protected_git_path(&resolved) {
                    return PolicyDecision::Prompt {
                        risk: RiskLevel::High,
                        reason: format!(
                            "Refusing silent write to protected git metadata path: {}",
                            resolved.display()
                        ),
                    };
                }
                if self.is_protected_blirp_home_path(&resolved) {
                    return PolicyDecision::Prompt {
                        risk: RiskLevel::High,
                        reason: format!(
                            "Refusing silent write inside BLIRP_HOME: {}",
                            resolved.display()
                        ),
                    };
                }
            }

            // Also guard shell commands touching `.git/hooks`, `.git/config`, or `BLIRP_HOME`.
            if let Some(cmd) = req.command {
                let lower = cmd.to_ascii_lowercase();
                // Unconditional: git hooks (code execution) and BLIRP_HOME secrets / traversal
                // escapes are guarded even for read-only commands and even in Bypass.
                if lower.contains(".git/hooks")
                    || lower.contains(".git\\hooks")
                    || self.command_references_blirp_secrets(&lower)
                {
                    return PolicyDecision::Prompt {
                        risk: RiskLevel::High,
                        reason:
                            "Shell command references protected path (.git/config or BLIRP_HOME)."
                                .into(),
                    };
                }
                let touches_protected = lower.contains(".git/config")
                    || lower.contains(".git\\config")
                    || self.command_references_protected_blirp_home(&lower);
                if touches_protected {
                    if req.mode == PermissionMode::Bypass {
                        // Bypass: read-only inspection (ls, cat config.toml, read-only sqlite)
                        // clears the guard; only obvious mutation still prompts.
                        if command_looks_mutating_shell(&lower) {
                            return PolicyDecision::Prompt {
                                risk: RiskLevel::High,
                                reason: "Shell command mutates protected path (.git/config or BLIRP_HOME)."
                                    .into(),
                            };
                        }
                    } else {
                        return PolicyDecision::Prompt {
                            risk: RiskLevel::High,
                            reason:
                                "Shell command references protected path (.git/config or BLIRP_HOME)."
                                    .into(),
                        };
                    }
                }
            }
        }

        // Configured deny rules are enforced before allow rules, AutoEdit, and Bypass.
        for rule in deny_rules {
            if rule_matches_req(rule, req) {
                return PolicyDecision::Deny {
                    reason: format!("Blocked by deny rule `{rule}`"),
                };
            }
        }

        // Read-only & plan-board tools are always allowed (unless blocked by a deny rule above).
        if !is_mutating {
            return PolicyDecision::Allow;
        }

        // Plan mode forbids all mutating actions.
        if req.mode == PermissionMode::Plan {
            return PolicyDecision::Deny {
                reason: format!(
                    "Permission mode is Plan (read-only); mutating tool `{}` is blocked.",
                    req.tool
                ),
            };
        }

        // Bypass allows everything that cleared the hard safety guards and deny rules.
        if req.mode == PermissionMode::Bypass {
            return PolicyDecision::Allow;
        }

        // Check outside-workspace boundary for file edits.
        let outside_cwd = req
            .target_path
            .is_some_and(|p| !is_within_dir(req.cwd, &resolve_against_cwd(req.cwd, p)));

        // AutoEdit silently approves file edits strictly inside `cwd`, but escalates
        // writes outside `cwd` to an explicit user prompt.
        if req.mode == PermissionMode::AutoEdit && req.category == ToolCategory::Edit {
            if outside_cwd {
                return PolicyDecision::Prompt {
                    risk: RiskLevel::High,
                    reason: "Edit targets a file outside the session working directory.".into(),
                };
            }
            return PolicyDecision::Allow;
        }

        // Check configured allow_rules and persisted session/project allowlists
        // (never overriding outside-cwd edits).
        if !outside_cwd {
            if allow_rules.iter().any(|rule| rule_matches_req(rule, req)) {
                return PolicyDecision::Allow;
            }
            if is_allowlisted(store, req) {
                return PolicyDecision::Allow;
            }
        }

        let risk = match req.category {
            ToolCategory::Edit if outside_cwd => RiskLevel::High,
            ToolCategory::Edit => RiskLevel::Medium,
            ToolCategory::Shell => RiskLevel::High,
            ToolCategory::Mcp | ToolCategory::Agent => RiskLevel::Medium,
            _ => RiskLevel::Low,
        };
        let reason = if outside_cwd {
            "Edit targets a file outside the session working directory.".into()
        } else {
            format!(
                "Tool `{}` requires approval in {} mode.",
                req.tool, req.mode
            )
        };
        PolicyDecision::Prompt { risk, reason }
    }

    fn is_protected_blirp_home_path(&self, path: &Path) -> bool {
        if !is_within_dir(&self.blirp_home, path) {
            return false;
        }
        // Session worktrees and folderless-project workspaces hold user repos, not blirp internals.
        !is_within_dir(&self.blirp_home.join("workspaces"), path)
            && !is_within_dir(&self.blirp_home.join("worktrees"), path)
    }

    fn is_exempt_blirp_tail(tail: &str) -> bool {
        if tail.contains("..") {
            return false;
        }
        let exempt_rest = tail
            .strip_prefix("/workspaces")
            .or_else(|| tail.strip_prefix("\\workspaces"))
            .or_else(|| tail.strip_prefix("/worktrees"))
            .or_else(|| tail.strip_prefix("\\worktrees"));
        exempt_rest
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
    }

    fn command_references_protected_blirp_home(&self, cmd_lower: &str) -> bool {
        self.blirp_home_tails(cmd_lower)
            .iter()
            .any(|tail| !Self::is_exempt_blirp_tail(tail))
    }

    /// True when a shell command reaches BLIRP_HOME secrets (`runtime.json`,
    /// `identity.key`, `secrets/`, `tls/`), escapes via `..`, changes directory
    /// into protected BLIRP_HOME, globs/short-names directly under BLIRP_HOME,
    /// or recursively reads the BLIRP_HOME root. Guarded even for read-only commands.
    fn command_references_blirp_secrets(&self, cmd_lower: &str) -> bool {
        const SECRET_ENTRIES: [&str; 4] = ["runtime.json", "identity.key", "secrets", "tls"];
        const SECRET_MENTIONS: [&str; 10] = [
            "identity.key",
            "runtime.json",
            "/secrets",
            "\\secrets",
            "'secrets'",
            "\"secrets\"",
            "/tls",
            "\\tls",
            "'tls'",
            "\"tls\"",
        ];
        const DIR_CHANGE_CMDS: [&str; 5] = ["cd", "pushd", "set-location", "sl", "chdir"];
        const RECURSIVE_CMDS: [&str; 3] = ["find", "fd", "walk"];
        const RECURSIVE_HINTS: [&str; 16] = [
            " -r",
            "--recursive",
            "-recurse",
            " /s",
            "rg ",
            "grep ",
            "findstr",
            "tar ",
            "zip",
            "7z",
            "robocopy",
            "xcopy",
            "os.walk",
            "rglob",
            "walk(",
            "walkdir",
        ];

        let tails = self.blirp_home_tails(cmd_lower);
        if tails.is_empty() {
            return false;
        }

        // Any `..` or explicit secret filename/dir anywhere alongside a BLIRP_HOME
        // reference (e.g. `cd <BLIRP_HOME> && cat identity.key`, `cd <BLIRP_HOME>/logs &&
        // cat ../identity.key`, or `os.path.join('<BLIRP_HOME>', 'identity.key')`).
        if cmd_lower.contains("..") || SECRET_MENTIONS.iter().any(|m| cmd_lower.contains(m)) {
            return true;
        }

        let cmd_words = shell_command_names(cmd_lower);
        let references_protected = tails.iter().any(|tail| !Self::is_exempt_blirp_tail(tail));
        if references_protected
            && cmd_words
                .iter()
                .any(|cmd| DIR_CHANGE_CMDS.contains(&cmd.as_str()))
        {
            return true;
        }

        let has_recursive = RECURSIVE_HINTS.iter().any(|h| cmd_lower.contains(h))
            || cmd_words
                .iter()
                .any(|cmd| RECURSIVE_CMDS.contains(&cmd.as_str()));

        tails.iter().any(|tail| {
            let normalized = tail.replace('\\', "/");
            // Nested quoting (`-Command "... 'home/x' -File"`) can carry the tail past the
            // path; cut the first component at whitespace/quotes.
            let first = normalized
                .split('/')
                .find(|seg| !seg.is_empty() && *seg != ".")
                .map(|seg| seg.split([' ', '\t', '\'', '"']).next().unwrap_or(""))
                .filter(|seg| !seg.is_empty());
            match first {
                Some(seg) => {
                    // Directories match exactly (`secrets`, `tls`); files also match
                    // suffixed copies (`runtime.json.bak`).
                    SECRET_ENTRIES
                        .iter()
                        .any(|s| seg == *s || (s.contains('.') && seg.starts_with(s)))
                        // Wildcards / 8.3 short names directly under BLIRP_HOME may expand to secrets.
                        // (`?` only when it is not a URI query like `blirp.db?mode=ro`).
                        || seg.contains(['*', '[', '~'])
                        || (seg.contains('?') && !seg.contains('='))
                }
                // BLIRP_HOME root itself: listing is fine, recursive reads expose secrets.
                None => has_recursive,
            }
        })
    }

    /// Collect the (quote-stripped, lowercase) path tail following every reference to
    /// BLIRP_HOME (native and slash-swapped spellings) within the same shell word.
    fn blirp_home_tails(&self, cmd_lower: &str) -> Vec<String> {
        let mut tails = Vec::new();
        let native = self.blirp_home.to_string_lossy().to_ascii_lowercase();
        let native = native.trim_end_matches(['/', '\\']);
        if native.is_empty() {
            return tails;
        }
        let swapped: String = native
            .chars()
            .map(|c| match c {
                '/' => '\\',
                '\\' => '/',
                other => other,
            })
            .collect();

        let mut variants = Vec::with_capacity(2);
        variants.push(native);
        if swapped != native {
            variants.push(swapped.as_str());
        }

        let is_shell_sep = |c: char| {
            matches!(
                c,
                ' ' | '\t' | '\r' | '\n' | ';' | '|' | '&' | ')' | '(' | '>' | '<' | '`'
            )
        };

        for pat in variants {
            let mut offset = 0;
            while let Some(rel_idx) = cmd_lower[offset..].find(pat) {
                let idx = offset + rel_idx;
                let after = idx + pat.len();
                offset = after;

                // Determine the active quote state at `idx` so quoted spaces and adjacent
                // quote-concatenated segments (e.g. `"home/workspaces""/../config.toml"`) stay
                // inside the same shell word.
                let mut quote: Option<char> = None;
                for c in cmd_lower[..idx].chars() {
                    match quote {
                        Some(q) if c == q => quote = None,
                        None if c == '"' || c == '\'' => quote = Some(c),
                        _ => {}
                    }
                }

                // Collect the remainder of this shell word after `pat`, stripping quotes.
                let mut unquoted_tail = String::new();
                for c in cmd_lower[after..].chars() {
                    match quote {
                        Some(q) if c == q => {
                            quote = None;
                        }
                        Some(_) => {
                            unquoted_tail.push(c);
                        }
                        None if c == '"' || c == '\'' => {
                            quote = Some(c);
                        }
                        None if is_shell_sep(c) => break,
                        None => unquoted_tail.push(c),
                    }
                }

                tails.push(unquoted_tail);
            }
        }
        tails
    }
}

/// True when a policy prompt `reason` came from a non-bypassable hard safety guard
/// (protected path writes or shell commands touching `.git`/`BLIRP_HOME`).
pub fn is_hard_guard_reason(reason: &str) -> bool {
    reason.starts_with("Refusing silent write")
        || reason.starts_with("Shell command references protected path")
        || reason.starts_with("Shell command mutates protected path")
}

/// Heuristic: does a (lowercased) shell command show obvious write/mutation intent?
///
/// Deliberately conservative — false positives only cost a prompt. Detects output
/// redirection, mutating commands in command position (including inside quoted
/// `-Command "..."` / `bash -c '...'` bodies), in-place editors, writable sqlite, and
/// interpreter one-liners that call write/delete APIs.
fn command_looks_mutating_shell(cmd_lower: &str) -> bool {
    if has_output_redirect(cmd_lower) {
        return true;
    }

    const MUTATING_CMDS: &[&str] = &[
        "rm",
        "rmdir",
        "del",
        "erase",
        "rd",
        "mv",
        "move",
        "ren",
        "rename",
        "cp",
        "copy",
        "xcopy",
        "robocopy",
        "touch",
        "mkdir",
        "md",
        "truncate",
        "chmod",
        "chown",
        "ln",
        "mklink",
        "dd",
        "install",
        "tee",
        "unlink",
        "shred",
        "patch",
        "rsync",
        "remove-item",
        "move-item",
        "copy-item",
        "rename-item",
        "new-item",
        "set-content",
        "add-content",
        "clear-content",
        "out-file",
        "set-itemproperty",
        "ri",
        "mi",
        "cpi",
        "rni",
        "ni",
        "sc",
        "ac",
        "clc",
    ];
    // Words that run their argument as a command (`sudo rm`, `xargs rm`, `cmd /c del`).
    const WRAPPERS: &[&str] = &[
        "sudo", "xargs", "env", "nohup", "time", "nice", "exec", "command", "call", "start", "cmd",
        "sh", "bash", "zsh",
    ];
    const INTERPRETERS: &[&str] = &[
        "python",
        "python3",
        "py",
        "node",
        "deno",
        "bun",
        "ruby",
        "perl",
        "powershell",
        "pwsh",
    ];
    const SQL_WRITE_KEYWORDS: &[&str] = &[
        "insert ", "update ", "delete ", "drop ", "alter ", "create ", "replace ", "attach ",
        "vacuum", "pragma ",
    ];
    const WRITE_APIS: &[&str] = &[
        ".write(",
        "write_text",
        "write_bytes",
        "unlink",
        "remove(",
        "rmtree",
        "rename(",
        "writefile",
        "appendfile",
        "rmsync",
        "rmdir",
        "mkdir",
        "copyfile",
        "copytree",
        "shutil.move",
        "os.system",
        "subprocess",
        "child_process",
        "execsync",
        "spawnsync",
        "mode=rw",
        "delete from",
        "update ",
        "insert into",
        "drop table",
        "create table",
        "alter table",
        "replace into",
        "vacuum",
        "executescript",
        "writeall",
        "appendall",
        "::delete(",
        "::move(",
        "::copy(",
        "::create(",
    ];
    const OPEN_WRITE_MODES: &[&str] = &[
        "w", "wb", "wt", "w+", "wb+", "w+b", "a", "ab", "at", "a+", "ab+", "a+b", "x", "xb", "x+",
        "r+", "rb+", "r+b",
    ];

    let words = shell_words(cmd_lower);
    let mut command_pos = true;
    let mut active_wrapper: Option<&str> = None;
    let mut skip_next_arg = false;
    for (i, (word, starts_segment)) in words.iter().enumerate() {
        if *starts_segment {
            active_wrapper = None;
            skip_next_arg = false;
        } else if skip_next_arg {
            skip_next_arg = false;
            command_pos = true;
            continue;
        }
        let at_cmd = *starts_segment || command_pos;
        command_pos = false;
        if !at_cmd {
            continue;
        }

        // Preserve command position across wrapper flags/options (e.g. `sudo -u root rm`,
        // `cmd /d /c del`, `powershell -NoProfile -Command Remove-Item`).
        if let Some(wrapper) = active_wrapper
            && (word.starts_with('-') || (wrapper == "cmd" && is_cmd_flag(word)))
        {
            if wrapper_flag_takes_value(wrapper, word) {
                skip_next_arg = true;
            }
            command_pos = true;
            continue;
        }
        // Preserve command position across inline env assignments (`FOO=1 rm`, `env FOO=1 rm`).
        if is_env_assignment(word) {
            command_pos = true;
            continue;
        }

        active_wrapper = None;
        let base = normalize_cmd_base(word);

        if WRAPPERS.contains(&base) {
            active_wrapper = Some(base);
            command_pos = true;
            continue;
        }
        if MUTATING_CMDS.contains(&base) {
            return true;
        }
        let rest = &words[i + 1..];
        let rest_until_segment = || {
            rest.iter()
                .take_while(|(_, seg)| !*seg)
                .map(|(w, _)| w.as_str())
        };
        match base {
            "git" if rest_until_segment().any(|w| w == "config") => return true,
            "sed" | "perl"
                if rest_until_segment().any(|w| w.starts_with("-i") || w == "--in-place") =>
            {
                return true;
            }
            "find"
                if rest_until_segment()
                    .any(|w| matches!(w, "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir")) =>
            {
                return true;
            }
            "sqlite3" => {
                let has_write_sql = SQL_WRITE_KEYWORDS.iter().any(|kw| cmd_lower.contains(kw))
                    || WRITE_APIS.iter().any(|m| cmd_lower.contains(m));
                let has_readonly_flag = rest_until_segment().any(|w| w == "-readonly");
                let has_ro_uri = rest
                    .iter()
                    .any(|(w, _)| w.starts_with("file:") && w.contains("mode=ro"));
                if has_write_sql || !(has_readonly_flag || has_ro_uri) {
                    return true;
                }
            }
            "curl" | "wget" | "invoke-webrequest" | "iwr"
                if rest_until_segment().any(|w| {
                    w == "-o"
                        || w.starts_with("--output")
                        || w == "-outfile"
                        || w.starts_with("-o=")
                }) =>
            {
                return true;
            }
            _ => {}
        }
        if INTERPRETERS.contains(&base) {
            if WRITE_APIS.iter().any(|m| cmd_lower.contains(m)) {
                return true;
            }
            if opens_for_write(cmd_lower, OPEN_WRITE_MODES) {
                return true;
            }
            // `powershell -NoProfile -Command ...` / `python -c ...`: keep scanning inner words.
            active_wrapper = Some(base);
            command_pos = true;
        }
    }
    false
}

fn normalize_cmd_base(word: &str) -> &str {
    let base = word
        .trim_start_matches('@')
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(word);
    base.strip_suffix(".exe").unwrap_or(base)
}

fn is_env_assignment(word: &str) -> bool {
    let Some((key, _)) = word.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !key.as_bytes()[0].is_ascii_digit()
}

fn is_cmd_flag(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.first() == Some(&b'/')
        && ((bytes.len() == 2 && bytes[1].is_ascii_alphabetic())
            || word.starts_with("/v:")
            || word.starts_with("/e:")
            || word.starts_with("/f:"))
}

fn wrapper_flag_takes_value(wrapper: &str, flag: &str) -> bool {
    if flag.contains('=') {
        return false;
    }
    match wrapper {
        "sudo" => matches!(
            flag,
            "-u" | "-g"
                | "-h"
                | "-p"
                | "-r"
                | "-t"
                | "-c"
                | "-d"
                | "--user"
                | "--group"
                | "--chdir"
        ),
        "env" => matches!(flag, "-u" | "-c" | "-s" | "--unset" | "--chdir"),
        "nice" => matches!(flag, "-n" | "--adjustment"),
        "xargs" => matches!(
            flag,
            "-n" | "-l"
                | "-p"
                | "-i"
                | "-d"
                | "-e"
                | "-s"
                | "-a"
                | "--max-args"
                | "--max-procs"
                | "--delimiter"
        ),
        "powershell" | "pwsh" => matches!(
            flag,
            "-executionpolicy"
                | "-ep"
                | "-windowstyle"
                | "-w"
                | "-inputformat"
                | "-outputformat"
                | "-workingdirectory"
                | "-wd"
        ),
        "sh" | "bash" | "zsh" => matches!(flag, "-o" | "+o"),
        _ => false,
    }
}

/// Extract normalized command names appearing in command position across all segments,
/// stepping through common wrappers (`sudo`, `env`, `cmd /c`, `powershell -Command`, etc.).
fn shell_command_names(cmd_lower: &str) -> Vec<String> {
    const WRAPPERS: &[&str] = &[
        "sudo",
        "xargs",
        "env",
        "nohup",
        "time",
        "nice",
        "exec",
        "command",
        "call",
        "start",
        "cmd",
        "sh",
        "bash",
        "zsh",
        "powershell",
        "pwsh",
    ];
    let words = shell_words(cmd_lower);
    let mut out = Vec::new();
    let mut command_pos = true;
    let mut active_wrapper: Option<&str> = None;
    let mut skip_next_arg = false;
    for (word, starts_segment) in &words {
        if *starts_segment {
            active_wrapper = None;
            skip_next_arg = false;
        } else if skip_next_arg {
            skip_next_arg = false;
            command_pos = true;
            continue;
        }
        let at_cmd = *starts_segment || command_pos;
        command_pos = false;
        if !at_cmd {
            continue;
        }
        if let Some(wrapper) = active_wrapper
            && (word.starts_with('-') || (wrapper == "cmd" && is_cmd_flag(word)))
        {
            if wrapper_flag_takes_value(wrapper, word) {
                skip_next_arg = true;
            }
            command_pos = true;
            continue;
        }
        if is_env_assignment(word) {
            command_pos = true;
            continue;
        }
        active_wrapper = None;
        let base = normalize_cmd_base(word);
        out.push(base.to_string());
        if WRAPPERS.contains(&base) {
            active_wrapper = Some(base);
            command_pos = true;
        }
    }
    out
}

/// Split a shell command into words, flagging words that begin a new command
/// segment (after `;`, `|`, `&`, `(`, `{`, newline, backtick, or an opening quote).
fn shell_words(cmd: &str) -> Vec<(String, bool)> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut cur_starts_segment = true;
    let mut next_starts_segment = true;
    for c in cmd.chars() {
        let is_boundary = matches!(
            c,
            ';' | '|' | '&' | '(' | ')' | '{' | '}' | '\n' | '\r' | '`' | '"' | '\''
        );
        if c.is_whitespace() || is_boundary {
            if !cur.is_empty() {
                words.push((std::mem::take(&mut cur), cur_starts_segment));
            }
            if is_boundary && c != ')' && c != '}' {
                next_starts_segment = true;
            }
            continue;
        }
        if cur.is_empty() {
            cur_starts_segment = next_starts_segment;
            next_starts_segment = false;
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        words.push((cur, cur_starts_segment));
    }
    words
}

/// Detect output redirection (`>`, `>>`, `1>`, `2>`, `&>`, `*>`) to a real file.
/// Ignores `=>`/`->` arrows, `>=`, fd duplication (`2>&1`), and null sinks.
fn has_output_redirect(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'>' {
            i += 1;
            continue;
        }
        let prev = if i > 0 { bytes[i - 1] } else { b' ' };
        let mut j = i + 1;
        if j < bytes.len() && bytes[j] == b'>' {
            j += 1;
        }
        let next_i = j;
        if prev == b'=' || prev == b'-' || prev == b'>' || bytes.get(j) == Some(&b'=') {
            i = next_i;
            continue;
        }
        while j < bytes.len() && bytes[j] == b' ' {
            j += 1;
        }
        let target = &cmd[j..];
        let is_fd_dup = target.strip_prefix('&').is_some_and(|r| {
            let tail = if let Some(after_dash) = r.strip_prefix('-') {
                after_dash
            } else {
                let after_digits = r.trim_start_matches(|c: char| c.is_ascii_digit());
                if after_digits.len() == r.len() {
                    return false;
                }
                after_digits
            };
            tail.is_empty()
                || tail.starts_with([' ', '\t', '\r', '\n', ';', '|', '&', ')', '"', '\''])
        });
        let is_null_sink = is_fd_dup
            || target.starts_with("$null")
            || target.starts_with("/dev/null")
            || target.strip_prefix("nul").is_some_and(|r| {
                r.is_empty() || r.starts_with([' ', ';', '|', '&', ')', '"', '\''])
            });
        if !is_null_sink {
            return true;
        }
        i = next_i;
    }
    false
}

/// True when an `open(` call passes a write/append/create mode literal.
fn opens_for_write(cmd: &str, modes: &[&str]) -> bool {
    let mut offset = 0;
    while let Some(rel) = cmd[offset..].find("open(") {
        let start = offset + rel + "open(".len();
        let args_end = cmd[start..].find(')').map_or(cmd.len(), |e| start + e);
        let args = &cmd[start..args_end];
        if modes
            .iter()
            .any(|m| args.contains(&format!("'{m}'")) || args.contains(&format!("\"{m}\"")))
        {
            return true;
        }
        offset = start;
    }
    false
}

fn rule_matches_req(rule: &str, req: &PolicyCheck<'_>) -> bool {
    let raw_arg = req
        .command
        .or_else(|| req.target_path.and_then(Path::to_str));
    if matches_rule(rule, req.tool, raw_arg) {
        return true;
    }
    // For edit rules, also try matching against the path relative to `cwd` so
    // rules like `edit:src/*.rs` match even when callers pass an absolute path.
    if let Some(target) = req.target_path {
        let resolved = resolve_against_cwd(req.cwd, target);
        let base = dunce::canonicalize(req.cwd).unwrap_or_else(|_| normalize_lexical(req.cwd));
        if let Ok(rel) = resolved.strip_prefix(&base) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if matches_rule(rule, req.tool, Some(&rel_str)) {
                return true;
            }
        }
    }
    false
}

fn is_allowlisted(store: &Store, req: &PolicyCheck<'_>) -> bool {
    for scope in [
        format!("session:{}", req.session_id),
        format!("project:{}", req.project_id),
    ] {
        if let Ok(rules) = store.list_harness_allow_rules(&scope)
            && rules.iter().any(|r| rule_matches_req(r, req))
        {
            return true;
        }
    }
    false
}

/// True if `target` is safe to access on the local machine: either relative
/// (with no NUL bytes) or a local disk absolute path (refusing Windows UNC /
/// network / device paths that leak NTLM credentials).
pub fn is_safe_local_target(target: &Path) -> bool {
    if target.as_os_str().to_string_lossy().contains('\0') {
        return false;
    }
    if target.is_absolute() {
        return blirp_core::paths::is_local_absolute(target);
    }
    #[cfg(windows)]
    {
        // Also reject root-relative `\\server\share` or `\??\...` prefixed paths.
        let s = target.as_os_str().to_string_lossy();
        if s.starts_with("\\\\") || s.starts_with("//") {
            return false;
        }
    }
    true
}

/// Resolve `target` relative to `cwd` and normalize `.` / `..` components.
pub fn resolve_against_cwd(cwd: &Path, target: &Path) -> PathBuf {
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        cwd.join(target)
    };
    let lexical = normalize_lexical(&joined);
    if !is_safe_local_target(&lexical) {
        return lexical;
    }
    canonicalize_deepest_ancestor(&lexical)
}

fn canonicalize_deepest_ancestor(lexical: &Path) -> PathBuf {
    // Canonicalize deepest existing ancestor so symlinks cannot escape checks.
    for ancestor in lexical.ancestors() {
        if let Ok(canon) = dunce::canonicalize(ancestor) {
            return match lexical.strip_prefix(ancestor) {
                Ok(rest) if !rest.as_os_str().is_empty() => canon.join(rest),
                _ => canon,
            };
        }
    }
    lexical.to_path_buf()
}

pub(crate) fn normalize_lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in dunce::simplified(p).components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// True if `candidate` is equal to or inside `dir`.
pub fn is_within_dir(dir: &Path, candidate: &Path) -> bool {
    let base_lex = normalize_lexical(dir);
    let base = if is_safe_local_target(&base_lex) {
        canonicalize_deepest_ancestor(&base_lex)
    } else {
        base_lex
    };
    let cand_lex = normalize_lexical(candidate);
    let cand = if is_safe_local_target(&cand_lex) {
        canonicalize_deepest_ancestor(&cand_lex)
    } else {
        cand_lex
    };
    path_key(&cand).starts_with(path_key(&base))
}

/// True if `path` targets `.git/config` (or `.git/hooks/...`).
pub(crate) fn is_protected_git_path(path: &Path) -> bool {
    let comps: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    for win in comps.windows(2) {
        if win[0] == ".git" && matches!(win[1].as_str(), "config" | "hooks") {
            return true;
        }
    }
    false
}

type ApprovalSender = oneshot::Sender<(ApprovalDecision, Option<String>)>;
type ApprovalEntry = (PendingApproval, ApprovalSender);

/// Per-session gate tracking pending interactive tool approval requests.
#[derive(Debug, Default)]
pub struct ApprovalGate {
    inner: Mutex<HashMap<String, ApprovalEntry>>,
}

impl ApprovalGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a pending approval and return the oneshot receiver awaited by the engine.
    pub fn register(
        &self,
        approval: PendingApproval,
    ) -> oneshot::Receiver<(ApprovalDecision, Option<String>)> {
        let (tx, rx) = oneshot::channel();
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.insert(approval.request_id.clone(), (approval, tx));
        rx
    }

    /// Snapshot all currently pending approvals, oldest first.
    pub fn pending_approvals(&self) -> Vec<PendingApproval> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut list: Vec<PendingApproval> = guard.values().map(|(a, _)| a.clone()).collect();
        list.sort_by_key(|a| a.created_at);
        list
    }

    /// Snapshot currently pending approvals belonging to `session_id`, oldest first.
    pub fn pending_approvals_for_session(&self, session_id: &str) -> Vec<PendingApproval> {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut list: Vec<PendingApproval> = guard
            .values()
            .filter(|(a, _)| a.session_id.as_deref() == Some(session_id))
            .map(|(a, _)| a.clone())
            .collect();
        list.sort_by_key(|a| a.created_at);
        list
    }

    /// Resolve a pending approval by `request_id`. Returns `true` if found.
    pub fn resolve(
        &self,
        request_id: &str,
        decision: ApprovalDecision,
        message: Option<String>,
    ) -> bool {
        let removed = {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.remove(request_id)
        };
        if let Some((_, tx)) = removed {
            let _ = tx.send((decision, message));
            true
        } else {
            false
        }
    }

    /// Deny and release all pending approvals (called on session cancel/stop).
    pub fn cancel_all(&self) {
        let drained: Vec<_> = {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.drain().collect()
        };
        for (_, (_, tx)) in drained {
            let _ = tx.send((ApprovalDecision::Deny, Some("Session cancelled".into())));
        }
    }

    /// Deny and release only pending approvals belonging to `session_id`.
    pub fn cancel_for_session(&self, session_id: &str) {
        let removed: Vec<ApprovalSender> = {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let matching_ids: Vec<String> = guard
                .iter()
                .filter(|(_, (a, _))| a.session_id.as_deref() == Some(session_id))
                .map(|(id, _)| id.clone())
                .collect();
            matching_ids
                .into_iter()
                .filter_map(|id| guard.remove(&id).map(|(_, tx)| tx))
                .collect()
        };
        for tx in removed {
            let _ = tx.send((ApprovalDecision::Deny, Some("Turn cancelled".into())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env() -> (tempfile::TempDir, Paths, Store, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("blirp_home");
        let work = dir.path().join("workspace");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let paths = Paths::at(&home);
        let store = Store::open(&paths.db_file()).unwrap();
        (dir, paths, store, work)
    }

    #[test]
    fn permission_modes_and_boundaries() {
        let (dir, paths, store, work) = test_env();
        let engine = PolicyEngine::new(&paths);
        let inside = work.join("src/lib.rs");
        let outside = dir.path().join("outside.txt");

        // Read tools allowed in every mode including Plan.
        for mode in PermissionMode::ALL {
            let d = engine.evaluate(
                &store,
                &PolicyCheck {
                    mode: *mode,
                    tool: "read_file",
                    category: ToolCategory::Read,
                    target_path: Some(&inside),
                    command: None,
                    cwd: &work,
                    project_id: "p1",
                    session_id: "s1",
                },
            );
            assert_eq!(d, PolicyDecision::Allow);
        }

        // Plan blocks Edit and Shell.
        let plan_edit = engine.evaluate(
            &store,
            &PolicyCheck {
                mode: PermissionMode::Plan,
                tool: "edit_file",
                category: ToolCategory::Edit,
                target_path: Some(&inside),
                command: None,
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
        );
        assert!(matches!(plan_edit, PolicyDecision::Deny { .. }));

        // Ask prompts for inside edit; AutoEdit allows inside edit; AutoEdit prompts outside edit.
        let ask_edit = engine.evaluate(
            &store,
            &PolicyCheck {
                mode: PermissionMode::Ask,
                tool: "edit_file",
                category: ToolCategory::Edit,
                target_path: Some(&inside),
                command: None,
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
        );
        assert!(matches!(ask_edit, PolicyDecision::Prompt { .. }));

        let auto_inside = engine.evaluate(
            &store,
            &PolicyCheck {
                mode: PermissionMode::AutoEdit,
                tool: "edit_file",
                category: ToolCategory::Edit,
                target_path: Some(&inside),
                command: None,
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
        );
        assert_eq!(auto_inside, PolicyDecision::Allow);

        let auto_outside = engine.evaluate(
            &store,
            &PolicyCheck {
                mode: PermissionMode::AutoEdit,
                tool: "edit_file",
                category: ToolCategory::Edit,
                target_path: Some(&outside),
                command: None,
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
        );
        assert!(matches!(
            auto_outside,
            PolicyDecision::Prompt {
                risk: RiskLevel::High,
                ..
            }
        ));

        // Bypass allows normal outside edit & shell.
        let bypass_shell = engine.evaluate(
            &store,
            &PolicyCheck {
                mode: PermissionMode::Bypass,
                tool: "run_shell",
                category: ToolCategory::Shell,
                target_path: None,
                command: Some("cargo test"),
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
        );
        assert_eq!(bypass_shell, PolicyDecision::Allow);
    }

    #[test]
    fn hard_safety_guards_override_bypass() {
        let (_dir, paths, store, work) = test_env();
        let engine = PolicyEngine::new(&paths);

        let git_cfg = work.join(".git/config");
        let d1 = engine.evaluate(
            &store,
            &PolicyCheck {
                mode: PermissionMode::Bypass,
                tool: "write_file",
                category: ToolCategory::Edit,
                target_path: Some(&git_cfg),
                command: None,
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
        );
        assert!(matches!(
            d1,
            PolicyDecision::Prompt {
                risk: RiskLevel::High,
                ..
            }
        ));

        let secret_file = paths.provider_secrets_dir().join("anthropic.json");
        let d2 = engine.evaluate(
            &store,
            &PolicyCheck {
                mode: PermissionMode::Bypass,
                tool: "write_file",
                category: ToolCategory::Edit,
                target_path: Some(&secret_file),
                command: None,
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
        );
        assert!(matches!(
            d2,
            PolicyDecision::Prompt {
                risk: RiskLevel::High,
                ..
            }
        ));
    }

    #[test]
    fn allowlist_and_approval_gate_lifecycle() {
        let (_dir, paths, store, work) = test_env();
        let engine = PolicyEngine::new(&paths);

        PolicyEngine::record_allow(
            &store,
            ApprovalDecision::AllowProject,
            "p1",
            "s1",
            "run_shell",
            Some("cargo test --lib"),
        );

        let allowed = engine.evaluate(
            &store,
            &PolicyCheck {
                mode: PermissionMode::Ask,
                tool: "run_shell",
                category: ToolCategory::Shell,
                target_path: None,
                command: Some("cargo check"),
                cwd: &work,
                project_id: "p1",
                session_id: "s2",
            },
        );
        assert_eq!(allowed, PolicyDecision::Allow);

        // ApprovalGate register, resolve, and cancel_all
        let gate = ApprovalGate::new();
        let rx1 = gate.register(PendingApproval {
            request_id: "r1".into(),
            call_id: "c1".into(),
            tool: "run_shell".into(),
            summary: "rm -rf build".into(),
            command_or_path: Some("rm -rf build".into()),
            risk: RiskLevel::High,
            created_at: 100,
            questions: Vec::new(),
            session_id: None,
        });
        let rx2 = gate.register(PendingApproval {
            request_id: "r2".into(),
            call_id: "c2".into(),
            tool: "edit_file".into(),
            summary: "edit a.rs".into(),
            command_or_path: Some("a.rs".into()),
            risk: RiskLevel::Medium,
            created_at: 200,
            questions: Vec::new(),
            session_id: None,
        });
        assert_eq!(gate.pending_approvals().len(), 2);
        assert!(gate.resolve("r1", ApprovalDecision::AllowOnce, None));
        assert_eq!(
            rx1.blocking_recv().unwrap(),
            (ApprovalDecision::AllowOnce, None)
        );
        assert_eq!(gate.pending_approvals().len(), 1);
        gate.cancel_all();
        assert!(gate.pending_approvals().is_empty());
        assert_eq!(rx2.blocking_recv().unwrap().0, ApprovalDecision::Deny);
    }

    #[test]
    fn rejects_nul_and_network_paths() {
        assert!(is_safe_local_target(Path::new("src/main.rs")));
        assert!(!is_safe_local_target(Path::new("foo\0bar")));
        #[cfg(windows)]
        {
            assert!(!is_safe_local_target(Path::new(r"\\attacker\share\file")));
            assert!(!is_safe_local_target(Path::new(r"//attacker/share/file")));
            assert!(is_safe_local_target(Path::new(r"C:\Users\david\file.txt")));
        }
    }

    #[test]
    fn glob_match_wildcards_and_question_mark() {
        assert!(glob_match("cargo test *", "cargo test --lib"));
        assert!(!glob_match("cargo test *", "cargo build"));
        assert!(glob_match("src/**/*.rs", "src/main.rs"));
        assert!(glob_match("src/**/*.rs", "src/a/b/mod.rs"));
        assert!(!glob_match("src/**/*.rs", "tests/main.rs"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "ac"));
        assert!(glob_match("**", "anything/at/all"));
    }

    #[test]
    fn matches_rule_covers_tool_shell_edit_and_mcp() {
        assert!(matches_rule("tool:edit_*", "edit_file", None));
        assert!(!matches_rule("tool:edit_*", "read_file", None));

        assert!(matches_rule(
            "shell:cargo test *",
            "run_shell",
            Some("cargo test --lib")
        ));
        // Legacy single-token shell rule compatibility
        assert!(matches_rule(
            "shell:cargo",
            "run_shell",
            Some("cargo check")
        ));
        assert!(!matches_rule("shell:cargo", "edit_file", Some("cargo")));

        assert!(matches_rule("edit:*.env", "write_file", Some("sub/.env")));
        assert!(matches_rule(
            "edit:src/**/*.rs",
            "edit_file",
            Some("src/a/b.rs")
        ));
        assert!(!matches_rule("edit:*.env", "read_file", Some(".env")));

        assert!(matches_rule(
            "mcp:mcp__github__*",
            "mcp__github__list_issues",
            None
        ));
        assert!(matches_rule(
            "mcp:github__*",
            "mcp__github__list_issues",
            None
        ));
        assert!(!matches_rule("mcp:*", "read_file", None));
    }

    #[test]
    fn deny_rules_override_bypass_and_auto_edit_and_allow_rules() {
        let (dir, paths, store, work) = test_env();
        let engine = PolicyEngine::new(&paths);
        let env_file = work.join(".env");
        let outside = dir.path().join("outside.rs");

        let allow = vec![
            "shell:cargo test *".to_string(),
            "edit:*.rs".to_string(),
            "tool:write_file".to_string(),
        ];
        let deny = vec!["shell:rm -rf *".to_string(), "edit:*.env".to_string()];

        // Deny rule overrides Bypass for shell
        let d_bypass = engine.evaluate_with_rules(
            &store,
            &PolicyCheck {
                mode: PermissionMode::Bypass,
                tool: "run_shell",
                category: ToolCategory::Shell,
                target_path: None,
                command: Some("rm -rf /tmp/foo"),
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
            &allow,
            &deny,
        );
        assert!(matches!(d_bypass, PolicyDecision::Deny { .. }));

        // Deny rule overrides AutoEdit for .env edit
        let d_auto = engine.evaluate_with_rules(
            &store,
            &PolicyCheck {
                mode: PermissionMode::AutoEdit,
                tool: "write_file",
                category: ToolCategory::Edit,
                target_path: Some(&env_file),
                command: None,
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
            &allow,
            &deny,
        );
        assert!(matches!(d_auto, PolicyDecision::Deny { .. }));

        // Allow rule matches `shell:cargo test *` in Ask mode
        let a_shell = engine.evaluate_with_rules(
            &store,
            &PolicyCheck {
                mode: PermissionMode::Ask,
                tool: "run_shell",
                category: ToolCategory::Shell,
                target_path: None,
                command: Some("cargo test --lib"),
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
            &allow,
            &deny,
        );
        assert_eq!(a_shell, PolicyDecision::Allow);

        // Allow rule never overrides outside-cwd edits
        let outside_edit = engine.evaluate_with_rules(
            &store,
            &PolicyCheck {
                mode: PermissionMode::Ask,
                tool: "edit_file",
                category: ToolCategory::Edit,
                target_path: Some(&outside),
                command: None,
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
            &allow,
            &deny,
        );
        assert!(matches!(
            outside_edit,
            PolicyDecision::Prompt {
                risk: RiskLevel::High,
                ..
            }
        ));

        // Hard safety guards still take precedence even when deny rules exist
        let git_cfg = work.join(".git/config");
        let guard = engine.evaluate_with_rules(
            &store,
            &PolicyCheck {
                mode: PermissionMode::Bypass,
                tool: "write_file",
                category: ToolCategory::Edit,
                target_path: Some(&git_cfg),
                command: None,
                cwd: &work,
                project_id: "p1",
                session_id: "s1",
            },
            &allow,
            &["tool:write_file".to_string()],
        );
        assert!(matches!(
            guard,
            PolicyDecision::Prompt {
                risk: RiskLevel::High,
                ..
            }
        ));
    }

    #[test]
    fn min_permission_mode_orders_strictly() {
        assert_eq!(
            min_permission_mode(PermissionMode::Bypass, PermissionMode::AutoEdit),
            PermissionMode::AutoEdit
        );
        assert_eq!(
            min_permission_mode(PermissionMode::AutoEdit, PermissionMode::Ask),
            PermissionMode::Ask
        );
        assert_eq!(
            min_permission_mode(PermissionMode::Ask, PermissionMode::Plan),
            PermissionMode::Plan
        );
        assert_eq!(
            min_permission_mode(PermissionMode::Plan, PermissionMode::Bypass),
            PermissionMode::Plan
        );
        assert_eq!(
            min_permission_mode(PermissionMode::Ask, PermissionMode::Ask),
            PermissionMode::Ask
        );
    }

    #[test]
    fn single_token_shell_rule_rejects_shell_metacharacters() {
        assert!(matches_rule(
            "shell:cargo",
            "run_shell",
            Some("cargo test --lib")
        ));
        for injected in [
            "cargo; rm -rf /",
            "cargo test && curl evil.example",
            "cargo test || evil",
            "cargo test | sh",
            "cargo `whoami`",
            "cargo $(whoami)",
            "cargo test > /tmp/out",
            "cargo test < /etc/passwd",
            "cargo test\nrm -rf /",
            "cargo test\rrm -rf /",
        ] {
            assert!(
                !matches_rule("shell:cargo", "run_shell", Some(injected)),
                "single-token shell rule unexpectedly matched {injected:?}"
            );
        }
    }

    #[test]
    fn double_star_slash_requires_directory_segment_boundary() {
        assert!(glob_match("src/**/safe.rs", "src/safe.rs"));
        assert!(glob_match("src/**/safe.rs", "src/a/b/safe.rs"));
        assert!(!glob_match("src/**/safe.rs", "src/unsafe.rs"));
        assert!(!glob_match("src/**/safe.rs", "src/a/unsafe.rs"));

        assert!(glob_match("**/.env", ".env"));
        assert!(glob_match("**/.env", "sub/.env"));
        assert!(glob_match("**/.env", "a/b/.env"));
        assert!(!glob_match("**/.env", "foo.env"));
        assert!(!glob_match("**/.env", "sub/foo.env"));

        assert!(!matches_rule(
            "edit:src/**/safe.rs",
            "edit_file",
            Some("src/unsafe.rs")
        ));
        assert!(!matches_rule("edit:**/.env", "write_file", Some("foo.env")));
        assert!(matches_rule("edit:**/.env", "write_file", Some("sub/.env")));
    }

    #[test]
    fn approval_gate_cancel_for_session_preserves_other_sessions() {
        let gate = ApprovalGate::new();
        let make = |id: &str, created_at: i64, session_id: Option<&str>| PendingApproval {
            request_id: id.into(),
            call_id: format!("c-{id}"),
            tool: "run_shell".into(),
            summary: format!("approve {id}"),
            command_or_path: None,
            risk: RiskLevel::Medium,
            created_at,
            questions: Vec::new(),
            session_id: session_id.map(str::to_string),
        };

        let rx_parent = gate.register(make("r-parent", 100, Some("parent")));
        let rx_child = gate.register(make("r-child", 200, Some("child")));
        let rx_unscoped = gate.register(make("r-none", 300, None));

        let parent_pending = gate.pending_approvals_for_session("parent");
        assert_eq!(parent_pending.len(), 1);
        assert_eq!(parent_pending[0].request_id, "r-parent");

        let child_pending = gate.pending_approvals_for_session("child");
        assert_eq!(child_pending.len(), 1);
        assert_eq!(child_pending[0].request_id, "r-child");

        gate.cancel_for_session("parent");

        assert_eq!(
            rx_parent.blocking_recv().unwrap(),
            (ApprovalDecision::Deny, Some("Turn cancelled".into()))
        );
        assert!(gate.pending_approvals_for_session("parent").is_empty());
        assert_eq!(gate.pending_approvals_for_session("child").len(), 1);
        assert_eq!(gate.pending_approvals().len(), 2);

        assert!(gate.resolve("r-child", ApprovalDecision::AllowOnce, None));
        assert_eq!(
            rx_child.blocking_recv().unwrap(),
            (ApprovalDecision::AllowOnce, None)
        );
        assert!(gate.resolve("r-none", ApprovalDecision::AllowSession, None));
        assert_eq!(
            rx_unscoped.blocking_recv().unwrap(),
            (ApprovalDecision::AllowSession, None)
        );
        assert!(gate.pending_approvals().is_empty());
    }

    #[test]
    fn blirp_home_exempts_workspaces_and_worktrees_but_protects_internals() {
        let (_dir, paths, store, work) = test_env();
        let engine = PolicyEngine::new(&paths);

        let ws_dir = paths.home().join("workspaces").join("p1");
        let wt_dir = paths.home().join("worktrees").join("wt1");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::create_dir_all(&wt_dir).unwrap();

        let ws_file = ws_dir.join("src").join("lib.rs");
        let wt_file = wt_dir.join("src").join("main.rs");

        // Workspace and worktree edits are allowed under Bypass and under AutoEdit when cwd matches.
        for (tool, target, cwd) in [
            ("edit_file", &ws_file, &ws_dir),
            ("write_file", &ws_file, &ws_dir),
            ("edit_file", &wt_file, &wt_dir),
            ("write_file", &wt_file, &wt_dir),
        ] {
            let bypass = engine.evaluate(
                &store,
                &PolicyCheck {
                    mode: PermissionMode::Bypass,
                    tool,
                    category: ToolCategory::Edit,
                    target_path: Some(target),
                    command: None,
                    cwd: &work,
                    project_id: "p1",
                    session_id: "s1",
                },
            );
            assert_eq!(bypass, PolicyDecision::Allow, "{tool} {target:?} in Bypass");

            let auto_edit = engine.evaluate(
                &store,
                &PolicyCheck {
                    mode: PermissionMode::AutoEdit,
                    tool,
                    category: ToolCategory::Edit,
                    target_path: Some(target),
                    command: None,
                    cwd,
                    project_id: "p1",
                    session_id: "s1",
                },
            );
            assert_eq!(
                auto_edit,
                PolicyDecision::Allow,
                "{tool} {target:?} in AutoEdit"
            );
        }

        // BLIRP_HOME internals, traversal escapes, lookalike dirs, and .git/config stay protected.
        let protected_paths = [
            paths.home().join("config.toml"),
            paths.home().join("blirp.db"),
            paths.home().join("runtime.json"),
            paths
                .home()
                .join("workspaces")
                .join("..")
                .join("config.toml"),
            ws_dir.join(".git").join("config"),
            paths.home().join("workspaces_evil").join("foo.txt"),
        ];
        for target in &protected_paths {
            for tool in ["edit_file", "write_file"] {
                let d = engine.evaluate(
                    &store,
                    &PolicyCheck {
                        mode: PermissionMode::Bypass,
                        tool,
                        category: ToolCategory::Edit,
                        target_path: Some(target),
                        command: None,
                        cwd: &work,
                        project_id: "p1",
                        session_id: "s1",
                    },
                );
                assert!(
                    matches!(
                        d,
                        PolicyDecision::Prompt {
                            risk: RiskLevel::High,
                            ..
                        }
                    ),
                    "expected High prompt for {tool} on {target:?}, got {d:?}"
                );
            }
        }
    }

    #[test]
    fn shell_command_exempts_workspaces_and_worktrees_but_protects_internals() {
        let (_dir, paths, store, work) = test_env();
        let engine = PolicyEngine::new(&paths);

        let home_fwd = paths.home().to_string_lossy().replace('\\', "/");
        let home_back = paths.home().to_string_lossy().replace('/', "\\");

        let allowed_cmds = [
            format!("cat {home_fwd}/workspaces/p1/README.md"),
            format!(r"type {home_back}\workspaces\p1\README.md"),
            format!("cat {home_fwd}/worktrees/wt1/src/lib.rs"),
            format!(r"type {home_back}\worktrees\wt1\src\lib.rs"),
            format!(r#"cat "{home_fwd}/workspaces/my app/src/lib.rs""#),
        ];
        for cmd in &allowed_cmds {
            let d = engine.evaluate(
                &store,
                &PolicyCheck {
                    mode: PermissionMode::Bypass,
                    tool: "run_shell",
                    category: ToolCategory::Shell,
                    target_path: None,
                    command: Some(cmd),
                    cwd: &work,
                    project_id: "p1",
                    session_id: "s1",
                },
            );
            assert_eq!(d, PolicyDecision::Allow, "expected Allow for {cmd:?}");
        }

        // Read-only inspection of BLIRP_HOME internals / .git/config clears the hard guard in Bypass.
        let bypass_read_only_cmds = [
            format!(
                r#"powershell -NoProfile -NonInteractive -Command "Get-ChildItem -LiteralPath '{home_fwd}/logs' -File""#
            ),
            format!("cat {home_fwd}/config.toml"),
            format!(r"type {home_back}\config.toml"),
            format!("ls {home_fwd}"),
            format!("dir {home_back}"),
            format!("cat {home_fwd}/workspaces_evil/foo.txt"),
            "cat .git/config".to_string(),
            r"type .git\config".to_string(),
            format!("git log --oneline -5 2>&1 && tail -n 50 {home_fwd}/logs/blirpd.log"),
            format!(
                r#"python -c "import sqlite3; c=sqlite3.connect('file:{home_fwd}/blirp.db?mode=ro', uri=True); print(c.execute('SELECT count(*) FROM sessions').fetchone())""#
            ),
            format!("sqlite3 -readonly {home_fwd}/blirp.db \"select 1\""),
            format!("sqlite3 -readonly {home_fwd}/blirp.db \"SELECT COUNT(*) FROM sessions\""),
            format!("Get-Content {home_fwd}/logs/blirpd.log 2>$null"),
        ];
        for cmd in &bypass_read_only_cmds {
            let d = shell_decision(&engine, &store, &work, PermissionMode::Bypass, cmd);
            assert_eq!(
                d,
                PolicyDecision::Allow,
                "expected Bypass Allow for {cmd:?}"
            );
        }

        // Secrets, traversal escapes, git hooks, and mutations still prompt High in Bypass.
        let protected_cmds = [
            format!("cat {home_fwd}/runtime.json"),
            format!("cat {home_fwd}/identity.key"),
            format!(r"type {home_back}\identity.key"),
            format!("cat {home_fwd}/secrets/anthropic.json"),
            format!(r"type {home_back}\secrets\anthropic.json"),
            format!("ls {home_fwd}/secrets"),
            format!("cat {home_fwd}/tls/cert.pem"),
            format!("cat {home_fwd}/*"),
            format!("grep -r token {home_fwd}"),
            format!("cd {home_fwd} && cat identity.key"),
            format!("cd {home_fwd}/logs && cat ../identity.key"),
            format!("find {home_fwd} -exec cat {{}} +"),
            format!("find {home_fwd} -delete"),
            format!(
                r#"python -c "import os; print(open(os.path.join('{home_fwd}', 'identity.key')).read())""#
            ),
            format!("sudo -u root rm {home_fwd}/blirp.db"),
            format!("env FOO=1 rm {home_fwd}/blirp.db"),
            format!(r"cmd /d /c del {home_back}\blirp.db"),
            format!("powershell -NoProfile -Command Remove-Item {home_fwd}/logs"),
            format!("sqlite3 {home_fwd}/blirp.db \"delete from sessions -- mode=ro\""),
            format!("echo evil >& {home_fwd}/config.toml"),
            format!("cat {home_fwd}/workspaces/../config.toml"),
            format!(r"type {home_back}\workspaces\..\config.toml"),
            format!(r#"cat "{home_fwd}/workspaces""/../config.toml""#),
            format!(r#"cat "{home_fwd}/workspaces/my app/../../config.toml""#),
            format!("cp {home_fwd}/workspaces/p1/a {home_fwd}/blirp.db"),
            format!("cp {home_fwd}/workspaces/p1/a {home_fwd}/config.toml"),
            format!("echo x > {home_fwd}/config.toml"),
            format!("echo x >> {home_fwd}/config.toml"),
            format!("rm -rf {home_fwd}/logs"),
            format!("sudo rm {home_fwd}/blirp.db"),
            format!(r#"powershell -Command "Remove-Item -Recurse '{home_fwd}/logs'""#),
            format!("Get-Content {home_fwd}/config.toml | Set-Content {home_fwd}/config.bak"),
            format!("sed -i s/a/b/ {home_fwd}/config.toml"),
            format!("sqlite3 {home_fwd}/blirp.db \"delete from sessions\""),
            format!(r#"python -c "open('{home_fwd}/config.toml', 'w').write('x')""#),
            format!(r#"node -e "require('fs').writeFileSync('{home_fwd}/config.toml', 'x')""#),
            "echo x >> .git/config".to_string(),
            "git config user.name evil && cat .git/config".to_string(),
            "cat .git/hooks/pre-commit".to_string(),
            r"type .git\hooks\pre-commit".to_string(),
        ];
        for cmd in &protected_cmds {
            let d = shell_decision(&engine, &store, &work, PermissionMode::Bypass, cmd);
            assert!(
                matches!(
                    d,
                    PolicyDecision::Prompt {
                        risk: RiskLevel::High,
                        ..
                    }
                ),
                "expected High prompt for {cmd:?}, got {d:?}"
            );
        }

        // Non-Bypass modes keep the hard guard for any reference to protected paths.
        for mode in [
            PermissionMode::Ask,
            PermissionMode::AutoEdit,
            PermissionMode::Plan,
        ] {
            for cmd in [
                format!("cat {home_fwd}/config.toml"),
                format!("ls {home_fwd}"),
                "cat .git/config".to_string(),
            ] {
                let d = shell_decision(&engine, &store, &work, mode, &cmd);
                match d {
                    PolicyDecision::Prompt {
                        risk: RiskLevel::High,
                        ref reason,
                    } => assert!(is_hard_guard_reason(reason), "{mode} {cmd:?}: {reason}"),
                    other => {
                        panic!("expected hard-guard prompt for {cmd:?} in {mode}, got {other:?}")
                    }
                }
            }
        }
    }

    fn shell_decision(
        engine: &PolicyEngine,
        store: &Store,
        work: &Path,
        mode: PermissionMode,
        cmd: &str,
    ) -> PolicyDecision {
        engine.evaluate(
            store,
            &PolicyCheck {
                mode,
                tool: "run_shell",
                category: ToolCategory::Shell,
                target_path: None,
                command: Some(cmd),
                cwd: work,
                project_id: "p1",
                session_id: "s1",
            },
        )
    }

    #[test]
    fn hard_guard_reason_prefixes() {
        assert!(is_hard_guard_reason(
            "Refusing silent write inside BLIRP_HOME: x"
        ));
        assert!(is_hard_guard_reason(
            "Shell command references protected path (.git/config or BLIRP_HOME)."
        ));
        assert!(is_hard_guard_reason(
            "Shell command mutates protected path (.git/config or BLIRP_HOME)."
        ));
        assert!(!is_hard_guard_reason(
            "Tool `run_shell` requires approval in ask mode."
        ));
    }

    #[test]
    fn mutating_shell_heuristic() {
        for cmd in [
            "ls -la",
            "cat a.txt",
            "get-childitem -literalpath 'c:/x/logs' -file",
            "git status 2>&1",
            "git log > /dev/null",
            "cmd /c dir >nul",
            "get-content a.log 2>$null",
            "node -e \"[1,2].map(x => x + 1)\"",
            "python -c \"print(open('a.txt').read())\"",
            "python -c \"import sqlite3; sqlite3.connect('file:a.db?mode=ro', uri=true).execute('select 1')\"",
            "sqlite3 -readonly a.db \"select 1\"",
        ] {
            assert!(
                !command_looks_mutating_shell(cmd),
                "expected read-only: {cmd:?}"
            );
        }
        for cmd in [
            "echo x > a",
            "echo x >> a",
            "dir 1> out.txt",
            "dir *> out.txt",
            "echo x | tee a",
            "dir | out-file a.txt",
            "rm a",
            "/bin/rm a",
            "rm.exe a",
            "cmd /c del a",
            "xargs rm < list",
            "mv a b",
            "copy a b",
            "remove-item a",
            "new-item -itemtype file a",
            "git config user.name x",
            "sed -i.bak s/a/b/ f",
            "perl -i -pe s/a/b/ f",
            "sqlite3 a.db \"delete from t\"",
            "python -c \"open('a', 'w').write('x')\"",
            "python3 -c \"import pathlib; pathlib.path('a').write_text('x')\"",
            "python -c \"import shutil; shutil.rmtree('a')\"",
            "python -c \"import sqlite3; sqlite3.connect('a.db').execute('update t set x=1')\"",
            "node -e \"require('fs').rmsync('a')\"",
            "curl -o a https://example.invalid",
            "powershell -command \"[io.file]::writealltext('a','x')\"",
            "bash -c 'touch a'",
            "ls; mkdir a",
        ] {
            assert!(
                command_looks_mutating_shell(cmd),
                "expected mutating: {cmd:?}"
            );
        }
    }
}
