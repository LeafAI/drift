//! The `web.auth` block of `config.yaml`.

use crate::audit::AuditLog;
use crate::gate::WebAuthGate;
use crate::password::{UserTable, UserTableError};
use crate::session::SessionPolicy;
use crate::state::{AuthState, LoginLimits};
use crate::throttle::ThrottlePolicy;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Cookie-login settings. With an empty `users` table login is disabled and
/// every other field is ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebAuthConfig {
    /// username -> argon2id PHC password hash. Generate a value with
    /// `drift auth hash-password`. Plaintext passwords are rejected at startup.
    #[serde(default)]
    pub users: HashMap<String, String>,

    /// Google, GitHub, and GitLab sign-in. Absent means password login only.
    #[serde(default)]
    pub oauth: Option<crate::oauth::OAuthSettings>,

    /// Authenticated usernames permitted to view host-global resources (such as
    /// `~/.drift/mcp.yaml`, `~/.claude/skills/`, `~/.agents/skills/`, and host
    /// peers) in `_cc.leafai/workspace/inventory`. Empty by default to preserve strict
    /// multi-user isolation.
    #[serde(default)]
    pub host_owners: Vec<String>,

    /// Absolute session lifetime in seconds, regardless of activity.
    #[serde(default = "default_session_ttl_seconds")]
    pub session_ttl_seconds: u64,

    /// A session with no *user* activity for this many seconds ends, and any
    /// WebSocket it admitted is closed. Server pings do not count.
    #[serde(default = "default_session_idle_seconds")]
    pub session_idle_seconds: u64,

    /// Failed logins (per username, and separately per client address)
    /// tolerated within `throttle_window_seconds` before a lockout starts.
    #[serde(default = "default_max_login_failures")]
    pub max_login_failures: u32,

    #[serde(default = "default_throttle_window_seconds")]
    pub throttle_window_seconds: u64,

    /// First lockout length in seconds; doubles on each repeat up to
    /// `max_lockout_seconds`.
    #[serde(default = "default_base_lockout_seconds")]
    pub base_lockout_seconds: u64,

    #[serde(default = "default_max_lockout_seconds")]
    pub max_lockout_seconds: u64,

    /// Failed logins, across all users and addresses, tolerated per
    /// `global_failure_window_seconds` before *new* logins are refused until
    /// the window ends. Bounds an attacker who never repeats a username or
    /// address. `0` disables the cap.
    #[serde(default = "default_global_failure_limit")]
    pub global_failure_limit: u32,

    #[serde(default = "default_global_failure_window_seconds")]
    pub global_failure_window_seconds: u64,
}

fn default_session_ttl_seconds() -> u64 {
    8 * 60 * 60
}
fn default_session_idle_seconds() -> u64 {
    30 * 60
}
fn default_max_login_failures() -> u32 {
    5
}
fn default_throttle_window_seconds() -> u64 {
    15 * 60
}
fn default_base_lockout_seconds() -> u64 {
    30
}
fn default_max_lockout_seconds() -> u64 {
    60 * 60
}
fn default_global_failure_limit() -> u32 {
    100
}
fn default_global_failure_window_seconds() -> u64 {
    60
}

impl Default for WebAuthConfig {
    fn default() -> Self {
        Self {
            users: HashMap::new(),
            oauth: None,
            host_owners: Vec::new(),
            session_ttl_seconds: default_session_ttl_seconds(),
            session_idle_seconds: default_session_idle_seconds(),
            max_login_failures: default_max_login_failures(),
            throttle_window_seconds: default_throttle_window_seconds(),
            base_lockout_seconds: default_base_lockout_seconds(),
            max_lockout_seconds: default_max_lockout_seconds(),
            global_failure_limit: default_global_failure_limit(),
            global_failure_window_seconds: default_global_failure_window_seconds(),
        }
    }
}

/// Why `web.auth` could not be turned into a running gate.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("web.auth: {0}")]
    Invalid(String),
    #[error(transparent)]
    Users(#[from] UserTableError),
}

impl WebAuthConfig {
    /// Builds the gate. `Ok(None)` when no users are configured (login off).
    /// A malformed entry is a startup error, not a user who silently can
    /// never sign in.
    pub fn build(
        &self,
        audit_path: std::path::PathBuf,
    ) -> Result<Option<WebAuthGate>, ConfigError> {
        let oauth = match &self.oauth {
            Some(settings) => Some(settings.clone().into_broker().map_err(ConfigError::Invalid)?),
            None => None,
        };
        if self.users.is_empty() && oauth.is_none() {
            return Ok(None);
        }
        for (name, value) in [
            ("session_ttl_seconds", self.session_ttl_seconds),
            ("session_idle_seconds", self.session_idle_seconds),
            ("throttle_window_seconds", self.throttle_window_seconds),
            ("base_lockout_seconds", self.base_lockout_seconds),
            ("max_lockout_seconds", self.max_lockout_seconds),
        ] {
            if value == 0 {
                return Err(ConfigError::Invalid(format!("{name} must be greater than 0")));
            }
        }
        let users = UserTable::new(self.users.clone())?;
        let sessions = SessionPolicy {
            ttl: Duration::from_secs(self.session_ttl_seconds),
            idle: Duration::from_secs(self.session_idle_seconds),
        };
        let throttle = ThrottlePolicy {
            max_failures: self.max_login_failures.max(1),
            window: Duration::from_secs(self.throttle_window_seconds),
            base_lockout: Duration::from_secs(self.base_lockout_seconds),
            max_lockout: Duration::from_secs(self.max_lockout_seconds),
        };
        let limits = LoginLimits {
            global_failures: self.global_failure_limit,
            global_window: Duration::from_secs(self.global_failure_window_seconds.max(1)),
            ..LoginLimits::default()
        };
        let state: Arc<AuthState> = AuthState::with_oauth(
            users,
            sessions,
            throttle,
            AuditLog::to_file(audit_path),
            limits,
            oauth.unwrap_or_default(),
        );
        Ok(Some(WebAuthGate::new(state)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_have_no_users_and_sane_limits() {
        let cfg: WebAuthConfig = serde_yaml_free("{}");
        assert!(cfg.users.is_empty(), "no users means cookie login is off");
        assert_eq!(cfg.session_ttl_seconds, 8 * 3600);
        assert_eq!(cfg.session_idle_seconds, 30 * 60);
        assert_eq!(cfg.max_login_failures, 5);
        assert_eq!(cfg.base_lockout_seconds, 30);
        assert_eq!(cfg.global_failure_limit, 100);
    }

    #[test]
    fn parses_users_and_overrides_keeping_other_defaults() {
        let cfg: WebAuthConfig = serde_yaml_free(
            r#"{"users":{"alice":"$argon2id$x"},"session_ttl_seconds":60,"max_login_failures":3}"#,
        );
        assert_eq!(cfg.users.get("alice").map(String::as_str), Some("$argon2id$x"));
        assert_eq!(cfg.session_ttl_seconds, 60);
        assert!(cfg.host_owners.is_empty());
        assert_eq!(cfg.max_login_failures, 3);
        assert_eq!(cfg.session_idle_seconds, 30 * 60);
    }

    #[test]
    fn a_misspelled_key_is_an_error_not_silently_ignored() {
        let r: Result<WebAuthConfig, _> = serde_json::from_str(r#"{"session_idle_secs":5}"#);
        assert!(r.is_err(), "a typo in a security setting must not fall back to the default");
    }

    #[test]
    fn no_users_builds_no_gate() {
        let cfg = WebAuthConfig::default();
        assert!(cfg.build(std::env::temp_dir().join("never-written.log")).unwrap().is_none());
    }

    #[test]
    fn a_plaintext_password_is_refused_and_names_the_user() {
        let mut cfg = WebAuthConfig::default();
        cfg.users.insert("bob".into(), "hunter2".into());
        let err = cfg.build(std::env::temp_dir().join("x.log")).err().unwrap().to_string();
        assert!(err.contains("bob") && err.contains("hash-password"), "got: {err}");
    }

    #[test]
    fn zero_durations_are_refused() {
        let mut cfg = WebAuthConfig::default();
        cfg.users.insert("a".into(), crate::hash_password("pw").unwrap());
        cfg.session_idle_seconds = 0;
        let err = cfg.build(std::env::temp_dir().join("x.log")).err().unwrap().to_string();
        assert!(err.contains("session_idle_seconds"), "got: {err}");
    }

    fn serde_yaml_free(json: &str) -> WebAuthConfig {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn parses_host_owners() {
        let cfg: WebAuthConfig =
            serde_json::from_str(r#"{"users":{},"host_owners":["alice","admin"]}"#).unwrap();
        assert_eq!(cfg.host_owners, vec!["alice", "admin"]);
    }
}
