//! Global config (~/.drift/config.yaml) — multiple named providers, one default.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

const CONFIG_DIR: &str = ".drift";
const CONFIG_FILE: &str = "config.yaml";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriftConfig {
    /// Which provider to use when CLI doesn't specify one
    #[serde(default)]
    pub default_provider: Option<String>,

    /// Named provider configurations
    #[serde(default)]
    pub providers: HashMap<String, ProviderConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Provider type (openai, anthropic, anthropic_compatible, etc.).
    /// Defaults to the provider key name if not set.
    #[serde(default)]
    pub r#type: Option<String>,

    /// Model name
    #[serde(default)]
    pub model: Option<String>,

    /// API key (optional — falls back to env var)
    #[serde(default)]
    pub api_key: Option<String>,

    /// Custom base URL
    #[serde(default)]
    pub base_url: Option<String>,
}

impl ProviderConfig {
    /// Returns the effective provider type: explicit `type` field, or the key name.
    pub fn effective_type(&self, key_name: &str) -> String {
        self.r#type.clone().unwrap_or_else(|| key_name.to_string())
    }
}

impl DriftConfig {
    pub fn load() -> Self {
        let path = config_path();
        if path.exists() {
            match std::fs::read_to_string(&path) {
                Ok(contents) => serde_yaml::from_str(&contents).unwrap_or_default(),
                Err(e) => {
                    tracing::warn!("Failed to read config {:?}: {}", path, e);
                    Self::default()
                }
            }
        } else {
            Self::default()
        }
    }

    /// Resolve provider name: CLI arg > config default_provider > "openai"
    pub fn resolve_provider(&self, cli_provider: Option<&str>) -> String {
        cli_provider
            .map(String::from)
            .or_else(|| self.default_provider.clone())
            .unwrap_or_else(|| "openai".to_string())
    }

    /// Resolve model for a given provider and optional CLI override.
    pub fn resolve_model(&self, provider: &str, cli_model: Option<&str>) -> String {
        cli_model
            .map(String::from)
            .or_else(|| {
                self.providers
                    .get(provider)
                    .and_then(|p| p.model.clone())
            })
            .unwrap_or_else(|| "gpt-4o".to_string())
    }

    /// Resolve API key: CLI > provider config > env var.
    /// Returns None if nothing is configured (provider-specific env var is checked by caller).
    pub fn resolve_api_key(&self, provider: &str, cli_key: Option<&str>) -> Option<String> {
        if let Some(k) = cli_key {
            return Some(k.to_string());
        }
        self.providers
            .get(provider)
            .and_then(|p| p.api_key.clone())
    }

    /// Resolve base URL: CLI > provider config.
    pub fn resolve_base_url(&self, provider: &str, cli_url: Option<&str>) -> Option<String> {
        cli_url
            .map(String::from)
            .or_else(|| {
                self.providers
                    .get(provider)
                    .and_then(|p| p.base_url.clone())
            })
    }
}

fn config_path() -> PathBuf {
    let home = home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(CONFIG_DIR).join(CONFIG_FILE)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| std::env::var("USERPROFILE").ok().map(PathBuf::from))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> DriftConfig {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn test_empty_config_defaults() {
        let cfg = DriftConfig::default();
        assert_eq!(cfg.resolve_provider(None), "openai");
        assert_eq!(cfg.resolve_model("openai", None), "gpt-4o");
    }

    #[test]
    fn test_default_provider_from_config() {
        let cfg = parse("default_provider: anthropic");
        assert_eq!(cfg.resolve_provider(None), "anthropic");
    }

    #[test]
    fn test_cli_overrides_config() {
        let cfg = parse("default_provider: openai");
        assert_eq!(cfg.resolve_provider(Some("deepseek")), "deepseek");
    }

    #[test]
    fn test_provider_model_and_key() {
        let yaml = r#"
default_provider: anthropic
providers:
  anthropic:
    model: claude-sonnet-4-6
    api_key: sk-ant-xxx
  deepseek:
    model: deepseek-chat
    base_url: https://api.deepseek.com
"#;
        let cfg = parse(yaml);
        assert_eq!(cfg.resolve_provider(None), "anthropic");
        assert_eq!(cfg.resolve_model("anthropic", None), "claude-sonnet-4-6");
        assert_eq!(
            cfg.resolve_api_key("anthropic", None).as_deref(),
            Some("sk-ant-xxx")
        );
        assert_eq!(cfg.resolve_model("deepseek", None), "deepseek-chat");
        assert_eq!(
            cfg.resolve_base_url("deepseek", None).as_deref(),
            Some("https://api.deepseek.com")
        );
    }

    #[test]
    fn test_cli_model_overrides_provider_model() {
        let yaml = r#"
providers:
  openai:
    model: gpt-4o
"#;
        let cfg = parse(yaml);
        assert_eq!(cfg.resolve_model("openai", Some("gpt-4o-mini")), "gpt-4o-mini");
    }

    #[test]
    fn test_api_key_cli_priority() {
        let yaml = r#"
providers:
  openai:
    api_key: sk-from-config
"#;
        let cfg = parse(yaml);
        assert_eq!(
            cfg.resolve_api_key("openai", Some("sk-from-cli")).as_deref(),
            Some("sk-from-cli")
        );
    }

    #[test]
    fn test_unknown_provider_falls_back() {
        let cfg = DriftConfig::default();
        assert_eq!(cfg.resolve_model("nonexistent", None), "gpt-4o");
        assert_eq!(cfg.resolve_api_key("nonexistent", None), None);
    }
}
