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
use agent_client_protocol::{ConnectTo, Lines};
use futures::{SinkExt, StreamExt, future};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tracing::{error, info, warn};

/// Maximum bytes accepted for the HTTP request head before giving up.
const MAX_REQUEST_HEAD_BYTES: usize = 16 * 1024;

/// Serves the ACP protocol over WebSocket on `addr`, accepting concurrent
/// connections until the process is terminated. Each accepted connection
/// gets its own fully wired agent component sharing `state` (so sessions
/// are visible across connections, like consecutive stdio runs with
/// persistence).
pub(crate) async fn serve(
    addr: SocketAddr,
    secret: Option<String>,
    state: ServerState,
) -> AcpServerResult<()> {
    let listener = TcpListener::bind(addr).await.map_err(|e| {
        AcpServerError::ToolError(format!("failed to bind WebSocket listener on {addr}: {e}"))
    })?;
    info!("ACP WebSocket transport listening on ws://{addr}/acp");

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let secret = secret.clone();
                let state = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(stream, peer, secret, state).await {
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
async fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    secret: Option<String>,
    state: ServerState,
) -> AcpServerResult<()> {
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

    // One WS text frame == one JSON-RPC line, in both directions.
    let outgoing = ws_sink
        .sink_map_err(ws_to_io_error)
        .with(|line: String| future::ready(Ok::<Message, std::io::Error>(Message::text(line))));
    let incoming = ws_stream.filter_map(|item| {
        future::ready(match item {
            Ok(Message::Text(text)) => Some(Ok(text.to_string())),
            Ok(Message::Binary(bytes)) => match String::from_utf8(bytes.into()) {
                Ok(text) => Some(Ok(text)),
                Err(_) => Some(Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "non-UTF-8 binary WebSocket frame",
                ))),
            },
            // Control frames are handled by tungstenite (pong auto-replies);
            // a close frame ends the stream on the next poll.
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Close(_) | Message::Frame(_)) => None,
            Err(e) => Some(Err(ws_to_io_error(e))),
        })
    });

    // A fresh epoch per connection lets `ConnectionRegistry` entries this
    // connection inserts (one per session it's prompted) be told apart from
    // entries any other connection inserts for the same session id, so the
    // cleanup below removes exactly this connection's own entries -- see
    // `ConnectionRegistry`'s doc comment in `acp_server`.
    let epoch: crate::acp_server::ConnectionEpoch = Arc::new(());

    let result = AcpServer::agent_component(state.clone(), epoch.clone())
        .connect_to(Lines::new(outgoing, incoming))
        .await
        .map_err(AcpServerError::ProtocolError);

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
async fn read_request_head(stream: &mut TcpStream) -> AcpServerResult<Vec<u8>> {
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
async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) -> AcpServerResult<()> {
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
