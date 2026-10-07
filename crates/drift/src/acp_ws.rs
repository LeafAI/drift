//! WebSocket transport for the ACP server.
//!
//! Serves the same JSON-RPC protocol as the stdio transport, but over
//! WebSocket text frames: one JSON-RPC message per frame (the WS-frame
//! equivalent of one newline-delimited JSON line on stdio). This lets
//! browser-based clients connect with a native `WebSocket` at
//! `ws://<addr>/acp?token=<secret>`.
//!
//! Transport choice: the SDK's [`Lines`] component (a `Sink<String>` +
//! `Stream<Item = io::Result<String>>` pair) maps 1:1 onto WS text frames,
//! so each frame becomes exactly one JSON-RPC line with no reframing. The
//! alternative, [`ByteStreams`](agent_client_protocol::ByteStreams), would
//! require faking an `AsyncRead`/`AsyncWrite` byte pipe over discrete WS
//! messages and then re-splitting on newlines — strictly more code and more
//! failure modes for the same wire format.
//!
//! Endpoints:
//! - `GET /status` — plain HTTP, no auth: minimal health info as JSON.
//!   Lets clients distinguish "unreachable" from "auth failed".
//! - any other path — WebSocket upgrade carrying ACP JSON-RPC. When a
//!   secret is configured, the `token` query parameter must match or the
//!   upgrade is rejected with HTTP 401 before the WS handshake completes.

use crate::acp_server::{AcpServer, AcpServerError, AcpServerResult, ServerState};
use crate::ws_access::{OriginDecision, OriginPolicy, TrustedProxies, resolve_client};
use crate::ws_tls::TlsMaterial;
use agent_client_protocol::{ConnectTo, Lines};
use futures::{SinkExt, StreamExt, future};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// Maximum bytes accepted for the HTTP request head before giving up.
const MAX_REQUEST_HEAD_BYTES: usize = 16 * 1024;

/// How often the server sends a WebSocket ping to keep the connection warm
/// (through NATs/proxies/load balancers that silently drop idle
/// connections) and to actively probe for a dead peer, rather than relying
/// solely on the client to do so. Mirrors the interval the `leaf/agents`
/// Go client already uses on its own side (`wsPingInterval` in
/// `ws_transport.go`), so either side pings often enough to keep the
/// connection alive regardless of which end initiates.
const SERVER_PING_INTERVAL: Duration = Duration::from_secs(30);

/// How long the server waits without receiving ANY frame (data, ping, or
/// pong) before declaring the peer dead and closing the connection. Set to
/// several ping intervals so a couple of missed/delayed pongs under
/// transient network jitter don't trip a false positive, while a genuinely
/// dead peer (network vanished with no FIN/RST -- power loss, cable pull,
/// a NAT/firewall silently dropping the mapping) is still detected in
/// bounded time instead of leaking the connection (and its
/// `ConnectionRegistry` entries) forever.
const SERVER_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Ping/idle-timeout intervals for one WebSocket connection's keepalive
/// task. A plain struct (not free-standing constants) so an e2e test can
/// exercise the real idle-timeout-closes-the-connection behavior in a few
/// hundred milliseconds instead of the real `SERVER_PING_INTERVAL`/
/// `SERVER_IDLE_TIMEOUT` (30s/90s) -- see
/// [`KeepaliveConfig::for_testing`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct KeepaliveConfig {
    pub ping_interval: Duration,
    pub idle_timeout: Duration,
}

impl Default for KeepaliveConfig {
    fn default() -> Self {
        Self { ping_interval: SERVER_PING_INTERVAL, idle_timeout: SERVER_IDLE_TIMEOUT }
    }
}

impl KeepaliveConfig {
    /// A fast keepalive schedule for e2e tests that need to actually
    /// observe idle-timeout behavior without waiting minutes: pings every
    /// 100ms, times out after 400ms of silence.
    ///
    /// Deliberately NOT `#[cfg(test)]`-gated: `acp_ws_e2e.rs`'s tests spawn
    /// the real compiled `drift` binary as a subprocess (via
    /// `CARGO_BIN_EXE_drift`), which is a normal, non-`cfg(test)` build --
    /// so this must be reachable from ordinary compiled code. It is only
    /// ever actually selected via the internal `DRIFT_WS_FAST_KEEPALIVE`
    /// environment variable (see [`crate::acp_server::AcpServer::run_ws`]),
    /// never in a real deployment.
    pub(crate) fn for_testing() -> Self {
        Self { ping_interval: Duration::from_millis(100), idle_timeout: Duration::from_millis(400) }
    }
}

/// Everything the listener needs beyond the shared [`ServerState`]: who may
/// connect, over what transport, and which proxies to believe. Built once at
/// startup and shared (via `Arc`) by every connection task.
pub(crate) struct ServeOptions {
    pub addr: SocketAddr,
    /// Shared secret checked against the `?token=` query parameter. `None`
    /// disables the check (loopback-only deployments).
    pub secret: Option<String>,
    /// When present, every accepted TCP connection is wrapped in TLS before a
    /// single byte of HTTP is read.
    pub tls: Option<TlsMaterial>,
    pub trusted_proxies: TrustedProxies,
    pub origin_policy: OriginPolicy,
    pub keepalive: KeepaliveConfig,
}

/// Serves the ACP protocol over WebSocket, accepting concurrent connections
/// until the process is terminated. Each accepted connection gets its own
/// fully wired agent component sharing `state` (so sessions are visible
/// across connections, like consecutive stdio runs with persistence).
pub(crate) async fn serve(options: ServeOptions, state: ServerState) -> AcpServerResult<()> {
    let addr = options.addr;
    let listener = TcpListener::bind(addr).await.map_err(|e| {
        AcpServerError::ToolError(format!("failed to bind WebSocket listener on {addr}: {e}"))
    })?;
    let scheme = if options.tls.is_some() { "wss" } else { "ws" };
    info!("ACP WebSocket transport listening on {scheme}://{addr}/acp");
    if let Some(tls) = &options.tls {
        info!("TLS certificate SHA-256 fingerprint: {}", tls.fingerprint_sha256);
    }

    let options = Arc::new(options);
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let options = Arc::clone(&options);
                let state = state.clone();
                tokio::spawn(async move {
                    let result = match options.tls.as_ref().map(|t| t.acceptor.clone()) {
                        Some(acceptor) => match acceptor.accept(stream).await {
                            Ok(tls_stream) => {
                                handle_connection(tls_stream, peer, true, &options, state).await
                            }
                            Err(e) => {
                                // A failed handshake is routine (port scanners,
                                // plain-HTTP clients on the TLS port); log at
                                // debug, not warn.
                                tracing::debug!("TLS handshake from {peer} failed: {e}");
                                return;
                            }
                        },
                        None => handle_connection(stream, peer, false, &options, state).await,
                    };
                    if let Err(e) = result {
                        warn!("WebSocket connection from {peer} ended with error: {e}");
                    }
                });
            }
            Err(e) => {
                // Transient accept errors (e.g. EMFILE) should not kill the
                // listener; log and keep accepting.
                error!("Failed to accept TCP connection: {e}");
            }
        }
    }
}

/// Handles one TCP connection: routes `/status` to a plain HTTP response,
/// enforces token auth, then upgrades to WebSocket and runs a full ACP
/// connection over it.
async fn handle_connection<S>(
    mut stream: S,
    peer: SocketAddr,
    tls_here: bool,
    options: &ServeOptions,
    state: ServerState,
) -> AcpServerResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let keepalive = options.keepalive;
    let secret = options.secret.clone();
    let head = read_request_head(&mut stream).await?;
    let request_target = parse_request_target(&head).ok_or_else(|| {
        AcpServerError::InvalidRequest(format!("malformed HTTP request from {peer}"))
    })?;
    let (path, query) = split_target(&request_target);

    if path == "/status" {
        let body = format!(
            "{{\"status\":\"ok\",\"service\":\"drift-acp\",\"version\":\"{}\"}}",
            env!("CARGO_PKG_VERSION")
        );
        write_http_response(&mut stream, "200 OK", "application/json", &body).await?;
        return Ok(());
    }

    let headers = parse_headers(&head);
    let client = resolve_client(
        peer,
        tls_here,
        &options.trusted_proxies,
        headers.get("x-forwarded-for").map(String::as_str),
        headers.get("x-forwarded-proto").map(String::as_str),
    );

    // Browsers do not apply the same-origin policy to WebSocket handshakes,
    // so without this check any web page a user visits could open a socket to
    // this server from the user's own browser. Checked before the token so a
    // cross-site probe learns nothing about whether its guess was close.
    match options
        .origin_policy
        .check(headers.get("origin").map(String::as_str), headers.get("host").map(String::as_str))
    {
        OriginDecision::Allowed => {}
        OriginDecision::MissingRejected => {
            info!("Rejected WebSocket connection from {}: missing Origin header", client.ip);
            write_http_response(&mut stream, "403 Forbidden", "text/plain", "origin required")
                .await?;
            return Ok(());
        }
        OriginDecision::Rejected(origin) => {
            info!(
                "Rejected WebSocket connection from {}: origin {origin:?} not allowed",
                client.ip
            );
            write_http_response(&mut stream, "403 Forbidden", "text/plain", "origin not allowed")
                .await?;
            return Ok(());
        }
    }

    if let Some(ref expected) = secret {
        let provided = query_param(query, "token");
        let matches = provided
            .as_deref()
            .is_some_and(|p| constant_time_eq::constant_time_eq(p.as_bytes(), expected.as_bytes()));
        if !matches {
            info!("Rejected WebSocket connection from {peer}: missing or invalid token");
            write_http_response(&mut stream, "401 Unauthorized", "text/plain", "invalid token")
                .await?;
            return Ok(());
        }
    }

    // Replay the consumed request head so tungstenite can perform the
    // WebSocket handshake as if it had read the request itself.
    let rewound = Rewind::new(head, stream);
    let ws = tokio_tungstenite::accept_async(rewound)
        .await
        .map_err(|e| AcpServerError::InvalidRequest(format!("WebSocket handshake failed: {e}")))?;
    info!("WebSocket connection established from {peer}");

    let (ws_sink, ws_stream) = ws.split();

    // Tracked in milliseconds since this connection's own start (an
    // `Instant` isn't `Copy`/atomic-friendly, and wall-clock time is
    // irrelevant here -- only elapsed time since the last frame matters).
    // Updated by `incoming` on every real frame (data or control) and read
    // by the keepalive task below to detect a silently-dead peer.
    // `AtomicU64` rather than a `Mutex<Instant>`: this is a hot path (every
    // inbound frame touches it) and a plain relaxed store/load is all that
    // this liveness heuristic needs -- a torn or slightly stale read just
    // means the idle check fires up to one tick late, never incorrectly
    // early.
    let connection_start = tokio::time::Instant::now();
    let last_activity_ms = Arc::new(AtomicU64::new(0));

    // The real WS sink can only have one writer, but both this connection's
    // own JSON-RPC output (via `Lines`) and the keepalive task's periodic
    // pings need to write to it concurrently. A small mpsc channel plus a
    // forwarder task lets both sides share it: `Lines` gets a cheap
    // `Sender`-backed sink for its JSON-RPC lines, the keepalive task gets
    // its own clone to inject `Message::Ping` frames, and the forwarder
    // below is the only thing that ever touches `ws_sink` directly.
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let forward_handle = tokio::spawn(async move {
        let mut ws_sink = ws_sink;
        loop {
            tokio::select! {
                // Control frames (pings) are drained with priority over
                // queued data lines: a ping's whole point is timely
                // liveness signaling, and it should not sit behind a
                // backlog of ordinary JSON-RPC output.
                biased;
                control = control_rx.recv() => {
                    match control {
                        Some(msg) => {
                            if ws_sink.send(msg).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                line = line_rx.recv() => {
                    match line {
                        Some(line) => {
                            if ws_sink.send(Message::text(line)).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }
    });

    // One WS text frame == one JSON-RPC line, in both directions. The
    // outgoing side is a plain channel sink over `line_tx`; the forwarder
    // task above is what actually writes to the socket.
    let outgoing = futures::sink::unfold(line_tx, |tx, line: String| async move {
        tx.send(line).map_err(|_| std::io::Error::other("WebSocket sender closed"))?;
        Ok::<_, std::io::Error>(tx)
    });
    let incoming = {
        let last_activity_ms = Arc::clone(&last_activity_ms);
        ws_stream.filter_map(move |item| {
            // Any real frame from the peer -- data or control -- proves the
            // connection is alive, so it always refreshes the activity
            // clock before the per-variant handling below decides whether
            // to also surface it to the JSON-RPC layer.
            if item.is_ok() {
                last_activity_ms
                    .store(connection_start.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
            future::ready(match item {
                Ok(Message::Text(text)) => Some(Ok(text.to_string())),
                Ok(Message::Binary(bytes)) => match String::from_utf8(bytes.into()) {
                    Ok(text) => Some(Ok(text)),
                    Err(_) => Some(Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "non-UTF-8 binary WebSocket frame",
                    ))),
                },
                // Control frames are handled by tungstenite (pong
                // auto-replies to our pings); a close frame ends the stream
                // on the next poll. Already recorded as activity above.
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Close(_) | Message::Frame(_)) => {
                    None
                }
                Err(e) => Some(Err(ws_to_io_error(e))),
            })
        })
    };

    // A fresh epoch per connection lets `ConnectionRegistry` entries this
    // connection inserts (one per session it's prompted) be told apart from
    // entries any other connection inserts for the same session id, so the
    // cleanup below removes exactly this connection's own entries -- see
    // `ConnectionRegistry`'s doc comment in `acp_server`.
    let epoch: crate::acp_server::ConnectionEpoch = Arc::new(());

    // Keepalive task: pings on a fixed interval and signals `idle_cancel`
    // once too long has passed with no frame received from the peer at
    // all -- a peer that vanished without a clean Close frame (power
    // loss, cable pull, a silently-expired NAT/firewall mapping) would
    // otherwise leave this connection (and its `ConnectionRegistry`
    // entries) alive forever, since neither the JSON-RPC layer nor a plain
    // TCP read ever observes such a failure on their own: `incoming` (fed
    // by tungstenite's own stream) simply never yields anything, and
    // `connect_to` below has no timeout of its own to fall back on. Racing
    // it against `idle_cancel.cancelled()` is what actually unblocks that
    // wait; dropping the control sender alone would only stop the ping
    // loop, not the stuck `connect_to` future.
    let idle_cancel = CancellationToken::new();
    let keepalive_control_tx = control_tx.clone();
    let keepalive_last_activity_ms = Arc::clone(&last_activity_ms);
    let keepalive_idle_cancel = idle_cancel.clone();
    let keepalive_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(keepalive.ping_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // The first tick fires immediately; skip it.
        loop {
            ticker.tick().await;
            let idle_for = connection_start.elapsed()
                - Duration::from_millis(keepalive_last_activity_ms.load(Ordering::Relaxed));
            if idle_for >= keepalive.idle_timeout {
                warn!(
                    "WebSocket connection from {peer} idle for {:.1}s with no frames received; \
                     closing",
                    idle_for.as_secs_f64()
                );
                keepalive_idle_cancel.cancel();
                break;
            }
            if keepalive_control_tx.send(Message::Ping(Vec::new().into())).is_err() {
                // The forwarder (and therefore the connection) already
                // ended; nothing left to do.
                break;
            }
        }
    });

    let result = tokio::select! {
        biased;
        () = idle_cancel.cancelled() => {
            Err(AcpServerError::InvalidRequest(format!(
                "WebSocket connection from {peer} closed: idle timeout with no frames received"
            )))
        }
        r = AcpServer::agent_component(state.clone(), epoch.clone())
            .connect_to(Lines::new(outgoing, incoming)) => {
            r.map_err(AcpServerError::ProtocolError)
        }
    };

    // Unwind the keepalive and forwarder tasks: either one ending on its
    // own (peer timed out, or the JSON-RPC connection above already ended)
    // should not leave the other spinning forever. Aborting is safe here --
    // both tasks hold no state needing graceful cleanup beyond the sink
    // they write to, which is dropped along with the task.
    keepalive_handle.abort();
    drop(control_tx);
    let _ = forward_handle.await;

    // The connection is fully done (handshake, message loop, and any
    // spawned prompt tasks have all wound down by the time `connect_to`
    // resolves), so it's now safe to drop every registry entry it created --
    // otherwise a long-lived WS server process accumulates one zombie
    // `ConnectionTo` handle per session ever prompted, since a session has
    // no other "disconnected" signal to prune on.
    AcpServer::remove_connections_for_epoch(&state, &epoch).await;

    info!("WebSocket connection from {peer} closed");
    result
}

/// Converts a tungstenite error into `std::io::Error` as required by the
/// `Lines` transport bounds.
fn ws_to_io_error(e: tokio_tungstenite::tungstenite::Error) -> std::io::Error {
    match e {
        tokio_tungstenite::tungstenite::Error::Io(io) => io,
        other => std::io::Error::other(other),
    }
}

/// Reads bytes from `stream` until the end of the HTTP request head
/// (`\r\n\r\n`), returning everything read so far (head included).
async fn read_request_head<S>(stream: &mut S) -> AcpServerResult<Vec<u8>>
where
    S: AsyncRead + Unpin,
{
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.map_err(|e| {
            AcpServerError::InvalidRequest(format!("failed to read HTTP request head: {e}"))
        })?;
        if n == 0 {
            return Err(AcpServerError::InvalidRequest(
                "connection closed before HTTP request head completed".to_string(),
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            return Ok(buf);
        }
        if buf.len() > MAX_REQUEST_HEAD_BYTES {
            return Err(AcpServerError::InvalidRequest(
                "HTTP request head exceeds size limit".to_string(),
            ));
        }
    }
}

/// Extracts the request target (path + optional query) from the first line
/// of an HTTP request head, e.g. `GET /acp?token=x HTTP/1.1` → `/acp?token=x`.
fn parse_request_target(head: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(head).ok()?;
    let first_line = text.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?;
    Some(target.to_string())
}

/// Parses the header lines of an HTTP request head into a map keyed by
/// lower-cased header name. If a header appears more than once the values are
/// joined with `, ` (the HTTP-defined combination for list-valued headers),
/// which is what `X-Forwarded-For` chains rely on. The request line itself and
/// any line without a `:` are skipped. Header *values* are returned verbatim
/// (trimmed); callers decide how far to trust them.
fn parse_headers(head: &[u8]) -> std::collections::HashMap<String, String> {
    let mut out: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let text = String::from_utf8_lossy(head);
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else { continue };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        out.entry(name)
            .and_modify(|existing| {
                existing.push_str(", ");
                existing.push_str(value);
            })
            .or_insert_with(|| value.to_string());
    }
    out
}

/// Splits a request target into `(path, query)` where `query` excludes the
/// leading `?` and is empty when absent.
fn split_target(target: &str) -> (&str, &str) {
    match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    }
}

/// Returns the percent-decoded value of `name` in a URL query string.
fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| percent_decode(v))
    })
}

/// Converts a single ASCII hex digit byte to its numeric value.
fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Minimal percent-decoding for query parameter values (`%XX` and `+`).
///
/// Operates entirely on raw bytes: `%XX` escapes are decoded byte-by-byte
/// and the final byte buffer is converted to a `String` only once, at the
/// end. This is deliberate — indexing the *input* `&str` by byte offset
/// (e.g. `&value[i+1..i+3]`) would panic whenever those offsets don't land
/// on a UTF-8 char boundary, which happens for any malformed escape like
/// `%` immediately followed by a multi-byte UTF-8 character (`%你`). Multi-
/// byte characters that *are* validly percent-encoded (`%E4%BD%A0` for `你`)
/// decode correctly here because each `%XX` triplet contributes one output
/// byte of the original UTF-8 sequence, reassembled by `from_utf8_lossy`.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                match (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                    (Some(hi), Some(lo)) => {
                        out.push((hi << 4) | lo);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Writes a minimal HTTP/1.1 response and shuts the stream down.
async fn write_http_response<S>(
    stream: &mut S,
    status: &str,
    content_type: &str,
    body: &str,
) -> AcpServerResult<()>
where
    S: AsyncWrite + Unpin,
{
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.map_err(|e| {
        AcpServerError::InvalidRequest(format!("failed to write HTTP response: {e}"))
    })?;
    stream.shutdown().await.ok();
    Ok(())
}

/// An `AsyncRead`/`AsyncWrite` wrapper that replays an already-consumed
/// prefix before reading from the inner stream. Used to hand the HTTP
/// request head back to tungstenite after we inspected it for routing and
/// token authentication.
struct Rewind<S> {
    prefix: Vec<u8>,
    offset: usize,
    inner: S,
}

impl<S> Rewind<S> {
    fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self { prefix, offset: 0, inner }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Rewind<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.offset < self.prefix.len() {
            let remaining = &self.prefix[self.offset..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            self.offset += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Rewind<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_request_target_with_query() {
        let head = b"GET /acp?token=abc HTTP/1.1\r\nHost: x\r\n\r\n";
        assert_eq!(parse_request_target(head).as_deref(), Some("/acp?token=abc"));
    }

    #[test]
    fn splits_target_into_path_and_query() {
        assert_eq!(split_target("/acp?token=abc"), ("/acp", "token=abc"));
        assert_eq!(split_target("/status"), ("/status", ""));
    }

    #[test]
    fn extracts_token_from_query() {
        assert_eq!(query_param("token=abc", "token").as_deref(), Some("abc"));
        assert_eq!(query_param("a=1&token=x%20y&b=2", "token").as_deref(), Some("x y"));
        assert_eq!(query_param("a=1", "token"), None);
        assert_eq!(query_param("", "token"), None);
    }

    #[test]
    fn percent_decode_handles_plus_and_invalid_escapes() {
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("a%2Fb"), "a/b");
        assert_eq!(percent_decode("a%zzb"), "a%zzb");
        assert_eq!(percent_decode("trailing%2"), "trailing%2");
    }

    #[test]
    fn percent_decode_does_not_panic_on_percent_before_multibyte_char() {
        // `%` directly followed by a raw multi-byte UTF-8 character (not a
        // valid hex escape) must not panic when byte-indexing the input;
        // the invalid `%` is passed through literally and the following
        // character is copied through unchanged.
        assert_eq!(percent_decode("%你abc"), "%你abc");
        assert_eq!(percent_decode("token=%你"), "token=%你");
    }

    #[test]
    fn percent_decode_handles_valid_multibyte_utf8_escapes() {
        // "你好" percent-encoded as UTF-8 bytes must decode back correctly.
        assert_eq!(percent_decode("%E4%BD%A0%E5%A5%BD"), "你好");
        assert_eq!(percent_decode("s3cr3t-%E4%BD%A0%E5%A5%BD"), "s3cr3t-你好");
    }
}
