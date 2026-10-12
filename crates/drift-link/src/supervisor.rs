//! The supervisor's side of the link: a TLS listener that workers dial.
//!
//! One port serves two kinds of upgrade, told apart by path (see [`crate::protocol`]):
//! * `/w/control` - a worker's long-lived control socket. Authenticated by the worker's secret; the
//!   secret identifies the worker's **user**, so nothing a worker sends can name another user.
//! * `/w/data/<channel>` - one browser connection's data socket. Accepted only for a channel this
//!   very worker was asked to open, and only once.
//!
//! The supervisor never parses ACP: data frames are passed through byte for byte.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{WebSocketStream, accept_hdr_async_with_config};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::audit::{AuditEvent, AuditSink, NoAudit};
use crate::protocol::{
    Busy, CONTROL_PATH, ChannelId, ControlMsg, DATA_PREFIX, LinkTimings, MAX_CONTROL_BYTES,
    MAX_PENDING_OPENS,
};
use crate::secret::SecretDigest;
use crate::tls::TlsError;
use crate::ws_io::ws_config;

/// A TLS WebSocket as the supervisor holds it.
pub(crate) type ServerWs = WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>;

/// Who a worker is, as established by its secret. Never taken from anything the worker sends.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserId(pub String);

/// Why a connection could not be opened to a user's worker.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OpenError {
    #[error("no worker is connected for this user")]
    NoWorker,
    #[error("the worker did not attach within the time allowed")]
    Timeout,
    #[error("the worker went away before attaching")]
    WorkerGone,
    #[error("too many connections are already opening for this user")]
    TooManyPending,
}

struct Waiting {
    /// The worker the channel was issued to; a data socket from any other worker is refused.
    worker: u64,
    tx: oneshot::Sender<ServerWs>,
}

struct WorkerEntry {
    /// Distinguishes this connection of the worker from a later reconnect of the same user.
    id: u64,
    control_tx: mpsc::Sender<ControlMsg>,
    busy: watch::Sender<Busy>,
    /// Cancelled when this worker is dead; every data connection it served is ended with it.
    dead: CancellationToken,
}

#[derive(Default)]
struct Registry {
    next_id: u64,
    /// secret digest -> user, provisioned by whoever creates workers.
    provisioned: Vec<(SecretDigest, UserId)>,
    workers: HashMap<UserId, WorkerEntry>,
    waiting: HashMap<ChannelId, Waiting>,
}

/// Shared state of a running supervisor endpoint.
#[derive(Clone)]
pub struct Supervisor {
    reg: Arc<Mutex<Registry>>,
    timings: LinkTimings,
    audit: Arc<dyn AuditSink>,
}

/// A running listener; dropping it (or calling [`ListenerHandle::stop`]) stops accepting.
pub struct ListenerHandle {
    pub local_addr: std::net::SocketAddr,
    stop: CancellationToken,
}

impl ListenerHandle {
    pub fn stop(&self) {
        self.stop.cancel();
    }
}
impl Drop for ListenerHandle {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Supervisor {
    pub fn new(timings: LinkTimings) -> Self {
        Self::with_audit(timings, Arc::new(NoAudit))
    }

    /// A supervisor that reports what happens to `audit`.
    pub fn with_audit(timings: LinkTimings, audit: Arc<dyn AuditSink>) -> Self {
        Self { reg: Arc::default(), timings, audit }
    }

    pub fn audit(&self) -> &Arc<dyn AuditSink> {
        &self.audit
    }

    pub fn timings(&self) -> LinkTimings {
        self.timings
    }

    /// Declares that whoever presents the secret with this digest is `user`'s worker. Provisioning a
    /// second secret for the same user replaces the first, and **ends the connection of a worker
    /// that authenticated with the old one**: a secret is rotated because it may have leaked, and
    /// leaving its holder connected would make the rotation do nothing until that worker happened
    /// to drop. Provisioning the digest the user already has changes nothing.
    pub fn provision(&self, user: UserId, digest: SecretDigest) {
        let mut r = lock(&self.reg);
        let unchanged = r.provisioned.iter().any(|(d, u)| *u == user && *d == digest);
        if unchanged {
            return;
        }
        r.provisioned.retain(|(_, u)| *u != user);
        r.provisioned.push((digest, user.clone()));
        if let Some(old_worker) = r.workers.remove(&user) {
            old_worker.dead.cancel();
        }
    }

    /// Forgets a user's secret and ends their worker's connection, if any.
    pub fn revoke(&self, user: &UserId) {
        let mut r = lock(&self.reg);
        r.provisioned.retain(|(_, u)| u != user);
        if let Some(w) = r.workers.remove(user) {
            w.dead.cancel();
        }
    }

    /// What the user's worker last reported it is busy with, or `None` when none is connected.
    pub fn busy(&self, user: &UserId) -> Option<Busy> {
        lock(&self.reg).workers.get(user).map(|w| *w.busy.borrow())
    }

    pub fn is_connected(&self, user: &UserId) -> bool {
        lock(&self.reg).workers.contains_key(user)
    }

    /// Tells the user's worker to shut down. `false` if none is connected.
    pub fn request_shutdown(&self, user: &UserId) -> bool {
        let tx = lock(&self.reg).workers.get(user).map(|w| w.control_tx.clone());
        tx.is_some_and(|tx| tx.try_send(ControlMsg::Shutdown).is_ok())
    }

    /// Asks `user`'s worker to open a data socket and returns it once it arrives, together with a
    /// token that is cancelled if the worker dies while it is in use.
    pub(crate) async fn open_channel(
        &self,
        user: &UserId,
    ) -> Result<(ServerWs, CancellationToken), OpenError> {
        let (channel, rx, control_tx, dead) = {
            let mut r = lock(&self.reg);
            let w = r.workers.get(user).ok_or(OpenError::NoWorker)?;
            let (control_tx, dead, worker) = (w.control_tx.clone(), w.dead.clone(), w.id);
            // The cap is per worker: one user opening tabs in a loop must not use up the room that
            // every other user's connections need.
            if r.waiting.values().filter(|x| x.worker == worker).count() >= MAX_PENDING_OPENS {
                return Err(OpenError::TooManyPending);
            }
            let channel = ChannelId::random();
            let (tx, rx) = oneshot::channel();
            r.waiting.insert(channel.clone(), Waiting { worker, tx });
            (channel, rx, control_tx, dead)
        };
        // From here the entry must go away however this future ends - including by being dropped
        // because the browser left while we were still waiting.
        let _forget = ForgetChannel { sup: self.clone(), channel: channel.clone() };
        if control_tx.send(ControlMsg::Open { channel: channel.clone() }).await.is_err() {
            return Err(OpenError::WorkerGone);
        }
        tokio::select! {
            got = timeout(self.timings.open_timeout, rx) => match got {
                Ok(Ok(ws)) => Ok((ws, dead)),
                Ok(Err(_)) => Err(OpenError::WorkerGone),
                Err(_) => Err(OpenError::Timeout),
            },
            () = dead.cancelled() => Err(OpenError::WorkerGone),
        }
    }

    /// How many channels have been requested from workers and not yet claimed.
    pub fn pending_opens(&self) -> usize {
        lock(&self.reg).waiting.len()
    }

    /// Starts accepting workers on `listener`.
    pub fn serve(&self, listener: TcpListener, acceptor: TlsAcceptor) -> ListenerHandle {
        let local_addr = listener.local_addr().unwrap_or_else(|_| ([0, 0, 0, 0], 0).into());
        let stop = CancellationToken::new();
        let (sup, stop2) = (self.clone(), stop.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = stop2.cancelled() => return,
                    accepted = listener.accept() => match accepted {
                        Ok((tcp, peer)) => {
                            let (sup, acceptor) = (sup.clone(), acceptor.clone());
                            tokio::spawn(async move { sup.handle(tcp, acceptor, peer).await });
                        }
                        Err(e) => {
                            // e.g. EMFILE: do not spin, and do not die.
                            warn!("worker link: accept failed: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            }
        });
        ListenerHandle { local_addr, stop }
    }

    async fn handle(&self, tcp: TcpStream, acceptor: TlsAcceptor, peer: std::net::SocketAddr) {
        let t = self.timings.handshake_timeout;
        let Ok(Ok(tls)) = timeout(t, acceptor.accept(tcp)).await else {
            debug!("worker link: TLS handshake from {peer} failed or timed out");
            return;
        };
        // The upgrade request is inspected inside the handshake callback, which runs before any
        // frame is exchanged: a refusal is an HTTP status, and nothing of a refused peer is ever
        // processed as WebSocket traffic.
        let verdict: Arc<Mutex<Option<Route>>> = Arc::default();
        let v2 = verdict.clone();
        let refused: Arc<Mutex<Option<StatusCode>>> = Arc::default();
        let r2 = refused.clone();
        let sup = self.clone();
        // The error type is fixed by tungstenite's `Callback` trait.
        #[allow(clippy::result_large_err)]
        let callback = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
            match sup.route(req) {
                Ok(route) => {
                    *lock(&v2) = Some(route);
                    Ok(resp)
                }
                Err(status) => {
                    *lock(&r2) = Some(status);
                    Err(refusal(status))
                }
            }
        };
        let ws = match timeout(t, accept_hdr_async_with_config(tls, callback, Some(ws_config())))
            .await
        {
            Ok(Ok(ws)) => ws,
            Ok(Err(e)) => {
                debug!("worker link: refused or failed handshake from {peer}: {e}");
                if let Some(status) = lock(&refused).take() {
                    self.audit.record(AuditEvent::WorkerRefused {
                        peer: peer.ip(),
                        status: status.as_u16(),
                    });
                }
                return;
            }
            Err(_) => return,
        };
        let Some(route) = lock(&verdict).take() else { return };
        match route {
            Route::Control { user } => self.run_control(ws, user).await,
            Route::Data { channel } => self.deliver_data(ws, channel),
        }
    }

    /// Decides what an upgrade request is, or why it is refused. Pure over the registry.
    fn route(&self, req: &Request) -> Result<Route, StatusCode> {
        let path = req.uri().path();
        let presented = SecretDigest::from_header(
            req.headers().get("authorization").and_then(|h| h.to_str().ok()),
        );
        // Authentication comes first, for every path: an unauthenticated peer learns nothing about
        // which paths or channels exist.
        let r = lock(&self.reg);
        let user = presented
            .as_ref()
            .and_then(|theirs| {
                // Check every provisioned digest (no early exit on the first match's position) so
                // timing does not reveal which entry matched.
                let mut found = None;
                for (digest, user) in &r.provisioned {
                    if digest.ct_eq(theirs) {
                        found = Some(user.clone());
                    }
                }
                found
            })
            .ok_or(StatusCode::UNAUTHORIZED)?;

        if path == CONTROL_PATH {
            return Ok(Route::Control { user });
        }
        if path.starts_with(DATA_PREFIX) {
            let channel = ChannelId::from_data_path(path).map_err(|_| StatusCode::NOT_FOUND)?;
            let worker = r.workers.get(&user).map(|w| w.id).ok_or(StatusCode::FORBIDDEN)?;
            // The channel must have been issued to THIS worker. Anything else - unknown, already
            // used, or issued to another user's worker - is the same refusal, so a worker cannot
            // probe for other users' channels.
            return match r.waiting.get(&channel) {
                Some(w) if w.worker == worker => Ok(Route::Data { channel }),
                _ => Err(StatusCode::FORBIDDEN),
            };
        }
        Err(StatusCode::NOT_FOUND)
    }

    fn deliver_data(&self, ws: ServerWs, channel: ChannelId) {
        // Claim the channel at the moment of delivery, not at the moment of routing: two sockets
        // can pass `route` for one channel, but only one can remove it from the table. That `route`
        // checked the channel belongs to this worker still holds here: ids are random and entries
        // are only ever removed, never replaced.
        let waiting = lock(&self.reg).waiting.remove(&channel);
        match waiting {
            Some(w) => {
                if w.tx.send(ws).is_err() {
                    debug!("worker link: data socket arrived after its opener gave up");
                }
            }
            None => debug!("worker link: data socket for a channel already claimed"),
        }
    }

    async fn run_control(&self, ws: ServerWs, user: UserId) {
        let (control_tx, mut control_rx) = mpsc::channel::<ControlMsg>(16);
        let (busy_tx, _busy_rx) = watch::channel(Busy::default());
        let dead = CancellationToken::new();
        let id = {
            let mut r = lock(&self.reg);
            r.next_id += 1;
            let id = r.next_id;
            // A worker reconnecting replaces its previous connection; the old one is ended so its
            // data connections do not linger on a socket nobody is reading.
            if let Some(old) = r.workers.insert(
                user.clone(),
                WorkerEntry { id, control_tx, busy: busy_tx, dead: dead.clone() },
            ) {
                old.dead.cancel();
            }
            id
        };
        info!("worker link: worker for {:?} connected", user.0);
        self.audit.record(AuditEvent::WorkerConnected { user: user.0.clone() });

        let (mut tx, mut rx) = ws.split();
        let t = self.timings;
        let mut last_heard = tokio::time::Instant::now();
        let mut tick = tokio::time::interval(t.heartbeat_interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let end: &str = loop {
            tokio::select! {
                // Checked first, always. Revoking a user both cancels `dead` and drops the control
                // channel's sender, so two branches are ready at once; without a fixed order the
                // reason in the audit trail would be a coin flip between the cause (revoked) and a
                // symptom (the channel closed).
                biased;
                () = dead.cancelled() => break "revoked or replaced",
                _ = tick.tick() => {
                    if last_heard.elapsed() > t.dead_after() {
                        break "missed heartbeats";
                    }
                    if timeout(t.write_timeout, tx.send(Message::Ping(Vec::new().into()))).await.is_err() {
                        break "write stalled";
                    }
                }
                out = control_rx.recv() => match out {
                    Some(msg) => {
                        let shutdown = msg == ControlMsg::Shutdown;
                        if !matches!(timeout(t.write_timeout, tx.send(Message::text(msg.to_text()))).await, Ok(Ok(()))) {
                            break "write failed";
                        }
                        if shutdown { break "shutdown requested"; }
                    }
                    None => break "supervisor dropped the worker",
                },
                incoming = rx.next() => match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break "worker closed the connection",
                    Some(Ok(Message::Text(text))) => {
                        last_heard = tokio::time::Instant::now();
                        if text.len() > MAX_CONTROL_BYTES { break "oversized control message"; }
                        match ControlMsg::parse(&text) {
                            Ok(ControlMsg::Heartbeat { busy }) => {
                                if let Some(w) = lock(&self.reg).workers.get(&user).filter(|w| w.id == id) {
                                    let _ = w.busy.send(busy);
                                }
                            }
                            // A worker may only heartbeat; anything else on this socket is a protocol
                            // violation (it would otherwise let a worker issue supervisor commands).
                            Ok(_) | Err(_) => break "protocol violation on the control socket",
                        }
                    }
                    Some(Ok(Message::Pong(_) | Message::Ping(_))) => last_heard = tokio::time::Instant::now(),
                    Some(Ok(_)) => break "unexpected frame type on the control socket",
                },
            }
        };
        info!("worker link: worker for {:?} gone: {end}", user.0);
        self.audit.record(AuditEvent::WorkerDisconnected { user: user.0.clone(), reason: end });
        {
            // Scoped: this lock must never be held across the await below.
            let mut r = lock(&self.reg);
            // Only remove our own entry: a reconnect may already have replaced it.
            if r.workers.get(&user).is_some_and(|w| w.id == id) {
                r.workers.remove(&user);
            }
        }
        dead.cancel();
        let _ = timeout(Duration::from_millis(200), tx.close()).await;
    }
}

/// Removes a pending channel when the `open_channel` that created it ends in any way.
struct ForgetChannel {
    sup: Supervisor,
    channel: ChannelId,
}

impl Drop for ForgetChannel {
    fn drop(&mut self) {
        lock(&self.sup.reg).waiting.remove(&self.channel);
    }
}

enum Route {
    Control { user: UserId },
    Data { channel: ChannelId },
}

fn refusal(status: StatusCode) -> ErrorResponse {
    let mut r = ErrorResponse::new(None);
    *r.status_mut() = status;
    r.headers_mut().insert("content-length", HeaderValue::from_static("0"));
    r
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // A panic in another connection task must not make every later one fail.
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl From<TlsError> for std::io::Error {
    fn from(e: TlsError) -> Self {
        std::io::Error::other(e.to_string())
    }
}
