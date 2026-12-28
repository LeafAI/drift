//! The seam between a transport that terminates client connections and
//! whatever runs the agent for them.
//!
//! A front end (the WebSocket listener, with its TLS, origin checks, login and
//! web UI) hands every admitted connection to an [`AgentLink`] as a pair of
//! line streams -- one JSON-RPC message per line, in each direction -- and
//! says who the connection belongs to. What is on the other side is the link's
//! business: today the agent in this same process; later an agent running in a
//! sandbox that the link reaches over the network. The front end cannot tell
//! the difference, and the agent cannot tell what the front end is.
//!
//! The vocabulary only: traits and plain data, no behaviour.

use std::io;
use std::pin::Pin;

use async_trait::async_trait;
use futures::{Sink, Stream};

/// Messages going to the client, one JSON-RPC message per item.
pub type LineSink = Pin<Box<dyn Sink<String, Error = io::Error> + Send>>;
/// Messages coming from the client, one JSON-RPC message per item.
pub type LineStream = Pin<Box<dyn Stream<Item = io::Result<String>> + Send>>;

/// Resolves on authorization expiry independently of transport loss. Clones
/// keep the underlying authorization lease alive for admitted work.
pub type AuthorizationExpiry = futures::future::Shared<futures::future::BoxFuture<'static, ()>>;

/// Why a link could not serve a connection.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// The agent behind the link cannot be reached or started right now.
    #[error("agent unavailable: {0}")]
    Unavailable(String),
    /// The connection to the agent failed after it was established.
    #[error("agent link transport failed: {0}")]
    Transport(String),
    /// The ACP conversation itself ended with a protocol error.
    #[error("ACP protocol error: {0}")]
    Protocol(#[from] agent_client_protocol::Error),
}

/// Somewhere to send client connections to be served by an agent.
#[async_trait]
pub trait AgentLink: Send + Sync {
    /// Prepares to serve one connection belonging to `owner` (`None` for a
    /// connection with no authenticated identity, as on stdio or a
    /// shared-secret listener). Nothing is read or written yet.
    async fn open(&self, owner: Option<&str>) -> Result<Box<dyn LinkConnection>, LinkError>;
}

/// One client connection, between [`AgentLink::open`] and [`close`](Self::close).
#[async_trait]
pub trait LinkConnection: Send {
    /// Bind work allowed to outlive this transport to its authorization lifetime.
    /// Called before run. Links without detached work need no additional cleanup.
    fn bind_lifetime(&mut self, _revoked: AuthorizationExpiry) {}

    /// Called before run for a client on this machine that needed no login.
    fn mark_local(&mut self) {}

    /// Serves the connection until either side ends it.
    ///
    /// The caller may drop this future before it finishes -- when the login
    /// session behind the connection is revoked, or the peer goes silent --
    /// which is why cleanup is not part of it.
    async fn run(&mut self, outgoing: LineSink, incoming: LineStream) -> Result<(), LinkError>;

    /// Releases everything [`AgentLink::open`] and [`run`](Self::run) acquired.
    /// Called exactly once per opened connection, however `run` ended
    /// (finished, failed or dropped).
    async fn close(self: Box<Self>);
}
