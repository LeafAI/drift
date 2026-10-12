//! What the supervisor's link reports about itself, for an audit trail.
//!
//! **Events, not content.** An [`AuditEvent`] says that something happened, to whom, and why - it
//! has no field that could hold a prompt, a reply, a secret, a digest or a cookie, so none can be
//! recorded by accident. The only free text is a short `reason` or `method`, and the writer
//! truncates and escapes those.
//!
//! The link only *emits* events to an [`AuditSink`]; where they go is the deployment's business.

use std::net::IpAddr;
use std::time::Duration;

/// How a browser connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Either side closed it normally.
    Closed,
    /// A policy violation ended it.
    Violation,
    /// The user's worker went away under it, or its socket broke.
    WorkerGone,
    /// The browser vanished without a clean close (a closed laptop, a dropped network), or stopped
    /// reading.
    BrowserDropped,
    /// Anything else that went wrong in transport.
    Error,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Closed => "closed",
            Outcome::Violation => "violation",
            Outcome::WorkerGone => "worker_gone",
            Outcome::BrowserDropped => "browser_dropped",
            Outcome::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditEvent {
    WorkerConnected {
        user: String,
    },
    WorkerDisconnected {
        user: String,
        reason: &'static str,
    },
    /// A would-be worker was turned away. `status` is the HTTP status it got (401 for an unknown
    /// secret). The secret it presented is never recorded.
    WorkerRefused {
        peer: IpAddr,
        status: u16,
    },
    /// A browser connection was routed to the user's worker.
    ConnectionOpened {
        user: String,
    },
    /// A browser connection could not be routed. `user` is `None` for an unauthenticated one.
    ConnectionRefused {
        user: Option<String>,
        why: &'static str,
    },
    ConnectionEnded {
        user: String,
        outcome: Outcome,
        duration: Duration,
    },
    /// A request was refused before it reached the worker. Which request (`method`) and why, never
    /// what it said.
    RequestRefused {
        user: String,
        method: String,
        reason: String,
    },
    /// Something ended a connection as a policy violation. `stop_worker` says the worker was also
    /// asked to stop.
    Violation {
        user: String,
        reason: String,
        stop_worker: bool,
    },
    /// The set of users who have a worker changed.
    RegistryChanged {
        added: Vec<String>,
        removed: Vec<String>,
        rotated: Vec<String>,
    },
}

/// Receives events. Must not block and must not fail the caller: an audit trail that can be
/// jammed becomes a way to jam the supervisor.
pub trait AuditSink: Send + Sync {
    fn record(&self, event: AuditEvent);
}

/// Discards everything.
pub struct NoAudit;

impl AuditSink for NoAudit {
    fn record(&self, _event: AuditEvent) {}
}

/// Collects events in memory. For tests.
#[derive(Default)]
pub struct CollectingAudit(std::sync::Mutex<Vec<AuditEvent>>);

impl CollectingAudit {
    pub fn events(&self) -> Vec<AuditEvent> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl AuditSink for CollectingAudit {
    fn record(&self, event: AuditEvent) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).push(event);
    }
}
