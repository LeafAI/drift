use std::collections::HashSet;
use std::time::{Duration, Instant};

use tracing::{info, warn};

use crate::batcher::{OutgoingOp, SessionBatcher};
use crate::client::{ZulipClient, ZulipClientError, ZulipMessage};
use crate::config::ZulipConfig;
use crate::format::{SessionSummary, format_help, format_session_list};
use crate::router::{ControlCommand, RoutedMessage, Router, expand_tilde};

/// Actions requested by the Zulip bridge that require the host (`ServerState`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeAction {
    /// No host action needed.
    None,
    /// List persisted sessions on disk under `~/.drift/sessions/<project>/` (`~` already expanded).
    ListSessionsInDir { dir: String },
    /// Send a user prompt into a session.
    SessionInput { session_id: String, content: String },
    /// Load/open an existing session within its working folder.
    OpenSession { session_id: String },
    /// Create a new session in the specified directory (`~` already expanded).
    NewSession { cwd: String, provider: Option<String> },
    /// Close/unload a specific session.
    CloseSession { session_id: String },
    /// Cancel the active turn for a session.
    CancelSession { session_id: String },
}

/// Stateful bridge orchestrating Zulip event polling, command routing,
/// piped-session tracking, and rate-limited message delivery.
pub struct ZulipBridge {
    config: ZulipConfig,
    client: ZulipClient,
    router: Router,
    batcher: SessionBatcher,
    piped_sessions: HashSet<String>,
}

impl ZulipBridge {
    pub fn new(config: ZulipConfig) -> Self {
        let client = ZulipClient::new(
            config.normalized_server_url(),
            config.bot_email.clone(),
            config.api_key.clone(),
        );
        let router = Router::with_user_ids(
            config.bot_email.clone(),
            config.control_topic.clone(),
            config.allowed_user_id_set(),
            config.allowed_user_set(),
        );
        let batcher = SessionBatcher::new(
            config.max_requests_per_min,
            Duration::from_millis(config.flush_interval_ms),
            Instant::now(),
        );
        Self {
            config,
            client,
            router,
            batcher,
            piped_sessions: HashSet::new(),
        }
    }

    pub fn piped_sessions(&self) -> &HashSet<String> {
        &self.piped_sessions
    }

    pub fn is_piped(&self, session_id: &str) -> bool {
        self.piped_sessions.contains(session_id)
    }

    /// Mark a session as opened/piped and announce it in its topic.
    pub async fn mark_opened(&mut self, session_id: &str, title: &str, cwd: Option<&str>) {
        self.piped_sessions.insert(session_id.to_string());
        let cwd_note = cwd
            .map(|c| format!(" in `{c}`"))
            .unwrap_or_default();
        let _ = self
            .client
            .send_stream_message(
                &self.config.stream,
                session_id,
                &format!(
                    "Opened session **{title}** (`{session_id}`){cwd_note}. Replies in this topic are sent as input."
                ),
            )
            .await;
    }

    /// Forward a status reply to the configured control topic.
    pub async fn reply_control(&mut self, content: &str) {
        if let Err(err) = self
            .client
            .send_stream_message(&self.config.stream, &self.config.control_topic, content)
            .await
        {
            self.handle_client_error("control reply", err);
        }
    }

    /// Forward an ACP streaming chunk for a piped session into the batcher.
    pub fn push_session_chunk(&mut self, session_id: &str, chunk: &str) {
        if self.is_piped(session_id) {
            self.batcher.push_chunk(session_id, chunk, Instant::now());
        }
    }

    /// Mark the end of an assistant turn for a piped session.
    pub fn end_session_turn(&mut self, session_id: &str) {
        if self.is_piped(session_id) {
            self.batcher.end_turn(session_id);
        }
    }

    /// Handle an incoming Zulip message, returning any host action required.
    pub async fn handle_message(
        &mut self,
        msg: &ZulipMessage,
        available_sessions: &[SessionSummary],
    ) -> BridgeAction {
        if msg.msg_type != "stream" {
            return BridgeAction::None;
        }
        match self
            .router
            .route_with_sender_id(msg.sender_id, &msg.sender_email, &msg.subject, &msg.content)
        {
            RoutedMessage::Ignored => BridgeAction::None,
            RoutedMessage::Control(cmd) => self.handle_control_command(cmd, available_sessions).await,
            RoutedMessage::SessionInput {
                session_id,
                content,
            } => {
                if self.is_piped(&session_id) {
                    BridgeAction::SessionInput {
                        session_id,
                        content,
                    }
                } else {
                    BridgeAction::None
                }
            }
        }
    }

    async fn handle_control_command(
        &mut self,
        cmd: ControlCommand,
        available_sessions: &[SessionSummary],
    ) -> BridgeAction {
        let mut action = BridgeAction::None;
        let reply = match cmd {
            ControlCommand::List { dir } => {
                if let Some(raw_dir) = dir {
                    let expanded = expand_tilde(&raw_dir);
                    action = BridgeAction::ListSessionsInDir { dir: expanded };
                    return action;
                }
                let rows: Vec<SessionSummary> = available_sessions
                    .iter()
                    .map(|s| SessionSummary {
                        piped: self.is_piped(&s.id),
                        ..s.clone()
                    })
                    .collect();
                format_session_list(&rows)
            }
            ControlCommand::Sessions | ControlCommand::Piped => {
                if self.piped_sessions.is_empty() {
                    "No sessions are currently opened.".to_string()
                } else {
                    let rows: Vec<SessionSummary> = available_sessions
                        .iter()
                        .filter(|s| self.is_piped(&s.id))
                        .map(|s| SessionSummary {
                            piped: true,
                            ..s.clone()
                        })
                        .collect();
                    if rows.is_empty() {
                        let mut ids: Vec<&str> =
                            self.piped_sessions.iter().map(String::as_str).collect();
                        ids.sort_unstable();
                        format!(
                            "Opened sessions:\n{}",
                            ids.iter()
                                .map(|id| format!("- `{id}`"))
                                .collect::<Vec<_>>()
                                .join("\n")
                        )
                    } else {
                        format_session_list(&rows)
                    }
                }
            }
            ControlCommand::Open { session_id } | ControlCommand::Pipe { session_id } => {
                let found = available_sessions.iter().find(|s| s.id == session_id);
                let title = found.map(|s| s.title.as_str()).unwrap_or("Untitled");
                let cwd = found.and_then(|s| s.cwd.as_deref());
                self.mark_opened(&session_id, title, cwd).await;
                action = BridgeAction::OpenSession {
                    session_id: session_id.clone(),
                };
                format!("Opened `{session_id}` → topic `{session_id}`.")
            }
            ControlCommand::New { cwd, provider } => {
                let expanded = expand_tilde(&cwd);
                let msg = match provider.as_deref() {
                    Some(p) => format!("Creating new session in `{expanded}` with provider `{p}`..."),
                    None => format!("Creating new session in `{expanded}`..."),
                };
                action = BridgeAction::NewSession {
                    cwd: expanded,
                    provider,
                };
                msg
            }
            ControlCommand::Close { session_id } | ControlCommand::Unpipe { session_id } => {
                let removed = self.piped_sessions.remove(&session_id);
                if removed {
                    self.batcher.remove_session(&session_id);
                }
                action = BridgeAction::CloseSession {
                    session_id: session_id.clone(),
                };
                if removed {
                    format!("Closed `{session_id}`.")
                } else {
                    format!("Requested close for `{session_id}`.")
                }
            }
            ControlCommand::Cancel { session_id } => {
                action = BridgeAction::CancelSession {
                    session_id: session_id.clone(),
                };
                format!("Cancel requested for `{session_id}`.")
            }
            ControlCommand::Help => format_help(),
            ControlCommand::Unknown(other) => {
                format!("Unknown command: `{other}`\n\n{}", format_help())
            }
        };

        self.reply_control(&reply).await;
        action
    }

    /// Flush all ready batched messages to Zulip while honoring the rate limit.
    pub async fn flush(&mut self, force: bool) {
        let now = Instant::now();
        let ops = self.batcher.drain_ready(now, force);
        for op in ops {
            match op {
                OutgoingOp::Send { topic, content } => {
                    match self
                        .client
                        .send_stream_message(&self.config.stream, &topic, &content)
                        .await
                    {
                        Ok(id) => self.batcher.record_message_id(&topic, id),
                        Err(err) => self.handle_client_error("send_stream_message", err),
                    }
                }
                OutgoingOp::Update {
                    message_id,
                    topic,
                    content,
                } => {
                    if let Err(err) = self.client.update_message(message_id, &content).await {
                        warn!(topic = %topic, message_id, "failed to update zulip message: {err}");
                        self.handle_client_error("update_message", err);
                    }
                }
            }
        }
    }

    fn handle_client_error(&mut self, context: &str, err: ZulipClientError) {
        match err {
            ZulipClientError::RateLimited { retry_after } => {
                warn!(context, ?retry_after, "zulip rate limited; pausing batcher");
                self.batcher.apply_retry_after(retry_after, Instant::now());
            }
            other => {
                warn!(context, "zulip api error: {other}");
            }
        }
    }

    /// Register a Zulip event queue for incoming messages.
    pub async fn register_event_queue(&self) -> Result<(String, i64), ZulipClientError> {
        let res = self.client.register_queue().await?;
        info!(queue_id = %res.queue_id, last_event_id = res.last_event_id, "registered zulip event queue");
        Ok((res.queue_id, res.last_event_id))
    }

    /// Long-poll the Zulip event queue once.
    pub async fn poll_events(
        &self,
        queue_id: &str,
        last_event_id: i64,
    ) -> Result<(i64, Vec<ZulipMessage>), ZulipClientError> {
        let res = self.client.get_events(queue_id, last_event_id).await?;
        let mut next_id = last_event_id;
        let mut messages = Vec::new();
        for ev in res.events {
            if ev.id > next_id {
                next_id = ev.id;
            }
            if ev.event_type == "message"
                && let Some(msg) = ev.message
            {
                messages.push(msg);
            }
        }
        Ok((next_id, messages))
    }
}
