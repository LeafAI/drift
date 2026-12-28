//! Bounded, process-local FIFO admission for each session. A ticket is queued
//! synchronously; dropping or removing it wakes the next waiter.
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

const LIMIT: usize = 64;

#[derive(Clone, Default)]
pub struct PromptQueues(Arc<Inner>);

#[derive(Default)]
struct Inner {
    queues: Mutex<QueueState>,
    next: AtomicU64,
    waits: Mutex<HashMap<String, String>>,
    changed: Notify,
}

#[derive(Default)]
struct QueueState {
    pending: HashMap<String, VecDeque<Entry>>,
    frozen: HashSet<String>,
    active: HashMap<String, crate::acp_server::CancelToken>,
}
/// Owns both turn admission and its cancellation token. The active token is
/// published under the same mutex that protects priority insertion.
pub struct TurnGuard {
    queues: PromptQueues,
    session: String,
    token: crate::acp_server::CancelToken,
    _lock: OwnedMutexGuard<()>,
}
impl TurnGuard {
    pub fn token(&self) -> crate::acp_server::CancelToken {
        self.token.clone()
    }
}
impl Drop for TurnGuard {
    fn drop(&mut self) {
        self.queues.0.queues.lock().unwrap_or_else(|p| p.into_inner()).active.remove(&self.session);
    }
}
pub struct Freeze {
    queues: PromptQueues,
    session: String,
}
impl Drop for Freeze {
    fn drop(&mut self) {
        self.queues.0.queues.lock().unwrap_or_else(|p| p.into_inner()).frozen.remove(&self.session);
        self.queues.0.changed.notify_waiters();
    }
}

struct Entry {
    id: String,
    source: String,
    cancel: CancellationToken,
}

pub struct Ticket {
    queues: PromptQueues,
    session: String,
    id: String,
    cancel: CancellationToken,
}

/// A model may synchronously wait for one other local session. Reject cycles
/// and parallel waits from one source rather than deadlocking its turn.
pub struct WaitEdge {
    queues: PromptQueues,
    source: String,
}
impl Drop for WaitEdge {
    fn drop(&mut self) {
        self.queues.0.waits.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.source);
    }
}

impl PromptQueues {
    pub fn wait_edge(&self, source: &str, target: &str) -> Result<WaitEdge, String> {
        let mut waits = self.0.waits.lock().unwrap_or_else(|p| p.into_inner());
        if waits.contains_key(source) {
            return Err("source session is already waiting synchronously; use notify=true".into());
        }
        let mut cursor = target;
        loop {
            if cursor == source {
                return Err("cyclic session wait; use notify=true".into());
            }
            let Some(next) = waits.get(cursor) else {
                break;
            };
            cursor = next;
        }
        waits.insert(source.to_string(), target.to_string());
        Ok(WaitEdge { queues: self.clone(), source: source.to_string() })
    }

    pub fn enqueue(&self, session: &str, source: &str) -> Result<Ticket, String> {
        self.enqueue_inner(session, source, false)
    }

    /// Insert at the very front and signal the active turn atomically. Keep
    /// one reserved slot for urgent input when the ordinary queue is full.
    pub fn insert(&self, session: &str, source: &str) -> Result<Ticket, String> {
        self.enqueue_inner(session, source, true)
    }
    pub fn has_work(&self, session: &str) -> bool {
        let queues = self.0.queues.lock().unwrap_or_else(|p| p.into_inner());
        queues.active.contains_key(session) || queues.pending.contains_key(session)
    }

    pub fn abort(&self, session: &str) -> bool {
        let queues = self.0.queues.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(token) = queues.active.get(session) {
            token.cancel();
            true
        } else {
            false
        }
    }
    fn enqueue_inner(&self, session: &str, source: &str, priority: bool) -> Result<Ticket, String> {
        let mut queues = self.0.queues.lock().unwrap_or_else(|p| p.into_inner());
        if queues.frozen.contains(session) {
            return Err("session is closing".into());
        }
        let queue = queues.pending.entry(session.to_string()).or_default();
        if queue.len() >= LIMIT + usize::from(priority) {
            return Err(format!("session prompt queue is full (limit {LIMIT})"));
        }
        let id = format!("p{}", self.0.next.fetch_add(1, Ordering::Relaxed) + 1);
        let cancel = CancellationToken::new();
        let entry = Entry { id: id.clone(), source: source.to_string(), cancel: cancel.clone() };
        if priority {
            queue.push_front(entry);
            if let Some(token) = queues.active.get(session) {
                token.cancel();
            }
        } else {
            queue.push_back(entry);
        }
        self.0.changed.notify_waiters();
        Ok(Ticket { queues: self.clone(), session: session.to_string(), id, cancel })
    }
    pub fn list(&self, session: &str) -> Vec<Value> {
        self.0
            .queues
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending
            .get(session)
            .map(|queue| {
                queue.iter().map(|e| json!({"request_id":e.id,"source":e.source})).collect()
            })
            .unwrap_or_default()
    }
    pub fn len(&self, session: &str) -> usize {
        self.0
            .queues
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending
            .get(session)
            .map_or(0, VecDeque::len)
    }
    /// Move the existing pending ticket, not a copy of its prompt. Check
    /// membership and cancel the active turn under the same queue mutex.
    /// A stale click must never cancel a turn after its target has started.
    pub fn promote(&self, session: &str, id: &str) -> bool {
        let mut queues = self.0.queues.lock().unwrap_or_else(|p| p.into_inner());
        let Some(queue) = queues.pending.get_mut(session) else { return false };
        let Some(pos) = queue.iter().position(|e| e.id == id) else { return false };
        let entry = queue.remove(pos).expect("position exists");
        queue.push_front(entry);
        if let Some(token) = queues.active.get(session) {
            token.cancel();
        }
        self.0.changed.notify_waiters();
        true
    }

    pub fn remove(&self, session: &str, id: &str) -> bool {
        let mut queues = self.0.queues.lock().unwrap_or_else(|p| p.into_inner());
        let Some(queue) = queues.pending.get_mut(session) else { return false };
        let Some(pos) = queue.iter().position(|e| e.id == id) else { return false };
        if let Some(entry) = queue.remove(pos) {
            entry.cancel.cancel();
        }
        if queue.is_empty() {
            queues.pending.remove(session);
        }
        self.0.changed.notify_waiters();
        true
    }
    pub fn freeze(&self, session: &str) -> Result<Freeze, String> {
        let mut queues = self.0.queues.lock().unwrap_or_else(|p| p.into_inner());
        if !queues.frozen.insert(session.to_string()) {
            return Err("session is already closing".into());
        }
        if let Some(token) = queues.active.get(session) {
            token.cancel();
        }
        if let Some(queue) = queues.pending.remove(session) {
            for entry in queue {
                entry.cancel.cancel();
            }
        }
        self.0.changed.notify_waiters();
        Ok(Freeze { queues: self.clone(), session: session.to_string() })
    }

    /// Waits until the session is not being closed.
    pub async fn thawed(&self, session: &str) {
        loop {
            let notified = self.0.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.0.queues.lock().unwrap_or_else(|p| p.into_inner()).frozen.contains(session) {
                return;
            }
            notified.await;
        }
    }

    pub fn clear(&self, session: &str) -> usize {
        let mut queues = self.0.queues.lock().unwrap_or_else(|p| p.into_inner());
        let Some(queue) = queues.pending.remove(session) else { return 0 };
        let n = queue.len();
        for entry in queue {
            entry.cancel.cancel();
        }
        self.0.changed.notify_waiters();
        n
    }
}

impl Ticket {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Revalidate the head after acquiring the turn lock. A priority insert
    /// may overtake a waiter that was previously at the head.
    pub async fn begin(self, lock: Arc<tokio::sync::Mutex<()>>) -> Option<TurnGuard> {
        loop {
            let notified = self.queues.0.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.cancel.is_cancelled() {
                return None;
            }
            let is_head = self
                .queues
                .0
                .queues
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pending
                .get(&self.session)
                .and_then(|q| q.front())
                .is_some_and(|e| e.id == self.id);
            if is_head {
                let guard = tokio::select! {
                    biased;
                    ()=self.cancel.cancelled()=>return None,
                    ()=&mut notified=>continue,
                    guard=lock.clone().lock_owned()=>guard,
                };
                let mut queues = self.queues.0.queues.lock().unwrap_or_else(|p| p.into_inner());
                if self.cancel.is_cancelled() {
                    return None;
                }
                let queue = queues.pending.get_mut(&self.session)?;
                if !queue.front().is_some_and(|e| e.id == self.id) {
                    continue;
                }
                queue.pop_front();
                if queue.is_empty() {
                    queues.pending.remove(&self.session);
                }
                let token = crate::acp_server::CancelToken::default();
                queues.active.insert(self.session.clone(), token.clone());
                self.queues.0.changed.notify_waiters();
                return Some(TurnGuard {
                    queues: self.queues.clone(),
                    session: self.session.clone(),
                    token,
                    _lock: guard,
                });
            }
            tokio::select! {
                ()=self.cancel.cancelled()=>return None,
                ()=&mut notified=>{}
            }
        }
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        self.queues.remove(&self.session, &self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cyclic_waits_and_session_teardown_are_rejected() {
        let q = PromptQueues::default();
        let first = q.wait_edge("a", "b").unwrap();
        let second = q.wait_edge("b", "c").unwrap();
        assert!(q.wait_edge("c", "a").is_err());
        assert!(q.wait_edge("a", "d").is_err());
        drop(first);
        assert!(q.wait_edge("c", "a").is_ok());
        drop(second);
        let ticket = q.enqueue("a", "test").unwrap();
        let freeze = q.freeze("a").unwrap();
        assert!(ticket.cancel.is_cancelled());
        assert!(q.enqueue("a", "late").is_err());
        drop(freeze);
        assert!(q.enqueue("a", "new").is_ok());
    }
    #[tokio::test]
    async fn promotion_moves_existing_ticket_and_stale_click_does_not_abort() {
        let q = PromptQueues::default();
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let active = q.enqueue("s", "active").unwrap().begin(lock.clone()).await.unwrap();
        let a = q.enqueue("s", "first").unwrap();
        let b = q.enqueue("s", "second").unwrap();
        let id = b.id().to_string();
        let mut a = tokio::spawn(a.begin(lock.clone()));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(20), &mut a).await.is_err());
        assert!(!q.promote("other", &id));
        assert!(!active.token().is_cancelled());
        assert!(q.promote("s", &id));
        assert!(active.token().is_cancelled());
        assert_eq!(q.len("s"), 2);
        assert_eq!(q.list("s")[0]["request_id"], id);
        drop(active);
        let b = tokio::time::timeout(std::time::Duration::from_secs(2), b.begin(lock.clone()))
            .await
            .unwrap()
            .unwrap();
        assert!(!q.promote("s", &id));
        assert!(!b.token().is_cancelled());
        drop(b);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), a)
                .await
                .unwrap()
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn priority_insert_aborts_active_and_overtakes_waiting_head() {
        let q = PromptQueues::default();
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let active = q.enqueue("s", "active").unwrap().begin(lock.clone()).await.unwrap();
        let a = q.enqueue("s", "first").unwrap();
        let b = q.enqueue("s", "second").unwrap();
        let mut a = tokio::spawn(a.begin(lock.clone()));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(20), &mut a).await.is_err());
        let urgent = q.insert("s", "input").unwrap();
        assert!(active.token().is_cancelled());
        assert_eq!(q.list("s")[0]["source"], "input");
        let priority = tokio::spawn(urgent.begin(lock.clone()));
        drop(active);
        let priority = tokio::time::timeout(std::time::Duration::from_secs(2), priority)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!priority.token().is_cancelled());
        assert!(tokio::time::timeout(std::time::Duration::from_millis(20), &mut a).await.is_err());
        drop(priority);
        let a = tokio::time::timeout(std::time::Duration::from_secs(2), a)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(a);
        assert!(b.begin(lock.clone()).await.is_some());
    }

    #[tokio::test]
    async fn queued_turns_are_fifo_even_if_later_waiter_is_polled_first() {
        let q = PromptQueues::default();
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let running = lock.clone().lock_owned().await;
        let a = q.enqueue("s", "a").unwrap();
        let b = q.enqueue("s", "b").unwrap();
        let mut b = tokio::spawn(b.begin(lock.clone()));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(20), &mut b).await.is_err());
        let a = tokio::spawn(a.begin(lock.clone()));
        assert_eq!(q.len("s"), 2);
        drop(running);
        let guard = a.await.unwrap().unwrap();
        assert!(tokio::time::timeout(std::time::Duration::from_millis(20), &mut b).await.is_err());
        drop(guard);
        assert!(b.await.unwrap().is_some());
        assert_eq!(q.len("s"), 0);
    }
    #[tokio::test]
    async fn remove_clear_and_drop_do_not_cancel_running_turn() {
        let q = PromptQueues::default();
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let running = q.enqueue("s", "first").unwrap().begin(lock.clone()).await.unwrap();
        let a = q.enqueue("s", "second").unwrap();
        let b = q.enqueue("s", "third").unwrap();
        assert!(q.remove("s", a.id()));
        assert!(a.begin(lock.clone()).await.is_none());
        assert_eq!(q.clear("s"), 1);
        assert!(b.begin(lock.clone()).await.is_none());
        assert!(lock.try_lock().is_err());
        drop(running);
        assert!(lock.try_lock().is_ok());
        let _pending: Vec<_> = (0..LIMIT).map(|_| q.enqueue("s", "bound").unwrap()).collect();
        assert!(q.enqueue("s", "overflow").is_err());
        assert_eq!(q.clear("s"), LIMIT);
    }
}
