//! Runs one connection's requests side by side, except that requests for the
//! same session run in the order they arrived.
//!
//! The connection's dispatch loop reads one frame at a time and must not wait
//! for anything: whatever a handler waits for there (a closing session's hook,
//! an MCP server starting, a turn letting go of its session) every other
//! session's requests wait for too. So the loop only puts a request in its
//! session's lane, and the work runs beside it.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use drift_core::agent_link::AuthorizationExpiry;
use tokio::sync::watch;

/// Lanes for requests that name no session. A NUL cannot occur in a session id.
pub(crate) const NEW_SESSION_LANE: &str = "\0new";
pub(crate) const LIST_LANE: &str = "\0list";
pub(crate) const OTHER_LANE: &str = "\0other";

/// One connection's lanes. Places are taken from the dispatch loop, which is
/// what puts them in arrival order.
#[derive(Clone, Default)]
pub(crate) struct SessionLanes {
    state: Arc<Mutex<LaneState>>,
    /// Resolves when the login that admitted the connection ends. `None`: it has none.
    expiry: Option<AuthorizationExpiry>,
}

#[derive(Default)]
struct LaneState {
    next_serial: u64,
    /// The newest place taken in each lane that is in use.
    newest: HashMap<String, Place>,
}

struct Place {
    serial: u64,
    /// Closes when the request holding this place is done, however it ends.
    done: watch::Receiver<()>,
}

/// A request's place in its lane. The lane moves on when this is dropped.
pub(crate) struct LaneTurn {
    lanes: SessionLanes,
    lane: String,
    serial: u64,
    previous: Option<watch::Receiver<()>>,
    _done: watch::Sender<()>,
}

impl SessionLanes {
    pub(crate) fn new(expiry: Option<AuthorizationExpiry>) -> Self {
        Self { state: Arc::default(), expiry }
    }

    /// Takes the next place in `lane`.
    pub(crate) fn enter(&self, lane: &str) -> LaneTurn {
        let (done_tx, done_rx) = watch::channel(());
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.next_serial += 1;
        let serial = state.next_serial;
        let previous = state
            .newest
            .insert(lane.to_string(), Place { serial, done: done_rx })
            .map(|place| place.done);
        LaneTurn { lanes: self.clone(), lane: lane.to_string(), serial, previous, _done: done_tx }
    }

    /// Runs `work` in `lane`, after everything put there before it.
    ///
    /// It is not tied to the connection: a request that was received is carried
    /// out even if the connection is lost, rather than stopped halfway (a
    /// session left half closed). Only the end of the login drops it.
    pub(crate) fn run(&self, lane: &str, work: impl Future<Output = ()> + Send + 'static) {
        let mut turn = self.enter(lane);
        let expiry = self.expiry.clone();
        tokio::spawn(async move {
            let in_turn = async {
                turn.reached().await;
                work.await;
            };
            match expiry {
                Some(expiry) => tokio::select! {
                    biased;
                    () = expiry => {}
                    () = in_turn => {}
                },
                None => in_turn.await,
            }
        });
    }

    /// Resolves once every lane is empty. Awaited when the peer stops sending,
    /// so that requests it had already sent are carried out.
    pub(crate) async fn idle(&self) {
        loop {
            let next = {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.newest.values().next().map(|place| place.done.clone())
            };
            match next {
                Some(done) => wait_until_closed(done).await,
                None => return,
            }
        }
    }
}

impl LaneTurn {
    /// Waits for the request that was ahead of this one.
    pub(crate) async fn reached(&mut self) {
        if let Some(previous) = self.previous.take() {
            wait_until_closed(previous).await;
        }
    }
}

impl Drop for LaneTurn {
    fn drop(&mut self) {
        // A place given up before its turn must not let the next one overtake
        // the request still running ahead of both.
        if let Some(previous) = self.previous.take()
            && previous.has_changed().is_ok()
        {
            let done = std::mem::replace(&mut self._done, watch::channel(()).0);
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let (lanes, lane, serial) = (self.lanes.clone(), self.lane.clone(), self.serial);
                runtime.spawn(async move {
                    wait_until_closed(previous).await;
                    lanes.forget(&lane, serial);
                    drop(done);
                });
                return;
            }
        }
        self.lanes.forget(&self.lane, self.serial);
    }
}

impl SessionLanes {
    fn forget(&self, lane: &str, serial: u64) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.newest.get(lane).is_some_and(|place| place.serial == serial) {
            state.newest.remove(lane);
        }
    }
}

/// Nothing is ever sent on these channels: the only event is the sender going away.
async fn wait_until_closed(mut done: watch::Receiver<()>) {
    while done.changed().await.is_ok() {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};

    /// Puts work in `lane` that reports `name` when it starts and then runs until released.
    fn held(
        lanes: &SessionLanes,
        lane: &str,
        name: &'static str,
        log: &mpsc::UnboundedSender<&'static str>,
    ) -> oneshot::Sender<()> {
        let (release, released) = oneshot::channel();
        let log = log.clone();
        lanes.run(lane, async move {
            let _ = log.send(name);
            let _ = released.await;
        });
        release
    }

    async fn next(log: &mut mpsc::UnboundedReceiver<&'static str>) -> &'static str {
        tokio::time::timeout(Duration::from_secs(5), log.recv()).await.expect("ran").unwrap()
    }

    async fn nothing_runs(log: &mut mpsc::UnboundedReceiver<&'static str>) {
        assert!(tokio::time::timeout(Duration::from_millis(50), log.recv()).await.is_err());
    }

    #[tokio::test]
    async fn one_lane_runs_in_order_and_does_not_hold_up_another() {
        let lanes = SessionLanes::default();
        let (tx, mut log) = mpsc::unbounded_channel();
        let first = held(&lanes, "a", "a1", &tx);
        assert_eq!(next(&mut log).await, "a1");
        let second = held(&lanes, "a", "a2", &tx);
        let _third = held(&lanes, "a", "a3", &tx);
        let _other = held(&lanes, "b", "b1", &tx);
        assert_eq!(next(&mut log).await, "b1", "another lane goes straight through");
        nothing_runs(&mut log).await;
        first.send(()).unwrap();
        assert_eq!(next(&mut log).await, "a2");
        nothing_runs(&mut log).await;
        second.send(()).unwrap();
        assert_eq!(next(&mut log).await, "a3");
    }

    #[tokio::test]
    async fn a_place_given_up_early_does_not_let_the_next_one_overtake() {
        let lanes = SessionLanes::default();
        let (tx, mut log) = mpsc::unbounded_channel();
        let first = held(&lanes, "a", "a1", &tx);
        assert_eq!(next(&mut log).await, "a1");
        drop(lanes.enter("a"));
        let _third = held(&lanes, "a", "a3", &tx);
        nothing_runs(&mut log).await;
        first.send(()).unwrap();
        assert_eq!(next(&mut log).await, "a3");
    }

    #[tokio::test]
    async fn work_that_panics_does_not_block_its_lane() {
        let lanes = SessionLanes::default();
        let (tx, mut log) = mpsc::unbounded_channel();
        lanes.run("a", async { panic!("expected by the test") });
        let _next = held(&lanes, "a", "after", &tx);
        assert_eq!(next(&mut log).await, "after");
    }

    #[tokio::test]
    async fn idle_waits_for_what_was_sent_and_leaves_nothing_behind() {
        let lanes = SessionLanes::default();
        lanes.idle().await;
        let (tx, mut log) = mpsc::unbounded_channel();
        let first = held(&lanes, "a", "a1", &tx);
        let second = held(&lanes, "a", "a2", &tx);
        let waiting = tokio::spawn({
            let lanes = lanes.clone();
            async move { lanes.idle().await }
        });
        assert_eq!(next(&mut log).await, "a1");
        first.send(()).unwrap();
        assert_eq!(next(&mut log).await, "a2");
        assert!(!waiting.is_finished());
        second.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), waiting).await.expect("idle").unwrap();
        assert!(lanes.state.lock().unwrap().newest.is_empty());
    }

    #[tokio::test]
    async fn the_login_ending_drops_what_is_running_and_what_is_waiting() {
        use futures::FutureExt;
        let (end_login, login_ended) = oneshot::channel::<()>();
        let lanes = SessionLanes::new(Some(login_ended.map(|_| ()).boxed().shared()));
        let (tx, mut log) = mpsc::unbounded_channel();
        let running = held(&lanes, "a", "a1", &tx);
        let _waiting = held(&lanes, "a", "a2", &tx);
        assert_eq!(next(&mut log).await, "a1");
        end_login.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), lanes.idle()).await.expect("all dropped");
        assert!(running.send(()).is_err(), "the running work was dropped");
        nothing_runs(&mut log).await;
    }
}
