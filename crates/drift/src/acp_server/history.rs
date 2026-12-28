//! Replaying and paging through the history of a session.

use super::*;

/// How many messages of a history are rendered between pauses that let other requests run.
pub(super) const REPLAY_YIELD_EVERY: usize = 64;

/// A call a `code_exec` script made, as read back from the trajectory for replay.
pub(super) struct ReplayedScriptCall {
    pub(super) tool_name: String,
    pub(super) tool_call_id: String,
    pub(super) input: serde_json::Value,
    pub(super) outcome: Option<ReplayedOutcome>,
}

pub(super) struct ReplayedOutcome {
    pub(super) output: serde_json::Value,
    pub(super) error: Option<String>,
}

/// The tool that a stored `use_tool` call ran, with the id of the call.
fn ran_by_use_tool(name: &str, id: &str, input: &serde_json::Value) -> Option<(String, String)> {
    if name != drift_tools::USE_TOOL_NAME {
        return None;
    }
    let (tool, arguments) = tool_catalog::unwrap_call(input)?;
    arguments.map(|_| (id.to_string(), tool))
}

impl AcpServer {
    /// Streams `session_id`'s entire in-memory conversation history back to
    /// the client via `session/update` notifications, per ACP `session/load`
    /// semantics ("Stream the entire conversation history back to the client
    /// via notifications" -- see the protocol docs linked on
    /// [`LoadSessionRequest`]). Deliberately **not** called by
    /// `handle_resume_session`: the spec explicitly distinguishes the two --
    /// `session/resume` "resumes an existing session without returning
    /// previous messages (unlike `session/load`)" -- so resume only restores
    /// the in-memory `Session` (via [`Self::ensure_session`]) without ever
    /// replaying it to the client.
    ///
    /// Replays whatever the in-memory history currently holds -- i.e. after
    /// any compaction summaries have already collapsed older messages, but
    /// including every message that has *not yet* been compacted away. A
    /// message that was already dropped by a previous `/compact` is gone
    /// from history entirely (that's the whole point of compaction) and so
    /// is never replayed; this is not a gap in replay, it mirrors exactly
    /// what a fresh generation request to the model would see.
    ///
    /// Renders each stored message through the same `StoredMessage`
    /// conversion used for the on-disk JSONL format, so the mapping to ACP
    /// update kinds is one single source of truth rather than duplicating
    /// `aisdk::core::messages::Message` pattern matching here. Maps:
    /// - `System`/`Developer` -> not replayed (an implementation detail the
    ///   client never needs to see; the client already knows the agent has
    ///   *a* system prompt without needing its exact text streamed back).
    /// - `User` -> `UserMessageChunk`.
    /// - Plain assistant text/reasoning -> `AgentMessageChunk`/
    ///   `AgentThoughtChunk`.
    /// - A tool call (`ToolCall`/`ReasonedToolCall`, one or more calls) ->
    ///   one `ToolCall` update per call, `InProgress` (there is no
    ///   after-the-fact "this call already finished" status distinct from
    ///   its paired result, so the immediately following `Tool` message's
    ///   `ToolCallUpdate` is what actually reports its outcome).
    /// - `Tool` -> a `ToolCallUpdate` correlated by id, `Completed`/`Failed`.
    ///
    /// Best-effort throughout: a send failure for one message is logged and
    /// replay continues with the rest, matching `advertise_commands`'s
    /// failure handling immediately below.
    pub(super) async fn replay_session_history(
        state: &ServerState,
        session_id: &DriftSessionId,
        connection: &ConnectionTo<Client>,
        page: Option<drift_core::history::HistoryPage>,
    ) {
        // Times only come with a page: a client that asked for none gets the
        // replay exactly as before.
        let (messages, times) = match page {
            Some(page) => (page.messages, page.times),
            None => match state.session_manager.get_messages(session_id).await {
                Ok(m) => (m, Vec::new()),
                Err(e) => {
                    warn!("Failed to load messages to replay for session {}: {}", session_id.0, e);
                    return;
                }
            },
        };

        let acp_session_id: SessionId = session_id.0.clone().into();
        let mut send = |update: SessionUpdate| {
            let notification = SessionNotification::new(acp_session_id.clone(), update);
            if let Err(e) = connection.send_notification(notification) {
                warn!("Failed to replay a session/update for session {}: {}", session_id.0, e);
            }
        };
        Self::replay_messages(state, session_id, &messages, &times, &mut send).await;
    }

    /// Renders `messages` (all of a session's history, or one page of it) as the
    /// `session/update`s a client is shown, handing each to `emit` in order. See
    /// [`Self::replay_session_history`] for how each kind of message is rendered.
    ///
    /// Gives way to other work every [`REPLAY_YIELD_EVERY`] messages: a long history is
    /// rendered on the connection's own task, and without that every other request on the
    /// connection would wait for the whole of it.
    pub(crate) async fn replay_messages(
        state: &ServerState,
        session_id: &DriftSessionId,
        messages: &[Message],
        times: &[chrono::DateTime<chrono::Utc>],
        emit: &mut (dyn FnMut(SessionUpdate) + Send),
    ) {
        let has_results = messages.iter().any(|m| matches!(m, Message::Tool(_)));
        // File changes persisted when the calls ran, keyed by tool-call id, so a
        // reloaded session shows the same diffs the live one did. Loaded once; a
        // missing or damaged file just means replay without diffs. Only a tool
        // result can carry one, so a page without results reads nothing.
        let mut changes: std::collections::HashMap<String, drift_tools::ChangeReport> =
            if has_results {
                state
                    .session_manager
                    .load_changes(session_id)
                    .await
                    .iter()
                    .filter_map(crate::tool_diff::from_record)
                    .collect()
            } else {
                Default::default()
            };
        // What `code_exec` scripts called, by script call id, in the order they ran. Only a
        // `code_exec` result has any, and the trajectory they are read from can be hundreds
        // of megabytes, so it is opened only for a page that holds one.
        let ran_script = messages.iter().any(|m| {
            matches!(m, Message::Tool(t) if t.tool.name == drift_tools::CODE_EXEC_TOOL_NAME
                || t.tool.name == drift_tools::USE_TOOL_NAME)
        });
        let mut script_calls = if ran_script {
            Self::script_calls_by_parent(
                state.session_manager.load_nested_trajectory(session_id).await,
            )
        } else {
            Default::default()
        };

        // The tool each `use_tool` call ran, by call id: its result is shown under that name too.
        let mut ran: HashMap<String, String> = HashMap::new();
        for (index, message) in messages.iter().enumerate() {
            if index > 0 && index % REPLAY_YIELD_EVERY == 0 {
                tokio::task::yield_now().await;
            }
            let mut send = |update: SessionUpdate| emit(stamped(update, times.get(index)));
            match StoredMessage::from(message) {
                StoredMessage::System { .. } => {}
                StoredMessage::User { content, media } => {
                    send(SessionUpdate::UserMessageChunk(ContentChunk::new(
                        create_text_content_block(content),
                    )));
                    for image in media.into_iter().filter(|m| m.mime_type.starts_with("image/")) {
                        send(SessionUpdate::UserMessageChunk(ContentChunk::new(
                            ContentBlock::Image(
                                agent_client_protocol::schema::v1::ImageContent::new(
                                    image.data,
                                    image.mime_type,
                                ),
                            ),
                        )));
                    }
                }
                StoredMessage::Assistant { content, reasoning } => {
                    if let Some(reasoning) = reasoning.filter(|r| !r.is_empty()) {
                        send(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            create_text_content_block(reasoning),
                        )));
                    }
                    if !content.is_empty() {
                        send(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            create_text_content_block(content),
                        )));
                    }
                }
                StoredMessage::ToolCall { tool_name, tool_call_id, input } => {
                    ran.extend(ran_by_use_tool(&tool_name, &tool_call_id, &input));
                    send(Self::replay_tool_call_update(&tool_name, &tool_call_id, input));
                }
                StoredMessage::ReasonedToolCall { text, reasoning, tool_calls, .. } => {
                    if !reasoning.is_empty() {
                        send(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            create_text_content_block(reasoning),
                        )));
                    }
                    if !text.is_empty() {
                        send(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            create_text_content_block(text),
                        )));
                    }
                    for call in tool_calls {
                        ran.extend(ran_by_use_tool(
                            &call.tool_name,
                            &call.tool_call_id,
                            &call.input,
                        ));
                        send(Self::replay_tool_call_update(
                            &call.tool_name,
                            &call.tool_call_id,
                            call.input,
                        ));
                    }
                }
                StoredMessage::Tool { tool_name, tool_call_id, output, error } => {
                    let tool_name = ran.remove(&tool_call_id).unwrap_or(tool_name);
                    // The calls a script made ran before it finished, so they come first.
                    for call in script_calls.remove(&tool_call_id).unwrap_or_default() {
                        send(Self::replay_tool_call_update_under(
                            &call.tool_name,
                            &call.tool_call_id,
                            call.input,
                            Some(&tool_call_id),
                        ));
                        if let Some(done) = call.outcome {
                            send(SessionUpdate::ToolCallUpdate(Self::replayed_completion(
                                &call.tool_name,
                                &call.tool_call_id,
                                done.output,
                                done.error,
                                Some(&tool_call_id),
                                &mut changes,
                            )));
                        }
                    }
                    send(SessionUpdate::ToolCallUpdate(Self::replayed_completion(
                        &tool_name,
                        &tool_call_id,
                        output,
                        error,
                        None,
                        &mut changes,
                    )));
                }
            }
        }
    }

    /// The completed `tool_call_update` for a replayed call: its result, and the diff it made if
    /// one was kept (a failed call changed nothing, whatever may be on file).
    pub(super) fn replayed_completion(
        tool_name: &str,
        tool_call_id: &str,
        output: serde_json::Value,
        error: Option<String>,
        parent: Option<&str>,
        changes: &mut std::collections::HashMap<String, drift_tools::ChangeReport>,
    ) -> ToolCallUpdate {
        let (status, content_value) = match error {
            Some(err_text) => (ToolCallStatus::Failed, serde_json::json!({ "error": err_text })),
            None => (ToolCallStatus::Completed, output),
        };
        let acp_id = acp_tool_call_id(&Some(tool_call_id.to_string()), tool_name);
        let change = changes.remove(acp_id.0.as_ref()).filter(|_| status != ToolCallStatus::Failed);
        let mut content = Vec::with_capacity(2);
        if let Some(diff) = change.as_ref().and_then(crate::tool_diff::diff_content) {
            content.push(diff);
        }
        content.push(ToolCallContent::Content(AcpContent::new(create_text_content_block(
            tool_result_text(&content_value),
        ))));
        let fields = ToolCallUpdateFields::new()
            .status(status)
            .title(tool_name.to_string())
            .content(content)
            .raw_output(content_value);
        let mut meta = tool_call_meta(tool_name);
        if let Some(extra) = change.as_ref().and_then(crate::tool_diff::diff_meta) {
            meta.extend(extra);
        }
        if let Some(parent) = parent {
            meta.insert(PARENT_TOOL_CALL_META_KEY.into(), parent.into());
        }
        ToolCallUpdate::new(acp_id, fields).meta(meta)
    }

    /// The calls `code_exec` scripts made, grouped under the script call that made them, each with
    /// its outcome if it finished, in the order they ran.
    pub(super) fn script_calls_by_parent(
        events: Vec<TrajectoryEvent>,
    ) -> std::collections::HashMap<String, Vec<ReplayedScriptCall>> {
        let mut by_parent: std::collections::HashMap<String, Vec<ReplayedScriptCall>> =
            std::collections::HashMap::new();
        for event in events {
            match event {
                TrajectoryEvent::ToolUse {
                    tool_name,
                    arguments,
                    tool_call_id: Some(tool_call_id),
                    parent_tool_call_id: Some(parent),
                    ..
                } => by_parent.entry(parent).or_default().push(ReplayedScriptCall {
                    tool_name,
                    tool_call_id,
                    input: arguments,
                    outcome: None,
                }),
                TrajectoryEvent::ToolResult {
                    content,
                    is_error,
                    tool_call_id: Some(tool_call_id),
                    parent_tool_call_id: Some(parent),
                    ..
                } => {
                    let call = by_parent.get_mut(&parent).and_then(|calls| {
                        calls.iter_mut().find(|c| c.tool_call_id == tool_call_id)
                    });
                    if let Some(call) = call {
                        let error = is_error.then(|| tool_result_text(&content));
                        call.outcome = Some(ReplayedOutcome { output: content, error });
                    }
                }
                _ => {}
            }
        }
        by_parent
    }

    /// Builds the `ToolCall` (not `ToolCallUpdate`) session update announcing
    /// a replayed tool call, shared by both `StoredMessage::ToolCall` and
    /// `StoredMessage::ReasonedToolCall`'s per-call replay in
    /// [`Self::replay_session_history`].
    pub(super) fn replay_tool_call_update(
        tool_name: &str,
        tool_call_id: &str,
        input: serde_json::Value,
    ) -> SessionUpdate {
        Self::replay_tool_call_update_under(tool_name, tool_call_id, input, None)
    }

    /// [`Self::replay_tool_call_update`] for a call a script made, nested under `parent`.
    pub(super) fn replay_tool_call_update_under(
        tool_name: &str,
        tool_call_id: &str,
        input: serde_json::Value,
        parent: Option<&str>,
    ) -> SessionUpdate {
        // Live, a call through `use_tool` is shown as the call it stands for.
        let (inner, input) = match tool_catalog::unwrap_call(&input) {
            Some((name, Some(arguments))) if tool_name == drift_tools::USE_TOOL_NAME => {
                (Some(name), arguments)
            }
            _ => (None, input),
        };
        let tool_name = inner.as_deref().unwrap_or(tool_name);
        let mut meta = tool_call_meta(tool_name);
        if let Some(parent) = parent {
            meta.insert(PARENT_TOOL_CALL_META_KEY.into(), parent.into());
        }
        let acp_call = AcpToolCall::new(
            acp_tool_call_id(&Some(tool_call_id.to_string()), tool_name),
            tool_name.to_string(),
        )
        .kind(map_tool_kind(tool_name))
        .status(ToolCallStatus::InProgress)
        .raw_input(input)
        .meta(meta);
        SessionUpdate::ToolCall(acp_call)
    }

    /// The history of a `session/load` that wants it in the response: what came after the
    /// message the client names (`resumed`), or the newest page if it names none, the message
    /// is gone, or too much has happened since.
    pub(super) async fn inline_history(
        state: &ServerState,
        session_id: &DriftSessionId,
        request: &crate::session_history::LoadHistory,
    ) -> serde_json::Value {
        let manager = &state.session_manager;
        let missed = match &request.after {
            Some(cursor) => {
                let limit = crate::session_history::MAX_HISTORY_LIMIT;
                manager
                    .history_page(session_id, drift_core::HistoryRange::After(cursor), limit)
                    .await
                    .ok()
            }
            None => None,
        };
        let resumed = missed.is_some();
        let page = match missed {
            Some(page) => page,
            None => match manager.history_page(session_id, request.range(), request.limit).await {
                Ok(page) => page,
                Err(_) => return serde_json::Value::Null,
            },
        };
        let mut updates = Vec::new();
        Self::replay_messages(state, session_id, &page.messages, &page.times, &mut |update| {
            updates.push(update)
        })
        .await;
        let mut details = crate::session_history::page_details(&page);
        details.insert("resumed".into(), serde_json::json!(resumed));
        details.insert("updates".into(), serde_json::json!(updates));
        serde_json::Value::Object(details)
    }

    /// Handles `_cc.leafai/session/history`: the page of a session's history before a cursor.
    pub(super) async fn handle_session_history(
        state: &ServerState,
        message: Dispatch,
        epoch: &ConnectionEpoch,
    ) {
        let Dispatch::Request(request, responder) = message else { return };
        let result = Self::session_history(state, request.params(), epoch).await;
        if let Err(error) = responder.respond_with_result(result) {
            tracing::warn!("session history response failed: {error}");
        }
    }

    /// One page of history, rendered as the same `session/update`s a `session/load` replays,
    /// but returned in the response: a client puts them in front of what it already shows,
    /// and must be able to tell them from updates of a turn that is running meanwhile.
    ///
    /// Only for a session this connection has loaded (or resumed, or prompted) and may still
    /// access. That is no more than `session/load` itself hands out, and it never brings a
    /// session into memory.
    pub(super) async fn session_history(
        state: &ServerState,
        params: &serde_json::Value,
        epoch: &ConnectionEpoch,
    ) -> Result<serde_json::Value, AcpError> {
        let request = crate::session_history::PageRequest::from_params(params)
            .map_err(|reason| AcpError::invalid_params().data(reason))?;
        let not_loaded = || AcpError::new(-32602, "session not found or not loaded here");
        if !state.connections.permits(&request.session_id, epoch)
            || !state.connections.is_attached(&request.session_id, epoch).await
        {
            return Err(not_loaded());
        }
        let session_id = DriftSessionId(request.session_id.clone());
        let page = state
            .session_manager
            .history_page(&session_id, request.range(), request.limit)
            .await
            .map_err(|error| match error {
                // The message the client named was folded into a summary by a compaction
                // since. Told apart from the other failures so it can load the session again.
                drift_core::CoreError::HistoryCursorNotFound => {
                    AcpError::new(-32602, "history cursor not found")
                        .data(serde_json::json!({ "reason": "cursor_not_found" }))
                }
                _ => not_loaded(),
            })?;

        let mut updates = Vec::new();
        Self::replay_messages(state, &session_id, &page.messages, &page.times, &mut |update| {
            updates.push(update)
        })
        .await;
        let mut result = crate::session_history::page_details(&page);
        result.insert("sessionId".into(), serde_json::json!(request.session_id));
        result.insert(
            "updates".into(),
            serde_json::to_value(updates).map_err(|_| AcpError::internal_error())?,
        );
        Ok(serde_json::Value::Object(result))
    }
}
