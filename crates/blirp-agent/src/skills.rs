//! Progressive-disclosure `SKILL.md` discovery, custom slash commands
//! (`.blirp/commands`, `.claude/commands`), and hierarchical `AGENTS.md` /
//! `CLAUDE.md` instruction loading up to the git root.

use blirp_core::model::CustomCommandItem;
use blirp_core::paths::{path_key, user_home};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const MAX_SKILLS: usize = 64;
const MAX_SKILL_BODY_BYTES: usize = 32 * 1024;
const MAX_COMMAND_BODY_BYTES: usize = 32 * 1024;
const MAX_INSTRUCTIONS_CHARS: usize = 24_000;

/// Metadata for a discovered `SKILL.md` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSkill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub source: String,
}

/// Discover `SKILL.md` skills from project and user directories.
///
/// Scan order (first wins on duplicate skill names, so project overrides user):
/// 1. `<cwd>/.agents/skills/*/SKILL.md`
/// 2. `<cwd>/.claude/skills/*/SKILL.md`
/// 3. `~/.agents/skills/*/SKILL.md`
/// 4. `~/.claude/skills/*/SKILL.md`
pub fn discover_skills(cwd: &Path) -> Vec<DiscoveredSkill> {
    discover_skills_with_home(cwd, user_home().as_deref())
}

fn discover_skills_with_home(cwd: &Path, home: Option<&Path>) -> Vec<DiscoveredSkill> {
    let mut roots: Vec<(PathBuf, &str)> = vec![
        (cwd.join(".agents").join("skills"), "project:.agents/skills"),
        (cwd.join(".claude").join("skills"), "project:.claude/skills"),
    ];
    if let Some(h) = home {
        roots.push((h.join(".agents").join("skills"), "user:.agents/skills"));
        roots.push((h.join(".claude").join("skills"), "user:.claude/skills"));
    }

    let mut seen_names: HashSet<String> = HashSet::new();
    let mut skills = Vec::new();

    for (root, source) in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();

        for subdir in subdirs {
            if skills.len() >= MAX_SKILLS {
                return skills;
            }
            let skill_file = subdir.join("SKILL.md");
            if !skill_file.is_file() {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&skill_file) else {
                continue;
            };
            let folder_name = subdir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (fm_name, fm_desc, body) = parse_frontmatter(&raw);
            let name = fm_name
                .filter(|s| !s.is_empty())
                .unwrap_or(folder_name)
                .trim()
                .to_string();
            if name.is_empty() {
                continue;
            }
            let key = name.to_ascii_lowercase();
            if !seen_names.insert(key) {
                continue;
            }
            let description = fm_desc
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| first_non_empty_line(body))
                .chars()
                .take(240)
                .collect();

            skills.push(DiscoveredSkill {
                name,
                description,
                path: skill_file,
                source: source.to_string(),
            });
        }
    }

    skills
}

/// Read the body of a discovered skill by exact name (capped at 32 KiB).
pub fn read_skill_body(cwd: &Path, name: &str) -> Result<String, String> {
    let target = name.trim();
    if target.is_empty() {
        return Err("skill `name` must not be empty".into());
    }
    let skills = discover_skills(cwd);
    let Some(skill) = skills.into_iter().find(|s| s.name == target) else {
        return Err(format!("skill `{target}` not found"));
    };
    let bytes =
        std::fs::read(&skill.path).map_err(|e| format!("failed to read skill `{target}`: {e}"))?;
    let truncated = bytes.len() > MAX_SKILL_BODY_BYTES;
    let slice = &bytes[..bytes.len().min(MAX_SKILL_BODY_BYTES)];
    let mut text = String::from_utf8_lossy(slice).into_owned();
    if truncated {
        text.push_str("\n\n... [skill content truncated at 32 KiB]");
    }
    Ok(text)
}

/// Discover custom slash commands from project/user command folders plus
/// discovered skills (exposed as `/<skill-name>`).
pub fn discover_custom_commands(cwd: &Path) -> Vec<CustomCommandItem> {
    discover_custom_commands_with_home(cwd, user_home().as_deref())
}

fn discover_custom_commands_with_home(cwd: &Path, home: Option<&Path>) -> Vec<CustomCommandItem> {
    let mut dirs: Vec<(PathBuf, &str)> = vec![
        (
            cwd.join(".blirp").join("commands"),
            "project:.blirp/commands",
        ),
        (
            cwd.join(".claude").join("commands"),
            "project:.claude/commands",
        ),
    ];
    if let Some(h) = home {
        dirs.push((h.join(".blirp").join("commands"), "user:.blirp/commands"));
        dirs.push((h.join(".claude").join("commands"), "user:.claude/commands"));
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for (dir, source) in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            })
            .collect();
        files.sort();

        for file in files {
            let Ok(bytes) = std::fs::read(&file) else {
                continue;
            };
            let slice = &bytes[..bytes.len().min(MAX_COMMAND_BODY_BYTES)];
            let raw = String::from_utf8_lossy(slice);
            let stem = file
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (fm_name, fm_desc, body) = parse_frontmatter(&raw);
            let raw_name = fm_name
                .filter(|s| !s.is_empty())
                .unwrap_or(stem)
                .trim()
                .trim_start_matches('/')
                .to_string();
            if raw_name.is_empty() {
                continue;
            }
            let cmd_name = format!("/{raw_name}");
            if !seen.insert(cmd_name.to_ascii_lowercase()) {
                continue;
            }
            let prompt = body.trim().to_string();
            if prompt.is_empty() {
                continue;
            }
            let description = fm_desc
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| first_non_empty_line(&prompt))
                .chars()
                .take(240)
                .collect();

            out.push(CustomCommandItem {
                name: cmd_name,
                description,
                source: source.to_string(),
                prompt,
            });
        }
    }

    for skill in discover_skills_with_home(cwd, home) {
        let clean = skill.name.trim().trim_start_matches('/');
        if clean.is_empty() {
            continue;
        }
        let cmd_name = format!("/{clean}");
        if !seen.insert(cmd_name.to_ascii_lowercase()) {
            continue;
        }
        out.push(CustomCommandItem {
            name: cmd_name,
            description: skill.description,
            source: format!("skill:{}", skill.source),
            prompt: format!(
                "Use the skill `{}` via load_skill and follow its instructions.",
                skill.name
            ),
        });
    }

    out
}

/// Walk from the git root (or `cwd` alone if not inside a git repo) down to
/// `cwd`, reading `AGENTS.md` and `CLAUDE.md` at each level (deduped, capped at
/// 24,000 chars total). Returns `(display_label, content)` pairs ordered from
/// outermost ancestor to `cwd`.
pub fn discover_instruction_files(cwd: &Path) -> Vec<(String, String)> {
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
        for filename in ["AGENTS.md", "CLAUDE.md"] {
            if used_chars >= MAX_INSTRUCTIONS_CHARS {
                return out;
            }
            let path = dir.join(filename);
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
            let remaining = MAX_INSTRUCTIONS_CHARS.saturating_sub(used_chars);
            let clipped: String = trimmed.chars().take(remaining).collect();
            let count = clipped.chars().count();
            if count == 0 {
                continue;
            }
            used_chars = used_chars.saturating_add(count);

            let label = canon
                .strip_prefix(base_for_label)
                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| filename.to_string());
            out.push((label, clipped));
        }
    }

    out
}

/// Parse simple YAML frontmatter (`---\n...\n---`) for `name` and `description`,
/// returning `(name, description, body_without_frontmatter)`.
fn parse_frontmatter(raw: &str) -> (Option<String>, Option<String>, &str) {
    let trimmed_start = raw.trim_start_matches('\u{feff}');
    let Some(after_open) = trimmed_start
        .strip_prefix("---\r\n")
        .or_else(|| trimmed_start.strip_prefix("---\n"))
    else {
        return (None, None, raw);
    };

    let mut fm_end: Option<(usize, usize)> = None;
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        if stripped == "---" {
            fm_end = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }

    let Some((header_end, body_start)) = fm_end else {
        return (None, None, raw);
    };

    let header = &after_open[..header_end];
    let body = &after_open[body_start..];
    let mut name = None;
    let mut description = None;

    for line in header.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = unquote_yaml(v.trim());
            if val.is_empty() {
                continue;
            }
            match key {
                "name" => name = Some(val),
                "description" => description = Some(val),
                _ => {}
            }
        }
    }

    (name, description, body)
}

fn unquote_yaml(s: &str) -> String {
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        s[1..s.len() - 1].trim().to_string()
    } else {
        s.to_string()
    }
}

fn first_non_empty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.trim_start_matches('#').trim().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_skills_with_frontmatter_and_project_override() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let fake_home = dir.path().join("home");

        // User-level skill
        let user_skill = fake_home.join(".agents/skills/rust-check");
        std::fs::create_dir_all(&user_skill).unwrap();
        std::fs::write(
            user_skill.join("SKILL.md"),
            "---\nname: rust-check\ndescription: \"User description\"\n---\n# Body\nRun clippy.\n",
        )
        .unwrap();

        // Project-level override with same name
        let proj_skill = project.join(".agents/skills/rust-check");
        std::fs::create_dir_all(&proj_skill).unwrap();
        std::fs::write(
            proj_skill.join("SKILL.md"),
            "---\nname: rust-check\ndescription: Project description\n---\nProject body.\n",
        )
        .unwrap();

        // Skill without frontmatter (falls back to folder name & first line)
        let fallback_skill = project.join(".claude/skills/lint-fix");
        std::fs::create_dir_all(&fallback_skill).unwrap();
        std::fs::write(
            fallback_skill.join("SKILL.md"),
            "# Fix lint warnings\nDetails here.\n",
        )
        .unwrap();

        let skills = discover_skills_with_home(&project, Some(&fake_home));
        assert_eq!(skills.len(), 2);
        let rc = skills.iter().find(|s| s.name == "rust-check").unwrap();
        assert_eq!(rc.description, "Project description");
        assert_eq!(rc.source, "project:.agents/skills");

        let lf = skills.iter().find(|s| s.name == "lint-fix").unwrap();
        assert_eq!(lf.description, "Fix lint warnings");
        assert_eq!(lf.source, "project:.claude/skills");

        // read_skill_body reads project skill
        let body = read_skill_body(&project, "rust-check").unwrap();
        assert!(body.contains("Project body."));
    }

    #[test]
    fn discovers_custom_commands_and_skills_deduped() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let fake_home = dir.path().join("home");

        let cmd_dir = project.join(".blirp/commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        std::fs::write(
            cmd_dir.join("review.md"),
            "---\ndescription: Review staged changes\n---\nReview the current git diff carefully.\n",
        )
        .unwrap();

        let skill_dir = project.join(".agents/skills/deploy");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: deploy\ndescription: Deploy workflow\n---\nRun deploy.\n",
        )
        .unwrap();

        // Duplicate command in user home should not shadow project command
        let user_cmd_dir = fake_home.join(".claude/commands");
        std::fs::create_dir_all(&user_cmd_dir).unwrap();
        std::fs::write(user_cmd_dir.join("review.md"), "User review prompt.\n").unwrap();

        let cmds = discover_custom_commands_with_home(&project, Some(&fake_home));
        assert_eq!(cmds.len(), 2);

        let rev = cmds.iter().find(|c| c.name == "/review").unwrap();
        assert_eq!(rev.description, "Review staged changes");
        assert_eq!(rev.prompt, "Review the current git diff carefully.");

        let dep = cmds.iter().find(|c| c.name == "/deploy").unwrap();
        assert_eq!(dep.description, "Deploy workflow");
        assert!(dep.prompt.contains("load_skill"));
    }

    #[test]
    fn discovers_hierarchical_agents_md_up_to_git_root() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let nested = repo.join("crates/sub");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();

        std::fs::write(repo.join("AGENTS.md"), "Root agent rules").unwrap();
        std::fs::write(repo.join("crates/CLAUDE.md"), "Crates rules").unwrap();
        std::fs::write(nested.join("AGENTS.md"), "Sub crate rules").unwrap();

        let files = discover_instruction_files(&nested);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].0, "AGENTS.md");
        assert_eq!(files[0].1, "Root agent rules");
        assert_eq!(files[1].0, "crates/CLAUDE.md");
        assert_eq!(files[1].1, "Crates rules");
        assert_eq!(files[2].0, "crates/sub/AGENTS.md");
        assert_eq!(files[2].1, "Sub crate rules");
    }
}
