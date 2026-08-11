//! Plugin registry (`~/.drift/plugins.yaml`) — installed plugins, keyed by
//! name, each pointing at their resolved `agents/`, `commands/`, `skills/`
//! directories.
//!
//! Mirrors `drift_tools::mcp_config`'s shape (own YAML file, `load`/`save`),
//! but global-only: unlike MCP servers, plugins are not currently
//! project-scoped, so there is no project-vs-global merge here.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const CONFIG_FILE: &str = "plugins.yaml";

/// One installed plugin: where it came from and where its `agents/`,
/// `commands/`, and `skills/` directories resolved to on disk (absolute
/// paths, so lookups never depend on the current working directory). A
/// directory absent on install (the plugin has no agents, say) is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConfig {
    /// The original install source: a git URL or a local filesystem path,
    /// as given to `drift plugin install`. Kept for `drift plugin show` and
    /// for a future `update`/`reinstall`; not used to resolve invocations.
    pub source: String,
    /// Resolved root directory the plugin's content lives under: the git
    /// clone target (`~/.drift/plugins/<name>/`) for a URL source, or the
    /// canonicalized path itself for a local source.
    pub root: PathBuf,
    /// Absolute path to the plugin's `agents/` directory, if present.
    #[serde(default)]
    pub agents_dir: Option<PathBuf>,
    /// Absolute path to the plugin's `commands/` directory, if present.
    #[serde(default)]
    pub commands_dir: Option<PathBuf>,
    /// Absolute path to the plugin's `skills/` directory, if present.
    #[serde(default)]
    pub skills_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginsConfig {
    #[serde(default)]
    pub plugins: HashMap<String, PluginConfig>,
}

#[derive(Debug, thiserror::Error)]
pub enum PluginsConfigError {
    #[error("failed to read plugin config {path:?}: {source}")]
    Read { path: PathBuf, source: std::io::Error },

    #[error("failed to write plugin config {path:?}: {source}")]
    Write { path: PathBuf, source: std::io::Error },

    #[error("failed to parse plugin config {path:?}: {source}")]
    Parse { path: PathBuf, source: serde_yaml::Error },

    #[error("failed to serialize plugin config: {0}")]
    Serialize(serde_yaml::Error),
}

impl PluginsConfig {
    /// The global config path: `~/.drift/plugins.yaml`.
    pub fn global_config_path() -> PathBuf {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".drift").join(CONFIG_FILE)
    }

    /// Loads from the global path. An absent file yields an empty config.
    pub fn load() -> Result<Self, PluginsConfigError> {
        Self::load_from(&Self::global_config_path())
    }

    /// Loads from a specific path. An absent file yields an empty config.
    pub fn load_from(path: &Path) -> Result<Self, PluginsConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = fs::read_to_string(path)
            .map_err(|source| PluginsConfigError::Read { path: path.to_path_buf(), source })?;
        if content.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_yaml::from_str(&content)
            .map_err(|source| PluginsConfigError::Parse { path: path.to_path_buf(), source })
    }

    /// Saves to the global path, creating the parent directory if needed.
    pub fn save(&self) -> Result<(), PluginsConfigError> {
        self.save_to(&Self::global_config_path())
    }

    /// Saves to a specific path, creating the parent directory if needed.
    pub fn save_to(&self, path: &Path) -> Result<(), PluginsConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|source| PluginsConfigError::Write { path: path.to_path_buf(), source })?;
        }
        let yaml = serde_yaml::to_string(self).map_err(PluginsConfigError::Serialize)?;
        fs::write(path, yaml)
            .map_err(|source| PluginsConfigError::Write { path: path.to_path_buf(), source })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_yields_empty_config() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("plugins.yaml");
        let cfg = PluginsConfig::load_from(&path).unwrap();
        assert!(cfg.plugins.is_empty());
    }

    #[test]
    fn roundtrip_serialize_deserialize() {
        let mut cfg = PluginsConfig::default();
        cfg.plugins.insert(
            "demo".to_string(),
            PluginConfig {
                source: "https://example.com/demo.git".to_string(),
                root: PathBuf::from("/home/u/.drift/plugins/demo"),
                agents_dir: Some(PathBuf::from("/home/u/.drift/plugins/demo/agents")),
                commands_dir: None,
                skills_dir: Some(PathBuf::from("/home/u/.drift/plugins/demo/skills")),
            },
        );

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("plugins.yaml");
        cfg.save_to(&path).unwrap();
        let loaded = PluginsConfig::load_from(&path).unwrap();
        assert_eq!(loaded.plugins.len(), 1);
        assert_eq!(loaded.plugins["demo"], cfg.plugins["demo"]);
    }

    #[test]
    fn empty_file_yields_empty_config() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("plugins.yaml");
        std::fs::write(&path, "").unwrap();
        let cfg = PluginsConfig::load_from(&path).unwrap();
        assert!(cfg.plugins.is_empty());
    }
}
