//! `drift plugin` command implementation: install/list/remove/show.
//!
//! A plugin is a directory tree (fetched via `git clone` for a URL source, or
//! used in place / canonicalized for a local path) containing any of
//! `agents/`, `commands/`, `skills/` subdirectories, discovered by convention
//! (no manifest file required — see the `/plan` discussion this feature was
//! scoped from). `drift plugin install <name> <source>` resolves those
//! subdirectories to absolute paths and writes them into
//! `~/.drift/plugins.yaml` (its own file, mirroring `~/.drift/mcp.yaml`'s
//! MCP-server registry rather than living inside `config.yaml`), where the
//! `/skill:<plugin>:<skill>`, `/cmd:<plugin>:<command>`, and
//! `/agent:<plugin>:<agent>` slash commands look them up.

use std::path::{Path, PathBuf};

use drift_tools::plugins_config::{PluginConfig, PluginsConfig, PluginsConfigError};

/// Error installing, removing, or looking up a plugin. Each variant carries
/// enough detail to explain the failure without the caller needing to
/// re-derive it.
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error(
        "plugin '{0}' is already installed (use `drift plugin remove {0}` first, or install \
         under a different name)"
    )]
    AlreadyInstalled(String),

    #[error("no plugin named '{0}' is installed")]
    NotFound(String),

    #[error("'{0}' looks like a local path but does not exist")]
    LocalPathNotFound(PathBuf),

    #[error("failed to canonicalize local path {path:?}: {source}")]
    Canonicalize { path: PathBuf, source: std::io::Error },

    #[error(
        "git clone failed (exit {code}): {stderr}\n\
         (drift shells out to the `git` binary on PATH — confirm it is installed \
         and the URL/credentials are correct)"
    )]
    GitCloneFailed { code: i32, stderr: String },

    #[error("failed to spawn `git`: {0} (is git installed and on PATH?)")]
    GitNotFound(std::io::Error),

    #[error("'{0}' has none of agents/, commands/, or skills/ directories — nothing to register")]
    NoContent(String),

    #[error("failed to prepare plugin directory {path:?}: {source}")]
    PrepareDir { path: PathBuf, source: std::io::Error },

    #[error(transparent)]
    Config(#[from] PluginsConfigError),
}

/// True when `source` looks like a URL (has a `scheme://` prefix, or is
/// scp-style `git@host:path`) rather than a filesystem path. Deliberately
/// conservative — anything without one of those markers is treated as a
/// local path, so a relative path like `./my-plugin` or `~/plugins/x` is
/// never misread as a URL. Exposed publicly so the CLI can decide whether to
/// print a remote-source warning before installing.
pub fn is_url_source(source: &str) -> bool {
    source.contains("://") || source.starts_with("git@")
}

/// `~/.drift/plugins/` — clone target for URL-sourced plugins.
fn default_plugins_root() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".drift").join("plugins")
}

/// Resolves the on-disk root for a plugin about to be installed under `name`:
/// clones `source` via `git` into `plugins_root/<name>/` when it looks like a
/// URL, or canonicalizes a local path. Does not touch the config; callers
/// combine this with `discover_content` and `PluginConfig` construction.
fn resolve_source(name: &str, source: &str, plugins_root: &Path) -> Result<PathBuf, PluginError> {
    if is_url_source(source) {
        let dest = plugins_root.join(name);
        if dest.exists() {
            std::fs::remove_dir_all(&dest)
                .map_err(|e| PluginError::PrepareDir { path: dest.clone(), source: e })?;
        }
        std::fs::create_dir_all(plugins_root)
            .map_err(|e| PluginError::PrepareDir { path: plugins_root.to_path_buf(), source: e })?;
        let output = std::process::Command::new("git")
            .args(["clone", "--depth", "1", source, dest.to_string_lossy().as_ref()])
            .output()
            .map_err(PluginError::GitNotFound)?;
        if !output.status.success() {
            return Err(PluginError::GitCloneFailed {
                code: output.status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(dest)
    } else {
        let path = Path::new(source);
        if !path.exists() {
            return Err(PluginError::LocalPathNotFound(path.to_path_buf()));
        }
        path.canonicalize()
            .map_err(|e| PluginError::Canonicalize { path: path.to_path_buf(), source: e })
    }
}

/// Finds `agents/`, `commands/`, `skills/` as direct children of `root`,
/// returning `None` for any that don't exist (or aren't directories).
fn discover_content(root: &Path) -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>) {
    let find = |name: &str| {
        let p = root.join(name);
        p.is_dir().then_some(p)
    };
    (find("agents"), find("commands"), find("skills"))
}

/// Result of a successful `drift plugin install`, for CLI/caller reporting.
#[derive(Debug)]
pub struct InstallReport {
    pub name: String,
    pub root: PathBuf,
    pub agents_dir: Option<PathBuf>,
    pub commands_dir: Option<PathBuf>,
    pub skills_dir: Option<PathBuf>,
}

/// Installs a plugin under `name` from `source` (a git URL or local path).
/// Fails if `name` is already installed — remove it first to reinstall or
/// update.
pub fn install(name: &str, source: &str) -> Result<InstallReport, PluginError> {
    install_at(name, source, &PluginsConfig::global_config_path(), &default_plugins_root())
}

/// Testable core of [`install`]: takes explicit config-file and
/// plugins-clone-root paths so tests never touch the real
/// `~/.drift/plugins.yaml` or `~/.drift/plugins/`.
pub(crate) fn install_at(
    name: &str,
    source: &str,
    config_path: &Path,
    plugins_root: &Path,
) -> Result<InstallReport, PluginError> {
    let mut cfg = PluginsConfig::load_from(config_path)?;
    if cfg.plugins.contains_key(name) {
        return Err(PluginError::AlreadyInstalled(name.to_string()));
    }

    let root = resolve_source(name, source, plugins_root)?;
    let (agents_dir, commands_dir, skills_dir) = discover_content(&root);
    if agents_dir.is_none() && commands_dir.is_none() && skills_dir.is_none() {
        return Err(PluginError::NoContent(source.to_string()));
    }

    cfg.plugins.insert(
        name.to_string(),
        PluginConfig {
            source: source.to_string(),
            root: root.clone(),
            agents_dir: agents_dir.clone(),
            commands_dir: commands_dir.clone(),
            skills_dir: skills_dir.clone(),
        },
    );
    cfg.save_to(config_path)?;

    Ok(InstallReport { name: name.to_string(), root, agents_dir, commands_dir, skills_dir })
}

/// Removes a plugin from the config. When it was installed from a URL (its
/// root lives under the plugins clone root, drift's own clone), the cloned
/// directory is deleted too; a local-path install is left untouched on disk
/// (only the registration is removed) since drift never owned that
/// directory.
pub fn remove(name: &str) -> Result<(), PluginError> {
    remove_at(name, &PluginsConfig::global_config_path(), &default_plugins_root())
}

pub(crate) fn remove_at(
    name: &str,
    config_path: &Path,
    plugins_root: &Path,
) -> Result<(), PluginError> {
    let mut cfg = PluginsConfig::load_from(config_path)?;
    let plugin = cfg.plugins.remove(name).ok_or_else(|| PluginError::NotFound(name.to_string()))?;

    if plugin.root.starts_with(plugins_root) && plugin.root.exists() {
        std::fs::remove_dir_all(&plugin.root)
            .map_err(|e| PluginError::PrepareDir { path: plugin.root.clone(), source: e })?;
    }

    cfg.save_to(config_path)?;
    Ok(())
}

/// Lists all installed plugins, sorted by name.
pub fn list() -> Result<Vec<(String, PluginConfig)>, PluginError> {
    list_at(&PluginsConfig::global_config_path())
}

pub(crate) fn list_at(config_path: &Path) -> Result<Vec<(String, PluginConfig)>, PluginError> {
    let cfg = PluginsConfig::load_from(config_path)?;
    let mut entries: Vec<(String, PluginConfig)> = cfg.plugins.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

/// Looks up one installed plugin's config by name.
pub fn show(name: &str) -> Result<PluginConfig, PluginError> {
    show_at(name, &PluginsConfig::global_config_path())
}

pub(crate) fn show_at(name: &str, config_path: &Path) -> Result<PluginConfig, PluginError> {
    let cfg = PluginsConfig::load_from(config_path)?;
    cfg.plugins.get(name).cloned().ok_or_else(|| PluginError::NotFound(name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_url_recognizes_schemes_and_scp_style_git() {
        assert!(is_url_source("https://github.com/example/plugin.git"));
        assert!(is_url_source("http://example.com/plugin"));
        assert!(is_url_source("git@github.com:example/plugin.git"));
        assert!(!is_url_source("./local/plugin"));
        assert!(!is_url_source("/abs/local/plugin"));
        assert!(!is_url_source("~/plugins/x"));
        assert!(!is_url_source("relative-dir"));
    }

    #[test]
    fn discover_content_finds_only_existing_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("skills")).unwrap();
        std::fs::create_dir_all(tmp.path().join("commands")).unwrap();
        // no agents/ dir

        let (agents, commands, skills) = discover_content(tmp.path());
        assert!(agents.is_none());
        assert_eq!(commands, Some(tmp.path().join("commands")));
        assert_eq!(skills, Some(tmp.path().join("skills")));
    }

    #[test]
    fn discover_content_ignores_non_directory_entries() {
        let tmp = tempfile::tempdir().unwrap();
        // A file named "skills" must not be picked up as the skills dir.
        std::fs::write(tmp.path().join("skills"), "not a directory").unwrap();

        let (_, _, skills) = discover_content(tmp.path());
        assert!(skills.is_none());
    }

    #[test]
    fn resolve_source_rejects_missing_local_path() {
        let tmp = tempfile::tempdir().unwrap();
        let err =
            resolve_source("x", "/definitely/does/not/exist/anywhere", tmp.path()).unwrap_err();
        assert!(matches!(err, PluginError::LocalPathNotFound(_)));
    }

    #[test]
    fn resolve_source_canonicalizes_existing_local_path() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins_root = tempfile::tempdir().unwrap();
        let resolved =
            resolve_source("x", tmp.path().to_str().unwrap(), plugins_root.path()).unwrap();
        assert_eq!(resolved, tmp.path().canonicalize().unwrap());
    }

    fn write_plugin_fixture(dir: &Path, kinds: &[&str]) {
        for kind in kinds {
            std::fs::create_dir_all(dir.join(kind)).unwrap();
        }
    }

    #[test]
    fn install_registers_local_plugin_with_resolved_dirs() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".drift").join("plugins.yaml");
        let plugins_root = home.path().join(".drift").join("plugins");

        let plugin_src = tempfile::tempdir().unwrap();
        write_plugin_fixture(plugin_src.path(), &["skills", "commands"]);

        let report =
            install_at("demo", plugin_src.path().to_str().unwrap(), &config_path, &plugins_root)
                .unwrap();
        assert_eq!(report.name, "demo");
        assert!(report.skills_dir.is_some());
        assert!(report.commands_dir.is_some());
        assert!(report.agents_dir.is_none());

        let listed = list_at(&config_path).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "demo");
        assert_eq!(listed[0].1.source, plugin_src.path().to_str().unwrap());
    }

    #[test]
    fn install_rejects_duplicate_name() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".drift").join("plugins.yaml");
        let plugins_root = home.path().join(".drift").join("plugins");

        let plugin_src = tempfile::tempdir().unwrap();
        write_plugin_fixture(plugin_src.path(), &["skills"]);

        install_at("demo", plugin_src.path().to_str().unwrap(), &config_path, &plugins_root)
            .unwrap();
        let err =
            install_at("demo", plugin_src.path().to_str().unwrap(), &config_path, &plugins_root)
                .unwrap_err();
        assert!(matches!(err, PluginError::AlreadyInstalled(n) if n == "demo"));
    }

    #[test]
    fn install_rejects_plugin_with_no_recognized_content() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".drift").join("plugins.yaml");
        let plugins_root = home.path().join(".drift").join("plugins");

        let plugin_src = tempfile::tempdir().unwrap();
        // No agents/, commands/, or skills/ subdirectory.
        std::fs::write(plugin_src.path().join("README.md"), "hi").unwrap();

        let err =
            install_at("demo", plugin_src.path().to_str().unwrap(), &config_path, &plugins_root)
                .unwrap_err();
        assert!(matches!(err, PluginError::NoContent(_)));
        // Rejected install must not partially register.
        assert!(list_at(&config_path).unwrap().is_empty());
    }

    #[test]
    fn remove_unregisters_and_leaves_local_source_untouched() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".drift").join("plugins.yaml");
        let plugins_root = home.path().join(".drift").join("plugins");

        let plugin_src = tempfile::tempdir().unwrap();
        write_plugin_fixture(plugin_src.path(), &["skills"]);
        install_at("demo", plugin_src.path().to_str().unwrap(), &config_path, &plugins_root)
            .unwrap();

        remove_at("demo", &config_path, &plugins_root).unwrap();
        assert!(list_at(&config_path).unwrap().is_empty());
        // Local source directory is drift-external; must survive removal.
        assert!(plugin_src.path().join("skills").exists());
    }

    #[test]
    fn remove_unknown_plugin_errors() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".drift").join("plugins.yaml");
        let plugins_root = home.path().join(".drift").join("plugins");
        let err = remove_at("ghost", &config_path, &plugins_root).unwrap_err();
        assert!(matches!(err, PluginError::NotFound(n) if n == "ghost"));
    }

    #[test]
    fn show_returns_registered_plugin_config() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".drift").join("plugins.yaml");
        let plugins_root = home.path().join(".drift").join("plugins");

        let plugin_src = tempfile::tempdir().unwrap();
        write_plugin_fixture(plugin_src.path(), &["agents"]);
        install_at("demo", plugin_src.path().to_str().unwrap(), &config_path, &plugins_root)
            .unwrap();

        let shown = show_at("demo", &config_path).unwrap();
        assert!(shown.agents_dir.is_some());
        assert!(shown.skills_dir.is_none());
    }

    #[test]
    fn list_at_missing_config_is_empty() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join(".drift").join("plugins.yaml");
        assert!(list_at(&config_path).unwrap().is_empty());
    }
}
