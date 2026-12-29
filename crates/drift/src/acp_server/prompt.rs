//! Handling `session/prompt` and `session/cancel`.

use super::*;

impl AcpServer {
    /// Handles a prompt request with tool calling support.
    /// Handles a `session/cancel` notification by signalling the cancellation
    /// token for the targeted session, if a prompt turn is currently in flight.
    pub(super) async fn handle_cancel(state: ServerState, cancel: CancelNotification) {
        let sid = cancel.session_id.0.to_string();
        debug!("Received cancel notification for session: {}", sid);
        if !state.connections.prompts.abort(&sid)
            && let Some(token) = state.cancellations.lock().await.get(&sid)
        {
            token.cancel();
        }
    }

    pub(super) async fn handle_prompt_request(
        state: ServerState,
        req: PromptRequest,
        responder: agent_client_protocol::Responder<PromptResponse>,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
        ticket: Option<crate::prompt_queue::Ticket>,
        expiry: Option<drift_core::agent_link::AuthorizationExpiry>,
    ) {
        let raw_id: String = req.session_id.0.to_string();
        debug!("Received prompt request for session: {}", raw_id);

        let session_id = DriftSessionId(raw_id.clone());
        let depth = crate::agent_conn::depth_from_meta(req.meta.as_ref());
        let management = ticket.is_none();
        let _turn_guard = if let Some(ticket) = ticket {
            let lock = state.session_manager.turn_guard(&session_id).await;
            let admission = async {
                if let Some(revoked) = expiry.clone() {
                    tokio::select! {
                        biased;
                        _ = revoked => None,
                        guard = ticket.begin(lock) => guard,
                    }
                } else {
                    ticket.begin(lock).await
                }
            };
            let Some(guard) = admission.await else {
                let _ = responder.respond(PromptResponse::new(StopReason::Cancelled));
                return;
            };
            Some(guard)
        } else {
            None
        };
        if !state.connections.permits(&raw_id, &epoch) {
            let _ = responder
                .respond_with_error(AcpError::new(-32602, "session not found or not accessible"));
            return;
        }
        // A logout must still stop a turn after its original socket has gone.
        // Target this guard's token only, never a later turn on the same session.
        let _revocation = expiry.zip(_turn_guard.as_ref()).map(|(revoked, guard)| {
            let token = guard.token();
            let watcher = tokio::spawn(async move {
                revoked.await;
                token.cancel();
            });
            AbortOnDrop(vec![watcher.abort_handle()])
        });
        let depth = if epoch.is_peer() { depth.max(1) } else { depth };
        let _brother_depth =
            (!management).then(|| crate::agent_conn::BrotherDepthGuard::enter(&raw_id, depth));

        // Remember this connection for the session so a background task
        // started outside this handler's scope (schedule_wakeup's deferred
        // re-prompt) can still reach the client once it fires. Tagged with
        // this connection's epoch so `acp_ws` can remove exactly its own
        // entries once the WebSocket connection closes, without disturbing
        // one a newer connection may have since inserted for the same
        // session id (see [`ConnectionRegistry`]'s doc comment).
        if !state.connections.insert(raw_id.clone(), epoch.clone(), connection.clone()).await {
            let _ = responder
                .respond_with_error(AcpError::new(-32602, "session not found or not accessible"));
            return;
        }
        let sender_epoch = epoch.clone();

        Self::queue_progress(&connection, &req, "started", None);

        // Wire up the session-scope memory path unconditionally, before the
        // session-exists branch below: `MemoryBinding`'s session-scope
        // manager starts with no storage path configured (see its doc
        // comment) and only `new_session` sets one. `handle_new_session`
        // (ACP `session/new`) and the create-fresh branch of `ensure_session`
        // both call it, but this handler -- the actual `session/prompt` entry
        // point every real turn goes through, including a session that was
        // already restored/created earlier in this same connection's
        // lifetime -- previously never did, on any of its three branches
        // (restore, create-fresh, or already-in-memory). `memory_add(scope:
        // "session")` therefore always failed with "No storage path
        // configured" for a real prompt turn, even though the same call
        // under `scope: "user"` succeeded (that scope's path is set at
        // `MemoryBinding::new()` and never depends on this hook). Setting it
        // here, unconditionally and idempotently, before any branch runs
        // closes that gap for every path through this handler.
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        state.memory.new_session(&cwd, &raw_id).await;

        // Restore existing session from disk, or create new one. A session another request
        // restored a moment ago is "already loaded", not "missing": see `ensure_session`.
        let outcome = state.session_manager.load_session(&session_id).await;
        if outcome != drift_core::LoadOutcome::AlreadyLoaded {
            if outcome == drift_core::LoadOutcome::NotFound {
                // No persisted session — create fresh
                if let Some(workflow) = state.workflow_definition.clone() {
                    state
                        .session_manager
                        .create_session_with_id_and_workflow(
                            &raw_id,
                            "ACP Session".to_string(),
                            workflow,
                        )
                        .await;
                } else {
                    state
                        .session_manager
                        .create_session_with_id(&raw_id, "ACP Session".to_string())
                        .await;
                }
                // Inject the active agent's system prompt for both branches.
                // Tool documentation is synced to the provider lazily, at
                // the first actual generation call (see `call_provider`'s
                // doc), NOT here via a standalone `provider.lock().await`:
                // this whole branch runs unconditionally before this
                // request is even known to be a slash command (the
                // interception below hasn't run yet), so locking the
                // provider here would make e.g. `/delegate` contend for the
                // same mutex an already-running turn holds locked for its
                // entire LLM HTTP round-trip -- visibly stalling a command
                // that was never going to touch the provider at all.
                let layout = session_project_layout(&state, &session_id).await;
                let full = format!("{}\n\n{layout}", state.base_system_prompt());
                if let Some(owner) = sender_epoch.owner() {
                    state.session_manager.set_session_owner(&session_id, owner).await;
                }
                state
                    .session_manager
                    .add_message(&session_id, Message::System(full.as_str().into()))
                    .await
                    .ok();
            } else {
                // Restored from disk: a turn that crashed before its
                // end-of-turn `save_messages` call can leave `messages.json`
                // with no system message at all (see `ensure_system_message`
                // for the full explanation and why this matters especially
                // for Anthropic's OAuth-bearer path). Repair it here too, not
                // just on the `session/resume` path, since a client may send
                // `session/prompt` directly against a session ID it never
                // explicitly resumed.
                Self::ensure_system_message(&state, &session_id).await;
            }
        } else {
            // Already in memory — e.g. an earlier `session/resume` on this
            // same connection already restored it, possibly without a system
            // message. Idempotent no-op if one is already present.
            Self::ensure_system_message(&state, &session_id).await;
        }

        // The session is loaded: from here on this turn logs to its own drift.log.
        crate::log_writer::locate(state.session_manager.session_log_path(&session_id).await);

        // Intercept `/skill:<plugin>:<skill>`, `/cmd:<plugin>:<command>`, and
        // `/agent:<plugin>:<agent>` BEFORE the built-in slash-command parser
        // below: `plugin_invoke::parse` only recognizes those three exact
        // prefixes and returns `None` for anything else (including plain
        // `/skill` with no plugin, which `parse_slash` doesn't otherwise
        // claim either), so checking it first cannot shadow any built-in
        // command. The reverse order would be wrong: `parse_slash`'s
        // catch-all `other => Unknown command: /{other}` arm matches
        // *everything* starting with `/`, so it would swallow
        // `/skill:demo:greet` as an "unknown command" before this branch
        // ever ran.
        //
        // Unlike the built-in slash commands below, these do NOT
        // short-circuit the turn on success: resolution failure ends the
        // turn with an error reply (matching a slash-command usage error),
        // but success rewrites the effective prompt text and falls through
        // into the normal turn flow, so the model actually runs against the
        // resolved skill/command/agent content. `/agent` additionally
        // replaces the session's active system message before falling
        // through (or, with no `description`, ends the turn immediately
        // after switching — there is nothing to run yet).
        let raw_prompt_text = extract_text_from_prompt(&req.prompt);
        let literal_insert = req
            .meta
            .as_ref()
            .and_then(|m| m.get("cc.leafai/insert"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
            || has_attachments(&req.prompt);
        // Client-attached media (e.g. a pasted screenshot): collected once,
        // up front, and carried through to the real user message below
        // regardless of which text-resolution branch (plain prompt vs.
        // `/skill:`/`/cmd:`/`/agent:`) ends up supplying the final prompt
        // text — an attached image is part of the turn's input either way,
        // not tied to which text path produced the accompanying words.
        let prompt_media = extract_media_from_prompt(&req.prompt);
        let mut plugin_prompt_override: Option<String> = None;
        if !literal_insert && let Some(parsed) = crate::plugin_invoke::parse(&raw_prompt_text) {
            match parsed.and_then(|inv| crate::plugin_invoke::resolve(&inv)) {
                Ok(crate::plugin_invoke::PluginResolution::Prompt(text)) => {
                    plugin_prompt_override = Some(text);
                }
                Ok(crate::plugin_invoke::PluginResolution::List(listing)) => {
                    broadcast_session_update(
                        &state,
                        &raw_id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            create_text_content_block(listing),
                        )),
                    )
                    .await;
                    let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                    return;
                }
                Ok(crate::plugin_invoke::PluginResolution::AgentSwitch {
                    system_prompt,
                    continuation,
                }) => {
                    if let Err(e) =
                        Self::switch_session_system_prompt(&state, &session_id, &system_prompt)
                            .await
                    {
                        tracing::warn!(
                            "Failed to switch system prompt for session {}: {}",
                            session_id.0,
                            e
                        );
                    }
                    match continuation {
                        Some(text) => plugin_prompt_override = Some(text),
                        None => {
                            broadcast_session_update(
                                &state,
                                &raw_id,
                                SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                    create_text_content_block(
                                        "Switched this session's active agent.".to_string(),
                                    ),
                                )),
                            )
                            .await;
                            let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                            return;
                        }
                    }
                }
                Err(usage_or_error) => {
                    broadcast_session_update(
                        &state,
                        &raw_id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            create_text_content_block(usage_or_error),
                        )),
                    )
                    .await;
                    let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                    return;
                }
            }
        }

        // Intercept built-in slash commands before this counts as a real
        // turn: no user message is added and the LLM loop is skipped. Only
        // reached when the text was NOT a `/skill:`/`/cmd:`/`/agent:`
        // invocation above (`plugin_prompt_override` would already carry a
        // resolved prompt otherwise, and re-parsing *that* resolved text as
        // a slash command here would be wrong — a skill/command body that
        // happens to start with `/` is prompt content, not a command). The
        // session already exists (restore/create above) so /recent works on
        // a resumed session.
        if !literal_insert
            && plugin_prompt_override.is_none()
            && let Some(parsed) = crate::slash::parse_slash(&raw_prompt_text)
        {
            let peer_command = raw_prompt_text.split_whitespace().next() == Some("/peer");
            let reply = match parsed {
                Ok(crate::slash::SlashCommand::Insert { .. }) if epoch.is_peer() => {
                    "Priority insertion is reserved for direct users.".to_string()
                }
                Ok(crate::slash::SlashCommand::Prompt { .. }) if epoch.is_peer() => {
                    "Local session prompt command is only available to direct users.".to_string()
                }
                Ok(crate::slash::SlashCommand::Peer(_)) if epoch.is_peer() => {
                    "Peer management slash commands are only available to direct users.".to_string()
                }
                Ok(crate::slash::SlashCommand::Peer(cmd)) => {
                    let prompter = crate::acp_permission::AcpUserPrompter::new(
                        raw_id.clone(),
                        state.connections.approvals().clone(),
                    );
                    crate::peer_slash::render(
                        crate::peer_slash::execute_local(
                            &state,
                            &raw_id,
                            epoch.owner(),
                            cmd,
                            Some(&prompter),
                        )
                        .await,
                        true,
                    )
                }
                Ok(cmd) => {
                    crate::slash::dispatch(
                        &state,
                        &session_id,
                        cmd,
                        &None,
                        crate::slash::SlashOutputFormat::Acp,
                    )
                    .await
                }
                Err(usage) => usage,
            };
            let update = SessionUpdate::AgentMessageChunk(ContentChunk::new(
                create_text_content_block(reply),
            ));
            if peer_command {
                let _ = connection
                    .send_notification(SessionNotification::new(req.session_id.clone(), update));
            } else {
                broadcast_session_update(&state, &raw_id, update).await;
            }
            let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
            return;
        }

        // Intercept `!<command>` shell escapes, mirroring chat mode's own
        // handling (`chat::run_shell_escape`) but adapted for a transport
        // with no terminal to inherit stdio from: the child's stdout/stderr
        // are captured and streamed back as session updates instead. Like
        // the slash-command branch above, this bypasses the LLM/tool loop
        // and the permission system entirely -- a human typing `!rm -rf x`
        // over their own connection is not a model-issued tool call, so no
        // `shell_exec` permission check applies. Only reached when the text
        // was not already resolved by the plugin-invocation branch above,
        // for the same reason slash commands aren't re-parsed there either:
        // a resolved skill/command body starting with `!` is prompt
        // content, not a live shell escape.
        if !literal_insert
            && plugin_prompt_override.is_none()
            && let Some(command) = crate::shell_escape::parse_shell_escape(&raw_prompt_text)
        {
            // A supervisor that forbids the escape must be asked before ANY other handling:
            // this path skips the permission system by design, so it is refused outright.
            if state.config.worker_policy.as_ref().is_some_and(|p| p.disable_shell_escape) {
                broadcast_session_update(
                    &state,
                    &raw_id,
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(create_text_content_block(
                        "The `!` shell escape is disabled by the policy this agent runs under."
                            .to_string(),
                    ))),
                )
                .await;
                let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                return;
            }
            if command.is_empty() {
                broadcast_session_update(
                    &state,
                    &raw_id,
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(create_text_content_block(
                        "Usage: !<command>".to_string(),
                    ))),
                )
                .await;
                let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                return;
            }

            // The session queue has already granted exclusive turn admission.
            let cancel_token = _turn_guard.as_ref().expect("execution has a turn guard").token();
            state.cancellations.lock().await.insert(session_id.0.clone(), cancel_token.clone());

            crate::shell_escape::run_shell_escape_acp(
                &state,
                &session_id,
                &raw_id,
                command,
                &cancel_token,
            )
            .await;

            remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token).await;
            let stop_reason = if cancel_token.is_cancelled() {
                StopReason::Cancelled
            } else {
                StopReason::EndTurn
            };
            let _ = responder.respond(PromptResponse::new(stop_reason));
            return;
        }

        // Shared by the permission prompter built later; also handed to
        // `execute_special_tool` for the model-invocable `ask_user` tool.
        //
        // Note: a restored session may carry unclosed plan items from a
        // previous run; they are deliberately left open with no interactive
        // "continue or clear?" prompt on resume -- `/plan` lists open items
        // on request, and clearing is a manual action (a `plan` tool call
        // with `op: "close"`, or restarting the session).
        let user_prompter: Option<Arc<dyn drift_tools::UserPrompter>> =
            Some(Arc::new(crate::acp_permission::AcpUserPrompter::new(
                raw_id.clone(),
                state.connections.approvals().clone(),
            )));

        // A resolved `/skill:`/`/cmd:`/`/agent:<...> <description>` invocation
        // replaces the effective prompt text with its resolved content; a
        // plain prompt (or a failed/absent invocation, already handled above)
        // uses the raw text as before.
        let mut user_text = plugin_prompt_override.unwrap_or(raw_prompt_text);
        let attachments = attachment_text(&req.prompt);
        if !attachments.is_empty() {
            if !user_text.is_empty() {
                user_text.push_str("\n\n");
            }
            user_text.push_str(&attachments);
        }

        // UserPromptSubmit hooks: run before the prompt becomes part of the
        // conversation. A `deny` decision blocks the turn from ever starting,
        // ending it immediately with the hook's reason as the reply (mirrors
        // a slash-command usage error above -- no LLM call, no history
        // mutation). `additional_context` is folded into the prompt text on
        // success, so hooks can inject context without a tool call.
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let user_text =
            match run_user_prompt_submit_hook(&state.hooks, &session_id, &cwd, &user_text).await {
                Ok(text) => text,
                Err(reason) => {
                    broadcast_session_update(
                        &state,
                        &raw_id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            create_text_content_block(reason),
                        )),
                    )
                    .await;
                    let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                    return;
                }
            };

        // Set up ACP session context so scripts can use acp.send() / acp.receive()
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        state.acp_binding.set_session_context(tx, user_text.clone()).await;

        // Spawn a task that forwards outbox messages as SessionNotifications
        // to every connection currently attached to this session (not just
        // the one that issued this `session/prompt`) -- see
        // `broadcast_session_update`'s doc for why.
        let notify_state = state.clone();
        let notify_raw_id = raw_id.clone();
        let notify_handle = crate::log_writer::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let chunk = ContentChunk::new(create_text_content_block(msg));
                broadcast_session_update(
                    &notify_state,
                    &notify_raw_id,
                    SessionUpdate::AgentMessageChunk(chunk),
                )
                .await;
            }
        });

        // Optional streaming sink: forwards provider deltas to every
        // connection attached to this session as typed session updates (not
        // just the one that issued this `session/prompt` -- see
        // `broadcast_session_update`'s doc). Only created when --stream is on.
        let (stream_sink, stream_handle) = Self::session_stream(&state, &raw_id);

        // Usage update forwarder — always created (not gated on --stream) so
        // per-turn token usage is reported regardless of streaming mode.
        // Broadcasts to every connection attached to this session, not just
        // the one that started this turn -- see `broadcast_session_update`'s
        // doc. Callers hand this a fully-built `SessionNotification` (its
        // `update` and `session_id` are reused for the rebuilt per-connection
        // notifications `broadcast_session_update` sends).
        let (usage_tx, mut usage_rx) =
            tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
        let usage_state = state.clone();
        let usage_raw_id = raw_id.clone();
        let usage_handle = crate::log_writer::spawn(async move {
            while let Some(notification) = usage_rx.recv().await {
                broadcast_session_update(&usage_state, &usage_raw_id, notification.update).await;
            }
        });

        // Only the executing turn owns the cancellation token. Pending
        // requests cannot replace it or interrupt the current execution.
        let cancel_token = _turn_guard.as_ref().expect("execution has a turn guard").token();
        state.cancellations.lock().await.insert(session_id.0.clone(), cancel_token.clone());

        let user_message = if prompt_media.is_empty() {
            Message::User(user_text.clone().into())
        } else {
            Message::User(aisdk::core::messages::UserMessage::with_media(
                user_text.clone(),
                prompt_media.clone(),
            ))
        };
        if let Err(e) = state.session_manager.add_message(&session_id, user_message).await {
            tracing::warn!("Failed to add message for session {}: {}", session_id.0, e);
        }
        // The sender shows its own prompt, so it has everything up to here. The others are not
        // told the prompt; they get it from the history if they have to catch up.
        if let Some(cursor) = state.session_manager.history_end(&session_id).await {
            state.connections.checkpoint(&raw_id, Some(&sender_epoch), cursor).await;
        }

        // Record user trajectory event
        if let Err(e) = state
            .session_manager
            .record_event(
                &session_id,
                TrajectoryEvent::User {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    content: user_text,
                },
            )
            .await
        {
            tracing::warn!("Failed to record user event for session {}: {}", session_id.0, e);
        }

        let effective_permission_mode = state.permissions.effective_mode(&raw_id).await;
        let prompter: Option<Arc<dyn drift_tools::PermissionPrompter>> =
            if effective_permission_mode.wants_interactive_prompter() {
                Some(Self::build_permission_prompter(
                    effective_permission_mode,
                    raw_id.clone(),
                    state.connections.approvals().clone(),
                ))
            } else {
                None
            };

        // Run the turn, racing it against cancellation. A `None` result means
        // the client cancelled before the turn finished; dropping the in-flight
        // future aborts the provider call and releases its locks.
        let turn = async {
            match state.session_manager.session_brief(&session_id).await {
                Ok(session) => {
                    if let Some(workflow) = session.workflow {
                        Self::run_workflow(
                            state.clone(),
                            &session_id.0,
                            &workflow,
                            prompter.clone(),
                        )
                        .await
                    } else {
                        Self::run_tool_calling_loop(
                            state.clone(),
                            &session_id,
                            stream_sink.clone(),
                            Some(usage_tx),
                            prompter.clone(),
                            user_prompter.clone(),
                        )
                        .await
                    }
                }
                Err(e) => Err(AcpServerError::CoreError(e)),
            }
        };

        // Catch panics at the turn boundary. Connection-scoped handlers share
        // the JSON-RPC dispatch loop. Tool `execute` panics are already contained by
        // `execute_tool_calls`' spawn_blocking; this guards everything else in
        // the turn (provider bridge, session machinery, workflow steps).
        let turn = {
            use futures::FutureExt;
            std::panic::AssertUnwindSafe(turn).catch_unwind()
        };
        let result = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => None,
            r = turn => Some(r.unwrap_or_else(|payload| {
                Err(AcpServerError::Internal(format!(
                    "turn panicked: {}",
                    panic_message(payload.as_ref())
                )))
            })),
        };

        // Keep the turn guard through stream drainage, persistence and response.
        remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token).await;

        drop(stream_sink);
        // Drain the streaming forwarder before the final PromptResponse is
        // enqueued, so trailing chunks can't be ordered after end-of-turn.
        if let Some(handle) = stream_handle {
            let _ = handle.await;
        }

        // Clean up session context — drops the sender so notify task exits
        state.acp_binding.clear_session_context().await;
        // Wait for any pending outbox messages to flush
        let _ = notify_handle.await;
        // usage_tx was moved into run_tool_calling_loop (or dropped at the match
        // arm for the workflow/error paths), so the usage channel is already
        // closed here; await lets the forwarder drain and exit.
        let _ = usage_handle.await;

        // Save messages to disk after each turn for session resume
        if let Err(e) = state.session_manager.save_messages(&session_id).await {
            tracing::warn!("Failed to save messages for session {}: {}", session_id.0, e);
        }

        // Everything streamed has been delivered (the forwarders above are drained). Said only
        // after the text the arms below still send.
        let turn_end = async {
            if let Some(cursor) = state.session_manager.history_end(&session_id).await {
                state.connections.checkpoint(&raw_id, None, cursor).await;
            }
        };
        match result {
            None => {
                info!("Prompt turn for session {} cancelled by client", session_id.0);
                turn_end.await;
                let _ = responder.respond(PromptResponse::new(StopReason::Cancelled));
            }
            Some(Ok(final_response)) => {
                if !state.stream {
                    let chunk = ContentChunk::new(create_text_content_block(final_response));
                    broadcast_session_update(
                        &state,
                        &raw_id,
                        SessionUpdate::AgentMessageChunk(chunk),
                    )
                    .await;
                }
                turn_end.await;

                let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
            }
            Some(Err(e)) => {
                error!("Error handling prompt: {}", e);
                // Surface the concrete error as an agent message too, not just
                // in the JSON-RPC error response: clients that render prompt
                // errors generically (or not at all) would otherwise show the
                // user a bare "turn failed" with no cause. The turn still ends
                // with the error response below; the user decides what to do
                // next.
                broadcast_session_update(
                    &state,
                    &raw_id,
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(create_text_content_block(
                        format!("Error: {e}"),
                    ))),
                )
                .await;
                turn_end.await;
                if let Err(rec_err) = state
                    .session_manager
                    .record_event(
                        &session_id,
                        TrajectoryEvent::Error {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            message: e.to_string(),
                        },
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to record error event for session {}: {}",
                        session_id.0,
                        rec_err
                    );
                }
                let _ = responder.respond_with_error(AcpError::new(
                    -32603,
                    format!("Failed to generate response: {}", e),
                ));
            }
        }
    }
}
