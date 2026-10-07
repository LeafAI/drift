//! Server-side sessions keyed by the digest of an unguessable token.

use crate::hex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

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
    /// Cancelled the moment this session stops being valid, for any reason.
    /// Open WebSocket connections wait on it so they end with the session
    /// instead of outliving the credential that admitted them.
    closed: CancellationToken,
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

/// A live session as seen by something holding it open.
#[derive(Debug, Clone)]
pub struct LiveInfo {
    pub username: String,
    /// The store's key for the session (a digest, never the token).
    pub key: String,
    pub closed: CancellationToken,
}

/// Result of [`SessionStore::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCheck {
    /// No such session any more (ended, expired, or revoked).
    Gone,
    /// Valid now; it will lapse at this instant unless used first.
    LiveUntil(Instant),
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

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, SessionRecord>> {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Creates a session for `username` and returns the token to give the
    /// client. The token itself is not retained.
    pub fn create(&self, username: &str, now: Instant) -> SessionToken {
        let token = SessionToken::generate();
        let mut sessions = self.lock();
        Self::sweep(&mut sessions, &self.policy, now);
        sessions.insert(
            token.digest(),
            SessionRecord {
                username: username.to_string(),
                created: now,
                last_seen: now,
                closed: CancellationToken::new(),
            },
        );
        token
    }

    /// Returns the username a token belongs to, refreshing its idle clock, or
    /// `None` if it is unknown, expired or idle too long. An expired session is
    /// deleted on the spot.
    pub fn resolve(&self, token: &SessionToken, now: Instant) -> Option<String> {
        self.resolve_live(token, now).map(|l| l.username)
    }

    /// Like [`resolve`](Self::resolve), but also hands back what a connection
    /// needs to follow the session's fate from then on.
    pub fn resolve_live(&self, token: &SessionToken, now: Instant) -> Option<LiveInfo> {
        let key = token.digest();
        let mut sessions = self.lock();
        if !Self::refresh(&mut sessions, &key, &self.policy, now) {
            return None;
        }
        let rec = sessions.get(&key)?;
        Some(LiveInfo { username: rec.username.clone(), key, closed: rec.closed.clone() })
    }

    /// Records user activity on session `key`, restarting its idle clock.
    /// A session that has already lapsed is *not* revived: it is removed and
    /// `false` is returned.
    pub fn touch(&self, key: &str, now: Instant) -> bool {
        Self::refresh(&mut self.lock(), key, &self.policy, now)
    }

    /// Inspects session `key` without counting as activity. A lapsed session
    /// is removed (and its close signal fired) as a side effect, which is how
    /// time-based expiry reaches connections that are open but silent.
    pub fn check(&self, key: &str, now: Instant) -> SessionCheck {
        let mut sessions = self.lock();
        let live = sessions.get(key).is_some_and(|r| Self::is_live(r, &self.policy, now));
        if !live {
            Self::remove(&mut sessions, key);
            return SessionCheck::Gone;
        }
        sessions.get(key).map_or(SessionCheck::Gone, |r| {
            SessionCheck::LiveUntil(Self::deadline(r, &self.policy))
        })
    }

    /// Ends one session. Returns whether it existed.
    pub fn revoke(&self, token: &SessionToken) -> bool {
        Self::remove(&mut self.lock(), &token.digest())
    }

    /// Ends every session belonging to `username` (e.g. on password change).
    pub fn revoke_user(&self, username: &str) -> usize {
        let mut sessions = self.lock();
        let doomed: Vec<String> = sessions
            .iter()
            .filter(|(_, r)| r.username == username)
            .map(|(k, _)| k.clone())
            .collect();
        for key in &doomed {
            Self::remove(&mut sessions, key);
        }
        doomed.len()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn is_live(r: &SessionRecord, policy: &SessionPolicy, now: Instant) -> bool {
        now.duration_since(r.created) < policy.ttl && now.duration_since(r.last_seen) < policy.idle
    }

    fn deadline(r: &SessionRecord, policy: &SessionPolicy) -> Instant {
        (r.created + policy.ttl).min(r.last_seen + policy.idle)
    }

    /// Removes `key` and fires its close signal. Every way a session can end
    /// goes through here, so none of them can forget to notify its holders.
    fn remove(sessions: &mut HashMap<String, SessionRecord>, key: &str) -> bool {
        match sessions.remove(key) {
            Some(rec) => {
                rec.closed.cancel();
                true
            }
            None => false,
        }
    }

    /// Bumps `last_seen` if `key` is live; otherwise removes it.
    fn refresh(
        sessions: &mut HashMap<String, SessionRecord>,
        key: &str,
        policy: &SessionPolicy,
        now: Instant,
    ) -> bool {
        if !sessions.get(key).is_some_and(|r| Self::is_live(r, policy, now)) {
            Self::remove(sessions, key);
            return false;
        }
        match sessions.get_mut(key) {
            Some(rec) => {
                rec.last_seen = now;
                true
            }
            None => false,
        }
    }

    fn sweep(sessions: &mut HashMap<String, SessionRecord>, policy: &SessionPolicy, now: Instant) {
        let dead: Vec<String> = sessions
            .iter()
            .filter(|(_, r)| !Self::is_live(r, policy, now))
            .map(|(k, _)| k.clone())
            .collect();
        for key in &dead {
            Self::remove(sessions, key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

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

    // ---- live close / activity -------------------------------------------

    #[test]
    fn every_way_a_session_can_end_fires_its_close_signal() {
        let now = t0();

        let store = SessionStore::new(sp());
        let tok = store.create("alice", now);
        let closed = store.resolve_live(&tok, now).unwrap().closed;
        assert!(!closed.is_cancelled());
        store.revoke(&tok);
        assert!(closed.is_cancelled(), "revoke");

        let tok = store.create("alice", now);
        let closed = store.resolve_live(&tok, now).unwrap().closed;
        store.revoke_user("alice");
        assert!(closed.is_cancelled(), "revoke_user");

        let tok = store.create("alice", now);
        let info = store.resolve_live(&tok, now).unwrap();
        assert_eq!(store.check(&info.key, now + Duration::from_secs(31)), SessionCheck::Gone);
        assert!(info.closed.is_cancelled(), "idle expiry seen by check");

        let tok = store.create("alice", now);
        let closed = store.resolve_live(&tok, now).unwrap().closed;
        assert!(store.resolve(&tok, now + Duration::from_secs(500)).is_none());
        assert!(closed.is_cancelled(), "expiry seen by resolve");

        let tok = store.create("alice", now);
        let closed = store.resolve_live(&tok, now).unwrap().closed;
        store.create("other", now + Duration::from_secs(500));
        assert!(closed.is_cancelled(), "sweep on create");
        drop(tok);
    }

    #[test]
    fn touch_restarts_the_idle_clock_but_never_revives_a_lapsed_session() {
        let store = SessionStore::new(sp());
        let now = t0();
        let tok = store.create("alice", now);
        let key = store.resolve_live(&tok, now).unwrap().key;
        assert!(store.touch(&key, now + Duration::from_secs(25)));
        assert!(store.touch(&key, now + Duration::from_secs(50)));
        assert!(!store.touch(&key, now + Duration::from_secs(90)), "idle 40s > 30s");
        assert!(!store.touch(&key, now + Duration::from_secs(91)), "and it stays dead");
    }

    #[test]
    fn check_reports_the_sooner_of_the_idle_and_absolute_deadlines() {
        let store = SessionStore::new(sp()); // ttl 100s, idle 30s
        let now = t0();
        let tok = store.create("alice", now);
        let key = store.resolve_live(&tok, now).unwrap().key;
        assert_eq!(
            store.check(&key, now + Duration::from_secs(5)),
            SessionCheck::LiveUntil(now + Duration::from_secs(30))
        );
        for step in 1..=3 {
            assert!(store.touch(&key, now + Duration::from_secs(step * 25)));
        }
        assert_eq!(
            store.check(&key, now + Duration::from_secs(76)),
            SessionCheck::LiveUntil(now + Duration::from_secs(100)),
            "the absolute lifetime caps a recently used session"
        );
    }

    #[test]
    fn check_does_not_count_as_activity() {
        let store = SessionStore::new(sp());
        let now = t0();
        let tok = store.create("alice", now);
        let key = store.resolve_live(&tok, now).unwrap().key;
        assert!(matches!(
            store.check(&key, now + Duration::from_secs(20)),
            SessionCheck::LiveUntil(_)
        ));
        assert_eq!(
            store.check(&key, now + Duration::from_secs(31)),
            SessionCheck::Gone,
            "polling must not keep an unused session alive"
        );
    }
}
