//! Fan-out of an approval prompt to every live channel of one owner, with an
//! atomic first-answer-wins decision.
//!
//! The crate knows nothing about ACP, sockets or permissions: a *request* and
//! an *answer* are opaque generic types, and a *channel* is anything that can
//! deliver a request and report the reply. That keeps the rules that matter --
//! who may be asked, who wins, what happens when channels come and go -- in one
//! place that can be tested without a network.
//!
//! # Rules
//!
//! - **Owner isolation.** A session has exactly one owner, fixed by whoever
//!   claims it first and never reassigned for the life of the process. Only
//!   channels whose owner equals the session's owner are ever sent a request,
//!   so another user attached to the same session id can neither see nor
//!   answer it.
//! - **One decision.** Every recipient is asked at once. The first answer to
//!   arrive resolves the approval; the transition happens under a single lock,
//!   so two answers can never both win. Everyone else is told it was withdrawn.
//! - **Channels come and go.** A channel that disconnects does not end the
//!   approval while another remains. If none remain, a blocking approval waits
//!   up to the grace period for one to (re)attach -- which then receives the
//!   request again -- before giving up.
//! - **Cancellation.** Dropping the future returned by [`ApprovalBroker::ask`]
//!   (the turn was cancelled) withdraws the request everywhere.

mod broker;
#[cfg(test)]
mod tests;

pub use broker::{ApprovalBroker, Attached, Owner};

use async_trait::async_trait;
use std::fmt;

/// Identifies one approval for the life of the process. Handed to channels so
/// a later withdrawal can name the prompt it applies to.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ApprovalId(String);

impl ApprovalId {
    pub(crate) fn from_counter(n: u64) -> Self {
        Self(format!("appr-{n}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// An id with a chosen value, for tests of code that formats or forwards
    /// ids without going through a broker.
    pub fn from_str_for_tests(id: &str) -> Self {
        Self(id.to_string())
    }
}

impl fmt::Display for ApprovalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Identifies one channel (one connection). Unique per connection, not per
/// session: the same connection attached to several sessions is one channel.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ChannelId(u64);

impl ChannelId {
    /// A new id, distinct from every other issued in this process.
    pub fn fresh() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// An id with a fixed value, for tests that need to name channels.
    pub fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

/// How an approval behaves.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AskMode {
    /// The caller is waiting for the answer. Replayed to a channel that
    /// attaches later, and kept alive through the grace period when no
    /// channel is attached.
    Blocking,
    /// The caller has already proceeded and will discard the answer (the
    /// `auto_approve` notification). Never replayed -- showing a prompt for
    /// something that already ran would only mislead -- and abandoned the
    /// moment no channel remains.
    Informational,
}

/// What [`ApprovalBroker::ask`] produced.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Outcome<A> {
    /// A channel answered.
    Answered(A),
    /// Nobody could be asked, or nobody answered before the channels were
    /// gone. The caller must treat this as a refusal.
    NoChannel,
}

/// Why a request is being taken back from a channel that did not answer it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Withdrawal<A> {
    /// Another channel answered; this is its answer.
    Answered(A),
    /// The turn that asked was cancelled.
    Cancelled,
    /// The approval ended because no channel was left.
    NoChannel,
}

/// One way to reach a user. Implemented by the transport.
#[async_trait]
pub trait Channel<R, A>: Send + Sync + 'static {
    /// Delivers `request` and waits for the reply. `None` means the request
    /// could not be delivered or the channel closed before replying; the
    /// broker then treats the channel as gone for this approval.
    ///
    /// `session` is the session the approval belongs to. A channel is one
    /// connection and can be attached to many sessions, so it cannot infer
    /// this from itself.
    ///
    /// The future may be dropped at any time: once the approval is decided or
    /// withdrawn the broker stops waiting for this channel.
    async fn ask(&self, session: &str, approval: ApprovalId, request: R) -> Option<A>;

    /// Tells the channel an approval it was sent is over, so it can close the
    /// dialog. Best effort and synchronous: it is called while winding an
    /// approval down and must not block. Not called on the channel that
    /// supplied the winning answer.
    fn withdraw(&self, session: &str, approval: &ApprovalId, reason: &Withdrawal<A>);
}
