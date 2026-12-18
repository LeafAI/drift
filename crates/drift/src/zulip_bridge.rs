//! Background runner for the `drift-zulip` bridge.
//!
//! Automatically started when `zulip:` is present in `~/.drift/config.yaml`
//! (unless `enabled: false` is explicitly set). Integrated directly into the
//! `drift` process via [`ServerState`] — no WebSocket loopback or `acp_url`.

use std::time::Duration;

use drift_zulip::{SessionSummary, ZulipBridge, ZulipClient, ZulipClientError, ZulipConfig, ZulipMessage};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::acp_server::ServerState;

/// Spawn the Zulip bridge loop as a background Tokio task backed directly by
/// the ACP server's [`ServerState`].
pub fn spawn_zulip_bridge(config: ZulipConfig, state: ServerState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(e) = config.validate() {
            warn!("drift-zulip: invalid config, bridge not started: {e}");
            return;
        }
        info!(
            stream = %config.stream,
            control_topic = %config.control_topic,
            max_requests_per_min = config.max_requests_per_min,
            "drift-zulip: starting integrated bridge"
        );

        let (msg_tx, mut msg_rx) = mpsc::channel::<ZulipMessage>(128);
        let poll_client = ZulipClient::new(
            config.normalized_server_url(),
            config.bot_email.clone(),
            config.api_key.clone(),
        );

        // Run Zulip event-queue long-polling in its own task so the 500ms flush
        // timer never cancels an in-flight `/register` or `/events` request.
        let poll_task = tokio::spawn(async move {
            let mut queue: Option<(String, i64)> = None;
            loop {
                let (queue_id, last_event_id) = match queue.take() {
                    Some(q) => q,
                    None => match poll_client.register_queue().await {
                        Ok(res) => {
                            info!(
                                queue_id = %res.queue_id,
                                last_event_id = res.last_event_id,
                                "drift-zulip: registered event queue"
                            );
                            (res.queue_id, res.last_event_id)
                        }
                        Err(ZulipClientError::RateLimited { retry_after }) => {
                            warn!(?retry_after, "drift-zulip: rate limited registering queue");
                            tokio::time::sleep(retry_after).await;
                            continue;
                        }
                        Err(e) => {
                            warn!("drift-zulip: failed to register event queue: {e}");
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            continue;
                        }
                    },
                };

                match poll_client.get_events(&queue_id, last_event_id).await {
                    Ok(res) => {
                        let mut next_id = last_event_id;
                        for ev in res.events {
                            if ev.id > next_id {
                                next_id = ev.id;
                            }
                            if ev.event_type == "message"
                                && let Some(msg) = ev.message
                            {
                                let _ = msg_tx.send(msg).await;
                            }
                        }
                        queue = Some((queue_id, next_id));
                    }
                    Err(ZulipClientError::BadEventQueueId) => {
                        warn!("drift-zulip: event queue expired; re-registering");
                        queue = None;
                    }
                    Err(ZulipClientError::RateLimited { retry_after }) => {
                        warn!(?retry_after, "drift-zulip: rate limited polling events");
                        queue = Some((queue_id, last_event_id));
                        tokio::time::sleep(retry_after).await;
                    }
                    Err(e) => {
                        warn!("drift-zulip: zulip poll error: {e}");
                        queue = Some((queue_id, last_event_id));
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        });

        let mut bridge = ZulipBridge::new(config);
        let mut flush_tick = tokio::time::interval(Duration::from_millis(500));

        loop {
            tokio::select! {
                _ = flush_tick.tick() => {
                    bridge.flush(false).await;
                }
                maybe_msg = msg_rx.recv() => {
                    let Some(msg) = maybe_msg else {
                        break;
                    };
                    let sessions = list_sessions(&state).await;
                    if let Some((session_id, content)) =
                        bridge.handle_message(&msg, &sessions).await
                    {
                        info!(
                            session_id = %session_id,
                            len = content.len(),
                            "drift-zulip: received session input"
                        );
                    }
                    bridge.flush(false).await;
                }
            }
        }

        poll_task.abort();
    })
}

async fn list_sessions(state: &ServerState) -> Vec<SessionSummary> {
    state
        .session_manager
        .list_sessions()
        .await
        .into_iter()
        .map(|s| SessionSummary {
            id: s.id.0,
            title: if s.name.trim().is_empty() {
                "Untitled".to_string()
            } else {
                s.name
            },
            busy: false,
            piped: false,
        })
        .collect()
}
