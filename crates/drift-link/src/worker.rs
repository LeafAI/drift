//! The worker's side: dials the supervisor out, keeps the control socket alive, and opens a data
//! socket whenever the supervisor says so.
//!
//! A worker has no listening port. Everything it does starts with a connection it makes itself, to
//! one address, over TLS that trusts one CA.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use drift_core::agent_link::{LineSink, LineStream};
use futures::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{WebSocketStream, client_async_with_config};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::protocol::{Busy, CONTROL_PATH, ChannelId, ControlMsg, LinkTimings, MAX_CONTROL_BYTES};
use crate::secret::WorkerSecret;
use crate::tls::server_name;
use crate::ws_io::{ws_config, ws_into_lines};

/// Where and as whom a worker connects.
#[derive(Clone)]
pub struct WorkerConfig {
    /// `host:port` of the supervisor's worker endpoint.
    pub address: String,
    /// The name its certificate was issued for (the host part of `address` if `None`).
    pub server_name: Option<String>,
    pub secret: WorkerSecret,
    pub tls: TlsConnector,
    pub timings: LinkTimings,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("could not connect to the supervisor at {address}: {detail}")]
    Connect { address: String, detail: String },
    #[error("the supervisor refused this worker: {0}")]
    Refused(String),
    #[error("the control socket failed: {0}")]
    Control(String),
    #[error("the supervisor asked this worker to shut down")]
    Shutdown,
}

/// A connected worker: hands out data connections as the supervisor requests them.
pub struct WorkerClient {
    cfg: WorkerConfig,
    busy: watch::Sender<Busy>,
}

type ClientWs = WebSocketStream<TlsStream<TcpStream>>;

impl WorkerClient {
    pub fn new(cfg: WorkerConfig) -> Self {
        Self { cfg, busy: watch::channel(Busy::default()).0 }
    }

    /// Sets what the next heartbeat will report. Cheap to call on every change.
    pub fn report_busy(&self, busy: Busy) {
        let _ = self.busy.send(busy);
    }

    async fn dial(&self, path: &str) -> Result<ClientWs, WorkerError> {
        let cfg = &self.cfg;
        let connect_err =
            |detail: String| WorkerError::Connect { address: cfg.address.clone(), detail };
        let host = cfg.address.rsplit_once(':').map_or(cfg.address.as_str(), |(h, _)| h);
        let name = server_name(cfg.server_name.as_deref().unwrap_or(host))
            .map_err(|e| connect_err(e.to_string()))?;

        let step = cfg.timings.handshake_timeout;
        let tcp = timeout(step, TcpStream::connect(&cfg.address))
            .await
            .map_err(|_| connect_err("timed out connecting".into()))?
            .map_err(|e| connect_err(e.to_string()))?;
        let tls = timeout(step, cfg.tls.connect(name, tcp))
            .await
            .map_err(|_| connect_err("TLS handshake timed out".into()))?
            .map_err(|e| connect_err(format!("TLS: {e}")))?;

        let mut request = format!("wss://{}{path}", cfg.address)
            .into_client_request()
            .map_err(|e| connect_err(e.to_string()))?;
        let mut auth = HeaderValue::from_str(&cfg.secret.bearer_header())
            .map_err(|e| connect_err(e.to_string()))?;
        auth.set_sensitive(true); // keep it out of debug output
        request.headers_mut().insert("authorization", auth);

        let (ws, _resp) = timeout(step, client_async_with_config(request, tls, Some(ws_config())))
            .await
            .map_err(|_| connect_err("WebSocket handshake timed out".into()))?
            .map_err(|e| match e {
                tokio_tungstenite::tungstenite::Error::Http(resp) => {
                    WorkerError::Refused(format!("HTTP {}", resp.status()))
                }
                other => connect_err(other.to_string()),
            })?;
        Ok(ws)
    }

    /// Dials the data socket for `channel` and returns it as line streams, ready to be bridged to
    /// the agent.
    pub async fn open_data(
        &self,
        channel: &ChannelId,
    ) -> Result<(LineSink, LineStream), WorkerError> {
        Ok(ws_into_lines(self.dial(&channel.data_path()).await?))
    }

    /// Runs the control socket until it ends, calling `on_open` for every channel the supervisor
    /// asks for. `on_open` returns quickly (spawn the work); it runs while the heartbeat continues.
    pub async fn run_control<F, Fut>(&self, mut on_open: F) -> Result<(), WorkerError>
    where
        F: FnMut(ChannelId) -> Fut,
        Fut: Future<Output = ()>,
    {
        let ws = self.dial(CONTROL_PATH).await?;
        let (mut tx, mut rx) = ws.split();
        let t = self.cfg.timings;
        let mut tick = tokio::time::interval(t.heartbeat_interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut busy_rx = self.busy.subscribe();
        let mut last_heard = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if last_heard.elapsed() > t.dead_after() {
                        return Err(WorkerError::Control("the supervisor stopped answering".into()));
                    }
                    let hb = ControlMsg::Heartbeat { busy: *busy_rx.borrow() };
                    if !matches!(timeout(t.write_timeout, tx.send(Message::text(hb.to_text()))).await, Ok(Ok(()))) {
                        return Err(WorkerError::Control("could not send a heartbeat".into()));
                    }
                }
                // A change in busy is reported at once rather than on the next tick, so the
                // supervisor's idle reaper never acts on a stale "idle".
                changed = busy_rx.changed() => {
                    if changed.is_err() { return Err(WorkerError::Control("worker client dropped".into())); }
                    let hb = ControlMsg::Heartbeat { busy: *busy_rx.borrow_and_update() };
                    if !matches!(timeout(t.write_timeout, tx.send(Message::text(hb.to_text()))).await, Ok(Ok(()))) {
                        return Err(WorkerError::Control("could not send a heartbeat".into()));
                    }
                }
                incoming = rx.next() => match incoming {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => {
                        return Err(WorkerError::Control("the supervisor closed the control socket".into()));
                    }
                    Some(Ok(Message::Text(text))) => {
                        last_heard = tokio::time::Instant::now();
                        if text.len() > MAX_CONTROL_BYTES {
                            return Err(WorkerError::Control("oversized control message".into()));
                        }
                        match ControlMsg::parse(&text) {
                            Ok(ControlMsg::Open { channel }) => on_open(channel).await,
                            Ok(ControlMsg::Shutdown) => return Err(WorkerError::Shutdown),
                            // The supervisor never sends a heartbeat; refuse rather than guess.
                            Ok(ControlMsg::Heartbeat { .. }) | Err(_) => {
                                return Err(WorkerError::Control("unexpected control message".into()));
                            }
                        }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => last_heard = tokio::time::Instant::now(),
                    Some(Ok(_)) => return Err(WorkerError::Control("unexpected frame type".into())),
                },
            }
        }
    }

    /// Keeps a control socket up, reconnecting with backoff (1 s doubling to 15 s, reset by a
    /// connection that lasted), until `stop` is cancelled or the supervisor asks for shutdown.
    pub async fn run_forever<F, Fut>(
        self: Arc<Self>,
        stop: CancellationToken,
        mut on_open: F,
    ) -> WorkerError
    where
        F: FnMut(ChannelId) -> Fut,
        Fut: Future<Output = ()>,
    {
        let mut backoff = RECONNECT_MIN;
        loop {
            let started = tokio::time::Instant::now();
            let result = tokio::select! {
                () = stop.cancelled() => return WorkerError::Shutdown,
                r = self.run_control(&mut on_open) => r,
            };
            match &result {
                Err(WorkerError::Shutdown) => return WorkerError::Shutdown,
                Err(e @ WorkerError::Refused(_)) => warn!("worker link: {e}"),
                Err(e) => info!("worker link: {e}; reconnecting"),
                Ok(()) => {}
            }
            let wait = reconnect_wait(backoff, started.elapsed());
            backoff = grow(wait);
            debug!("worker link: reconnecting in {wait:?}");
            tokio::select! {
                () = stop.cancelled() => return WorkerError::Shutdown,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }
}

const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(15);
const STABLE_AFTER: Duration = Duration::from_secs(30);

/// The running backoff after waiting `wait`: doubled, up to the ceiling.
fn grow(wait: Duration) -> Duration {
    (wait * 2).min(RECONNECT_MAX)
}

/// How long to wait before the next attempt, given the running backoff `current`. A connection
/// that lasted starts over at the minimum; anything else waits `current`, which the caller then
/// doubles up to the ceiling.
///
/// A refused secret is deliberately treated like any other failure. It is often not wrong at all,
/// only not provisioned yet (a worker started a moment after its user was registered), and
/// sitting out the maximum wait would add that long to every first start. A secret that really is
/// wrong still reaches the ceiling within a few attempts, so it is not hammered.
fn reconnect_wait(current: Duration, lasted: Duration) -> Duration {
    if lasted >= STABLE_AFTER { RECONNECT_MIN } else { current }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Drives the same arithmetic `run_forever` does.
    fn waits(outcomes: &[(u64, bool)]) -> Vec<u64> {
        let mut backoff = RECONNECT_MIN;
        outcomes
            .iter()
            .map(|&(lasted, _refused)| {
                let wait = reconnect_wait(backoff, s(lasted));
                backoff = grow(wait);
                wait.as_secs()
            })
            .collect()
    }

    #[test]
    fn failures_back_off_exponentially_up_to_a_ceiling_starting_at_one_second() {
        assert_eq!(waits(&[(0, false); 6]), [1, 2, 4, 8, 15, 15]);
    }

    #[test]
    fn a_connection_that_lasted_resets_the_wait_but_a_short_one_does_not() {
        assert_eq!(
            waits(&[(0, false), (0, false), (0, false), (31, false), (0, false)]),
            [1, 2, 4, 1, 2]
        );
        assert_eq!(waits(&[(0, false), (0, false), (29, false)]), [1, 2, 4]);
    }

    #[test]
    fn a_refused_secret_is_retried_soon_because_it_may_simply_not_be_provisioned_yet() {
        // A worker started right after its user was registered is refused until the supervisor
        // has read the registry; waiting the maximum would add 15 s to every first start.
        assert_eq!(waits(&[(0, true)])[0], 1);
        assert_eq!(waits(&[(0, true); 4]), [1, 2, 4, 8]);
    }

    #[test]
    fn a_refused_secret_still_backs_off_up_to_the_ceiling_so_a_wrong_secret_is_not_hammered() {
        assert_eq!(waits(&[(0, true); 8]), [1, 2, 4, 8, 15, 15, 15, 15]);
    }
}
