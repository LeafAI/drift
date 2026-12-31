//! The loop of one turn: ask the model, run its tools, repeat.

use super::*;

/// What the user is told when a turn stops at its model-call budget. Every call resends the whole
/// conversation, so a long tool loop is the fastest way through a subscription's quota.
pub(super) fn generation_budget_message(limit: u32) -> String {
    format!(
        "Paused after {limit} model calls in this turn to protect your quota. Send any message \
         (for example \"continue\") to carry on, or raise `max_generations_per_turn` for this \
         provider in config.yaml (0 removes the limit)."
    )
}

/// One-shot prompt sent when a no-tool-call turn ends with open plan items
/// and the user has explicitly configured `/nudge plan-not-empty-once`.
/// Disabled by default -- never sent unless that nudge is set. Phrased to
/// let a model that's genuinely waiting on the user say so explicitly,
/// rather than assuming it simply lost track of the plan.
/// Appended, when needed, before a background-completion follow-up turn so the history ends with a
/// user message (see `AcpServer::ensure_history_ends_with_user`).
pub(crate) const BACKGROUND_REPORT_REMINDER: &str = "(A background task finished while you were \
     answering; its report is in the conversation above. Please act on it.)";

pub(crate) const DEFAULT_PLAN_CONTINUATION_PROMPT: &str = "You have open plan items remaining. If you're intentionally waiting for \
     user input or a decision, say so explicitly; otherwise continue working \
     through the plan.";

/// Backoff before a `{429}`-nudge retry: 1s, 2s, then 4s for every retry
/// after that (base 2, capped at 4s). `consecutive` is the number of
/// consecutive HTTP 429 rejections observed so far, starting at 1.
pub(crate) fn rate_limit_backoff(consecutive: u32) -> Duration {
    let secs = 2u64.saturating_pow(consecutive.saturating_sub(1)).min(4);
    Duration::from_secs(secs)
}

/// Backoff before an automatic transient-failure retry: 250ms, 500ms, then
/// 1s (base 2, capped at 1s). `consecutive` is the number of consecutive
/// transient failures so far, starting at 1.
///
/// Much shorter than [`rate_limit_backoff`] on purpose: a 429 means "you
/// are sending too fast", so waiting is the remedy, whereas a transient
/// 5xx/mid-stream-400 is a one-off hiccup where the only cost of waiting
/// is user-visible latency.
pub(crate) fn transient_backoff(consecutive: u32) -> Duration {
    let millis = 250u64.saturating_mul(2u64.saturating_pow(consecutive.saturating_sub(1)));
    Duration::from_millis(millis.min(1000))
}

/// Renders a tool result value as display text for a tool-call content block.
/// Asks the model to go on after its text was cut off at the output token limit.
pub(super) const TRUNCATED_TEXT_NOTICE: &str = "[drift] Your last response was cut off at the output token \
    limit. Continue from where it stopped: do not repeat what you already wrote, think briefly, \
    and if work remains, do it now in small steps.";

/// Tells the model its last response was discarded at the output token limit.
pub(super) fn output_limit_notice(detail: &str) -> String {
    format!(
        "[drift] Your last response reached the output token limit and was discarded: {detail}. \
         None of its tool calls ran. Do not repeat it at the same length. Think briefly, and \
         build large files in parts: write the first part with `file_write`, then add the rest \
         with several `file_append` calls, each in a separate response."
    )
}

/// Adds `notice` to a tool result's content so it reaches the model with
/// that result: as a `drift_notice` field on an object, or by wrapping any
/// other JSON value as `{ "result": <value>, "drift_notice": notice }`.
pub(super) fn attach_notice(content: &mut serde_json::Value, notice: &str) {
    match content.as_object_mut() {
        Some(obj) => {
            obj.insert("drift_notice".into(), serde_json::Value::String(notice.into()));
        }
        None => {
            let inner = std::mem::take(content);
            *content = serde_json::json!({ "result": inner, "drift_notice": notice });
        }
    }
}

pub(super) fn tool_result_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl AcpServer {
    /// Runs the tool calling loop until completion.
    pub(crate) async fn run_tool_calling_loop(
        state: ServerState,
        session_id: &DriftSessionId,
        stream_sink: Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
        usage_sink: Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
        prompter: Option<Arc<dyn drift_tools::PermissionPrompter>>,
        user_prompter: Option<Arc<dyn drift_tools::UserPrompter>>,
    ) -> AcpServerResult<String> {
        // No iteration cap: as an ACP server, drift drives the tool loop until
        // the model stops requesting work. When a turn makes no tool calls,
        // the turn normally ends — unless the session opted into a `/nudge`,
        // in which case drift sends the configured prompt and re-queries for
        // as long as the nudge condition holds (e.g. the plan has open items).
        // Consecutive generation timeouts. Reset on any completed generation.
        // Caps the retry-on-timeout loop so a persistently slow/stuck provider
        // can't spin forever when the plan still has open items.
        let mut diagnostics = crate::loop_diagnostics::LoopDiagnostics::new(&session_id.0);
        // Watches for the model going round in circles (identical calls,
        // edits to one file that keep failing); its notice rides on the last
        // tool result of the batch that crossed the line.
        let mut stall = crate::stall_detector::StallDetector::new();
        let mut shell_hints = crate::shell_hint::ShellHints::default();
        let mut consecutive_timeouts: u32 = 0;
        const MAX_CONSECUTIVE_TIMEOUTS: u32 = 3;
        // Consecutive HTTP 429 rejections, reset by any completed generation.
        // Drives the exponential backoff of the opt-in `{429}` nudge.
        let mut consecutive_rate_limits: u32 = 0;
        // Consecutive transient provider failures (5xx/408/409, and the
        // bodyless mid-stream 400 some providers emit), reset by any
        // completed generation. Unlike 429 these are retried automatically
        // with no configuration: the request is unchanged and a retry
        // normally just works. Bounded so a persistently failing provider
        // still surfaces its error rather than spinning forever.
        let mut consecutive_transients: u32 = 0;
        const MAX_TRANSIENT_RETRIES: u32 = 3;
        // Consecutive responses that hit the output token limit with nothing
        // usable, reset by any completed generation.
        let mut consecutive_output_limits: u32 = 0;
        const MAX_OUTPUT_LIMIT_RETRIES: u32 = 2;
        // Opt-in (`/nudge plan-not-empty-once`) one-shot plan continuation:
        // disabled unless the user explicitly configures it. When enabled,
        // fires at most once per turn so a model genuinely waiting on the
        // user (e.g. a confirmation) is asked to say so explicitly instead of
        // being silently re-queried forever. Reset by any turn that actually
        // makes tool calls.
        let mut default_plan_continuation_used = false;
        Self::report_lost_emitters(&state, session_id).await;
        // Spill policy for oversized tool results: computed once per turn, the
        // session's outputs dir is stable for the turn's lifetime.
        let spill = ToolResultSpill::for_session(&state, session_id).await;
        let generation_budget = Self::effective_max_generations_per_turn(&state, session_id).await;
        loop {
            if let Some(limit) = generation_budget
                && diagnostics.counts.generation_iterations >= u64::from(limit)
            {
                tracing::warn!(
                    session = %session_id.0,
                    limit,
                    "turn paused: per-turn model-call budget reached"
                );
                return Ok(generation_budget_message(limit));
            }
            diagnostics.counts.generation_iterations += 1;
            // Opt-in per-request window (`/nudge plan-not-empty:<sec>`): while
            // the plan has open items, a generation with no text/reasoning progress within
            // the window is cancelled. Progress resets the timer; three consecutive silent
            // attempts stop the loop. This inactivity window takes precedence over the
            // ordinary total-generation timeout.
            let nudge_window = match state
                .session_manager
                .get_nudge(session_id, drift_core::NudgeCondition::PlanNotEmpty)
                .await
            {
                Some(drift_core::NudgeConfig { timeout_secs: Some(secs), prompt, .. })
                    if state.session_manager.has_open_plan_items(session_id).await =>
                {
                    Some((Duration::from_secs(secs), prompt))
                }
                _ => None,
            };
            // A `session/cancel` is handled by the outer select in
            // `handle_prompt_request` and aborts the whole turn — that's a user
            // cancel. Here we handle the *other* kind of interruption: a single
            // generation exceeding `turn_timeout`. A timeout is recoverable —
            // if the plan still has open items we re-query to keep working;
            // only a user cancel stops a turn with work remaining.
            let result = if let Some((window, prompt)) = nudge_window {
                match crate::generation_watch::until_idle(
                    window,
                    stream_sink.as_ref(),
                    |progress| {
                        Self::generate_with_compaction_progress(
                            &state,
                            session_id,
                            progress,
                            &usage_sink,
                        )
                    },
                )
                .await
                {
                    Some(result) => {
                        consecutive_timeouts = 0;
                        result
                    }
                    None => {
                        diagnostics.counts.inactivity_timeouts += 1;
                        consecutive_timeouts += 1;
                        if consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS {
                            return Ok(format!(
                                "(Response generation stopped after {MAX_CONSECUTIVE_TIMEOUTS} consecutive inactivity timeouts; plan items remain open.)"
                            ));
                        }
                        tokio::time::sleep(transient_backoff(consecutive_timeouts)).await;
                        tracing::warn!(
                            "LLM generation for session {} produced no response within {:?}; \
                             cancelling it after inactivity and re-prompting with the plan-not-empty nudge",
                            session_id.0,
                            window
                        );
                        state
                            .session_manager
                            .add_message(session_id, Message::User(prompt.into()))
                            .await?;
                        diagnostics.counts.nudge_continuations += 1;
                        continue; // re-query the LLM with the nudge prompt
                    }
                }
            } else {
                match state.turn_timeout {
                    Some(dur) => {
                        match tokio::time::timeout(
                            dur,
                            Self::generate_with_compaction(
                                &state,
                                session_id,
                                &stream_sink,
                                &usage_sink,
                            ),
                        )
                        .await
                        {
                            Ok(result) => {
                                consecutive_timeouts = 0;
                                result
                            }
                            Err(_) => {
                                diagnostics.counts.inactivity_timeouts += 1;
                                consecutive_timeouts += 1;
                                let has_open =
                                    state.session_manager.has_open_plan_items(session_id).await;
                                tracing::warn!(
                                    "LLM generation for session {} timed out after {:?} \
                                 ({}/{} consecutive); open_plan_items={}",
                                    session_id.0,
                                    dur,
                                    consecutive_timeouts,
                                    MAX_CONSECUTIVE_TIMEOUTS,
                                    has_open
                                );
                                if has_open && consecutive_timeouts < MAX_CONSECUTIVE_TIMEOUTS {
                                    // Retry only on timeout, and only while the plan
                                    // has unfinished items: re-query to continue.
                                    continue;
                                }
                                // Nothing left to do (empty plan), or we've retried
                                // too many times: end the turn gracefully rather
                                // than hanging or looping.
                                return Ok(if has_open {
                                    format!(
                                        "(Response generation timed out after {} attempts; \
                                     some plan items remain open.)",
                                        MAX_CONSECUTIVE_TIMEOUTS
                                    )
                                } else {
                                    "(Response generation timed out.)".to_string()
                                });
                            }
                        }
                    }
                    None => {
                        Self::generate_with_compaction(
                            &state,
                            session_id,
                            &stream_sink,
                            &usage_sink,
                        )
                        .await
                    }
                }
            };

            // Refusals are terminal but can still consume tokens. Account
            // for them before returning the error (no retry or tool execution).
            let (usage, model_used) = match &result {
                Ok(response) => (response.usage.as_ref(), response.model_used.as_deref()),
                Err(AcpServerError::ProviderError(
                    drift_provider::DriftProviderError::ProviderRefusal { usage, model }
                    | drift_provider::DriftProviderError::MaxTokensNoOutput { usage, model, .. },
                )) => (usage.as_ref(), model.as_deref()),
                _ => (None, None),
            };
            // Accumulate per-turn token usage into the session and emit a
            // UsageUpdate notification. No-op when usage is absent.
            if let Some(usage) = usage {
                state
                    .session_manager
                    .add_token_usage(
                        session_id,
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cache_read_tokens,
                        usage.cache_creation_tokens,
                    )
                    .await;

                let turn_total = usage.total();
                tracing::info!(
                    target: "drift::usage",
                    input = usage.input_tokens,
                    output = usage.output_tokens,
                    cache_read = usage.cache_read_tokens,
                    cache_new = usage.cache_creation_tokens,
                    turn_total,
                    "per-turn token usage"
                );

                Self::send_usage_update(&state, session_id, usage, model_used, &usage_sink).await;
            }

            diagnostics.record_usage(usage);

            // HTTP 429 (rate limited / overloaded) handling. The 429 detail is
            // always surfaced to the user — nudge or not — because the raw
            // error would otherwise only show up as a generic turn failure.
            // Retrying is opt-in via `/nudge {429} <prompt>`: drift backs off
            // exponentially (1s, 2s, then a 4s cap), re-sends the configured
            // prompt, and re-queries. Any completed generation resets the
            // backoff counter.
            // Transient provider failures (gateway/overload rejections, and
            // the bodyless mid-stream 400 DeepSeek occasionally returns) are
            // retried in place with a short backoff before any other error
            // handling sees them: the same request unchanged usually
            // succeeds, so the user never needs to type "continue" to
            // recover a turn that failed for reasons unrelated to its
            // content. Bounded so a persistently broken provider still
            // surfaces its error instead of spinning.
            let result = match result {
                Err(AcpServerError::ProviderError(ref pe))
                    if drift_provider::is_transient(pe)
                        && consecutive_transients < MAX_TRANSIENT_RETRIES =>
                {
                    diagnostics.counts.transient_retries += 1;
                    consecutive_transients += 1;
                    let backoff = transient_backoff(consecutive_transients);
                    tracing::warn!(
                        "Transient provider failure for session {} ({}/{}), retrying in {:?}: {}",
                        session_id.0,
                        consecutive_transients,
                        MAX_TRANSIENT_RETRIES,
                        backoff,
                        pe
                    );
                    tokio::time::sleep(backoff).await;
                    continue; // re-query with the identical history
                }
                // Every retry attempt hit the identical failure (not a
                // one-off network blip resolving itself between attempts):
                // most often a genuinely permanent condition that merely
                // *looks* transient from its error shape alone (e.g. an
                // expired/revoked credential returning a bodyless
                // rejection on every attempt, observed in practice with a
                // ChatGPT-subscription or invalidated API key). Surfacing
                // the bare provider error here previously left the user
                // with no indication 3 retries had already been exhausted
                // against what is actually a persistent failure, not a
                // momentary one -- they would otherwise only see the last
                // attempt's own generic message with no "this already
                // retried and kept failing" signal.
                Err(AcpServerError::ProviderError(pe))
                    if drift_provider::is_transient(&pe)
                        && consecutive_transients >= MAX_TRANSIENT_RETRIES =>
                {
                    Err(AcpServerError::ProviderError(
                        drift_provider::DriftProviderError::InitializationError(format!(
                            "provider request failed identically on all {} attempts (not a \
                             one-off network blip) -- this usually means a persistent problem \
                             such as an expired/invalid credential rather than a transient \
                             outage: {pe}",
                            MAX_TRANSIENT_RETRIES + 1
                        )),
                    ))
                }
                other => other,
            };

            // The response ran into the output limit and nothing of it was
            // used. Left alone the model repeats the same oversized answer, so
            // say what happened and ask for smaller steps, a bounded number of
            // times.
            if let Err(AcpServerError::ProviderError(
                drift_provider::DriftProviderError::MaxTokensNoOutput { detail, .. },
            )) = &result
                && consecutive_output_limits < MAX_OUTPUT_LIMIT_RETRIES
            {
                consecutive_output_limits += 1;
                state
                    .session_manager
                    .add_message(session_id, Message::User(output_limit_notice(detail).into()))
                    .await?;
                continue;
            }

            // HTTP 429 (rate limited / overloaded) handling. The 429 detail is
            // always surfaced to the user — nudge or not — because the raw
            // error would otherwise only show up as a generic turn failure.
            // Retrying is opt-in via `/nudge {429} <prompt>`: drift backs off
            // exponentially (1s, 2s, then a 4s cap), re-sends the configured
            // prompt, and re-queries. Any completed generation resets the
            // backoff counter.
            let response = match result {
                Ok(resp) => {
                    if !resp.truncated {
                        consecutive_output_limits = 0;
                    }
                    consecutive_rate_limits = 0;
                    consecutive_transients = 0;
                    resp
                }
                Err(err) => {
                    let rate_limited = matches!(
                        &err,
                        AcpServerError::ProviderError(pe) if drift_provider::is_rate_limited(pe)
                    );
                    if !rate_limited {
                        return Err(err);
                    }
                    diagnostics.counts.rate_limit_retries += 1;
                    consecutive_rate_limits += 1;
                    tracing::warn!(
                        "Provider rate-limited session {} (HTTP 429, {} consecutive): {}",
                        session_id.0,
                        consecutive_rate_limits,
                        err
                    );
                    let current_model = state.model.read().await.clone();
                    Self::emit_rate_limit_notice(session_id, &current_model, &err, &usage_sink)
                        .await;

                    match state
                        .session_manager
                        .get_nudge(session_id, drift_core::NudgeCondition::RateLimited)
                        .await
                    {
                        Some(nudge) => {
                            tokio::time::sleep(rate_limit_backoff(consecutive_rate_limits)).await;
                            state
                                .session_manager
                                .add_message(session_id, Message::User(nudge.prompt.into()))
                                .await?;
                            diagnostics.counts.nudge_continuations += 1;
                            continue; // re-query the LLM
                        }
                        None => return Err(err),
                    }
                }
            };

            // From here on a call made through `use_tool` is the call it stands for. The
            // conversation keeps `written_calls`, what the model wrote: its signed reasoning
            // and the provider's cache depend on it.
            let mut response = response;
            let resolved = Self::resolve_use_tool(&state, session_id, &response.tool_calls).await;
            let written_calls = std::mem::replace(&mut response.tool_calls, resolved);

            // Partition schema-only special tools from normal tool calls. The
            // special ones are intercepted here (async + SessionManager +
            // prompter in scope); aisdk's pre-executed placeholder results for
            // them are dropped so side effects are never reused. A response that
            // carries only `plan`/`ask_user` calls (no normal work) still falls
            // through below and re-queries the LLM, so a plan-only turn always
            // auto-continues into executing the plan rather than ending.
            // Calls the worker policy forbids are taken out here, before ANY path below could run
            // them or reuse a result a provider already produced for them (aisdk executes tools
            // inline). Each gets a refusal result in its original position.
            let (permitted_calls, refused_results) =
                Self::split_policy_refused(&state, &response.tool_calls);
            let refused_calls = response.tool_calls.len() - permitted_calls.len();
            // A call that asks for a background run is handled with the special tools: the turn
            // loop starts it as a task. (`code_exec` already is one; `shell_exec` and `script_exec`
            // are ordinary registry tools otherwise.)
            let (special_calls, normal_calls): (Vec<ToolCall>, Vec<ToolCall>) =
                permitted_calls.into_iter().partition(|tc| {
                    drift_tools::is_special_tool(&tc.name)
                        || crate::background_exec::wants_background(&tc.name, &tc.arguments)
                });

            if special_calls.is_empty() && normal_calls.is_empty() && refused_calls == 0 {
                // Usage is accounting metadata, not assistant content. Do not
                // record a blank assistant reply or return a silent success.
                if response.text.trim().is_empty()
                    && response.reasoning_content.as_deref().is_none_or(|r| r.trim().is_empty())
                {
                    tracing::warn!(
                        session = %session_id.0,
                        model = ?response.model_used,
                        usage = ?response.usage,
                        "Provider returned an empty-content response"
                    );
                    return Err(AcpServerError::ProviderError(
                        drift_provider::DriftProviderError::InitializationError(
                            "provider returned an empty response (no text, reasoning or tool calls); the provider may have ended generation or the stream may have failed".to_string(),
                        ),
                    ));
                }

                state
                    .session_manager
                    .add_message(session_id, Message::Assistant(response.text.clone().into()))
                    .await?;

                if let Err(e) = state
                    .session_manager
                    .record_event(
                        session_id,
                        TrajectoryEvent::Assistant {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            content: response.text.clone(),
                            reasoning_content: response.reasoning_content.clone(),
                        },
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to record assistant event for session {}: {}",
                        session_id.0,
                        e
                    );
                }

                // The text stops at the output limit, not where the model meant
                // to stop: let it go on, within the same bound as a response
                // that had to be discarded.
                if response.truncated && consecutive_output_limits < MAX_OUTPUT_LIMIT_RETRIES {
                    consecutive_output_limits += 1;
                    state
                        .session_manager
                        .add_message(session_id, Message::User(TRUNCATED_TEXT_NOTICE.into()))
                        .await?;
                    continue;
                }

                // Opt-in nudge (`/nudge`): the LLM ended a turn without tool
                // calls — if the session has a plan-not-empty nudge configured
                // and the plan still has open items, send the configured prompt
                // and re-query, repeating on every consecutive stall. (The
                // `429` nudge reacts to provider errors above, never to a
                // model that stopped calling tools.)
                if let Some(nudge) = state
                    .session_manager
                    .get_nudge(session_id, drift_core::NudgeCondition::PlanNotEmpty)
                    .await
                    && state.session_manager.has_open_plan_items(session_id).await
                {
                    state
                        .session_manager
                        .add_message(session_id, Message::User(nudge.prompt.into()))
                        .await?;
                    diagnostics.counts.nudge_continuations += 1;
                    continue; // re-query the LLM
                }

                // Opt-in one-shot continuation (`/nudge plan-not-empty-once`):
                // drift cannot tell a model that simply lost track of its
                // plan from one legitimately waiting on the user (e.g. a
                // confirmation), so this re-prompts at most once per turn,
                // explicitly inviting the model to say so if it's waiting on
                // purpose, rather than silently ending with work left undone.
                // Disabled unless the user explicitly configures it -- with
                // no `/nudge` set up, a stalled turn simply ends.
                if !default_plan_continuation_used
                    && state
                        .session_manager
                        .get_nudge(session_id, drift_core::NudgeCondition::PlanNotEmptyOnce)
                        .await
                        .is_some()
                    && state.session_manager.has_open_plan_items(session_id).await
                {
                    default_plan_continuation_used = true;
                    state
                        .session_manager
                        .add_message(
                            session_id,
                            Message::User(DEFAULT_PLAN_CONTINUATION_PROMPT.into()),
                        )
                        .await?;
                    diagnostics.counts.nudge_continuations += 1;
                    continue; // re-query the LLM, once
                }

                // `Stop` hooks: the turn is about to end with no more tool
                // calls queued and no nudge configured to keep it going. A
                // hook `deny` (Claude Code's exit-2/`block` contract) means
                // "don't stop yet" -- reuse the same nudge-continuation
                // mechanism as `/nudge plan-not-empty` to re-query with the
                // hook's reason as a fresh user message, rather than ending.
                if let Some(reason) = run_stop_hook(&state.hooks, session_id).await {
                    state
                        .session_manager
                        .add_message(session_id, Message::User(reason.into()))
                        .await?;
                    diagnostics.counts.stop_hook_continuations += 1;
                    continue; // re-query the LLM per the hook's request
                }

                return Ok(response.text);
            }

            // The turn made tool calls this iteration — real progress, so the
            // one-shot default continuation is available again if the model
            // stalls on a later iteration.
            default_plan_continuation_used = false;

            // Record tool use events before execution (all calls, including special)
            for tc in &response.tool_calls {
                if let Err(e) = state
                    .session_manager
                    .record_event(
                        session_id,
                        TrajectoryEvent::ToolUse {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            tool_name: tc.name.clone(),
                            arguments: tc.arguments.clone(),
                            tool_call_id: tc.id.clone(),
                            parent_tool_call_id: None,
                        },
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to record tool use event for session {}: {}",
                        session_id.0,
                        e
                    );
                }

                // Announce the tool invocation to the client so it can render
                // in-progress tool activity.
                send_tool_call_started(session_id, tc, &usage_sink);
            }

            // Pre-executed results from aisdk for normal (non-special) calls only.
            // Special-tool placeholder results are intentionally excluded here so
            // their no-op output is never fed back to the LLM as a real result.
            // Nor is the "not found" the SDK has for a tool that was not in the list.
            let catalog = state.session_manager.tool_catalog(session_id);
            let normal_pre: Vec<ToolResult> = response
                .tool_results
                .iter()
                .filter(|r| catalog.as_ref().is_none_or(|c| c.shown.contains(&r.name)))
                .filter(|r| !drift_tools::is_special_tool(&r.name))
                .filter(|r| Self::policy_refusal(&state, &r.name).is_none())
                .filter(|r| !Self::is_deferred_placeholder(r))
                .cloned()
                .collect();

            let ctx = Self::make_session_context(&state, session_id).await;
            // Client-side tool invoker for this session (None when no live
            // connection is registered -- chat mode or tests), threaded into
            // the execution paths below so registry-miss client-tool names
            // route to the connected ACP client.
            let turn_client_invoker = Self::client_tool_invoker(&state, &session_id.0).await;

            let turn_permission_mode = state.permissions.effective_mode(&session_id.0).await;
            let turn_bypass = turn_permission_mode.skips_permission_checks();
            let ask_owned = match &prompter {
                Some(p) if turn_permission_mode.wants_interactive_prompter() => {
                    let overlay = state.permissions.overlay_for(&session_id.0).await;
                    Some((Arc::clone(p), overlay))
                }
                _ => None,
            };
            // Shared ask-resolution handle: also used below for special calls
            // that themselves require permissions (currently only
            // `web_crawl`), so a permission granted via
            // `session/request_permission` for one call is honored for the
            // other within the same turn.
            let ask_for_special = ask_owned.as_ref().map(|(p, overlay)| AskResolution {
                base: &state.permissions.base,
                prompter: p.as_ref(),
                overlay: overlay.clone(),
                plan_mode: turn_permission_mode.blocks_mutations(),
            });
            // Ask mode must prompt for every permission gap regardless of
            // streaming. aisdk pre-executes tools inline via the *enforce*
            // policy (in both the streaming and non-streaming generation
            // paths) using the static `base` set: a gap (base allows neither)
            // is silently denied inline instead of asked. Only those gap calls
            // need ask-aware re-execution — we resolve them via
            // `session/request_permission` over stdio and honor the reply.
            // Every other call already ran inline successfully and is reused by
            // id: zero-permission built-ins, statically-allowed tools, and MCP
            // tools (which aren't in `tool_registry` at all). Re-running the
            // latter would double-execute side effects or fail with "Tool not
            // found". Outside ask mode, reuse aisdk's inline results when
            // present, else execute ourselves.
            let mut tool_results = if let Some(ask) = ask_for_special.as_ref() {
                let mut gap_calls: Vec<ToolCall> = Vec::new();
                let mut gap_indices: Vec<usize> = Vec::new();
                for (idx, tc) in normal_calls.iter().enumerate() {
                    if Self::needs_ask_resolution(
                        &state.tool_registry,
                        &state.permissions.base,
                        tc,
                        &ctx,
                    ) {
                        gap_indices.push(idx);
                        gap_calls.push(tc.clone());
                    }
                }
                let gap_results = if gap_calls.is_empty() {
                    Vec::new()
                } else {
                    Self::execute_tool_calls_with_hooks(
                        &state.tool_registry,
                        &state.mcp_client_manager,
                        &gap_calls,
                        Some(ask),
                        turn_bypass,
                        Some(&spill),
                        ctx.clone(),
                        &state.hooks,
                        state.default_tool_timeout,
                        turn_client_invoker.clone(),
                    )
                    .await
                };

                // Reassemble in original tool-call order.
                let mut by_index: HashMap<usize, ToolResult> =
                    gap_indices.into_iter().zip(gap_results).collect();
                let mut fallback_calls: Vec<ToolCall> = Vec::new();
                let mut fallback_indices: Vec<usize> = Vec::new();
                for (idx, tc) in normal_calls.iter().enumerate() {
                    if by_index.contains_key(&idx) {
                        continue;
                    }
                    let pre = tc
                        .id
                        .as_ref()
                        .and_then(|id| normal_pre.iter().find(|r| r.id.as_deref() == Some(id)));
                    match pre {
                        Some(result) => {
                            by_index.insert(idx, result.clone());
                        }
                        // No inline result to reuse (e.g. a provider path that
                        // doesn't pre-execute): run it ourselves, non-ask.
                        None => {
                            fallback_indices.push(idx);
                            fallback_calls.push(tc.clone());
                        }
                    }
                }
                if !fallback_calls.is_empty() {
                    let fallback = Self::execute_tool_calls_with_hooks(
                        &state.tool_registry,
                        &state.mcp_client_manager,
                        &fallback_calls,
                        None,
                        turn_bypass,
                        Some(&spill),
                        ctx.clone(),
                        &state.hooks,
                        state.default_tool_timeout,
                        turn_client_invoker.clone(),
                    )
                    .await;
                    for (idx, result) in fallback_indices.into_iter().zip(fallback) {
                        by_index.insert(idx, result);
                    }
                }
                (0..normal_calls.len())
                    .map(|i| {
                        by_index.remove(&i).expect("every tool call resolves to exactly one result")
                    })
                    .collect::<Vec<_>>()
            } else if !normal_pre.is_empty() {
                // aisdk already executed these calls inline (outside this
                // function's Phase 1/2) before hooks ever saw them -- a
                // `PreToolUse`/`PostToolUse` hook configured for one of these
                // tool names will not fire on this path. Only the ask-mode
                // gap/fallback paths above and the no-pre-results path below
                // route through `execute_tool_calls_with_hooks`.
                //
                // A call that came through `use_tool` has no inline result.
                let todo: Vec<ToolCall> = normal_calls
                    .iter()
                    .filter(|c| {
                        !normal_pre.iter().any(|r| match (&r.id, &c.id) {
                            (Some(a), Some(b)) => a == b,
                            _ => r.name == c.name,
                        })
                    })
                    .cloned()
                    .collect();
                let mut results = normal_pre;
                if !todo.is_empty() {
                    results.extend(
                        Self::execute_tool_calls_with_hooks(
                            &state.tool_registry,
                            &state.mcp_client_manager,
                            &todo,
                            None,
                            turn_bypass,
                            Some(&spill),
                            ctx.clone(),
                            &state.hooks,
                            state.default_tool_timeout,
                            turn_client_invoker.clone(),
                        )
                        .await,
                    );
                }
                results
            } else {
                Self::execute_tool_calls_with_hooks(
                    &state.tool_registry,
                    &state.mcp_client_manager,
                    &normal_calls,
                    None,
                    turn_bypass,
                    Some(&spill),
                    ctx.clone(),
                    &state.hooks,
                    state.default_tool_timeout,
                    turn_client_invoker.clone(),
                )
                .await
            };

            // Execute special calls out-of-band and append results.
            let code_context =
                if special_calls.iter().any(|tc| tc.name == drift_tools::CODE_EXEC_TOOL_NAME) {
                    Some(crate::code_exec::CallContext {
                        state: state.clone(),
                        session_context: ctx.clone(),
                        ask: ask_owned.as_ref().map(|(p, overlay)| crate::code_exec::AskOwned {
                            prompter: Arc::clone(p),
                            overlay: overlay.clone(),
                            plan_mode: turn_permission_mode.blocks_mutations(),
                        }),
                        bypass: turn_bypass,
                        spill: spill.clone(),
                        client_invoker: turn_client_invoker.clone(),
                        sink: usage_sink.as_ref().map(|tx| tx.downgrade()),
                        parent_tool_call_id: None,
                    })
                } else {
                    None
                };
            for tc in &special_calls {
                let result = Self::execute_special_tool(
                    &state,
                    session_id,
                    &user_prompter,
                    &usage_sink,
                    ask_for_special.as_ref(),
                    code_context.as_ref(),
                    tc,
                )
                .await;
                tool_results.push(result);
            }

            tool_results.extend(refused_results);

            // Reorder merged results to match response.tool_calls order by id
            // (special + normal). Falls back to name match when id is absent.
            let ordered_results = Self::results_in_call_order(&response.tool_calls, tool_results);
            // Results that bypassed `execute_tool_calls_inner` — aisdk's
            // pre-executed inline results (reused by id) and special-tool
            // results appended out-of-band — still need the size check.
            // Already-spilled results carry a tiny pointer text, so
            // re-applying here is a no-op for them.
            let mut tool_results: Vec<ToolResult> =
                ordered_results.into_iter().map(|r| spill.apply(r)).collect();

            // Observed in call order, with the arguments each result answered.
            let observed: Vec<crate::stall_detector::Observed<'_>> = tool_results
                .iter()
                .filter_map(|r| {
                    let call = response.tool_calls.iter().find(|c| match (&c.id, &r.id) {
                        (Some(a), Some(b)) => a == b,
                        _ => c.name == r.name,
                    })?;
                    Some(crate::stall_detector::Observed {
                        name: &call.name,
                        arguments: &call.arguments,
                        is_error: r.is_error,
                    })
                })
                .collect();
            let shell_hint = observed
                .iter()
                .filter(|o| {
                    o.name == "shell_exec"
                        && !o.is_error
                        && !crate::background_exec::wants_background(o.name, o.arguments)
                })
                .filter_map(|o| {
                    shell_hints.observe(o.arguments["command"].as_str()?, |tool| {
                        state.tool_registry.get(tool).is_some()
                            && Self::policy_refusal(&state, tool).is_none()
                    })
                })
                .reduce(|_, latest| latest);
            let notices: Vec<String> = [
                stall.observe(&observed).map(|n| n.to_string()),
                Self::new_tools_notice(&state, session_id),
                shell_hint.map(str::to_string),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !notices.is_empty() {
                let notice = notices.join("\n\n");
                tracing::info!(session = %session_id.0, "{notice}");
                if let Some(last) = tool_results.last_mut() {
                    attach_notice(&mut last.content, &notice);
                }
            }

            // Record tool result events
            for result in &tool_results {
                if let Err(e) = state
                    .session_manager
                    .record_event(
                        session_id,
                        TrajectoryEvent::ToolResult {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            tool_name: result.name.clone(),
                            content: result.content.clone(),
                            is_error: result.is_error,
                            tool_call_id: result.id.clone(),
                            parent_tool_call_id: None,
                        },
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to record tool result event for session {}: {}",
                        session_id.0,
                        e
                    );
                }

                // The change this call made, if any (recorded by the registry
                // when the tool ran). Claimed unconditionally so a failed or
                // unannounced call can never leave one behind to be mistaken
                // for a later identical call's.
                let change =
                    Self::claim_file_change(&state, session_id, result, &response.tool_calls);

                // Report the tool outcome (completed/failed) to the client.
                send_tool_call_completed(session_id, result, change.as_ref(), &usage_sink);

                // Kept so a reloaded session can show the same diff.
                if let Some(report) = change.as_ref().filter(|_| !result.is_error) {
                    let id = acp_tool_call_id(&result.id, &result.name);
                    if let Err(e) = state
                        .session_manager
                        .record_change(
                            session_id,
                            crate::tool_diff::to_record(id.0.as_ref(), report),
                        )
                        .await
                    {
                        tracing::warn!(
                            "Failed to persist file change for session {}: {}",
                            session_id.0,
                            e
                        );
                    }
                }
            }

            // Whatever the registry recorded for this batch and nobody claimed
            // (a hook-rewritten call, say) is stale now. Turns of one session
            // never overlap, so nothing live is dropped; this keeps the
            // recorder from carrying one batch's leftovers into the next.
            state.tool_registry.changes().discard_session(&session_id.0);

            // Appended as a single atomic batch (not one `add_message` call
            // per message): a background task's completion message (e.g.
            // `web_crawl`) can be appended concurrently from another task,
            // and if it lands between an assistant tool-call message and its
            // paired tool-result message, providers requiring strict
            // adjacency (DeepSeek and other OpenAI-compatible APIs) reject
            // every subsequent request built from that history with a 400.
            let mut turn_messages = Self::create_assistant_tool_call_messages(
                &response.text,
                &written_calls,
                response.reasoning_content.as_deref(),
                Self::effective_requires_reasoning_content(&state, session_id).await,
                response.provider_replay.as_ref(),
            );
            turn_messages.extend(tool_results.into_iter().zip(&written_calls).map(
                |(result, written)| {
                    Self::create_tool_message(&ToolResult { name: written.name.clone(), ..result })
                },
            ));
            state.session_manager.add_messages(session_id, turn_messages).await?;
        }
    }

    /// Claims the file change the registry recorded for `result`'s call.
    ///
    /// The registry records a change when a tool runs, keyed by session, tool
    /// name and the exact input it ran with; the input is recovered here from
    /// the tool call this result answers.
    ///
    /// A call whose arguments a `PreToolUse` hook rewrote ran with the rewritten
    /// input, which this does not see, so it finds nothing and that call simply
    /// shows no diff. Falling back to "the nearest report for the same tool"
    /// would risk attaching one parallel call's diff to another's, and a wrong
    /// diff is worse than a missing one. `None` when the call changed no file.
    pub(crate) fn claim_file_change(
        state: &ServerState,
        session_id: &DriftSessionId,
        result: &ToolResult,
        calls: &[ToolCall],
    ) -> Option<drift_tools::ChangeReport> {
        let recorder = state.tool_registry.changes();
        let call = calls.iter().find(|c| match (&c.id, &result.id) {
            (Some(a), Some(b)) => a == b,
            _ => c.name == result.name,
        })?;
        recorder.claim(&session_id.0, &call.name, &call.arguments)
    }

    /// Whether a tool call must go through ask-aware resolution in ask mode.
    /// True only when the tool is in the registry, requires at least one
    /// permission, and the static `base` policy does not already allow all of
    /// them — i.e. aisdk's inline enforce pass would have denied it, so its
    /// pre-executed result is a denial we must replace. Statically-allowed
    /// tools, zero-permission tools, and MCP tools (absent from the registry)
    /// return `false`: their inline result is reused instead.
    pub(super) fn needs_ask_resolution(
        registry: &Arc<ToolRegistry>,
        base: &PermissionSet,
        tool_call: &ToolCall,
        ctx: &SessionContext,
    ) -> bool {
        let required = registry.required_permissions(&tool_call.name, &tool_call.arguments, ctx);
        if required.is_empty() {
            return false;
        }
        required.iter().any(|p| base.classify(p) != Decision::Allow)
    }

    /// Executes a schema-only special tool (`plan` or `ask_user`) out-of-band.
    /// Returns the synthetic `ToolResult` to feed back to the LLM. Never panics
    /// on bad input — returns a structured error result so the LLM self-corrects.
    /// Takes the calls this process's worker policy forbids out of `calls`. Returns the calls that may
    /// proceed and, for each forbidden one, the refusal result the model is shown. Every path that
    /// executes model-requested tools starts here, so no path can run a forbidden tool.
    pub(super) fn split_policy_refused(
        state: &ServerState,
        calls: &[ToolCall],
    ) -> (Vec<ToolCall>, Vec<ToolResult>) {
        let (refused, permitted): (Vec<ToolCall>, Vec<ToolCall>) =
            calls.iter().cloned().partition(|tc| Self::policy_refusal(state, &tc.name).is_some());
        let results = refused
            .iter()
            .map(|tc| ToolResult {
                name: tc.name.clone(),
                content: serde_json::json!({
                    "error": Self::policy_refusal(state, &tc.name).unwrap_or_default()
                }),
                is_error: true,
                id: tc.id.clone(),
            })
            .collect();
        (permitted, results)
    }

    /// Puts `results` back in the order of the `calls` they answer (matching by call id, else by
    /// tool name). A call with no result gets an error result, so the model always gets one answer
    /// per call it made.
    pub(super) fn results_in_call_order(
        calls: &[ToolCall],
        mut results: Vec<ToolResult>,
    ) -> Vec<ToolResult> {
        calls
            .iter()
            .map(|tc| {
                let pos = results.iter().position(|r| match (&r.id, &tc.id) {
                    (Some(a), Some(b)) => a == b,
                    _ => r.name == tc.name,
                });
                match pos {
                    Some(i) => results.remove(i),
                    None => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({ "error": "no result produced" }),
                        is_error: true,
                        id: tc.id.clone(),
                    },
                }
            })
            .collect()
    }

    /// Why `tool` may not run under this process's worker policy, or `None` when it may.
    /// The message is what the model is shown, so it names the tool and the reason.
    /// Every tool a script may name: the registry's, MCP's, and the client-side ones, sorted so the
    /// list is the same on every call.
    pub(super) async fn script_callable_tools(state: &ServerState) -> Vec<String> {
        let mut names: Vec<String> = state.tool_registry.list();
        if let Ok(mcp) = state.mcp_client_manager.list_tools_with_schema().await {
            names.extend(mcp.into_iter().map(|t| t.name));
        }
        names.sort();
        names.dedup();
        names
    }

    pub(crate) fn policy_refusal(state: &ServerState, tool: &str) -> Option<String> {
        let policy = state.config.worker_policy.as_ref()?;
        policy.is_tool_disabled(tool).then(|| {
            format!(
                "the {tool} tool is disabled by the policy this agent runs under and cannot be used"
            )
        })
    }

    /// Makes the session's history end with a user-role message, appending `reminder` as a user
    /// message when it ends with anything else (an assistant message, or nothing).
    ///
    /// Call it under the session's turn guard, immediately before asking the model: providers such
    /// as Anthropic's reject a request whose last message is an assistant message. A history
    /// already ending in a user message or a tool result is left alone. Returns whether a message
    /// was appended.
    pub(super) async fn ensure_history_ends_with_user(
        state: &ServerState,
        session_id: &DriftSessionId,
        reminder: &str,
    ) -> AcpServerResult<bool> {
        let history = state.session_manager.get_messages(session_id).await?;
        match history.last() {
            Some(Message::User(_)) | Some(Message::Tool(_)) => Ok(false),
            _ => {
                state
                    .session_manager
                    .add_message(session_id, Message::User(reminder.to_string().into()))
                    .await?;
                Ok(true)
            }
        }
    }

    /// Whether `result` is the placeholder the tool list gives the SDK for a call that asks to run
    /// in the background (see [`drift_tools::background::DEFERRED_NOTE`]). It is never a real
    /// result: the turn loop starts the task and answers the call itself.
    pub(super) fn is_deferred_placeholder(result: &ToolResult) -> bool {
        let text = match &result.content {
            serde_json::Value::String(s) => s.as_str(),
            _ => return false,
        };
        text == drift_tools::background::DEFERRED_NOTE
    }
}
