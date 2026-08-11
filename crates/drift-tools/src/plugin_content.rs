//! Shared plugin-content readers: resolves a plugin-qualified skill,
//! command, or agent name against the installed-plugins registry
//! (`~/.drift/plugins.yaml`, see [`crate::plugins_config`]) and reads the
//! referenced file from disk.
//!
//! Used by both `drift`'s `/skill:`/`/cmd:`/`/agent:` slash forms and this
//! crate's `skill`/`command`/`agent` tools, so the on-disk layout
//! conventions (`<skills_dir>/<name>/SKILL.md`, `<commands_dir>/<name>.md`,
//! `<agents_dir>/<name>.md`) and frontmatter-stripping behavior are defined
//! in exactly one place.

use crate::plugins_config::{PluginConfig, PluginsConfig};
use std::path::{Path, PathBuf};

/// Looks up `plugin` in the registry, or a `no plugin named ...` error.
pub fn plugin_or_err<'a>(cfg: &'a PluginsConfig, plugin: &str) -> Result<&'a PluginConfig, String> {
    cfg.plugins
        .get(plugin)
        .ok_or_else(|| format!("no plugin named '{plugin}' is installed (see `drift plugin list`)"))
}

/// Strips a leading YAML frontmatter block (`---\n...\n---`) from a markdown
/// document, returning the body. Returns the input unchanged when no
/// frontmatter is present.
pub fn strip_frontmatter(text: &str) -> &str {
    let rest = match text.strip_prefix("---\n") {
        Some(r) => r,
        None => return text,
    };
    match rest.find("\n---") {
        Some(end) => {
            let after = &rest[end + 4..];
            after.strip_prefix('\n').unwrap_or(after)
        }
        None => text,
    }
}

/// Reads `<skills_dir>/<name>/SKILL.md`.
pub fn read_skill(cfg: &PluginsConfig, plugin: &str, name: &str) -> Result<String, String> {
    let plugin_cfg = plugin_or_err(cfg, plugin)?;
    let skills_dir = plugin_cfg
        .skills_dir
        .as_ref()
        .ok_or_else(|| format!("plugin '{plugin}' has no skills/ directory"))?;
    let path = skills_dir.join(name).join("SKILL.md");
    std::fs::read_to_string(&path).map_err(|e| {
        format!("failed to read skill '{name}' from plugin '{plugin}' ({}): {e}", path.display())
    })
}

/// Reads `<commands_dir>/<name>.md` and strips any YAML frontmatter, leaving
/// just the prompt-template body.
pub fn read_command(cfg: &PluginsConfig, plugin: &str, name: &str) -> Result<String, String> {
    let plugin_cfg = plugin_or_err(cfg, plugin)?;
    let commands_dir = plugin_cfg
        .commands_dir
        .as_ref()
        .ok_or_else(|| format!("plugin '{plugin}' has no commands/ directory"))?;
    let path = commands_dir.join(format!("{name}.md"));
    let raw = std::fs::read_to_string(&path).map_err(|e| {
        format!("failed to read command '{name}' from plugin '{plugin}' ({}): {e}", path.display())
    })?;
    Ok(strip_frontmatter(&raw).trim().to_string())
}

/// Reads `<agents_dir>/<name>.md` and strips any YAML frontmatter, leaving
/// just the agent's system-prompt body.
pub fn read_agent(cfg: &PluginsConfig, plugin: &str, name: &str) -> Result<String, String> {
    let plugin_cfg = plugin_or_err(cfg, plugin)?;
    let agents_dir = plugin_cfg
        .agents_dir
        .as_ref()
        .ok_or_else(|| format!("plugin '{plugin}' has no agents/ directory"))?;
    let path = agents_dir.join(format!("{name}.md"));
    let raw = std::fs::read_to_string(&path).map_err(|e| {
        format!("failed to read agent '{name}' from plugin '{plugin}' ({}): {e}", path.display())
    })?;
    let body = strip_frontmatter(&raw).trim();
    if body.is_empty() {
        return Err(format!("agent '{name}' in plugin '{plugin}' has an empty body"));
    }
    Ok(body.to_string())
}

/// Skill names available under a plugin's `skills/` directory: one
/// subdirectory per skill, each containing its own `SKILL.md`.
pub fn skill_names(dir: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().is_dir() && e.path().join("SKILL.md").is_file())
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect()
}

/// Command/agent names: one `<name>.md` file per entry.
pub fn md_stems(dir: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().and_then(|e| e.to_str()) == Some("md"))
        .filter_map(|e| e.path().file_stem().and_then(|s| s.to_str()).map(str::to_string))
        .collect()
}

// ---------------------------------------------------------------------------
// Global (non-plugin) skills and commands
// ---------------------------------------------------------------------------
//
// Skills and commands can also live outside any plugin, under one of four
// project/home root conventions (`.drift`, `.opencode`, `.claude`,
// `.agents`), each checked project-local first then global (home). This
// mirrors `SkillTool`'s own local search paths exactly -- kept here so the
// `/skill::<name>` and `/cmd::<name>` slash forms (global, no plugin) and
// the `skill`/`command` tools' unqualified-name fallback share one
// implementation instead of drifting apart.

/// The eight `(label, base_dir)` roots searched for global skills/commands,
/// in precedence order: project-local before global, `.drift` before
/// `.opencode` before `.claude` before `.agents`. `.opencode`'s global root
/// is `~/.config/opencode` (its own convention); every other root's global
/// form is simply `~/.<label>`.
fn global_search_roots(cwd: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for label in &[".drift", ".opencode", ".claude", ".agents"] {
        roots.push(cwd.join(label));
        if let Some(h) = home {
            let global_base = if *label == ".opencode" {
                h.join(".config").join("opencode")
            } else {
                h.join(label)
            };
            roots.push(global_base);
        }
    }
    roots
}

/// Reads `<root>/skills/<name>/SKILL.md` across the eight global search
/// roots, first match wins.
pub fn read_local_skill(cwd: &Path, home: Option<&Path>, name: &str) -> Result<String, String> {
    let mut searched = Vec::new();
    for root in global_search_roots(cwd, home) {
        let path = root.join("skills").join(name).join("SKILL.md");
        searched.push(path.display().to_string());
        if let Ok(content) = std::fs::read_to_string(&path) {
            return Ok(content);
        }
    }
    Err(format!(
        "skill '{name}' not found — searched:\n{}",
        searched.iter().map(|p| format!("  - {p}")).collect::<Vec<_>>().join("\n"),
    ))
}

/// Reads `<root>/commands/<name>.md` across the eight global search roots
/// (first match wins), stripping any YAML frontmatter.
pub fn read_local_command(cwd: &Path, home: Option<&Path>, name: &str) -> Result<String, String> {
    let mut searched = Vec::new();
    for root in global_search_roots(cwd, home) {
        let path = root.join("commands").join(format!("{name}.md"));
        searched.push(path.display().to_string());
        if let Ok(raw) = std::fs::read_to_string(&path) {
            return Ok(strip_frontmatter(&raw).trim().to_string());
        }
    }
    Err(format!(
        "command '{name}' not found — searched:\n{}",
        searched.iter().map(|p| format!("  - {p}")).collect::<Vec<_>>().join("\n"),
    ))
}

/// Lists every distinct skill name available across the eight global search
/// roots (deduplicated, unsorted -- callers sort as needed).
pub fn list_local_skills(cwd: &Path, home: Option<&Path>) -> Vec<String> {
    let mut names: Vec<String> = global_search_roots(cwd, home)
        .into_iter()
        .flat_map(|root| skill_names(&root.join("skills")))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Lists every distinct command name available across the eight global
/// search roots (deduplicated, unsorted -- callers sort as needed).
pub fn list_local_commands(cwd: &Path, home: Option<&Path>) -> Vec<String> {
    let mut names: Vec<String> = global_search_roots(cwd, home)
        .into_iter()
        .flat_map(|root| md_stems(&root.join("commands")))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins_config::PluginConfig;
    use std::collections::HashMap;

    fn cfg_with(name: &str, dir_field: impl FnOnce(&mut PluginConfig)) -> PluginsConfig {
        let mut plugin = PluginConfig {
            source: "local".to_string(),
            root: std::path::PathBuf::from("/tmp/does-not-matter"),
            agents_dir: None,
            commands_dir: None,
            skills_dir: None,
        };
        dir_field(&mut plugin);
        let mut plugins = HashMap::new();
        plugins.insert(name.to_string(), plugin);
        PluginsConfig { plugins }
    }

    #[test]
    fn strip_frontmatter_removes_yaml_block() {
        let text = "---\nname: demo\n---\nbody here";
        assert_eq!(strip_frontmatter(text), "body here");
    }

    #[test]
    fn strip_frontmatter_passthrough_without_block() {
        let text = "no frontmatter here";
        assert_eq!(strip_frontmatter(text), text);
    }

    #[test]
    fn read_skill_reads_skill_md() {
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join("skills");
        std::fs::create_dir_all(skills_dir.join("greet")).unwrap();
        std::fs::write(skills_dir.join("greet").join("SKILL.md"), "hello skill").unwrap();

        let cfg = cfg_with("demo", |p| p.skills_dir = Some(skills_dir));
        let content = read_skill(&cfg, "demo", "greet").unwrap();
        assert_eq!(content, "hello skill");
    }

    #[test]
    fn read_skill_errors_on_unknown_plugin() {
        let cfg = PluginsConfig::default();
        let err = read_skill(&cfg, "missing", "greet").unwrap_err();
        assert!(err.contains("no plugin named"));
    }

    #[test]
    fn read_command_strips_frontmatter() {
        let tmp = tempfile::tempdir().unwrap();
        let commands_dir = tmp.path().join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        std::fs::write(commands_dir.join("plan.md"), "---\nname: plan\n---\nplan body").unwrap();

        let cfg = cfg_with("demo", |p| p.commands_dir = Some(commands_dir));
        let content = read_command(&cfg, "demo", "plan").unwrap();
        assert_eq!(content, "plan body");
    }

    #[test]
    fn read_agent_rejects_empty_body() {
        let tmp = tempfile::tempdir().unwrap();
        let agents_dir = tmp.path().join("agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(agents_dir.join("empty.md"), "---\nname: empty\n---\n").unwrap();

        let cfg = cfg_with("demo", |p| p.agents_dir = Some(agents_dir));
        let err = read_agent(&cfg, "demo", "empty").unwrap_err();
        assert!(err.contains("empty body"));
    }

    #[test]
    fn skill_names_lists_only_dirs_with_skill_md() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("greet")).unwrap();
        std::fs::write(tmp.path().join("greet").join("SKILL.md"), "x").unwrap();
        std::fs::create_dir_all(tmp.path().join("no_skill_md")).unwrap();

        let mut names = skill_names(tmp.path());
        names.sort();
        assert_eq!(names, vec!["greet".to_string()]);
    }

    #[test]
    fn md_stems_lists_md_file_stems() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("plan.md"), "x").unwrap();
        std::fs::write(tmp.path().join("readme.txt"), "x").unwrap();

        let mut names = md_stems(tmp.path());
        names.sort();
        assert_eq!(names, vec!["plan".to_string()]);
    }

    #[test]
    fn read_local_skill_finds_project_local_drift_skill() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join(".drift").join("skills").join("greet");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "hi there").unwrap();

        let content = read_local_skill(tmp.path(), None, "greet").unwrap();
        assert_eq!(content, "hi there");
    }

    #[test]
    fn read_local_skill_precedence_drift_beats_claude() {
        let tmp = tempfile::tempdir().unwrap();
        let drift_dir = tmp.path().join(".drift").join("skills").join("greet");
        std::fs::create_dir_all(&drift_dir).unwrap();
        std::fs::write(drift_dir.join("SKILL.md"), "from .drift").unwrap();
        let claude_dir = tmp.path().join(".claude").join("skills").join("greet");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(claude_dir.join("SKILL.md"), "from .claude").unwrap();

        let content = read_local_skill(tmp.path(), None, "greet").unwrap();
        assert_eq!(content, "from .drift");
    }

    #[test]
    fn read_local_skill_errors_when_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let err = read_local_skill(tmp.path(), None, "missing").unwrap_err();
        assert!(err.contains("not found"));
    }

    #[test]
    fn read_local_command_strips_frontmatter() {
        let tmp = tempfile::tempdir().unwrap();
        let commands_dir = tmp.path().join(".agents").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        std::fs::write(commands_dir.join("plan.md"), "---\nname: plan\n---\nplan body").unwrap();

        let content = read_local_command(tmp.path(), None, "plan").unwrap();
        assert_eq!(content, "plan body");
    }

    #[test]
    fn list_local_skills_merges_and_dedupes_across_roots() {
        let tmp = tempfile::tempdir().unwrap();
        for (root, name) in [(".drift", "greet"), (".claude", "greet"), (".agents", "review")] {
            let dir = tmp.path().join(root).join("skills").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), "x").unwrap();
        }

        let names = list_local_skills(tmp.path(), None);
        assert_eq!(names, vec!["greet".to_string(), "review".to_string()]);
    }

    #[test]
    fn list_local_commands_merges_and_dedupes_across_roots() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".drift").join("commands")).unwrap();
        std::fs::write(tmp.path().join(".drift").join("commands").join("plan.md"), "x").unwrap();
        std::fs::create_dir_all(tmp.path().join(".claude").join("commands")).unwrap();
        std::fs::write(tmp.path().join(".claude").join("commands").join("plan.md"), "x").unwrap();
        std::fs::create_dir_all(tmp.path().join(".agents").join("commands")).unwrap();
        std::fs::write(tmp.path().join(".agents").join("commands").join("review.md"), "x").unwrap();

        let names = list_local_commands(tmp.path(), None);
        assert_eq!(names, vec!["plan".to_string(), "review".to_string()]);
    }
}
