//! Outbound ACP connections to another drift.
//!
//! Credentials exist only while the dial is in progress. They are not written
//! to `agent-peers.yaml`, not returned to the model, and not logged.
//! See `docs/agent-peers.md`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::prompt_mode::PromptMode;
use futures_util::{SinkExt, StreamExt};
use hyper_util::client::proxy::matcher::Matcher;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, client_async_tls};

use crate::agent_oauth::OAuthStore;
use crate::agent_peers::{PeerAuth, PeerDraft, PeerError, PeerStore};
use drift_tools::UserPrompter;

const MAX_REPLY_CHARS: usize = 100_000;

fn depths() -> &'static Mutex<HashMap<String, u32>> {
    static DEPTHS: OnceLock<Mutex<HashMap<String, u32>>> = OnceLock::new();
    DEPTHS.get_or_init(|| Mutex::new(HashMap::new()))
}

type PeerKey = (PathBuf, String);

fn live() -> &'static Mutex<HashMap<PeerKey, Arc<AcpClient>>> {
    static LIVE: OnceLock<Mutex<HashMap<PeerKey, Arc<AcpClient>>>> = OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(HashMap::new()))
}

// Serialize allocation of persisted handles and OAuth credentials. Never hold
// the registry mutex across network I/O.
fn open_gate() -> &'static tokio::sync::Mutex<()> {
    static GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn live_key(dir: &Path, key: &str) -> PeerKey {
    (dir.to_path_buf(), key.to_string())
}

fn live_peer(dir: &Path, key: &str) -> Option<Arc<AcpClient>> {
    live()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&live_key(dir, key))
        .filter(|client| client.connected())
        .cloned()
}

/// Holds the brother-depth of the prompt currently running in `session`.
pub struct BrotherDepthGuard {
    session: String,
}

impl BrotherDepthGuard {
    pub fn enter(session: &str, depth: u32) -> Self {
        depths().lock().unwrap_or_else(|p| p.into_inner()).insert(session.to_string(), depth);
        Self { session: session.to_string() }
    }
}

impl Drop for BrotherDepthGuard {
    fn drop(&mut self) {
        depths().lock().unwrap_or_else(|p| p.into_inner()).remove(&self.session);
    }
}

pub fn depth_from_meta(meta: Option<&serde_json::Map<String, Value>>) -> u32 {
    meta.and_then(|map| map.get("brotherDepth"))
        .and_then(|value| value.as_u64())
        .unwrap_or(0)
        .min(u64::from(u32::MAX)) as u32
}

pub(crate) fn session_depth(session_id: &str) -> u32 {
    depths().lock().unwrap_or_else(|p| p.into_inner()).get(session_id).copied().unwrap_or(0)
}

struct Secret(String);

impl Drop for Secret {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        bytes.fill(0);
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(redacted)")
    }
}

/// Build a proxy matcher for a peer connection. An explicit per-peer proxy URL
/// overrides environment proxy variables for both `ws://` and `wss://` targets.
pub(crate) fn proxy_matcher(proxy: Option<&str>) -> Matcher {
    match proxy {
        Some(url) => Matcher::builder().http(url).https(url).build(),
        None => Matcher::from_env(),
    }
}

/// A WebSocket uses the same proxy policy as HTTPS/HTTP requests. HTTP CONNECT
/// tunnels the connection; TLS still authenticates the destination, not the proxy.
pub(crate) async fn peer_tcp(
    uri: &tokio_tungstenite::tungstenite::http::Uri,
    matcher: &Matcher,
) -> Result<TcpStream, &'static str> {
    let tls = uri.scheme_str() == Some("wss");
    let host = uri.host().ok_or("invalid peer address")?;
    let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
    let authority = host_port(host, port);
    let proxy_target = format!("{}://{authority}/", if tls { "https" } else { "http" })
        .parse()
        .map_err(|_| "invalid peer address")?;
    let Some(proxy) = matcher.intercept(&proxy_target) else {
        return TcpStream::connect((host.trim_matches(['[', ']']), port))
            .await
            .map_err(|_| "peer TCP connection failed");
    };
    let endpoint = proxy.uri();
    if endpoint.scheme_str() != Some("http") {
        return Err("peer proxy must be an HTTP CONNECT proxy");
    }
    let proxy_host = endpoint.host().ok_or("invalid peer proxy")?;
    let mut stream = TcpStream::connect((
        proxy_host.trim_matches(['[', ']']),
        endpoint.port_u16().unwrap_or(80),
    ))
    .await
    .map_err(|_| "peer proxy connection failed")?;
    let mut head = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = proxy.basic_auth() {
        let auth = auth.to_str().map_err(|_| "invalid peer proxy credentials")?;
        head.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.map_err(|_| "peer proxy connection failed")?;
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        if response.len() >= 16384 {
            return Err("invalid peer proxy response");
        }
        response.push(stream.read_u8().await.map_err(|_| "peer proxy connection failed")?);
    }
    let status = std::str::from_utf8(&response)
        .ok()
        .and_then(|s| s.lines().next())
        .and_then(|s| s.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok());
    match status {
        Some(200) => Ok(stream),
        Some(407) => Err("peer proxy authentication required"),
        _ => Err("peer proxy refused CONNECT"),
    }
}

type RpcResult = Result<(Value, String), &'static str>;

struct PendingRpc {
    reply: oneshot::Sender<RpcResult>,
    prompt_session: Option<String>,
    history_session: Option<String>,
    text: String,
}

enum WireCommand {
    Request { id: i64, frame: Value, pending: PendingRpc },
    Notification(Value),
}

struct AcpClient {
    tx: mpsc::UnboundedSender<WireCommand>,
    updates: tokio::sync::broadcast::Sender<Value>,
    stop: CancellationToken,
    next_id: AtomicI64,
    capabilities: Mutex<Value>,
    attached: Arc<Mutex<HashSet<String>>>,
    session_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl AcpClient {
    async fn connect(
        url: &str,
        cookie: Option<&str>,
        proxy: Option<&str>,
    ) -> Result<Self, &'static str> {
        let mut request = url.into_client_request().map_err(|_| "connection failed")?;
        if let Some(cookie) = cookie {
            let header = format!("drift_session={cookie}");
            let value = header.parse().map_err(|_| "authentication failed")?;
            request.headers_mut().insert("cookie", value);
        }
        let ws = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let socket = peer_tcp(request.uri(), &proxy_matcher(proxy)).await?;
            client_async_tls(request, socket).await.map(|(ws, _)| ws).map_err(|e| {
                use tokio_tungstenite::tungstenite::Error;
                match e {
                    Error::Tls(_) => "peer TLS handshake failed",
                    Error::Http(response) if response.status().as_u16() == 401 => {
                        "peer authentication failed"
                    }
                    Error::Http(response) if response.status().as_u16() == 403 => {
                        "peer connection forbidden"
                    }
                    Error::Http(_) => "peer WebSocket upgrade refused",
                    _ => "peer WebSocket handshake failed",
                }
            })
        })
        .await
        .map_err(|_| "peer connection timed out")??;
        let (tx, rx) = mpsc::unbounded_channel();
        let stop = CancellationToken::new();
        let (updates, _) = tokio::sync::broadcast::channel(256);
        let attached = Arc::new(Mutex::new(HashSet::new()));
        tokio::spawn(run_wire(ws, rx, stop.clone(), updates.clone(), attached.clone()));
        Ok(Self {
            tx,
            updates,
            stop,
            next_id: AtomicI64::new(1),
            capabilities: Mutex::new(Value::Null),
            attached,
            session_locks: Mutex::new(HashMap::new()),
        })
    }

    fn connected(&self) -> bool {
        !self.stop.is_cancelled() && !self.tx.is_closed()
    }

    async fn handshake(&self) -> Result<(), &'static str> {
        let result = self
            .rpc("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}, "_meta":{"cc.leafai/peerClient":true}}), None)
            .await?
            .0;
        *self.capabilities.lock().unwrap_or_else(|p| p.into_inner()) =
            result.get("agentCapabilities").cloned().unwrap_or(Value::Null);
        Ok(())
    }

    fn session_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.session_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    fn attached(&self, id: &str) -> bool {
        self.attached.lock().unwrap_or_else(|p| p.into_inner()).contains(id)
    }

    fn attach(&self, id: &str) {
        self.attached.lock().unwrap_or_else(|p| p.into_inner()).insert(id.to_string());
    }

    fn detach(&self, id: &str) {
        self.attached.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
    }

    fn supports_queue(&self) -> bool {
        let caps = self.capabilities.lock().unwrap_or_else(|p| p.into_inner());
        caps.get("_meta")
            .and_then(|m| m.get(crate::acp_server::SESSION_QUEUE_CAPABILITY))
            .is_some_and(|v| {
                v["version"] == 1 && v["enqueue"] == crate::acp_server::SESSION_ENQUEUE_METHOD
            })
    }

    fn supports_attachment(&self) -> bool {
        let capabilities = self.capabilities.lock().unwrap_or_else(|p| p.into_inner());
        capabilities
            .get("_meta")
            .and_then(|meta| meta.get(crate::acp_server::SESSION_ATTACH_CAPABILITY))
            .is_some_and(|extension| {
                extension.get("version").and_then(Value::as_u64) == Some(1)
                    && extension.get("attach").and_then(Value::as_str)
                        == Some(crate::acp_server::SESSION_ATTACH_METHOD)
                    && extension.get("detach").and_then(Value::as_str)
                        == Some(crate::acp_server::SESSION_DETACH_METHOD)
            })
    }

    fn describe(&self, mut body: Value) -> Value {
        let mut ids: Vec<_> =
            self.attached.lock().unwrap_or_else(|p| p.into_inner()).iter().cloned().collect();
        ids.sort();
        body["attached_sessions"] = json!(ids);
        body["capabilities"] = self.capabilities.lock().unwrap_or_else(|p| p.into_inner()).clone();
        body
    }

    async fn rpc(&self, method: &str, params: Value, prompt_session: Option<&str>) -> RpcResult {
        if !self.connected() {
            return Err("peer connection closed");
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, rx) = oneshot::channel();
        let history_session = (method == "session/load")
            .then(|| params.get("sessionId").and_then(Value::as_str).map(str::to_string))
            .flatten();
        let wait_for_turn = prompt_session.is_some()
            || (method == crate::acp_server::SESSION_ENQUEUE_METHOD && params["notify"] == false);
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        self.tx
            .send(WireCommand::Request {
                id,
                frame,
                pending: PendingRpc {
                    reply,
                    prompt_session: prompt_session.map(str::to_string),
                    history_session,
                    text: String::new(),
                },
            })
            .map_err(|_| "peer connection closed")?;
        // Do not replay a request after transport loss: the peer may have
        // already executed it. Non-prompt control operations have a deadline.
        if wait_for_turn {
            rx.await.map_err(|_| "peer connection closed")?
        } else {
            tokio::time::timeout(std::time::Duration::from_secs(60), rx)
                .await
                .map_err(|_| "peer request timed out")?
                .map_err(|_| "peer connection closed")?
        }
    }

    fn cancel(&self, id: &str) -> Result<(), &'static str> {
        self.tx
            .send(WireCommand::Notification(json!({
                "jsonrpc":"2.0", "method":"session/cancel","params":{"sessionId":id}
            })))
            .map_err(|_| "peer connection closed")
    }
}

/// One reader owns the wire and routes concurrent responses by RPC id and
/// streaming chunks by ACP session id. A cancelled caller never steals another
/// caller's response. Server requests for approval fail closed.
async fn run_wire(
    mut ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    mut rx: mpsc::UnboundedReceiver<WireCommand>,
    stop: CancellationToken,
    updates: tokio::sync::broadcast::Sender<Value>,
    attached: Arc<Mutex<HashSet<String>>>,
) {
    let mut pending: HashMap<i64, PendingRpc> = HashMap::new();
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            command = rx.recv() => {
                let Some(command) = command else { break };
                let frame = match command {
                    WireCommand::Request { id, frame, pending: call } => {
                        if call.reply.is_closed() { continue; }
                        if let Some(session) = &call.prompt_session
                            && pending.values().any(|p| p.prompt_session.as_ref() == Some(session)) {
                            let _ = call.reply.send(Err("session already has a pending prompt"));
                            continue;
                        }
                        pending.insert(id, call);
                        frame
                    }
                    WireCommand::Notification(frame) => frame,
                };
                if ws.send(Message::text(frame.to_string())).await.is_err() { break; }
            }
            message = ws.next() => {
                let Some(Ok(message)) = message else { break };
                if message.is_close() { break; }
                if message.is_ping() {
                    if ws.flush().await.is_err() { break; }
                    continue;
                }
                if !message.is_text() { continue; }
                let Ok(frame) = serde_json::from_str::<Value>(message.to_text().unwrap_or("")) else { break };
                if let Some(method) = frame.get("method").and_then(Value::as_str) {
                    if let Some(id) = frame.get("id") {
                        let reply = if method == "session/request_permission" {
                            json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}})
                        } else {
                            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not supported"}})
                        };
                        if ws.send(Message::text(reply.to_string())).await.is_err() { break; }
                    } else if method == crate::acp_server::SESSION_REVOKED_METHOD {
                        if let Some(id) = frame.pointer("/params/sessionId").and_then(Value::as_str) {
                            attached.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
                            let _ = updates.send(frame.clone());
                        }
                    } else if method == "session/update" {
                        let _ = updates.send(frame.clone());
                        if let Some(session) = frame.pointer("/params/sessionId").and_then(Value::as_str) {
                            if let Some(text) = chunk_text(&frame) {
                                for call in pending.values_mut().filter(|p| p.prompt_session.as_deref() == Some(session)) {
                                    push_capped(&mut call.text, &text);
                                }
                            }
                            let update = &frame["params"]["update"];
                            let kind = update["sessionUpdate"].as_str();
                            let prefix = match kind {
                                Some("user_message_chunk") => Some("User: "),
                                Some("agent_message_chunk") => Some("Agent: "),
                                _ => None,
                            };
                            if let Some(prefix) = prefix
                                && let Some(text) = update["content"]["text"].as_str() {
                                for call in pending.values_mut().filter(|p| p.history_session.as_deref() == Some(session)) {
                                    push_capped(&mut call.text, prefix);
                                    push_capped(&mut call.text, text);
                                    push_capped(&mut call.text, "\n");
                                }
                            }
                        }
                    }
                    continue;
                }
                if let Some(id) = frame.get("id").and_then(Value::as_i64)
                    && let Some(call) = pending.remove(&id) {
                    let result = if frame.get("error").is_some() {
                        match frame.pointer("/error/message").and_then(Value::as_str) {
                            Some("session is not active or not accessible") => Err("session is not active or not accessible"),
                            Some("session not found or not accessible") => Err("session not found or not accessible"),
                            _ => Err("the peer rejected the request"),
                        }
                    } else {
                        Ok((frame.get("result").cloned().unwrap_or(Value::Null), call.text))
                    };
                    let _ = call.reply.send(result);
                }
            }
        }
    }
    stop.cancel();
    let _ = updates.send(json!({"method":"_peer/disconnected"}));
    for (_, call) in pending {
        let _ = call.reply.send(Err("peer connection closed"));
    }
}

fn chunk_text(frame: &Value) -> Option<String> {
    let update = frame.get("params")?.get("update")?;
    if update.get("sessionUpdate").and_then(|v| v.as_str()) != Some("agent_message_chunk") {
        return None;
    }
    update.get("content")?.get("text")?.as_str().map(str::to_string)
}

fn push_capped(buf: &mut String, text: &str) {
    let room = MAX_REPLY_CHARS.saturating_sub(buf.chars().count());
    if room == 0 {
        return;
    }
    buf.extend(text.chars().take(room));
}

fn host_port(address: &str, port: u16) -> String {
    format!("{address}:{port}")
}

fn ws_url(address: &str, port: u16, tls: bool, token: Option<&str>) -> String {
    let scheme = if tls { "wss" } else { "ws" };
    match token {
        Some(token) => {
            format!("{scheme}://{}/acp?token={}", host_port(address, port), percent_encode(token))
        }
        None => format!("{scheme}://{}/acp", host_port(address, port)),
    }
}

fn http_origin(address: &str, port: u16, tls: bool) -> String {
    let scheme = if tls { "https" } else { "http" };
    if port == if tls { 443 } else { 80 } {
        format!("{scheme}://{address}")
    } else {
        format!("{scheme}://{}", host_port(address, port))
    }
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::new();
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn session_cookie(header: &str) -> Option<String> {
    for part in header.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        if name == "drift_session" && !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

async fn login(
    origin: &str,
    username: &str,
    password: &str,
    proxy: Option<&str>,
) -> Result<String, String> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10));
    if let Some(url) = proxy {
        builder =
            builder.proxy(reqwest::Proxy::all(url).map_err(|_| "invalid peer proxy".to_string())?);
    }
    let client = builder.build().map_err(|_| "connection failed".to_string())?;
    let response = client
        .post(format!("{origin}/auth/login"))
        .header("origin", origin)
        .header("x-drift-csrf", "1")
        .json(&json!({"username": username, "password": password}))
        .send()
        .await
        .map_err(|_| "connection failed".to_string())?;
    if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err("too many attempts".to_string());
    }
    if !response.status().is_success() {
        return Err("authentication failed".to_string());
    }
    let header = response
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    session_cookie(header).ok_or_else(|| "authentication failed".to_string())
}

pub(crate) fn drift_dir() -> Result<PathBuf, String> {
    dirs::home_dir()
        .map(|home| home.join(".drift"))
        .ok_or_else(|| "HOME directory not found".to_string())
}

fn store_error(error: PeerError) -> String {
    error.to_string()
}

#[allow(clippy::too_many_arguments)]
async fn dial(
    record_tls: bool,
    address: &str,
    port: u16,
    auth: PeerAuth,
    proxy: Option<&str>,
    prompter: Option<&dyn UserPrompter>,
    dir: &Path,
    key: &str,
) -> Result<AcpClient, String> {
    let target = format!("{address}:{port}");
    let client = match auth {
        PeerAuth::Token => {
            let Some(prompter) = prompter else {
                return Err("no interactive user available".into());
            };
            let purpose = format!(
                "{}Listen secret for {target}. Type it in the comment. It is not sent to the model.",
                channel_note(record_tls, address)
            );
            let Some(secret) = prompter.ask_secret(&purpose).await else {
                return Err("user declined".into());
            };
            let secret = Secret(secret);
            let url = ws_url(address, port, record_tls, Some(secret.0.as_str()));
            let client = AcpClient::connect(&url, None, proxy).await.map_err(str::to_string)?;
            drop(secret);
            client.handshake().await.map_err(str::to_string)?;
            client
        }
        PeerAuth::Password => {
            let Some(prompter) = prompter else {
                return Err("no interactive user available".into());
            };
            let Some(username) = prompter
                .ask_secret(&format!(
                    "{}Username for {target}. Type it in the comment.",
                    channel_note(record_tls, address)
                ))
                .await
            else {
                return Err("user declined".into());
            };
            let Some(password) = prompter
                .ask_secret(&format!(
                    "{}Password for {username} at {target}. Type it in the comment. It is not sent to the model.",
                    channel_note(record_tls, address)
                ))
                .await
            else {
                return Err("user declined".into());
            };
            let username = Secret(username);
            let password = Secret(password);
            let origin = http_origin(address, port, record_tls);
            let cookie = login(&origin, username.0.as_str(), password.0.as_str(), proxy).await?;
            drop(password);
            drop(username);
            let cookie = Secret(cookie);
            let url = ws_url(address, port, record_tls, None);
            let client = AcpClient::connect(&url, Some(cookie.0.as_str()), proxy)
                .await
                .map_err(str::to_string)?;
            drop(cookie);
            client.handshake().await.map_err(str::to_string)?;
            client
        }
        PeerAuth::Google | PeerAuth::Github | PeerAuth::Gitlab => {
            oauth_dial(record_tls, address, port, auth, proxy, prompter, dir, key).await?
        }
    };
    Ok(client)
}

pub async fn list_peers() -> Result<Value, String> {
    list_peers_at(&drift_dir()?)
}

pub fn list_peers_at(dir: &Path) -> Result<Value, String> {
    let store = PeerStore::load(&PeerStore::path_in(dir)).map_err(store_error)?;
    let peers: Vec<Value> = store
        .peers()
        .iter()
        .map(|peer| match live_peer(dir, &peer.key) {
            Some(client) => client.describe(peer.to_tool_json(true)),
            None => {
                let mut body = peer.to_tool_json(false);
                body["attached_sessions"] = json!([]);
                body
            }
        })
        .collect();
    Ok(json!({"peers": peers}))
}

pub async fn open_peer(
    session_id: &str,
    draft: PeerDraft,
    prompter: Option<&dyn UserPrompter>,
) -> Result<Value, String> {
    open_peer_at(session_id, &drift_dir()?, draft, prompter).await
}

pub async fn reopen_peer(
    session_id: &str,
    key: &str,
    prompter: Option<&dyn UserPrompter>,
) -> Result<Value, String> {
    let dir = drift_dir()?;
    let store = PeerStore::load(&PeerStore::path_in(&dir)).map_err(store_error)?;
    let record = store.get(key).ok_or("no such agent")?;
    let draft = PeerDraft {
        address: record.address.clone(),
        port: record.port,
        tls: Some(record.tls),
        auth: record.auth,
        description: None,
        proxy: record.proxy.clone(),
    };
    open_peer_at(session_id, &dir, draft, prompter).await
}

pub async fn enter_session(key: &str, id: &str) -> Result<(), String> {
    let client = live_peer(&drift_dir()?, key).ok_or("peer is disconnected; open it first")?;
    let lock = client.session_lock(id);
    let _guard = lock.lock().await;
    ensure_attached(&client, id).await
}

pub fn subscribe_peer(key: &str) -> Result<tokio::sync::broadcast::Receiver<Value>, String> {
    let client = live_peer(&drift_dir()?, key).ok_or("peer is disconnected; open it first")?;
    Ok(client.updates.subscribe())
}

pub async fn open_peer_at(
    session_id: &str,
    dir: &Path,
    draft: PeerDraft,
    prompter: Option<&dyn UserPrompter>,
) -> Result<Value, String> {
    if session_depth(session_id) >= 1 {
        return Err("agent_open is not available from a peer session".into());
    }
    let _guard = open_gate().lock().await;
    let mut store = PeerStore::load(&PeerStore::path_in(dir)).map_err(store_error)?;
    let known_keys: HashSet<_> = store.peers().iter().map(|p| p.key.clone()).collect();
    let record = store.upsert(draft).map_err(store_error)?.clone();
    let is_new = !known_keys.contains(&record.key);
    if is_new {
        forget_refresh(dir, &record.key);
    }
    if let Some(client) = live_peer(dir, &record.key) {
        store.save().map_err(store_error)?;
        return Ok(client.describe(record.to_tool_json(true)));
    }
    let client = match dial(
        record.tls,
        &record.address,
        record.port,
        record.auth,
        record.proxy.as_deref(),
        prompter,
        dir,
        &record.key,
    )
    .await
    {
        Ok(client) => Arc::new(client),
        Err(error) => {
            if is_new {
                forget_refresh(dir, &record.key);
            }
            return Err(error);
        }
    };
    if let Err(error) = store.save() {
        if is_new {
            forget_refresh(dir, &record.key);
        }
        return Err(store_error(error));
    }
    let body = client.describe(record.to_tool_json(true));
    live().lock().unwrap_or_else(|p| p.into_inner()).insert(live_key(dir, &record.key), client);
    Ok(body)
}

fn required_arg<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    args.get(name)
        .and_then(Value::as_str)
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| format!("{name} is required"))
}

async fn remote_session(client: &AcpClient, id: &str) -> Result<Value, String> {
    let mut cursor: Option<String> = None;
    let mut seen = HashSet::new();
    loop {
        let params = match &cursor {
            Some(c) => json!({"cursor":c}),
            None => json!({}),
        };
        let (result, _) = client.rpc("session/list", params, None).await?;
        if let Some(entry) = result.get("sessions").and_then(Value::as_array).and_then(|sessions| {
            sessions.iter().find(|s| s.get("sessionId").and_then(Value::as_str) == Some(id))
        }) {
            return Ok(entry.clone());
        }
        let Some(next) = result.get("nextCursor").and_then(Value::as_str) else { break };
        if !seen.insert(next.to_string()) {
            return Err("invalid session list cursor".into());
        }
        cursor = Some(next.to_string());
    }
    Err("no such remote session".into())
}

async fn attach_existing(client: &AcpClient, id: &str, method: &str) -> Result<Value, String> {
    let entry = remote_session(client, id).await?;
    resume_or_load(client, id, method, &entry).await
}

async fn resume_or_load(
    client: &AcpClient,
    id: &str,
    method: &str,
    entry: &Value,
) -> Result<Value, String> {
    let cwd = entry
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or("remote session has no working directory")?;
    let mut params = json!({"sessionId":id,"cwd":cwd,"mcpServers":[]});
    if method == "session/load" {
        params["_meta"] = json!({"cc.leafai/replayBeforeResponse":true});
    }
    let (mut result, history) = client.rpc(method, params, None).await?;
    client.attach(id);
    if method == "session/load" && result.is_object() {
        result["history"] = json!(history);
    }
    Ok(result)
}

async fn explicit_attachment(client: &AcpClient, id: &str, attach: bool) -> Result<Value, String> {
    if !client.supports_attachment() {
        return Err("peer does not advertise the Drift session attachment extension; use resume for an existing session".into());
    }
    let method = if attach {
        crate::acp_server::SESSION_ATTACH_METHOD
    } else {
        crate::acp_server::SESSION_DETACH_METHOD
    };
    let (result, _) = client.rpc(method, json!({"sessionId":id}), None).await?;
    if attach {
        client.attach(id);
    } else {
        client.detach(id);
    }
    Ok(result)
}

async fn ensure_attached(client: &AcpClient, id: &str) -> Result<(), String> {
    if client.attached(id) {
        return Ok(());
    }
    let entry = remote_session(client, id).await?;
    if client.supports_attachment()
        && entry.pointer("/_meta/active").and_then(Value::as_bool) == Some(true)
    {
        explicit_attachment(client, id, true).await?;
    } else {
        resume_or_load(client, id, "session/resume", &entry).await?;
    }
    Ok(())
}

/// Validate a model-facing tool's fields before accessing any peer.
fn check_fields(args: &Value, allowed: &[&str]) -> Result<(), String> {
    let fields = args.as_object().ok_or("tool arguments must be an object")?;
    if let Some(key) = fields.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(format!("unexpected argument: {key}"));
    }
    Ok(())
}

fn session_args(args: &Value) -> Result<(), String> {
    check_fields(args, &["agent_key", "action", "session_id", "cwd", "cursor", "state"])?;
    required_arg(args, "agent_key")?;
    let action = required_arg(args, "action")?;
    let allowed = match action {
        "list" => &["agent_key", "action", "cwd", "cursor", "state"][..],
        "new" => {
            required_arg(args, "cwd")?;
            &["agent_key", "action", "cwd"][..]
        }
        "attach" | "detach" | "resume" | "load" | "abort" | "close" | "delete" => {
            required_arg(args, "session_id")?;
            &["agent_key", "action", "session_id"][..]
        }
        _ => {
            return Err("unsupported agent_session action; use agent_prompt to send prompts".into());
        }
    };
    check_fields(args, allowed)?;
    for field in ["cwd", "cursor", "state"] {
        if args.get(field).is_some_and(|v| !v.is_string()) {
            return Err(format!("{field} must be a string"));
        }
    }
    if args.get("state").is_some_and(|v| !matches!(v.as_str(), Some("all" | "active" | "running")))
    {
        return Err("state must be all, active or running".into());
    }
    Ok(())
}

pub async fn agent_session(args: &Value) -> Result<Value, String> {
    agent_session_at(&drift_dir()?, args).await
}

async fn agent_session_at(dir: &Path, args: &Value) -> Result<Value, String> {
    session_args(args)?;
    talk_at(dir, args).await
}

/// A checked `agent_prompt` call: its mode, and what [`talk`] takes to carry it out.
pub(crate) fn prompt_call(args: &Value, depth: u32) -> Result<(PromptMode, Value), String> {
    let mode = PromptMode::parse(args, depth)?;
    check_fields(args, &["agent_key", "session_id", "prompt", "mode"])?;
    let agent_key = required_arg(args, "agent_key")?;
    let session_id = required_arg(args, "session_id")?;
    let prompt = required_arg(args, "prompt")?;
    let call = json!({"agent_key":agent_key,"session_id":session_id,"action":"prompt",
        "prompt":prompt,"notify":mode == PromptMode::Notify});
    Ok((mode, call))
}

/// Attaches to the session a call is for, so that a peer or a session that cannot be reached is
/// said at once, not only when a reply is due.
pub(crate) async fn reach(dir: &Path, call: &Value) -> Result<(), String> {
    let key = required_arg(call, "agent_key")?;
    let id = required_arg(call, "session_id")?;
    let client = live_peer(dir, key).ok_or("peer is disconnected; call agent_open first")?;
    let lock = client.session_lock(id);
    let _guard = lock.lock().await;
    ensure_attached(&client, id).await
}

/// Compatibility dispatcher used internally by /peer and interactive chat.
/// Unlike the model-facing agent_prompt, a human send without --notify
/// remains synchronous.
pub async fn talk(args: &Value) -> Result<Value, String> {
    talk_at(&drift_dir()?, args).await
}

pub async fn talk_at(dir: &Path, args: &Value) -> Result<Value, String> {
    talk_at_cancellable(dir, args, None).await
}

pub async fn talk_cancellable(
    args: &Value,
    cancel: &crate::acp_server::CancelToken,
) -> Result<Value, String> {
    talk_at_cancellable(&drift_dir()?, args, Some(cancel)).await
}

async fn talk_at_cancellable(
    dir: &Path,
    args: &Value,
    cancel: Option<&crate::acp_server::CancelToken>,
) -> Result<Value, String> {
    let key = required_arg(args, "agent_key")?;
    let action = match args.get("action") {
        Some(v) => v.as_str().ok_or("invalid remote session action")?,
        None if args.get("prompt").is_some() => "prompt",
        None => return Err("action is required".into()),
    };
    let client = live_peer(dir, key).ok_or("peer is disconnected; call agent_open first")?;
    let mut body = json!({"agent_key":key,"action":action});
    match action {
        "list" => {
            let mut params = json!({});
            for field in ["cwd", "cursor"] {
                if let Some(v) = args.get(field) {
                    params[field] = json!(v.as_str().ok_or("invalid list argument")?);
                }
            }
            let (result, _) = client.rpc("session/list", params, None).await?;
            let sessions = result
                .get("sessions")
                .and_then(Value::as_array)
                .ok_or("invalid session list response")?;
            let state = args
                .get("state")
                .map(|v| v.as_str().ok_or("invalid session state"))
                .transpose()?
                .unwrap_or("all");
            if !matches!(state, "all" | "active" | "running") {
                return Err("state must be all, active or running".into());
            }
            body["sessions"] = json!(
                    sessions
                        .iter()
                        .filter(|session| match state {
                            "active" =>
                                session.pointer("/_meta/active").and_then(Value::as_bool)
                                    == Some(true),
                            "running" =>
                                session.pointer("/_meta/running").and_then(Value::as_bool)
                                    == Some(true),
                            _ => true,
                        })
                        .collect::<Vec<_>>()
                );
            body["state"] = json!(state);
            if let Some(cursor) = result.get("nextCursor") {
                body["next_cursor"] = cursor.clone();
            }
        }
        "new" => {
            let cwd = required_arg(args, "cwd")?;
            let (result, _) =
                client.rpc("session/new", json!({"cwd":cwd,"mcpServers":[]}), None).await?;
            let id = result
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or("peer did not return a session id")?;
            client.attach(id);
            body["session_id"] = json!(id);
            body["result"] = result;
        }
        "cancel" | "abort" => {
            let id = required_arg(args, "session_id")?;
            client.cancel(id)?;
            body["session_id"] = json!(id);
            body["cancel_sent"] = json!(true);
        }
        "attach" | "detach" => {
            let id = required_arg(args, "session_id")?;
            body["session_id"] = json!(id);
            // Do not detach a local in-flight prompt and silently lose its text.
            // An observer can detach while another connection drives the turn.
            let lock = client.session_lock(id);
            let _guard = lock.try_lock().map_err(|_| "session has a local operation in flight")?;
            body["result"] = explicit_attachment(&client, id, action == "attach").await?;
        }
        "resume" | "load" | "prompt" | "close" | "delete" => {
            let id = required_arg(args, "session_id")?;
            body["session_id"] = json!(id);
            let lock = client.session_lock(id);
            let _guard = if let Some(cancel) = cancel {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err("Peer operation cancelled before dispatch".into()),
                    guard = lock.lock() => guard,
                }
            } else {
                lock.lock().await
            };
            match action {
                "resume" | "load" => {
                    let method = if action == "resume" { "session/resume" } else { "session/load" };
                    body["result"] = attach_existing(&client, id, method).await?;
                }
                "prompt" => {
                    let prompt = required_arg(args, "prompt")?;
                    let notify = args
                        .get("notify")
                        .map(|v| v.as_bool().ok_or("notify must be boolean"))
                        .transpose()?
                        .unwrap_or(false);
                    if notify && !client.supports_queue() {
                        return Err("peer does not support acknowledged prompt queues".into());
                    }
                    if let Some(cancel) = cancel {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => return Err("Peer prompt cancelled before dispatch".into()),
                            result = ensure_attached(&client,id) => result?,
                        }
                        if cancel.is_cancelled() {
                            return Err("Peer prompt cancelled before dispatch".into());
                        }
                    } else {
                        ensure_attached(&client, id).await?;
                    }
                    if client.supports_queue() {
                        // The queue-capable RPC returns its own correlated result.
                        // Do not hold the local attachment lock while waiting for
                        // the turn; later notifications may be accepted meanwhile.
                        drop(_guard);
                        let future = client.rpc(
                            crate::acp_server::SESSION_ENQUEUE_METHOD,
                            json!({"sessionId":id,"prompt":prompt,"notify":notify}),
                            None,
                        );
                        tokio::pin!(future);
                        let (result, _) = if let Some(cancel) = cancel {
                            tokio::select! {
                                biased;
                                result=&mut future=>result?,
                                ()=cancel.cancelled()=>{
                                    if notify { return Err("acceptance interrupted; delivery status unknown".into()); }
                                    client.cancel(id)?;
                                    tokio::time::timeout(std::time::Duration::from_secs(15),&mut future).await
                                        .map_err(|_|"Remote cancellation sent; completion not confirmed")??
                                }
                            }
                        } else {
                            future.await?
                        };
                        if let Some(error) = result["error"].as_str() {
                            return Err(error.to_string());
                        }
                        body["session_id"] = json!(id);
                        for key in ["status", "request_id", "text", "stop_reason"] {
                            if let Some(value) = result.get(key) {
                                body[key] = value.clone();
                            }
                        }
                        return Ok(body);
                    }
                    let future = client.rpc(
                        "session/prompt",
                        json!({
                            "sessionId":id,"prompt":[{"type":"text","text":prompt}],
                            "_meta":{"brotherDepth":1}
                        }),
                        Some(id),
                    );
                    tokio::pin!(future);
                    let (result, text) = if let Some(cancel) = cancel {
                        tokio::select! {
                            // Poll the request first; its notification must be queued
                            // before cancellation is sent on the same writer.
                            biased;
                            result = &mut future => result?,
                            () = cancel.cancelled() => {
                                client.cancel(id)?;
                                tokio::time::timeout(std::time::Duration::from_secs(15), &mut future).await
                                    .map_err(|_| "Remote cancellation was sent, but the peer has not acknowledged completion.")??
                            }
                        }
                    } else {
                        future.await?
                    };
                    let reason =
                        result.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn");
                    body["stop_reason"] = json!(reason);
                    body["status"] =
                        json!(if reason == "cancelled" { "cancelled" } else { "completed" });
                    body["text"] = json!(text);
                }
                _ => {
                    let method = if action == "close" { "session/close" } else { "session/delete" };
                    let (result, _) = client.rpc(method, json!({"sessionId":id}), None).await?;
                    client.detach(id);
                    body["result"] = result;
                }
            }
        }
        _ => return Err("unsupported remote session action".into()),
    }
    Ok(body)
}

pub async fn close_peer(key: &str) -> Result<Value, String> {
    close_peer_at(&drift_dir()?, key)
}

pub fn close_peer_at(dir: &Path, key: &str) -> Result<Value, String> {
    let store = PeerStore::load(&PeerStore::path_in(dir)).map_err(store_error)?;
    if store.get(key).is_none() {
        return Err("no such agent".into());
    }
    let removed = live().lock().unwrap_or_else(|p| p.into_inner()).remove(&live_key(dir, key));
    if let Some(client) = &removed {
        client.stop.cancel();
    }
    Ok(json!({"agent_key":key,"closed":removed.is_some()}))
}

fn channel_note(tls: bool, address: &str) -> &'static str {
    let loopback = matches!(address, "127.0.0.1" | "localhost" | "[::1]");
    if tls || loopback { "" } else { "This connection is unencrypted. " }
}

fn remember_refresh(dir: &Path, key: &str, refresh: &str) {
    let Ok(mut store) = OAuthStore::load(&OAuthStore::path_in(dir)) else { return };
    if store.put(key, refresh).is_ok() {
        let _ = store.save();
    }
}

fn forget_refresh(dir: &Path, key: &str) {
    let Ok(mut store) = OAuthStore::load(&OAuthStore::path_in(dir)) else { return };
    if store.remove(key) {
        let _ = store.save();
    }
}

struct Renewed {
    cookie: String,
    refresh: Option<String>,
}

async fn refresh_session(
    origin: &str,
    provider: &str,
    refresh_token: &str,
    proxy: Option<&str>,
) -> Result<Renewed, ()> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10));
    if let Some(url) = proxy {
        builder = builder.proxy(reqwest::Proxy::all(url).map_err(|_| ())?);
    }
    let client = builder.build().map_err(|_| ())?;
    let response = client
        .post(format!("{origin}/auth/oauth/{provider}/refresh"))
        .header("origin", origin)
        .header("x-drift-csrf", "1")
        .json(&json!({"refresh_token": refresh_token}))
        .send()
        .await
        .map_err(|_| ())?;
    if !response.status().is_success() {
        return Err(());
    }
    let header = response
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let cookie = session_cookie(header).ok_or(())?;
    let body: Value = response.json().await.unwrap_or(Value::Null);
    let refresh = body
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(Renewed { cookie, refresh })
}

struct LoopHit {
    session: String,
    refresh: Option<String>,
}

async fn bind_loopback() -> Result<(String, tokio::sync::oneshot::Receiver<LoopHit>), String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| "connection failed".to_string())?;
    let port = listener.local_addr().map_err(|_| "connection failed".to_string())?.port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let url = format!("http://127.0.0.1:{port}/cb/{token}");
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else { return };
        let mut buf = vec![0u8; 8192];
        let n = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await.unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]);
        let target = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("");
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if path != format!("/cb/{token}") {
            let _ = tokio::io::AsyncWriteExt::write_all(
                &mut sock,
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
            return;
        }
        let Some(session) = form_param(query, "drift_session") else {
            let _ = tokio::io::AsyncWriteExt::write_all(
                &mut sock,
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
            return;
        };
        let refresh = form_param(query, "refresh_token");
        let _ = tx.send(LoopHit { session, refresh });
        let page = b"<html><body>You can close this tab.</body></html>";
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            page.len()
        );
        let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, head.as_bytes()).await;
        let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, page).await;
    });
    Ok((url, rx))
}

fn form_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=')?;
        if name == key && !value.is_empty() {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[allow(clippy::too_many_arguments)]
async fn oauth_dial(
    tls: bool,
    address: &str,
    port: u16,
    auth: PeerAuth,
    proxy: Option<&str>,
    prompter: Option<&dyn UserPrompter>,
    dir: &Path,
    key: &str,
) -> Result<AcpClient, String> {
    let origin = http_origin(address, port, tls);
    let provider = auth.as_str();
    let stored = OAuthStore::load(&OAuthStore::path_in(dir))
        .ok()
        .and_then(|store| store.refresh_token(key).map(str::to_string));
    if let Some(refresh) = &stored {
        match refresh_session(&origin, provider, refresh, proxy).await {
            Ok(renewed) => {
                if let Some(next) = &renewed.refresh {
                    remember_refresh(dir, key, next);
                }
                let cookie = Secret(renewed.cookie);
                let url = ws_url(address, port, tls, None);
                let client = AcpClient::connect(&url, Some(cookie.0.as_str()), proxy)
                    .await
                    .map_err(str::to_string)?;
                drop(cookie);
                client.handshake().await.map_err(str::to_string)?;
                return Ok(client);
            }
            Err(()) => forget_refresh(dir, key),
        }
    }
    let Some(prompter) = prompter else {
        return Err(if stored.is_some() {
            "authentication expired"
        } else {
            "no interactive user available"
        }
        .into());
    };
    let (loopback, hit_rx) = bind_loopback().await?;
    let start = format!("{origin}/auth/oauth/{provider}/start?next={}", percent_encode(&loopback));
    let question = format!(
        "{}Open this URL to sign in to {address}:{port}. The secret is not sent to the model.\n{start}",
        channel_note(tls, address)
    );
    let hit = tokio::select! {
        biased;
        hit = hit_rx => hit.map_err(|_| "user declined".to_string())?,
        _ = prompter.wait_for_external_auth(&question) => {
            return Err("user declined".into());
        }
        _ = tokio::time::sleep(std::time::Duration::from_secs(180)) => {
            return Err("sign-in timed out".into());
        }
    };
    if let Some(refresh) = &hit.refresh {
        remember_refresh(dir, key, refresh);
    }
    let cookie = Secret(hit.session);
    let url = ws_url(address, port, tls, None);
    let client =
        AcpClient::connect(&url, Some(cookie.0.as_str()), proxy).await.map_err(str::to_string)?;
    drop(cookie);
    client.handshake().await.map_err(str::to_string)?;
    Ok(client)
}

#[cfg(test)]
mod tests {
    async fn send_call(dir: &Path, args: &Value, depth: u32) -> Result<Value, String> {
        let (_, call) = prompt_call(args, depth)?;
        talk_at(dir, &call).await
    }
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn gate() -> &'static tokio::sync::Mutex<()> {
        static GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        GATE.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    struct SecretPrompter(Option<String>);

    #[async_trait::async_trait]
    impl UserPrompter for SecretPrompter {
        async fn ask_question(
            &self,
            _question: &str,
            _options: &[String],
        ) -> Option<drift_tools::UserAnswer> {
            None
        }

        async fn ask_secret(&self, _purpose: &str) -> Option<String> {
            self.0.clone()
        }
    }

    async fn fake_peer(listener: TcpListener) {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut sessions = vec![json!({"sessionId":"existing","cwd":"/remote"})];
        let mut pending = Vec::new();
        while let Some(Ok(message)) = ws.next().await {
            if !message.is_text() {
                continue;
            }
            let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            let method = frame["method"].as_str().unwrap_or("");
            let id = frame["id"].clone();
            let params = &frame["params"];
            let result = match method {
                "initialize" => {
                    json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"list":{},"resume":{}}}})
                }
                "session/list" => json!({"sessions":sessions}),
                "session/new" => {
                    let session = format!("ses_{}", sessions.len());
                    sessions.push(json!({"sessionId":session,"cwd":params["cwd"]}));
                    json!({"sessionId":session})
                }
                "session/resume" | "session/load" => {
                    assert!(sessions.iter().any(|s| s["sessionId"] == params["sessionId"]));
                    assert!(params["cwd"].as_str().unwrap().starts_with("/remote"));
                    json!({})
                }
                "session/prompt" => {
                    let session = params["sessionId"].as_str().unwrap().to_string();
                    assert_eq!(params["_meta"]["brotherDepth"], 1);
                    let note = json!({"jsonrpc":"2.0","method":"session/update",
                    "params":{"sessionId":session,"update":{
                        "sessionUpdate":"agent_message_chunk",
                        "content":{"type":"text","text":format!("hello {session}")}
                    }}});
                    ws.send(Message::text(note.to_string())).await.unwrap();
                    if params["prompt"][0]["text"] == "parallel"
                        || params["prompt"][0]["text"] == "cancel me"
                    {
                        pending.push((id, session));
                        if pending.len() == 2 {
                            // Respond in reverse order to prove RPC multiplexing.
                            while let Some((id, _)) = pending.pop() {
                                ws.send(Message::text(json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}}).to_string())).await.unwrap();
                            }
                        }
                        continue;
                    }
                    json!({"stopReason":"end_turn"})
                }
                "session/cancel" => {
                    if let Some(i) = pending
                        .iter()
                        .position(|(_, s)| Some(s.as_str()) == params["sessionId"].as_str())
                    {
                        let (id, _) = pending.remove(i);
                        ws.send(Message::text(
                            json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"cancelled"}})
                                .to_string(),
                        ))
                        .await
                        .unwrap();
                    }
                    continue;
                }
                "session/close" => json!({}),
                "session/delete" => {
                    sessions.retain(|s| s["sessionId"] != params["sessionId"]);
                    json!({})
                }
                _ => panic!("unexpected method {method}"),
            };
            let reply = json!({"jsonrpc":"2.0","id":id,"result":result});
            if ws.send(Message::text(reply.to_string())).await.is_err() {
                break;
            }
        }
    }

    #[test]
    fn percent_decoder_accepts_unicode_without_panicking() {
        assert_eq!(percent_decode("%世"), "%世");
        assert_eq!(percent_decode("%E4%B8%96"), "世");
    }

    #[test]
    fn cookie_parser_ignores_attributes() {
        let header = "drift_session=abc123; Path=/; HttpOnly; SameSite=Strict";
        assert_eq!(session_cookie(header).as_deref(), Some("abc123"));
        assert!(session_cookie("other=1; HttpOnly").is_none());
    }

    #[tokio::test]
    async fn a_declined_dial_does_not_write_a_peer() {
        let _guard = gate().lock().await;
        let dir = tempfile::tempdir().unwrap();
        let error = open_peer_at(
            "local",
            dir.path(),
            PeerDraft {
                address: "127.0.0.1".into(),
                port: 9,
                tls: Some(false),
                auth: PeerAuth::Token,
                description: None,
                proxy: None,
            },
            Some(&SecretPrompter(None)),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "user declined");
        assert!(!PeerStore::path_in(dir.path()).exists());
    }

    #[tokio::test]
    async fn oauth_is_refused_without_writing_a_peer() {
        let _guard = gate().lock().await;
        let dir = tempfile::tempdir().unwrap();
        let error = open_peer_at(
            "local",
            dir.path(),
            PeerDraft {
                address: "127.0.0.1".into(),
                port: 9,
                tls: Some(false),
                auth: PeerAuth::Github,
                description: Some("planner".into()),
                proxy: None,
            },
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error, "no interactive user available");
        assert!(!PeerStore::path_in(dir.path()).exists());
    }

    #[tokio::test]
    async fn token_dial_keeps_the_secret_out_of_the_result_and_the_file() {
        let _guard = gate().lock().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(fake_peer(listener));
        let dir = tempfile::tempdir().unwrap();
        let secret = "s3cr3t-token";
        let opened = open_peer_at(
            "local",
            dir.path(),
            PeerDraft {
                address: "127.0.0.1".into(),
                port,
                tls: Some(false),
                auth: PeerAuth::Token,
                description: Some("planner".into()),
                proxy: None,
            },
            Some(&SecretPrompter(Some(secret.into()))),
        )
        .await
        .unwrap();
        let rendered = opened.to_string();
        assert!(!rendered.contains(secret), "{rendered}");
        assert_eq!(opened["connected"], true);
        assert_eq!(opened["agent_key"], "a1");
        let yaml = std::fs::read_to_string(PeerStore::path_in(dir.path())).unwrap();
        assert!(!yaml.contains(secret));
        assert!(!yaml.contains("remote_session_id"));
        assert_eq!(opened["attached_sessions"], json!([]));
        let listed = talk_at(dir.path(), &json!({"agent_key":"a1","action":"list"})).await.unwrap();
        assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
        let talked =
            talk_at(dir.path(), &json!({"agent_key":"a1","session_id":"existing","prompt":"ping"}))
                .await
                .unwrap();
        assert_eq!(talked["text"], "hello existing");
        assert!(!talked.to_string().contains(secret));

        let closed = close_peer_at(dir.path(), "a1").unwrap();
        assert_eq!(closed["closed"], true);
        assert!(PeerStore::load(&PeerStore::path_in(dir.path())).unwrap().get("a1").is_some());
    }

    #[tokio::test]
    async fn one_connection_multiplexes_sessions_and_preserves_remote_history() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(fake_peer(listener));
        let dir = tempfile::tempdir().unwrap();
        let opened = open_peer_at(
            "local",
            dir.path(),
            PeerDraft {
                address: "127.0.0.1".into(),
                port,
                tls: Some(false),
                auth: PeerAuth::Token,
                description: None,
                proxy: None,
            },
            Some(&SecretPrompter(Some("token".into()))),
        )
        .await
        .unwrap();
        assert_eq!(opened["attached_sessions"], json!([]));
        let key = opened["agent_key"].as_str().unwrap();
        let call = |args: Value| async {
            let mut args = args;
            args["agent_key"] = json!(key);
            talk_at(dir.path(), &args).await
        };
        let a = call(json!({"action":"new","cwd":"/remote/a"})).await.unwrap();
        let b = call(json!({"action":"new","cwd":"/remote/b"})).await.unwrap();
        let a = a["session_id"].as_str().unwrap();
        let b = b["session_id"].as_str().unwrap();
        assert_ne!(a, b);
        let (x, y) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(
                call(json!({"session_id":a,"prompt":"parallel"})),
                call(json!({"session_id":b,"prompt":"parallel"}))
            )
        })
        .await
        .unwrap();
        assert_eq!(x.unwrap()["text"], format!("hello {a}"));
        assert_eq!(y.unwrap()["text"], format!("hello {b}"));
        // Cancellation uses a notification and can run during a prompt.
        let c = call(json!({"session_id":a,"prompt":"cancel me"}));
        let cancel = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            call(json!({"action":"cancel","session_id":a})).await
        };
        let (c, cancel) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(c, cancel)
        })
        .await
        .unwrap();
        assert_eq!(c.unwrap()["stop_reason"], "cancelled");
        assert_eq!(cancel.unwrap()["cancel_sent"], true);
        assert_eq!(
            call(json!({"session_id":"missing","prompt":"no"})).await.unwrap_err(),
            "no such remote session"
        );
        call(json!({"action":"resume","session_id":"existing"})).await.unwrap();
        call(json!({"action":"close","session_id":a})).await.unwrap();
        let peers = list_peers_at(dir.path()).unwrap();
        assert_eq!(peers["peers"][0]["attached_sessions"], json!(["existing", b]));
        let list = call(json!({"action":"list"})).await.unwrap();
        assert_eq!(list["sessions"].as_array().unwrap().len(), 3);
        call(json!({"action":"delete","session_id":b})).await.unwrap();
        let list = call(json!({"action":"list"})).await.unwrap();
        assert_eq!(list["sessions"].as_array().unwrap().len(), 2);
        assert_eq!(close_peer_at(dir.path(), key).unwrap()["closed"], true);
        assert!(call(json!({"action":"list"})).await.unwrap_err().contains("agent_open"));
        tokio::time::timeout(std::time::Duration::from_secs(3), server).await.unwrap().unwrap();
    }

    #[test]
    fn split_peer_tools_validate_arguments_without_transport() {
        assert!(session_args(&json!({"agent_key":"a1","action":"list"})).is_ok());
        assert!(session_args(&json!({"agent_key":"a1","action":"abort","session_id":"s"})).is_ok());
        for args in [
            json!({"agent_key":"a1"}),
            json!({"agent_key":"a1","action":"prompt","prompt":"no","session_id":"s"}),
            json!({"agent_key":"a1","action":"list","notify":true}),
            json!({"agent_key":"a1","action":"new"}),
            json!({"agent_key":"a1","action":"abort"}),
            json!({"agent_key":"a1","action":"cancel","session_id":"s"}),
            json!({"agent_key":"a1","action":"list","state":"invalid"}),
        ] {
            assert!(session_args(&args).is_err(), "{args}");
        }
        let valid = json!({"agent_key":"a1","session_id":"s","prompt":"hello"});
        assert_eq!(prompt_call(&valid, 0).unwrap().0, PromptMode::Async);
        assert_eq!(prompt_call(&valid, 1).unwrap().0, PromptMode::Notify);
        let mut sync = valid.clone();
        sync["mode"] = json!("sync");
        assert_eq!(prompt_call(&sync, 0).unwrap().0, PromptMode::Sync);
        assert!(prompt_call(&sync, 1).unwrap_err().contains("peer-origin"));
        for args in [
            json!({"agent_key":"a1","session_id":"s"}),
            json!({"agent_key":"a1","session_id":"s","prompt":"  "}),
            json!({"agent_key":"a1","session_id":"s","prompt":"hello","action":"delete"}),
            json!({"agent_key":"a1","session_id":"s","prompt":"hello","notify":"true"}),
        ] {
            assert!(prompt_call(&args, 0).is_err(), "{args}");
        }
    }

    #[tokio::test]
    async fn agent_prompt_defaults_to_acknowledged_queue_delivery() {
        use crate::acp_server::{
            SESSION_ATTACH_CAPABILITY, SESSION_ATTACH_METHOD, SESSION_DETACH_METHOD,
            SESSION_ENQUEUE_METHOD, SESSION_QUEUE_CAPABILITY,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut notifications = Vec::new();
            let mut cancels = 0;
            while let Some(Ok(message)) = ws.next().await {
                if !message.is_text() {
                    continue;
                }
                let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                let params = &frame["params"];
                let result = match frame["method"].as_str().unwrap() {
                    "initialize" => json!({"protocolVersion":1,"agentCapabilities":{"_meta":{
                        (SESSION_ATTACH_CAPABILITY):{"version":1,"attach":SESSION_ATTACH_METHOD,"detach":SESSION_DETACH_METHOD},
                        (SESSION_QUEUE_CAPABILITY):{"version":1,"enqueue":SESSION_ENQUEUE_METHOD}
                    }}}),
                    "session/list" => {
                        json!({"sessions":[{"sessionId":"s","cwd":"/remote","_meta":{"active":true}}]})
                    }
                    SESSION_ATTACH_METHOD => json!({"sessionId":"s","attached":true}),
                    SESSION_ENQUEUE_METHOD => {
                        assert_eq!(params["sessionId"], "s");
                        let notify = params["notify"].as_bool().unwrap();
                        notifications.push(notify);
                        if notify {
                            json!({"status":"accepted","request_id":"p1"})
                        } else {
                            json!({"status":"completed","request_id":"p2","text":"reply","stop_reason":"end_turn"})
                        }
                    }
                    "session/cancel" => {
                        assert_eq!(params["sessionId"], "s");
                        cancels += 1;
                        continue;
                    }
                    method => panic!("unexpected method {method}"),
                };
                let response = json!({"jsonrpc":"2.0","id":frame["id"],"result":result});
                if ws.send(Message::text(response.to_string())).await.is_err() {
                    break;
                }
            }
            (notifications, cancels)
        });
        let dir = tempfile::tempdir().unwrap();
        let opened = open_peer_at(
            "local",
            dir.path(),
            PeerDraft {
                address: "127.0.0.1".into(),
                port,
                tls: Some(false),
                auth: PeerAuth::Token,
                description: None,
                proxy: None,
            },
            Some(&SecretPrompter(Some("token".into()))),
        )
        .await
        .unwrap();
        let key = opened["agent_key"].as_str().unwrap();
        let list =
            agent_session_at(dir.path(), &json!({"agent_key":key,"action":"list"})).await.unwrap();
        assert_eq!(list["sessions"][0]["sessionId"], "s");
        let args = json!({"agent_key":key,"session_id":"s","prompt":"review"});
        let result = send_call(dir.path(), &args, 1).await.unwrap();
        assert_eq!(result["status"], "accepted");
        assert_eq!(result["request_id"], "p1");
        assert_eq!(result["session_id"], "s");
        assert!(result.get("text").is_none());
        let mut sync = args.clone();
        sync["mode"] = json!("sync");
        assert!(send_call(dir.path(), &sync, 1).await.is_err());
        let result = send_call(dir.path(), &sync, 0).await.unwrap();
        assert_eq!(result["status"], "completed");
        assert_eq!(result["text"], "reply");
        let abort = agent_session_at(
            dir.path(),
            &json!({"agent_key":key,"action":"abort","session_id":"s"}),
        )
        .await
        .unwrap();
        assert_eq!(abort["cancel_sent"], true);
        // A subsequent request flushes the preceding notification on the wire.
        agent_session_at(dir.path(), &json!({"agent_key":key,"action":"list"})).await.unwrap();
        close_peer_at(dir.path(), key).unwrap();
        let (sent, cancels) =
            tokio::time::timeout(std::time::Duration::from_secs(3), server).await.unwrap().unwrap();
        assert_eq!(sent, vec![true, false]);
        assert_eq!(cancels, 1);
    }

    #[tokio::test]
    async fn extension_actions_and_auto_attach_are_exposed_on_the_same_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use crate::acp_server::{
                SESSION_ATTACH_CAPABILITY, SESSION_ATTACH_METHOD, SESSION_DETACH_METHOD,
            };
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut calls = Vec::new();
            while let Some(Ok(message)) = ws.next().await {
                if !message.is_text() {
                    continue;
                }
                let request: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                let method = request["method"].as_str().unwrap();
                let params = &request["params"];
                calls.push(method.to_string());
                let mut reply = json!({"jsonrpc":"2.0","id":request["id"],"result":{}});
                match method {
                    "initialize" => {
                        reply["result"] = json!({"agentCapabilities":{"_meta":{
                            (SESSION_ATTACH_CAPABILITY):{"version":1,"attach":SESSION_ATTACH_METHOD,"detach":SESSION_DETACH_METHOD}
                        }}});
                    }
                    "session/list" => {
                        reply["result"] = json!({"sessions":[
                            {"sessionId":"active","cwd":"/remote","_meta":{"active":true}},
                            {"sessionId":"stored","cwd":"/remote","_meta":{"active":false}}
                        ]})
                    }
                    SESSION_ATTACH_METHOD if params["sessionId"] == "active" => {
                        reply["result"] = json!({"sessionId":"active","attached":true,"running":false,"connectionCount":2});
                    }
                    SESSION_ATTACH_METHOD => {
                        reply.as_object_mut().unwrap().remove("result");
                        reply["error"] = json!({"code":-32602,"message":"session is not active or not accessible"});
                    }
                    SESSION_DETACH_METHOD => {
                        assert_eq!(params["sessionId"], "active");
                        reply["result"] = json!({"sessionId":"active","detached":true,"running":false,"connectionCount":1});
                    }
                    "session/resume" => assert_eq!(params["sessionId"], "stored"),
                    "session/prompt" => {
                        let note = json!({"jsonrpc":"2.0","method":"session/update","params":{
                            "sessionId":params["sessionId"],"update":{"sessionUpdate":"agent_message_chunk",
                            "content":{"type":"text","text":"hello"}}}});
                        ws.send(Message::text(note.to_string())).await.unwrap();
                        reply["result"] = json!({"stopReason":"end_turn"});
                    }
                    _ => panic!("unexpected method {method}"),
                }
                if ws.send(Message::text(reply.to_string())).await.is_err() {
                    break;
                }
            }
            calls
        });
        let dir = tempfile::tempdir().unwrap();
        let opened = open_peer_at(
            "local",
            dir.path(),
            PeerDraft {
                address: "127.0.0.1".into(),
                port,
                tls: Some(false),
                auth: PeerAuth::Token,
                description: None,
                proxy: None,
            },
            Some(&SecretPrompter(Some("token".into()))),
        )
        .await
        .unwrap();
        let key = opened["agent_key"].as_str().unwrap();
        let call = |args: Value| async {
            let mut args = args;
            args["agent_key"] = json!(key);
            agent_session_at(dir.path(), &args).await
        };
        let first = call(json!({"action":"attach","session_id":"active"})).await.unwrap();
        assert_eq!(first["result"]["attached"], true);
        let detach = call(json!({"action":"detach","session_id":"active"})).await.unwrap();
        assert_eq!(detach["result"]["detached"], true);
        assert_eq!(
            call(json!({"action":"attach","session_id":"stored"})).await.unwrap_err(),
            "session is not active or not accessible"
        );
        // A peer without queues cannot take a prompt and leave it at that.
        let args = json!({"agent_key":key,"session_id":"active","prompt":"hello","mode":"notify"});
        assert!(
            send_call(dir.path(), &args, 0)
                .await
                .unwrap_err()
                .contains("does not support acknowledged prompt queues")
        );
        let result = send_call(
            dir.path(),
            &json!({"agent_key":key,"session_id":"active","prompt":"hello","mode":"sync"}),
            0,
        )
        .await
        .unwrap();
        assert_eq!(result["text"], "hello");
        assert_eq!(result["status"], "completed");
        let result = send_call(
            dir.path(),
            &json!({"agent_key":key,"session_id":"stored","prompt":"hello","mode":"sync"}),
            0,
        )
        .await
        .unwrap();
        assert_eq!(result["text"], "hello");
        // Async, the default: the call returns, and the peer's reply arrives in the conversation.
        let (state, sender) = crate::acp_server::state_with_session(dir.path()).await;
        let later = json!({"agent_key":key,"session_id":"stored","prompt":"hello"});
        let accepted =
            crate::acp_server::AcpServer::agent_prompt_at(dir.path(), &state, &sender, &later, 0)
                .await
                .unwrap();
        assert_eq!(accepted["status"], "accepted");
        let task = accepted["task_id"].as_str().unwrap();
        let report = format!("[background task {task}] Remote session stored answered");
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let data = state.session_manager.get_session(&sender).await.unwrap();
                if format!("{:?}", data.messages).contains(&report) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        close_peer_at(dir.path(), key).unwrap();
        let calls =
            tokio::time::timeout(std::time::Duration::from_secs(3), server).await.unwrap().unwrap();
        assert_eq!(
            calls,
            vec![
                "initialize",
                crate::acp_server::SESSION_ATTACH_METHOD,
                crate::acp_server::SESSION_DETACH_METHOD,
                crate::acp_server::SESSION_ATTACH_METHOD,
                "session/list",
                crate::acp_server::SESSION_ATTACH_METHOD,
                "session/prompt",
                "session/list",
                "session/resume",
                "session/prompt",
                "session/prompt"
            ]
        );
    }

    #[tokio::test]
    async fn login_returns_the_cookie_and_not_the_password() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.to_ascii_lowercase().contains("x-drift-csrf"));
            assert!(req.contains("alice"));
            let body = "HTTP/1.1 200 OK\r\nSet-Cookie: drift_session=abc123; Path=/; HttpOnly\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
            let _ = sock.write_all(body.as_bytes()).await;
            let _ = req;
        });
        let origin = format!("http://127.0.0.1:{port}");
        let cookie = login(&origin, "alice", "p@ss word", None).await.unwrap();
        assert_eq!(cookie, "abc123");
    }

    struct BrowserPrompter;

    #[async_trait::async_trait]
    impl UserPrompter for BrowserPrompter {
        async fn ask_question(
            &self,
            question: &str,
            _options: &[String],
        ) -> Option<drift_tools::UserAnswer> {
            let url = question.lines().find(|line| line.starts_with("http")).expect("url");
            let _ = reqwest::get(url).await;
            None
        }

        async fn ask_secret(&self, _purpose: &str) -> Option<String> {
            None
        }
    }

    #[tokio::test]
    async fn oauth_loopback_stores_the_refresh_token_outside_the_tool_result() {
        let _guard = gate().lock().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(oauth_peer(listener));
        let dir = tempfile::tempdir().unwrap();
        let opened = open_peer_at(
            "local",
            dir.path(),
            PeerDraft {
                address: "127.0.0.1".into(),
                port,
                tls: Some(false),
                auth: PeerAuth::Google,
                description: Some("planner".into()),
                proxy: None,
            },
            Some(&BrowserPrompter),
        )
        .await
        .unwrap();
        let rendered = opened.to_string();
        assert!(!rendered.contains("refresh-secret"), "{rendered}");
        assert!(!rendered.contains("sescookie"), "{rendered}");
        assert_eq!(opened["connected"], true);
        let yaml = std::fs::read_to_string(PeerStore::path_in(dir.path())).unwrap();
        assert!(!yaml.contains("refresh-secret") && !yaml.contains("sescookie"));
        let oauth =
            std::fs::read_to_string(crate::agent_oauth::OAuthStore::path_in(dir.path())).unwrap();
        assert!(oauth.contains("refresh-secret"));
        let _ = close_peer_at(dir.path(), "a1");
    }

    #[test]
    fn http_origin_omits_default_ports_for_browser_csrf() {
        assert_eq!(http_origin("example.test", 443, true), "https://example.test");
        assert_eq!(http_origin("example.test", 80, false), "http://example.test");
        assert_eq!(http_origin("example.test", 8443, true), "https://example.test:8443");
        assert_eq!(http_origin("[::1]", 80, false), "http://[::1]");
    }

    #[tokio::test]
    async fn peer_http_proxy_connect_and_no_proxy() {
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = proxy.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = proxy.accept().await.unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                header.push(sock.read_u8().await.unwrap());
            }
            let head = String::from_utf8(header).unwrap();
            assert!(head.starts_with("CONNECT example.test:443 HTTP/1.1\r\n"));
            assert!(head.contains("Proxy-Authorization: Basic dXNlcjpwYXNz"));
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nready").await.unwrap();
        });
        let matcher = Matcher::builder().https(format!("http://user:pass@{addr}")).build();
        let mut socket =
            peer_tcp(&"wss://example.test/acp".parse().unwrap(), &matcher).await.unwrap();
        let mut buf = [0; 5];
        socket.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ready");
        server.await.unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct = listener.local_addr().unwrap();
        let matcher = Matcher::builder().http("http://127.0.0.1:1").no("127.0.0.1").build();
        let socket =
            peer_tcp(&format!("ws://{direct}/acp").parse().unwrap(), &matcher).await.unwrap();
        assert_eq!(socket.peer_addr().unwrap(), direct);
    }

    struct LiveBrowserPrompter {
        notice: std::path::PathBuf,
    }

    #[async_trait::async_trait]
    impl UserPrompter for LiveBrowserPrompter {
        async fn ask_question(&self, _: &str, _: &[String]) -> Option<drift_tools::UserAnswer> {
            panic!("unexpected keyboard prompt")
        }
        async fn wait_for_external_auth(&self, message: &str) {
            let url = message.lines().find(|line| line.starts_with("http")).unwrap();
            std::fs::write(&self.notice, url).unwrap();
            std::future::pending::<()>().await;
        }
    }

    /// Opt-in integration against an operator's deployed Drift. No credentials
    /// are printed or copied into the repository; the browser supplies them.
    #[tokio::test]
    #[ignore = "requires a configured live OAuth provider and a browser"]
    async fn live_oauth_peer_connect_and_refresh() {
        let origin = std::env::var("DRIFT_LIVE_PEER_ORIGIN").expect("set DRIFT_LIVE_PEER_ORIGIN");
        let url = reqwest::Url::parse(&origin).unwrap();
        let auth = match std::env::var("DRIFT_LIVE_PEER_AUTH").as_deref() {
            Ok("google") => PeerAuth::Google,
            Ok("github") => PeerAuth::Github,
            Ok("gitlab") => PeerAuth::Gitlab,
            _ => panic!("set DRIFT_LIVE_PEER_AUTH"),
        };
        let prompter = LiveBrowserPrompter {
            notice: std::env::var("DRIFT_LIVE_PEER_NOTICE_FILE")
                .expect("set DRIFT_LIVE_PEER_NOTICE_FILE")
                .into(),
        };
        let dir = tempfile::tempdir().unwrap();
        let draft = PeerDraft {
            address: url.host_str().unwrap().into(),
            port: url.port_or_known_default().unwrap(),
            tls: Some(url.scheme() == "https"),
            auth,
            description: Some("OAuth E2E test".into()),
            proxy: None,
        };
        let first =
            open_peer_at("live-e2e", dir.path(), draft.clone(), Some(&prompter)).await.unwrap();
        assert_eq!(first["connected"], true);
        assert_eq!(first["attached_sessions"], json!([]));
        let key = first["agent_key"].as_str().unwrap();
        let store = OAuthStore::load(&OAuthStore::path_in(dir.path())).unwrap();
        assert!(store.refresh_token(key).is_some());
        drop(store);
        let listed = talk_at(dir.path(), &json!({"agent_key":key,"action":"list"})).await.unwrap();
        assert!(listed["sessions"].is_array());
        close_peer_at(dir.path(), key).unwrap();
        let second = open_peer_at("live-e2e", dir.path(), draft, None).await.unwrap();
        assert_eq!(second["connected"], true);
        assert_eq!(second["agent_key"], key);
        assert_eq!(second["attached_sessions"], json!([]));
        let listed = talk_at(dir.path(), &json!({"agent_key":key,"action":"list"})).await.unwrap();
        assert!(listed["sessions"].is_array());
        close_peer_at(dir.path(), key).unwrap();
    }

    async fn oauth_peer(listener: TcpListener) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let mut probe = [0u8; 32];
            let n = sock.peek(&mut probe).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&probe[..n]);
            if head.contains("/acp") {
                let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
                while let Some(message) = ws.next().await {
                    let message = message.unwrap();
                    if !message.is_text() {
                        continue;
                    }
                    let text = message.into_text().unwrap();
                    let frame: Value = serde_json::from_str(text.as_ref()).unwrap();
                    let method = frame.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let id = frame.get("id").cloned().unwrap_or(Value::Null);
                    let result = if method == "session/new" || method == "session/load" {
                        json!({"sessionId": "ses_test"})
                    } else {
                        json!({})
                    };
                    let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
                    ws.send(Message::text(reply.to_string())).await.unwrap();
                    if method == "session/new" {
                        break;
                    }
                }
            } else {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let target =
                    req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("");
                let next =
                    target.split("next=").nth(1).unwrap_or("").split('&').next().unwrap_or("");
                let next = percent_decode(next);
                let location =
                    format!("{next}?drift_session=sescookie&refresh_token=refresh-secret");
                let body = format!(
                    "HTTP/1.1 302 Found
Location: {location}
Content-Length: 0
Connection: close

"
                );
                let _ = sock.write_all(body.as_bytes()).await;
            }
        }
    }
}
