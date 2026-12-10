use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum PermissionError {
    #[error("Invalid permission format: {0}")]
    InvalidFormat(String),

    #[error("Unknown permission type: {0}")]
    UnknownType(String),

    #[error("Permission denied: {0}")]
    Denied(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Permission {
    FsRead(String),
    FsWrite(String),
    ShellExec(String),
    HttpFetch(String),
    McpConnect(String),
    AcpCreate,
    LlmChat,
}

/// Three-way outcome of evaluating a permission against a policy: an explicit
/// allow, an explicit deny, or a gap (`Ask`) that matches neither list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    Ask,
}

impl Permission {
    pub fn to_pattern_string(&self) -> String {
        match self {
            Permission::FsRead(path) => format!("fs:read:{}", path),
            Permission::FsWrite(path) => format!("fs:write:{}", path),
            Permission::ShellExec(cmd) => format!("shell:exec:{}", cmd),
            Permission::HttpFetch(host) => format!("http:fetch:{}", host),
            Permission::McpConnect(server) => format!("mcp:connect:{}", server),
            Permission::AcpCreate => "acp:create".to_string(),
            Permission::LlmChat => "llm:chat".to_string(),
        }
    }

    pub fn matches(&self, pattern: &str) -> bool {
        let self_str = self.to_pattern_string();
        pattern_matches(&self_str, pattern)
    }

    /// True for permissions that can change state outside the conversation
    /// (files, shell, MCP server connections, sub-agent sessions). False for
    /// read-only/inspection permissions. Used by `plan` permission mode to
    /// block mutations while still letting the model investigate freely.
    ///
    /// `McpConnect` is treated as mutating even though connecting itself is
    /// inert: once connected, the server's own tools are not individually
    /// gated by this permission model, so the connection is the actual
    /// capability boundary. `AcpCreate` (spawning a sub-agent session) is
    /// mutating for the same reason -- a spawned session can do anything.
    pub fn is_mutating(&self) -> bool {
        matches!(
            self,
            Permission::FsWrite(_)
                | Permission::ShellExec(_)
                | Permission::McpConnect(_)
                | Permission::AcpCreate
        )
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_pattern_string())
    }
}

fn pattern_matches(s: &str, pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }

    let pattern_parts: Vec<&str> = pattern.split(':').collect();
    let s_parts: Vec<&str> = s.split(':').collect();

    for (i, pattern_part) in pattern_parts.iter().enumerate() {
        if *pattern_part == "*" {
            if i == pattern_parts.len() - 1 {
                return true;
            }
            continue;
        }

        if i >= s_parts.len() {
            return false;
        }

        let s_part = s_parts[i];
        if !pattern_part_matches(s_part, pattern_part) {
            return false;
        }
    }

    if pattern_parts.len() < s_parts.len()
        && let Some(last) = pattern_parts.last()
        && *last != "*"
    {
        return false;
    }

    true
}

fn pattern_part_matches(s: &str, pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }

    if let Some(prefix) = pattern.strip_suffix('*') {
        return s.starts_with(prefix);
    }

    s == pattern
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PermissionSet {
    allowed: Vec<String>,
    denied: Vec<String>,
}

impl PermissionSet {
    pub fn new() -> Self {
        Self { allowed: Vec::new(), denied: Vec::new() }
    }

    pub fn allow(&mut self, pattern: impl Into<String>) {
        self.allowed.push(pattern.into());
    }

    pub fn deny(&mut self, pattern: impl Into<String>) {
        self.denied.push(pattern.into());
    }

    /// Returns true if `permission` matches an explicit `deny` pattern.
    ///
    /// Unlike [`check`](Self::check) this consults *only* the deny list — a
    /// permission that is simply not in the allow set is **not** reported as
    /// denied. Recursive tools use this to subtract explicitly-denied sub-paths
    /// from a walk that a broad parent allow already authorized, without
    /// changing behavior for allow-only policies (which have no deny patterns).
    pub fn is_denied(&self, permission: &Permission) -> bool {
        self.denied.iter().any(|pattern| permission.matches(pattern))
    }

    pub fn check(&self, permission: &Permission) -> Result<(), PermissionError> {
        let perm_str = permission.to_pattern_string();

        for deny_pattern in &self.denied {
            if permission.matches(deny_pattern) {
                return Err(PermissionError::Denied(format!(
                    "Permission {} denied by pattern {}",
                    perm_str, deny_pattern
                )));
            }
        }

        for allow_pattern in &self.allowed {
            if permission.matches(allow_pattern) {
                return Ok(());
            }
        }

        Err(PermissionError::Denied(format!("Permission {} not in allowed set", perm_str)))
    }

    /// Classifies a permission without the allow-all-on-gap semantics of
    /// [`check`](Self::check). A deny match returns [`Decision::Deny`], an allow
    /// match returns [`Decision::Allow`], and anything matching neither list
    /// returns [`Decision::Ask`]. `check()` is intentionally left unchanged so the
    /// enforce path and all existing callers keep denying gaps.
    pub fn classify(&self, permission: &Permission) -> Decision {
        if self.denied.iter().any(|p| permission.matches(p)) {
            return Decision::Deny;
        }
        if self.allowed.iter().any(|p| permission.matches(p)) {
            return Decision::Allow;
        }
        Decision::Ask
    }

    pub fn parse(input: &str) -> Result<Self, PermissionError> {
        let mut set = PermissionSet::new();

        for line in input.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let parts: Vec<&str> = line.splitn(2, ' ').collect();
            let (action, pattern) = match parts.as_slice() {
                ["allow", pattern] => ("allow", *pattern),
                ["deny", pattern] => ("deny", *pattern),
                _ => ("allow", line),
            };

            validate_pattern(pattern)?;

            match action {
                "allow" => set.allow(pattern),
                "deny" => set.deny(pattern),
                _ => unreachable!(),
            }
        }

        Ok(set)
    }

    pub fn from_allowed_patterns<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut set = Self::new();
        for pattern in patterns {
            set.allow(pattern);
        }
        set
    }
}

fn validate_pattern(pattern: &str) -> Result<(), PermissionError> {
    let parts: Vec<&str> = pattern.split(':').collect();

    if parts.is_empty() {
        return Err(PermissionError::InvalidFormat("Empty permission pattern".to_string()));
    }

    match parts[0] {
        "fs" => {
            if parts.len() < 2 {
                return Err(PermissionError::InvalidFormat(format!(
                    "fs permission requires subtype: {}",
                    pattern
                )));
            }
            match parts[1] {
                "read" | "write" => Ok(()),
                other => {
                    Err(PermissionError::UnknownType(format!("Unknown fs subtype: {}", other)))
                }
            }
        }
        "shell" => {
            if parts.len() < 2 || parts[1] != "exec" {
                return Err(PermissionError::InvalidFormat(format!(
                    "shell permission requires 'exec' subtype: {}",
                    pattern
                )));
            }
            Ok(())
        }
        "http" => {
            if parts.len() < 2 || parts[1] != "fetch" {
                return Err(PermissionError::InvalidFormat(format!(
                    "http permission requires 'fetch' subtype: {}",
                    pattern
                )));
            }
            Ok(())
        }
        "mcp" => {
            if parts.len() < 2 || parts[1] != "connect" {
                return Err(PermissionError::InvalidFormat(format!(
                    "mcp permission requires 'connect' subtype: {}",
                    pattern
                )));
            }
            Ok(())
        }
        "acp" => {
            if parts.len() < 2 || parts[1] != "create" {
                return Err(PermissionError::InvalidFormat(format!(
                    "acp permission requires 'create' subtype: {}",
                    pattern
                )));
            }
            Ok(())
        }
        "llm" => {
            if parts.len() < 2 || parts[1] != "chat" {
                return Err(PermissionError::InvalidFormat(format!(
                    "llm permission requires 'chat' subtype: {}",
                    pattern
                )));
            }
            Ok(())
        }
        "*" => Ok(()),
        other => Err(PermissionError::UnknownType(format!("Unknown permission type: {}", other))),
    }
}

impl core::str::FromStr for Permission {
    type Err = PermissionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.splitn(3, ':').collect();

        if parts.is_empty() {
            return Err(PermissionError::InvalidFormat("Empty permission".to_string()));
        }

        match parts[0] {
            "fs" => {
                if parts.len() < 3 {
                    return Err(PermissionError::InvalidFormat(format!(
                        "fs permission requires subtype and path: {}",
                        s
                    )));
                }
                match parts[1] {
                    "read" => Ok(Permission::FsRead(parts[2].to_string())),
                    "write" => Ok(Permission::FsWrite(parts[2].to_string())),
                    other => {
                        Err(PermissionError::UnknownType(format!("Unknown fs subtype: {}", other)))
                    }
                }
            }
            "shell" => {
                if parts.len() < 3 || parts[1] != "exec" {
                    return Err(PermissionError::InvalidFormat(format!(
                        "shell exec permission requires command: {}",
                        s
                    )));
                }
                Ok(Permission::ShellExec(parts[2].to_string()))
            }
            "http" => {
                if parts.len() < 3 || parts[1] != "fetch" {
                    return Err(PermissionError::InvalidFormat(format!(
                        "http fetch permission requires host: {}",
                        s
                    )));
                }
                Ok(Permission::HttpFetch(parts[2].to_string()))
            }
            "mcp" => {
                if parts.len() < 3 || parts[1] != "connect" {
                    return Err(PermissionError::InvalidFormat(format!(
                        "mcp connect permission requires server: {}",
                        s
                    )));
                }
                Ok(Permission::McpConnect(parts[2].to_string()))
            }
            "acp" => {
                if parts.len() < 2 || parts[1] != "create" {
                    return Err(PermissionError::InvalidFormat(format!(
                        "acp permission must be 'acp:create': {}",
                        s
                    )));
                }
                Ok(Permission::AcpCreate)
            }
            "llm" => {
                if parts.len() < 2 || parts[1] != "chat" {
                    return Err(PermissionError::InvalidFormat(format!(
                        "llm permission must be 'llm:chat': {}",
                        s
                    )));
                }
                Ok(Permission::LlmChat)
            }
            other => {
                Err(PermissionError::UnknownType(format!("Unknown permission type: {}", other)))
            }
        }
    }
}

impl TryFrom<&str> for Permission {
    type Error = PermissionError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        s.parse()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_permission_to_pattern_string() {
        assert_eq!(Permission::FsRead("/tmp".to_string()).to_pattern_string(), "fs:read:/tmp");
        assert_eq!(Permission::FsWrite("/data".to_string()).to_pattern_string(), "fs:write:/data");
        assert_eq!(Permission::ShellExec("git".to_string()).to_pattern_string(), "shell:exec:git");
        assert_eq!(
            Permission::HttpFetch("https://example.com".to_string()).to_pattern_string(),
            "http:fetch:https://example.com"
        );
        assert_eq!(
            Permission::McpConnect("server1".to_string()).to_pattern_string(),
            "mcp:connect:server1"
        );
        assert_eq!(Permission::AcpCreate.to_pattern_string(), "acp:create");
        assert_eq!(Permission::LlmChat.to_pattern_string(), "llm:chat");
    }

    #[test]
    fn test_is_mutating_covers_every_variant() {
        // Mutating: can change state outside the conversation.
        assert!(Permission::FsWrite("/x".to_string()).is_mutating());
        assert!(Permission::ShellExec("git".to_string()).is_mutating());
        assert!(Permission::McpConnect("server1".to_string()).is_mutating());
        assert!(Permission::AcpCreate.is_mutating());
        // Non-mutating: read-only/inspection.
        assert!(!Permission::FsRead("/x".to_string()).is_mutating());
        assert!(!Permission::HttpFetch("https://example.com".to_string()).is_mutating());
        assert!(!Permission::LlmChat.is_mutating());
    }

    #[test]
    fn test_permission_from_str() {
        assert!(matches!(
            Permission::try_from("fs:read:/tmp").unwrap(),
            Permission::FsRead(p) if p == "/tmp"
        ));
        assert!(matches!(
            Permission::try_from("fs:write:/data").unwrap(),
            Permission::FsWrite(p) if p == "/data"
        ));
        assert!(matches!(
            Permission::try_from("shell:exec:git").unwrap(),
            Permission::ShellExec(c) if c == "git"
        ));
        assert!(matches!(
            Permission::try_from("http:fetch:https://example.com").unwrap(),
            Permission::HttpFetch(h) if h == "https://example.com"
        ));
        assert!(matches!(
            Permission::try_from("mcp:connect:server1").unwrap(),
            Permission::McpConnect(s) if s == "server1"
        ));
        assert!(matches!(Permission::try_from("acp:create").unwrap(), Permission::AcpCreate));
        assert!(matches!(Permission::try_from("llm:chat").unwrap(), Permission::LlmChat));
    }

    #[test]
    fn test_permission_from_str_invalid() {
        assert!(Permission::try_from("").is_err());
        assert!(Permission::try_from("unknown:type").is_err());
        assert!(Permission::try_from("fs:read").is_err());
        assert!(Permission::try_from("fs:invalid:/tmp").is_err());
    }

    #[test]
    fn test_pattern_matches_exact() {
        assert!(pattern_matches("fs:read:/tmp", "fs:read:/tmp"));
        assert!(!pattern_matches("fs:read:/tmp", "fs:read:/data"));
    }

    #[test]
    fn test_pattern_matches_wildcard_type() {
        assert!(pattern_matches("fs:read:/tmp", "*"));
        assert!(pattern_matches("shell:exec:git", "*"));
        assert!(pattern_matches("llm:chat", "*"));
    }

    #[test]
    fn test_pattern_matches_wildcard_subtype() {
        assert!(pattern_matches("fs:read:/tmp", "fs:*"));
        assert!(pattern_matches("fs:write:/tmp", "fs:*"));
        assert!(!pattern_matches("shell:exec:git", "fs:*"));
    }

    #[test]
    fn test_pattern_matches_wildcard_value() {
        assert!(pattern_matches("fs:read:/tmp/file", "fs:read:*"));
        assert!(pattern_matches("fs:read:/tmp/subdir/file", "fs:read:/tmp/*"));
        assert!(pattern_matches("fs:read:/tmp/abc", "fs:read:/tm*"));
        assert!(!pattern_matches("fs:read:/data/file", "fs:read:/tmp/*"));
    }

    #[test]
    fn test_pattern_matches_shell_wildcard() {
        assert!(pattern_matches("shell:exec:git", "shell:exec:*"));
        assert!(pattern_matches("shell:exec:git status", "shell:exec:git*"));
        assert!(pattern_matches("shell:exec:grep", "shell:exec:g*"));
    }

    #[test]
    fn test_permission_matches() {
        let perm = Permission::FsRead("/tmp/file".to_string());
        assert!(perm.matches("fs:read:*"));
        assert!(perm.matches("fs:read:/tmp/*"));
        assert!(perm.matches("*"));
        assert!(!perm.matches("fs:write:*"));
        assert!(!perm.matches("fs:read:/data/*"));
    }

    #[test]
    fn test_permission_set_allow() {
        let mut set = PermissionSet::new();
        set.allow("fs:read:*");

        assert!(set.check(&Permission::FsRead("/tmp".to_string())).is_ok());
        assert!(set.check(&Permission::FsRead("/data".to_string())).is_ok());
        assert!(set.check(&Permission::FsWrite("/tmp".to_string())).is_err());
    }

    #[test]
    fn test_is_denied_only_consults_deny_list() {
        let mut set = PermissionSet::new();
        set.allow("fs:read:/project*");
        set.deny("fs:read:/project/secret/*");

        // Explicitly denied sub-path.
        assert!(set.is_denied(&Permission::FsRead("/project/secret/key".to_string())));
        // Allowed sub-path is not "denied" even though it is also not the deny target.
        assert!(!set.is_denied(&Permission::FsRead("/project/src/main.rs".to_string())));
        // A permission outside the allow set is NOT reported as denied (that is
        // check()'s job) — is_denied only subtracts explicit denies.
        assert!(!set.is_denied(&Permission::FsRead("/etc/passwd".to_string())));

        // Allow-only policy (no deny patterns) never reports anything denied.
        let allow_only = PermissionSet::from_allowed_patterns(vec!["fs:read:*"]);
        assert!(!allow_only.is_denied(&Permission::FsRead("/anything".to_string())));
    }

    #[test]
    fn test_permission_set_deny_priority() {
        let mut set = PermissionSet::new();
        set.allow("fs:read:*");
        set.deny("fs:read:/secret/*");

        assert!(set.check(&Permission::FsRead("/tmp".to_string())).is_ok());
        assert!(set.check(&Permission::FsRead("/secret/file".to_string())).is_err());
    }

    #[test]
    fn test_permission_set_empty_denies_all() {
        let set = PermissionSet::new();

        assert!(set.check(&Permission::FsRead("/tmp".to_string())).is_err());
        assert!(set.check(&Permission::LlmChat).is_err());
        assert!(set.check(&Permission::AcpCreate).is_err());
    }

    #[test]
    fn test_permission_set_parse() {
        let input = r#"
# Allow all fs read operations
allow fs:read:*
# Allow git commands
allow shell:exec:git*
# Deny sensitive paths
deny fs:read:/etc/*
allow llm:chat
"#;

        let set = PermissionSet::parse(input).unwrap();

        assert!(set.check(&Permission::FsRead("/tmp".to_string())).is_ok());
        assert!(set.check(&Permission::ShellExec("git status".to_string())).is_ok());
        assert!(set.check(&Permission::FsRead("/etc/passwd".to_string())).is_err());
        assert!(set.check(&Permission::LlmChat).is_ok());
        assert!(set.check(&Permission::AcpCreate).is_err());
    }

    #[test]
    fn test_permission_set_parse_simple() {
        let input = "fs:read:*\nshell:exec:ls";
        let set = PermissionSet::parse(input).unwrap();

        assert!(set.check(&Permission::FsRead("/tmp".to_string())).is_ok());
        assert!(set.check(&Permission::ShellExec("ls".to_string())).is_ok());
        assert!(set.check(&Permission::ShellExec("rm".to_string())).is_err());
    }

    #[test]
    fn test_permission_set_from_allowed_patterns() {
        let set = PermissionSet::from_allowed_patterns(vec!["fs:read:*", "llm:chat"]);

        assert!(set.check(&Permission::FsRead("/tmp".to_string())).is_ok());
        assert!(set.check(&Permission::LlmChat).is_ok());
        assert!(set.check(&Permission::AcpCreate).is_err());
    }

    #[test]
    fn test_validate_pattern() {
        assert!(validate_pattern("fs:read:*").is_ok());
        assert!(validate_pattern("fs:write:/tmp/*").is_ok());
        assert!(validate_pattern("shell:exec:git").is_ok());
        assert!(validate_pattern("http:fetch:*").is_ok());
        assert!(validate_pattern("mcp:connect:server1").is_ok());
        assert!(validate_pattern("acp:create").is_ok());
        assert!(validate_pattern("llm:chat").is_ok());
        assert!(validate_pattern("*").is_ok());

        assert!(validate_pattern("").is_err());
        assert!(validate_pattern("unknown:type").is_err());
        assert!(validate_pattern("fs:invalid:*").is_err());
        assert!(validate_pattern("shell:invalid:cmd").is_err());
    }

    #[test]
    fn test_wildcard_at_different_levels() {
        let mut set = PermissionSet::new();
        set.allow("*");

        assert!(set.check(&Permission::FsRead("/tmp".to_string())).is_ok());
        assert!(set.check(&Permission::ShellExec("any".to_string())).is_ok());
        assert!(set.check(&Permission::LlmChat).is_ok());
        assert!(set.check(&Permission::AcpCreate).is_ok());
    }

    #[test]
    fn test_partial_wildcard_matching() {
        let mut set = PermissionSet::new();
        set.allow("fs:read:/home/user/*");

        assert!(set.check(&Permission::FsRead("/home/user/file.txt".to_string())).is_ok());
        assert!(
            set.check(&Permission::FsRead("/home/user/documents/report.pdf".to_string())).is_ok()
        );
        assert!(set.check(&Permission::FsRead("/home/other/file.txt".to_string())).is_err());
    }

    #[test]
    fn test_http_fetch_permissions() {
        let mut set = PermissionSet::new();
        set.allow("http:fetch:https://api.example.com/*");
        set.deny("http:fetch:https://api.example.com/secret/*");

        assert!(
            set.check(&Permission::HttpFetch("https://api.example.com/data".to_string())).is_ok()
        );
        assert!(
            set.check(&Permission::HttpFetch("https://api.example.com/secret/data".to_string()))
                .is_err()
        );
        assert!(set.check(&Permission::HttpFetch("https://other.com".to_string())).is_err());
    }

    #[test]
    fn test_mcp_connect_permissions() {
        let mut set = PermissionSet::new();
        set.allow("mcp:connect:trusted-*");

        assert!(set.check(&Permission::McpConnect("trusted-server1".to_string())).is_ok());
        assert!(set.check(&Permission::McpConnect("trusted-server2".to_string())).is_ok());
        assert!(set.check(&Permission::McpConnect("untrusted-server".to_string())).is_err());
    }

    #[test]
    fn test_classify_allow_deny_ask() {
        let mut set = PermissionSet::new();
        set.allow("fs:read:/project/*");
        set.deny("fs:read:/project/.env");

        // deny wins over allow
        assert_eq!(set.classify(&Permission::FsRead("/project/.env".into())), Decision::Deny);
        // explicit allow
        assert_eq!(set.classify(&Permission::FsRead("/project/main.rs".into())), Decision::Allow);
        // gap -> ask
        assert_eq!(set.classify(&Permission::FsRead("/etc/passwd".into())), Decision::Ask);
        // wildcard allow
        let mut wild = PermissionSet::new();
        wild.allow("*");
        assert_eq!(wild.classify(&Permission::ShellExec("anything".into())), Decision::Allow);
        // empty set: everything is a gap
        let empty = PermissionSet::new();
        assert_eq!(empty.classify(&Permission::LlmChat), Decision::Ask);
    }
}
