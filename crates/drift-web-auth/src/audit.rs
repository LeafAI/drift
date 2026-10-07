//! Append-only JSONL audit trail.

use crate::password::MAX_USERNAME_BYTES;
use std::net::IpAddr;

/// What happened, for the audit log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditEvent {
    LoginSuccess,
    LoginFailure,
    LoginThrottled,
    Logout,
    WsAccepted,
    WsRejected,
}

impl AuditEvent {
    fn as_str(self) -> &'static str {
        match self {
            Self::LoginSuccess => "login_success",
            Self::LoginFailure => "login_failure",
            Self::LoginThrottled => "login_throttled",
            Self::Logout => "logout",
            Self::WsAccepted => "ws_accepted",
            Self::WsRejected => "ws_rejected",
        }
    }
}

/// Renders one audit record as a JSON line.
///
/// Takes only an event, an optional username, a client address and a short
/// static-ish `detail`. There is deliberately no parameter through which a
/// password, token or cookie could be passed, so they cannot reach the log by
/// accident. Control characters in the free-text fields are escaped by JSON
/// encoding, so a username containing a newline cannot forge a second record.
pub fn audit_line(
    event: AuditEvent,
    username: Option<&str>,
    ip: IpAddr,
    detail: &str,
    unix_ms: u128,
) -> String {
    let truncated_user = username.map(|u| truncate_chars(u, MAX_USERNAME_BYTES));
    serde_json::json!({
        "ts_ms": unix_ms,
        "event": event.as_str(),
        "user": truncated_user,
        "ip": ip.to_string(),
        "detail": truncate_chars(detail, 200),
    })
    .to_string()
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Appends audit records to a file, one JSON object per line. Best-effort: an
/// I/O error is reported to `tracing` but never fails the request that
/// triggered it (an unwritable audit log must not become a denial of service,
/// nor silently disappear).
#[derive(Debug)]
pub struct AuditLog {
    path: Option<std::path::PathBuf>,
}

impl AuditLog {
    pub fn to_file(path: std::path::PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Discards records (used in tests and when auditing is not configured).
    pub fn disabled() -> Self {
        Self { path: None }
    }

    pub fn record(&self, event: AuditEvent, username: Option<&str>, ip: IpAddr, detail: &str) {
        let Some(path) = &self.path else { return };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut line = audit_line(event, username, ip, detail, now);
        line.push('\n');
        if let Err(e) = Self::append(path, line.as_bytes()) {
            tracing::warn!("failed to write audit log {}: {e}", path.display());
        }
    }

    fn append(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Owner-only: the log names users and source addresses.
            opts.mode(0o600);
        }
        opts.open(path)?.write_all(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn audit_line_is_single_line_json_with_expected_fields() {
        let l =
            audit_line(AuditEvent::LoginFailure, Some("alice"), ip("203.0.113.9"), "bad pw", 42);
        assert!(!l.contains('\n'));
        let v: serde_json::Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["event"], "login_failure");
        assert_eq!(v["user"], "alice");
        assert_eq!(v["ip"], "203.0.113.9");
        assert_eq!(v["ts_ms"], 42);
    }

    #[test]
    fn audit_username_with_newline_cannot_forge_a_second_record() {
        let evil = "alice\n{\"event\":\"login_success\",\"user\":\"admin\"}";
        let l = audit_line(AuditEvent::LoginFailure, Some(evil), ip("1.2.3.4"), "", 0);
        assert_eq!(l.lines().count(), 1, "newline must be escaped: {l}");
        let v: serde_json::Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["event"], "login_failure");
    }

    #[test]
    fn audit_fields_are_truncated() {
        let l = audit_line(
            AuditEvent::LoginFailure,
            Some(&"u".repeat(10_000)),
            ip("1.2.3.4"),
            &"d".repeat(10_000),
            0,
        );
        assert!(l.len() < 1_000, "audit line unbounded: {} bytes", l.len());
    }

    #[test]
    fn audit_log_appends_lines_and_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/audit.log");
        let log = AuditLog::to_file(path.clone());
        log.record(AuditEvent::LoginSuccess, Some("alice"), ip("10.0.0.1"), "ok");
        log.record(AuditEvent::Logout, Some("alice"), ip("10.0.0.1"), "");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
    }
}
