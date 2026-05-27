use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const DEFAULT_CONFIG_DIR: &str = ".drift";
pub const DEFAULT_CONFIG_FILE: &str = "mcp_servers.yaml";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct McpServersConfig {
    #[serde(default)]
    pub servers: Vec<McpServerConfig>,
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

    fn load_from(base: &Path) -> Result<Self, McpConfigError> {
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

    pub fn save(&self) -> Result<(), McpConfigError> {
        let base = std::env::current_dir()?;
        self.save_to(&base)
    }

    fn save_to(&self, base: &Path) -> Result<(), McpConfigError> {
        let path = config_path_from(base);
        if let Some(parent) = path.parent().filter(|p| !p.exists()) {
            fs::create_dir_all(parent)?;
        }
        let yaml = serde_yaml::to_string(self)?;
        fs::write(&path, yaml)?;
        Ok(())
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
                },
                McpServerConfig {
                    name: "server2".to_string(),
                    command: "node".to_string(),
                    args: vec!["server.js".to_string()],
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
            }],
        };
        config1.save_to(dir.path()).unwrap();

        let config2 = McpServersConfig {
            servers: vec![McpServerConfig {
                name: "second".to_string(),
                command: "cmd2".to_string(),
                args: vec!["arg1".to_string()],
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
        };
        let b = McpServerConfig {
            name: "n".to_string(),
            command: "c".to_string(),
            args: vec!["a".to_string()],
        };
        assert_eq!(a, b);
    }

    #[test]
    fn test_mcp_server_config_inequality() {
        let a = McpServerConfig {
            name: "n".to_string(),
            command: "c".to_string(),
            args: vec!["a".to_string()],
        };
        let b = McpServerConfig {
            name: "n2".to_string(),
            command: "c".to_string(),
            args: vec!["a".to_string()],
        };
        assert_ne!(a, b);
    }

    #[test]
    fn test_clone() {
        let a = McpServerConfig {
            name: "n".to_string(),
            command: "c".to_string(),
            args: vec!["a".to_string()],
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
                },
                McpServerConfig {
                    name: "b".to_string(),
                    command: "cmd_b".to_string(),
                    args: vec![],
                },
                McpServerConfig {
                    name: "c".to_string(),
                    command: "cmd_c".to_string(),
                    args: vec!["single".to_string()],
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