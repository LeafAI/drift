//! `mode: "async"`: a pending reply is a background task of the sender, and its arrival a message
//! in the sender's conversation.

use super::*;
use aisdk::core::language_model::LanguageModelResponseContentType;

/// What the model is told when the reply will come later.
pub(super) const LATER: &str = "The reply is added to this conversation when it arrives, and wakes \
    you if you are idle. Do not wait or poll for it: go on, or end your turn. task_stop stops \
    waiting; the other session keeps working.";

/// Everything the agent wrote in answer to `prompt`, in order, without its tool calls and their
/// results. `None` when the prompt is no longer in the history, as after a compaction.
pub(super) fn said_after(messages: &[Message], prompt: &str) -> Option<String> {
    let asked =
        messages.iter().rposition(|m| matches!(m, Message::User(u) if u.content == prompt))?;
    let said: Vec<&str> = messages[asked + 1..]
        .iter()
        .filter_map(|m| match m {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::Text(text)
                | LanguageModelResponseContentType::ReasonedResponse { text, .. } => Some(text),
                _ => None,
            },
            _ => None,
        })
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
        .collect();
    (!said.is_empty()).then(|| said.join("\n\n"))
}

impl AcpServer {
    /// Fails when the session cannot have one more task running.
    pub(super) async fn room_for_task(
        state: &ServerState,
        session_id: &DriftSessionId,
    ) -> Result<(), String> {
        let running = state
            .session_manager
            .list_background_tasks(session_id)
            .await
            .iter()
            .filter(|t| t.status == drift_core::BackgroundTaskStatus::Running)
            .count();
        match crate::background_exec::refusal(running, state.config.resolved_max_background_tasks())
        {
            Some(reason) => Err(format!("{reason} mode=\"notify\" needs no task.")),
            None => Ok(()),
        }
    }

    /// Waits for `reply` in the background and returns the id of the task that does.
    pub(super) async fn await_reply(
        state: &ServerState,
        session_id: &DriftSessionId,
        from: String,
        reply: impl std::future::Future<Output = serde_json::Value> + Send + 'static,
    ) -> String {
        let (task_id, stop, _) = state
            .session_manager
            .register_background_task(session_id, "prompt", format!("reply from {from}"))
            .await;
        let (state, session_id, id) = (state.clone(), session_id.clone(), task_id.clone());
        let manager = state.session_manager.clone();
        crate::log_writer::spawn_for(manager, session_id.clone(), async move {
            let result = tokio::select! {
                () = stop.cancelled() => return,
                result = reply => result,
            };
            Self::deliver_reply(&state, &session_id, &id, &from, &result).await;
        });
        task_id
    }

    pub(super) async fn agent_prompt_tool(
        state: &ServerState,
        session_id: &DriftSessionId,
        args: &serde_json::Value,
        depth: u32,
    ) -> Result<serde_json::Value, String> {
        Self::agent_prompt_at(&crate::agent_conn::drift_dir()?, state, session_id, args, depth)
            .await
    }

    /// [`Self::agent_prompt_tool`] with the peers of `dir`.
    pub(crate) async fn agent_prompt_at(
        dir: &std::path::Path,
        state: &ServerState,
        session_id: &DriftSessionId,
        args: &serde_json::Value,
        depth: u32,
    ) -> Result<serde_json::Value, String> {
        let (mode, call) = crate::agent_conn::prompt_call(args, depth)?;
        if mode != crate::prompt_mode::PromptMode::Async {
            return crate::agent_conn::talk_at(dir, &call).await;
        }
        Self::room_for_task(state, session_id).await?;
        crate::agent_conn::reach(dir, &call).await?;
        let target = call["session_id"].as_str().unwrap_or_default().to_string();
        let from = format!("Remote session {target}");
        let dir = dir.to_path_buf();
        let reply = async move {
            crate::agent_conn::talk_at(&dir, &call)
                .await
                .unwrap_or_else(|e| serde_json::json!({"status":"failed","error":e}))
        };
        let task = Self::await_reply(state, session_id, from, reply).await;
        Ok(serde_json::json!({"status":"accepted","task_id":task,"session_id":target,"note":LATER}))
    }

    async fn deliver_reply(
        state: &ServerState,
        session_id: &DriftSessionId,
        task_id: &str,
        from: &str,
        result: &serde_json::Value,
    ) {
        let status = if result["status"] == "completed" {
            drift_core::BackgroundTaskStatus::Completed
        } else {
            drift_core::BackgroundTaskStatus::Failed
        };
        let summary = format!("{from}: {}", result["status"].as_str().unwrap_or("failed"));
        state
            .session_manager
            .complete_background_task(session_id, task_id, status, Some(summary.clone()))
            .await;
        let message = Message::User(crate::prompt_mode::report(task_id, from, result).into());
        if let Err(e) = state.session_manager.add_background_report(session_id, message).await {
            tracing::warn!("{task_id}: the reply did not reach session {}: {e}", session_id.0);
            return;
        }
        Self::spawn_followup_turn(state.clone(), session_id.clone(), std::time::Duration::ZERO);
        let shown = format!("[background task {task_id}] reply from {summary}");
        for connection in state.connections.fanout(&session_id.0).await {
            let _ = connection.send_notification(SessionNotification::new(
                SessionId::new(session_id.0.clone()),
                SessionUpdate::AgentThoughtChunk(ContentChunk::new(create_text_content_block(
                    shown.clone(),
                ))),
            ));
        }
    }
}
