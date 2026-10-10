//! Small adapters between a WebSocket and the line streams `AgentLink` speaks.

use std::io;

use drift_core::agent_link::{LineSink, LineStream};
use futures::{SinkExt, StreamExt, future};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::protocol::MAX_MESSAGE_BYTES;

/// The WebSocket limits for every socket of the link: messages and frames both capped at
/// [`MAX_MESSAGE_BYTES`] (the library default would let a peer make us buffer 64 MiB), and the
/// write buffer bounded so a slow reader cannot make us queue without limit.
pub(crate) fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES))
        .max_write_buffer_size(MAX_MESSAGE_BYTES * 2)
}

/// Turns a WebSocket into the pair of line streams an `AgentLink` consumer uses: each text frame is
/// one line in, each line out is one text frame.
///
/// Reading ends at the peer's Close frame. Closing the sink sends a Close frame - do that when the
/// conversation is over, so the other side can tell a finished connection from a broken one.
/// Binary frames and over-long lines are errors: an ACP line is text, and the limit is the link's.
pub fn ws_into_lines<S>(ws: WebSocketStream<S>) -> (LineSink, LineStream)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (tx, rx) = ws.split();
    let stream =
        rx.take_while(|m| future::ready(!matches!(m, Ok(Message::Close(_))))).filter_map(|m| {
            future::ready(match m {
                Ok(Message::Text(t)) => Some(Ok(t.to_string())),
                Ok(Message::Binary(_)) => Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "binary frame on a text link",
                ))),
                Ok(_) => None, // ping / pong / raw frame: the library answers pings itself
                Err(e) => Some(Err(io::Error::other(e.to_string()))),
            })
        });
    let sink = tx.sink_map_err(|e| io::Error::other(e.to_string())).with(|line: String| {
        future::ready(if line.len() > MAX_MESSAGE_BYTES {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "line exceeds the link's size limit"))
        } else {
            Ok(Message::text(line))
        })
    });
    (Box::pin(sink), Box::pin(stream))
}
