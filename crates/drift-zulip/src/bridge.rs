use std::collections::HashSet;
use std::time::{Duration, Instant};

use tracing::{info, warn};

use crate::batcher::{OutgoingOp, SessionBatcher};
use crate::client::{ZulipClient, ZulipClientError, ZulipMessage};
use crate::config::ZulipConfig;
use crate::format::{SessionSummary, format_help, format_session_list};
use crate::router::{ControlCommand, RoutedMessage, Router};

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

    /// Handle an incoming Zulip message, returning any session input that should
    /// be forwarded to the ACP WebSocket client.
    pub async fn handle_message(
        &mut self,
        msg: &ZulipMessage,
        available_sessions: &[SessionSummary],
    ) -> Option<(String, String)> {
        if msg.msg_type != "stream" {
            return None;
        }
        match self.router.route_with_sender_id(msg.sender_id, &msg.sender_email, &msg.subject, &msg.content) {
            RoutedMessage::Ignored => None,
            RoutedMessage::Control(cmd) => {
                self.handle_control_command(cmd, available_sessions).await;
                None
            }
            RoutedMessage::SessionInput {
                session_id,
                content,
            } => {
                if self.is_piped(&session_id) {
                    Some((session_id, content))
                } else {
                    None
                }
            }
        }
    }

    async fn handle_control_command(
        &mut self,
        cmd: ControlCommand,
        available_sessions: &[SessionSummary],
    ) {
        let reply = match cmd {
            ControlCommand::List => {
                let rows: Vec<SessionSummary> = available_sessions
                    .iter()
                    .map(|s| SessionSummary {
                        piped: self.is_piped(&s.id),
                        ..s.clone()
                    })
                    .collect();
                format_session_list(&rows)
            }
            ControlCommand::Pipe { session_id } => {
                self.piped_sessions.insert(session_id.clone());
                let title = available_sessions
                    .iter()
                    .find(|s| s.id == session_id)
                    .map(|s| s.title.as_str())
                    .unwrap_or("Untitled");
                let _ = self
                    .client
                    .send_stream_message(
                        &self.config.stream,
                        &session_id,
                        &format!("Piped session **{title}** (`{session_id}`). Replies in this topic are sent as input."),
                    )
                    .await;
                format!("Piped `{session_id}` → topic `{session_id}`.")
            }
            ControlCommand::Unpipe { session_id } => {
                if self.piped_sessions.remove(&session_id) {
                    self.batcher.remove_session(&session_id);
                    format!("Stopped piping `{session_id}`.")
                } else {
                    format!("Session `{session_id}` is not currently piped.")
                }
            }
            ControlCommand::Piped => {
                if self.piped_sessions.is_empty() {
                    "No sessions are currently piped.".to_string()
                } else {
                    let mut ids: Vec<&str> = self.piped_sessions.iter().map(String::as_str).collect();
                    ids.sort_unstable();
                    format!("Piped sessions:\n{}", ids.iter().map(|id| format!("- `{id}`")).collect::<Vec<_>>().join("\n"))
                }
            }
            ControlCommand::Cancel { session_id } => {
                format!("Cancel requested for `{session_id}`.")
            }
            ControlCommand::Help => format_help(),
            ControlCommand::Unknown(other) => {
                format!("Unknown command: `{other}`\n\n{}", format_help())
            }
        };

        if let Err(err) = self
            .client
            .send_stream_message(&self.config.stream, &self.config.control_topic, &reply)
            .await
        {
            self.handle_client_error("control reply", err);
        }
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
