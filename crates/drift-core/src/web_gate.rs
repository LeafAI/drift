//! The seam between the WebSocket/HTTP transport and an *optional*
//! connection-admission implementation.
//!
//! The transport (in the `drift` binary crate) knows nothing about passwords,
//! cookies or sessions. It talks to whatever implements [`ConnectionGate`]:
//! it asks the gate which paths it owns, hands those requests over, and asks
//! it to admit each WebSocket upgrade. When no gate is installed the transport
//! behaves exactly as it always has, so a build without an implementation
//! (see the `drift-web-auth` crate) carries none of its code or dependencies.
//!
//! This module holds only the vocabulary -- traits and plain data -- and no
//! behaviour.

use std::fmt::Debug;
use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

/// What the transport has established about the peer of one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientInfo {
    /// The effective client address (after trusted-proxy resolution).
    pub ip: IpAddr,
    /// True when the client reached the server over TLS, directly or via a
    /// trusted proxy that says so. Drives the cookie `Secure` attribute.
    pub secure: bool,
}

/// How the transport should prepare a request for a gate-owned path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    /// Read a bounded request body and pass it in [`GateRequest::body`].
    WithBody,
    /// The request carries no body worth reading.
    NoBody,
    /// A browser navigation (`GET`). The transport does not require
    /// `X-Drift-Csrf`; the gate binds the request with its own `state` cookie.
    Navigation,
}

/// A request for a path the gate owns. By the time it arrives the transport
/// has already enforced the body size limit. `POST` routes have also passed the
/// Origin policy and the CSRF header. A [`RouteKind::Navigation`] request is a
/// browser redirect and is not required to carry `X-Drift-Csrf`.
#[derive(Debug)]
pub struct GateRequest<'a> {
    pub path: &'a str,
    pub client: ClientInfo,
    /// The raw `Cookie` request header, if any.
    pub cookie: Option<&'a str>,
    /// The raw query string, without the leading `?`. Empty when there is none.
    pub query: &'a str,
    pub body: &'a [u8],
}

/// A JSON response the transport writes verbatim.
#[derive(Debug, Clone, PartialEq)]
pub struct GateResponse {
    pub status: u16,
    pub body: serde_json::Value,
    /// Extra headers such as `Set-Cookie` and `Retry-After`.
    pub headers: Vec<(String, String)>,
}

/// An admitted connection's live view of the session that admitted it.
///
/// Admission is a one-time check, but a session can end afterwards (logout,
/// idle timeout, absolute expiry, administrative revocation). This handle is
/// how the transport finds out, so it can close the socket instead of leaving
/// it open on credentials that no longer exist.
pub trait LiveSession: Send + Sync + Debug {
    /// The authenticated user this connection belongs to.
    fn owner(&self) -> &str;

    /// Cancelled as soon as the session ends. Awaiting it is how the transport
    /// reacts to a logout immediately rather than at the next poll.
    fn closed(&self) -> CancellationToken;

    /// Records that the *user* did something on this connection, which
    /// restarts the session's idle clock. Call it for client-originated data
    /// frames only: a pong answering a server ping proves the browser tab is
    /// open, not that anyone is there.
    fn record_activity(&self);
}

/// The gate's verdict on a WebSocket upgrade.
#[derive(Debug)]
pub enum Admission {
    /// Let the connection in, on behalf of this session.
    Allowed(Arc<dyn LiveSession>),
    /// Refuse it (the transport answers `401`).
    Denied,
}

/// An installed admission policy.
#[async_trait]
pub trait ConnectionGate: Send + Sync {
    /// Whether `path` is handled by the gate rather than being a WebSocket
    /// upgrade, and how to prepare such a request.
    fn route(&self, path: &str) -> Option<RouteKind>;

    /// Answers a request for a path where [`route`](Self::route) returned
    /// `Some`.
    async fn handle(&self, request: GateRequest<'_>) -> GateResponse;

    /// Decides a WebSocket upgrade from the request's `Cookie` header.
    async fn admit(&self, cookie: Option<&str>, client: ClientInfo) -> Admission;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Fixed;
    impl LiveSession for Fixed {
        fn owner(&self) -> &str {
            "u"
        }
        fn closed(&self) -> CancellationToken {
            CancellationToken::new()
        }
        fn record_activity(&self) {}
    }

    struct Always;
    #[async_trait]
    impl ConnectionGate for Always {
        fn route(&self, path: &str) -> Option<RouteKind> {
            (path == "/x").then_some(RouteKind::NoBody)
        }
        async fn handle(&self, _r: GateRequest<'_>) -> GateResponse {
            GateResponse { status: 200, body: serde_json::json!({}), headers: vec![] }
        }
        async fn admit(&self, _c: Option<&str>, _i: ClientInfo) -> Admission {
            Admission::Allowed(Arc::new(Fixed))
        }
    }

    #[tokio::test]
    async fn a_gate_is_usable_as_a_trait_object() {
        let gate: Arc<dyn ConnectionGate> = Arc::new(Always);
        assert_eq!(gate.route("/x"), Some(RouteKind::NoBody));
        assert_eq!(gate.route("/y"), None);
        let client = ClientInfo { ip: "127.0.0.1".parse().unwrap(), secure: false };
        let Admission::Allowed(s) = gate.admit(None, client).await else { panic!("admitted") };
        assert_eq!(s.owner(), "u");
        s.record_activity();
    }
}
