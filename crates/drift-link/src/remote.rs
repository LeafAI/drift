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
use tracing::warn;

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
        let Some(owner) = owner else {
            return Err(LinkError::Unavailable("this connection has no authenticated user".into()));
        };
        let user = UserId(owner.to_string());
        let (ws, dead) = self.supervisor.open_channel(&user).await.map_err(|e| match e {
            OpenError::NoWorker => LinkError::Unavailable("your workspace is not running".into()),
            OpenError::Timeout => {
                LinkError::Unavailable("your workspace did not start in time".into())
            }
            OpenError::WorkerGone => {
                LinkError::Unavailable("your workspace went away while connecting".into())
            }
            OpenError::TooManyPending => {
                LinkError::Unavailable("too many connections are starting; try again".into())
            }
        })?;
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
) -> (LineStream, LineStream) {
    let (reply_tx, reply_rx) = mpsc::channel::<String>(REPLY_QUEUE);

    let (f, u, s) = (Arc::clone(&filter), user.to_string(), Arc::clone(slot));
    let up = from_browser.filter_map(move |item| {
        let (f, u, s, tx) = (Arc::clone(&f), u.clone(), Arc::clone(&s), reply_tx.clone());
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
        let ws = self
            .ws
            .take()
            .ok_or_else(|| LinkError::Transport("this connection was already run".into()))?;
        let (to_worker, from_worker) = ws_into_lines(ws);
        let t = self.timings;

        let slot = Arc::new(ViolationSlot::default());
        let (incoming, from_worker) = match &self.filter {
            Some(filter) => {
                apply_filter(incoming, from_worker, Arc::clone(filter), &self.user.0, &slot)
            }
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
        let (first, which) = tokio::select! {
            r = &mut up => {
                let _ = tokio::time::timeout(grace, &mut down).await;
                (r, "browser to worker")
            }
            r = &mut down => {
                let _ = tokio::time::timeout(grace, &mut up).await;
                (r, "worker to browser")
            }
            () = self.dead.cancelled() => return Err(LinkError::Transport("the worker went away".into())),
            () = self.stop.cancelled() => return Ok(()),
            () = slot.token.cancelled() => {
                let v = slot.take().unwrap_or(Violation { reason: "policy violation".into(), stop_worker: false });
                warn!(target: "drift::audit", user = %self.user.0, stop_worker = v.stop_worker, "connection ended: {}", v.reason);
                if v.stop_worker {
                    self.supervisor.request_shutdown(&self.user);
                }
                return Err(LinkError::Transport(format!("policy violation: {}", v.reason)));
            }
        };
        match first {
            PumpEnd::Closed => Ok(()),
            other => other.into_result(which).map_err(LinkError::Transport),
        }
    }

    async fn close(self: Box<Self>) {
        self.stop.cancel();
        // Dropping `ws` (if `run` never took it) closes the worker's socket, which is what tells
        // the worker its connection is over.
    }
}
