//! The `schedule_wakeup` tool.

use super::*;

/// Validated arguments for a `schedule_wakeup` tool call.
///
/// Exactly one of two ways to say "when": a relative `delay_seconds`, or an
/// absolute `wakeup_at` timestamp. Both normalize to `delay_seconds` for the
/// *next* sleep (computed fresh each time from "now"), so the sleep/spawn
/// code only ever deals with a duration. `interval` additionally carries the
/// original spec, needed only to reschedule a recurring `wakeup_at` wakeup:
/// each firing computes the next absolute target as `fired_at + interval`
/// rather than re-adding the original `delay_seconds` to a *new* "now" (which
/// would drift the schedule later by however long the turn itself took to
/// run).
#[derive(Debug, Clone)]
pub(super) struct ScheduledWakeup {
    pub(super) delay_seconds: f64,
    pub(super) reason: String,
    pub(super) prompt: String,
    pub(super) recurring: bool,
    pub(super) interval: WakeupInterval,
    /// For a recurring wakeup registered in [`ActiveWakeupRegistry`]: the
    /// live union of prompts merged into this chain. Each firing reads the
    /// current contents (joined with blank lines), so a later merge takes
    /// effect on the very next firing. `None` for one-shot wakeups and in
    /// tests -- `prompt` is used directly.
    pub(super) shared_prompts: Option<Arc<std::sync::RwLock<Vec<String>>>>,
}

impl ScheduledWakeup {
    /// The prompt text for the next firing: the merged union when this is a
    /// deduplicated recurring chain, else the original single prompt.
    pub(super) fn effective_prompt(&self) -> String {
        match &self.shared_prompts {
            Some(cell) => {
                let prompts = cell.read().unwrap_or_else(|p| p.into_inner());
                if prompts.is_empty() { self.prompt.clone() } else { prompts.join("\n\n") }
            }
            None => self.prompt.clone(),
        }
    }
}

/// How a recurring `ScheduledWakeup` computes its *next* firing once the
/// current one fires. Irrelevant for one-shot wakeups.
#[derive(Debug, Clone, Copy)]
pub(super) enum WakeupInterval {
    /// `delay_seconds` was given directly: reschedule with the same delay
    /// from whenever the wakeup actually fires (existing behavior).
    Delay,
    /// `wakeup_at` was given: reschedule at `fired_at + duration`, where
    /// `duration` is the gap between the original `wakeup_at` and the moment
    /// `schedule_wakeup` was called — so a "wake me every 15 minutes"
    /// absolute-timestamp wakeup keeps a stable 15-minute cadence instead of
    /// drifting later by each turn's own run time.
    FixedInterval(chrono::Duration),
}

impl ScheduledWakeup {
    /// Returns the request to use for the *next* firing of a recurring
    /// wakeup, called right before rescheduling (i.e. "now" is the actual
    /// fire time, not the original call time). `Delay` wakeups repeat
    /// unchanged; `FixedInterval` wakeups get a freshly computed
    /// `delay_seconds` so the cadence between *targets* stays stable rather
    /// than drifting later by however long each turn took to run.
    pub(super) fn rescheduled(&self) -> ScheduledWakeup {
        match self.interval {
            WakeupInterval::Delay => self.clone(),
            WakeupInterval::FixedInterval(interval) => {
                let delay_seconds = interval.num_milliseconds() as f64 / 1000.0;
                ScheduledWakeup { delay_seconds, ..self.clone() }
            }
        }
    }
}

/// `/task`-visible registration for one `schedule_wakeup` background task.
///
/// Carried through every recurrence of a recurring wakeup: the whole chain
/// shows up as a single `Running` entry in `/task`, and `/task cancel <id>`
/// trips `cancel_token`, which both interrupts the current sleep/turn and
/// stops the chain from rescheduling itself.
#[derive(Debug, Clone)]
pub(super) struct WakeupTaskRegistration {
    pub(super) task_id: String,
    pub(super) progress: drift_core::background_task::ProgressHandle,
    pub(super) cancel_token: tokio_util::sync::CancellationToken,
}

/// One live recurring wakeup chain, tracked so a repeated
/// `schedule_wakeup(recurring)` call for the same session with the same
/// interval merges into the existing chain instead of spawning a parallel
/// duplicate. A model driving an autonomous loop tends to re-call
/// `schedule_wakeup` every turn; without dedup each call stacks another
/// infinite chain, multiplying wakeups.
///
/// `prompts` is shared with the running chain: each firing reads the
/// current union of prompts (joined when several were merged), so a merge
/// takes effect on the very next firing without restarting the chain.
#[derive(Clone)]
pub(crate) struct ActiveRecurringWakeup {
    pub(super) task_id: String,
    pub(super) delay_seconds: f64,
    pub(super) prompts: Arc<std::sync::RwLock<Vec<String>>>,
    pub(super) cancel_token: tokio_util::sync::CancellationToken,
}

/// Registry of live recurring wakeup chains, keyed by session id.
pub(crate) type ActiveWakeupRegistry = Arc<Mutex<HashMap<String, Vec<ActiveRecurringWakeup>>>>;

/// Two recurring intervals are "the same" for dedup purposes when they
/// differ by under a second: `delay_seconds` derived from `wakeup_at` is
/// fractional, and a model re-issuing "every 15 minutes" a moment later
/// computes a target milliseconds off the original.
pub(super) fn same_wakeup_interval(a: f64, b: f64) -> bool {
    (a - b).abs() < 1.0
}

impl AcpServer {
    /// Parses and validates a `schedule_wakeup` tool-call argument object.
    /// Mirrors the schema in `drift_tools::schedule_wakeup_tool_schema`.
    ///
    /// Exactly one of `delay_seconds` or `wakeup_at` must be given:
    /// - `delay_seconds`: relative, clamped to `[60, 86400]` seconds (1
    ///   minute to 1 day) as before.
    /// - `wakeup_at`: an absolute RFC 3339 timestamp, at least 60 seconds in
    ///   the future (no upper bound — a reminder for next week is a valid
    ///   use case `delay_seconds`' 1-day cap couldn't express).
    pub(super) fn parse_schedule_wakeup(
        args: &serde_json::Value,
    ) -> Result<ScheduledWakeup, String> {
        let raw_delay = args.get("delay_seconds").and_then(|v| v.as_f64());
        let raw_wakeup_at = args.get("wakeup_at").and_then(|v| v.as_str());

        let (delay_seconds, interval) = match (raw_delay, raw_wakeup_at) {
            (Some(_), Some(_)) => {
                return Err(
                    "provide exactly one of delay_seconds or wakeup_at, not both".to_string()
                );
            }
            (None, None) => {
                return Err("one of delay_seconds or wakeup_at is required".to_string());
            }
            (Some(delay_seconds), None) => {
                if !(60.0..=86400.0).contains(&delay_seconds) {
                    return Err(format!(
                        "delay_seconds must be between 60 and 86400, got {delay_seconds}"
                    ));
                }
                (delay_seconds, WakeupInterval::Delay)
            }
            (None, Some(raw)) => {
                let target = chrono::DateTime::parse_from_rfc3339(raw)
                    .map_err(|e| format!("wakeup_at must be a valid RFC 3339 timestamp: {e}"))?
                    .with_timezone(&chrono::Utc);
                let now = chrono::Utc::now();
                let until = target - now;
                if until < chrono::Duration::seconds(60) {
                    return Err(format!(
                        "wakeup_at must be at least 60 seconds in the future, got {raw} \
                         ({} seconds from now)",
                        until.num_seconds()
                    ));
                }
                (until.num_milliseconds() as f64 / 1000.0, WakeupInterval::FixedInterval(until))
            }
        };
        let reason = args
            .get("reason")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("reason is required and must be a non-empty string")?
            .to_string();
        let prompt = args
            .get("prompt")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("prompt is required and must be a non-empty string")?
            .to_string();
        let recurring = args.get("recurring").and_then(|v| v.as_bool()).unwrap_or(false);
        Ok(ScheduledWakeup {
            delay_seconds,
            reason,
            prompt,
            recurring,
            interval,
            shared_prompts: None,
        })
    }

    /// Spawns the background task that actually makes `schedule_wakeup` work:
    /// sleeps for `req.delay_seconds`, then re-injects `req.prompt` as a new
    /// user turn in `session_id` and drives a fresh tool-calling loop over
    /// it — exactly as if the client had sent another `session/prompt`,
    /// including a live permission prompter under `PermissionMode::Ask` when
    /// the client is still connected (see the lookup just before the
    /// `run_tool_calling_loop` call below). Any resulting assistant text (or
    /// turn error) is pushed to the client via the connection remembered in
    /// `state.connections`; if the client has since disconnected (no entry,
    /// or the send fails), the result is logged and dropped rather than
    /// panicking or blocking forever.
    ///
    /// When `req.recurring` is true, a fresh wakeup with the same delay is
    /// scheduled again after this one fires, so the loop keeps ticking on
    /// its own without the model needing to call `schedule_wakeup` again.
    ///
    /// `registration` ties the wakeup to the session's background-task
    /// registry (the same table `/task` lists and `/task cancel` cancels):
    /// the caller (`execute_special_tool`) registers one task per
    /// `schedule_wakeup` call, and the registration is carried through every
    /// recurrence so the whole recurring chain is a single `/task` entry.
    /// Tripping its cancel token (via `/task cancel <id>`) interrupts the
    /// sleep or the in-flight turn and stops the chain from rescheduling.
    /// `None` (tests) skips all registry interaction.
    pub(super) fn spawn_scheduled_wakeup(
        state: ServerState,
        session_id: DriftSessionId,
        req: ScheduledWakeup,
        registration: Option<WakeupTaskRegistration>,
    ) {
        let manager = state.session_manager.clone();
        crate::log_writer::spawn_for(manager, session_id.clone(), async move {
            // Update the real next-fire target for the Web scheduler. Recurring
            // chains reuse this progress cell on each new sleep cycle.
            if let Some(reg) = &registration {
                let next_run_at = chrono::Utc::now()
                    + chrono::Duration::milliseconds((req.delay_seconds * 1000.0) as i64);
                *reg.progress.write().unwrap_or_else(|p| p.into_inner()) = Some(
                    serde_json::json!({
                        "next_run_at": next_run_at.to_rfc3339(),
                        "reason": req.reason,
                        "recurring": req.recurring,
                        "interval_seconds": if req.recurring { Some(req.delay_seconds) } else { None },
                    }),
                );
            }
            tracing::info!(
                "schedule_wakeup: sleeping {}s for session {} (reason: {})",
                req.delay_seconds,
                session_id.0,
                req.reason
            );
            let sleep = tokio::time::sleep(std::time::Duration::from_secs_f64(req.delay_seconds));
            match &registration {
                Some(reg) => {
                    tokio::select! {
                        _ = sleep => {}
                        _ = reg.cancel_token.cancelled() => {
                            tracing::info!(
                                "schedule_wakeup: task {} for session {} cancelled while \
                                 sleeping; wakeup dropped",
                                reg.task_id,
                                session_id.0,
                            );
                            return;
                        }
                    }
                }
                None => sleep.await,
            }

            // The timer has fired; do not show its old target while the turn
            // executes. The next recurring sleep will set a new target.
            if let Some(reg) = &registration {
                let mut progress = reg.progress.write().unwrap_or_else(|p| p.into_inner());
                if let Some(value) = progress.as_mut() {
                    value["next_run_at"] = serde_json::Value::Null;
                }
            }

            // Enter the same session queue as foreground turns. Inject the
            // wakeup prompt only after the preceding turn has finished.
            let Ok(ticket) = state.connections.prompts.enqueue(&session_id.0, "background") else {
                tracing::warn!("session {} prompt queue full", session_id.0);
                return;
            };
            let turn_lock = state.session_manager.turn_guard(&session_id).await;
            let Some(turn_guard) = ticket.begin(turn_lock).await else {
                return;
            };

            // Register a cancel token for this wakeup turn. Without one, a
            // wakeup turn is un-preemptible: an incoming `session/prompt`
            // (a fresh user message, or a subagent completion report
            // injected by an external gateway) finds no token to cancel and
            // blocks on the turn guard until the wakeup turn finishes on
            // its own -- which can be *never* if the model stalls inside
            // the turn (e.g. an `ask_user` awaiting an answer that never
            // comes because the very information the model is asking for is
            // the report stuck waiting behind this guard).
            //
            // Registration is a check-and-insert under one lock, never a
            // preempting cancel: a token already present here (while this
            // task holds the turn guard, so no turn is running) can only
            // belong to a `session/prompt` that registered and is now
            // waiting on the guard. That prompt is fresh user engagement --
            // the wakeup yields to it instead of racing it for the session.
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
                    "schedule_wakeup: session {} has a prompt pending; yielding \
                     (wakeup prompt dropped{})",
                    session_id.0,
                    if req.recurring { ", recurring wakeup rescheduled" } else { "" }
                );
                if req.recurring {
                    if let Some(reg) = &registration
                        && reg.cancel_token.is_cancelled()
                    {
                        return;
                    }
                    // The sleep already completed (this is the yield-to-a-
                    // pending-prompt branch, reached after waking up), so a
                    // FixedInterval wakeup reschedules from *this* moment —
                    // same as the normal-completion path below.
                    let next = req.rescheduled();
                    Self::spawn_scheduled_wakeup(state, session_id, next, registration);
                } else {
                    Self::complete_wakeup_task(
                        &state,
                        &session_id,
                        registration.as_ref(),
                        drift_core::BackgroundTaskStatus::Cancelled,
                        "wakeup yielded to a pending prompt".to_string(),
                    )
                    .await;
                }
                return;
            }

            // `effective_prompt` (not `req.prompt`): a deduplicated recurring
            // chain injects the live union of every prompt merged into it,
            // read fresh at each firing so a merge that happened since the
            // last tick takes effect now.
            if let Err(e) = state
                .session_manager
                .add_message(&session_id, Message::User(req.effective_prompt().into()))
                .await
            {
                tracing::warn!(
                    "schedule_wakeup: failed to inject prompt for session {}: {}",
                    session_id.0,
                    e
                );
                remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token)
                    .await;
                Self::complete_wakeup_task(
                    &state,
                    &session_id,
                    registration.as_ref(),
                    drift_core::BackgroundTaskStatus::Failed,
                    format!("failed to inject wakeup prompt: {e}"),
                )
                .await;
                return;
            }

            // Look up the live connection *before* running the turn (not just
            // afterward for the result notification): under
            // `PermissionMode::Ask`, tool-call permission gaps need a real
            // prompter bound to an active connection to interactively resolve
            // via `session/request_permission`, exactly like a foreground
            // `session/prompt` turn (see the prompter construction in
            // `handle_prompt_request`). Passing `None` here would silently
            // fall back to the enforce-mode inline path and deny every gap
            // without ever asking. If the client has disconnected, there is
            // nothing to prompt against anyway — the loop proceeds without a
            // prompter (gaps deny, same fail-safe behavior as before).
            let wakeup_permission_mode = state.permissions.effective_mode(&session_id.0).await;
            let (prompter, user_prompter) =
                Self::background_turn_prompters(&state, &session_id.0, wakeup_permission_mode);

            // Race the wakeup turn against its cancel token, exactly like a
            // foreground prompt turn: a preempting `session/prompt` (fresh
            // user message or an externally injected report) cancels this
            // token and takes over the session as soon as the in-flight
            // future is dropped and the guard released below. A third branch
            // races `/task cancel`: like preemption it aborts the turn, but
            // it also stops a recurring chain from rescheduling (the whole
            // point of cancelling the task).
            enum WakeupTurnOutcome {
                Preempted,
                TaskCancelled,
                Finished(Result<String, AcpServerError>),
            }
            let turn = Self::run_tool_calling_loop(
                state.clone(),
                &session_id,
                None,
                None,
                prompter,
                user_prompter,
            );
            let outcome = match &registration {
                Some(reg) => {
                    tokio::select! {
                        biased;
                        _ = reg.cancel_token.cancelled() => WakeupTurnOutcome::TaskCancelled,
                        _ = cancel_token.cancelled() => WakeupTurnOutcome::Preempted,
                        r = turn => WakeupTurnOutcome::Finished(r),
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => WakeupTurnOutcome::Preempted,
                        r = turn => WakeupTurnOutcome::Finished(r),
                    }
                }
            };
            // Guarded removal (see `remove_cancel_token_if_same`): a
            // preemptor's freshly inserted token must survive this cleanup.
            remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token).await;
            drop(turn_guard);

            let result = match outcome {
                WakeupTurnOutcome::Finished(r) => r,
                WakeupTurnOutcome::Preempted | WakeupTurnOutcome::TaskCancelled => {
                    let task_cancelled = matches!(outcome, WakeupTurnOutcome::TaskCancelled);
                    tracing::info!(
                        "schedule_wakeup: turn for session {} {}; wakeup result dropped",
                        session_id.0,
                        if task_cancelled {
                            "cancelled via /task cancel"
                        } else {
                            "aborted by explicit cancellation"
                        },
                    );
                    // Preserve history like a cancelled foreground turn does.
                    if let Err(e) = state.session_manager.save_messages(&session_id).await {
                        tracing::warn!(
                            "schedule_wakeup: failed to save messages for session {}: {}",
                            session_id.0,
                            e
                        );
                    }
                    Self::complete_wakeup_task(
                        &state,
                        &session_id,
                        registration.as_ref(),
                        drift_core::BackgroundTaskStatus::Cancelled,
                        if task_cancelled {
                            "cancelled via /task cancel".to_string()
                        } else {
                            "aborted by explicit cancellation".to_string()
                        },
                    )
                    .await;
                    return;
                }
            };

            let connections = state.connections.fanout(&session_id.0).await;
            if connections.is_empty() {
                tracing::warn!(
                    "schedule_wakeup: no live connection for session {}; \
                     dropping wakeup result",
                    session_id.0
                );
                Self::complete_wakeup_task(
                    &state,
                    &session_id,
                    registration.as_ref(),
                    drift_core::BackgroundTaskStatus::Failed,
                    "wakeup fired but the client had disconnected; result dropped".to_string(),
                )
                .await;
                return;
            }

            let acp_session_id = SessionId::new(session_id.0.clone());
            let task_summary = match &result {
                Ok(text) => {
                    let chunk = ContentChunk::new(create_text_content_block(text.clone()));
                    for connection in &connections {
                        let notification = SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(chunk.clone()),
                        );
                        if let Err(e) = connection.send_notification(notification) {
                            tracing::warn!(
                                "schedule_wakeup: failed to notify client for session {}: {}",
                                session_id.0,
                                e
                            );
                        }
                    }
                    format!("wakeup fired ({})", req.reason)
                }
                Err(e) => {
                    tracing::warn!(
                        "schedule_wakeup: turn for session {} failed: {}",
                        session_id.0,
                        e
                    );
                    for connection in &connections {
                        let notification = SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                create_text_content_block(format!(
                                    "(scheduled wakeup failed: {e})"
                                )),
                            )),
                        );
                        let _ = connection.send_notification(notification);
                    }
                    format!("wakeup turn failed: {e}")
                }
            };

            if req.recurring {
                if let Some(reg) = &registration
                    && reg.cancel_token.is_cancelled()
                {
                    return;
                }
                // A recurring chain stays one `Running` /task entry across
                // firings; completing it here only to re-register would spam
                // the listing, so terminal status is recorded only when the
                // chain actually ends. `rescheduled()` recomputes
                // `delay_seconds` for a FixedInterval (wakeup_at) wakeup from
                // *this* fire time, keeping its cadence stable rather than
                // drifting later by however long the turn just took.
                let next = req.rescheduled();
                Self::spawn_scheduled_wakeup(state, session_id, next, registration);
            } else {
                let status = if result.is_ok() {
                    drift_core::BackgroundTaskStatus::Completed
                } else {
                    drift_core::BackgroundTaskStatus::Failed
                };
                Self::complete_wakeup_task(
                    &state,
                    &session_id,
                    registration.as_ref(),
                    status,
                    task_summary,
                )
                .await;
            }
        });
    }

    /// Marks a registered `schedule_wakeup` background task's terminal
    /// status; a no-op when the wakeup was spawned without a registration
    /// (tests) or the entry is already gone (e.g. removed by
    /// `/task cancel`, whose own removal wins over this late completion).
    ///
    /// Also deregisters the chain from [`ServerState::active_wakeups`]: this
    /// is the single terminal point for a wakeup chain (a recurring one only
    /// reaches here when it stops recurring), so a later
    /// `schedule_wakeup(recurring)` with the same interval starts a fresh
    /// chain rather than merging into a dead one.
    pub(super) async fn complete_wakeup_task(
        state: &ServerState,
        session_id: &DriftSessionId,
        registration: Option<&WakeupTaskRegistration>,
        status: drift_core::BackgroundTaskStatus,
        summary: String,
    ) {
        let Some(reg) = registration else { return };
        {
            let mut active = state.active_wakeups.lock().await;
            if let Some(chains) = active.get_mut(&session_id.0) {
                chains.retain(|c| c.task_id != reg.task_id);
                if chains.is_empty() {
                    active.remove(&session_id.0);
                }
            }
        }
        state
            .session_manager
            .complete_background_task(session_id, &reg.task_id, status, Some(summary))
            .await;
    }
}
