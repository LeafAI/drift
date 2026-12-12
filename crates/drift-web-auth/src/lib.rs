//! Optional cookie-session login for drift's WebSocket/HTTP transport.
//!
//! This crate is the *implementation* of the [`drift_core::web_gate`] seam.
//! The `drift` binary links it only when built with its `web-auth` feature, so
//! a default build contains none of this code and none of its dependencies
//! (argon2, session handling, throttling).
//!
//! - [`password`]: static user table, argon2id, and a bounded blocking pool;
//! - [`throttle`]: per-key lockouts with in-flight accounting, plus a global cap;
//! - [`session`]: server-side sessions keyed by token digest, with live close;
//! - [`cookie`]: the session cookie;
//! - [`audit`]: append-only JSONL trail;
//! - [`state`]: [`AuthState`], the login/logout decisions;
//! - [`gate`]: [`WebAuthGate`], the [`drift_core::web_gate::ConnectionGate`] impl;
//! - [`config`]: the `web.auth` settings block.

pub mod audit;
pub mod config;
pub mod cookie;
pub mod gate;
pub mod oauth;
pub mod password;
pub mod session;
pub mod state;
pub mod throttle;

pub use audit::{AuditEvent, AuditLog, audit_line};
pub use config::{ConfigError, WebAuthConfig};
pub use cookie::{SESSION_COOKIE, clear_cookie, session_cookie, token_from_cookie_header};
pub use gate::WebAuthGate;
pub use oauth::OAuthBroker;
pub use password::{
    MAX_PASSWORD_BYTES, MAX_USERNAME_BYTES, UserTable, UserTableError, VerifyError, VerifyPool,
    hash_password, is_valid_password_hash,
};
pub use session::{SessionCheck, SessionPolicy, SessionStore, SessionToken};
pub use state::{AuthState, LoginLimits, LoginOutcome};
pub use throttle::{GlobalLimiter, Throttle, ThrottlePolicy};

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}
