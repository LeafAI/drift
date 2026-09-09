//! In-memory delegation registry.
//!
//! Tracks `delegate` tool invocations: named, persisted sub-sessions that
//! run their own full multi-turn tool-calling loop in the background while
//! the parent session keeps its own turn free. Each entry is keyed by a
//! session-scoped monotonic id ("deleg-1", "deleg-2", ...), the same scheme
//! [`crate::background_task`] uses for its own task ids -- a delegation is a
//! background task in the same sense (async, cancellable, tracked without
//! blocking the parent's turn), just longer-lived, persisted rather than
//! ephemeral, and two-way: a running delegation can receive forwarded user
//! input via its [`DelegationInfo::mailbox_tx`] instead of only reporting
//! progress outward.

use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::{RwLock, mpsc};

use crate::SessionId;
use crate::background_task::BackgroundTaskStatus;

/// Cap on how many of a delegation's own rendered output lines are retained
/// for later draining by `/delegate <id>` while the parent session isn't
/// focused on it. Oldest entries are dropped once the cap is reached -- a
/// delegation's in-memory queue is a reattachment convenience, not a
/// durable transcript (the delegation's own persisted sub-session history
/// on disk is the durable record; this cap only bounds live-session memory
/// use for a delegation nobody has looked at in a while).
pub const DELEGATION_QUEUE_CAPACITY: usize = 64;

/// One entry in a delegation's output queue, drained by `/delegate <id>` on
/// reattachment.
#[derive(Debug, Clone)]
pub struct DelegationQueuedMessage {
    pub rendered: String,
    pub at: chrono::DateTime<chrono::Utc>,
}

/// Shared, capped queue of a delegation's own rendered output lines,
/// written to while the parent session is not focused on this delegation,
/// drained by `/delegate <id>` on reattachment.
pub type DelegationQueue = Arc<RwLock<VecDeque<DelegationQueuedMessage>>>;

/// Pushes `rendered` onto `queue`, dropping the oldest entry first if the
/// queue is already at [`DELEGATION_QUEUE_CAPACITY`].
pub async fn push_to_delegation_queue(queue: &DelegationQueue, rendered: String) {
    let mut q = queue.write().await;
    if q.len() >= DELEGATION_QUEUE_CAPACITY {
        q.pop_front();
    }
    q.push_back(DelegationQueuedMessage { rendered, at: chrono::Utc::now() });
}

/// A single tracked delegation's state.
#[derive(Clone)]
pub struct DelegationInfo {
    /// Session-scoped, monotonic per parent session (e.g. "deleg-1").
    pub id: String,
    /// The persisted sub-session this delegation runs its tool-calling loop
    /// against, stored nested under its own PARENT session's directory --
    /// `<parent_session_dir>/delegations/<sub_session_id>/` -- via
    /// `SessionManager::create_delegation_session`.
    pub sub_session_id: SessionId,
    /// The prompt the delegation was started with.
    pub prompt: String,
    /// `None` means the delegation inherited the parent session's own
    /// effective provider rather than being given an explicit override.
    pub provider_name: Option<String>,
    pub status: BackgroundTaskStatus,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    pub result_summary: Option<String>,
    /// Forwards a live user message into the delegation's own tool-calling
    /// loop, consumed between its turn iterations. This is how a focused
    /// `/delegate <id>` session talks back to a running delegation.
    pub mailbox_tx: mpsc::UnboundedSender<aisdk::core::messages::Message>,
    /// This delegation's own rendered-output queue -- see [`DelegationQueue`].
    pub queue: DelegationQueue,
    /// Used only by [`crate::session::SessionManager::cancel_delegation`] to
    /// signal the delegation's background loop to stop.
    #[allow(dead_code)]
    pub(crate) cancel_token: tokio_util::sync::CancellationToken,
}

impl DelegationInfo {
    /// Creates a new delegation record plus the handles its caller needs:
    /// the [`tokio_util::sync::CancellationToken`] to later request
    /// cancellation, the `mpsc::UnboundedReceiver` the delegation's
    /// background loop should poll between turns for forwarded user input,
    /// and the [`DelegationQueue`] to push rendered output into while the
    /// parent isn't focused on it. All alias the state stored on the
    /// returned `Self`, which the caller registers into the session.
    #[allow(clippy::type_complexity)]
    pub fn new(
        id: String,
        sub_session_id: SessionId,
        prompt: String,
        provider_name: Option<String>,
    ) -> (
        Self,
        tokio_util::sync::CancellationToken,
        mpsc::UnboundedReceiver<aisdk::core::messages::Message>,
        DelegationQueue,
    ) {
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let (mailbox_tx, mailbox_rx) = mpsc::unbounded_channel();
        let queue: DelegationQueue = Arc::new(RwLock::new(VecDeque::new()));
        let info = Self {
            id,
            sub_session_id,
            prompt,
            provider_name,
            status: BackgroundTaskStatus::Running,
            started_at: chrono::Utc::now(),
            finished_at: None,
            result_summary: None,
            mailbox_tx,
            queue: Arc::clone(&queue),
            cancel_token: cancel_token.clone(),
        };
        (info, cancel_token, mailbox_rx, queue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn push_to_delegation_queue_retains_insertion_order() {
        let queue: DelegationQueue = Arc::new(RwLock::new(VecDeque::new()));
        push_to_delegation_queue(&queue, "first".to_string()).await;
        push_to_delegation_queue(&queue, "second".to_string()).await;

        let q = queue.read().await;
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].rendered, "first");
        assert_eq!(q[1].rendered, "second");
    }

    #[tokio::test]
    async fn push_to_delegation_queue_drops_oldest_once_at_capacity() {
        let queue: DelegationQueue = Arc::new(RwLock::new(VecDeque::new()));
        for i in 0..DELEGATION_QUEUE_CAPACITY {
            push_to_delegation_queue(&queue, format!("msg-{i}")).await;
        }
        // One more push should evict "msg-0", not grow past capacity.
        push_to_delegation_queue(&queue, "overflow".to_string()).await;

        let q = queue.read().await;
        assert_eq!(q.len(), DELEGATION_QUEUE_CAPACITY);
        assert_eq!(q.front().unwrap().rendered, "msg-1");
        assert_eq!(q.back().unwrap().rendered, "overflow");
    }

    #[tokio::test]
    async fn delegation_info_new_returns_running_status_and_working_handles() {
        let (info, token, mut rx, queue) = DelegationInfo::new(
            "deleg-1".to_string(),
            SessionId("sub-1".to_string()),
            "do the thing".to_string(),
            None,
        );
        assert_eq!(info.id, "deleg-1");
        assert_eq!(info.status, BackgroundTaskStatus::Running);
        assert!(info.finished_at.is_none());
        assert!(!token.is_cancelled());

        // The mailbox sender on the returned info reaches the receiver handed
        // back alongside it.
        info.mailbox_tx.send(aisdk::core::messages::Message::User("hi".into())).unwrap();
        let received = rx.recv().await.unwrap();
        match received {
            aisdk::core::messages::Message::User(u) => assert_eq!(u.content, "hi"),
            other => panic!("expected a User message, got {other:?}"),
        }

        // The queue handle returned alongside aliases the one stored on info.
        push_to_delegation_queue(&queue, "queued".to_string()).await;
        let q = info.queue.read().await;
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].rendered, "queued");
    }
}
