//! [`WebAuthGate`]: the [`ConnectionGate`] implementation over [`AuthState`].

use crate::audit::AuditEvent;
use crate::cookie::{clear_cookie, session_cookie};
use crate::session::SessionCheck;
use crate::state::{AuthState, LoginOutcome};
use async_trait::async_trait;
use drift_core::web_gate::{
    Admission, ClientInfo, ConnectionGate, GateRequest, GateResponse, LiveSession, RouteKind,
};
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

const METHODS_PATH: &str = "/auth/methods";
const LOGIN_PATH: &str = "/auth/login";
const LOGOUT_PATH: &str = "/auth/logout";

/// Cookie login as a [`ConnectionGate`].
#[derive(Clone)]
pub struct WebAuthGate {
    state: Arc<AuthState>,
}

impl WebAuthGate {
    pub fn new(state: Arc<AuthState>) -> Self {
        Self { state }
    }

    pub fn state(&self) -> &Arc<AuthState> {
        &self.state
    }

    fn json(status: u16, body: serde_json::Value, headers: Vec<(String, String)>) -> GateResponse {
        GateResponse { status, body, headers }
    }

    async fn login(&self, request: GateRequest<'_>) -> GateResponse {
        #[derive(serde::Deserialize)]
        struct Body {
            username: String,
            password: String,
        }
        let Ok(body) = serde_json::from_slice::<Body>(request.body) else {
            return Self::json(
                400,
                serde_json::json!({"error": "expected JSON {\"username\":..., \"password\":...}"}),
                vec![],
            );
        };
        let now = Instant::now();
        match self.state.login(&body.username, &body.password, request.client.ip, now).await {
            LoginOutcome::Success { token, username } => {
                let cookie =
                    session_cookie(&token, self.state.sessions.policy().ttl, request.client.secure);
                Self::json(
                    200,
                    serde_json::json!({"ok": true, "username": username}),
                    vec![("Set-Cookie".into(), cookie)],
                )
            }
            LoginOutcome::InvalidCredentials => Self::json(
                401,
                serde_json::json!({"error": "invalid username or password"}),
                vec![],
            ),
            LoginOutcome::Throttled { retry_after } => {
                let secs = retry_after.as_secs().max(1);
                Self::json(
                    429,
                    serde_json::json!({"error": "too many attempts", "retry_after_seconds": secs}),
                    vec![("Retry-After".into(), secs.to_string())],
                )
            }
            LoginOutcome::Busy => Self::json(
                503,
                serde_json::json!({"error": "server busy, try again shortly"}),
                vec![("Retry-After".into(), "1".into())],
            ),
            LoginOutcome::BadRequest(msg) => {
                Self::json(400, serde_json::json!({"error": msg}), vec![])
            }
        }
    }

    fn logout(&self, request: GateRequest<'_>) -> GateResponse {
        if let Some(user) = self.state.logout(request.cookie, Instant::now()) {
            self.state.audit.record(AuditEvent::Logout, Some(&user), request.client.ip, "");
        }
        // Always clear the cookie, and always say ok: logging out twice, or
        // with an already-expired session, is not an error worth surfacing.
        Self::json(
            200,
            serde_json::json!({"ok": true}),
            vec![("Set-Cookie".into(), clear_cookie(request.client.secure))],
        )
    }
}

#[async_trait]
impl ConnectionGate for WebAuthGate {
    fn route(&self, path: &str) -> Option<RouteKind> {
        match path {
            METHODS_PATH => Some(RouteKind::Navigation),
            LOGIN_PATH => Some(RouteKind::WithBody),
            LOGOUT_PATH => Some(RouteKind::NoBody),
            _ => self.state.oauth.route(path),
        }
    }

    async fn handle(&self, request: GateRequest<'_>) -> GateResponse {
        match request.path {
            METHODS_PATH => Self::json(
                200,
                serde_json::json!({
                    "password": !self.state.users.is_empty(),
                    "oauth": self.state.oauth.provider_names().collect::<Vec<_>>(),
                }),
                vec![],
            ),
            LOGIN_PATH => self.login(request).await,
            LOGOUT_PATH => self.logout(request),
            _ if self.state.oauth.route(request.path).is_some() => {
                self.state.oauth.handle(&self.state, request).await
            }
            _ => Self::json(404, serde_json::json!({"error": "not found"}), vec![]),
        }
    }

    async fn admit(&self, cookie: Option<&str>, client: ClientInfo) -> Admission {
        let Some(info) = self.state.live_for_cookie(cookie, Instant::now()) else {
            self.state.audit.record(AuditEvent::WsRejected, None, client.ip, "no valid session");
            return Admission::Denied;
        };
        self.state.audit.record(AuditEvent::WsAccepted, Some(&info.username), client.ip, "");
        Admission::Allowed(Arc::new(LiveConnection::start(
            Arc::clone(&self.state),
            info.username,
            info.key,
            info.closed,
        )))
    }
}

/// One admitted connection's hold on its session.
///
/// A watcher task sleeps until the session's own deadline (idle or absolute,
/// whichever is sooner), re-checks, and goes back to sleep if user activity
/// pushed the deadline out. When the deadline really passes the store removes
/// the session, which fires `closed` -- so a silent connection is ended at the
/// moment its session lapses, not whenever it next speaks. Dropping this
/// handle (the connection ended first) stops the watcher.
#[derive(Debug)]
struct LiveConnection {
    owner: String,
    key: String,
    closed: CancellationToken,
    state: Arc<AuthState>,
    _stop_watcher: DropGuard,
}

impl LiveConnection {
    fn start(state: Arc<AuthState>, owner: String, key: String, closed: CancellationToken) -> Self {
        let stop = CancellationToken::new();
        let watcher = {
            let (state, key, closed, stop) =
                (Arc::clone(&state), key.clone(), closed.clone(), stop.clone());
            async move {
                loop {
                    let SessionCheck::LiveUntil(deadline) =
                        state.sessions.check(&key, Instant::now())
                    else {
                        return;
                    };
                    let wake = tokio::time::Instant::from_std(deadline);
                    tokio::select! {
                        () = tokio::time::sleep_until(wake) => {}
                        () = closed.cancelled() => return,
                        () = stop.cancelled() => return,
                    }
                }
            }
        };
        tokio::spawn(watcher);
        Self { owner, key, closed, state, _stop_watcher: stop.drop_guard() }
    }
}

impl LiveSession for LiveConnection {
    fn owner(&self) -> &str {
        &self.owner
    }

    fn closed(&self) -> CancellationToken {
        self.closed.clone()
    }

    fn record_activity(&self) {
        self.state.sessions.touch(&self.key, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::AuditLog;
    use crate::password::{UserTable, hash_password};
    use crate::session::SessionPolicy;
    use crate::state::LoginLimits;
    use crate::throttle::ThrottlePolicy;
    use std::time::Duration;

    fn client() -> ClientInfo {
        ClientInfo { ip: "10.0.0.1".parse().unwrap(), secure: false }
    }

    fn gate_with(idle_ms: u64, ttl_ms: u64) -> WebAuthGate {
        let users =
            UserTable::new([("alice".to_string(), hash_password("pw-alice").unwrap())]).unwrap();
        let sessions = SessionPolicy {
            ttl: Duration::from_millis(ttl_ms),
            idle: Duration::from_millis(idle_ms),
        };
        let throttle = ThrottlePolicy {
            max_failures: 3,
            window: Duration::from_secs(60),
            base_lockout: Duration::from_secs(10),
            max_lockout: Duration::from_secs(80),
        };
        let limits = LoginLimits { global_failures: 0, ..LoginLimits::default() };
        WebAuthGate::new(AuthState::with_limits(
            users,
            sessions,
            throttle,
            AuditLog::disabled(),
            limits,
        ))
    }

    fn gate() -> WebAuthGate {
        gate_with(60_000, 600_000)
    }

    async fn login(gate: &WebAuthGate, user: &str, pw: &str) -> GateResponse {
        let body = serde_json::json!({"username": user, "password": pw}).to_string();
        gate.handle(GateRequest {
            path: "/auth/login",
            client: client(),
            cookie: None,
            query: "",
            body: body.as_bytes(),
        })
        .await
    }

    /// Admits a connection on a session created directly in the store. Going
    /// through `/auth/login` would put an argon2 check (slow in a debug build,
    /// slower still when the suite runs in parallel) in front of tests whose
    /// idle windows are a few hundred milliseconds; login has its own tests.
    async fn admitted(gate: &WebAuthGate) -> (Arc<dyn LiveSession>, String) {
        let token = gate.state().sessions.create("alice", Instant::now());
        let cookie = format!("drift_session={}", token.as_str());
        match gate.admit(Some(&cookie), client()).await {
            Admission::Allowed(s) => (s, cookie),
            Admission::Denied => panic!("a fresh session must be admitted"),
        }
    }

    async fn wait_closed(s: &Arc<dyn LiveSession>, within: Duration) -> bool {
        tokio::time::timeout(within, s.closed().cancelled()).await.is_ok()
    }

    #[test]
    fn it_owns_exactly_the_auth_paths() {
        let g = gate();
        assert_eq!(g.route("/auth/login"), Some(RouteKind::WithBody));
        assert_eq!(g.route("/auth/methods"), Some(RouteKind::Navigation));
        assert_eq!(g.route("/auth/logout"), Some(RouteKind::NoBody));
        assert_eq!(g.route("/acp"), None);
        assert_eq!(g.route("/auth/loginx"), None);
        assert_eq!(g.route("/auth"), None);
    }

    #[tokio::test]
    async fn methods_expose_only_enabled_mechanisms() {
        let response = gate()
            .handle(GateRequest {
                path: METHODS_PATH,
                client: client(),
                cookie: None,
                query: "",
                body: &[],
            })
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.body, serde_json::json!({"password":true,"oauth":[]}));
    }

    #[tokio::test]
    async fn login_over_the_gate_sets_a_hardened_cookie() {
        let resp = login(&gate(), "alice", "pw-alice").await;
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body["username"], "alice");
        let (_, c) = resp.headers.iter().find(|(k, _)| k == "Set-Cookie").unwrap();
        for attr in ["HttpOnly", "SameSite=Strict", "Path=/"] {
            assert!(c.contains(attr), "missing {attr} in {c}");
        }
        assert!(!c.contains("Secure"), "not secure over plain http");
    }

    #[tokio::test]
    async fn secure_follows_the_client_info() {
        let g = gate();
        let body = br#"{"username":"alice","password":"pw-alice"}"#;
        let resp = g
            .handle(GateRequest {
                path: "/auth/login",
                client: ClientInfo { secure: true, ..client() },
                cookie: None,
                query: "",
                body,
            })
            .await;
        let (_, c) = resp.headers.iter().find(|(k, _)| k == "Set-Cookie").unwrap();
        assert!(c.contains("; Secure"));
    }

    #[tokio::test]
    async fn bad_credentials_malformed_bodies_and_throttling_map_to_401_400_429() {
        let g = gate();
        assert_eq!(login(&g, "alice", "wrong").await.status, 401);
        let bad = g
            .handle(GateRequest {
                path: "/auth/login",
                client: client(),
                cookie: None,
                query: "",
                body: b"not json",
            })
            .await;
        assert_eq!(bad.status, 400);
        assert_eq!(login(&g, "alice", "wrong").await.status, 401);
        assert_eq!(login(&g, "alice", "wrong").await.status, 401);
        let throttled = login(&g, "alice", "pw-alice").await;
        assert_eq!(throttled.status, 429);
        assert!(throttled.headers.iter().any(|(k, _)| k == "Retry-After"));
    }

    #[tokio::test]
    async fn admission_needs_a_valid_session_and_names_its_owner() {
        let g = gate();
        assert!(matches!(g.admit(None, client()).await, Admission::Denied));
        assert!(matches!(
            g.admit(Some("drift_session=deadbeef"), client()).await,
            Admission::Denied
        ));
        let (live, _) = admitted(&g).await;
        assert_eq!(live.owner(), "alice");
    }

    // ---- fix B: an admitted connection follows its session ---------------

    #[tokio::test]
    async fn logout_closes_an_already_open_connection_immediately() {
        let g = gate();
        let (live, cookie) = admitted(&g).await;
        assert!(!live.closed().is_cancelled());
        let out = g
            .handle(GateRequest {
                path: "/auth/logout",
                client: client(),
                cookie: Some(&cookie),
                query: "",
                body: b"",
            })
            .await;
        assert_eq!(out.status, 200);
        assert!(wait_closed(&live, Duration::from_millis(500)).await, "logout must end the socket");
    }

    #[tokio::test]
    async fn a_silent_connection_is_closed_when_its_session_goes_idle() {
        let g = gate_with(300, 60_000);
        let (live, _) = admitted(&g).await;
        // No traffic, no polling by the test: the watcher alone must notice.
        assert!(
            wait_closed(&live, Duration::from_secs(3)).await,
            "an idle session must close its connection without anyone speaking"
        );
    }

    #[tokio::test]
    async fn user_activity_keeps_the_connection_open_past_the_idle_period() {
        let g = gate_with(400, 60_000);
        let (live, _) = admitted(&g).await;
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            live.record_activity();
        }
        assert!(!live.closed().is_cancelled(), "900ms of use on a 400ms idle limit must survive");
        assert!(
            wait_closed(&live, Duration::from_secs(3)).await,
            "...and it still closes once the user stops"
        );
    }

    #[tokio::test]
    async fn the_absolute_lifetime_ends_a_connection_that_never_goes_idle() {
        let g = gate_with(60_000, 700);
        let (live, _) = admitted(&g).await;
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_millis(1500) && !live.closed().is_cancelled() {
            live.record_activity();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(live.closed().is_cancelled(), "ttl must end even a constantly used session");
        assert!(started.elapsed() < Duration::from_millis(1400));
    }

    #[tokio::test]
    async fn activity_cannot_revive_a_session_that_already_lapsed() {
        let g = gate_with(150, 60_000);
        // Created directly rather than through a login: a debug-build argon2
        // check can take longer than this test's whole idle period.
        let token = g.state().sessions.create("alice", Instant::now());
        let cookie = format!("drift_session={}", token.as_str());
        let Admission::Allowed(live) = g.admit(Some(&cookie), client()).await else {
            panic!("a fresh session must be admitted")
        };
        assert!(wait_closed(&live, Duration::from_secs(3)).await);
        live.record_activity();
        assert!(matches!(g.admit(Some(&cookie), client()).await, Admission::Denied));
    }

    #[tokio::test]
    async fn revoking_a_user_closes_every_connection_of_theirs_only() {
        let g = gate();
        let (a, _) = admitted(&g).await;
        let (b, _) = admitted(&g).await;
        assert_eq!(g.state().sessions.revoke_user("alice"), 2);
        assert!(wait_closed(&a, Duration::from_millis(500)).await);
        assert!(wait_closed(&b, Duration::from_millis(500)).await);
    }

    #[tokio::test]
    async fn two_connections_on_one_session_both_follow_its_end() {
        let g = gate();
        let (first, cookie) = admitted(&g).await;
        let Admission::Allowed(second) = g.admit(Some(&cookie), client()).await else { panic!() };
        g.handle(GateRequest {
            path: "/auth/logout",
            client: client(),
            cookie: Some(&cookie),
            query: "",
            body: b"",
        })
        .await;
        assert!(wait_closed(&first, Duration::from_millis(500)).await);
        assert!(wait_closed(&second, Duration::from_millis(500)).await);
    }
}
