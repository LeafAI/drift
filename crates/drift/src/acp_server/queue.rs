//! Admitting, queueing and reordering prompts.

use super::*;

impl AcpServer {
    pub(crate) fn local_prompt_access(
        state: &ServerState,
        source: &str,
        target: &str,
        depth: u32,
    ) -> bool {
        let source_owner = state.connections.approvals().owner_of(source).flatten();
        let target_owner = state.connections.approvals().owner_of(target).flatten();
        if source_owner != target_owner {
            return false;
        }
        if depth > 0 {
            let epoch = ConnectionEpoch::new(ConnectionMeta::new(source_owner));
            return state.connections.shared_with(target, &epoch);
        }
        true
    }

    pub(super) async fn handle_enqueue(
        state: &ServerState,
        message: Dispatch,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
    ) {
        let Dispatch::Request(request, responder) = message else {
            return;
        };
        let params = request.params;
        let result = async {
            let id = params
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| AcpError::invalid_params().data("sessionId is required"))?;
            let prompt = params
                .get("prompt")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| AcpError::invalid_params().data("prompt is required"))?;
            let notify = params
                .get("notify")
                .map(|v| v.as_bool().ok_or_else(AcpError::invalid_params))
                .transpose()?
                .unwrap_or(true);
            state.connections.enter_peer_mode(&epoch).await;
            if !state.connections.permits(id, &epoch) || !Self::session_loadable(state, id).await {
                return Err(AcpError::new(-32602, "session not found or not accessible"));
            }
            let sid = DriftSessionId(id.to_string());
            let (request_id, completion) = Self::enqueue_message(
                state.clone(),
                sid,
                prompt.to_string(),
                "peer".into(),
                1,
                Some(epoch.clone()),
                None,
            )
            .map_err(|e| AcpError::new(-32602, e))?;
            Ok((request_id, completion, notify))
        }
        .await;
        match result {
            Err(e) => {
                let _ = responder.respond_with_result(Err(e));
            }
            Ok((id, _, true)) => {
                let _ = responder.respond_with_result(Ok(
                    serde_json::json!({"status":"accepted","request_id":id}),
                ));
            }
            Ok((_, completion, false)) => {
                // Do not block dispatch: the same connection must be able to
                // send cancel while this RPC waits. The accepted turn lives
                // independently of this connection and its response waiter.
                let _ = connection.spawn(async move {
                    let value =
                        completion.await.map_err(|_| AcpError::new(-32603, "queued turn failed"));
                    let _ = responder.respond_with_result(value);
                    Ok::<(), AcpError>(())
                });
            }
        }
    }

    /// Accept a literal message from another session, remote peer, or input
    /// source. The worker is independent of the caller and shares the same
    /// FIFO admission and cancellation registry as ordinary ACP turns.
    pub(crate) fn enqueue_message(
        state: ServerState,
        session: DriftSessionId,
        prompt: String,
        source: String,
        depth: u32,
        epoch: Option<ConnectionEpoch>,
        local_source: Option<String>,
    ) -> Result<(String, tokio::sync::oneshot::Receiver<serde_json::Value>), String> {
        if prompt.trim().is_empty() || prompt.len() > 256 * 1024 {
            return Err("prompt must be nonempty and at most 256 KiB".into());
        }
        let local_owner = local_source
            .as_ref()
            .map(|sender| state.connections.approvals().owner_of(sender).flatten());
        let ticket = if source == "input" || source == "client-insert" {
            state.connections.prompts.insert(&session.0, &source)?
        } else {
            state.connections.prompts.enqueue(&session.0, &source)?
        };
        let request_id = ticket.id().to_string();
        let id = request_id.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let manager = state.session_manager.clone();
        crate::log_writer::spawn_for(manager, session.clone(), async move {
            use futures::FutureExt;
            let lock = state.session_manager.turn_guard(&session).await;
            let Some(_guard) = ticket.begin(lock).await else {
                let _ = tx.send(serde_json::json!({"status":"cancelled","request_id":id,"stop_reason":"cancelled","text":""}));
                return;
            };
            let allowed = epoch.as_ref().is_none_or(|e| state.connections.permits(&session.0, e))
                && local_owner.as_ref().is_none_or(|owner| {
                    let target_owner = state.connections.approvals().owner_of(&session.0).flatten();
                    if *owner != target_owner {
                        return false;
                    }
                    if depth > 0 {
                        let epoch = ConnectionEpoch::new(ConnectionMeta::new(owner.clone()));
                        state.connections.shared_with(&session.0, &epoch)
                    } else {
                        true
                    }
                });
            if !allowed || !state.session_manager.session_exists(&session).await {
                let _ = tx.send(serde_json::json!({"status":"rejected","request_id":id,"error":"session not found or not accessible"}));
                return;
            }
            let _depth = crate::agent_conn::BrotherDepthGuard::enter(&session.0, depth);
            let cancel = _guard.token();
            state.cancellations.lock().await.insert(session.0.clone(), cancel.clone());
            let (stream_sink, stream_handle) = Self::session_stream(&state, &session.0);
            let asked = std::sync::OnceLock::new();
            let turn = async {
                let ctx = Self::make_session_context(&state, &session).await;
                state.memory.new_session(&ctx.cwd, &session.0).await;
                Self::ensure_system_message(&state, &session).await;
                let prompt = run_user_prompt_submit_hook(&state.hooks, &session, &ctx.cwd, &prompt)
                    .await
                    .map_err(AcpServerError::Internal)?;
                let prompt = if let Some(sender) = local_source {
                    format!("[Message from local session {sender}]\n{prompt}")
                } else if epoch.is_some() {
                    format!("[Message from remote Drift peer]\n{prompt}")
                } else {
                    prompt
                };
                let _ = asked.set(prompt.clone());
                state
                    .session_manager
                    .add_message(&session, Message::User(prompt.clone().into()))
                    .await?;
                let _ = state
                    .session_manager
                    .record_event(
                        &session,
                        TrajectoryEvent::User {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            content: prompt.clone(),
                        },
                    )
                    .await;
                if source != "input" {
                    broadcast_session_update(
                        &state,
                        &session.0,
                        SessionUpdate::UserMessageChunk(ContentChunk::new(
                            create_text_content_block(prompt),
                        )),
                    )
                    .await;
                }
                let mode = state.permissions.effective_mode(&session.0).await;
                let (prompter, user_prompter) =
                    Self::background_turn_prompters(&state, &session.0, mode);
                let session_data = state.session_manager.session_brief(&session).await?;
                if let Some(workflow) = session_data.workflow {
                    Self::run_workflow(state.clone(), &session.0, &workflow, prompter).await
                } else {
                    Self::run_tool_calling_loop(
                        state.clone(),
                        &session,
                        stream_sink.clone(),
                        None,
                        prompter,
                        user_prompter,
                    )
                    .await
                }
            };
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                r = std::panic::AssertUnwindSafe(turn).catch_unwind() => Some(r.unwrap_or_else(|p|Err(AcpServerError::Internal(format!("queued turn panicked: {}",panic_message(p.as_ref())))))),
            };
            remove_cancel_token_if_same(&state.cancellations, &session.0, &cancel).await;
            drop(stream_sink);
            if let Some(handle) = stream_handle {
                let _ = handle.await;
            }

            let _ = state.session_manager.save_messages(&session).await;
            let payload = match result {
                None => {
                    serde_json::json!({"status":"cancelled","request_id":id,"stop_reason":"cancelled","text":""})
                }
                Some(Ok(text)) => {
                    if !state.stream
                        || state
                            .session_manager
                            .session_brief(&session)
                            .await
                            .is_ok_and(|s| s.workflow.is_some())
                    {
                        broadcast_session_update(
                            &state,
                            &session.0,
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                create_text_content_block(text.clone()),
                            )),
                        )
                        .await;
                    }
                    // The sender gets all that was said, not only how the turn ended.
                    let said =
                        match (state.session_manager.get_session(&session).await, asked.get()) {
                            (Ok(data), Some(prompt)) => {
                                prompt_reports::said_after(&data.messages, prompt)
                            }
                            _ => None,
                        };
                    serde_json::json!({"status":"completed","request_id":id,"stop_reason":"end_turn",
                        "text":said.unwrap_or(text)})
                }
                Some(Err(error)) => {
                    serde_json::json!({"status":"failed","request_id":id,"error":error.to_string()})
                }
            };
            for client in state.connections.fanout(&session.0).await {
                if let Ok(notification) = agent_client_protocol::UntypedMessage::new(
                    "_cc.leafai/session/queueComplete",
                    serde_json::json!({"sessionId":session.0,"request_id":id,"status":payload["status"]}),
                ) {
                    let _ = client.send_notification(notification);
                }
            }
            let _ = tx.send(payload);
        });
        Ok((request_id, rx))
    }

    /// The same streamed text/reasoning delivery for ordinary and queued
    /// turns. Drain before admitting the next prompt.
    pub(super) fn session_stream(
        state: &ServerState,
        raw_id: &str,
    ) -> (
        Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
        Option<tokio::task::JoinHandle<()>>,
    ) {
        if state.stream {
            let (sd_tx, mut sd_rx) =
                tokio::sync::mpsc::unbounded_channel::<drift_provider::StreamDelta>();
            let stream_state = state.clone();
            let stream_raw_id = raw_id.to_string();
            let handle = crate::log_writer::spawn(async move {
                // Reasoning deltas arrive token-by-token, which renders as choppy
                // text on the client. Coalesce consecutive thinking pieces into
                // one thought chunk, flushing when any of these happens first:
                //   - ~1s of quiet since the last thinking delta (a debounce that
                //     keeps a coherent thought together until the model pauses),
                //   - answer text begins (the model moved past thinking), or
                //   - the stream closes (the response — possibly tool-call-only —
                //     completed).
                // Answer text is forwarded immediately — except whitespace-only
                // deltas: some models (agnes-2.0-flash) emit nothing but
                // newlines on the text channel during tool-calling steps, with
                // all real content in reasoning — forwarding those blank
                // deltas renders as empty message bubbles on the client.
                // Whitespace is therefore buffered in `pending_ws` and flushed
                // as a prefix of the next non-whitespace delta (preserving
                // intentional formatting like paragraph breaks), or silently
                // dropped when the stream/turn ends without further real text.
                // The sink spans the whole turn (several generations), so this
                // buffering also swallows the blank text of later tool-call-
                // only generations, not just a leading one.
                let mut thinking = String::new();
                let mut pending_ws = String::new();
                // Deadline pushed forward on every thinking delta, so it fires ~1s
                // after the model stops emitting reasoning rather than mid-thought.
                let mut flush_deadline: Option<tokio::time::Instant> = None;

                // Broadcasts to every connection currently attached to this
                // session, not just the one that started this turn -- see
                // `broadcast_session_update`'s doc. Per-connection send
                // failures are logged there and don't stop the stream: with
                // more than one attached client, one going away is not a
                // reason to stop delivering to the others.
                async fn send_thought(state: &ServerState, raw_id: &str, text: String) {
                    broadcast_session_update(
                        state,
                        raw_id,
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            create_text_content_block(text),
                        )),
                    )
                    .await;
                }

                loop {
                    let delta = match flush_deadline {
                        Some(deadline) => tokio::select! {
                            biased;
                            d = sd_rx.recv() => d,
                            _ = tokio::time::sleep_until(deadline) => {
                                send_thought(
                                    &stream_state,
                                    &stream_raw_id,
                                    std::mem::take(&mut thinking),
                                )
                                .await;
                                flush_deadline = None;
                                continue;
                            }
                        },
                        None => sd_rx.recv().await,
                    };

                    match delta {
                        Some(drift_provider::StreamDelta::Activity) => continue,
                        Some(drift_provider::StreamDelta::Reasoning(r)) => {
                            thinking.push_str(&r);
                            // Reset the debounce: flush only once the model goes
                            // quiet for ~1s, keeping a single thought intact.
                            flush_deadline = Some(
                                tokio::time::Instant::now() + std::time::Duration::from_secs(1),
                            );
                        }
                        Some(drift_provider::StreamDelta::Text(t)) => {
                            // Whitespace-only text: hold it back (don't flush
                            // thinking, don't emit a bubble). It is prepended to
                            // the next real delta so intentional formatting
                            // (paragraph breaks) survives, and silently dropped
                            // if none ever arrives.
                            if t.trim().is_empty() {
                                pending_ws.push_str(&t);
                                continue;
                            }
                            // Real answer text is starting: flush pending thinking
                            // first so it renders as a complete block before it.
                            if !thinking.is_empty() {
                                send_thought(
                                    &stream_state,
                                    &stream_raw_id,
                                    std::mem::take(&mut thinking),
                                )
                                .await;
                            }
                            flush_deadline = None;
                            let payload = format!("{}{t}", std::mem::take(&mut pending_ws));
                            broadcast_session_update(
                                &stream_state,
                                &stream_raw_id,
                                SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                    create_text_content_block(payload),
                                )),
                            )
                            .await;
                        }
                        None => {
                            // Stream closed: flush any trailing thinking.
                            if !thinking.is_empty() {
                                send_thought(
                                    &stream_state,
                                    &stream_raw_id,
                                    std::mem::take(&mut thinking),
                                )
                                .await;
                            }
                            break;
                        }
                    }
                }
            });
            (Some(sd_tx), Some(handle))
        } else {
            (None, None)
        }
    }

    /// Opt-in progress for browser requests. Unicast correlation metadata
    /// never changes the standard ACP prompt response or other clients' wire.
    pub(super) fn queue_progress(
        connection: &ConnectionTo<Client>,
        req: &PromptRequest,
        status: &str,
        request_id: Option<&str>,
    ) {
        let Some(client_id) = req
            .meta
            .as_ref()
            .and_then(|m| m.get("cc.leafai/queueRequest"))
            .and_then(serde_json::Value::as_str)
            .filter(|v| !v.is_empty() && v.len() <= 128)
        else {
            return;
        };
        if let Ok(notification) = agent_client_protocol::UntypedMessage::new(
            SESSION_QUEUE_PROGRESS,
            serde_json::json!({"sessionId":req.session_id.0,"client_id":client_id,"request_id":request_id,"status":status}),
        ) {
            let _ = connection.send_notification(notification);
        }
    }

    pub(super) fn handle_promote(state: &ServerState, message: Dispatch, epoch: &ConnectionEpoch) {
        let Dispatch::Request(request, responder) = message else { return };
        let result = (|| {
            let id = request
                .params
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(AcpError::invalid_params)?;
            let request_id = request
                .params
                .get("request_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(AcpError::invalid_params)?;
            if epoch.is_peer() || !state.connections.permits(id, epoch) {
                return Err(AcpError::new(-32602, "session not found or not accessible"));
            }
            let promoted = state.connections.prompts.promote(id, request_id);
            Ok(serde_json::json!({"promoted":promoted,"request_id":request_id}))
        })();
        let _ = responder.respond_with_result(result);
    }

    pub(super) fn handle_dequeue(state: &ServerState, message: Dispatch, epoch: &ConnectionEpoch) {
        let Dispatch::Request(request, responder) = message else { return };
        let result = (|| {
            let id = request
                .params
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(AcpError::invalid_params)?;
            let request_id = request
                .params
                .get("request_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(AcpError::invalid_params)?;
            if epoch.is_peer() || !state.connections.permits(id, epoch) {
                return Err(AcpError::new(-32602, "session not found or not accessible"));
            }
            let removed = state.connections.prompts.remove(id, request_id);
            Ok(serde_json::json!({"removed":removed,"request_id":request_id}))
        })();
        let _ = responder.respond_with_result(result);
    }

    pub(super) async fn admit_prompt(
        state: &ServerState,
        req: &PromptRequest,
        epoch: &ConnectionEpoch,
    ) -> Result<Option<crate::prompt_queue::Ticket>, AcpError> {
        let id = req.session_id.0.as_ref();
        let depth = crate::agent_conn::depth_from_meta(req.meta.as_ref());
        if depth > 0 {
            state.connections.enter_peer_mode(epoch).await;
        }
        if !state.connections.permits(id, epoch)
            || (epoch.is_peer() && !Self::session_loadable(state, id).await)
        {
            return Err(AcpError::new(-32602, "session not found or not accessible"));
        }
        validate_attachments(&req.prompt).map_err(|e| AcpError::invalid_params().data(e))?;
        let attached = has_attachments(&req.prompt);
        let raw_text = extract_text_from_prompt(&req.prompt);
        let priority = req
            .meta
            .as_ref()
            .and_then(|m| m.get("cc.leafai/insert"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if priority {
            if epoch.is_peer() {
                return Err(AcpError::new(
                    -32602,
                    "priority insertion is reserved for direct users",
                ));
            }
            if (raw_text.trim().is_empty() && !attached) || raw_text.len() > 256 * 1024 {
                return Err(AcpError::new(
                    -32602,
                    "inserted prompt must be nonempty and at most 256 KiB",
                ));
            }
            if !Self::session_loadable(state, id).await {
                return Err(AcpError::new(-32602, "session not found or not accessible"));
            }
            return state
                .connections
                .prompts
                .insert(id, "client-insert")
                .map(Some)
                .map_err(|e| AcpError::new(-32602, e));
        }
        let management = !attached
            && crate::plugin_invoke::parse(&raw_text).is_none()
            && crate::slash::parse_slash(&raw_text).is_some();
        if management {
            return Ok(None);
        }
        state
            .connections
            .prompts
            .enqueue(id, if epoch.is_peer() { "peer" } else { "client" })
            .map(Some)
            .map_err(|e| AcpError::new(-32602, e))
    }
}
