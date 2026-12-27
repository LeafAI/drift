//! Cancelling a running turn.

use super::*;

/// A lightweight, clonable cancellation signal for an in-flight prompt turn.
///
/// `cancel()` is called from the `session/cancel` notification handler (which
/// runs on the dispatch loop and must not block), while the prompt task awaits
/// [`cancelled`](CancelToken::cancelled) inside a `tokio::select!`.
#[derive(Clone, Default)]
pub struct CancelToken {
    pub(super) flag: Arc<AtomicBool>,
    pub(super) notify: Arc<Notify>,
}

impl CancelToken {
    /// Signals cancellation and wakes any task awaiting [`cancelled`].
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Returns true once [`cancel`](CancelToken::cancel) has been called.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Resolves as soon as cancellation has been (or is) signalled.
    ///
    /// Registers the wakeup future before re-checking the flag so a `cancel()`
    /// racing with this call cannot be missed.
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    /// True when `other` is the same underlying token (same `Arc` cells),
    /// not merely an equal-state clone.
    pub(super) fn same_token(&self, other: &CancelToken) -> bool {
        Arc::ptr_eq(&self.flag, &other.flag)
    }
}

/// Removes `session_id`'s registry entry only if it still holds `token`.
/// A preempting turn inserts *its* token before the preempted turn unwinds;
/// an unconditional `remove` in the preempted turn's cleanup would delete
/// the preemptor's token, leaving the new turn un-preemptible (a later
/// `session/cancel` or preempting prompt would find nothing to cancel).
pub(super) async fn remove_cancel_token_if_same(
    registry: &CancelRegistry,
    session_id: &str,
    token: &CancelToken,
) {
    let mut map = registry.lock().await;
    if map.get(session_id).is_some_and(|t| t.same_token(token)) {
        map.remove(session_id);
    }
}

/// Registry of cancellation tokens keyed by ACP session id.
pub(super) type CancelRegistry = Arc<Mutex<HashMap<String, CancelToken>>>;
