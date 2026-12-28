//! Summarizing a conversation that outgrows the context.

use super::*;

impl AcpServer {
    pub(super) async fn generate_with_compaction_progress(
        state: &ServerState,
        session_id: &DriftSessionId,
        progress: tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) -> AcpServerResult<drift_provider::GenerateResponse> {
        let streaming = ServerState { stream: true, ..state.clone() };
        Self::generate_with_compaction(&streaming, session_id, &Some(progress), usage_sink).await
    }

    pub(crate) async fn generate_with_compaction(
        state: &ServerState,
        session_id: &DriftSessionId,
        stream_sink: &Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) -> AcpServerResult<drift_provider::GenerateResponse> {
        Self::maybe_proactively_compact(state, session_id, usage_sink).await;

        let ctx = Self::make_session_context(state, session_id).await;
        let tool_list = Self::offered_tools(state, session_id, ctx).await;
        let mut messages = state.session_manager.messages_for_generation(session_id).await?;

        let mut last_err = match Self::call_provider_logged(
            state,
            session_id,
            messages.clone(),
            tool_list.clone(),
            stream_sink,
        )
        .await
        {
            Ok(resp) => return Ok(resp),
            Err(e) => e,
        };

        if !state.compaction.enabled || !drift_provider::is_context_overflow(&last_err) {
            return Err(last_err.into());
        }

        let mut round: u32 = 0;
        while round < state.compaction.max_rounds {
            round += 1;
            let keep = std::cmp::max(2, state.compaction.keep_recent_messages >> (round - 1));
            match Self::compact_once(state, session_id, keep, usage_sink).await {
                Ok(0) => break,  // nothing left to compact
                Ok(_) => {}      // summarized; retry below
                Err(_) => break, // summarization failed -> surface original error
            }
            messages = state.session_manager.get_messages(session_id).await?;

            match Self::call_provider_logged(
                state,
                session_id,
                messages.clone(),
                tool_list.clone(),
                stream_sink,
            )
            .await
            {
                Ok(resp) => return Ok(resp),
                Err(e) if drift_provider::is_context_overflow(&e) => {
                    last_err = e;
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }

        Err(last_err.into())
    }

    /// Proactive (pre-emptive) compaction check, run before a turn's first
    /// provider call. Compares the prior turn's reported context occupancy
    /// (`Session::last_context_tokens`, one-turn-stale but free — no new
    /// tokenizer estimate of the pending request) against `context_window`:
    ///
    /// - At or above `auto_compact_threshold`: compacts now (best-effort; a
    ///   failure here is logged and swallowed, since the existing *reactive*
    ///   post-error path remains the safety net if the turn then overflows).
    /// - At or above `auto_compact_warn_threshold` but below the compact
    ///   threshold: emits an advisory notice only, no history mutation.
    /// - Below both, or `auto_compact` disabled, or `context_window` unknown
    ///   (`0`): no-op.
    pub(super) async fn maybe_proactively_compact(
        state: &ServerState,
        session_id: &DriftSessionId,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) {
        let window = state.compaction.effective_context_window(state.context_window);
        if !state.compaction.auto_compact || window == 0 {
            return;
        }
        let last_context_tokens = match state.session_manager.session_brief(session_id).await {
            Ok(s) => s.last_context_tokens,
            Err(_) => return,
        };
        let ratio = last_context_tokens as f32 / window as f32;

        if ratio >= state.compaction.auto_compact_threshold {
            let keep = std::cmp::max(2, state.compaction.keep_recent_messages);
            if let Err(e) = Self::compact_once(state, session_id, keep, usage_sink).await {
                tracing::warn!(
                    "Proactive compaction failed for session {} (ratio {:.2}): {}",
                    session_id.0,
                    ratio,
                    e
                );
            }
        } else if ratio >= state.compaction.auto_compact_warn_threshold {
            Self::emit_context_warning_notice(session_id, ratio, usage_sink).await;
        }
    }

    /// Emits an advisory (non-mutating) `session/update` notice that context
    /// occupancy has entered the warn band, ahead of proactive compaction
    /// actually running. Best-effort: a closed channel is ignored.
    pub(super) async fn emit_context_warning_notice(
        session_id: &DriftSessionId,
        ratio: f32,
        sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) {
        let sink = match sink {
            Some(s) => s,
            None => return,
        };
        let update = SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            create_text_content_block(format!(
                "[context usage at {:.0}% — approaching auto-compact threshold]",
                ratio * 100.0
            )),
        ));
        let notification = SessionNotification::new(SessionId::new(session_id.0.clone()), update);
        let _ = sink.send(notification);
    }

    /// Summarizes older messages once, keeping the most recent `keep` verbatim.
    /// Replaces the summarized originals with a single detectable summary,
    /// persists the new history, and emits the client compaction notice.
    /// Returns the number of messages summarized (0 when there was nothing to
    /// compact). Used by both reactive overflow recovery and the LLM-invoked
    /// `compact` tool. Surfaces an error only when summarization or persistence
    /// fails.
    ///
    /// Callers must already hold `session_id`'s turn guard (see
    /// [`SessionManager::turn_guard`]) for their entire call -- every
    /// production call site (the `compact` tool, proactive compaction, and
    /// reactive overflow recovery) runs from inside `run_tool_calling_loop`
    /// or `execute_agent_turn`, both of which hold it for the whole turn in
    /// `handle_prompt_request`/`run_workflow`. `compact_once` does *not*
    /// acquire it itself: `tokio::sync::Mutex` is not reentrant, and every
    /// caller above is already nested inside the same turn's guard, so a
    /// second acquire here would deadlock. This still serializes compactions
    /// against each other (no two turns run concurrently for one session,
    /// so at most one is ever inside `compact_once` at a time) -- the
    /// remaining gap is `web_crawl`'s background completion message, which
    /// runs outside any turn and is instead handled by
    /// [`apply_compaction`](drift_core::SessionManager::apply_compaction)'s
    /// reconciliation below rather than by locking.
    pub(crate) async fn compact_once(
        state: &ServerState,
        session_id: &DriftSessionId,
        keep: usize,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) -> AcpServerResult<usize> {
        let messages = state.session_manager.get_messages(session_id).await?;
        let snapshot_len = messages.len();
        let raw_flags = state.session_manager.get_compactable_flags(session_id).await?;
        // Normalize flags to lockstep length (legacy sessions may lack them).
        let flags: Vec<bool> =
            (0..messages.len()).map(|i| raw_flags.get(i).copied().unwrap_or(true)).collect();
        let plan = drift_core::compaction::plan_compaction(&messages, keep, &flags);
        if plan.summarize.is_empty() {
            return Ok(0);
        }

        let summarized_count = plan.summarize.len();

        // `PreCompact` hooks: informational (no veto in v1, mirroring
        // SessionStart -- compaction is drift's own resource management, not
        // an action a hook can meaningfully block without risking a stuck
        // context-overflow recovery loop). Fired before the summarization
        // call so a hook can e.g. snapshot the full pre-compaction history.
        {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let input = lifecycle_hook_input(
                session_id,
                &cwd,
                HookEvent::PreCompact,
                serde_json::json!({
                    "message_count": messages.len(),
                    "summarize_count": summarized_count,
                    "keep_recent": keep,
                }),
            );
            let outcome = drift_tools::hooks_engine::run_hooks_in(
                &state.hooks,
                HookEvent::PreCompact,
                "",
                &input,
                state.resolved_path.as_deref(),
                state.session_manager.session_env(session_id),
            )
            .await;
            if !matches!(outcome.decision, HookDecision::None) {
                tracing::debug!(
                    "PreCompact hook returned {:?} for session {}; PreCompact decisions \
                     are informational only in v1",
                    outcome.decision,
                    session_id.0
                );
            }
        }

        let summary_prompt =
            Self::build_summary_prompt(&plan.summarize, state.compaction.summary_style);
        let summary_text = {
            let provider = Self::effective_provider(state, session_id).await;
            let mut provider = drift_provider::acquire_generator(&provider).await;
            provider
                .generate_text(summary_prompt)
                .await
                .map_err(|e| AcpServerError::InvalidRequest(format!("summarization failed: {e}")))?
                .text
        };

        // Reconstruct history = head ++ [summary] ++ keep_from_middle ++ tail,
        // computing matching compactable flags: head/tail keep their original
        // flags, the summary is compactable, and the protected middle messages
        // stay uncompactable.
        let head_len = plan.head.len();
        let tail_len = plan.tail.len();
        let keep_mid_len = plan.keep_from_middle.len();
        let summary_msgs = Self::make_summary_messages(&summary_text);
        let summary_len = summary_msgs.len();

        let mut new_messages = plan.head;
        new_messages.extend(summary_msgs);
        new_messages.extend(plan.keep_from_middle);
        new_messages.extend(plan.tail);

        let mut new_flags = Vec::with_capacity(new_messages.len());
        new_flags.extend_from_slice(&flags[..head_len]);
        new_flags.extend(std::iter::repeat_n(true, summary_len));
        new_flags.extend(std::iter::repeat_n(false, keep_mid_len));
        new_flags.extend_from_slice(&flags[flags.len() - tail_len..]);

        // Reconciles against the session's *current* history instead of
        // blindly overwriting it with a plan computed from `messages` (a
        // snapshot taken before the slow `generate_text` call above): any
        // message appended concurrently since that snapshot -- e.g. a
        // `web_crawl` background task's completion message, which is not
        // itself covered by the turn lock held above since it runs outside
        // any turn -- is preserved rather than silently discarded. Returns
        // `false` (rare, since the turn lock above already serializes
        // same-session compactions) if a concurrent compaction already
        // shrank history below what this plan was computed against; in that
        // case this compaction's work is redundant and its result is
        // dropped rather than re-summarizing on top of an already-summarized
        // history.
        let applied = state
            .session_manager
            .apply_compaction(session_id, snapshot_len, new_messages, new_flags)
            .await?;
        if !applied {
            return Ok(0);
        }
        if let Err(e) = state
            .session_manager
            .record_event(
                session_id,
                TrajectoryEvent::Compaction {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    summarized_count,
                },
            )
            .await
        {
            tracing::warn!("Failed to record compaction event for session {}: {}", session_id.0, e);
        }
        // What the model was told of tools that came later may be gone with the summarized messages.
        // The conversation is new to the provider's cache now, so the tool list can be made anew.
        state.session_manager.set_tool_catalog(session_id, None);
        Self::emit_compaction_notice(session_id, summarized_count, usage_sink).await;

        // `PostCompact` hooks: fired after the compacted history has been
        // applied and persisted, so a hook observes the final state (e.g.
        // for metrics or an external audit log). Best-effort like every
        // post-hoc event: there is nothing left to block.
        {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let new_count =
                state.session_manager.message_count(session_id).await.unwrap_or_default();
            let input = lifecycle_hook_input(
                session_id,
                &cwd,
                HookEvent::PostCompact,
                serde_json::json!({
                    "summarized_count": summarized_count,
                    "message_count": new_count,
                }),
            );
            drift_tools::hooks_engine::run_hooks_in(
                &state.hooks,
                HookEvent::PostCompact,
                "",
                &input,
                state.resolved_path.as_deref(),
                state.session_manager.session_env(session_id),
            )
            .await;
        }
        Ok(summarized_count)
    }

    /// Builds the prompt for the summarization call from the messages being
    /// dropped. `summary_style` selects between a free-form prose instruction
    /// and a fixed-outline structured instruction (see
    /// [`crate::config::SummaryStyle`]); both still produce a single prose
    /// string that is inserted verbatim via [`Self::make_summary_messages`].
    pub(super) fn build_summary_prompt(
        to_summarize: &[Message],
        summary_style: crate::config::SummaryStyle,
    ) -> aisdk::core::messages::Messages {
        use aisdk::core::messages::{SystemMessage, UserMessage};
        let mut transcript = String::new();
        for m in to_summarize {
            transcript.push_str(&Self::render_message_for_summary(m));
            transcript.push('\n');
        }
        let instruction = match summary_style {
            crate::config::SummaryStyle::Prose => {
                "You are compacting a conversation to save context. \
                Summarize the following earlier messages into a concise summary that \
                preserves key facts, decisions, tool results, and open tasks. Write \
                in plain prose. Do not omit information needed to continue the task."
            }
            crate::config::SummaryStyle::Structured => {
                "You are compacting a conversation to save context. Summarize the \
                following earlier messages so the conversation can be continued without \
                losing any information needed to keep working. Write the summary as \
                these sections, in order:\n\n\
                1. Primary Request and Intent\n\
                2. Key Technical Concepts\n\
                3. Files and Code Sections (with relevant snippets)\n\
                4. Errors and Fixes\n\
                5. Problem Solving (approach and reasoning so far)\n\
                6. All user messages verbatim\n\
                7. Pending Tasks\n\
                8. Current Work and Next Step\n\n\
                Omit a section entirely if nothing in the conversation is relevant to it."
            }
        };
        vec![
            Message::System(SystemMessage::new(instruction)),
            Message::User(UserMessage::new(format!(
                "Earlier conversation to summarize:\n\n{transcript}"
            ))),
        ]
    }

    /// Renders one message as a single transcript line for summarization input.
    pub(super) fn render_message_for_summary(m: &Message) -> String {
        use aisdk::core::language_model::LanguageModelResponseContentType as Content;
        match m {
            Message::System(s) => format!("[system] {}", s.content),
            Message::Developer(d) => format!("[developer] {d}"),
            Message::User(u) => format!("[user] {}", u.content),
            Message::Assistant(a) => {
                let body = match &a.content {
                    Content::Text(t) => t.clone(),
                    Content::Reasoning { content, .. } => format!("(reasoning) {content}"),
                    Content::ToolCall(tc) => format!("(tool call: {})", tc.tool.name),
                    Content::ReasonedResponse { text, tool_calls, .. } => {
                        let names: Vec<&str> =
                            tool_calls.iter().map(|c| c.tool.name.as_str()).collect();
                        if names.is_empty() {
                            text.clone()
                        } else {
                            format!("{text} (tool calls: {})", names.join(", "))
                        }
                    }
                    Content::NotSupported(s) => format!("(unsupported: {s})"),
                };
                format!("[assistant] {body}")
            }
            Message::Tool(t) => {
                let rendered = match &t.output {
                    Ok(v) => v.to_string(),
                    Err(e) => format!("error: {e}"),
                };
                format!("[tool result {}] {}", t.tool.name, rendered)
            }
        }
    }

    /// Builds the synthetic User+Assistant pair that carries the summary. The
    /// User message bears `COMPACTION_MARKER` so it is detectable and is folded
    /// (not duplicated) on subsequent compactions.
    pub(super) fn make_summary_messages(summary: &str) -> Vec<Message> {
        use aisdk::core::messages::{AssistantMessage, UserMessage};
        use drift_core::compaction::COMPACTION_MARKER;
        vec![
            Message::User(UserMessage::new(format!("{COMPACTION_MARKER} {summary}"))),
            Message::Assistant(AssistantMessage::from("Understood.".to_string())),
        ]
    }

    pub(super) async fn emit_compaction_notice(
        session_id: &DriftSessionId,
        summarized_count: usize,
        sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) {
        let sink = match sink {
            Some(s) => s,
            None => return,
        };
        let update =
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(create_text_content_block(
                format!("[context compacted: summarized {summarized_count} earlier messages]"),
            )));
        let notification = SessionNotification::new(SessionId::new(session_id.0.clone()), update);
        let _ = sink.send(notification);
    }
}
