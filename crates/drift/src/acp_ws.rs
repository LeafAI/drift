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

use crate::acp_server::{AcpServerError, AcpServerResult};
use crate::ws_access::{OriginDecision, OriginPolicy, TrustedProxies, resolve_client};
use crate::ws_tls::TlsMaterial;
use drift_core::agent_link::{AgentLink, LineSink, LineStream};
use drift_core::web_app::{WebApp, WebRequest, WebResponse};
use drift_core::web_gate::{
    Admission, ClientInfo, ConnectionGate, GateRequest, LiveSession, RouteKind,
};
use futures::{FutureExt, SinkExt, StreamExt, future};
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

/// Header a state-changing request to a gate-owned path must carry. A
/// cross-site HTML form (or `fetch` in `no-cors` mode) cannot set a custom
/// header, so requiring it closes the CSRF hole that remains if `SameSite`
/// handling differs between browsers. Enforced here, in the transport, so a
/// gate cannot forget it.
const CSRF_HEADER: &str = "x-drift-csrf";

/// Maximum request body accepted for a gate-owned path. A login body is a
/// username and a password; anything near this size is not a login.
const MAX_AUTH_BODY_BYTES: usize = 4 * 1024;

/// How long a client may take to deliver a request body before the connection
/// is dropped, so a slow-loris sender cannot pin a task.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// Optional admission policy (cookie login, supplied by the
    /// `drift-web-auth` crate when drift is built with `web-auth`). `None`
    /// leaves the transport on its historical `?token=`-only authentication.
    pub gate: Option<Arc<dyn ConnectionGate>>,
    /// Optional bundled browser UI (the `drift-web` crate, with drift's `web`
    /// feature). `None` leaves every plain `GET` unanswered, as it always was.
    pub web: Option<Arc<dyn WebApp>>,
    /// Optional append-only JSONL audit log for abnormal transport access
    /// (origin rejections, CSRF failures, bad auth bodies, invalid tokens).
    /// Shares the same line format and `0600` permissions as
    /// `drift-web-auth`'s `~/.drift/audit.log`.
    pub audit_log: Option<std::path::PathBuf>,
    /// Also serve programs of this user, without a login, on a Unix socket.
    #[cfg(unix)]
    pub local: Option<crate::local_socket::LocalSocket>,
}

/// Appends one abnormal-access record in the same JSONL schema used by
/// `drift-web-auth::audit` (`ts_ms`, `event`, `user`, `ip`, `detail`).
/// Best-effort: never fails the request path. Never pass secrets or cookies.
fn record_abnormal_access(
    path: Option<&std::path::Path>,
    event: &str,
    ip: std::net::IpAddr,
    detail: &str,
) {
    use std::io::Write;
    let Some(path) = path else { return };
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let detail_trunc: String = detail.chars().take(200).collect();
    let mut line = serde_json::json!({
        "ts_ms": ts_ms,
        "event": event,
        "user": serde_json::Value::Null,
        "ip": ip.to_string(),
        "detail": detail_trunc,
    })
    .to_string();
    line.push('\n');
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        warn!("failed to create audit log directory {}: {e}", parent.display());
        return;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(path).and_then(|mut f| f.write_all(line.as_bytes())) {
        Ok(()) => {}
        Err(e) => warn!("failed to write audit log {}: {e}", path.display()),
    }
}

/// Serves the ACP protocol over WebSocket, accepting concurrent connections
/// until the process is terminated. Every admitted connection is handed to
/// `link`, which decides what serves it -- in a plain `drift acp --listen`, the
/// agent in this process, so sessions are visible across connections like
/// consecutive stdio runs with persistence.
pub(crate) async fn serve(options: ServeOptions, link: Arc<dyn AgentLink>) -> AcpServerResult<()> {
    let addr = options.addr;
    let listener = TcpListener::bind(addr).await.map_err(|e| {
        AcpServerError::ToolError(format!("failed to bind WebSocket listener on {addr}: {e}"))
    })?;
    serve_bound(listener, options, link).await
}

async fn serve_bound(
    listener: TcpListener,
    options: ServeOptions,
    link: Arc<dyn AgentLink>,
) -> AcpServerResult<()> {
    let addr = listener.local_addr().map_err(|e| AcpServerError::ToolError(e.to_string()))?;
    let scheme = if options.tls.is_some() { "wss" } else { "ws" };
    info!("ACP WebSocket transport listening on {scheme}://{addr}/acp");
    if let Some(tls) = &options.tls {
        info!("TLS certificate SHA-256 fingerprint: {}", tls.fingerprint_sha256);
    }

    let options = Arc::new(options);
    #[cfg(unix)]
    let _local = options.local.clone().and_then(|local| match crate::local_socket::bind(&local) {
        Ok(listener) => {
            info!("ACP also served to this user on {}", local.path.display());
            let task = serve_local(listener, local.owner, Arc::clone(&options), link.clone());
            let running = CancellationToken::new();
            tokio::spawn(running.clone().run_until_cancelled_owned(task));
            Some(running.drop_guard())
        }
        Err(e) => {
            error!("`drift acp --attach` will not work: {}: {e}", local.path.display());
            None
        }
    });
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let options = Arc::clone(&options);
                let link = Arc::clone(&link);
                tokio::spawn(async move {
                    let result = match options.tls.as_ref().map(|t| t.acceptor.clone()) {
                        Some(acceptor) => match acceptor.accept(stream).await {
                            Ok(tls_stream) => {
                                handle_connection(tls_stream, peer, true, &options, link.as_ref())
                                    .await
                            }
                            Err(e) => {
                                // A failed handshake is routine (port scanners,
                                // plain-HTTP clients on the TLS port); log at
                                // debug, not warn.
                                tracing::debug!("TLS handshake from {peer} failed: {e}");
                                return;
                            }
                        },
                        None => {
                            handle_connection(stream, peer, false, &options, link.as_ref()).await
                        }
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

/// Accepts the programs of this user. There is nothing but ACP here: no login, pages or proxies.
#[cfg(unix)]
async fn serve_local(
    listener: tokio::net::UnixListener,
    owner: Option<String>,
    options: Arc<ServeOptions>,
    link: Arc<dyn AgentLink>,
) {
    let peer = SocketAddr::from(([127, 0, 0, 1], 0));
    loop {
        let mut stream = match listener.accept().await {
            Ok((stream, _)) if crate::local_socket::is_ours(&stream) => stream,
            Ok(_) => {
                warn!("Refused another user's program on the local socket");
                continue;
            }
            Err(e) => {
                error!("Failed to accept a local connection: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let (options, link, owner) = (Arc::clone(&options), Arc::clone(&link), owner.clone());
        tokio::spawn(async move {
            let served = async {
                let head = read_request_head(&mut stream).await?;
                let admitted = Admitted { session: None, owner, local: true };
                run_connection(head, stream, peer, admitted, options.keepalive, link.as_ref()).await
            };
            if let Err(e) = served.await {
                warn!("Local connection ended with error: {e}");
            }
        });
    }
}

/// Whom a connection was admitted for.
struct Admitted {
    session: Option<Arc<dyn LiveSession>>,
    owner: Option<String>,
    /// A program on this machine that needed no login: it may give a session variables.
    local: bool,
}

/// Handles one TCP connection: routes `/status` to a plain HTTP response,
/// enforces token auth, then upgrades to WebSocket and runs a full ACP
/// connection over it.
async fn handle_connection<S>(
    mut stream: S,
    peer: SocketAddr,
    tls_here: bool,
    options: &ServeOptions,
    link: &dyn AgentLink,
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
    let method = request_method(&head).unwrap_or_default();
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
    // OAuth callbacks are top-level navigations from the provider. Their
    // Origin is absent or is the provider, so the same-host check does not
    // apply. The state cookie binds the request instead.
    let oauth_navigation = method.eq_ignore_ascii_case("GET")
        && path.starts_with("/auth/oauth/")
        && !path.ends_with("/refresh");
    let origin_decision = if oauth_navigation {
        OriginDecision::Allowed
    } else {
        options.origin_policy.check(
            headers.get("origin").map(String::as_str),
            headers.get("host").map(String::as_str),
        )
    };
    match origin_decision {
        OriginDecision::Allowed => {}
        OriginDecision::MissingRejected => {
            info!("Rejected WebSocket connection from {}: missing Origin header", client.ip);
            record_abnormal_access(
                options.audit_log.as_deref(),
                "origin_rejected",
                client.ip,
                &format!("missing Origin header on {path}"),
            );
            write_http_response(&mut stream, "403 Forbidden", "text/plain", "origin required")
                .await?;
            return Ok(());
        }
        OriginDecision::Rejected(origin) => {
            info!(
                "Rejected WebSocket connection from {}: origin {origin:?} not allowed",
                client.ip
            );
            record_abnormal_access(
                options.audit_log.as_deref(),
                "origin_rejected",
                client.ip,
                &format!("disallowed origin {origin} on {path}"),
            );
            write_http_response(&mut stream, "403 Forbidden", "text/plain", "origin not allowed")
                .await?;
            return Ok(());
        }
    }

    // The bundled UI: a plain `GET`/`HEAD` for a page or asset. A WebSocket
    // upgrade is never a page request, and with no UI installed this does not
    // run at all, so such a build behaves exactly as before.
    if let Some(app) = &options.web
        && is_page_request(&head, &headers)
    {
        let request = WebRequest {
            path,
            accept_encoding: headers.get("accept-encoding").map(String::as_str),
            if_none_match: headers.get("if-none-match").map(String::as_str),
        };
        if let Some(response) = app.serve(&request) {
            let method = request_method(&head).unwrap_or_default();
            return write_web_response(&mut stream, &method, response).await;
        }
    }

    // Paths owned by the gate (login/logout): JSON in, JSON out, handled
    // entirely here and never upgraded to a WebSocket. Without a gate the
    // `/auth/*` namespace answers 404 rather than reaching the WebSocket
    // handshake with a request that can never succeed.
    let route = options.gate.as_ref().and_then(|g| g.route(path).map(|k| (Arc::clone(g), k)));
    if let Some((gate, kind)) = route {
        return handle_gate_request(
            &mut stream,
            path,
            query,
            kind,
            &head,
            &headers,
            &client,
            &gate,
            options,
        )
        .await;
    }
    if options.web.is_some() && options.gate.is_none() && path == "/auth/methods" && method == "GET"
    {
        return write_json_response(
            &mut stream,
            "200 OK",
            &serde_json::json!({"enabled":false,"password":false,"oauth":[]}),
            &[],
        )
        .await;
    }
    if path.starts_with("/auth/") {
        return write_json_response(
            &mut stream,
            "404 Not Found",
            &serde_json::json!({"error": "login is not enabled on this server"}),
            &[],
        )
        .await;
    }

    // WebSocket admission. A valid session cookie wins. Otherwise, when a
    // listen secret is set, `?token=` admits a machine client with no username.
    // A wrong or missing token is 401 and is not given a second chance. The
    // listen secret is never consulted on `/auth/*`. Without a gate the
    // historical `?token=` check below is unchanged.
    let session: Option<Arc<dyn LiveSession>> = if let Some(gate) = &options.gate {
        let info = ClientInfo { ip: client.ip, secure: client.secure };
        match gate.admit(headers.get("cookie").map(String::as_str), info).await {
            Admission::Allowed(session) => Some(session),
            Admission::Denied => {
                if !listen_token_matches(query, secret.as_deref()) {
                    let message = if secret.is_some() { "invalid token" } else { "login required" };
                    info!("Rejected WebSocket connection from {}: {message}", client.ip);
                    record_abnormal_access(
                        options.audit_log.as_deref(),
                        "ws_rejected",
                        client.ip,
                        &format!("{message} on {path}"),
                    );
                    write_http_response(&mut stream, "401 Unauthorized", "text/plain", message)
                        .await?;
                    return Ok(());
                }
                None
            }
        }
    } else {
        if let Some(ref expected) = secret {
            let provided = query_param(query, "token");
            let matches = provided.as_deref().is_some_and(|p| {
                constant_time_eq::constant_time_eq(p.as_bytes(), expected.as_bytes())
            });
            if !matches {
                info!("Rejected WebSocket connection from {peer}: missing or invalid token");
                record_abnormal_access(
                    options.audit_log.as_deref(),
                    "ws_rejected",
                    client.ip,
                    &format!("missing or invalid token on {path}"),
                );
                write_http_response(&mut stream, "401 Unauthorized", "text/plain", "invalid token")
                    .await?;
                return Ok(());
            }
        }
        None
    };

    let owner = session.as_ref().map(|s| s.owner().to_string());
    let local = owner.is_none() && crate::ws_access::is_loopback(&SocketAddr::new(client.ip, 0));
    let admitted = Admitted { session, owner, local };
    run_connection(head, stream, peer, admitted, keepalive, link).await
}

/// Upgrades an admitted connection to WebSocket and runs a full ACP connection over it.
async fn run_connection<S>(
    head: Vec<u8>,
    stream: S,
    peer: SocketAddr,
    admitted: Admitted,
    keepalive: KeepaliveConfig,
    link: &dyn AgentLink,
) -> AcpServerResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Admitted { session, owner, local } = admitted;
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
        let session = session.clone();
        ws_stream.filter_map(move |item| {
            // Any real frame from the peer -- data or control -- proves the
            // connection is alive, so it always refreshes the activity
            // clock before the per-variant handling below decides whether
            // to also surface it to the JSON-RPC layer.
            if item.is_ok() {
                last_activity_ms
                    .store(connection_start.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
            // Automatic sidebar refreshes prove liveness but must not extend
            // the user's authenticated idle timeout.
            if let (Ok(frame @ (Message::Text(_) | Message::Binary(_))), Some(session)) =
                (&item, &session)
                && !frame.to_text().is_ok_and(|text| is_session_poll(text.as_bytes()))
            {
                session.record_activity();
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

    // Hand the connection to the agent link, saying whom it belongs to (the
    // authenticated user, when a gate admitted it) so everything behind the
    // link can tell one user's connections from another's.
    match owner.as_deref() {
        Some(owner) => info!("WebSocket connection from {peer} belongs to user {owner:?}"),
        None => info!("WebSocket connection from {peer} has no authenticated owner"),
    }
    let mut agent = match link.open(owner.as_deref()).await {
        Ok(agent) => agent,
        Err(e) => {
            // The upgrade is already done, so the refusal is a close frame.
            warn!("No agent available for the connection from {peer}: {e}");
            let _ =
                control_tx
                    .send(Message::Close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Error,
                    reason: "agent unavailable".into(),
                })));
            drop(control_tx);
            let _ = forward_handle.await;
            return Err(AcpServerError::Internal(format!("no agent for {peer}: {e}")));
        }
    };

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

    // Resolves when the session that admitted this connection ends (logout,
    // idle or absolute expiry, revocation). Admission is only checked once, at
    // the upgrade, so without this an open socket would outlive its login.
    // Hold the live session itself so its expiry watcher survives a socket
    // drop for as long as authorized session work remains.
    let session_ended = async move {
        match session.as_ref() {
            Some(s) => s.closed().cancelled_owned().await,
            None => std::future::pending::<()>().await,
        }
    }
    .boxed()
    .shared();
    agent.bind_lifetime(session_ended.clone());
    if local {
        agent.mark_local();
    }

    let result = tokio::select! {
        biased;
        () = session_ended => {
            let _ = control_tx.send(Message::Close(Some(
                tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
                    reason: "session ended".into(),
                },
            )));
            info!("WebSocket connection from {peer} closed: its login session ended");
            Err(AcpServerError::InvalidRequest(format!(
                "WebSocket connection from {peer} closed: login session ended"
            )))
        }
        () = idle_cancel.cancelled() => {
            Err(AcpServerError::InvalidRequest(format!(
                "WebSocket connection from {peer} closed: idle timeout with no frames received"
            )))
        }
        r = agent.run(Box::pin(outgoing) as LineSink, Box::pin(incoming) as LineStream) => {
            r.map_err(|e| match e {
                drift_core::agent_link::LinkError::Protocol(e) => AcpServerError::ProtocolError(e),
                other => AcpServerError::Internal(other.to_string()),
            })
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

    // However the connection ended -- finished, failed, or dropped by the
    // `select!` above because its login ended or the peer went silent -- the
    // link gets to release what it holds for it.
    agent.close().await;

    info!("WebSocket connection from {peer} closed");
    result
}

fn is_session_poll(data: &[u8]) -> bool {
    // Avoid decoding arbitrary prompts and large attachments a second time.
    if data.len() > 512 || !data.windows(b"sessionPoll".len()).any(|w| w == b"sessionPoll") {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(data).is_ok_and(|v| {
        v["method"] == "session/list" && v["params"]["_meta"]["cc.leafai/sessionPoll"] == true
    })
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

/// Reads the request body that follows `head`, given the headers. Whatever
/// bytes of the body already arrived in the same read as the head are used
/// first; the rest is read from `stream`. Refuses bodies larger than
/// `MAX_AUTH_BODY_BYTES`, requires a `Content-Length` (no chunked uploads), and
/// gives up after `BODY_READ_TIMEOUT`.
async fn read_auth_body<S>(
    stream: &mut S,
    head: &[u8],
    headers: &std::collections::HashMap<String, String>,
) -> Result<Vec<u8>, &'static str>
where
    S: AsyncRead + Unpin,
{
    if headers.contains_key("transfer-encoding") {
        return Err("chunked request bodies are not supported");
    }
    let len: usize = headers
        .get("content-length")
        .ok_or("Content-Length required")?
        .trim()
        .parse()
        .map_err(|_| "invalid Content-Length")?;
    if len > MAX_AUTH_BODY_BYTES {
        return Err("request body too large");
    }
    let body_start = head
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .ok_or("malformed request head")?;
    let mut body = head[body_start..].to_vec();
    if body.len() > len {
        body.truncate(len);
    }
    let remaining = len - body.len();
    if remaining > 0 {
        let mut rest = vec![0u8; remaining];
        tokio::time::timeout(BODY_READ_TIMEOUT, stream.read_exact(&mut rest))
            .await
            .map_err(|_| "timed out reading request body")?
            .map_err(|_| "connection closed before the body completed")?;
        body.extend_from_slice(&rest);
    }
    Ok(body)
}

/// Why a state-changing request was refused before reaching any auth logic.
#[derive(Debug, PartialEq, Eq)]
enum CsrfDecision {
    Ok,
    MissingHeader,
    BadOrigin,
}

/// CSRF gate for `POST /auth/*`.
///
/// Stricter than the WebSocket Origin check on purpose: a WebSocket handshake
/// from a non-browser client legitimately has no `Origin`, but a state-changing
/// POST from a browser always does. So here a missing `Origin` is refused, and
/// the request must also carry the custom `X-Drift-Csrf` header, which a
/// cross-site form (or a `no-cors` fetch) cannot set.
fn check_csrf(
    method: &str,
    headers: &std::collections::HashMap<String, String>,
    policy: &OriginPolicy,
) -> CsrfDecision {
    if !method.eq_ignore_ascii_case("POST") {
        return CsrfDecision::BadOrigin;
    }
    if headers.get(CSRF_HEADER).is_none_or(|v| v.trim().is_empty()) {
        return CsrfDecision::MissingHeader;
    }
    let origin = headers.get("origin").map(String::as_str);
    if origin.is_none_or(|o| o.trim().is_empty()) {
        return CsrfDecision::BadOrigin;
    }
    match policy.check(origin, headers.get("host").map(String::as_str)) {
        OriginDecision::Allowed => CsrfDecision::Ok,
        _ => CsrfDecision::BadOrigin,
    }
}

fn request_method(head: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(head).ok()?;
    text.lines().next()?.split_whitespace().next().map(str::to_string)
}

/// Writes a JSON response with optional extra headers (e.g. `Set-Cookie`).
async fn write_json_response<S>(
    stream: &mut S,
    status: &str,
    body: &serde_json::Value,
    extra_headers: &[(&str, String)],
) -> AcpServerResult<()>
where
    S: AsyncWrite + Unpin,
{
    let body = body.to_string();
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        // Header values we emit are built from fixed templates plus a hex
        // token, never raw client input; refuse anything with CR/LF anyway.
        if v.contains(['\r', '\n']) {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    head.push_str(&body);
    stream.write_all(head.as_bytes()).await.map_err(|e| {
        AcpServerError::InvalidRequest(format!("failed to write HTTP response: {e}"))
    })?;
    stream.shutdown().await.ok();
    Ok(())
}

/// Handles a request for a gate-owned path.
///
/// The transport does everything that must not depend on the gate being
/// careful -- the Origin policy (already applied by the caller), the CSRF
/// header, the body size and time limits -- and leaves only the *meaning* of
/// the request to the gate.
#[allow(clippy::too_many_arguments)]
async fn handle_gate_request<S>(
    stream: &mut S,
    path: &str,
    query: &str,
    kind: RouteKind,
    head: &[u8],
    headers: &std::collections::HashMap<String, String>,
    client: &crate::ws_access::EffectiveClient,
    gate: &Arc<dyn ConnectionGate>,
    options: &ServeOptions,
) -> AcpServerResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let method = request_method(head).unwrap_or_default();
    if kind == RouteKind::Navigation {
        if !method.eq_ignore_ascii_case("GET") {
            return write_json_response(
                stream,
                "405 Method Not Allowed",
                &serde_json::json!({"error": "method not allowed"}),
                &[],
            )
            .await;
        }
    } else {
        match check_csrf(&method, headers, &options.origin_policy) {
            CsrfDecision::Ok => {}
            CsrfDecision::MissingHeader => {
                record_abnormal_access(
                    options.audit_log.as_deref(),
                    "csrf_rejected",
                    client.ip,
                    &format!("missing X-Drift-Csrf header on {path}"),
                );
                return write_json_response(
                    stream,
                    "403 Forbidden",
                    &serde_json::json!({"error": "missing X-Drift-Csrf header"}),
                    &[],
                )
                .await;
            }
            CsrfDecision::BadOrigin => {
                info!("Rejected {path} from {}: origin/method not allowed", client.ip);
                record_abnormal_access(
                    options.audit_log.as_deref(),
                    "csrf_rejected",
                    client.ip,
                    &format!("origin/method not allowed on {path}"),
                );
                return write_json_response(
                    stream,
                    "403 Forbidden",
                    &serde_json::json!({"error": "origin not allowed"}),
                    &[],
                )
                .await;
            }
        }
    }

    let body = match kind {
        RouteKind::NoBody | RouteKind::Navigation => Vec::new(),
        RouteKind::WithBody => match read_auth_body(stream, head, headers).await {
            Ok(b) => b,
            Err(msg) => {
                record_abnormal_access(
                    options.audit_log.as_deref(),
                    "auth_bad_request",
                    client.ip,
                    &format!("{msg} on {path}"),
                );
                return write_json_response(
                    stream,
                    "400 Bad Request",
                    &serde_json::json!({"error": msg}),
                    &[],
                )
                .await;
            }
        },
    };

    let response = gate
        .handle(GateRequest {
            path,
            client: ClientInfo { ip: client.ip, secure: client.secure },
            cookie: headers.get("cookie").map(String::as_str),
            query,
            body: &body,
        })
        .await;
    let extra: Vec<(&str, String)> =
        response.headers.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    write_json_response(stream, &status_line(response.status), &response.body, &extra).await
}

/// True for a request a browser makes to load a page or asset: `GET` or `HEAD`
/// that is not asking to upgrade to a WebSocket.
fn is_page_request(head: &[u8], headers: &std::collections::HashMap<String, String>) -> bool {
    let is_read = request_method(head)
        .is_some_and(|m| m.eq_ignore_ascii_case("GET") || m.eq_ignore_ascii_case("HEAD"));
    let wants_upgrade = headers
        .get("upgrade")
        .is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("websocket")));
    is_read && !wants_upgrade
}

/// Writes a [`WebResponse`]. A `HEAD` gets the headers (and the length the body
/// would have) but no body, and a `304` has neither, as HTTP requires.
async fn write_web_response<S>(
    stream: &mut S,
    method: &str,
    response: WebResponse,
) -> AcpServerResult<()>
where
    S: AsyncWrite + Unpin,
{
    let mut head = format!("HTTP/1.1 {}\r\n", status_line(response.status));
    for (name, value) in &response.headers {
        // Values are built from fixed templates, never client input; refuse
        // anything with CR/LF anyway rather than trust that.
        if value.contains(['\r', '\n']) {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if response.status != 304 {
        head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    let write = |e: std::io::Error| {
        AcpServerError::InvalidRequest(format!("failed to write HTTP response: {e}"))
    };
    stream.write_all(head.as_bytes()).await.map_err(write)?;
    if !method.eq_ignore_ascii_case("HEAD") && response.status != 304 {
        stream.write_all(&response.body).await.map_err(write)?;
    }
    stream.shutdown().await.ok();
    Ok(())
}

/// Constant-time `?token=` check. `None` means no listen secret is configured,
/// which does not admit a cookieless client.
fn listen_token_matches(query: &str, expected: Option<&str>) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    let Some(provided) = query_param(query, "token") else {
        return false;
    };
    let (got, want) = (provided.as_bytes(), expected.as_bytes());
    got.len() == want.len() && constant_time_eq::constant_time_eq(got, want)
}

fn status_line(code: u16) -> String {
    let reason = match code {
        200 => "OK",
        302 => "Found",
        304 => "Not Modified",
        405 => "Method Not Allowed",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        // An unlisted code is still a well-formed status line.
        _ => "Status",
    };
    format!("{code} {reason}")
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

    fn hdrs(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    // ---- check_csrf -----------------------------------------------------

    // ---- the agent link seam ----------------------------------------------

    use drift_core::agent_link::{LinkConnection, LinkError};
    use drift_core::web_gate::{
        Admission, ClientInfo, ConnectionGate, GateRequest, GateResponse, LiveSession, RouteKind,
    };
    use futures::{SinkExt, StreamExt};
    use std::sync::Mutex as StdMutex;
    use tokio_util::sync::CancellationToken;

    /// What a [`RecordingLink`] saw, shared with the test.
    #[derive(Default)]
    struct LinkLog {
        opened_for: StdMutex<Vec<Option<String>>>,
        closed: std::sync::atomic::AtomicUsize,
        run_started: std::sync::atomic::AtomicUsize,
    }

    /// A link whose agent echoes every line back, prefixed `echo:`.
    struct RecordingLink {
        log: Arc<LinkLog>,
        fail_open: bool,
    }

    struct RecordingConnection {
        log: Arc<LinkLog>,
    }

    #[async_trait::async_trait]
    impl AgentLink for RecordingLink {
        async fn open(&self, owner: Option<&str>) -> Result<Box<dyn LinkConnection>, LinkError> {
            self.log.opened_for.lock().unwrap().push(owner.map(str::to_string));
            if self.fail_open {
                return Err(LinkError::Unavailable("no worker for this user".into()));
            }
            Ok(Box::new(RecordingConnection { log: self.log.clone() }))
        }
    }

    #[async_trait::async_trait]
    impl LinkConnection for RecordingConnection {
        async fn run(&mut self, mut out: LineSink, mut inc: LineStream) -> Result<(), LinkError> {
            self.log.run_started.fetch_add(1, Ordering::SeqCst);
            while let Some(Ok(line)) = inc.next().await {
                out.send(format!("echo:{line}"))
                    .await
                    .map_err(|e| LinkError::Transport(e.to_string()))?;
            }
            Ok(())
        }

        async fn close(self: Box<Self>) {
            self.log.closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A gate that admits everyone as `alice` and lets the test end her session.
    #[derive(Debug)]
    struct AliceSession(CancellationToken);
    impl LiveSession for AliceSession {
        fn owner(&self) -> &str {
            "alice"
        }
        fn closed(&self) -> CancellationToken {
            self.0.clone()
        }
        fn record_activity(&self) {}
    }
    struct AliceGate(CancellationToken);
    #[async_trait::async_trait]
    impl ConnectionGate for AliceGate {
        fn route(&self, _path: &str) -> Option<RouteKind> {
            None
        }
        async fn handle(&self, _r: GateRequest<'_>) -> GateResponse {
            GateResponse { status: 404, body: serde_json::json!({}), headers: vec![] }
        }
        async fn admit(&self, _c: Option<&str>, _i: ClientInfo) -> Admission {
            Admission::Allowed(Arc::new(AliceSession(self.0.clone())))
        }
    }

    struct DenyGate;
    #[async_trait::async_trait]
    impl ConnectionGate for DenyGate {
        fn route(&self, _path: &str) -> Option<RouteKind> {
            None
        }
        async fn handle(&self, _r: GateRequest<'_>) -> GateResponse {
            GateResponse { status: 404, body: serde_json::json!({}), headers: vec![] }
        }
        async fn admit(&self, _c: Option<&str>, _i: ClientInfo) -> Admission {
            Admission::Denied
        }
    }

    async fn serve_with(link: Arc<dyn AgentLink>, gate: Option<Arc<dyn ConnectionGate>>) -> u16 {
        // Bind once to an OS-assigned port; probing and rebinding races other tests.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let options = ServeOptions {
            addr: format!("127.0.0.1:{port}").parse().unwrap(),
            secret: None,
            tls: None,
            trusted_proxies: Default::default(),
            // As `main` builds it: no allow-list, and no `Origin` is fine (a CLI client).
            origin_policy: OriginPolicy::new(Vec::<String>::new()),
            keepalive: KeepaliveConfig::default(),
            gate,
            web: None,
            audit_log: None,
            #[cfg(unix)]
            local: None,
        };
        tokio::spawn(async move {
            serve_bound(listener, options, link).await.expect("test listener failed");
        });
        port
    }

    async fn serve_secret(
        link: Arc<dyn AgentLink>,
        gate: Option<Arc<dyn ConnectionGate>>,
        secret: &str,
    ) -> u16 {
        // Bind once to an OS-assigned port; probing and rebinding races other tests.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let options = ServeOptions {
            addr: format!("127.0.0.1:{port}").parse().unwrap(),
            secret: Some(secret.to_string()),
            tls: None,
            trusted_proxies: Default::default(),
            origin_policy: OriginPolicy::new(Vec::<String>::new()),
            keepalive: KeepaliveConfig::default(),
            gate,
            web: None,
            audit_log: None,
            #[cfg(unix)]
            local: None,
        };
        tokio::spawn(async move {
            serve_bound(listener, options, link).await.expect("test listener failed");
        });
        port
    }

    async fn connect(
        port: u16,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/acp"))
            .await
            .expect("websocket connects");
        ws
    }

    async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test]
    async fn lines_flow_both_ways_through_the_link_and_close_runs_once_when_the_client_leaves() {
        let log = Arc::new(LinkLog::default());
        let port =
            serve_with(Arc::new(RecordingLink { log: log.clone(), fail_open: false }), None).await;
        let mut ws = connect(port).await;
        ws.send(Message::text("hello")).await.unwrap();
        let reply = ws.next().await.unwrap().unwrap();
        assert_eq!(reply.into_text().unwrap().as_str(), "echo:hello");
        assert_eq!(log.closed.load(Ordering::SeqCst), 0, "still connected");

        ws.close(None).await.unwrap();
        wait_until("close()", || log.closed.load(Ordering::SeqCst) == 1).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(log.closed.load(Ordering::SeqCst), 1, "exactly once");
        assert_eq!(log.run_started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_connection_with_no_login_is_opened_with_no_owner() {
        let log = Arc::new(LinkLog::default());
        let port =
            serve_with(Arc::new(RecordingLink { log: log.clone(), fail_open: false }), None).await;
        let mut ws = connect(port).await;
        ws.send(Message::text("x")).await.unwrap();
        let _ = ws.next().await;
        assert_eq!(*log.opened_for.lock().unwrap(), vec![None]);
    }

    #[tokio::test]
    async fn the_owner_the_gate_admitted_is_the_owner_the_link_is_opened_for() {
        let log = Arc::new(LinkLog::default());
        let gate: Arc<dyn ConnectionGate> = Arc::new(AliceGate(CancellationToken::new()));
        let port =
            serve_with(Arc::new(RecordingLink { log: log.clone(), fail_open: false }), Some(gate))
                .await;
        let mut ws = connect(port).await;
        ws.send(Message::text("x")).await.unwrap();
        let _ = ws.next().await;
        assert_eq!(*log.opened_for.lock().unwrap(), vec![Some("alice".to_string())]);
    }

    #[tokio::test]
    async fn a_listen_secret_admits_beside_a_gate_and_a_wrong_token_does_not() {
        let log = Arc::new(LinkLog::default());
        let port = serve_secret(
            Arc::new(RecordingLink { log: log.clone(), fail_open: false }),
            Some(Arc::new(DenyGate)),
            "s3cr3t",
        )
        .await;
        let bad = raw_get(port, "/acp?token=nope").await;
        assert!(bad.starts_with("HTTP/1.1 401"), "{bad}");
        assert!(bad.contains("invalid token"), "{bad}");
        assert!(log.opened_for.lock().unwrap().is_empty());
        let login = raw_get(port, "/auth/login?token=s3cr3t").await;
        assert!(!login.contains("101"), "the listen secret must not log in: {login}");
        let mut ws = connect_query(port, "token=s3cr3t").await;
        ws.send(Message::text("x")).await.unwrap();
        let _ = ws.next().await;
        assert_eq!(*log.opened_for.lock().unwrap(), vec![None]);
    }

    #[tokio::test]
    async fn a_gate_that_accepts_the_cookie_does_not_also_require_the_listen_secret() {
        let log = Arc::new(LinkLog::default());
        let port = serve_secret(
            Arc::new(RecordingLink { log: log.clone(), fail_open: false }),
            Some(Arc::new(AliceGate(CancellationToken::new()))),
            "s3cr3t",
        )
        .await;
        let mut ws = connect(port).await;
        ws.send(Message::text("x")).await.unwrap();
        let _ = ws.next().await;
        assert_eq!(*log.opened_for.lock().unwrap(), vec![Some("alice".to_string())]);
    }

    async fn raw_get(port: u16, path: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 1024];
        let n = sock.read(&mut buf).await.unwrap_or(0);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    async fn connect_query(
        port: u16,
        query: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        let (ws, _) =
            tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/acp?{query}"))
                .await
                .expect("websocket connects");
        ws
    }

    #[tokio::test]
    async fn close_still_runs_when_the_login_session_ends_and_drops_a_running_connection() {
        let log = Arc::new(LinkLog::default());
        let ended = CancellationToken::new();
        let gate: Arc<dyn ConnectionGate> = Arc::new(AliceGate(ended.clone()));
        let port =
            serve_with(Arc::new(RecordingLink { log: log.clone(), fail_open: false }), Some(gate))
                .await;
        let mut ws = connect(port).await;
        ws.send(Message::text("x")).await.unwrap();
        let _ = ws.next().await;
        assert_eq!(log.closed.load(Ordering::SeqCst), 0);

        ended.cancel(); // logout: run() is dropped mid-flight by the select!
        wait_until("close() after the session ended", || log.closed.load(Ordering::SeqCst) == 1)
            .await;
        // And the client is told why.
        let mut saw_policy_close = false;
        while let Some(Ok(m)) = ws.next().await {
            if let Message::Close(Some(frame)) = m {
                saw_policy_close = frame.reason.as_str() == "session ended";
                break;
            }
        }
        assert!(saw_policy_close, "the socket is closed with the session-ended reason");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(log.closed.load(Ordering::SeqCst), 1, "exactly once");
    }

    #[tokio::test]
    async fn an_unavailable_agent_closes_the_socket_cleanly_and_never_runs() {
        let log = Arc::new(LinkLog::default());
        let port =
            serve_with(Arc::new(RecordingLink { log: log.clone(), fail_open: true }), None).await;
        let mut ws = connect(port).await;
        let mut reason = None;
        while let Some(Ok(m)) = ws.next().await {
            if let Message::Close(frame) = m {
                reason = frame.map(|f| f.reason.to_string());
                break;
            }
        }
        assert_eq!(reason.as_deref(), Some("agent unavailable"));
        assert_eq!(log.run_started.load(Ordering::SeqCst), 0);
        assert_eq!(log.closed.load(Ordering::SeqCst), 0, "nothing was opened, so nothing to close");
    }

    #[test]
    fn csrf_accepts_post_with_header_and_same_host_origin() {
        let h = hdrs(&[
            ("x-drift-csrf", "1"),
            ("origin", "https://drift.example.com"),
            ("host", "drift.example.com"),
        ]);
        assert_eq!(check_csrf("POST", &h, &OriginPolicy::default()), CsrfDecision::Ok);
    }

    #[test]
    fn csrf_rejects_a_missing_custom_header() {
        let h = hdrs(&[("origin", "https://drift.example.com"), ("host", "drift.example.com")]);
        assert_eq!(check_csrf("POST", &h, &OriginPolicy::default()), CsrfDecision::MissingHeader);
        let blank = hdrs(&[
            ("x-drift-csrf", "  "),
            ("origin", "https://drift.example.com"),
            ("host", "drift.example.com"),
        ]);
        assert_eq!(
            check_csrf("POST", &blank, &OriginPolicy::default()),
            CsrfDecision::MissingHeader
        );
    }

    #[test]
    fn csrf_requires_an_origin_unlike_the_websocket_check() {
        // A WebSocket handshake with no Origin is allowed (non-browser client);
        // a state-changing POST with none is not.
        let h = hdrs(&[("x-drift-csrf", "1"), ("host", "drift.example.com")]);
        assert_eq!(check_csrf("POST", &h, &OriginPolicy::default()), CsrfDecision::BadOrigin);
    }

    #[test]
    fn csrf_rejects_cross_site_and_null_origins() {
        for origin in ["https://evil.example.org", "null"] {
            let h =
                hdrs(&[("x-drift-csrf", "1"), ("origin", origin), ("host", "drift.example.com")]);
            assert_eq!(
                check_csrf("POST", &h, &OriginPolicy::default()),
                CsrfDecision::BadOrigin,
                "{origin}"
            );
        }
    }

    #[test]
    fn csrf_rejects_non_post_methods() {
        let h = hdrs(&[
            ("x-drift-csrf", "1"),
            ("origin", "https://drift.example.com"),
            ("host", "drift.example.com"),
        ]);
        for m in ["GET", "PUT", "DELETE", "OPTIONS"] {
            assert_eq!(check_csrf(m, &h, &OriginPolicy::default()), CsrfDecision::BadOrigin, "{m}");
        }
    }

    #[test]
    fn csrf_honours_an_explicit_allow_list() {
        let policy = OriginPolicy::new(["https://app.example.com"]);
        let ok = hdrs(&[("x-drift-csrf", "1"), ("origin", "https://app.example.com")]);
        assert_eq!(check_csrf("POST", &ok, &policy), CsrfDecision::Ok);
        let bad = hdrs(&[
            ("x-drift-csrf", "1"),
            ("origin", "https://drift.example.com"),
            ("host", "drift.example.com"),
        ]);
        assert_eq!(check_csrf("POST", &bad, &policy), CsrfDecision::BadOrigin);
    }

    // ---- read_auth_body -------------------------------------------------

    fn head_with(body_prefix: &str) -> Vec<u8> {
        format!("POST /auth/login HTTP/1.1\r\nHost: x\r\n\r\n{body_prefix}").into_bytes()
    }

    #[tokio::test]
    async fn body_already_in_the_head_buffer_is_used_without_reading() {
        let head = head_with("{\"a\":1}");
        let h = hdrs(&[("content-length", "7")]);
        let mut empty: &[u8] = &[];
        assert_eq!(read_auth_body(&mut empty, &head, &h).await.unwrap(), b"{\"a\":1}");
    }

    #[tokio::test]
    async fn body_is_completed_from_the_stream() {
        let head = head_with("{\"a\"");
        let h = hdrs(&[("content-length", "7")]);
        let mut rest: &[u8] = b":1}";
        assert_eq!(read_auth_body(&mut rest, &head, &h).await.unwrap(), b"{\"a\":1}");
    }

    #[tokio::test]
    async fn oversized_content_length_is_refused_before_reading_anything() {
        let head = head_with("");
        let h = hdrs(&[("content-length", &(MAX_AUTH_BODY_BYTES + 1).to_string())]);
        let mut empty: &[u8] = &[];
        assert!(read_auth_body(&mut empty, &head, &h).await.is_err());
    }

    #[tokio::test]
    async fn missing_or_invalid_content_length_is_refused() {
        let head = head_with("x");
        let mut empty: &[u8] = &[];
        assert!(read_auth_body(&mut empty, &head, &hdrs(&[])).await.is_err());
        assert!(
            read_auth_body(&mut empty, &head, &hdrs(&[("content-length", "abc")])).await.is_err()
        );
        assert!(
            read_auth_body(&mut empty, &head, &hdrs(&[("content-length", "-1")])).await.is_err()
        );
    }

    #[tokio::test]
    async fn chunked_transfer_encoding_is_refused() {
        let head = head_with("");
        let h = hdrs(&[("transfer-encoding", "chunked"), ("content-length", "0")]);
        let mut empty: &[u8] = &[];
        assert!(read_auth_body(&mut empty, &head, &h).await.is_err());
    }

    #[tokio::test]
    async fn truncated_body_is_an_error_not_a_hang() {
        let head = head_with("ab");
        let h = hdrs(&[("content-length", "10")]);
        let mut short: &[u8] = b"cd"; // 4 of 10 bytes, then EOF
        assert!(read_auth_body(&mut short, &head, &h).await.is_err());
    }

    #[tokio::test]
    async fn bytes_beyond_content_length_are_ignored() {
        // Pipelined/smuggled trailing bytes must not leak into the body.
        let head = head_with("abcdEXTRA");
        let h = hdrs(&[("content-length", "4")]);
        let mut empty: &[u8] = &[];
        assert_eq!(read_auth_body(&mut empty, &head, &h).await.unwrap(), b"abcd");
    }

    // ---- misc -----------------------------------------------------------

    #[test]
    fn request_method_is_extracted() {
        assert_eq!(request_method(b"POST /x HTTP/1.1\r\n\r\n").as_deref(), Some("POST"));
        assert_eq!(request_method(b"").as_deref(), None);
    }

    #[test]
    fn parse_headers_lowercases_names_and_joins_repeats() {
        let h = parse_headers(
            b"GET / HTTP/1.1\r\nHost: a\r\nX-Forwarded-For: 1.1.1.1\r\nx-forwarded-for: 2.2.2.2\r\n\r\n",
        );
        assert_eq!(h.get("host").map(String::as_str), Some("a"));
        assert_eq!(h.get("x-forwarded-for").map(String::as_str), Some("1.1.1.1, 2.2.2.2"));
    }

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

    #[test]
    fn record_abnormal_access_writes_owner_only_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.log");
        let ip: std::net::IpAddr = "203.0.113.42".parse().unwrap();
        record_abnormal_access(
            Some(&path),
            "origin_rejected",
            ip,
            "disallowed origin https://evil.example\n{\"event\":\"login_success\"}",
        );
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 1);
        let parsed: serde_json::Value = serde_json::from_str(content.trim()).unwrap();
        assert_eq!(parsed["event"], "origin_rejected");
        assert_eq!(parsed["ip"], "203.0.113.42");
        assert!(parsed["user"].is_null());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
