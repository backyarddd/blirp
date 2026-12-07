//! Progressive-disclosure `SKILL.md` discovery, custom slash commands
//! (`.blirp/commands`, `<BLIRP_HOME>/commands`), and hierarchical `AGENTS.md` /
//! `CLAUDE.md` / `.blirp/AGENTS.md` instruction loading up to the git root,
//! followed by `<BLIRP_HOME>/AGENTS.md`.

use blirp_core::model::CustomCommandItem;
use blirp_core::paths::path_key;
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

fn default_blirp_home() -> Option<PathBuf> {
    blirp_core::paths::Paths::resolve()
        .ok()
        .map(|p| p.home().to_path_buf())
}

/// Discover `SKILL.md` skills from project and global blirp directories.
///
/// Scan order (first wins on duplicate skill names, so project overrides global):
/// 1. `<cwd>/.blirp/skills/*/SKILL.md` (`source = "project"`)
/// 2. `<blirp_home>/skills/*/SKILL.md` (`source = "global"`)
pub fn discover_skills(cwd: &Path) -> Vec<DiscoveredSkill> {
    discover_skills_in(cwd, default_blirp_home().as_deref())
}

/// Discover `SKILL.md` skills using an explicit `blirp_home` directory.
pub fn discover_skills_in(cwd: &Path, blirp_home: Option<&Path>) -> Vec<DiscoveredSkill> {
    let mut roots: Vec<(PathBuf, &str)> = vec![(cwd.join(".blirp").join("skills"), "project")];
    if let Some(bh) = blirp_home {
        roots.push((bh.join("skills"), "global"));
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
    read_skill_body_in(cwd, default_blirp_home().as_deref(), name)
}

/// Read the body of a discovered skill by exact name using an explicit
/// `blirp_home` directory (capped at 32 KiB).
pub fn read_skill_body_in(
    cwd: &Path,
    blirp_home: Option<&Path>,
    name: &str,
) -> Result<String, String> {
    let target = name.trim();
    if target.is_empty() {
        return Err("skill `name` must not be empty".into());
    }
    let skills = discover_skills_in(cwd, blirp_home);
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

/// Discover custom slash commands from project/global blirp command folders plus
/// discovered skills (exposed as `/<skill-name>`).
pub fn discover_custom_commands(cwd: &Path) -> Vec<CustomCommandItem> {
    discover_custom_commands_in(cwd, default_blirp_home().as_deref())
}

/// Discover custom slash commands using an explicit `blirp_home` directory.
pub fn discover_custom_commands_in(
    cwd: &Path,
    blirp_home: Option<&Path>,
) -> Vec<CustomCommandItem> {
    let mut dirs: Vec<(PathBuf, &str)> = vec![(cwd.join(".blirp").join("commands"), "project")];
    if let Some(bh) = blirp_home {
        dirs.push((bh.join("commands"), "global"));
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

    for skill in discover_skills_in(cwd, blirp_home) {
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
                "Use the skill `{}` (read `{}` or call `load_skill`) and follow its instructions.",
                skill.name,
                skill.path.display()
            ),
        });
    }

    out
}

/// Walk from the git root (or `cwd` alone if not inside a git repo) down to
/// `cwd`, reading `AGENTS.md`, `CLAUDE.md`, and `.blirp/AGENTS.md` at each
/// level, then `<blirp_home>/AGENTS.md` (deduped, capped at 24,000 chars total).
/// Returns `(display_label, content)` pairs ordered from outermost ancestor to
/// `cwd`, followed by the global blirp instructions file if present.
pub fn discover_instruction_files(cwd: &Path) -> Vec<(String, String)> {
    discover_instruction_files_in(cwd, default_blirp_home().as_deref())
}

/// Discover instruction files using an explicit `blirp_home` directory.
pub fn discover_instruction_files_in(
    cwd: &Path,
    blirp_home: Option<&Path>,
) -> Vec<(String, String)> {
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
        for filename in ["AGENTS.md", "CLAUDE.md", ".blirp/AGENTS.md"] {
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

    if used_chars < MAX_INSTRUCTIONS_CHARS
        && let Some(bh) = blirp_home
    {
        let global_path = bh.join("AGENTS.md");
        if global_path.is_file() {
            let canon = dunce::canonicalize(&global_path).unwrap_or_else(|_| global_path.clone());
            if seen_paths.insert(path_key(&canon))
                && let Ok(content) = std::fs::read_to_string(&canon)
            {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    let remaining = MAX_INSTRUCTIONS_CHARS.saturating_sub(used_chars);
                    let clipped: String = trimmed.chars().take(remaining).collect();
                    if !clipped.is_empty() {
                        out.push(("~/.blirp/AGENTS.md".to_string(), clipped));
                    }
                }
            }
        }
    }

    out
}

/// Render instruction files and the progressive-disclosure skills index as
/// markdown sections for injection into native or runtime engine prompts.
pub fn render_blirp_context_sections(
    cwd: &Path,
    blirp_home: Option<&Path>,
    include_skill_paths: bool,
) -> Vec<String> {
    let mut sections = Vec::new();

    for (label, content) in discover_instruction_files_in(cwd, blirp_home) {
        sections.push(format!("# {label}\n\n{content}"));
    }

    let skills = discover_skills_in(cwd, blirp_home);
    if !skills.is_empty() {
        let mut block = String::from(if include_skill_paths {
            "## Available blirp Skills (read the SKILL.md path when relevant)\n"
        } else {
            "## Available Skills (call load_skill to read)\n"
        });
        for skill in skills {
            if include_skill_paths {
                let path = skill.path.display();
                if skill.description.is_empty() {
                    block.push_str(&format!("- `{}` (`{path}`)\n", skill.name));
                } else {
                    block.push_str(&format!(
                        "- `{}` (`{path}`): {}\n",
                        skill.name, skill.description
                    ));
                }
            } else if skill.description.is_empty() {
                block.push_str(&format!("- `{}`\n", skill.name));
            } else {
                block.push_str(&format!("- `{}`: {}\n", skill.name, skill.description));
            }
        }
        sections.push(block.trim_end().to_string());
    }

    sections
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
    fn discovers_only_blirp_skills_with_project_override_and_ignores_other_harnesses() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let user_home_dir = dir.path().join("user_home");
        let blirp_home = user_home_dir.join(".blirp");

        // Global blirp skill (overridden by project)
        let global_override = blirp_home.join("skills/rust-check");
        std::fs::create_dir_all(&global_override).unwrap();
        std::fs::write(
            global_override.join("SKILL.md"),
            "---\nname: rust-check\ndescription: \"Global description\"\n---\nGlobal body.\n",
        )
        .unwrap();

        // Global-only blirp skill
        let global_only = blirp_home.join("skills/global-helper");
        std::fs::create_dir_all(&global_only).unwrap();
        std::fs::write(
            global_only.join("SKILL.md"),
            "# Global helper summary\nDetails.\n",
        )
        .unwrap();

        // Project blirp override with same name
        let proj_skill = project.join(".blirp/skills/rust-check");
        std::fs::create_dir_all(&proj_skill).unwrap();
        std::fs::write(
            proj_skill.join("SKILL.md"),
            "---\nname: rust-check\ndescription: Project description\n---\nProject body.\n",
        )
        .unwrap();

        // Ignored legacy / other harness locations
        for ignored in [
            project.join(".agents/skills/ignored-proj-agents"),
            project.join(".claude/skills/ignored-proj-claude"),
            user_home_dir.join(".agents/skills/ignored-home-agents"),
            user_home_dir.join(".claude/skills/ignored-home-claude"),
            blirp_home.join(".agents/skills/ignored-bh-agents"),
            blirp_home.join(".claude/skills/ignored-bh-claude"),
        ] {
            std::fs::create_dir_all(&ignored).unwrap();
            std::fs::write(ignored.join("SKILL.md"), "# Should be ignored\n").unwrap();
        }

        let skills = discover_skills_in(&project, Some(&blirp_home));
        assert_eq!(skills.len(), 2);

        let rc = skills.iter().find(|s| s.name == "rust-check").unwrap();
        assert_eq!(rc.description, "Project description");
        assert_eq!(rc.source, "project");

        let gh = skills.iter().find(|s| s.name == "global-helper").unwrap();
        assert_eq!(gh.description, "Global helper summary");
        assert_eq!(gh.source, "global");

        // read_skill_body_in reads project override
        let body = read_skill_body_in(&project, Some(&blirp_home), "rust-check").unwrap();
        assert!(body.contains("Project body."));

        // blirp_home = None scans only project .blirp/skills without panic
        let proj_only = discover_skills_in(&project, None);
        assert_eq!(proj_only.len(), 1);
        assert_eq!(proj_only[0].name, "rust-check");
        assert_eq!(proj_only[0].source, "project");
    }

    #[test]
    fn discovers_only_blirp_commands_and_skills_deduped() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let user_home_dir = dir.path().join("user_home");
        let blirp_home = user_home_dir.join(".blirp");

        // Project command
        let proj_cmd_dir = project.join(".blirp/commands");
        std::fs::create_dir_all(&proj_cmd_dir).unwrap();
        std::fs::write(
            proj_cmd_dir.join("review.md"),
            "---\ndescription: Review staged changes\n---\nReview the current git diff carefully.\n",
        )
        .unwrap();

        // Global commands: one shadowed by project, one unique
        let global_cmd_dir = blirp_home.join("commands");
        std::fs::create_dir_all(&global_cmd_dir).unwrap();
        std::fs::write(global_cmd_dir.join("review.md"), "Global review prompt.\n").unwrap();
        std::fs::write(
            global_cmd_dir.join("ship.md"),
            "---\ndescription: Ship release\n---\nPrepare release notes.\n",
        )
        .unwrap();

        // Project blirp skill exposed as slash command
        let skill_dir = project.join(".blirp/skills/deploy");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: deploy\ndescription: Deploy workflow\n---\nRun deploy.\n",
        )
        .unwrap();

        // Ignored .claude/commands in project and user home
        for ignored_dir in [
            project.join(".claude/commands"),
            user_home_dir.join(".claude/commands"),
        ] {
            std::fs::create_dir_all(&ignored_dir).unwrap();
            std::fs::write(ignored_dir.join("ignored.md"), "Ignored prompt.\n").unwrap();
        }

        let cmds = discover_custom_commands_in(&project, Some(&blirp_home));
        assert_eq!(cmds.len(), 3);

        let rev = cmds.iter().find(|c| c.name == "/review").unwrap();
        assert_eq!(rev.description, "Review staged changes");
        assert_eq!(rev.source, "project");
        assert_eq!(rev.prompt, "Review the current git diff carefully.");

        let ship = cmds.iter().find(|c| c.name == "/ship").unwrap();
        assert_eq!(ship.description, "Ship release");
        assert_eq!(ship.source, "global");
        assert_eq!(ship.prompt, "Prepare release notes.");

        let dep = cmds.iter().find(|c| c.name == "/deploy").unwrap();
        assert_eq!(dep.description, "Deploy workflow");
        assert_eq!(dep.source, "skill:project");
        assert!(dep.prompt.contains("load_skill"));
    }

    #[test]
    fn discovers_repo_instructions_first_then_global_blirp_agents_md() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let nested = repo.join("crates/sub");
        let blirp_home = dir.path().join("blirp_home");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".blirp")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&blirp_home).unwrap();

        std::fs::write(repo.join("AGENTS.md"), "Root agent rules").unwrap();
        std::fs::write(repo.join(".blirp/AGENTS.md"), "Repo blirp rules").unwrap();
        std::fs::write(repo.join("crates/CLAUDE.md"), "Crates rules").unwrap();
        std::fs::write(nested.join("AGENTS.md"), "Sub crate rules").unwrap();
        std::fs::write(blirp_home.join("AGENTS.md"), "Global blirp rules").unwrap();

        let files = discover_instruction_files_in(&nested, Some(&blirp_home));
        assert_eq!(files.len(), 5);
        assert_eq!(files[0], ("AGENTS.md".into(), "Root agent rules".into()));
        assert_eq!(
            files[1],
            (".blirp/AGENTS.md".into(), "Repo blirp rules".into())
        );
        assert_eq!(files[2], ("crates/CLAUDE.md".into(), "Crates rules".into()));
        assert_eq!(
            files[3],
            ("crates/sub/AGENTS.md".into(), "Sub crate rules".into())
        );
        assert_eq!(
            files[4],
            ("~/.blirp/AGENTS.md".into(), "Global blirp rules".into())
        );

        // blirp_home = None omits global AGENTS.md cleanly
        let repo_only = discover_instruction_files_in(&nested, None);
        assert_eq!(repo_only.len(), 4);
    }

    #[test]
    fn instruction_files_respect_max_chars_cap_before_global() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let blirp_home = dir.path().join("blirp_home");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&blirp_home).unwrap();

        let huge = "a".repeat(MAX_INSTRUCTIONS_CHARS + 500);
        std::fs::write(repo.join("AGENTS.md"), &huge).unwrap();
        std::fs::write(repo.join("CLAUDE.md"), "Should not fit").unwrap();
        std::fs::write(blirp_home.join("AGENTS.md"), "Global should not fit").unwrap();

        let files = discover_instruction_files_in(&repo, Some(&blirp_home));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "AGENTS.md");
        assert_eq!(files[0].1.chars().count(), MAX_INSTRUCTIONS_CHARS);
    }

    #[test]
    fn renders_blirp_context_sections_with_and_without_skill_paths() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        let blirp_home = dir.path().join("blirp_home");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&blirp_home).unwrap();

        std::fs::write(project.join("AGENTS.md"), "Repo guidance").unwrap();
        std::fs::write(blirp_home.join("AGENTS.md"), "Global guidance").unwrap();

        let skill_with_desc = project.join(".blirp").join("skills").join("alpha");
        std::fs::create_dir_all(&skill_with_desc).unwrap();
        std::fs::write(
            skill_with_desc.join("SKILL.md"),
            "---\nname: alpha\ndescription: Alpha helper\n---\nBody\n",
        )
        .unwrap();

        let skill_no_desc = blirp_home.join("skills").join("beta");
        std::fs::create_dir_all(&skill_no_desc).unwrap();
        std::fs::write(skill_no_desc.join("SKILL.md"), "---\nname: beta\n---\n").unwrap();

        let native_sections = render_blirp_context_sections(&project, Some(&blirp_home), false);
        assert_eq!(native_sections.len(), 3);
        assert_eq!(native_sections[0], "# AGENTS.md\n\nRepo guidance");
        assert_eq!(
            native_sections[1],
            "# ~/.blirp/AGENTS.md\n\nGlobal guidance"
        );
        assert_eq!(
            native_sections[2],
            "## Available Skills (call load_skill to read)\n- `alpha`: Alpha helper\n- `beta`"
        );

        let runtime_sections = render_blirp_context_sections(&project, Some(&blirp_home), true);
        assert_eq!(runtime_sections.len(), 3);
        assert_eq!(runtime_sections[0], "# AGENTS.md\n\nRepo guidance");
        assert_eq!(
            runtime_sections[1],
            "# ~/.blirp/AGENTS.md\n\nGlobal guidance"
        );
        let alpha_path = skill_with_desc.join("SKILL.md");
        let beta_path = skill_no_desc.join("SKILL.md");
        assert_eq!(
            runtime_sections[2],
            format!(
                "## Available blirp Skills (read the SKILL.md path when relevant)\n- `alpha` (`{}`): Alpha helper\n- `beta` (`{}`)",
                alpha_path.display(),
                beta_path.display()
            )
        );
    }
}
