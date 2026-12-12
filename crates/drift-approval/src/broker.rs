//! The broker: who is attached, which approvals are open, who may answer.

use crate::{ApprovalId, AskMode, Channel, ChannelId, Outcome, Withdrawal};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Who a channel belongs to. `None` is the principal for transports without
/// login (stdio, or a WebSocket served without `web-auth`): every such channel
/// is the same person as far as the broker can tell, which is exactly how they
/// were treated before there was any notion of an owner.
pub type Owner = Option<String>;

/// How long to keep a blocking approval alive with nobody to ask, so a browser
/// reload can reconnect and answer.
const DEFAULT_GRACE: Duration = Duration::from_secs(60);

/// How long to wait, once every recipient is gone but some eligible channel is
/// still attached, before concluding those channels failed rather than left.
///
/// A closing connection fails its pending request and is detached a moment
/// later; deciding in between would mistake "the user is reloading" for "this
/// client cannot answer" and deny at once. A channel that is still attached
/// after this long really did fail, and waiting longer would only stall a turn
/// for a client that will never reply.
const DEFAULT_SETTLE: Duration = Duration::from_millis(250);

struct Attachment<R, A> {
    id: ChannelId,
    owner: Owner,
    channel: Arc<dyn Channel<R, A>>,
}

struct Pending<R, A> {
    id: ApprovalId,
    request: R,
    mode: AskMode,
    /// Every channel this approval was ever sent to. Only these may answer.
    asked: HashSet<ChannelId>,
    /// The subset that can still answer (not disconnected, not failed).
    recipients: HashSet<ChannelId>,
    tx: Option<oneshot::Sender<Outcome<A>>>,
    wake: Arc<Notify>,
    /// Cancelled when the approval ends, however it ends, so deliveries still
    /// waiting on a channel stop instead of lingering for the connection's life.
    done: CancellationToken,
}

struct SessionState<R, A> {
    /// Fixed by the first channel to attach; never reassigned.
    owner: Option<Owner>,
    channels: Vec<Attachment<R, A>>,
    pending: Vec<Pending<R, A>>,
}

impl<R, A> Default for SessionState<R, A> {
    fn default() -> Self {
        Self { owner: None, channels: Vec::new(), pending: Vec::new() }
    }
}

impl<R, A> SessionState<R, A> {
    fn eligible(&self) -> impl Iterator<Item = &Attachment<R, A>> {
        let owner = self.owner.clone();
        self.channels.iter().filter(move |c| owner.as_ref() == Some(&c.owner))
    }

    fn position(&self, id: &ApprovalId) -> Option<usize> {
        self.pending.iter().position(|p| &p.id == id)
    }

    /// The still-attached channels among `asked`, for withdrawal notices.
    fn asked_attached(
        &self,
        asked: &HashSet<ChannelId>,
        except: Option<ChannelId>,
    ) -> Vec<Arc<dyn Channel<R, A>>> {
        self.channels
            .iter()
            .filter(|c| asked.contains(&c.id) && Some(c.id) != except)
            .map(|c| Arc::clone(&c.channel))
            .collect()
    }
}

struct Shared<R, A> {
    inner: Mutex<HashMap<String, SessionState<R, A>>>,
    next_approval: AtomicU64,
    grace_ms: AtomicU64,
    settle_ms: AtomicU64,
}

/// What attaching a channel to a session came to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Attached {
    /// The channel belongs to the session's owner and will be asked.
    Owner,
    /// The session belongs to someone else. The channel is recorded (so it can
    /// be detached later) but is never sent, and cannot answer, an approval.
    Foreign,
}

/// Broadcasts approvals to the owner's channels and keeps the bookkeeping.
/// Cheap to clone; every clone shares the same state.
pub struct ApprovalBroker<R, A> {
    shared: Arc<Shared<R, A>>,
}

impl<R, A> Clone for ApprovalBroker<R, A> {
    fn clone(&self) -> Self {
        Self { shared: Arc::clone(&self.shared) }
    }
}

impl<R, A> Default for ApprovalBroker<R, A>
where
    R: Clone + Send + Sync + 'static,
    A: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new(DEFAULT_GRACE)
    }
}

enum Decision {
    /// The approval is no longer pending: its outcome is already decided.
    Resolved,
    GiveUp,
    Wait(Option<Instant>),
}

impl<R, A> ApprovalBroker<R, A>
where
    R: Clone + Send + Sync + 'static,
    A: Clone + Send + Sync + 'static,
{
    pub fn new(grace: Duration) -> Self {
        Self {
            shared: Arc::new(Shared {
                inner: Mutex::new(HashMap::new()),
                next_approval: AtomicU64::new(1),
                grace_ms: AtomicU64::new(millis(grace)),
                settle_ms: AtomicU64::new(millis(DEFAULT_SETTLE)),
            }),
        }
    }

    /// Changes how long an unanswered blocking approval waits for a channel to
    /// (re)attach. Takes effect for approvals already waiting too.
    pub fn set_grace(&self, grace: Duration) {
        self.shared.grace_ms.store(millis(grace), Ordering::Relaxed);
    }

    /// Overrides the settle delay (see [`DEFAULT_SETTLE`]); mainly for tests.
    pub fn set_settle(&self, settle: Duration) {
        self.shared.settle_ms.store(millis(settle), Ordering::Relaxed);
    }

    fn grace(&self) -> Duration {
        Duration::from_millis(self.shared.grace_ms.load(Ordering::Relaxed))
    }

    fn settle(&self) -> Duration {
        Duration::from_millis(self.shared.settle_ms.load(Ordering::Relaxed))
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, SessionState<R, A>>> {
        self.shared.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The owner of `session`, if any channel has claimed it.
    pub fn owner_of(&self, session: &str) -> Option<Owner> {
        self.lock().get(session).and_then(|s| s.owner.clone())
    }

    /// True when at least one channel that may answer for `session` is
    /// attached right now.
    pub fn has_eligible(&self, session: &str) -> bool {
        self.lock().get(session).is_some_and(|s| s.eligible().next().is_some())
    }

    /// Approvals currently open on `session`.
    pub fn pending_count(&self, session: &str) -> usize {
        self.lock().get(session).map_or(0, |s| s.pending.len())
    }

    /// Fixes `session`'s owner without attaching anything, if nobody has yet.
    ///
    /// Called when a session is created, so the creator owns it from that
    /// moment. Leaving it to the first channel that happens to attach would let
    /// another user claim a session in the gap between its creation and its
    /// creator's first prompt. Returns whether `owner` is (now) the owner.
    pub fn claim(&self, session: &str, owner: &Owner) -> bool {
        let mut map = self.lock();
        let state = map.entry(session.to_string()).or_default();
        state.owner.get_or_insert_with(|| owner.clone()) == owner
    }

    /// Forgets everything about `session` (it was deleted). Open approvals are
    /// withdrawn first so no channel is left holding a dialog for it.
    pub fn forget(&self, session: &str) {
        let ids: Vec<ApprovalId> = self
            .lock()
            .get(session)
            .map(|s| s.pending.iter().map(|p| p.id.clone()).collect())
            .unwrap_or_default();
        for id in ids {
            self.end(session, &id, &Withdrawal::Cancelled);
        }
        self.lock().remove(session);
    }

    /// Records `channel` as attached to `session`.
    ///
    /// The first channel to attach claims the session for its owner. Attaching
    /// again with the same `id` only refreshes the handle -- a connection
    /// registers itself on every prompt it sends -- and never re-sends anything.
    /// An owner's channel that attaches while blocking approvals are open is
    /// sent each of them, which is how a reloaded browser finds the question
    /// that was waiting for it.
    pub fn attach(
        &self,
        session: &str,
        id: ChannelId,
        owner: Owner,
        channel: Arc<dyn Channel<R, A>>,
    ) -> Attached {
        let mut replays: Vec<(ApprovalId, R, CancellationToken)> = Vec::new();
        let outcome = {
            let mut map = self.lock();
            let state = map.entry(session.to_string()).or_default();
            if state.owner.is_none() {
                state.owner = Some(owner.clone());
            }
            let is_owner = state.owner.as_ref() == Some(&owner);
            state.channels.retain(|c| c.id != id);
            state.channels.push(Attachment { id, owner, channel: Arc::clone(&channel) });
            if is_owner {
                for p in state.pending.iter_mut().filter(|p| p.mode == AskMode::Blocking) {
                    if p.asked.insert(id) {
                        p.recipients.insert(id);
                        p.wake.notify_one();
                        replays.push((p.id.clone(), p.request.clone(), p.done.clone()));
                    }
                }
                Attached::Owner
            } else {
                warn!("channel {id:?} attached to session {session} owned by someone else");
                Attached::Foreign
            }
        };
        for (approval, request, done) in replays {
            self.deliver(session, approval, id, Arc::clone(&channel), request, done);
        }
        outcome
    }

    /// Removes `id` from every session and from every approval it could still
    /// answer. Approvals left with nobody to ask start their grace period.
    pub fn detach(&self, id: ChannelId) {
        let mut map = self.lock();
        for state in map.values_mut() {
            state.channels.retain(|c| c.id != id);
            for p in &mut state.pending {
                if p.recipients.remove(&id) {
                    p.wake.notify_one();
                }
            }
        }
    }

    /// Detach this channel from just one session, leaving its other
    /// subscriptions and approvals alone.
    pub fn detach_session(&self, session: &str, id: ChannelId) {
        let mut map = self.lock();
        if let Some(state) = map.get_mut(session) {
            state.channels.retain(|c| c.id != id);
            for p in &mut state.pending {
                if p.recipients.remove(&id) {
                    p.wake.notify_one();
                }
            }
        }
    }

    /// Asks the owner's channels and returns the first answer.
    ///
    /// Dropping the returned future (the turn was cancelled) withdraws the
    /// request from every channel it was sent to.
    pub async fn ask(&self, session: &str, request: R, mode: AskMode) -> Outcome<A> {
        let (id, mut rx, wake, done, deliveries) = self.open(session, request.clone(), mode);
        let mut guard = CancelGuard {
            broker: self.clone(),
            session: session.to_string(),
            id: id.clone(),
            armed: true,
        };
        for (channel_id, channel) in deliveries {
            self.deliver(session, id.clone(), channel_id, channel, request.clone(), done.clone());
        }

        let mut empty_since: Option<Instant> = None;
        let outcome = loop {
            match self.evaluate(session, &id, mode, &mut empty_since) {
                Decision::Resolved => break rx.await.unwrap_or(Outcome::NoChannel),
                Decision::GiveUp => {
                    if !self.give_up(session, &id) {
                        break rx.await.unwrap_or(Outcome::NoChannel);
                    }
                    break Outcome::NoChannel;
                }
                Decision::Wait(deadline) => {
                    tokio::select! {
                        out = &mut rx => break out.unwrap_or(Outcome::NoChannel),
                        () = wake.notified() => {}
                        () = sleep_until_opt(deadline) => {}
                    }
                }
            }
        };
        guard.armed = false;
        outcome
    }

    #[allow(clippy::type_complexity)]
    fn open(
        &self,
        session: &str,
        request: R,
        mode: AskMode,
    ) -> (
        ApprovalId,
        oneshot::Receiver<Outcome<A>>,
        Arc<Notify>,
        CancellationToken,
        Vec<(ChannelId, Arc<dyn Channel<R, A>>)>,
    ) {
        let id =
            ApprovalId::from_counter(self.shared.next_approval.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        let wake = Arc::new(Notify::new());
        let done = CancellationToken::new();
        let mut map = self.lock();
        let state = map.entry(session.to_string()).or_default();
        let deliveries: Vec<_> = state.eligible().map(|c| (c.id, Arc::clone(&c.channel))).collect();
        let ids: HashSet<ChannelId> = deliveries.iter().map(|(i, _)| *i).collect();
        state.pending.push(Pending {
            id: id.clone(),
            request,
            mode,
            asked: ids.clone(),
            recipients: ids,
            tx: Some(tx),
            wake: Arc::clone(&wake),
            done: done.clone(),
        });
        (id, rx, wake, done, deliveries)
    }

    fn deliver(
        &self,
        session: &str,
        approval: ApprovalId,
        channel_id: ChannelId,
        channel: Arc<dyn Channel<R, A>>,
        request: R,
        done: CancellationToken,
    ) {
        let this = self.clone();
        let session = session.to_string();
        tokio::spawn(async move {
            // Racing against `done` drops the channel's pending request the
            // moment the approval is decided or withdrawn, instead of leaving a
            // task parked on a client that was told to stand down.
            let reply = tokio::select! {
                () = done.cancelled() => return,
                reply = channel.ask(&session, approval.clone(), request) => reply,
            };
            match reply {
                Some(answer) => this.resolve(&session, &approval, channel_id, answer),
                None => this.channel_gone(&session, &approval, channel_id),
            }
        });
    }

    /// Accepts `answer` from `from` if the approval is still open and `from`
    /// was asked. The check and the transition share one lock, so of any
    /// number of simultaneous answers exactly one is taken.
    pub(crate) fn resolve(&self, session: &str, approval: &ApprovalId, from: ChannelId, answer: A) {
        let taken = {
            let mut map = self.lock();
            let Some(state) = map.get_mut(session) else { return };
            let Some(idx) = state.position(approval) else {
                debug!("late answer for {approval} discarded");
                return;
            };
            if !state.pending[idx].asked.contains(&from) {
                warn!("answer for {approval} from {from:?}, which was never asked; ignored");
                return;
            }
            let mut p = state.pending.remove(idx);
            p.done.cancel();
            let others = state.asked_attached(&p.asked, Some(from));
            (p.tx.take(), others)
        };
        let (tx, others) = taken;
        if let Some(tx) = tx {
            let _ = tx.send(Outcome::Answered(answer.clone()));
        }
        for channel in others {
            channel.withdraw(session, approval, &Withdrawal::Answered(answer.clone()));
        }
    }

    /// A channel could not deliver or its reply never came.
    fn channel_gone(&self, session: &str, approval: &ApprovalId, id: ChannelId) {
        let mut map = self.lock();
        if let Some(state) = map.get_mut(session)
            && let Some(idx) = state.position(approval)
            && state.pending[idx].recipients.remove(&id)
        {
            state.pending[idx].wake.notify_one();
        }
    }

    fn evaluate(
        &self,
        session: &str,
        approval: &ApprovalId,
        mode: AskMode,
        empty_since: &mut Option<Instant>,
    ) -> Decision {
        let map = self.lock();
        let Some(state) = map.get(session) else { return Decision::Resolved };
        let Some(idx) = state.position(approval) else { return Decision::Resolved };
        if !state.pending[idx].recipients.is_empty() {
            *empty_since = None;
            return Decision::Wait(None);
        }
        if mode == AskMode::Informational {
            return Decision::GiveUp;
        }
        let now = Instant::now();
        let since = *empty_since.get_or_insert(now);
        let limit = if state.eligible().next().is_some() { self.settle() } else { self.grace() };
        let deadline = since + limit;
        if now >= deadline { Decision::GiveUp } else { Decision::Wait(Some(deadline)) }
    }

    /// Ends `approval` with no answer. Returns false if it had already been
    /// decided in the meantime.
    fn give_up(&self, session: &str, approval: &ApprovalId) -> bool {
        self.end(session, approval, &Withdrawal::NoChannel)
    }

    fn cancel(&self, session: &str, approval: &ApprovalId) {
        self.end(session, approval, &Withdrawal::Cancelled);
    }

    fn end(&self, session: &str, approval: &ApprovalId, reason: &Withdrawal<A>) -> bool {
        let targets = {
            let mut map = self.lock();
            let Some(state) = map.get_mut(session) else { return false };
            let Some(idx) = state.position(approval) else { return false };
            let p = state.pending.remove(idx);
            p.done.cancel();
            state.asked_attached(&p.asked, None)
        };
        for channel in targets {
            channel.withdraw(session, approval, reason);
        }
        true
    }
}

/// Withdraws an approval everywhere if its `ask` future is dropped unfinished.
struct CancelGuard<R, A>
where
    R: Clone + Send + Sync + 'static,
    A: Clone + Send + Sync + 'static,
{
    broker: ApprovalBroker<R, A>,
    session: String,
    id: ApprovalId,
    armed: bool,
}

impl<R, A> Drop for CancelGuard<R, A>
where
    R: Clone + Send + Sync + 'static,
    A: Clone + Send + Sync + 'static,
{
    fn drop(&mut self) {
        if self.armed {
            self.broker.cancel(&self.session, &self.id);
        }
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending::<()>().await,
    }
}
