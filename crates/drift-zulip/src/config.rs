use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use thiserror::Error;

pub const DEFAULT_CONTROL_TOPIC: &str = "control";
pub const DEFAULT_STREAM: &str = "drift";
pub const DEFAULT_MAX_REQUESTS_PER_MIN: u32 = 160;
pub const DEFAULT_FLUSH_INTERVAL_MS: u64 = 1500;
pub const ZULIP_HARD_RATE_LIMIT_PER_MIN: u32 = 200;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to parse YAML config: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("missing required field: {0}")]
    Missing(&'static str),
    #[error("max_requests_per_min ({0}) must be between 1 and {ZULIP_HARD_RATE_LIMIT_PER_MIN}")]
    InvalidRateLimit(u32),
    #[error(
        "zulip.user_map requires nonzero sender IDs and nonempty local usernames without surrounding whitespace"
    )]
    InvalidUserMap,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ZulipConfigFile {
    pub zulip: ZulipConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ZulipConfig {
    /// Presence of the `zulip:` section enables the integration automatically.
    /// Set `enabled: false` explicitly to disable it without removing the block.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub server_url: String,
    pub bot_email: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_stream")]
    pub stream: String,
    #[serde(default = "default_control_topic")]
    pub control_topic: String,
    /// Allowed Zulip numeric user IDs (recommended, immune to Zulip email privacy).
    #[serde(default)]
    pub allowed_user_ids: Vec<u64>,
    /// Zulip sender ID to Drift username, after the ordinary allowlist check.
    /// When set, unmapped senders cannot use the trusted local connection.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub user_map: BTreeMap<u64, String>,
    /// Legacy/optional allowed email addresses.
    #[serde(default)]
    pub allowed_users: Vec<String>,
    #[serde(default = "default_max_requests_per_min")]
    pub max_requests_per_min: u32,
    #[serde(default = "default_flush_interval_ms")]
    pub flush_interval_ms: u64,
}

fn default_enabled() -> bool {
    true
}

fn default_stream() -> String {
    DEFAULT_STREAM.to_string()
}

fn default_control_topic() -> String {
    DEFAULT_CONTROL_TOPIC.to_string()
}

fn default_max_requests_per_min() -> u32 {
    DEFAULT_MAX_REQUESTS_PER_MIN
}

fn default_flush_interval_ms() -> u64 {
    DEFAULT_FLUSH_INTERVAL_MS
}

impl ZulipConfig {
    /// Parse a YAML document containing a top-level `zulip:` key.
    ///
    /// If the `zulip:` key is present, `enabled` defaults to `true`.
    pub fn from_yaml_str(yaml: &str) -> Result<Self, ConfigError> {
        let wrapper: ZulipConfigFile = serde_yaml::from_str(yaml)?;
        let mut cfg = wrapper.zulip;
        if cfg.api_key.trim().is_empty()
            && let Ok(env_key) = std::env::var("DRIFT_ZULIP_API_KEY")
        {
            cfg.api_key = env_key;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.server_url.trim().is_empty() {
            return Err(ConfigError::Missing("server_url"));
        }
        if self.bot_email.trim().is_empty() {
            return Err(ConfigError::Missing("bot_email"));
        }
        if self.api_key.trim().is_empty() {
            return Err(ConfigError::Missing("api_key"));
        }
        if self.stream.trim().is_empty() {
            return Err(ConfigError::Missing("stream"));
        }
        if self.control_topic.trim().is_empty() {
            return Err(ConfigError::Missing("control_topic"));
        }
        if self
            .user_map
            .iter()
            .any(|(id, name)| *id == 0 || name.trim().is_empty() || name.trim() != name)
        {
            return Err(ConfigError::InvalidUserMap);
        }
        if self.max_requests_per_min == 0
            || self.max_requests_per_min > ZULIP_HARD_RATE_LIMIT_PER_MIN
        {
            return Err(ConfigError::InvalidRateLimit(self.max_requests_per_min));
        }
        Ok(())
    }

    pub fn normalized_server_url(&self) -> String {
        self.server_url.trim_end_matches('/').to_string()
    }

    pub fn allowed_user_id_set(&self) -> HashSet<u64> {
        self.allowed_user_ids.iter().copied().collect()
    }

    pub fn allowed_user_set(&self) -> HashSet<String> {
        self.allowed_users
            .iter()
            .map(|u| u.trim().to_ascii_lowercase())
            .filter(|u| !u.is_empty())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enables_automatically_when_present_in_yaml() {
        let yaml = r#"
zulip:
  server_url: "https://zulip.example.com/"
  bot_email: "drift-bot@zulip.example.com"
  api_key: "secret"
  allowed_user_ids:
    - 1238818
"#;
        let cfg = ZulipConfig::from_yaml_str(yaml).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.normalized_server_url(), "https://zulip.example.com");
        assert_eq!(cfg.stream, "drift");
        assert_eq!(cfg.control_topic, "control");
        assert_eq!(cfg.max_requests_per_min, 160);
        assert_eq!(cfg.flush_interval_ms, 1500);
        assert!(cfg.allowed_user_id_set().contains(&1238818));
    }

    #[test]
    fn allows_explicit_disable_in_yaml() {
        let yaml = r#"
zulip:
  enabled: false
  server_url: "https://zulip.example.com"
  bot_email: "bot@zulip.example.com"
  api_key: "secret"
"#;
        let cfg = ZulipConfig::from_yaml_str(yaml).unwrap();
        assert!(!cfg.enabled);
    }

    #[test]
    fn rejects_invalid_account_mappings() {
        for mapping in ["0: alice", "10: ''", "10: ' alice'"] {
            let yaml = format!(
                "zulip:\n  server_url: https://zulip.example.com\n  bot_email: bot@example.com\n  api_key: test\n  user_map:\n    {mapping}"
            );
            assert!(matches!(ZulipConfig::from_yaml_str(&yaml), Err(ConfigError::InvalidUserMap)));
        }
    }

    #[test]
    fn rejects_rate_limit_above_zulip_threshold() {
        let yaml = r#"
zulip:
  server_url: "https://zulip.example.com"
  bot_email: "bot@zulip.example.com"
  api_key: "secret"
  max_requests_per_min: 201
"#;
        let err = ZulipConfig::from_yaml_str(yaml).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidRateLimit(201)));
    }
}
