//! The ACP side of `/input`: how a line printed by an input source becomes a turn.
//!
//! A complete line is inserted at the head as a literal user message and aborts the active turn. Text is shown to every client watching the session as it
//! arrives, as pieces of a user message, before its line is complete; the answer comes as the
//! turn's reply.

use agent_client_protocol::schema::v1::{ContentChunk, SessionUpdate};
use async_trait::async_trait;
use drift_core::SessionId as DriftSessionId;

use crate::acp_server::{
    AcpServer, ServerState, broadcast_session_update, create_text_content_block,
};
use crate::input_source::{InputContext, InputHost, STARTUP_WINDOW};

/// What `/input` needs to know about the session it runs in.
pub(crate) async fn context(state: &ServerState, session_id: &DriftSessionId) -> InputContext {
    let cwd = AcpServer::make_session_context(state, session_id).await.cwd;
    InputContext {
        sessions: state.session_manager.clone(),
        session_id: session_id.clone(),
        cwd,
        max_tasks: state.config.resolved_max_background_tasks(),
        disabled_by_policy: state
            .config
            .worker_policy
            .as_ref()
            .is_some_and(|policy| policy.disable_shell_escape),
        startup_window: STARTUP_WINDOW,
    }
}

pub(crate) struct AcpInputHost {
    state: ServerState,
    session_id: DriftSessionId,
}

impl AcpInputHost {
    pub(crate) fn new(state: ServerState, session_id: DriftSessionId) -> Self {
        Self { state, session_id }
    }
}

#[async_trait]
impl InputHost for AcpInputHost {
    async fn echo(&self, text: String) {
        broadcast_session_update(
            &self.state,
            &self.session_id.0,
            SessionUpdate::UserMessageChunk(ContentChunk::new(create_text_content_block(text))),
        )
        .await;
    }

    async fn deliver(&self, text: String) {
        let state = &self.state;
        let id = &self.session_id;
        if let Err(e) = AcpServer::enqueue_message(
            state.clone(),
            id.clone(),
            text,
            "input".into(),
            0,
            None,
            None,
        ) {
            tracing::warn!("input source: could not queue line for session {}: {e}", id.0);
        }
    }

    async fn notify(&self, text: String) {
        broadcast_session_update(
            &self.state,
            &self.session_id.0,
            SessionUpdate::AgentMessageChunk(ContentChunk::new(create_text_content_block(text))),
        )
        .await;
    }
}
