//! `drift acp --attach`: ACP on standard input and output, served by a daemon that already runs.
//!
//! A client such as an editor starts an agent as a child process and talks to it over stdio. With
//! `--attach` that process is no agent: it relays each line to the daemon's WebSocket and each
//! message back, unread. The sessions, the configuration, the vault and the tools are the daemon's.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite};
use tokio::sync::watch;
use tokio_tungstenite::client_async_tls;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::Uri;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::acp_resume::{Resume, write_line};

/// Where the daemon of the packaged service listens.
pub(crate) const DEFAULT_TARGET: &str = "127.0.0.1:8765";

/// Where the variables for a session travel, in the `_meta` of the request that opens it.
pub(crate) const ENV_META_KEY: &str = "cc.leafai/env";
/// Marks a session that ends when its connection does, as it would with an agent of its own.
pub(crate) const END_META_KEY: &str = "cc.leafai/endOnDisconnect";

/// The daemon's `--listen-secret`, when it has one. Not an option: arguments are seen by everyone.
const SECRET_VAR: &str = "DRIFT_ATTACH_SECRET";

/// How long the daemon is given to answer and to close.
const CONNECT: Duration = Duration::from_secs(20);
const CLOSE: Duration = Duration::from_secs(5);

/// This process's variables that `patterns` name: a name, or the start of one followed by `*`.
pub(crate) fn environment(patterns: &[String]) -> Result<BTreeMap<String, String>, String> {
    let patterns: Vec<&str> = patterns.iter().map(|p| p.trim()).collect();
    if patterns.contains(&"*") {
        return Err("--attach-env: name what to pass; `*` would pass every variable".to_string());
    }
    let named = |name: &str| {
        patterns.iter().any(|p| match p.strip_suffix('*') {
            Some(start) => name.starts_with(start),
            None => name == *p,
        })
    };
    Ok(std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(name, _)| named(name))
        .collect())
}

/// The line, when it is a request that opens a session, marked with [`END_META_KEY`] and given `env`.
fn marked<'a>(line: &'a str, env: &BTreeMap<String, String>) -> Cow<'a, str> {
    let Ok(mut request) = serde_json::from_str::<Value>(line) else { return line.into() };
    let opens = matches!(
        request["method"].as_str(),
        Some("session/new" | "session/load" | "session/resume")
    );
    let Some(params) = request["params"].as_object_mut().filter(|_| opens) else {
        return line.into();
    };
    let meta = params.entry("_meta").or_insert_with(|| Value::Object(Default::default()));
    if !meta.is_object() {
        *meta = Value::Object(Default::default());
    }
    meta[END_META_KEY] = true.into();
    if !env.is_empty() {
        meta[ENV_META_KEY] = serde_json::json!(env);
    }
    request.to_string().into()
}

pub(crate) async fn run(
    target: &str,
    session: Option<String>,
    env: BTreeMap<String, String>,
) -> Result<(), String> {
    #[cfg(unix)]
    let socket = local_socket(target).await;
    #[cfg(not(unix))]
    let socket: Option<()> = None;
    // Variables such as a token go only to a daemon that is known to be this user's: over TCP
    // they would go to whatever holds the port.
    if socket.is_none() && !env.is_empty() {
        return Err(
            "--attach-env needs the socket of a drift daemon of this user on this machine. \
                    Is `drift acp --listen` running?"
                .to_string(),
        );
    }
    #[cfg(unix)]
    if let Some(socket) = socket {
        let request = "ws://localhost/acp".into_client_request().map_err(|e| e.to_string())?;
        let ws = tokio::time::timeout(CONNECT, tokio_tungstenite::client_async(request, socket))
            .await
            .map_err(|_| "the drift daemon did not answer on its socket".to_string())?
            .map_err(|e| format!("the drift daemon refused the connection: {e}"))?;
        tracing::info!("attached to the daemon on its socket");
        let (sink, stream) = ws.0.split();
        let stdin = tokio::io::BufReader::new(tokio::io::stdin());
        return relay(&Resume::new(session), &env, stdin, tokio::io::stdout(), sink, stream).await;
    }
    let secret = std::env::var(SECRET_VAR).ok().filter(|s| !s.is_empty());
    let uri = endpoint(target, secret.as_deref())?;
    let ws = tokio::time::timeout(CONNECT, connect(&uri))
        .await
        .map_err(|_| format!("the drift daemon at {} did not answer", shown(&uri)))??;
    tracing::info!("attached to the daemon at {}", shown(&uri));
    let (sink, stream) = ws.split();
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    relay(&Resume::new(session), &env, stdin, tokio::io::stdout(), sink, stream).await
}

/// The socket of the daemon at `target`, when that is a port of this machine. A daemon that has
/// none, such as one of another user, is reached over TCP.
#[cfg(unix)]
async fn local_socket(target: &str) -> Option<tokio::net::UnixStream> {
    let url = url::Url::parse(&format!("ws://{target}")).ok().filter(is_loopback)?;
    let path = crate::local_socket::path(url.port()?)?;
    let socket = tokio::net::UnixStream::connect(path).await.ok()?;
    crate::local_socket::is_ours(&socket).then_some(socket)
}

/// The WebSocket address of `target`: `host:port`, or a `ws://` or `wss://` URL.
fn endpoint(target: &str, secret: Option<&str>) -> Result<Uri, String> {
    if target == "acp" {
        // `drift --attach acp`: the option took the command for its address.
        return Err("--attach before `acp` needs `=`: --attach=127.0.0.1:8765".to_string());
    }
    let url = if target.contains("://") { target.to_string() } else { format!("ws://{target}") };
    let parsed = url::Url::parse(&url).map_err(|e| format!("--attach: not an address: {e}"))?;
    if !matches!(parsed.scheme(), "ws" | "wss") || parsed.host_str().is_none() {
        return Err("--attach takes host:port, or a ws:// or wss:// URL".to_string());
    }
    let mut parsed = parsed;
    if parsed.path() == "/" {
        parsed.set_path("/acp");
    }
    if let Some(secret) = secret {
        parsed.query_pairs_mut().append_pair("token", secret);
    }
    let has_secret = parsed.query_pairs().any(|(k, _)| k == "token");
    if has_secret && parsed.scheme() == "ws" && !is_loopback(&parsed) {
        return Err("--attach: the secret would cross the network in clear text; use wss://, or \
                    forward the port over SSH"
            .to_string());
    }
    parsed.as_str().parse().map_err(|_| "--attach: not an address".to_string())
}

fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// The address without its query, which can hold the secret.
fn shown(uri: &Uri) -> String {
    let scheme = uri.scheme_str().unwrap_or("ws");
    format!("{scheme}://{}{}", uri.authority().map_or("", |a| a.as_str()), uri.path())
}

async fn connect(
    uri: &Uri,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
> {
    let at = shown(uri);
    let failed = |why: String| {
        format!("no drift daemon at {at}: {why}. Is one running with `drift acp --listen`?")
    };
    let local = url::Url::parse(&uri.to_string()).is_ok_and(|u| is_loopback(&u));
    // A proxy of the environment is for other machines.
    let matcher = if local {
        hyper_util::client::proxy::matcher::Matcher::builder().build()
    } else {
        crate::agent_conn::proxy_matcher(None)
    };
    let socket =
        crate::agent_conn::peer_tcp(uri, &matcher).await.map_err(|e| failed(e.to_string()))?;
    let request = uri.clone().into_client_request().map_err(|e| failed(e.to_string()))?;
    client_async_tls(request, socket).await.map(|(ws, _)| ws).map_err(|e| match e {
        WsError::Http(response) if response.status().as_u16() == 401 => format!(
            "the daemon at {at} refused the connection: set {SECRET_VAR} to its --listen-secret \
             (a daemon that wants a login can be attached to only by its own user, on its machine)"
        ),
        other => failed(other.to_string()),
    })
}

/// Relays until the input ends, which is a success, or the daemon goes away, which is not.
async fn relay<R, W, Si, St>(
    resume: &Resume,
    env: &BTreeMap<String, String>,
    input: R,
    mut output: W,
    mut sink: Si,
    mut stream: St,
) -> Result<(), String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    Si: Sink<Message, Error = WsError> + Unpin,
    St: Stream<Item = Result<Message, WsError>> + Unpin,
{
    let mut lines = input.split(b'\n');
    // The requests that have no answer yet.
    let (unanswered, mut waiting) = watch::channel(HashSet::<String>::new());
    // Both directions are polled together, so that neither waits for the other to drain.
    let up = async {
        while let Some(line) = lines.next_segment().await.map_err(|e| format!("stdin: {e}"))? {
            let text = String::from_utf8(line).map_err(|_| "stdin: not UTF-8".to_string())?;
            let text = text.trim_end_matches('\r');
            if !text.trim().is_empty() {
                if let Some(id) = request_id(text) {
                    unanswered.send_modify(|ids| _ = ids.insert(id));
                }
                let text = marked(text, env);
                let text = resume.to_agent(&text).into_owned();
                sink.send(Message::Text(text.into())).await.map_err(|e| gone(&e.to_string()))?;
            }
        }
        // The daemon answers nothing once the connection is closing.
        let _ = tokio::time::timeout(CLOSE, waiting.wait_for(HashSet::is_empty)).await;
        sink.close().await.map_err(|e| gone(&e.to_string()))
    };
    let down = async {
        while let Some(message) = stream.next().await {
            let text = match message.map_err(|e| gone(&e.to_string()))? {
                Message::Text(text) => text,
                Message::Close(frame) => {
                    let why = frame.map(|f| f.reason.to_string()).unwrap_or_default();
                    return Err(gone(&why));
                }
                _ => continue,
            };
            write_line(&mut output, &resume.to_client(&text))
                .await
                .map_err(|e| format!("stdout: {e}"))?;
            if let Some(id) = answered_id(&text) {
                unanswered.send_modify(|ids| _ = ids.remove(&id));
            }
        }
        Err(gone(""))
    };
    tokio::pin!(up, down);
    tokio::select! {
        sent = &mut up => {
            sent?;
            // What the daemon still had to say comes before its own close.
            let _ = tokio::time::timeout(CLOSE, down).await;
            Ok(())
        }
        received = &mut down => received,
    }
}

/// The id of a request.
fn request_id(line: &str) -> Option<String> {
    let v: Value = serde_json::from_str(line).ok()?;
    v.get("method")?;
    v.get("id").map(Value::to_string)
}

/// The id of the request that an answer is for.
fn answered_id(line: &str) -> Option<String> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v.get("method").is_some() {
        return None;
    }
    v.get("id").map(Value::to_string)
}

fn gone(why: &str) -> String {
    let why = if why.is_empty() { String::new() } else { format!(" ({why})") };
    format!("the connection to the drift daemon ended{why}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_is_an_address_or_a_url() {
        let to = |t: &str, s: Option<&str>| endpoint(t, s).map(|u| u.to_string());
        assert_eq!(to(DEFAULT_TARGET, None).unwrap(), "ws://127.0.0.1:8765/acp");
        assert_eq!(to("wss://host.example/acp", None).unwrap(), "wss://host.example/acp");
        assert_eq!(
            to("wss://host.example", Some("a b&c")).unwrap(),
            "wss://host.example/acp?token=a+b%26c"
        );
        assert_eq!(to("[::1]:9", Some("s")).unwrap(), "ws://[::1]:9/acp?token=s");
        for bad in ["http://host", "ws://", "", "not an address"] {
            assert!(to(bad, None).is_err(), "{bad}");
        }
        assert!(to("10.0.0.2:8765", Some("s")).unwrap_err().contains("clear text"));
        assert!(to("ws://host.example/acp?token=s", None).is_err());
        assert!(to("10.0.0.2:8765", None).is_ok(), "without a secret it is the daemon's choice");
    }

    #[test]
    fn only_requests_that_open_a_session_are_marked() {
        let env = BTreeMap::from([("A".to_string(), "1".to_string())]);
        for method in ["session/new", "session/load", "session/resume"] {
            let line = format!(r#"{{"id":1,"method":"{method}","params":{{"_meta":{{"x":2}}}}}}"#);
            let sent: Value = serde_json::from_str(&marked(&line, &env)).unwrap();
            let meta = serde_json::json!({"x": 2, END_META_KEY: true, ENV_META_KEY: env});
            assert_eq!(sent["params"]["_meta"], meta);
            let sent: Value = serde_json::from_str(&marked(&line, &BTreeMap::new())).unwrap();
            assert_eq!(sent["params"]["_meta"], serde_json::json!({"x": 2, END_META_KEY: true}));
        }
        let prompt = r#"{"id":2,"method":"session/prompt","params":{}}"#;
        assert_eq!(marked(prompt, &env), prompt);
        assert!(environment(&["*".to_string()]).is_err());
        assert!(environment(&["PAT*".to_string()]).unwrap().contains_key("PATH"));
        assert!(environment(&["PAT".to_string()]).unwrap().is_empty());
    }

    #[test]
    fn the_secret_is_not_shown() {
        let uri = endpoint("127.0.0.1:1", Some("hunter2")).unwrap();
        assert_eq!(shown(&uri), "ws://127.0.0.1:1/acp");
    }
}
