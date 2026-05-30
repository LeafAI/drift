use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const DEFAULT_CONFIG_DIR: &str = ".drift";
pub const DEFAULT_CONFIG_FILE: &str = "mcp_servers.yaml";

fn default_enabled() -> bool {
    true
}

fn default_transport() -> McpTransport {
    McpTransport::Stdio
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum McpTransport {
    #[default]
    Stdio,
    Http,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct McpServerConfig {
    pub name: String,
    /// Transport type (stdio or http)
    #[serde(default = "default_transport")]
    pub transport: McpTransport,
    /// Command for stdio transport
    #[serde(default)]
    pub command: String,
    /// Arguments for stdio transport
    #[serde(default)]
    pub args: Vec<String>,
    /// URL for HTTP transport
    #[serde(default)]
    pub url: Option<String>,
    /// Bearer token or API key for HTTP transport authorization
    #[serde(default)]
    pub auth_header: Option<String>,
    /// OAuth 2.0 token endpoint URL
    #[serde(default)]
    pub oauth_token_url: Option<String>,
    /// OAuth 2.0 client ID
    #[serde(default)]
    pub oauth_client_id: Option<String>,
    /// OAuth 2.0 client secret
    #[serde(default)]
    pub oauth_client_secret: Option<String>,
    /// OAuth 2.0 scopes (space-separated or comma-separated)
    #[serde(default)]
    pub oauth_scopes: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct McpServersConfig {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
}

/// Source of an MCP server configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpConfigSource {
    Project,
    Global,
}

impl fmt::Display for McpConfigSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            McpConfigSource::Project => write!(f, "[project]"),
            McpConfigSource::Global => write!(f, "[global]"),
        }
    }
}

/// An MCP server config paired with its source.
#[derive(Debug, Clone)]
pub struct McpServerWithSource {
    pub config: McpServerConfig,
    pub source: McpConfigSource,
}

#[derive(Error, Debug)]
pub enum McpConfigError {
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("YAML serialization error: {0}")]
    YamlError(#[from] serde_yaml::Error),
}

fn config_path_from(base: &Path) -> PathBuf {
    base.join(DEFAULT_CONFIG_DIR).join(DEFAULT_CONFIG_FILE)
}

impl McpServersConfig {
    pub fn load() -> Result<Self, McpConfigError> {
        let base = std::env::current_dir()?;
        Self::load_from(&base)
    }

    pub fn load_from(base: &Path) -> Result<Self, McpConfigError> {
        let path = config_path_from(base);
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = fs::read_to_string(&path)?;
        if content.trim().is_empty() {
            return Ok(Self::default());
        }
        let config: McpServersConfig = serde_yaml::from_str(&content)?;
        Ok(config)
    }

    /// Load config from a specific file path (not based on base dir convention).
    pub fn load_from_path(path: &Path) -> Result<Self, McpConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = fs::read_to_string(path)?;
        if content.trim().is_empty() {
            return Ok(Self::default());
        }
        let config: McpServersConfig = serde_yaml::from_str(&content)?;
        Ok(config)
    }

    /// Load merged config: project overrides global by server name.
    pub fn load_all() -> Result<Vec<McpServerWithSource>, McpConfigError> {
        let project_path = config_path_from(&std::env::current_dir()?);
        let global_path = Self::global_config_path();

        let global_config = Self::load_from_path(&global_path).unwrap_or_default();
        let project_config = Self::load_from_path(&project_path).unwrap_or_default();

        let mut source_map: HashMap<String, McpConfigSource> = HashMap::new();
        for server in &global_config.servers {
            source_map.insert(server.name.clone(), McpConfigSource::Global);
        }
        for server in &project_config.servers {
            source_map.insert(server.name.clone(), McpConfigSource::Project);
        }

        let mut merged: HashMap<String, McpServerConfig> = HashMap::new();
        for server in global_config.servers {
            merged.insert(server.name.clone(), server);
        }
        for server in project_config.servers {
            merged.insert(server.name.clone(), server);
        }

        let mut result: Vec<McpServerWithSource> = merged
            .into_iter()
            .map(|(_, config)| {
                let source = source_map
                    .get(&config.name)
                    .copied()
                    .unwrap_or(McpConfigSource::Project);
                McpServerWithSource { config, source }
            })
            .collect();
        result.sort_by(|a, b| a.config.name.cmp(&b.config.name));
        Ok(result)
    }

    /// Compute the global config path: `~/.drift/mcp_servers.yaml`.
    pub fn global_config_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(DEFAULT_CONFIG_DIR)
            .join(DEFAULT_CONFIG_FILE)
    }

    pub fn save(&self) -> Result<(), McpConfigError> {
        let base = std::env::current_dir()?;
        self.save_to(&base)
    }

    pub fn save_to(&self, base: &Path) -> Result<(), McpConfigError> {
        let path = config_path_from(base);
        if let Some(parent) = path.parent().filter(|p| !p.exists()) {
            fs::create_dir_all(parent)?;
        }
        let yaml = serde_yaml::to_string(self)?;
        fs::write(&path, yaml)?;
        Ok(())
    }

    /// Save config to a specific file path.
    pub fn save_to_path(&self, path: &Path) -> Result<(), McpConfigError> {
        if let Some(parent) = path.parent().filter(|p| !p.exists()) {
            fs::create_dir_all(parent)?;
        }
        let yaml = serde_yaml::to_string(self)?;
        fs::write(path, yaml)?;
        Ok(())
    }

    /// Save config to the global path (`~/.drift/mcp_servers.yaml`).
    pub fn save_global(&self) -> Result<(), McpConfigError> {
        self.save_to_path(&Self::global_config_path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("Failed to create temp dir")
    }

    #[test]
    fn test_roundtrip_serialize_deserialize() {
        let config = McpServersConfig {
            servers: vec![
                McpServerConfig {
                    name: "server1".to_string(),
                    command: "python3".to_string(),
                    args: vec!["-m".to_string(), "mcp_server".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
                },
                McpServerConfig {
                    name: "server2".to_string(),
                    command: "node".to_string(),
                    args: vec!["server.js".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
                },
            ],
        };

        let yaml = serde_yaml::to_string(&config).unwrap();
        let deserialized: McpServersConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(config, deserialized);
    }

    #[test]
    fn test_default_is_empty() {
        let config = McpServersConfig::default();
        assert!(config.servers.is_empty());
    }

    #[test]
    fn test_config_has_expected_fields() {
        let config = McpServersConfig {
            servers: vec![McpServerConfig {
                name: "test-server".to_string(),
                command: "echo".to_string(),
                args: vec!["hello".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
            }],
        };

        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].name, "test-server");
        assert_eq!(config.servers[0].command, "echo");
        assert_eq!(config.servers[0].args, vec!["hello"]);
    }

    #[test]
    fn test_load_nonexistent_file_returns_empty() {
        let dir = temp_dir();
        let config = McpServersConfig::load_from(dir.path()).unwrap();
        assert!(config.servers.is_empty());
    }

    #[test]
    fn test_load_empty_file_returns_empty() {
        let dir = temp_dir();
        let drift_dir = dir.path().join(DEFAULT_CONFIG_DIR);
        fs::create_dir_all(&drift_dir).unwrap();
        fs::write(drift_dir.join(DEFAULT_CONFIG_FILE), "").unwrap();

        let config = McpServersConfig::load_from(dir.path()).unwrap();
        assert!(config.servers.is_empty());
    }

    #[test]
    fn test_save_and_load() {
        let dir = temp_dir();
        let config = McpServersConfig {
            servers: vec![McpServerConfig {
                name: "my-server".to_string(),
                command: "python3".to_string(),
                args: vec!["-m".to_string(), "mcp".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
            }],
        };
        config.save_to(dir.path()).unwrap();

        let loaded = McpServersConfig::load_from(dir.path()).unwrap();
        assert_eq!(config, loaded);
    }

    #[test]
    fn test_save_creates_directory() {
        let dir = temp_dir();
        let config = McpServersConfig {
            servers: vec![McpServerConfig {
                name: "s".to_string(),
                command: "cmd".to_string(),
                args: vec![],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
            }],
        };
        let expected_path = dir.path().join(DEFAULT_CONFIG_DIR).join(DEFAULT_CONFIG_FILE);
        assert!(!expected_path.parent().unwrap().exists());
        config.save_to(dir.path()).unwrap();
        assert!(expected_path.exists());
    }

    #[test]
    fn test_save_overwrites_existing_file() {
        let dir = temp_dir();
        let config1 = McpServersConfig {
            servers: vec![McpServerConfig {
                name: "first".to_string(),
                command: "cmd1".to_string(),
                args: vec![],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
            }],
        };
        config1.save_to(dir.path()).unwrap();

        let config2 = McpServersConfig {
            servers: vec![McpServerConfig {
                name: "second".to_string(),
                command: "cmd2".to_string(),
                args: vec!["arg1".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
            }],
        };
        config2.save_to(dir.path()).unwrap();

        let loaded = McpServersConfig::load_from(dir.path()).unwrap();
        assert_eq!(config2, loaded);
    }

    #[test]
    fn test_mcp_server_config_equality() {
        let a = McpServerConfig {
            name: "n".to_string(),
            command: "c".to_string(),
            args: vec!["a".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
        };
        let b = McpServerConfig {
            name: "n".to_string(),
            command: "c".to_string(),
            args: vec!["a".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
        };
        assert_eq!(a, b);
    }

    #[test]
    fn test_mcp_server_config_inequality() {
        let a = McpServerConfig {
            name: "n".to_string(),
            command: "c".to_string(),
            args: vec!["a".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
        };
        let b = McpServerConfig {
            name: "n2".to_string(),
            command: "c".to_string(),
            args: vec!["a".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
        };
        assert_ne!(a, b);
    }

    #[test]
    fn test_clone() {
        let a = McpServerConfig {
            name: "n".to_string(),
            command: "c".to_string(),
            args: vec!["a".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
        };
        let b = a.clone();
        assert_eq!(a, b);

        let cfg = McpServersConfig {
            servers: vec![a],
        };
        let cfg_clone = cfg.clone();
        assert_eq!(cfg, cfg_clone);
    }

    #[test]
    fn test_load_invalid_yaml_returns_error() {
        let dir = temp_dir();
        let drift_dir = dir.path().join(DEFAULT_CONFIG_DIR);
        fs::create_dir_all(&drift_dir).unwrap();
        fs::write(
            drift_dir.join(DEFAULT_CONFIG_FILE),
            "servers: [invalid: yaml: {",
        )
        .unwrap();

        let result = McpServersConfig::load_from(dir.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_load_whitespace_only_file_returns_empty() {
        let dir = temp_dir();
        let drift_dir = dir.path().join(DEFAULT_CONFIG_DIR);
        fs::create_dir_all(&drift_dir).unwrap();
        fs::write(drift_dir.join(DEFAULT_CONFIG_FILE), "   \n  \n  ").unwrap();

        let config = McpServersConfig::load_from(dir.path()).unwrap();
        assert!(config.servers.is_empty());
    }

    #[test]
    fn test_save_empty_config_roundtrip() {
        let dir = temp_dir();
        let config = McpServersConfig::default();
        config.save_to(dir.path()).unwrap();

        let loaded = McpServersConfig::load_from(dir.path()).unwrap();
        assert!(loaded.servers.is_empty());
    }

    #[test]
    fn test_multiple_servers_roundtrip() {
        let dir = temp_dir();
        let config = McpServersConfig {
            servers: vec![
                McpServerConfig {
                    name: "a".to_string(),
                    command: "cmd_a".to_string(),
                    args: vec!["arg_a1".to_string(), "arg_a2".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
                },
                McpServerConfig {
                    name: "b".to_string(),
                    command: "cmd_b".to_string(),
                    args: vec![],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
                },
                McpServerConfig {
                    name: "c".to_string(),
                    command: "cmd_c".to_string(),
                    args: vec!["single".to_string()],
                    transport: super::McpTransport::Stdio,
                    url: None,
                    auth_header: None,
                    oauth_token_url: None,
                    oauth_client_id: None,
                    oauth_client_secret: None,
                    oauth_scopes: vec![],
                    description: None,
                    enabled: true,
                    env: HashMap::new(),
            ..Default::default()
                },
            ],
        };
        config.save_to(dir.path()).unwrap();

        let loaded = McpServersConfig::load_from(dir.path()).unwrap();
        assert_eq!(config, loaded);
        assert_eq!(loaded.servers.len(), 3);
        assert_eq!(loaded.servers[0].name, "a");
        assert_eq!(loaded.servers[1].args, Vec::<String>::new());
        assert_eq!(loaded.servers[2].args, vec!["single"]);
    }
}