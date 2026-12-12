//! Login, logout and session lookup: the decisions, with no sockets involved.

use crate::audit::{AuditEvent, AuditLog};
use crate::cookie::token_from_cookie_header;
use crate::password::{MAX_PASSWORD_BYTES, MAX_USERNAME_BYTES, UserTable, VerifyPool};
use crate::session::{LiveInfo, SessionPolicy, SessionStore, SessionToken};
use crate::throttle::{GlobalLimiter, Refused, Throttle, ThrottlePolicy};
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Resource limits around the login path, separate from the per-key lockout
/// policy.
#[derive(Debug, Clone, Copy)]
pub struct LoginLimits {
    /// Password checks allowed to run at once.
    pub max_concurrent_hashes: usize,
    /// Further checks allowed to wait; beyond this a login is refused.
    pub max_queued_hashes: usize,
    /// Failed logins tolerated across everyone per `global_window`
    /// (`0` disables the cap).
    pub global_failures: u32,
    pub global_window: Duration,
}

impl Default for LoginLimits {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            max_concurrent_hashes: cores.clamp(1, 4),
            max_queued_hashes: 32,
            global_failures: 100,
            global_window: Duration::from_secs(60),
        }
    }
}

/// Outcome of a login attempt.
#[derive(Debug)]
pub enum LoginOutcome {
    /// Credentials accepted; send this cookie and a 200.
    Success { token: SessionToken, username: String },
    /// Wrong username or password. Deliberately one variant for both so the
    /// response cannot reveal which was wrong.
    InvalidCredentials,
    /// Too many recent failures; tell the client how long to wait.
    Throttled { retry_after: Duration },
    /// The server is already doing as many password checks as it allows.
    Busy,
    /// The request body was unusable (missing/oversized fields).
    BadRequest(&'static str),
}

/// Everything needed to decide a login or admit a WebSocket.
pub struct AuthState {
    pub users: UserTable,
    pub sessions: SessionStore,
    pub user_throttle: Throttle,
    pub ip_throttle: Throttle,
    pub global: GlobalLimiter,
    pub audit: AuditLog,
    pool: VerifyPool,
    pub oauth: crate::oauth::OAuthBroker,
}

// Hand-written so that formatting a struct that holds an `AuthState` can never
// print the user table or any session material.
impl std::fmt::Debug for AuthState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthState")
            .field("users", &self.users.len())
            .field("sessions", &self.sessions.len())
            .finish_non_exhaustive()
    }
}

impl AuthState {
    pub fn new(
        users: UserTable,
        session_policy: SessionPolicy,
        throttle_policy: ThrottlePolicy,
        audit: AuditLog,
    ) -> Arc<Self> {
        Self::with_limits(users, session_policy, throttle_policy, audit, LoginLimits::default())
    }

    pub fn with_limits(
        users: UserTable,
        session_policy: SessionPolicy,
        throttle_policy: ThrottlePolicy,
        audit: AuditLog,
        limits: LoginLimits,
    ) -> Arc<Self> {
        Self::with_oauth(
            users,
            session_policy,
            throttle_policy,
            audit,
            limits,
            crate::oauth::OAuthBroker::default(),
        )
    }

    pub fn with_oauth(
        users: UserTable,
        session_policy: SessionPolicy,
        throttle_policy: ThrottlePolicy,
        audit: AuditLog,
        limits: LoginLimits,
        oauth: crate::oauth::OAuthBroker,
    ) -> Arc<Self> {
        Arc::new(Self {
            users,
            sessions: SessionStore::new(session_policy),
            user_throttle: Throttle::new(throttle_policy),
            ip_throttle: Throttle::new(throttle_policy),
            global: GlobalLimiter::new(limits.global_failures, limits.global_window),
            audit,
            pool: VerifyPool::new(limits.max_concurrent_hashes, limits.max_queued_hashes),
            oauth,
        })
    }

    /// Issues a session without a password check. Used after a provider has
    /// already proved the subject. The detail is an audit label such as
    /// `oauth:google`, never a token.
    pub fn establish(
        &self,
        username: &str,
        now: Instant,
        detail: &str,
        client_ip: IpAddr,
    ) -> crate::session::SessionToken {
        let token = self.sessions.create(username, now);
        self.audit.record(
            crate::audit::AuditEvent::LoginSuccess,
            Some(username),
            client_ip,
            detail,
        );
        token
    }

    /// True when a user table is configured, i.e. cookie login is in force.
    pub fn enabled(&self) -> bool {
        !self.users.is_empty()
    }

    /// Attempts a login.
    ///
    /// The whole attempt -- reserve, check, settle -- runs in a task of its
    /// own. If the caller goes away mid-check (the browser closed the
    /// connection right after sending a guess) the check still finishes and
    /// its failure is still counted; otherwise "send a guess, hang up"
    /// would be a free, uncounted guess.
    pub async fn login(
        self: &Arc<Self>,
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
        let this = Arc::clone(self);
        let (username, password) = (username.to_string(), password.to_string());
        tokio::spawn(async move { this.login_inner(&username, &password, client_ip, now).await })
            .await
            .unwrap_or(LoginOutcome::Busy)
    }

    async fn login_inner(
        &self,
        username: &str,
        password: &str,
        client_ip: IpAddr,
        now: Instant,
    ) -> LoginOutcome {
        let ip_key = client_ip.to_string();

        if let Some(retry_after) = self.global.retry_after(now) {
            self.audit.record(AuditEvent::LoginThrottled, Some(username), client_ip, "global");
            return LoginOutcome::Throttled { retry_after };
        }
        if let Err(Refused { retry_after }) = self.reserve(username, &ip_key, now) {
            self.audit.record(AuditEvent::LoginThrottled, Some(username), client_ip, "");
            return LoginOutcome::Throttled { retry_after };
        }

        let verdict = self.pool.verify(&self.users, username, password).await;
        let ok = match verdict {
            Ok(ok) => ok,
            Err(_) => {
                // Never reached a verdict, so it is neither a failure nor a
                // success: give the slots back and tell the caller to retry.
                self.user_throttle.release(username);
                self.ip_throttle.release(&ip_key);
                return LoginOutcome::Busy;
            }
        };
        self.user_throttle.settle(username, ok, now);
        self.ip_throttle.settle(&ip_key, ok, now);

        if ok {
            let token = self.sessions.create(username, now);
            self.audit.record(AuditEvent::LoginSuccess, Some(username), client_ip, "");
            LoginOutcome::Success { token, username: username.to_string() }
        } else {
            self.global.record_failure(now);
            self.audit.record(AuditEvent::LoginFailure, Some(username), client_ip, "");
            LoginOutcome::InvalidCredentials
        }
    }

    /// Reserves the per-address slot, then the per-user slot, undoing the
    /// first if the second is refused.
    fn reserve(&self, username: &str, ip_key: &str, now: Instant) -> Result<(), Refused> {
        self.ip_throttle.try_reserve(ip_key, now)?;
        if let Err(refused) = self.user_throttle.try_reserve(username, now) {
            self.ip_throttle.release(ip_key);
            return Err(refused);
        }
        Ok(())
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

    /// Like [`user_for_cookie`](Self::user_for_cookie) but returns the handle
    /// a connection needs to follow the session afterwards.
    pub fn live_for_cookie(&self, cookie_header: Option<&str>, now: Instant) -> Option<LiveInfo> {
        cookie_header
            .and_then(token_from_cookie_header)
            .and_then(|t| self.sessions.resolve_live(&t, now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::password::hash_password;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn sp() -> SessionPolicy {
        SessionPolicy { ttl: Duration::from_secs(100), idle: Duration::from_secs(30) }
    }

    fn policy() -> ThrottlePolicy {
        ThrottlePolicy {
            max_failures: 3,
            window: Duration::from_secs(60),
            base_lockout: Duration::from_secs(10),
            max_lockout: Duration::from_secs(80),
        }
    }

    fn limits() -> LoginLimits {
        LoginLimits { global_failures: 0, ..LoginLimits::default() }
    }

    fn state_with(limits: LoginLimits) -> Arc<AuthState> {
        let users = UserTable::new([
            ("alice".to_string(), hash_password("pw-alice").unwrap()),
            ("bob".to_string(), hash_password("pw-bob").unwrap()),
        ])
        .unwrap();
        AuthState::with_limits(users, sp(), policy(), AuditLog::disabled(), limits)
    }

    fn state() -> Arc<AuthState> {
        state_with(limits())
    }

    fn cookie_of(token: &SessionToken) -> String {
        format!("drift_session={}", token.as_str())
    }

    #[tokio::test]
    async fn login_success_returns_a_working_session() {
        let st = state();
        let now = Instant::now();
        let LoginOutcome::Success { token, username } =
            st.login("alice", "pw-alice", ip("10.0.0.1"), now).await
        else {
            panic!("expected success");
        };
        assert_eq!(username, "alice");
        assert_eq!(st.user_for_cookie(Some(&cookie_of(&token)), now), Some("alice".to_string()));
    }

    #[tokio::test]
    async fn wrong_password_and_unknown_user_are_indistinguishable() {
        let st = state();
        let now = Instant::now();
        let a = st.login("alice", "nope", ip("10.0.0.1"), now).await;
        let b = st.login("ghost", "nope", ip("10.0.0.2"), now).await;
        assert!(matches!(a, LoginOutcome::InvalidCredentials));
        assert!(matches!(b, LoginOutcome::InvalidCredentials));
    }

    #[tokio::test]
    async fn empty_or_oversized_fields_are_bad_requests_and_count_against_nobody() {
        let st = state();
        let now = Instant::now();
        let bad = |o: LoginOutcome| matches!(o, LoginOutcome::BadRequest(_));
        assert!(bad(st.login("", "x", ip("1.1.1.1"), now).await));
        assert!(bad(st.login("alice", "", ip("1.1.1.1"), now).await));
        assert!(bad(st.login(&"u".repeat(MAX_USERNAME_BYTES + 1), "x", ip("1.1.1.1"), now).await));
        assert!(bad(st
            .login("alice", &"p".repeat(MAX_PASSWORD_BYTES + 1), ip("1.1.1.1"), now)
            .await));
        assert_eq!(st.user_throttle.failures("alice"), 0);
        assert_eq!(st.ip_throttle.failures("1.1.1.1"), 0);
        assert_eq!(st.user_throttle.in_flight("alice"), 0);
    }

    #[tokio::test]
    async fn repeated_failures_lock_the_account_even_for_the_right_password() {
        let st = state();
        let now = Instant::now();
        // Different addresses each time, so only the per-user throttle can be
        // what stops the later attempts.
        for i in 0..3 {
            let _ = st.login("alice", "bad", ip(&format!("10.0.0.{i}")), now).await;
        }
        let out = st.login("alice", "pw-alice", ip("10.0.0.99"), now).await;
        assert!(matches!(out, LoginOutcome::Throttled { .. }), "got {out:?}");
    }

    #[tokio::test]
    async fn spraying_many_usernames_from_one_address_locks_that_address() {
        let st = state();
        let now = Instant::now();
        for i in 0..3 {
            let _ = st.login(&format!("user{i}"), "bad", ip("203.0.113.5"), now).await;
        }
        let out = st.login("alice", "pw-alice", ip("203.0.113.5"), now).await;
        assert!(matches!(out, LoginOutcome::Throttled { .. }), "got {out:?}");
        assert!(matches!(
            st.login("alice", "pw-alice", ip("203.0.113.6"), now).await,
            LoginOutcome::Success { .. }
        ));
    }

    #[tokio::test]
    async fn a_throttled_login_reports_the_longer_wait() {
        let st = state();
        let now = Instant::now();
        for i in 0..3 {
            let _ = st.login("alice", "bad", ip(&format!("10.0.1.{i}")), now).await;
        }
        let LoginOutcome::Throttled { retry_after } =
            st.login("alice", "pw-alice", ip("10.0.9.9"), now).await
        else {
            panic!("expected throttled");
        };
        assert_eq!(retry_after, Duration::from_secs(10));
    }

    #[tokio::test]
    async fn successful_login_does_not_clear_another_users_lockout() {
        let st = state();
        let now = Instant::now();
        for i in 0..3 {
            let _ = st.login("bob", "bad", ip(&format!("10.0.2.{i}")), now).await;
        }
        assert!(matches!(
            st.login("alice", "pw-alice", ip("10.0.2.50"), now).await,
            LoginOutcome::Success { .. }
        ));
        assert!(st.user_throttle.retry_after("bob", now).is_some());
    }

    #[tokio::test]
    async fn logout_revokes_the_session_and_reports_the_user() {
        let st = state();
        let now = Instant::now();
        let LoginOutcome::Success { token, .. } =
            st.login("alice", "pw-alice", ip("1.1.1.1"), now).await
        else {
            panic!()
        };
        let cookie = cookie_of(&token);
        assert_eq!(st.logout(Some(&cookie), now), Some("alice".to_string()));
        assert_eq!(st.user_for_cookie(Some(&cookie), now), None, "session must be gone");
        assert_eq!(st.logout(Some(&cookie), now), None, "second logout is a no-op");
        assert_eq!(st.logout(None, now), None);
    }

    #[tokio::test]
    async fn user_for_cookie_rejects_garbage_and_missing_headers() {
        let st = state();
        let now = Instant::now();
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

    // ---- the properties the fixes exist for ------------------------------

    #[tokio::test]
    async fn a_burst_of_simultaneous_guesses_cannot_exceed_the_failure_limit() {
        // Without reservations, all of these would pass the "not locked yet"
        // check before any of them had failed, and every one would be checked.
        let st = state_with(LoginLimits { max_concurrent_hashes: 4, ..limits() });
        let now = Instant::now();
        let mut set = tokio::task::JoinSet::new();
        for i in 0..12 {
            let st = Arc::clone(&st);
            set.spawn(async move {
                st.login("alice", &format!("guess-{i}"), ip(&format!("10.1.0.{i}")), now).await
            });
        }
        let mut checked = 0;
        while let Some(out) = set.join_next().await {
            if matches!(out.unwrap(), LoginOutcome::InvalidCredentials) {
                checked += 1;
            }
        }
        assert!(
            checked <= 3,
            "{checked} guesses reached the password check; the limit is 3 (max_failures)"
        );
        assert_eq!(st.user_throttle.in_flight("alice"), 0, "every reservation must be settled");
    }

    #[tokio::test]
    async fn a_guess_whose_caller_hangs_up_is_still_counted() {
        let st = state();
        let now = Instant::now();
        let call = {
            let st = Arc::clone(&st);
            tokio::spawn(async move { st.login("alice", "wrong", ip("10.2.0.1"), now).await })
        };
        // Hang up only once the guess is genuinely under way (its slot is
        // reserved); aborting a task that has not started proves nothing.
        tokio::time::timeout(Duration::from_secs(10), async {
            while st.user_throttle.in_flight("alice") == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the guess never started");
        call.abort();
        let _ = call.await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while st.user_throttle.failures("alice") == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the abandoned guess must still be settled as a failure");
        assert_eq!(st.user_throttle.in_flight("alice"), 0);
    }

    #[tokio::test]
    async fn a_login_refused_for_load_is_neither_a_failure_nor_a_leak() {
        let st =
            state_with(LoginLimits { max_concurrent_hashes: 1, max_queued_hashes: 0, ..limits() });
        let now = Instant::now();
        let first = {
            let st = Arc::clone(&st);
            tokio::spawn(async move { st.login("alice", "pw-alice", ip("10.3.0.1"), now).await })
        };
        let mut busy = 0;
        let mut ok = 0;
        let mut rest = Vec::new();
        for i in 2..8 {
            let st = Arc::clone(&st);
            rest.push(tokio::spawn(async move {
                st.login("bob", "pw-bob", ip(&format!("10.3.0.{i}")), now).await
            }));
        }
        for o in std::iter::once(first).chain(rest) {
            match o.await.unwrap() {
                LoginOutcome::Busy => busy += 1,
                LoginOutcome::Success { .. } => ok += 1,
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(ok >= 1);
        assert_eq!(st.user_throttle.failures("bob"), 0, "Busy must not count against a user");
        assert_eq!(st.user_throttle.in_flight("bob"), 0, "Busy must give its slot back");
        assert_eq!(st.user_throttle.in_flight("alice"), 0);
        let _ = busy;
    }

    #[tokio::test]
    async fn the_global_cap_stops_a_spray_that_never_repeats_a_key() {
        let st = state_with(LoginLimits {
            global_failures: 5,
            global_window: Duration::from_secs(60),
            ..limits()
        });
        let now = Instant::now();
        for i in 0..5 {
            let out =
                st.login(&format!("ghost{i}"), "x", ip(&format!("198.51.100.{i}")), now).await;
            assert!(matches!(out, LoginOutcome::InvalidCredentials));
        }
        // A sixth attacker with a brand-new username and address: no per-key
        // history exists, yet it is refused.
        let out = st.login("ghost-new", "x", ip("198.51.100.200"), now).await;
        assert!(matches!(out, LoginOutcome::Throttled { .. }), "got {out:?}");
        // ...and it is refused before any password work, even for a good login.
        let out = st.login("alice", "pw-alice", ip("192.0.2.1"), now).await;
        assert!(matches!(out, LoginOutcome::Throttled { .. }), "got {out:?}");
        // Sessions that already exist are untouched by the cap.
        let later = now + Duration::from_secs(61);
        assert!(matches!(
            st.login("alice", "pw-alice", ip("192.0.2.1"), later).await,
            LoginOutcome::Success { .. }
        ));
    }

    #[tokio::test]
    async fn flooding_with_throwaway_usernames_does_not_stop_a_real_user_being_throttled() {
        let st = state_with(limits());
        // A small user table so the flood actually saturates it.
        let st2 = {
            let users = UserTable::new([("alice".to_string(), hash_password("pw-alice").unwrap())])
                .unwrap();
            let s = Arc::new(AuthState {
                users,
                sessions: SessionStore::new(sp()),
                user_throttle: Throttle::with_capacity(policy(), 8),
                ip_throttle: Throttle::new(policy()),
                global: GlobalLimiter::new(0, Duration::from_secs(60)),
                audit: AuditLog::disabled(),
                pool: VerifyPool::new(2, 64),
                oauth: crate::oauth::OAuthBroker::default(),
            });
            drop(st);
            s
        };
        let now = Instant::now();
        for i in 0..30 {
            let _ = st2.login(&format!("junk{i}"), "x", ip(&format!("172.16.0.{i}")), now).await;
        }
        for i in 0..3 {
            let _ = st2.login("alice", "bad", ip(&format!("172.17.0.{i}")), now).await;
        }
        let out = st2.login("alice", "pw-alice", ip("172.18.0.1"), now).await;
        assert!(
            matches!(out, LoginOutcome::Throttled { .. }),
            "alice's failures were not tracked once the table filled: {out:?}"
        );
    }
}
