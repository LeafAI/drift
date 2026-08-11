//! Plugin-namespaced invocation forms: `/skill:<plugin>:<skill>`,
//! `/cmd:<plugin>:<command>`, and `/agent:<plugin>:<agent>`, each with an
//! optional trailing `description`. The third (`:<skill>`/`:<command>`/
//! `:<agent>`) segment is itself optional: `/skill:<plugin>` alone lists
//! that plugin's available skills instead of running one. The plugin
//! segment is *also* optional: bare `/skill:`, or the colon-less `/skill`
//! (equivalent once nothing follows), lists every installed plugin instead
//! of erroring.
//!
//! A doubled colon with an empty plugin segment but a present name segment
//! (`/skill::<name>`, `/cmd::<name>`, `/agent::<name>`) means "global" --
//! resolve `<name>` against the non-plugin sources instead of any specific
//! plugin: for `/skill`/`/cmd`, the eight `.drift`/`.opencode`/`.claude`/
//! `.agents` project-then-home search roots ([`drift_tools::plugin_content`]);
//! for `/agent`, [`crate::agents::discover_agents`] (built-ins plus
//! `~/.claude/agents`, `~/.agents`, `./.claude/agents`, `./.agents`).
//!
//! Unlike the built-in slash commands in [`crate::slash`] (which always
//! short-circuit the turn with a locally-computed reply), `/skill` and
//! `/cmd` resolve to a **prompt substitution**: the referenced file's
//! content (skill body, or command body with frontmatter stripped) replaces
//! the user's typed text and a real turn runs against it, with
//! `description` appended as extra context. `/agent` additionally switches
//! the session's active system prompt (see [`crate::acp_server`]'s
//! `handle_prompt_request`, which is the only caller and owns the resulting
//! turn-continuation decision) — this module only resolves *what* to do,
//! not the session-mutation side effects. The list form (no third segment,
//! plugin or global) is informational only: it always ends the turn with
//! the listing text, never runs anything.
//!
//! Resolution failure (unknown plugin, missing file, plugin has no matching
//! directory) is reported as `Err(String)` so the caller can reply with an
//! error and end the turn, mirroring how other slash commands report usage
//! errors.

use drift_tools::plugins_config::PluginsConfig;

/// A parsed `/skill:`, `/cmd:`, or `/agent:` invocation, before resolution
/// against the installed-plugins registry (or, for [`Self::Global`], the
/// non-plugin local sources).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginInvocation {
    /// `/skill:<plugin>[:<skill> [description]]` — `name: None` lists the
    /// plugin's available skills instead of running one.
    Skill { plugin: String, name: Option<String>, description: Option<String> },
    /// `/cmd:<plugin>[:<command> [description]]` — `name: None` lists the
    /// plugin's available commands instead of running one.
    Cmd { plugin: String, name: Option<String>, description: Option<String> },
    /// `/agent:<plugin>[:<agent> [description]]` — `name: None` lists the
    /// plugin's available agents instead of switching to one.
    Agent { plugin: String, name: Option<String>, description: Option<String> },
    /// Bare `/skill:`, `/cmd:`, or `/agent:` — both the plugin and name
    /// segments are omitted, so this lists every installed plugin instead
    /// of erroring. `kind` is which of the three prefixes triggered it
    /// (`"skill"`, `"cmd"`, or `"agent"`), used only to word the listing's
    /// "drill down with" hint using the matching invocation prefix.
    ListPlugins { kind: &'static str },
    /// `/skill::<name>`, `/cmd::<name>`, or `/agent::<name>` — the doubled
    /// colon's empty plugin segment means "no plugin, look at the global
    /// (non-plugin) sources instead". `kind` is `"skill"`/`"cmd"`/`"agent"`.
    Global { kind: &'static str, name: String, description: Option<String> },
}

/// What a resolved invocation means for the current turn. `Prompt` replaces
/// the user's text and lets the normal turn flow continue; `AgentSwitch`
/// additionally carries the new system prompt for the caller to install;
/// `List` is purely informational and always ends the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginResolution {
    /// Replace the effective user prompt with this text and proceed as a
    /// normal turn.
    Prompt(String),
    /// Replace the session's active system prompt with `system_prompt`; if
    /// `continuation` is present, also proceed as a normal turn with it as
    /// the user prompt (otherwise the turn ends with a switch confirmation).
    AgentSwitch { system_prompt: String, continuation: Option<String> },
    /// A listing of what's available (skills/commands/agents in a plugin),
    /// to show the user as-is. The turn always ends here — there is nothing
    /// to run.
    List(String),
}

/// Recognizes a leading `/skill:`, `/cmd:`, or `/agent:` and parses its
/// `<plugin>[:<name> [description]]` argument. Returns `None` when `text`
/// doesn't start with one of those three prefixes (the caller should then
/// try [`crate::slash::parse_slash`] instead). A recognized prefix with no
/// plugin name at all (e.g. bare `/skill:`, or the colon-less bare
/// `/skill` — there is nothing left to glue a colon onto once both the
/// plugin and name segments are omitted, so both spellings are accepted)
/// parses to [`PluginInvocation::ListPlugins`] (lists every installed
/// plugin) rather than erroring; a recognized prefix with just a plugin
/// name (`/skill:<plugin>`) parses to `name: None` (list that plugin's
/// skills/commands/agents) rather than erroring either. An *empty* plugin
/// segment with a *present* name segment (`/skill::<name>`, doubled colon)
/// parses to [`PluginInvocation::Global`] -- "no plugin, use the global
/// (non-plugin) sources for `<name>`".
pub fn parse(text: &str) -> Option<Result<PluginInvocation, String>> {
    let trimmed = text.trim_start();
    let rest = trimmed.strip_prefix('/')?;

    const WORDS: &[&str] = &["skill", "cmd", "agent"];
    // Bare `/skill`, `/cmd`, `/agent` with no colon at all: since both the
    // plugin and name segments are omitted, there's nothing for a colon to
    // delimit, so this is equivalent to the trailing-colon `/skill:` form
    // below rather than an error or an unrelated command. Only an exact
    // match (mod trailing whitespace) counts -- `/skill something` lacks
    // the colon needed to separate a plugin argument, so it stays
    // unrecognized rather than being guessed at.
    if let Some(kind) = WORDS.iter().copied().find(|w| rest.trim_end() == *w) {
        return Some(Ok(PluginInvocation::ListPlugins { kind }));
    }

    const FORMS: &[(&str, &str)] = &[("skill:", "skill"), ("cmd:", "cmd"), ("agent:", "agent")];
    let (after, kind) = FORMS
        .iter()
        .find_map(|(prefix, kind)| rest.strip_prefix(prefix).map(|after| (after, *kind)))?;

    let mut tokens = after.splitn(2, char::is_whitespace);
    let head = tokens.next().unwrap_or("");
    let description = tokens.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);

    let mut head_parts = head.splitn(2, ':');
    let plugin = head_parts.next().unwrap_or("").trim();
    let name = head_parts.next().map(str::trim).filter(|s| !s.is_empty());
    if plugin.is_empty() {
        return Some(Ok(match name {
            // `/skill::<name>` -- doubled colon, empty plugin, present
            // name: global lookup for `<name>`.
            Some(name) => PluginInvocation::Global { kind, name: name.to_string(), description },
            // `/skill:` or `/skill::` with nothing after -- list plugins.
            None => PluginInvocation::ListPlugins { kind },
        }));
    }

    let plugin = plugin.to_string();
    let name = name.map(str::to_string);
    Some(Ok(match kind {
        "skill" => PluginInvocation::Skill { plugin, name, description },
        "cmd" => PluginInvocation::Cmd { plugin, name, description },
        _ => PluginInvocation::Agent { plugin, name, description },
    }))
}

/// Appends `description` to `content` as a clearly-delimited extra-context
/// block, when present; returns `content` unchanged otherwise.
fn with_description(content: &str, description: Option<&str>) -> String {
    match description {
        Some(d) => format!("{content}\n\n---\nAdditional context from the user: {d}"),
        None => content.to_string(),
    }
}

/// Resolves a parsed [`PluginInvocation`] against the installed-plugins
/// registry (`~/.drift/plugins.yaml`) and, for [`PluginInvocation::Global`]
/// / plugin listings, the non-plugin local sources rooted at the current
/// working directory and the user's home directory. `Err` messages are
/// meant to be shown directly to the user.
pub fn resolve(invocation: &PluginInvocation) -> Result<PluginResolution, String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    resolve_at(invocation, &PluginsConfig::global_config_path(), &cwd, dirs::home_dir().as_deref())
}

/// Testable core of [`resolve`]: takes an explicit config-file path, `cwd`,
/// and `home` so tests never touch the real `~/.drift/plugins.yaml` or the
/// real filesystem's global skill/command roots (and never need to mutate
/// the process-global `HOME` env var, which would race with other tests).
pub(crate) fn resolve_at(
    invocation: &PluginInvocation,
    config_path: &std::path::Path,
    cwd: &std::path::Path,
    home: Option<&std::path::Path>,
) -> Result<PluginResolution, String> {
    let cfg = PluginsConfig::load_from(config_path)
        .map_err(|e| format!("failed to load plugin registry: {e}"))?;

    use drift_tools::plugin_content as pc;

    match invocation {
        PluginInvocation::Skill { plugin, name: None, .. } => list_dir_entries(
            &cfg,
            plugin,
            "skill",
            "skill",
            |c| c.skills_dir.as_deref(),
            pc::skill_names,
        )
        .map(PluginResolution::List),
        PluginInvocation::Skill { plugin, name: Some(name), description } => {
            let content = pc::read_skill(&cfg, plugin, name)?;
            Ok(PluginResolution::Prompt(with_description(&content, description.as_deref())))
        }
        PluginInvocation::Cmd { plugin, name: None, .. } => list_dir_entries(
            &cfg,
            plugin,
            "command",
            "cmd",
            |c| c.commands_dir.as_deref(),
            pc::md_stems,
        )
        .map(PluginResolution::List),
        PluginInvocation::Cmd { plugin, name: Some(name), description } => {
            let content = pc::read_command(&cfg, plugin, name)?;
            Ok(PluginResolution::Prompt(with_description(&content, description.as_deref())))
        }
        PluginInvocation::Agent { plugin, name: None, .. } => list_dir_entries(
            &cfg,
            plugin,
            "agent",
            "agent",
            |c| c.agents_dir.as_deref(),
            pc::md_stems,
        )
        .map(PluginResolution::List),
        PluginInvocation::Agent { plugin, name: Some(name), description } => {
            let content = pc::read_agent(&cfg, plugin, name)?;
            Ok(PluginResolution::AgentSwitch {
                system_prompt: content,
                continuation: description.clone(),
            })
        }
        PluginInvocation::ListPlugins { kind } => {
            Ok(PluginResolution::List(list_plugins(&cfg, kind, cwd, home)))
        }
        PluginInvocation::Global { kind: "skill", name, description } => {
            let content = pc::read_local_skill(cwd, home, name)?;
            Ok(PluginResolution::Prompt(with_description(&content, description.as_deref())))
        }
        PluginInvocation::Global { kind: "cmd", name, description } => {
            let content = pc::read_local_command(cwd, home, name)?;
            Ok(PluginResolution::Prompt(with_description(&content, description.as_deref())))
        }
        PluginInvocation::Global { name, description, .. } => {
            // Only "agent" remains -- the third of the three recognized
            // `kind`s ("skill"/"cmd"/"agent").
            let discovered = crate::agents::discover_agents(cwd, home);
            let agent = discovered.get(name.as_str()).ok_or_else(|| {
                let mut names: Vec<&str> = discovered.keys().map(String::as_str).collect();
                names.sort_unstable();
                format!(
                    "no global agent named '{name}'. Available: {}",
                    if names.is_empty() { "(none)".to_string() } else { names.join(", ") }
                )
            })?;
            Ok(PluginResolution::AgentSwitch {
                system_prompt: agent.system_prompt.clone(),
                continuation: description.clone(),
            })
        }
    }
}

/// Lists every installed plugin that has a `<kind>s/` directory (skills,
/// commands, or agents), plus a leading `global` section for the
/// non-plugin sources -- the eight local search roots for skills/commands,
/// or [`crate::agents::discover_agents`] for agents -- formatted as a
/// Markdown bullet list. `kind` is also the actual slash-invocation prefix
/// (`skill`/`cmd`/`agent`), used verbatim in the "drill down with" hints.
/// Plugins with none of that kind's content are omitted -- listing them
/// would only lead to a dead end; the `global` section is included even
/// when empty, so its own listing hint (`/{kind}::<name>`) stays visible.
fn list_plugins(
    cfg: &PluginsConfig,
    kind: &str,
    cwd: &std::path::Path,
    home: Option<&std::path::Path>,
) -> String {
    fn dir_of<'a>(
        c: &'a drift_tools::plugins_config::PluginConfig,
        kind: &str,
    ) -> Option<&'a std::path::Path> {
        match kind {
            "skill" => c.skills_dir.as_deref(),
            "cmd" => c.commands_dir.as_deref(),
            _ => c.agents_dir.as_deref(),
        }
    }
    let noun_label = if kind == "cmd" { "command" } else { kind };

    let global_names: Vec<String> = match kind {
        "skill" => drift_tools::plugin_content::list_local_skills(cwd, home),
        "cmd" => drift_tools::plugin_content::list_local_commands(cwd, home),
        _ => {
            let mut names: Vec<String> =
                crate::agents::discover_agents(cwd, home).into_keys().collect();
            names.sort_unstable();
            names
        }
    };

    let mut plugin_names: Vec<&str> = cfg
        .plugins
        .iter()
        .filter(|(_, c)| dir_of(c, kind).is_some())
        .map(|(n, _)| n.as_str())
        .collect();
    plugin_names.sort_unstable();

    if global_names.is_empty() && plugin_names.is_empty() {
        return format!(
            "No {noun_label}s are available, globally or from any installed plugin. \
             See `drift plugin list` (or `drift plugin install`) to check what's installed."
        );
    }

    let mut out = String::new();
    out.push_str(&format!("Available {noun_label}s:\n\n"));

    out.push_str("global:\n");
    if global_names.is_empty() {
        out.push_str(&format!("  (none — invoke with `/{kind}::<name>` once one exists)\n"));
    } else {
        for n in &global_names {
            out.push_str(&format!("  - {n}\n"));
        }
        out.push_str(&format!("  Invoke with `/{kind}::<name>`.\n"));
    }

    for plugin in &plugin_names {
        out.push_str(&format!("\n{plugin}:\n"));
        out.push_str(&format!("  List with `/{kind}:{plugin}`.\n"));
    }

    out
}

/// Lists the names available under a plugin's `<noun_label>`-relevant
/// directory (skills/commands/agents), formatted as a Markdown bullet list
/// for direct display. `noun_label` is the human-readable word used in the
/// listing's prose ("skill"/"command"/"agent"); `invoke_prefix` is the
/// actual slash-invocation prefix used in the "invoke with" hint (`skill`
/// and `agent` match their noun, but `cmd` does not: `/cmd:...`, never
/// `/command:...`). `dir_of` selects which of the plugin's three
/// directories is relevant; `names_of` extracts the invocable names from
/// that directory's entries (skills are subdirectories named after the
/// skill; commands/agents are `<name>.md` files).
fn list_dir_entries(
    cfg: &PluginsConfig,
    plugin: &str,
    noun_label: &str,
    invoke_prefix: &str,
    dir_of: impl Fn(&drift_tools::plugins_config::PluginConfig) -> Option<&std::path::Path>,
    names_of: impl Fn(&std::path::Path) -> Vec<String>,
) -> Result<String, String> {
    let plugin_cfg = drift_tools::plugin_content::plugin_or_err(cfg, plugin)?;
    let dir = dir_of(plugin_cfg)
        .ok_or_else(|| format!("plugin '{plugin}' has no {noun_label}s/ directory"))?;
    let mut names = names_of(dir);
    names.sort();
    if names.is_empty() {
        return Ok(format!("Plugin '{plugin}' has no {noun_label}s."));
    }
    let bullets: String = names.iter().map(|n| format!("- {n}\n")).collect();
    Ok(format!(
        "Available {noun_label}s in plugin '{plugin}':\n{bullets}\nInvoke with \
         `/{invoke_prefix}:{plugin}:<name>`."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_skill_invocation_without_description() {
        let parsed = parse("/skill:demo:greet").unwrap().unwrap();
        assert_eq!(
            parsed,
            PluginInvocation::Skill {
                plugin: "demo".to_string(),
                name: Some("greet".to_string()),
                description: None
            }
        );
    }

    #[test]
    fn parses_cmd_invocation_with_description() {
        let parsed = parse("/cmd:demo:plan add a login page").unwrap().unwrap();
        assert_eq!(
            parsed,
            PluginInvocation::Cmd {
                plugin: "demo".to_string(),
                name: Some("plan".to_string()),
                description: Some("add a login page".to_string())
            }
        );
    }

    #[test]
    fn parses_agent_invocation() {
        let parsed = parse("/agent:demo:friendly  be extra nice").unwrap().unwrap();
        assert_eq!(
            parsed,
            PluginInvocation::Agent {
                plugin: "demo".to_string(),
                name: Some("friendly".to_string()),
                description: Some("be extra nice".to_string())
            }
        );
    }

    #[test]
    fn parses_plugin_only_as_list_mode() {
        // No third `:<name>` segment: name is None (list mode), not an error.
        for (text, expect_kind) in
            [("/skill:demo", "skill"), ("/cmd:demo", "cmd"), ("/agent:demo", "agent")]
        {
            let parsed = parse(text).unwrap().unwrap();
            let (plugin, name) = match &parsed {
                PluginInvocation::Skill { plugin, name, .. } if expect_kind == "skill" => {
                    (plugin, name)
                }
                PluginInvocation::Cmd { plugin, name, .. } if expect_kind == "cmd" => {
                    (plugin, name)
                }
                PluginInvocation::Agent { plugin, name, .. } if expect_kind == "agent" => {
                    (plugin, name)
                }
                other => panic!("unexpected variant for {text}: {other:?}"),
            };
            assert_eq!(plugin, "demo", "for {text}");
            assert_eq!(name, &None, "for {text}");
        }
    }

    #[test]
    fn missing_plugin_name_lists_plugins_instead_of_erroring() {
        assert_eq!(
            parse("/skill:").unwrap().unwrap(),
            PluginInvocation::ListPlugins { kind: "skill" }
        );
        // A plugin name with no third segment is list mode, not an error.
        assert!(parse("/skill:onlyplugin").unwrap().is_ok());
    }

    #[test]
    fn doubled_colon_with_name_parses_as_global() {
        assert_eq!(
            parse("/skill::greet").unwrap().unwrap(),
            PluginInvocation::Global {
                kind: "skill",
                name: "greet".to_string(),
                description: None
            }
        );
        assert_eq!(
            parse("/cmd::plan do it").unwrap().unwrap(),
            PluginInvocation::Global {
                kind: "cmd",
                name: "plan".to_string(),
                description: Some("do it".to_string())
            }
        );
        assert_eq!(
            parse("/agent::reviewer").unwrap().unwrap(),
            PluginInvocation::Global {
                kind: "agent",
                name: "reviewer".to_string(),
                description: None
            }
        );
    }

    #[test]
    fn doubled_colon_with_no_name_still_lists_plugins() {
        assert_eq!(
            parse("/skill::").unwrap().unwrap(),
            PluginInvocation::ListPlugins { kind: "skill" }
        );
    }

    #[test]
    fn bare_word_with_no_colon_also_lists_plugins() {
        // No colon at all is equivalent to a trailing colon with nothing
        // after it -- there's nothing left to glue a colon onto once both
        // the plugin and name segments are omitted.
        for (text, expect_kind) in [("/skill", "skill"), ("/cmd", "cmd"), ("/agent", "agent")] {
            assert_eq!(
                parse(text).unwrap().unwrap(),
                PluginInvocation::ListPlugins { kind: expect_kind },
                "for {text}"
            );
        }
        // Trailing whitespace still counts as bare.
        assert_eq!(
            parse("/skill  ").unwrap().unwrap(),
            PluginInvocation::ListPlugins { kind: "skill" }
        );
    }

    #[test]
    fn returns_none_for_unrelated_text() {
        assert!(parse("hello world").is_none());
        assert!(parse("/compact").is_none());
        assert!(parse("/skillful:x:y").is_none()); // must match "skill:" exactly, not a prefix of a longer word
        // A bare word followed by unrelated text (no colon) isn't a plugin
        // invocation at all -- there's no `:` to separate a plugin
        // argument, so it must fall through to `parse_slash` untouched.
        assert!(parse("/skill something").is_none());
        assert!(parse("/skillx").is_none());
    }

    #[test]
    fn with_description_appends_when_present() {
        assert_eq!(with_description("base", None), "base");
        assert!(with_description("base", Some("extra")).contains("extra"));
    }

    fn write_plugin(
        cfg_path: &std::path::Path,
        name: &str,
        root: &std::path::Path,
        skills: bool,
        commands: bool,
        agents: bool,
    ) {
        let mut cfg = PluginsConfig::load_from(cfg_path).unwrap();
        cfg.plugins.insert(
            name.to_string(),
            drift_tools::plugins_config::PluginConfig {
                source: root.to_string_lossy().to_string(),
                root: root.to_path_buf(),
                agents_dir: agents.then(|| root.join("agents")),
                commands_dir: commands.then(|| root.join("commands")),
                skills_dir: skills.then(|| root.join("skills")),
            },
        );
        cfg.save_to(cfg_path).unwrap();
    }

    /// Test-only wrapper around [`resolve_at`] that points `cwd` at an
    /// empty scratch directory and `home` at `None`, so the global
    /// (non-plugin) sources are always empty by default -- tests that need
    /// non-empty global content pass their own `cwd`/`home` directly to
    /// `resolve_at` instead of using this helper.
    fn resolve_test(
        invocation: &PluginInvocation,
        config_path: &std::path::Path,
    ) -> Result<PluginResolution, String> {
        let empty_cwd = tempfile::tempdir().unwrap();
        resolve_at(invocation, config_path, empty_cwd.path(), None)
    }

    #[test]
    fn resolve_skill_reads_skill_md_and_appends_description() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        std::fs::create_dir_all(root.join("skills").join("greet")).unwrap();
        std::fs::write(root.join("skills").join("greet").join("SKILL.md"), "Say hello.").unwrap();

        let cfg_path = tmp.path().join("plugins.yaml");
        write_plugin(&cfg_path, "demo", &root, true, false, false);

        let resolved = resolve_test(
            &PluginInvocation::Skill {
                plugin: "demo".to_string(),
                name: Some("greet".to_string()),
                description: Some("be brief".to_string()),
            },
            &cfg_path,
        )
        .unwrap();
        match resolved {
            PluginResolution::Prompt(text) => {
                assert!(text.contains("Say hello."));
                assert!(text.contains("be brief"));
            }
            other => panic!("expected Prompt, got {other:?}"),
        }
    }

    #[test]
    fn resolve_cmd_strips_frontmatter() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        std::fs::create_dir_all(root.join("commands")).unwrap();
        std::fs::write(
            root.join("commands").join("plan.md"),
            "---\ndescription: plan\n---\nMake a plan.",
        )
        .unwrap();

        let cfg_path = tmp.path().join("plugins.yaml");
        write_plugin(&cfg_path, "demo", &root, false, true, false);

        let resolved = resolve_test(
            &PluginInvocation::Cmd {
                plugin: "demo".to_string(),
                name: Some("plan".to_string()),
                description: None,
            },
            &cfg_path,
        )
        .unwrap();
        match resolved {
            PluginResolution::Prompt(text) => {
                assert_eq!(text, "Make a plan.");
                assert!(!text.contains("---"));
            }
            other => panic!("expected Prompt, got {other:?}"),
        }
    }

    #[test]
    fn resolve_agent_returns_agent_switch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        std::fs::create_dir_all(root.join("agents")).unwrap();
        std::fs::write(
            root.join("agents").join("friendly.md"),
            "---\nname: friendly\n---\nBe warm and friendly.",
        )
        .unwrap();

        let cfg_path = tmp.path().join("plugins.yaml");
        write_plugin(&cfg_path, "demo", &root, false, false, true);

        let resolved = resolve_test(
            &PluginInvocation::Agent {
                plugin: "demo".to_string(),
                name: Some("friendly".to_string()),
                description: Some("help with docs".to_string()),
            },
            &cfg_path,
        )
        .unwrap();
        match resolved {
            PluginResolution::AgentSwitch { system_prompt, continuation } => {
                assert!(system_prompt.contains("Be warm and friendly."));
                assert_eq!(continuation.as_deref(), Some("help with docs"));
            }
            other => panic!("expected AgentSwitch, got {other:?}"),
        }
    }

    #[test]
    fn resolve_reports_unknown_plugin() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("plugins.yaml");
        let err = resolve_test(
            &PluginInvocation::Skill {
                plugin: "ghost".to_string(),
                name: Some("x".to_string()),
                description: None,
            },
            &cfg_path,
        )
        .unwrap_err();
        assert!(err.contains("no plugin named 'ghost'"));
    }

    #[test]
    fn resolve_reports_missing_directory_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        std::fs::create_dir_all(root.join("skills")).unwrap();
        let cfg_path = tmp.path().join("plugins.yaml");
        write_plugin(&cfg_path, "demo", &root, true, false, false);

        let err = resolve_test(
            &PluginInvocation::Cmd {
                plugin: "demo".to_string(),
                name: Some("x".to_string()),
                description: None,
            },
            &cfg_path,
        )
        .unwrap_err();
        assert!(err.contains("no commands/ directory"));
    }

    #[test]
    fn resolve_lists_skills_when_name_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        std::fs::create_dir_all(root.join("skills").join("greet")).unwrap();
        std::fs::write(root.join("skills").join("greet").join("SKILL.md"), "hi").unwrap();
        std::fs::create_dir_all(root.join("skills").join("plan")).unwrap();
        std::fs::write(root.join("skills").join("plan").join("SKILL.md"), "plan").unwrap();

        let cfg_path = tmp.path().join("plugins.yaml");
        write_plugin(&cfg_path, "demo", &root, true, false, false);

        let resolved = resolve_test(
            &PluginInvocation::Skill { plugin: "demo".to_string(), name: None, description: None },
            &cfg_path,
        )
        .unwrap();
        match resolved {
            PluginResolution::List(text) => {
                assert!(text.contains("greet"));
                assert!(text.contains("plan"));
                assert!(text.contains("/skill:demo:<name>"));
            }
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn resolve_lists_commands_when_name_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        std::fs::create_dir_all(root.join("commands")).unwrap();
        std::fs::write(root.join("commands").join("plan.md"), "plan body").unwrap();
        std::fs::write(root.join("commands").join("review.md"), "review body").unwrap();

        let cfg_path = tmp.path().join("plugins.yaml");
        write_plugin(&cfg_path, "demo", &root, false, true, false);

        let resolved = resolve_test(
            &PluginInvocation::Cmd { plugin: "demo".to_string(), name: None, description: None },
            &cfg_path,
        )
        .unwrap();
        match resolved {
            PluginResolution::List(text) => {
                assert!(text.contains("plan"));
                assert!(text.contains("review"));
                // Regression guard: the invoke hint must use the real
                // slash-invocation prefix `cmd`, not the noun `command`
                // used in the prose ("/cmd:...", never "/command:...").
                assert!(
                    text.contains("/cmd:demo:<name>"),
                    "invoke hint must use the 'cmd' prefix, got: {text}"
                );
                assert!(!text.contains("/command:"));
            }
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn resolve_lists_agents_when_name_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        std::fs::create_dir_all(root.join("agents")).unwrap();
        std::fs::write(root.join("agents").join("friendly.md"), "friendly body").unwrap();

        let cfg_path = tmp.path().join("plugins.yaml");
        write_plugin(&cfg_path, "demo", &root, false, false, true);

        let resolved = resolve_test(
            &PluginInvocation::Agent { plugin: "demo".to_string(), name: None, description: None },
            &cfg_path,
        )
        .unwrap();
        match resolved {
            PluginResolution::List(text) => assert!(text.contains("friendly")),
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn resolve_list_reports_empty_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        std::fs::create_dir_all(root.join("skills")).unwrap(); // empty
        let cfg_path = tmp.path().join("plugins.yaml");
        write_plugin(&cfg_path, "demo", &root, true, false, false);

        let resolved = resolve_test(
            &PluginInvocation::Skill { plugin: "demo".to_string(), name: None, description: None },
            &cfg_path,
        )
        .unwrap();
        match resolved {
            PluginResolution::List(text) => assert!(text.contains("no skills")),
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn resolve_list_reports_unknown_plugin_and_missing_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("plugins.yaml");

        let err = resolve_test(
            &PluginInvocation::Skill { plugin: "ghost".to_string(), name: None, description: None },
            &cfg_path,
        )
        .unwrap_err();
        assert!(err.contains("no plugin named 'ghost'"));

        let root = tmp.path().join("plugin2");
        std::fs::create_dir_all(root.join("skills")).unwrap();
        write_plugin(&cfg_path, "demo2", &root, true, false, false);
        let err = resolve_test(
            &PluginInvocation::Cmd { plugin: "demo2".to_string(), name: None, description: None },
            &cfg_path,
        )
        .unwrap_err();
        assert!(err.contains("no commands/ directory"));
    }

    #[test]
    fn resolve_list_plugins_reports_fully_empty_when_no_global_or_plugin_content() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("plugins.yaml");

        // "skill"/"cmd" have no built-in fallback (unlike "agent"), so with
        // no plugins installed and empty global search roots (`resolve_test`
        // defaults), this hits the fully-empty message.
        let resolved =
            resolve_test(&PluginInvocation::ListPlugins { kind: "skill" }, &cfg_path).unwrap();
        match resolved {
            PluginResolution::List(text) => assert!(text.contains("No skills are available")),
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn resolve_list_plugins_shows_only_plugins_with_matching_content() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("plugins.yaml");

        let root_a = tmp.path().join("plugin-a");
        std::fs::create_dir_all(root_a.join("skills")).unwrap();
        write_plugin(&cfg_path, "has-skills", &root_a, true, false, false);

        let root_b = tmp.path().join("plugin-b");
        std::fs::create_dir_all(root_b.join("commands")).unwrap();
        write_plugin(&cfg_path, "has-commands", &root_b, false, true, false);

        let resolved =
            resolve_test(&PluginInvocation::ListPlugins { kind: "skill" }, &cfg_path).unwrap();
        match resolved {
            PluginResolution::List(text) => {
                assert!(text.contains("has-skills"));
                assert!(!text.contains("has-commands"));
                assert!(text.contains("global:"));
                assert!(text.contains("List with `/skill:has-skills`."));
            }
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn resolve_list_plugins_reports_none_when_no_plugin_has_that_content() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("plugins.yaml");

        let root = tmp.path().join("plugin-a");
        std::fs::create_dir_all(root.join("skills")).unwrap();
        write_plugin(&cfg_path, "has-skills", &root, true, false, false);

        // "agent" has no matching *plugin* content, but the global section
        // is never truly empty -- `discover_agents` always includes the
        // two built-in agents (coding, general) -- so this exercises the
        // "global has content, no plugin does" branch rather than the
        // fully-empty message.
        let resolved =
            resolve_test(&PluginInvocation::ListPlugins { kind: "agent" }, &cfg_path).unwrap();
        match resolved {
            PluginResolution::List(text) => {
                assert!(text.contains("global:"));
                assert!(text.contains("coding"));
                assert!(!text.contains("has-skills"));
            }
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn resolve_list_plugins_uses_cmd_prefix_not_command() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("plugins.yaml");

        let root = tmp.path().join("plugin-a");
        std::fs::create_dir_all(root.join("commands")).unwrap();
        write_plugin(&cfg_path, "demo", &root, false, true, false);

        let resolved =
            resolve_test(&PluginInvocation::ListPlugins { kind: "cmd" }, &cfg_path).unwrap();
        match resolved {
            PluginResolution::List(text) => {
                assert!(text.contains("/cmd:demo"));
                assert!(text.contains("/cmd::<name>"));
                assert!(!text.contains("/command:"));
            }
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn resolve_list_plugins_includes_global_section_with_local_content() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        std::fs::create_dir_all(cwd.join(".drift").join("skills").join("greet")).unwrap();
        std::fs::write(cwd.join(".drift").join("skills").join("greet").join("SKILL.md"), "hi")
            .unwrap();
        let cfg_path = tmp.path().join("plugins.yaml");

        let resolved =
            resolve_at(&PluginInvocation::ListPlugins { kind: "skill" }, &cfg_path, &cwd, None)
                .unwrap();
        match resolved {
            PluginResolution::List(text) => {
                assert!(text.contains("global:"));
                assert!(text.contains("greet"));
                assert!(text.contains("/skill::<name>"));
            }
            other => panic!("expected List, got {other:?}"),
        }
    }
}
