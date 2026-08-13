//! Hook configuration (`hooks.yaml`) — user-defined shell commands that run
//! automatically at specific points in a session's lifecycle (before/after a
//! tool call, at session start/end, etc.), mirroring Claude Code's hooks
//! feature (command-type hooks only for now; see
//! `docs/hooks-design.md`-equivalent design discussion).
//!
//! Mirrors [`crate::mcp_config`]'s shape (own YAML file, project + global,
//! `load`/`save`) with one deliberate difference: MCP servers merge by name
//! (project overrides global), but hooks for the same event concatenate --
//! every matching hook from both files runs, since a project hook augmenting
//! (rather than replacing) a user's global hooks is the useful default and
//! matches Claude Code's own "hooks merge across settings levels" behavior.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const DEFAULT_CONFIG_DIR: &str = ".drift";
pub const DEFAULT_CONFIG_FILE: &str = "hooks.yaml";

/// The lifecycle points a hook can run at. Deliberately a subset of Claude
/// Code's ~30 events -- only the ones with a real analog in drift's ACP
/// loop. See the design discussion for the full event-taxonomy mapping and
/// why the rest (subagents, worktrees, tasks, elicitation, ...) are out of
/// scope until drift has the underlying concept to hook into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HookEvent {
    SessionStart,
    SessionEnd,
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    PostToolUseFailure,
    Stop,
    PreCompact,
    PostCompact,
    Notification,
}

impl HookEvent {
    /// All events, in the order they can fire within a session -- used for
    /// deterministic iteration (e.g. config validation, `drift hooks list`).
    pub const ALL: [HookEvent; 10] = [
        HookEvent::SessionStart,
        HookEvent::UserPromptSubmit,
        HookEvent::PreToolUse,
        HookEvent::PostToolUse,
        HookEvent::PostToolUseFailure,
        HookEvent::PreCompact,
        HookEvent::PostCompact,
        HookEvent::Stop,
        HookEvent::Notification,
        HookEvent::SessionEnd,
    ];

    /// The event's name exactly as written in `hooks.yaml` and as the
    /// `hook_event_name` value in a hook's JSON input -- both are the same
    /// string, matching Claude Code's convention of using the Rust-style
    /// PascalCase event name verbatim in config and on the wire.
    pub fn as_str(&self) -> &'static str {
        match self {
            HookEvent::SessionStart => "SessionStart",
            HookEvent::SessionEnd => "SessionEnd",
            HookEvent::UserPromptSubmit => "UserPromptSubmit",
            HookEvent::PreToolUse => "PreToolUse",
            HookEvent::PostToolUse => "PostToolUse",
            HookEvent::PostToolUseFailure => "PostToolUseFailure",
            HookEvent::Stop => "Stop",
            HookEvent::PreCompact => "PreCompact",
            HookEvent::PostCompact => "PostCompact",
            HookEvent::Notification => "Notification",
        }
    }
}

/// A single hook handler: the shell command that runs when its enclosing
/// [`MatcherGroup`] matches. Command hooks only for v1 -- no `type` field,
/// unlike Claude Code, since there is exactly one handler kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookHandler {
    /// Shell command to execute (always shell form: passed to `sh -c`
    /// equivalent; no exec-form/`args` distinction for v1 -- see the design
    /// discussion's rationale for staying close to Claude Code's simplest
    /// path first).
    pub command: String,
    /// Seconds before the hook is killed and treated as a non-blocking
    /// timeout. `None` uses the event's default (see `run_hooks`'s doc).
    #[serde(default)]
    pub timeout: Option<u64>,
}

/// One matcher group: a filter (which tool names / session-start sources /
/// etc. this group applies to) plus the handlers that run when it matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatcherGroup {
    /// Filter expression. `None`, `Some("")`, or `Some("*")` match
    /// everything. See [`matches`] for the full evaluation rules.
    #[serde(default)]
    pub matcher: Option<String>,
    pub hooks: Vec<HookHandler>,
}

/// Top-level `hooks.yaml` shape: one list of matcher groups per event.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(default)]
    pub hooks: HashMap<String, Vec<MatcherGroup>>,
}

#[derive(Debug, Error)]
pub enum HooksConfigError {
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("YAML parsing error: {0}")]
    YamlError(#[from] serde_yaml::Error),
}

fn config_path_from(base: &Path) -> PathBuf {
    base.join(DEFAULT_CONFIG_DIR).join(DEFAULT_CONFIG_FILE)
}

impl HooksConfig {
    /// Loads from a specific file path. A missing or empty file yields an
    /// empty config rather than an error, matching `mcp_config`/`plugins_config`.
    pub fn load_from_path(path: &Path) -> Result<Self, HooksConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = fs::read_to_string(path)?;
        if content.trim().is_empty() {
            return Ok(Self::default());
        }
        Ok(serde_yaml::from_str(&content)?)
    }

    /// The project config path: `<base>/.drift/hooks.yaml`.
    pub fn project_config_path(base: &Path) -> PathBuf {
        config_path_from(base)
    }

    /// The global config path: `~/.drift/hooks.yaml`.
    pub fn global_config_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(DEFAULT_CONFIG_DIR)
            .join(DEFAULT_CONFIG_FILE)
    }

    /// Loads and merges the project and global configs: for each event, the
    /// project's matcher groups are appended after the global ones (global
    /// hooks always get a chance to run; project hooks add to them, they
    /// don't replace them -- see the module doc for why this differs from
    /// `mcp_config`'s override-by-name merge).
    pub fn load_merged(project_base: &Path) -> Result<Self, HooksConfigError> {
        let global = Self::load_from_path(&Self::global_config_path())?;
        let project = Self::load_from_path(&Self::project_config_path(project_base))?;

        let mut merged: HashMap<String, Vec<MatcherGroup>> = HashMap::new();
        for (event, groups) in global.hooks {
            merged.entry(event).or_default().extend(groups);
        }
        for (event, groups) in project.hooks {
            merged.entry(event).or_default().extend(groups);
        }
        Ok(Self { hooks: merged })
    }

    /// The matcher groups configured for `event`, if any (from the merged
    /// config; empty when neither file configures that event).
    pub fn groups_for(&self, event: HookEvent) -> &[MatcherGroup] {
        self.hooks.get(event.as_str()).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn save_to_path(&self, path: &Path) -> Result<(), HooksConfigError> {
        if let Some(parent) = path.parent().filter(|p| !p.exists()) {
            fs::create_dir_all(parent)?;
        }
        let yaml = serde_yaml::to_string(self)?;
        fs::write(path, yaml)?;
        Ok(())
    }
}

/// Evaluates whether `matcher` selects `value` (a tool name for
/// `PreToolUse`/`PostToolUse`/`PostToolUseFailure`, or an event-specific
/// discriminant such as `SessionStart`'s source -- see `HookEvent`'s
/// per-event doc for what each event matches on).
///
/// Three-tier rule, mirroring Claude Code's own matcher semantics:
/// 1. `None`, empty, or `"*"` matches everything.
/// 2. A pattern containing only letters, digits, `_`, `-`, spaces, `,`, and
///    `|` is treated as an exact string or a `|`/`,`-separated list of exact
///    strings (surrounding whitespace on each entry is trimmed).
/// 3. Anything else is compiled as an unanchored regular expression.
pub fn matches(matcher: Option<&str>, value: &str) -> bool {
    let Some(pattern) = matcher.map(str::trim).filter(|p| !p.is_empty() && *p != "*") else {
        return true;
    };

    let is_exact_match_charset =
        pattern.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | ' ' | ',' | '|'));

    if is_exact_match_charset {
        return pattern
            .split(['|', ','])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .any(|candidate| candidate == value);
    }

    regex::Regex::new(pattern).map(|re| re.is_match(value)).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_event_names_are_unique_and_yaml_roundtrip() {
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        for event in HookEvent::ALL {
            assert!(seen.insert(event.as_str()), "duplicate event name: {}", event.as_str());
            // The name is also what a hook script sees as `hook_event_name`
            // in its JSON input, so it must serialize identically to
            // `as_str()` -- catches an `as_str()` and a `#[derive(Serialize)]`
            // drifting apart if the enum grows a rename attribute later.
            let serialized = serde_json::to_value(event).unwrap();
            assert_eq!(serialized.as_str().unwrap(), event.as_str());
        }
    }

    #[test]
    fn missing_file_yields_empty_config() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hooks.yaml");
        let cfg = HooksConfig::load_from_path(&path).unwrap();
        assert!(cfg.hooks.is_empty());
    }

    #[test]
    fn empty_file_yields_empty_config() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hooks.yaml");
        std::fs::write(&path, "").unwrap();
        let cfg = HooksConfig::load_from_path(&path).unwrap();
        assert!(cfg.hooks.is_empty());
    }

    #[test]
    fn roundtrip_serialize_deserialize() {
        let mut hooks = HashMap::new();
        hooks.insert(
            "PreToolUse".to_string(),
            vec![MatcherGroup {
                matcher: Some("shell_exec".to_string()),
                hooks: vec![HookHandler {
                    command: "./block-rm.sh".to_string(),
                    timeout: Some(30),
                }],
            }],
        );
        let cfg = HooksConfig { hooks };

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hooks.yaml");
        cfg.save_to_path(&path).unwrap();
        let loaded = HooksConfig::load_from_path(&path).unwrap();
        assert_eq!(loaded, cfg);
    }

    /// Exercises the same concatenation logic `load_merged` uses, but on two
    /// explicit temp-dir paths instead of the real `~/.drift/hooks.yaml`
    /// global path -- `load_merged` itself always resolves the global path
    /// via `dirs::home_dir()`, which tests must not depend on (parallel
    /// tests would race any attempt to override `HOME`).
    fn merge_configs(global: HooksConfig, project: HooksConfig) -> HooksConfig {
        let mut merged: HashMap<String, Vec<MatcherGroup>> = HashMap::new();
        for (event, groups) in global.hooks {
            merged.entry(event).or_default().extend(groups);
        }
        for (event, groups) in project.hooks {
            merged.entry(event).or_default().extend(groups);
        }
        HooksConfig { hooks: merged }
    }

    #[test]
    fn load_merged_concatenates_project_after_global() {
        let global_dir = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();

        let global_cfg = HooksConfig {
            hooks: HashMap::from([(
                "Stop".to_string(),
                vec![MatcherGroup {
                    matcher: None,
                    hooks: vec![HookHandler { command: "global-hook.sh".into(), timeout: None }],
                }],
            )]),
        };
        let global_path = global_dir.path().join("hooks.yaml");
        global_cfg.save_to_path(&global_path).unwrap();

        let project_cfg = HooksConfig {
            hooks: HashMap::from([(
                "Stop".to_string(),
                vec![MatcherGroup {
                    matcher: None,
                    hooks: vec![HookHandler { command: "project-hook.sh".into(), timeout: None }],
                }],
            )]),
        };
        project_cfg.save_to_path(&HooksConfig::project_config_path(project_dir.path())).unwrap();

        let global = HooksConfig::load_from_path(&global_path).unwrap();
        let project =
            HooksConfig::load_from_path(&HooksConfig::project_config_path(project_dir.path()))
                .unwrap();
        let merged = merge_configs(global, project);

        let groups = merged.groups_for(HookEvent::Stop);
        assert_eq!(groups.len(), 2, "both global and project groups must be present");
        assert_eq!(groups[0].hooks[0].command, "global-hook.sh");
        assert_eq!(groups[1].hooks[0].command, "project-hook.sh");
    }

    #[test]
    fn matches_none_or_star_matches_everything() {
        assert!(matches(None, "shell_exec"));
        assert!(matches(Some(""), "shell_exec"));
        assert!(matches(Some("*"), "shell_exec"));
    }

    #[test]
    fn matches_exact_string() {
        assert!(matches(Some("shell_exec"), "shell_exec"));
        assert!(!matches(Some("shell_exec"), "file_edit"));
    }

    #[test]
    fn matches_pipe_and_comma_separated_list() {
        assert!(matches(Some("file_edit|file_write"), "file_write"));
        assert!(matches(Some("file_edit, file_write"), "file_write"));
        assert!(!matches(Some("file_edit|file_write"), "shell_exec"));
    }

    #[test]
    fn matches_regex_when_pattern_has_special_characters() {
        assert!(matches(Some("^file_"), "file_edit"));
        assert!(!matches(Some("^file_"), "shell_exec"));
        assert!(matches(Some("mcp__.*"), "mcp__memory__store"));
    }

    #[test]
    fn matches_invalid_regex_fails_closed() {
        // An unbalanced group is not valid regex; failing closed (no match)
        // is safer than panicking or matching everything.
        assert!(!matches(Some("(unclosed"), "anything"));
    }
}
