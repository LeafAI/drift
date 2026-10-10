//! [`RemoteLink`]: an [`AgentLink`] whose agent runs in the connecting user's worker.
//!
//! `acp_ws` calls `open(owner)` for every admitted browser connection. Here that finds the worker
//! the supervisor holds for `owner`, asks it to dial a data socket, and then pipes the ACP lines
//! between the browser and that socket, byte for byte. Nothing in the conversation is parsed.

use async_trait::async_trait;
use drift_core::agent_link::{AgentLink, LineSink, LineStream, LinkConnection, LinkError};
use tokio_util::sync::CancellationToken;

use crate::protocol::LinkTimings;
use crate::pump::{PumpEnd, pump};
use crate::supervisor::{OpenError, ServerWs, Supervisor, UserId};
use crate::ws_io::ws_into_lines;

/// Routes each browser connection to its owner's worker.
#[derive(Clone)]
pub struct RemoteLink {
    supervisor: Supervisor,
}

impl RemoteLink {
    pub fn new(supervisor: Supervisor) -> Self {
        Self { supervisor }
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
