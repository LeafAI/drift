//! Named agents: a system prompt + identity. Agents are defined as
//! Markdown files with YAML frontmatter (Claude Code-compatible) and
//! discovered across precedence-ordered roots, with two built-ins.

use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// A resolved agent: an identity plus its system prompt.
#[derive(Debug, Clone, PartialEq)]
pub struct Agent {
    pub name: String,
    pub system_prompt: String,
}

/// Only `name` is consumed; serde silently ignores `description`/`tools`/`model`.
#[derive(Deserialize)]
struct Frontmatter {
    name: Option<String>,
}

/// Parse one agent file. Returns `None` when there is no frontmatter block,
/// `name` is missing/empty, or the body is empty.
pub fn parse_agent(contents: &str) -> Option<Agent> {
    let trimmed = contents.trim_start();
    let after_open = trimmed.strip_prefix("---\n").or_else(|| trimmed.strip_prefix("---\r\n"))?;
    // Closing delimiter begins at a line that is exactly "---".
    let close = after_open.find("\n---")?;
    let yaml = &after_open[..close];
    // Body is everything after the line containing the closing "---".
    let after_close = &after_open[close + 1..];
    let body = after_close.split_once('\n').map(|x| x.1).unwrap_or("").trim();

    let fm: Frontmatter = serde_yaml::from_str(yaml).ok()?;
    let name = fm.name?.trim().to_string();
    if name.is_empty() || body.is_empty() {
        return None;
    }
    Some(Agent { name, system_prompt: body.to_string() })
}

/// The agents compiled into the binary. Embedded `.md` files are parsed by
/// the same path as user files, so the format has one implementation. A panic
/// here means a built-in file is malformed — caught by the unit test.
///
/// `coding` is language-neutral. `coding-rust` adds Rust and cargo guidance and `coding-drift`
/// adds this workspace's own conventions on top of that, so a session only carries the language
/// and repository material it needs. Every request resends the system prompt.
pub fn builtin_agents() -> Vec<Agent> {
    const CODING: &str = include_str!("agents/builtin/coding.md");
    const CODING_RUST: &str = include_str!("agents/builtin/coding-rust.md");
    const CODING_DRIFT: &str = include_str!("agents/builtin/coding-drift.md");
    const GENERAL: &str = include_str!("agents/builtin/general.md");
    [CODING, CODING_RUST, CODING_DRIFT, GENERAL]
        .iter()
        .map(|src| parse_agent(src).expect("built-in agent file must be valid"))
        .collect()
}

/// Discover all agents, merged so the highest-precedence definition per name
/// wins. Built-ins are the lowest layer; then (lowest→highest file roots):
/// `~/.claude/agents`, `~/.agents`, `./.claude/agents`, `./.agents`.
pub fn discover_agents(cwd: &Path, home: Option<&Path>) -> HashMap<String, Agent> {
    let mut map: HashMap<String, Agent> = HashMap::new();
    for agent in builtin_agents() {
        map.insert(agent.name.clone(), agent);
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(h) = home {
        roots.push(h.join(".claude/agents"));
        roots.push(h.join(".agents"));
    }
    roots.push(cwd.join(".claude/agents"));
    roots.push(cwd.join(".agents"));
    for root in roots {
        load_dir_into(&root, &mut map);
    }
    map
}

/// Parse every `*.md` file in `dir` (if it exists) into `map`, overwriting
/// lower-precedence entries. Malformed files warn and are skipped.
fn load_dir_into(dir: &Path, map: &mut HashMap<String, Agent>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return, // missing dir is simply empty
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let contents = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("skipping unreadable agent file {:?}: {}", path, e);
                continue;
            }
        };
        match parse_agent(&contents) {
            Some(agent) => {
                map.insert(agent.name.clone(), agent);
            }
            None => tracing::warn!(
                "skipping malformed agent file {:?} (missing frontmatter/name or empty body)",
                path
            ),
        }
    }
}

/// Resolve the active agent: `flag` wins, else `config_default`, else `coding`.
/// Returns `Err` (message lists available names) when the chosen name is unknown.
pub fn resolve_active_agent(
    agents: &HashMap<String, Agent>,
    flag: Option<&str>,
    config_default: Option<&str>,
) -> Result<Agent, String> {
    let name = flag.or(config_default).unwrap_or("coding");
    agents.get(name).cloned().ok_or_else(|| {
        let mut names: Vec<&str> = agents.keys().map(|s| s.as_str()).collect();
        names.sort_unstable();
        format!("unknown agent '{}'. Available agents: {}", name, names.join(", "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write_agent(dir: &Path, file: &str, name: &str, body: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(file), format!("---\nname: {name}\n---\n{body}\n")).unwrap();
    }

    fn map_with(names: &[&str]) -> HashMap<String, Agent> {
        names
            .iter()
            .map(|n| {
                (n.to_string(), Agent { name: n.to_string(), system_prompt: format!("p-{n}") })
            })
            .collect()
    }

    #[test]
    fn discovery_includes_builtins_when_no_files() {
        let cwd = tempdir().unwrap();
        let home = tempdir().unwrap();
        let map = discover_agents(cwd.path(), Some(home.path()));
        for name in ["coding", "coding-rust", "coding-drift", "general"] {
            assert!(map.contains_key(name), "missing built-in {name}");
        }
    }

    fn builtin(name: &str) -> String {
        builtin_agents()
            .into_iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("built-in agent {name} exists"))
            .system_prompt
    }

    #[test]
    fn the_generic_coding_agent_carries_no_language_or_repository_material() {
        let coding = builtin("coding");
        for word in [
            "cargo",
            "Cargo",
            "clippy",
            "rustfmt",
            "thiserror",
            "tokio",
            "E0599",
            "unwrap",
            "drift-core",
        ] {
            assert!(!coding.contains(word), "coding mentions {word:?}");
        }
    }

    #[test]
    fn the_rust_agent_is_the_generic_one_plus_rust_guidance() {
        let (coding, rust) = (builtin("coding"), builtin("coding-rust"));
        assert!(rust.starts_with(coding.trim_end()), "everything generic comes first, unchanged");
        for need in ["cargo clippy", "E0599", "unwrap", "thiserror"] {
            assert!(rust.contains(need), "coding-rust lacks {need:?}");
        }
        assert!(!rust.contains("crates/drift-core"), "no repository layout in the Rust agent");
    }

    /// Every `- \`tool\`: ...` entry in a built-in prompt must name a tool
    /// the model can really call, and every `\`param\`` mentioned in that
    /// entry must be a real parameter of that tool. A stale description
    /// (a parameter that was renamed, a tool whose behaviour changed)
    /// silently teaches the model to call tools wrongly.
    #[test]
    fn builtin_prompt_tool_guidance_matches_the_real_tool_schemas() {
        let registry = crate::build_tool_registry(&crate::config::DriftConfig::default(), None);
        let special: &[&str] = &[
            drift_tools::ASK_USER_TOOL_NAME,
            drift_tools::PLAN_TOOL_NAME,
            drift_tools::COMPACT_TOOL_NAME,
            drift_tools::SCHEDULE_WAKEUP_TOOL_NAME,
            drift_tools::SESSION_INFO_UPDATE_TOOL_NAME,
            drift_tools::DELEGATE_TOOL_NAME,
            drift_tools::DELEGATION_CHECK_TOOL_NAME,
            drift_tools::CODE_EXEC_TOOL_NAME,
            drift_tools::WEB_CRAWL_TOOL_NAME,
        ];
        // `- \`tool\`: rest` -> (tool, rest)
        fn tool_entry(line: &str) -> Option<(&str, &str)> {
            let rest = line.strip_prefix("- `")?;
            let (tool, rest) = rest.split_once("`: ")?;
            tool.bytes().all(|b| b.is_ascii_lowercase() || b == b'_').then_some((tool, rest))
        }
        // Every `\`word\`` in `text` made only of [a-z_].
        fn backticked(text: &str) -> Vec<&str> {
            text.split('`')
                .skip(1)
                .step_by(2)
                .filter(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
                .collect()
        }
        let mut problems = Vec::new();
        for agent in builtin_agents() {
            for line in agent.system_prompt.lines() {
                let Some((tool, rest)) = tool_entry(line) else { continue };
                let Some(t) = registry.get(tool) else {
                    if !special.contains(&tool) {
                        problems.push(format!("{}: `{tool}` is not a tool", agent.name));
                    }
                    continue;
                };
                let schema = t.schema_with_timeout();
                let props: Vec<String> = schema
                    .as_object()
                    .and_then(|s| s.get("properties"))
                    .and_then(|p| p.as_object())
                    .map(|p| p.keys().cloned().collect())
                    .unwrap_or_default();
                for name in backticked(rest) {
                    // Other tools and the shell commands they replace are
                    // legitimate mentions; anything else must be a parameter.
                    let is_tool = registry.get(name).is_some() || special.contains(&name);
                    let is_shell_cmd =
                        ["cat", "grep", "find", "ls", "cp", "mv", "rm"].contains(&name);
                    if !is_tool
                        && !is_shell_cmd
                        && !props.iter().any(|k| k == name)
                        && name != "true"
                    {
                        problems.push(format!(
                            "{}: `{tool}` guidance mentions `{name}`, not one of its parameters {props:?}",
                            agent.name
                        ));
                    }
                }
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn the_drift_agent_adds_this_workspaces_conventions_to_the_rust_one() {
        let (rust, drift) = (builtin("coding-rust"), builtin("coding-drift"));
        assert!(drift.starts_with(rust.trim_end()));
        assert!(drift.contains("crates/drift-core"));
        assert!(drift.contains("Drift workspace structure"));
    }

    #[test]
    fn the_coverage_target_is_the_industry_level_not_eighty_percent() {
        for name in ["coding", "coding-rust", "coding-drift"] {
            let prompt = builtin(name);
            assert!(!prompt.contains("80%"), "{name} still asks for 80%");
            assert!(prompt.contains("70% test coverage"), "{name} lost the coverage target");
        }
    }

    #[test]
    fn the_process_rules_that_were_not_asked_to_change_are_still_there() {
        let coding = builtin("coding");
        for rule in [
            "Test-Driven Development",
            "Planning and clarifying",
            "Code review",
            "run the project's build or type-check command",
            "Never swallow errors silently",
        ] {
            assert!(coding.contains(rule), "coding lost {rule:?}");
        }
    }

    #[test]
    fn the_generic_prompt_stays_short() {
        // It is sent with every model call, so each rule has to earn its place.
        assert!(
            builtin("coding").len() < 8_000,
            "generic prompt is {} bytes",
            builtin("coding").len()
        );
    }

    #[test]
    fn user_file_overrides_builtin() {
        let cwd = tempdir().unwrap();
        let home = tempdir().unwrap();
        write_agent(&home.path().join(".claude/agents"), "coding.md", "coding", "CUSTOM CODING");
        let map = discover_agents(cwd.path(), Some(home.path()));
        assert_eq!(map["coding"].system_prompt, "CUSTOM CODING");
    }

    #[test]
    fn project_overrides_user_and_neutral_overrides_claude() {
        let cwd = tempdir().unwrap();
        let home = tempdir().unwrap();
        write_agent(&home.path().join(".claude/agents"), "x.md", "x", "USER_CLAUDE");
        write_agent(&home.path().join(".agents"), "x.md", "x", "USER_NEUTRAL");
        write_agent(&cwd.path().join(".claude/agents"), "x.md", "x", "PROJECT_CLAUDE");
        write_agent(&cwd.path().join(".agents"), "x.md", "x", "PROJECT_NEUTRAL");
        let map = discover_agents(cwd.path(), Some(home.path()));
        assert_eq!(map["x"].system_prompt, "PROJECT_NEUTRAL");
    }

    #[test]
    fn malformed_file_is_skipped_not_fatal() {
        let cwd = tempdir().unwrap();
        let home = tempdir().unwrap();
        let dir = cwd.path().join(".agents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("bad.md"), "no frontmatter here").unwrap();
        write_agent(&dir, "good.md", "good", "GOOD");
        let map = discover_agents(cwd.path(), Some(home.path()));
        assert!(map.contains_key("good"));
        assert!(!map.contains_key("bad"));
    }

    #[test]
    fn resolve_defaults_to_coding() {
        let m = map_with(&["coding", "general"]);
        assert_eq!(resolve_active_agent(&m, None, None).unwrap().name, "coding");
    }

    #[test]
    fn resolve_config_default_beats_coding() {
        let m = map_with(&["coding", "general"]);
        assert_eq!(resolve_active_agent(&m, None, Some("general")).unwrap().name, "general");
    }

    #[test]
    fn resolve_flag_beats_config_default() {
        let m = map_with(&["coding", "general", "reviewer"]);
        assert_eq!(
            resolve_active_agent(&m, Some("reviewer"), Some("general")).unwrap().name,
            "reviewer"
        );
    }

    #[test]
    fn resolve_unknown_flag_errors_with_names() {
        let m = map_with(&["coding", "general"]);
        let err = resolve_active_agent(&m, Some("nope"), None).unwrap_err();
        assert!(err.contains("nope"));
        assert!(err.contains("coding"));
        assert!(err.contains("general"));
    }

    #[test]
    fn parses_valid_agent_file() {
        let src = "---\nname: coding\ndescription: x\ntools: file_read\nmodel: inherit\n---\nYou are a coding agent.\n";
        let agent = parse_agent(src).expect("should parse");
        assert_eq!(agent.name, "coding");
        assert_eq!(agent.system_prompt, "You are a coding agent.");
    }

    #[test]
    fn tolerates_unknown_frontmatter_fields() {
        let src = "---\nname: r\ncolor: blue\nwhatever: 42\n---\nBody text.\n";
        let agent = parse_agent(src).expect("should parse despite unknown fields");
        assert_eq!(agent.name, "r");
    }

    #[test]
    fn rejects_missing_frontmatter() {
        assert!(parse_agent("Just a body, no frontmatter.").is_none());
    }

    #[test]
    fn rejects_missing_name() {
        let src = "---\ndescription: no name here\n---\nBody.\n";
        assert!(parse_agent(src).is_none());
    }

    #[test]
    fn rejects_empty_body() {
        let src = "---\nname: empty\n---\n   \n";
        assert!(parse_agent(src).is_none());
    }

    #[test]
    fn builtins_parse_and_are_well_formed() {
        let builtins = builtin_agents();
        let names: Vec<&str> = builtins.iter().map(|a| a.name.as_str()).collect();
        assert!(names.contains(&"coding"), "coding builtin must exist");
        assert!(names.contains(&"general"), "general builtin must exist");
        for a in &builtins {
            assert!(!a.system_prompt.is_empty(), "{} prompt must be non-empty", a.name);
            // Both built-ins must steer the model toward plan-first, ask-when-unsure.
            assert!(
                a.system_prompt.contains("plan"),
                "{} prompt must reference the plan tool",
                a.name
            );
            assert!(
                a.system_prompt.contains("ask_user"),
                "{} prompt must reference the ask_user tool",
                a.name
            );
            // Both built-ins must instruct the model to set a proper session
            // title early, via the session_info_update tool, rather than
            // leaving the client stuck with a generic placeholder name.
            assert!(
                a.system_prompt.contains("session_info_update"),
                "{} prompt must instruct the model to call session_info_update",
                a.name
            );
        }
        let coding = builtins.iter().find(|a| a.name == "coding").unwrap();
        assert!(coding.system_prompt.contains("file_edit"), "coding must reference drift tools");
        assert!(
            !coding.system_prompt.contains("TodoWrite"),
            "coding must not reference Claude Code-only tools"
        );
    }
}
