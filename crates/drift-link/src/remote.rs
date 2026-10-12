//! [`RemoteLink`]: an [`AgentLink`] whose agent runs in the connecting user's worker.
//!
//! `acp_ws` calls `open(owner)` for every admitted browser connection. Here that finds the worker
//! the supervisor holds for `owner`, asks it to dial a data socket, and then pipes the ACP lines
//! between the browser and that socket. Nothing in the conversation is parsed by the link itself;
//! a [`FrameFilter`] given to [`RemoteLink::with_filter`] may judge each line, and the link carries
//! out its verdicts.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use drift_core::agent_link::{AgentLink, LineSink, LineStream, LinkConnection, LinkError};
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::audit::{AuditEvent, Outcome};
use crate::filter::{DownVerdict, FrameFilter, UpVerdict, Violation};
use crate::protocol::LinkTimings;
use crate::pump::{PumpEnd, pump};
use crate::supervisor::{OpenError, ServerWs, Supervisor, UserId};
use crate::ws_io::ws_into_lines;

/// Routes each browser connection to its owner's worker.
#[derive(Clone)]
pub struct RemoteLink {
    supervisor: Supervisor,
    filter: Option<Arc<dyn FrameFilter>>,
}

impl RemoteLink {
    pub fn new(supervisor: Supervisor) -> Self {
        Self { supervisor, filter: None }
    }

    /// A link whose every connection is judged by `filter`.
    pub fn with_filter(supervisor: Supervisor, filter: Arc<dyn FrameFilter>) -> Self {
        Self { supervisor, filter: Some(filter) }
    }
}

#[async_trait]
impl AgentLink for RemoteLink {
    async fn open(&self, owner: Option<&str>) -> Result<Box<dyn LinkConnection>, LinkError> {
        // A connection with no authenticated owner has no worker to go to. Guessing one - say, "the
        // only worker" - would hand an anonymous browser somebody's agent.
        let audit = self.supervisor.audit();
        let Some(owner) = owner else {
            audit
                .record(AuditEvent::ConnectionRefused { user: None, why: "no authenticated user" });
            return Err(LinkError::Unavailable("this connection has no authenticated user".into()));
        };
        let user = UserId(owner.to_string());
        let (ws, dead) = match self.supervisor.open_channel(&user).await {
            Ok(opened) => opened,
            Err(e) => {
                let (why, message) = match e {
                    OpenError::NoWorker => ("no worker running", "your workspace is not running"),
                    OpenError::Timeout => {
                        ("worker did not attach in time", "your workspace did not start in time")
                    }
                    OpenError::WorkerGone => (
                        "worker went away while connecting",
                        "your workspace went away while connecting",
                    ),
                    OpenError::TooManyPending => (
                        "too many connections starting",
                        "too many connections are starting; try again",
                    ),
                };
                audit.record(AuditEvent::ConnectionRefused { user: Some(user.0.clone()), why });
                return Err(LinkError::Unavailable(message.into()));
            }
        };
        audit.record(AuditEvent::ConnectionOpened { user: user.0.clone() });
        Ok(Box::new(RemoteConnection {
            ws: Some(ws),
            dead,
            timings: self.supervisor.timings(),
            stop: CancellationToken::new(),
            supervisor: self.supervisor.clone(),
            user,
            filter: self.filter.clone(),
        }))
    }
}

struct RemoteConnection {
    ws: Option<ServerWs>,
    /// Cancelled when the worker dies, which ends this connection with it.
    dead: CancellationToken,
    timings: LinkTimings,
    /// Cancelled by `close` so a `run` still in flight stops.
    stop: CancellationToken,
    supervisor: Supervisor,
    user: UserId,
    filter: Option<Arc<dyn FrameFilter>>,
}

/// Replies a filter produces wait here for the browser-bound pump. Bounded, so a browser that
/// floods refused requests is slowed to the pace it drains replies instead of growing memory.
const REPLY_QUEUE: usize = 64;

/// The first violation either direction reported.
#[derive(Default)]
struct ViolationSlot {
    token: CancellationToken,
    first: Mutex<Option<Violation>>,
}

impl ViolationSlot {
    fn set(&self, v: Violation) {
        let mut first = self.first.lock().unwrap_or_else(|p| p.into_inner());
        if first.is_none() {
            *first = Some(v);
        }
        drop(first);
        self.token.cancel();
    }

    fn take(&self) -> Option<Violation> {
        self.first.lock().unwrap_or_else(|p| p.into_inner()).take()
    }
}

/// Merges `replies` into `down`, ending when `down` ends - not when the reply channel does, which
/// stays open as long as the browser-bound half is alive. Replies already queued when `down` ends
/// are still delivered.
fn merge_replies(down: LineStream, replies: mpsc::Receiver<String>) -> LineStream {
    struct State {
        down: LineStream,
        replies: Option<mpsc::Receiver<String>>,
    }
    Box::pin(futures::stream::unfold(State { down, replies: Some(replies) }, |mut st| async move {
        loop {
            let Some(rx) = st.replies.as_mut() else {
                return st.down.next().await.map(|item| (item, st));
            };
            tokio::select! {
                biased;
                item = st.down.next() => {
                    return match item {
                        Some(item) => Some((item, st)),
                        None => {
                            // The worker is done; flush any replies already waiting.
                            rx.try_recv().ok().map(|r| (Ok(r), st))
                        }
                    };
                }
                reply = rx.recv() => match reply {
                    Some(r) => return Some((Ok(r), st)),
                    // Every sender is gone: only the worker's lines remain.
                    None => st.replies = None,
                },
            }
        }
    }))
}

/// Puts `filter` between the browser and the worker. Returns the lines to send to the worker and
/// the lines to send to the browser.
fn apply_filter(
    from_browser: LineStream,
    from_worker: LineStream,
    filter: Arc<dyn FrameFilter>,
    user: &str,
    slot: &Arc<ViolationSlot>,
    audit: Arc<dyn crate::audit::AuditSink>,
) -> (LineStream, LineStream) {
    let (reply_tx, reply_rx) = mpsc::channel::<String>(REPLY_QUEUE);

    let (f, u, s, a) =
        (Arc::clone(&filter), user.to_string(), Arc::clone(slot), Arc::clone(&audit));
    let up = from_browser.filter_map(move |item| {
        let (f, u, s, tx, a) =
            (Arc::clone(&f), u.clone(), Arc::clone(&s), reply_tx.clone(), Arc::clone(&a));
        async move {
            let line = match item {
                Ok(line) => line,
                Err(e) => return Some(Err(e)),
            };
            match f.judge_up(&u, line) {
                UpVerdict::Forward(line) => Some(Ok(line)),
                UpVerdict::Reply(lines) => {
                    for line in lines {
                        if tx.send(line).await.is_err() {
                            break;
                        }
                    }
                    None
                }
                UpVerdict::Refused { reply, method, reason } => {
                    a.record(AuditEvent::RequestRefused { user: u.clone(), method, reason });
                    for line in reply {
                        if tx.send(line).await.is_err() {
                            break;
                        }
                    }
                    None
                }
                UpVerdict::Drop => None,
                UpVerdict::Violation(v) => {
                    s.set(v);
                    None
                }
            }
        }
    });

    let (f, u, s) = (filter, user.to_string(), Arc::clone(slot));
    let down = from_worker.filter_map(move |item| {
        let (f, u, s) = (Arc::clone(&f), u.clone(), Arc::clone(&s));
        async move {
            let line = match item {
                Ok(line) => line,
                Err(e) => return Some(Err(e)),
            };
            match f.judge_down(&u, line) {
                DownVerdict::Forward(line) => Some(Ok(line)),
                DownVerdict::Drop => None,
                DownVerdict::Violation(v) => {
                    s.set(v);
                    None
                }
            }
        }
    });
    (Box::pin(up), merge_replies(Box::pin(down), reply_rx))
}

#[async_trait]
impl LinkConnection for RemoteConnection {
    async fn run(&mut self, outgoing: LineSink, incoming: LineStream) -> Result<(), LinkError> {
        let started = std::time::Instant::now();
        let (result, outcome) = self.serve(outgoing, incoming).await;
        // Recorded here, once, so every way `serve` can end is audited and none twice.
        self.supervisor.audit().record(AuditEvent::ConnectionEnded {
            user: self.user.0.clone(),
            outcome,
            duration: started.elapsed(),
        });
        result
    }

    async fn close(self: Box<Self>) {
        self.stop.cancel();
        // Dropping `ws` (if `run` never took it) closes the worker's socket, which is what tells
        // the worker its connection is over.
    }
}

impl RemoteConnection {
    /// Serves the connection and says how it ended, as a [`Result`] for the caller and an
    /// [`Outcome`] for the audit trail. The outcome comes from which side failed, never from the
    /// wording of an error message.
    async fn serve(
        &mut self,
        outgoing: LineSink,
        incoming: LineStream,
    ) -> (Result<(), LinkError>, Outcome) {
        let Some(ws) = self.ws.take() else {
            let e = LinkError::Transport("this connection was already run".into());
            return (Err(e), Outcome::Error);
        };
        let (to_worker, from_worker) = ws_into_lines(ws);
        let t = self.timings;

        let slot = Arc::new(ViolationSlot::default());
        let (incoming, from_worker) = match &self.filter {
            Some(filter) => apply_filter(
                incoming,
                from_worker,
                Arc::clone(filter),
                &self.user.0,
                &slot,
                Arc::clone(self.supervisor.audit()),
            ),
            None => (incoming, from_worker),
        };

        // browser -> worker, worker -> browser. Either side ending ends the conversation: the
        // other direction is then pointless, and holding the worker's socket open would pin its
        // channel.
        let up = pump(incoming, to_worker, t);
        let down = pump(from_worker, outgoing, t);
        tokio::pin!(up, down);
        // Give the surviving direction a moment to flush what the finished one already produced (a
        // final reply right before the worker closed), then stop. Only the pump that has not
        // completed is awaited again.
        let grace = t.write_timeout.min(std::time::Duration::from_secs(2));
        enum Side {
            BrowserToWorker,
            WorkerToBrowser,
        }
        let (first, side) = tokio::select! {
            r = &mut up => {
                let _ = tokio::time::timeout(grace, &mut down).await;
                (r, Side::BrowserToWorker)
            }
            r = &mut down => {
                let _ = tokio::time::timeout(grace, &mut up).await;
                (r, Side::WorkerToBrowser)
            }
            () = self.dead.cancelled() => {
                let e = LinkError::Transport("the worker went away".into());
                return (Err(e), Outcome::WorkerGone);
            }
            () = self.stop.cancelled() => return (Ok(()), Outcome::Closed),
            () = slot.token.cancelled() => {
                let v = slot.take().unwrap_or(Violation { reason: "policy violation".into(), stop_worker: false });
                self.supervisor.audit().record(AuditEvent::Violation {
                    user: self.user.0.clone(),
                    reason: v.reason.clone(),
                    stop_worker: v.stop_worker,
                });
                if v.stop_worker {
                    self.supervisor.request_shutdown(&self.user);
                }
                let e = LinkError::Transport(format!("policy violation: {}", v.reason));
                return (Err(e), Outcome::Violation);
            }
        };
        // Which end broke decides who is to blame: the browser-to-worker pump reads the browser and
        // writes the worker, the other pump the reverse.
        let outcome = match (&first, &side) {
            (PumpEnd::Closed, _) => Outcome::Closed,
            (PumpEnd::SourceFailed(_), Side::BrowserToWorker)
            | (PumpEnd::SinkFailed(_), Side::WorkerToBrowser)
            | (PumpEnd::Stalled | PumpEnd::Overflow, Side::WorkerToBrowser) => {
                Outcome::BrowserDropped
            }
            (PumpEnd::SourceFailed(_), Side::WorkerToBrowser)
            | (PumpEnd::SinkFailed(_), Side::BrowserToWorker)
            | (PumpEnd::Stalled | PumpEnd::Overflow, Side::BrowserToWorker) => Outcome::WorkerGone,
        };
        let which = match side {
            Side::BrowserToWorker => "browser to worker",
            Side::WorkerToBrowser => "worker to browser",
        };
        (first.into_result(which).map_err(LinkError::Transport), outcome)
    }
}
