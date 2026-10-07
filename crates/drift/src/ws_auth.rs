//! Authentication for the WebSocket/HTTP transport: a static user table with
//! argon2id password hashes, server-side sessions, login throttling and an
//! audit trail.
//!
//! Everything here is pure, in-memory logic with injectable time and
//! randomness-free verification, so each rule that matters for security is
//! unit-testable without sockets:
//!
//! - passwords are verified against argon2id PHC strings, never stored plain;
//! - an unknown user costs the same CPU time as a wrong password, so response
//!   time does not reveal which usernames exist;
//! - a session token is 256 random bits; only its SHA-256 is kept server-side,
//!   so a leaked session table cannot be replayed as cookies;
//! - failed logins are throttled per username *and* per client address, so
//!   neither one account being hammered nor one address spraying many
//!   usernames goes unnoticed.

use argon2::password_hash::PasswordVerifier;
use argon2::{Argon2, PasswordHasher};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Name of the session cookie.
pub const SESSION_COOKIE: &str = "drift_session";

/// Header a state-changing request must carry. A cross-site HTML form (or
/// `fetch` in `no-cors` mode) cannot set a custom header, so requiring it
/// closes the CSRF hole that remains if `SameSite` handling differs between
/// browsers.
pub const CSRF_HEADER: &str = "x-drift-csrf";

/// Hard cap on accepted password length. Argon2 cost grows with input only
/// weakly, but an unbounded body is still a resource-exhaustion handle.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// Hard cap on username length, for the same reason and to keep audit lines
/// and throttle keys bounded.
pub const MAX_USERNAME_BYTES: usize = 128;

// ---------------------------------------------------------------------------
// Passwords
// ---------------------------------------------------------------------------

/// Hashes `password` with argon2id (the crate's recommended default
/// parameters) and a fresh random salt, returning a PHC string
/// (`$argon2id$v=19$m=...`) suitable for `web.auth.users` in `config.yaml`.
pub fn hash_password(password: &str) -> Result<String, String> {
    if password.is_empty() {
        return Err("password must not be empty".into());
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(format!("password longer than {MAX_PASSWORD_BYTES} bytes"));
    }
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| format!("failed to hash password: {e}"))
}

/// True when `phc` parses as an argon2 PHC hash. Used to reject a malformed
/// `web.auth.users` entry at startup instead of discovering it at the first
/// login attempt (where it would silently make that user unable to sign in).
pub fn is_valid_password_hash(phc: &str) -> bool {
    phc.starts_with("$argon2")
        && Argon2::default().verify_password(b"", phc).map_or_else(
            // A wrong password is the expected "valid hash" outcome; only a
            // parse/format failure means the stored value is unusable.
            |e| matches!(e, argon2::password_hash::Error::PasswordInvalid),
            |()| true,
        )
}

/// A syntactically valid argon2id hash of a random password nobody knows.
/// Verified against when the requested user does not exist so the unknown-user
/// path performs the same argon2 work as the wrong-password path.
fn decoy_hash() -> &'static str {
    use std::sync::OnceLock;
    static DECOY: OnceLock<String> = OnceLock::new();
    DECOY.get_or_init(|| {
        let mut junk = [0u8; 24];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut junk);
        hash_password(&hex(&junk)).expect("hashing a fixed-length ASCII string cannot fail")
    })
}

/// The static user table: username -> argon2 PHC hash.
#[derive(Debug, Clone, Default)]
pub struct UserTable {
    users: HashMap<String, String>,
}

/// A user-table entry that could not be accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UserTableError {
    #[error("web.auth.users: username {0:?} is empty or longer than {MAX_USERNAME_BYTES} bytes")]
    BadUsername(String),
    #[error(
        "web.auth.users: the password hash for {0:?} is not a valid argon2 PHC string; \
         generate one with `drift auth hash-password`"
    )]
    BadHash(String),
}

impl UserTable {
    /// Builds a table, rejecting any entry that could never authenticate so a
    /// typo in the config fails loudly at startup.
    pub fn new<I>(entries: I) -> Result<Self, UserTableError>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut users = HashMap::new();
        for (name, hash) in entries {
            if name.is_empty() || name.len() > MAX_USERNAME_BYTES {
                return Err(UserTableError::BadUsername(name));
            }
            if !is_valid_password_hash(&hash) {
                return Err(UserTableError::BadHash(name));
            }
            users.insert(name, hash);
        }
        Ok(Self { users })
    }

    pub fn is_empty(&self) -> bool {
        self.users.is_empty()
    }

    pub fn len(&self) -> usize {
        self.users.len()
    }

    /// Verifies `password` for `username`. Always performs exactly one argon2
    /// verification, whether or not the user exists.
    pub fn verify(&self, username: &str, password: &str) -> bool {
        if password.len() > MAX_PASSWORD_BYTES {
            // Still burn one verification against the decoy so an oversized
            // request is not distinguishable by timing from a normal miss.
            let _ = Argon2::default().verify_password(b"", decoy_hash());
            return false;
        }
        match self.users.get(username) {
            Some(hash) => {
                Argon2::default().verify_password(password.as_bytes(), hash.as_str()).is_ok()
            }
            None => {
                // Same argon2 work as the branch above; the result is
                // discarded and the answer is always "no such user".
                let _ = Argon2::default().verify_password(password.as_bytes(), decoy_hash());
                false
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Throttling
// ---------------------------------------------------------------------------

/// Limits for failed logins. After `max_failures` failures within `window`,
/// further attempts for that key are refused until the lockout expires; each
/// repeated lockout doubles the penalty up to `max_lockout`.
#[derive(Debug, Clone, Copy)]
pub struct ThrottlePolicy {
    pub max_failures: u32,
    pub window: Duration,
    pub base_lockout: Duration,
    pub max_lockout: Duration,
}

impl Default for ThrottlePolicy {
    fn default() -> Self {
        Self {
            max_failures: 5,
            window: Duration::from_secs(15 * 60),
            base_lockout: Duration::from_secs(30),
            max_lockout: Duration::from_secs(60 * 60),
        }
    }
}

#[derive(Debug, Default, Clone)]
struct Bucket {
    failures: u32,
    window_start: Option<Instant>,
    locked_until: Option<Instant>,
    lockouts: u32,
}

/// Tracks failed logins by an arbitrary string key (a username, or an IP).
#[derive(Debug)]
pub struct Throttle {
    policy: ThrottlePolicy,
    buckets: Mutex<HashMap<String, Bucket>>,
}

/// Cap on tracked keys, so an attacker cycling usernames/IPs cannot grow the
/// table without bound. When full, expired entries are dropped first.
const MAX_TRACKED_KEYS: usize = 10_000;

impl Throttle {
    pub fn new(policy: ThrottlePolicy) -> Self {
        Self { policy, buckets: Mutex::new(HashMap::new()) }
    }

    /// Returns how long `key` must wait, or `None` if it may attempt now.
    pub fn retry_after(&self, key: &str, now: Instant) -> Option<Duration> {
        let buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        buckets
            .get(key)
            .and_then(|b| b.locked_until)
            .and_then(|until| until.checked_duration_since(now))
            .filter(|d| !d.is_zero())
    }

    /// Records a failed attempt for `key`.
    pub fn record_failure(&self, key: &str, now: Instant) {
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if buckets.len() >= MAX_TRACKED_KEYS && !buckets.contains_key(key) {
            buckets.retain(|_, b| Self::still_relevant(b, now, self.policy.window));
            if buckets.len() >= MAX_TRACKED_KEYS {
                // Still full of live entries: refuse to track more rather than
                // evict a locked-out key (which would unlock it).
                return;
            }
        }
        let b = buckets.entry(key.to_string()).or_default();
        let window_expired =
            b.window_start.is_none_or(|s| now.duration_since(s) > self.policy.window);
        if window_expired {
            b.failures = 0;
            b.window_start = Some(now);
        }
        b.failures += 1;
        if b.failures >= self.policy.max_failures {
            let factor = 1u32.checked_shl(b.lockouts).unwrap_or(u32::MAX);
            let lockout = self
                .policy
                .base_lockout
                .checked_mul(factor)
                .unwrap_or(self.policy.max_lockout)
                .min(self.policy.max_lockout);
            b.locked_until = Some(now + lockout);
            b.lockouts = b.lockouts.saturating_add(1);
            b.failures = 0;
            b.window_start = None;
        }
    }

    /// Clears the failure count for `key` after a successful login. The
    /// escalation level (`lockouts`) is deliberately kept so an attacker who
    /// happens to guess once cannot reset the backoff for their next burst.
    pub fn record_success(&self, key: &str) {
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(b) = buckets.get_mut(key) {
            b.failures = 0;
            b.window_start = None;
        }
    }

    fn still_relevant(b: &Bucket, now: Instant, window: Duration) -> bool {
        b.locked_until.is_some_and(|u| u > now)
            || b.window_start.is_some_and(|s| now.duration_since(s) <= window)
    }
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

/// A random, unguessable session token as sent to the client.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionToken(String);

impl SessionToken {
    /// 256 bits from the OS CSPRNG, hex encoded.
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut bytes);
        Self(hex(&bytes))
    }

    /// Wraps a client-supplied string. Does not validate it against any
    /// session -- that is [`SessionStore::resolve`]'s job.
    pub fn from_client(value: &str) -> Self {
        Self(value.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// What the server stores: SHA-256 of the token, hex encoded.
    fn digest(&self) -> String {
        hex(&Sha256::digest(self.0.as_bytes()))
    }
}

// A token is a credential; keep it out of `{:?}` output (and so out of any log
// line that formats a struct containing one).
impl std::fmt::Debug for SessionToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionToken(<redacted>)")
    }
}

#[derive(Debug, Clone)]
struct SessionRecord {
    username: String,
    created: Instant,
    last_seen: Instant,
}

/// Session lifetime policy: a session ends `ttl` after login no matter what,
/// and `idle` after its last use.
#[derive(Debug, Clone, Copy)]
pub struct SessionPolicy {
    pub ttl: Duration,
    pub idle: Duration,
}

impl Default for SessionPolicy {
    fn default() -> Self {
        Self { ttl: Duration::from_secs(8 * 60 * 60), idle: Duration::from_secs(30 * 60) }
    }
}

/// Server-side session table keyed by the *digest* of each token.
#[derive(Debug)]
pub struct SessionStore {
    policy: SessionPolicy,
    sessions: Mutex<HashMap<String, SessionRecord>>,
}

impl SessionStore {
    pub fn new(policy: SessionPolicy) -> Self {
        Self { policy, sessions: Mutex::new(HashMap::new()) }
    }

    pub fn policy(&self) -> SessionPolicy {
        self.policy
    }

    /// Creates a session for `username` and returns the token to give the
    /// client. The token itself is not retained.
    pub fn create(&self, username: &str, now: Instant) -> SessionToken {
        let token = SessionToken::generate();
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        Self::sweep(&mut sessions, &self.policy, now);
        sessions.insert(
            token.digest(),
            SessionRecord { username: username.to_string(), created: now, last_seen: now },
        );
        token
    }

    /// Returns the username a token belongs to, refreshing its idle clock, or
    /// `None` if it is unknown, expired or idle too long. An expired session is
    /// deleted on the spot.
    pub fn resolve(&self, token: &SessionToken, now: Instant) -> Option<String> {
        let key = token.digest();
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let live = sessions.get(&key).is_some_and(|r| Self::is_live(r, &self.policy, now));
        if !live {
            sessions.remove(&key);
            return None;
        }
        let rec = sessions.get_mut(&key)?;
        rec.last_seen = now;
        Some(rec.username.clone())
    }

    /// Ends one session. Returns whether it existed.
    pub fn revoke(&self, token: &SessionToken) -> bool {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner()).remove(&token.digest()).is_some()
    }

    /// Ends every session belonging to `username` (e.g. on password change).
    pub fn revoke_user(&self, username: &str) -> usize {
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let before = sessions.len();
        sessions.retain(|_, r| r.username != username);
        before - sessions.len()
    }

    pub fn len(&self) -> usize {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn is_live(r: &SessionRecord, policy: &SessionPolicy, now: Instant) -> bool {
        now.duration_since(r.created) < policy.ttl && now.duration_since(r.last_seen) < policy.idle
    }

    fn sweep(sessions: &mut HashMap<String, SessionRecord>, policy: &SessionPolicy, now: Instant) {
        sessions.retain(|_, r| Self::is_live(r, policy, now));
    }
}

// ---------------------------------------------------------------------------
// Cookies
// ---------------------------------------------------------------------------

/// Builds the `Set-Cookie` value that establishes a session.
///
/// `secure` should be true whenever the client reached us over TLS (directly or
/// via a trusted proxy). It is a parameter, not hard-wired, because a browser
/// silently discards a `Secure` cookie set over plain `http://`, which would
/// make local loopback development impossible to log in to.
pub fn session_cookie(token: &SessionToken, max_age: Duration, secure: bool) -> String {
    let mut c = format!(
        "{SESSION_COOKIE}={}; Path=/; Max-Age={}; HttpOnly; SameSite=Strict",
        token.as_str(),
        max_age.as_secs()
    );
    if secure {
        c.push_str("; Secure");
    }
    c
}

/// `Set-Cookie` value that makes the browser drop the session cookie.
pub fn clear_cookie(secure: bool) -> String {
    let mut c = format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict");
    if secure {
        c.push_str("; Secure");
    }
    c
}

/// Extracts the session token from a `Cookie` request header, if present.
pub fn token_from_cookie_header(header: &str) -> Option<SessionToken> {
    header
        .split(';')
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == SESSION_COOKIE)
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
        .map(SessionToken::from_client)
}

// ---------------------------------------------------------------------------
// Audit
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Request-level decisions
// ---------------------------------------------------------------------------

/// Everything the HTTP layer needs to decide a login or a WebSocket admission,
/// bundled so the decisions can be unit-tested without any socket.
pub struct AuthState {
    pub users: UserTable,
    pub sessions: SessionStore,
    pub user_throttle: Throttle,
    pub ip_throttle: Throttle,
    pub audit: AuditLog,
}

/// Outcome of `POST /auth/login`.
#[derive(Debug)]
pub enum LoginOutcome {
    /// Credentials accepted; send this cookie and a 200.
    Success { token: SessionToken, username: String },
    /// Wrong username or password. Deliberately one variant for both so the
    /// response cannot reveal which was wrong.
    InvalidCredentials,
    /// Too many recent failures; tell the client how long to wait.
    Throttled { retry_after: Duration },
    /// The request body was unusable (missing/oversized fields).
    BadRequest(&'static str),
}

impl AuthState {
    pub fn new(
        users: UserTable,
        session_policy: SessionPolicy,
        throttle_policy: ThrottlePolicy,
        audit: AuditLog,
    ) -> Self {
        Self {
            users,
            sessions: SessionStore::new(session_policy),
            user_throttle: Throttle::new(throttle_policy),
            ip_throttle: Throttle::new(throttle_policy),
            audit,
        }
    }

    /// True when a user table is configured, i.e. cookie login is in force.
    pub fn enabled(&self) -> bool {
        !self.users.is_empty()
    }

    /// Attempts a login. Checks the throttles *before* doing any argon2 work,
    /// so a locked-out attacker also cannot use the endpoint to burn CPU.
    pub fn login(
        &self,
        username: &str,
        password: &str,
        client_ip: IpAddr,
        now: Instant,
    ) -> LoginOutcome {
        if username.is_empty() || username.len() > MAX_USERNAME_BYTES {
            return LoginOutcome::BadRequest("username missing or too long");
        }
        if password.is_empty() || password.len() > MAX_PASSWORD_BYTES {
            return LoginOutcome::BadRequest("password missing or too long");
        }

        let ip_key = client_ip.to_string();
        let wait = [
            self.ip_throttle.retry_after(&ip_key, now),
            self.user_throttle.retry_after(username, now),
        ]
        .into_iter()
        .flatten()
        .max();
        if let Some(retry_after) = wait {
            self.audit.record(AuditEvent::LoginThrottled, Some(username), client_ip, "");
            return LoginOutcome::Throttled { retry_after };
        }

        if self.users.verify(username, password) {
            self.user_throttle.record_success(username);
            self.ip_throttle.record_success(&ip_key);
            let token = self.sessions.create(username, now);
            self.audit.record(AuditEvent::LoginSuccess, Some(username), client_ip, "");
            LoginOutcome::Success { token, username: username.to_string() }
        } else {
            self.user_throttle.record_failure(username, now);
            self.ip_throttle.record_failure(&ip_key, now);
            self.audit.record(AuditEvent::LoginFailure, Some(username), client_ip, "");
            LoginOutcome::InvalidCredentials
        }
    }

    /// Ends the session identified by a `Cookie` header, if any. Returns the
    /// user it belonged to so the caller can audit it.
    pub fn logout(&self, cookie_header: Option<&str>, now: Instant) -> Option<String> {
        let token = cookie_header.and_then(token_from_cookie_header)?;
        let user = self.sessions.resolve(&token, now);
        self.sessions.revoke(&token);
        user
    }

    /// The user a `Cookie` header authenticates as, if any.
    pub fn user_for_cookie(&self, cookie_header: Option<&str>, now: Instant) -> Option<String> {
        cookie_header
            .and_then(token_from_cookie_header)
            .and_then(|t| self.sessions.resolve(&t, now))
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }
    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    // ---- passwords ------------------------------------------------------

    #[test]
    fn hash_is_argon2id_phc_and_verifies() {
        let h = hash_password("correct horse").unwrap();
        assert!(h.starts_with("$argon2id$"), "got {h}");
        assert!(is_valid_password_hash(&h));
        let table = UserTable::new([("alice".to_string(), h)]).unwrap();
        assert!(table.verify("alice", "correct horse"));
        assert!(!table.verify("alice", "correct horsf"));
    }

    #[test]
    fn two_hashes_of_the_same_password_differ_by_salt() {
        assert_ne!(hash_password("same").unwrap(), hash_password("same").unwrap());
    }

    #[test]
    fn empty_and_oversized_passwords_are_refused_when_hashing() {
        assert!(hash_password("").is_err());
        assert!(hash_password(&"x".repeat(MAX_PASSWORD_BYTES + 1)).is_err());
    }

    #[test]
    fn unknown_user_never_authenticates_even_with_the_decoys_own_password() {
        let table = UserTable::new([("alice".to_string(), hash_password("pw").unwrap())]).unwrap();
        assert!(!table.verify("mallory", "pw"));
        assert!(!table.verify("mallory", ""));
    }

    #[test]
    fn oversized_password_is_rejected_without_error() {
        let table = UserTable::new([("a".to_string(), hash_password("pw").unwrap())]).unwrap();
        assert!(!table.verify("a", &"x".repeat(MAX_PASSWORD_BYTES + 1)));
    }

    #[test]
    fn empty_password_does_not_authenticate_a_real_user() {
        let table = UserTable::new([("a".to_string(), hash_password("pw").unwrap())]).unwrap();
        assert!(!table.verify("a", ""));
    }

    #[test]
    fn user_table_rejects_malformed_hash_and_names_the_user() {
        let err =
            UserTable::new([("bob".to_string(), "plaintext-password".to_string())]).unwrap_err();
        assert_eq!(err, UserTableError::BadHash("bob".into()));
        assert!(err.to_string().contains("drift auth hash-password"));
    }

    #[test]
    fn user_table_rejects_a_plaintext_looking_value_that_starts_like_a_hash() {
        assert!(!is_valid_password_hash("$argon2id$not-really"));
        assert!(!is_valid_password_hash(""));
        assert!(!is_valid_password_hash("$2b$12$bcrypthashnotsupported"));
    }

    #[test]
    fn user_table_rejects_empty_or_overlong_usernames() {
        let h = hash_password("pw").unwrap();
        assert!(matches!(
            UserTable::new([(String::new(), h.clone())]),
            Err(UserTableError::BadUsername(_))
        ));
        assert!(matches!(
            UserTable::new([("u".repeat(MAX_USERNAME_BYTES + 1), h)]),
            Err(UserTableError::BadUsername(_))
        ));
    }

    #[test]
    fn unknown_user_takes_comparable_time_to_a_wrong_password() {
        // Not a precise timing test (those are flaky); it asserts the unknown
        // user path really performs the expensive argon2 work, i.e. is within
        // the same order of magnitude as a genuine verification.
        let table = UserTable::new([("alice".to_string(), hash_password("pw").unwrap())]).unwrap();
        let time = |user: &str| {
            let s = Instant::now();
            let _ = table.verify(user, "wrong");
            s.elapsed()
        };
        let known = time("alice");
        let unknown = time("nobody");
        assert!(
            unknown * 4 > known,
            "unknown-user path ({unknown:?}) is suspiciously cheaper than known ({known:?})"
        );
    }

    // ---- throttle -------------------------------------------------------

    fn policy() -> ThrottlePolicy {
        ThrottlePolicy {
            max_failures: 3,
            window: Duration::from_secs(60),
            base_lockout: Duration::from_secs(10),
            max_lockout: Duration::from_secs(80),
        }
    }

    #[test]
    fn throttle_allows_until_the_limit_then_locks() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..2 {
            th.record_failure("alice", now);
            assert!(th.retry_after("alice", now).is_none());
        }
        th.record_failure("alice", now);
        let wait = th.retry_after("alice", now).expect("must be locked after 3 failures");
        assert_eq!(wait, Duration::from_secs(10));
    }

    #[test]
    fn throttle_lockout_expires() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..3 {
            th.record_failure("alice", now);
        }
        assert!(th.retry_after("alice", now + Duration::from_secs(5)).is_some());
        assert!(th.retry_after("alice", now + Duration::from_secs(11)).is_none());
    }

    #[test]
    fn repeated_lockouts_escalate_and_are_capped() {
        let th = Throttle::new(policy());
        let mut now = t0();
        let mut waits = Vec::new();
        for _ in 0..6 {
            for _ in 0..3 {
                th.record_failure("alice", now);
            }
            let w = th.retry_after("alice", now).unwrap();
            waits.push(w.as_secs());
            now += w + Duration::from_secs(1);
        }
        assert_eq!(waits, vec![10, 20, 40, 80, 80, 80], "doubles, then caps at max_lockout");
    }

    #[test]
    fn throttle_keys_are_independent() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..3 {
            th.record_failure("alice", now);
        }
        assert!(th.retry_after("alice", now).is_some());
        assert!(th.retry_after("bob", now).is_none());
    }

    #[test]
    fn failures_outside_the_window_do_not_accumulate() {
        let th = Throttle::new(policy());
        let now = t0();
        th.record_failure("alice", now);
        th.record_failure("alice", now);
        // Third failure arrives after the window: counted as the first of a new one.
        th.record_failure("alice", now + Duration::from_secs(61));
        assert!(th.retry_after("alice", now + Duration::from_secs(61)).is_none());
    }

    #[test]
    fn success_resets_failures_but_not_escalation() {
        let th = Throttle::new(policy());
        let mut now = t0();
        for _ in 0..3 {
            th.record_failure("alice", now);
        }
        now += Duration::from_secs(11);
        th.record_success("alice");
        // Two failures after a success are not enough to lock...
        th.record_failure("alice", now);
        th.record_failure("alice", now);
        assert!(th.retry_after("alice", now).is_none());
        // ...but the third locks for the *escalated* 20s, not the base 10s.
        th.record_failure("alice", now);
        assert_eq!(th.retry_after("alice", now), Some(Duration::from_secs(20)));
    }

    #[test]
    fn throttle_table_is_bounded_and_does_not_evict_locked_keys() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..3 {
            th.record_failure("victim", now);
        }
        for i in 0..(MAX_TRACKED_KEYS + 500) {
            th.record_failure(&format!("spray-{i}"), now);
        }
        assert!(
            th.retry_after("victim", now).is_some(),
            "flooding the table must not unlock an already locked key"
        );
        assert!(th.buckets.lock().unwrap().len() <= MAX_TRACKED_KEYS);
    }

    // ---- sessions -------------------------------------------------------

    fn sp() -> SessionPolicy {
        SessionPolicy { ttl: Duration::from_secs(100), idle: Duration::from_secs(30) }
    }

    #[test]
    fn token_is_64_hex_chars_and_unique() {
        let a = SessionToken::generate();
        let b = SessionToken::generate();
        assert_eq!(a.as_str().len(), 64);
        assert!(a.as_str().bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn token_debug_output_is_redacted() {
        let t = SessionToken::generate();
        let shown = format!("{t:?}");
        assert!(!shown.contains(t.as_str()), "token leaked via Debug: {shown}");
    }

    #[test]
    fn store_keeps_only_the_digest_not_the_token() {
        let store = SessionStore::new(sp());
        let tok = store.create("alice", t0());
        let guard = store.sessions.lock().unwrap();
        assert!(!guard.contains_key(tok.as_str()), "raw token must not be a key");
        assert!(guard.keys().all(|k| k != tok.as_str()));
        assert!(guard.contains_key(&tok.digest()));
    }

    #[test]
    fn resolve_returns_user_and_unknown_token_is_none() {
        let store = SessionStore::new(sp());
        let now = t0();
        let tok = store.create("alice", now);
        assert_eq!(store.resolve(&tok, now), Some("alice".to_string()));
        assert_eq!(store.resolve(&SessionToken::from_client("deadbeef"), now), None);
    }

    #[test]
    fn session_expires_after_idle_but_activity_extends_it() {
        let store = SessionStore::new(sp());
        let now = t0();
        let tok = store.create("alice", now);
        assert!(store.resolve(&tok, now + Duration::from_secs(20)).is_some());
        // 20s + 20s of silence from the last use: still within idle=30s.
        assert!(store.resolve(&tok, now + Duration::from_secs(40)).is_some());
        // 31s of silence: idle expired, and the entry is gone for good.
        assert!(store.resolve(&tok, now + Duration::from_secs(72)).is_none());
        assert!(store.resolve(&tok, now + Duration::from_secs(73)).is_none());
        assert_eq!(store.len(), 0);
    }

    #[test]
    fn session_has_an_absolute_lifetime_regardless_of_activity() {
        let store = SessionStore::new(sp());
        let now = t0();
        let tok = store.create("alice", now);
        let mut t = now;
        // Keep it alive with activity every 20s...
        for _ in 0..4 {
            t += Duration::from_secs(20);
            assert!(store.resolve(&tok, t).is_some());
        }
        // ...it still dies at ttl=100s.
        assert!(store.resolve(&tok, now + Duration::from_secs(101)).is_none());
    }

    #[test]
    fn revoke_ends_a_session() {
        let store = SessionStore::new(sp());
        let now = t0();
        let tok = store.create("alice", now);
        assert!(store.revoke(&tok));
        assert!(store.resolve(&tok, now).is_none());
        assert!(!store.revoke(&tok), "second revoke finds nothing");
    }

    #[test]
    fn revoke_user_ends_all_of_that_users_sessions_only() {
        let store = SessionStore::new(sp());
        let now = t0();
        let a1 = store.create("alice", now);
        let a2 = store.create("alice", now);
        let b = store.create("bob", now);
        assert_eq!(store.revoke_user("alice"), 2);
        assert!(store.resolve(&a1, now).is_none() && store.resolve(&a2, now).is_none());
        assert!(store.resolve(&b, now).is_some());
    }

    #[test]
    fn creating_a_session_sweeps_dead_ones() {
        let store = SessionStore::new(sp());
        let now = t0();
        for _ in 0..5 {
            store.create("old", now);
        }
        store.create("new", now + Duration::from_secs(200));
        assert_eq!(store.len(), 1, "expired sessions must not accumulate");
    }

    // ---- cookies --------------------------------------------------------

    #[test]
    fn cookie_has_httponly_samesite_strict_and_path() {
        let tok = SessionToken::generate();
        let c = session_cookie(&tok, Duration::from_secs(3600), false);
        for attr in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=3600"] {
            assert!(c.contains(attr), "missing {attr} in {c}");
        }
        assert!(c.starts_with(&format!("drift_session={}", tok.as_str())));
    }

    #[test]
    fn secure_attribute_follows_the_secure_flag() {
        let tok = SessionToken::generate();
        assert!(session_cookie(&tok, Duration::from_secs(1), true).contains("; Secure"));
        assert!(!session_cookie(&tok, Duration::from_secs(1), false).contains("Secure"));
        assert!(clear_cookie(true).contains("; Secure"));
        assert!(clear_cookie(true).contains("Max-Age=0"));
    }

    #[test]
    fn token_is_found_among_other_cookies() {
        let t = token_from_cookie_header("a=1; drift_session=abc123; b=2").unwrap();
        assert_eq!(t.as_str(), "abc123");
        assert!(token_from_cookie_header("a=1; b=2").is_none());
        assert!(token_from_cookie_header("drift_session=").is_none());
        assert!(token_from_cookie_header("").is_none());
    }

    #[test]
    fn cookie_name_must_match_exactly() {
        assert!(token_from_cookie_header("xdrift_session=abc").is_none());
        assert!(token_from_cookie_header("drift_session2=abc").is_none());
    }

    // ---- audit ----------------------------------------------------------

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

    // ---- AuthState ------------------------------------------------------

    fn state() -> AuthState {
        let users =
            UserTable::new([("alice".to_string(), hash_password("pw-alice").unwrap())]).unwrap();
        AuthState::new(users, sp(), policy(), AuditLog::disabled())
    }

    #[test]
    fn login_success_returns_a_working_session() {
        let st = state();
        let now = t0();
        let LoginOutcome::Success { token, username } =
            st.login("alice", "pw-alice", ip("10.0.0.1"), now)
        else {
            panic!("expected success");
        };
        assert_eq!(username, "alice");
        let cookie = format!("drift_session={}", token.as_str());
        assert_eq!(st.user_for_cookie(Some(&cookie), now), Some("alice".to_string()));
    }

    #[test]
    fn wrong_password_and_unknown_user_are_indistinguishable() {
        let st = state();
        let now = t0();
        let a = st.login("alice", "nope", ip("10.0.0.1"), now);
        let b = st.login("ghost", "nope", ip("10.0.0.2"), now);
        assert!(matches!(a, LoginOutcome::InvalidCredentials));
        assert!(matches!(b, LoginOutcome::InvalidCredentials));
    }

    #[test]
    fn empty_or_oversized_fields_are_bad_requests_and_cost_no_argon2() {
        let st = state();
        let now = t0();
        assert!(matches!(st.login("", "x", ip("1.1.1.1"), now), LoginOutcome::BadRequest(_)));
        assert!(matches!(st.login("alice", "", ip("1.1.1.1"), now), LoginOutcome::BadRequest(_)));
        assert!(matches!(
            st.login(&"u".repeat(MAX_USERNAME_BYTES + 1), "x", ip("1.1.1.1"), now),
            LoginOutcome::BadRequest(_)
        ));
        assert!(matches!(
            st.login("alice", &"p".repeat(MAX_PASSWORD_BYTES + 1), ip("1.1.1.1"), now),
            LoginOutcome::BadRequest(_)
        ));
        // Bad requests must not count as failures against anyone.
        assert!(st.user_throttle.retry_after("alice", now).is_none());
        assert!(st.ip_throttle.retry_after("1.1.1.1", now).is_none());
    }

    #[test]
    fn repeated_failures_lock_the_account_even_for_the_right_password() {
        let st = state();
        let now = t0();
        // Each attempt comes from a different address, so only the per-user
        // throttle can be what stops the third and later ones.
        for i in 0..3 {
            let _ = st.login("alice", "bad", ip(&format!("10.0.0.{i}")), now);
        }
        let out = st.login("alice", "pw-alice", ip("10.0.0.99"), now);
        assert!(matches!(out, LoginOutcome::Throttled { .. }), "got {out:?}");
    }

    #[test]
    fn spraying_many_usernames_from_one_address_locks_that_address() {
        let st = state();
        let now = t0();
        // Distinct usernames, same IP: only the per-IP throttle can trip.
        for i in 0..3 {
            let _ = st.login(&format!("user{i}"), "bad", ip("203.0.113.5"), now);
        }
        // Even a valid user from that address is refused now.
        let out = st.login("alice", "pw-alice", ip("203.0.113.5"), now);
        assert!(matches!(out, LoginOutcome::Throttled { .. }), "got {out:?}");
        // A different address is unaffected.
        assert!(matches!(
            st.login("alice", "pw-alice", ip("203.0.113.6"), now),
            LoginOutcome::Success { .. }
        ));
    }

    #[test]
    fn throttled_login_does_no_password_check_and_reports_the_longer_wait() {
        let st = state();
        let now = t0();
        for i in 0..3 {
            let _ = st.login("alice", "bad", ip(&format!("10.0.1.{i}")), now);
        }
        let LoginOutcome::Throttled { retry_after } =
            st.login("alice", "pw-alice", ip("10.0.9.9"), now)
        else {
            panic!("expected throttled");
        };
        assert_eq!(retry_after, Duration::from_secs(10));
    }

    #[test]
    fn successful_login_does_not_clear_another_users_lockout() {
        let st = state();
        let now = t0();
        for i in 0..3 {
            let _ = st.login("bob", "bad", ip(&format!("10.0.2.{i}")), now);
        }
        assert!(matches!(
            st.login("alice", "pw-alice", ip("10.0.2.50"), now),
            LoginOutcome::Success { .. }
        ));
        assert!(st.user_throttle.retry_after("bob", now).is_some());
    }

    #[test]
    fn logout_revokes_the_session_and_reports_the_user() {
        let st = state();
        let now = t0();
        let LoginOutcome::Success { token, .. } = st.login("alice", "pw-alice", ip("1.1.1.1"), now)
        else {
            panic!()
        };
        let cookie = format!("drift_session={}", token.as_str());
        assert_eq!(st.logout(Some(&cookie), now), Some("alice".to_string()));
        assert_eq!(st.user_for_cookie(Some(&cookie), now), None, "session must be gone");
        assert_eq!(st.logout(Some(&cookie), now), None, "second logout is a no-op");
        assert_eq!(st.logout(None, now), None);
    }

    #[test]
    fn user_for_cookie_rejects_garbage_and_missing_headers() {
        let st = state();
        let now = t0();
        assert_eq!(st.user_for_cookie(None, now), None);
        assert_eq!(st.user_for_cookie(Some("drift_session=notatoken"), now), None);
        assert_eq!(st.user_for_cookie(Some("other=1"), now), None);
    }

    #[test]
    fn auth_is_enabled_only_when_users_exist() {
        assert!(state().enabled());
        let empty = AuthState::new(UserTable::default(), sp(), policy(), AuditLog::disabled());
        assert!(!empty.enabled());
    }

    #[test]
    fn disabled_audit_log_writes_nothing_and_does_not_panic() {
        AuditLog::disabled().record(AuditEvent::LoginSuccess, None, ip("::1"), "x");
    }

    #[test]
    fn audit_log_to_an_unwritable_path_does_not_panic() {
        // A path whose parent is a file: create_dir_all fails.
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        AuditLog::to_file(blocker.join("audit.log")).record(
            AuditEvent::LoginFailure,
            Some("a"),
            ip("::1"),
            "x",
        );
    }
}
