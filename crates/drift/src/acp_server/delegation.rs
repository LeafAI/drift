//! Sub-agent sessions, and the turns that follow background work.

use super::*;

impl AcpServer {
    /// Launches a follow-up turn on `session_id` after a background
    /// completion (a `web_crawl`/`delegate` finishing) has already silently
    /// appended its summary to the session's own history -- without this,
    /// the model only ever sees that summary on the *next* turn a human (or
    /// another background completion) happens to trigger, which can be
    /// never if nobody prompts the session again. Reuses
    /// `spawn_scheduled_wakeup`'s exact safety pattern rather than firing a
    /// turn directly inline in the caller:
    ///
    /// - Waits for the session's turn guard (never preempts a turn already
    ///   in flight -- a background completion landing mid-conversation
    ///   should queue behind it, not fight the user for control).
    /// - Once the guard is free, checks whether a fresh `session/prompt`
    ///   is *already waiting* on it (registered its own cancel token) and,
    ///   if so, yields entirely -- the human's own prompt already
    ///   supersedes this follow-up, and the just-appended summary is still
    ///   right there in history for that turn to see.
    /// - Registers its own cancel token after FIFO admission, so an explicit
    ///   session/cancel can abort it like any other turn.
    ///
    /// `delay` staggers the very start of this call (typically zero, but see
    /// `spawn_delegate`'s multi-delegation stagger) -- purely a convenience
    /// so callers don't need their own separate `tokio::time::sleep` before
    /// calling this.
    pub(crate) fn spawn_followup_turn(
        state: ServerState,
        session_id: DriftSessionId,
        delay: Duration,
    ) {
        let manager = state.session_manager.clone();
        crate::log_writer::spawn_for(manager, session_id.clone(), async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }

            let Ok(ticket) = state.connections.prompts.enqueue(&session_id.0, "background") else {
                tracing::warn!("session {} prompt queue full", session_id.0);
                return;
            };
            let turn_lock = state.session_manager.turn_guard(&session_id).await;
            let Some(turn_guard) = ticket.begin(turn_lock).await else {
                return;
            };
            if !crate::followup::claim(&state.session_manager, &session_id) {
                return;
            }

            let cancel_token = turn_guard.token();
            let registered = {
                let mut map = state.cancellations.lock().await;
                match map.get(&session_id.0) {
                    Some(_) => false,
                    None => {
                        map.insert(session_id.0.clone(), cancel_token.clone());
                        true
                    }
                }
            };
            if !registered {
                drop(turn_guard);
                tracing::info!(
                    "background completion follow-up: session {} has a prompt pending; \
                     yielding (the just-appended summary stays in history for that turn)",
                    session_id.0,
                );
                return;
            }

            // The report was appended BEFORE this task could take the turn guard, so a turn that
            // was already running may have finished in between and appended its own assistant
            // reply after it - a reply written without seeing the report. The history then ends in
            // an assistant message, which Anthropic rejects ("does not support assistant message
            // prefill"). The report still needs an answer, so rather than skip the turn, end the
            // history with a user message that points the model at it. Decided here, under the
            // guard, so nothing can land between this check and the model call.
            if let Err(e) =
                Self::ensure_history_ends_with_user(&state, &session_id, BACKGROUND_REPORT_REMINDER)
                    .await
            {
                tracing::warn!(
                    "background completion follow-up: could not prepare session {}: {}",
                    session_id.0,
                    e
                );
                remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token)
                    .await;
                drop(turn_guard);
                return;
            }

            let permission_mode = state.permissions.effective_mode(&session_id.0).await;
            let (prompter, user_prompter) =
                Self::background_turn_prompters(&state, &session_id.0, permission_mode);

            let turn = Self::run_tool_calling_loop(
                state.clone(),
                &session_id,
                None,
                None,
                prompter,
                user_prompter,
            );
            let result = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => None,
                r = turn => Some(r),
            };
            remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token).await;
            drop(turn_guard);

            let Some(result) = result else {
                tracing::info!(
                    "background completion follow-up: turn for session {} preempted by an \
                     incoming prompt",
                    session_id.0,
                );
                if let Err(e) = state.session_manager.save_messages(&session_id).await {
                    tracing::warn!(
                        "background completion follow-up: failed to save messages for session \
                         {}: {}",
                        session_id.0,
                        e
                    );
                }
                return;
            };

            let connections = state.connections.fanout(&session_id.0).await;
            let acp_session_id = SessionId::new(session_id.0.clone());
            match result {
                Ok(text) => {
                    let chunk = ContentChunk::new(create_text_content_block(text));
                    for connection in &connections {
                        let notification = SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(chunk.clone()),
                        );
                        let _ = connection.send_notification(notification);
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "background completion follow-up: turn for session {} failed: {}",
                        session_id.0,
                        e
                    );
                    for connection in &connections {
                        let notification = SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                create_text_content_block(format!(
                                    "(follow-up turn after background completion failed: {e})"
                                )),
                            )),
                        );
                        let _ = connection.send_notification(notification);
                    }
                }
            }
        });
    }

    /// Runs a `delegate` tool call's persisted sub-session in the
    /// background: drives `run_tool_calling_loop` (the same machinery a
    /// top-level `session/prompt` turn uses) against `sub_id` to
    /// completion, then checks `mailbox_rx` for any user input forwarded
    /// while it was running (via `/delegate <id> [n] send <msg>`) -- a
    /// message there means "keep going", so it's appended to the
    /// sub-session and the loop runs again; an empty mailbox means the
    /// delegation is truly done. Each round's final text is pushed onto the
    /// delegation's own `queue` and forwarded immediately as a live
    /// notification to every client watching the parent session.
    /// Derives a small, increasing delay from a delegation id's own ordinal
    /// (`"1"` -> 0ms, `"2"` -> 300ms, `"3"` -> 600ms, ..., capped at 2s) so
    /// several delegations started in quick succession don't all send their
    /// first request to the same provider within milliseconds of each
    /// other. The id is 1-based and monotonic per parent session (see
    /// [`drift_core::SessionManager::allocate_delegation_id`]), so this
    /// naturally spaces out a burst without needing any shared counter or
    /// lock of its own -- purely a function of the id already assigned.
    /// Parses defensively: an id that isn't a bare number (e.g. in a future
    /// format change) falls back to no delay rather than panicking.
    pub(super) fn delegation_stagger_delay(deleg_id: &str) -> Duration {
        let ordinal = deleg_id.parse::<u64>().unwrap_or(1);
        let steps = ordinal.saturating_sub(1);
        Duration::from_millis((steps.saturating_mul(300)).min(2000))
    }

    pub(super) fn spawn_delegate(
        state: ServerState,
        parent_session_id: DriftSessionId,
        sub_id: DriftSessionId,
        deleg_id: String,
        cancel_token: tokio_util::sync::CancellationToken,
        mut mailbox_rx: tokio::sync::mpsc::UnboundedReceiver<Message>,
        queue: drift_core::delegation::DelegationQueue,
    ) {
        let manager = state.session_manager.clone();
        crate::log_writer::spawn_for(manager, sub_id.clone(), async move {
            // Stagger each delegation's very first generation by its own
            // ordinal: several delegations started back-to-back (e.g. two
            // `delegate` tool calls in the same turn, or the model firing
            // one right after another) otherwise send their first HTTP
            // requests to the same OAuth-backed provider within
            // milliseconds of each other -- observed in practice to
            // trigger an immediate HTTP 429 even though the account isn't
            // meaningfully saturated overall (see `deleg_id`'s own
            // diagnostic logs in `anthropic_native.rs`). Only the first
            // round is staggered; later rounds are already naturally
            // paced by the previous round's own duration plus the mailbox
            // check, so no further delay is added there.
            tokio::time::sleep(Self::delegation_stagger_delay(&deleg_id)).await;

            // A delegation has no live ACP connection to interactively
            // prompt on -- it runs fully in the background -- so its
            // permission mode (set as an override on `sub_id` by the
            // `delegate` special-tool handler; `ask` already downgraded to
            // `auto_approve` there, since there is no client to prompt)
            // needs a prompter that can't actually notify anyone.
            // `AutoApprovingNullPrompter` allows every gap immediately
            // (matching `auto_approve`'s allow-by-default guarantee);
            // `NullPermissionPrompter` denies every gap (preserving
            // `plan`'s deny-mutations guarantee, and `enforce`'s implicit
            // deny for anything the static permission set doesn't already
            // cover). `bypass` needs no prompter at all -- it skips
            // permission classification entirely before ever reaching one.
            let delegation_mode = state.permissions.effective_mode(&sub_id.0).await;
            let delegation_prompter: Option<Arc<dyn drift_tools::PermissionPrompter>> =
                if delegation_mode.skips_permission_checks() {
                    None
                } else if delegation_mode.auto_approves() {
                    Some(Arc::new(drift_tools::AutoApprovingNullPrompter))
                } else if delegation_mode.wants_interactive_prompter() {
                    Some(Arc::new(drift_tools::NullPermissionPrompter))
                } else {
                    None
                };

            let (final_status, final_summary) = loop {
                let turn_result = tokio::select! {
                    result = Self::run_tool_calling_loop(
                        state.clone(),
                        &sub_id,
                        None,
                        None,
                        delegation_prompter.clone(),
                        None,
                    ) => result,
                    _ = cancel_token.cancelled() => {
                        break (
                            drift_core::BackgroundTaskStatus::Cancelled,
                            format!("delegate [{deleg_id}] cancelled."),
                        );
                    }
                };

                let rendered = match &turn_result {
                    Ok(text) => format!("delegate [{deleg_id}]: {text}"),
                    Err(e) => format!("delegate [{deleg_id}] failed: {e}"),
                };
                drift_core::delegation::push_to_delegation_queue(&queue, rendered.clone()).await;
                // Lightweight, immediate per-round notification for every
                // client watching the parent session -- unconditional now
                // that there is no more "focus"/attach state to dedupe
                // against (every `/delegate <id> ...` interaction is a
                // single, self-contained invocation; see `DelegateCommand::
                // Show`'s doc).
                for connection in state.connections.fanout(&parent_session_id.0).await {
                    let notification = SessionNotification::new(
                        SessionId::new(parent_session_id.0.clone()),
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            create_text_content_block(rendered.clone()),
                        )),
                    );
                    let _ = connection.send_notification(notification);
                }

                if let Err(e) = turn_result {
                    break (
                        drift_core::BackgroundTaskStatus::Failed,
                        format!("delegate [{deleg_id}] failed: {e}"),
                    );
                }

                match mailbox_rx.try_recv() {
                    Ok(followup) => {
                        if let Err(e) = state.session_manager.add_message(&sub_id, followup).await {
                            tracing::warn!(
                                "delegate [{deleg_id}]: failed to append forwarded message: {}",
                                e
                            );
                            break (
                                drift_core::BackgroundTaskStatus::Failed,
                                format!(
                                    "delegate [{deleg_id}] failed to receive forwarded message: {e}"
                                ),
                            );
                        }
                        continue;
                    }
                    Err(_) => {
                        // `rendered` (this round's actual final text, already
                        // pushed onto `queue` above) is the real completion
                        // summary -- NOT a generic placeholder. `result_summary`
                        // is the durable record of what a delegation actually
                        // produced (see `complete_delegation` below); a
                        // placeholder like "delegate [1] finished." here
                        // would leave `result_summary` useless for anything
                        // wanting to know the delegation's real answer (e.g.
                        // the `delegation_check` tool's own `summary` field).
                        break (drift_core::BackgroundTaskStatus::Completed, rendered);
                    }
                }
            };

            state
                .session_manager
                .complete_delegation(
                    &parent_session_id,
                    &deleg_id,
                    final_status,
                    Some(final_summary.clone()),
                )
                .await;

            // Feed the delegation's own conclusion back into the *parent*
            // session's own history, mirroring `spawn_web_crawl`'s "Option
            // A: silently append, no LLM re-trigger" -- without this, the
            // parent's next turn (or, if nobody prompts it again, forever)
            // has no way to learn a delegation it started ever finished
            // except by a human explicitly running `/delegate <id>` or the
            // model explicitly calling `delegation_check`. Skipped for a
            // `Cancelled` delegation: `cancel_delegation` is always a
            // deliberate foreground action (either `/delegate <id> [n]
            // cancel` or a `delegation_check` cancellation), so the
            // canceller already knows the outcome without a redundant
            // history entry.
            if final_status != drift_core::BackgroundTaskStatus::Cancelled {
                if let Err(e) = state
                    .session_manager
                    .add_background_report(
                        &parent_session_id,
                        Message::User(final_summary.clone().into()),
                    )
                    .await
                {
                    tracing::warn!(
                        "delegate [{deleg_id}]: failed to append completion summary to parent \
                         session {}: {}",
                        parent_session_id.0,
                        e
                    );
                } else {
                    // Launch a follow-up turn so the parent session's model
                    // actually sees and acts on the delegation's report,
                    // rather than only recording it for whenever a human
                    // happens to prompt the parent session next (see
                    // `spawn_followup_turn`'s doc for the safety pattern:
                    // it waits for the turn guard and yields entirely if a
                    // real prompt is already queued behind it).
                    Self::spawn_followup_turn(
                        state.clone(),
                        parent_session_id.clone(),
                        Duration::ZERO,
                    );
                }

                // Lightweight, immediate notification for every client
                // watching the parent session -- mirrors `spawn_web_crawl`'s
                // own unconditional notify. This duplicates the last
                // per-round notification's text when the turn's own final
                // round already reported the same conclusion, which is an
                // acceptable, harmless overlap (a human watching sees the
                // outcome stated twice rather than not at all).
                for connection in state.connections.fanout(&parent_session_id.0).await {
                    let notification = SessionNotification::new(
                        SessionId::new(parent_session_id.0.clone()),
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            create_text_content_block(final_summary.clone()),
                        )),
                    );
                    let _ = connection.send_notification(notification);
                }
            }
        });
    }
}
