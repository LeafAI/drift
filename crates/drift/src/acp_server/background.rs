//! Commands, scripts and crawls that outlive the turn that started them.

use super::*;

/// Aborts the spawned tool tasks it holds when it is dropped.
///
/// Dropping a `JoinHandle` only detaches its task. A turn that is cancelled drops the future
/// awaiting its tool calls, so without this the calls would carry on in the background; aborting
/// them drops each task's future, which raises its cancel flag and stops a blocking tool.
pub(super) struct AbortOnDrop(pub(super) Vec<tokio::task::AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

/// How long a background run may take: the `timeout_secs` the call asks for (a background run may
/// be given more than the default), else the default. There is no unlimited setting.
pub(super) fn background_timeout(arguments: &serde_json::Value) -> Duration {
    let asked = arguments.get("timeout_secs").and_then(|v| v.as_u64()).filter(|&s| s > 0);
    Duration::from_secs(asked.unwrap_or(drift_tools::MAX_SECONDS))
}

/// The one-line description `/task` shows for a background exec task.
pub(super) fn background_description(tool: &str, arguments: &serde_json::Value) -> String {
    let what = match tool {
        "shell_exec" => arguments.get("command").and_then(|v| v.as_str()).unwrap_or("?"),
        _ => arguments.get("source").and_then(|v| v.as_str()).unwrap_or("?"),
    };
    let one_line: String = what.split_whitespace().collect::<Vec<_>>().join(" ");
    let shown: String = one_line.chars().take(80).collect();
    let more = if one_line.chars().count() > 80 { "..." } else { "" };
    format!("{tool}: {shown}{more}")
}

/// The text a finished tool result contributes to a background report: a command's stdout and
/// stderr, nothing for a tool whose result carries no output.
pub(super) fn background_output_text(value: &serde_json::Value) -> String {
    let part = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let (stdout, stderr) = (part("stdout"), part("stderr"));
    match (stdout.is_empty(), stderr.is_empty()) {
        (_, true) => stdout,
        (true, false) => stderr,
        (false, false) => format!("{stdout}\n{stderr}"),
    }
}

impl AcpServer {
    /// Starts a `shell_exec`, `script_exec` or `code_exec` call that asked for `background: true`
    /// as a task of the session: checks the limit and the permissions once, registers the task
    /// (so `/task` lists and cancels it), and returns at once with its id. The run's result is added
    /// to the conversation when it ends, by [`Self::spawn_background_exec`].
    pub(super) async fn start_background_exec(
        state: &ServerState,
        session_id: &DriftSessionId,
        ask: Option<&AskResolution<'_>>,
        code: Option<&crate::code_exec::CallContext>,
        tc: &ToolCall,
    ) -> ToolResult {
        let err = |msg: String| ToolResult {
            name: tc.name.clone(),
            content: serde_json::json!({ "error": msg }),
            is_error: true,
            id: tc.id.clone(),
        };
        let running = state
            .session_manager
            .list_background_tasks(session_id)
            .await
            .iter()
            .filter(|t| t.status == drift_core::BackgroundTaskStatus::Running)
            .count();
        if let Some(reason) =
            crate::background_exec::refusal(running, state.config.resolved_max_background_tasks())
        {
            return err(reason);
        }
        let emitter = match crate::emitter::options(&tc.name, &tc.arguments) {
            Ok(options) => options,
            Err(msg) => return err(msg),
        };
        let arguments = crate::background_exec::without_background_flag(&tc.arguments);
        // `code_exec` is not a registry tool, so there is nothing to look up for it; what it does
        // is checked call by call as it runs. The others are checked here, once.
        let permissions = if tc.name == drift_tools::CODE_EXEC_TOOL_NAME {
            None
        } else {
            let plain = ToolCall { arguments: arguments.clone(), ..tc.clone() };
            match Self::launch_permissions(state, session_id, ask, &plain).await {
                Ok(p) => p,
                Err(msg) => return err(msg),
            }
        };
        let script_ctx = if tc.name == drift_tools::CODE_EXEC_TOOL_NAME {
            let Some(code) = code else {
                return err("code_exec is not available here".to_string());
            };
            Some(code.clone())
        } else {
            None
        };

        let description = background_description(&tc.name, &arguments);
        let (task_id, cancel_token, progress) = state
            .session_manager
            .register_background_task(session_id, &tc.name, description.clone())
            .await;
        if let Some(options) = emitter {
            if let Some(path) = Self::emitter_record(state, session_id).await {
                crate::emitter::record::add(&path, &task_id, &description);
            }
            Self::spawn_emitter(
                EmitterRun {
                    state: state.clone(),
                    session_id: session_id.clone(),
                    task_id: task_id.clone(),
                    progress,
                },
                tc.name.clone(),
                arguments,
                permissions,
                script_ctx,
                options,
                cancel_token,
            );
            return ToolResult {
                name: tc.name.clone(),
                content: serde_json::json!({
                    "status": "started",
                    "task_id": task_id,
                    "note": "What it prints is added to the conversation while it runs, and a last \
                             message says why it ended. Do not wait or poll for it: go on, or end \
                             your turn. Stop it with task_stop."
                }),
                is_error: false,
                id: tc.id.clone(),
            };
        }
        Self::spawn_background_exec(
            state.clone(),
            session_id.clone(),
            tc.name.clone(),
            arguments,
            permissions,
            script_ctx,
            task_id.clone(),
            cancel_token,
        );
        ToolResult {
            name: tc.name.clone(),
            content: serde_json::json!({
                "status": "started",
                "task_id": task_id,
                "note": "Running in the background; stop it with task_stop (the user: /task cancel). \
                         Its result is added to the conversation when it finishes."
            }),
            is_error: false,
            id: tc.id.clone(),
        }
    }

    /// Runs one background exec task to its end and reports it: the tool runs on the blocking pool
    /// (a cancel drops it, which stops the command or script through the cancel flag), the result
    /// is added to the conversation with the tail of its output, a follow-up turn is started, and
    /// every client watching the session is told.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_background_exec(
        state: ServerState,
        session_id: DriftSessionId,
        tool: String,
        arguments: serde_json::Value,
        permissions: Option<PermissionSet>,
        script_ctx: Option<crate::code_exec::CallContext>,
        task_id: String,
        cancel_token: tokio_util::sync::CancellationToken,
    ) {
        crate::log_writer::spawn(async move {
            let began = std::time::Instant::now();
            let timeout = background_timeout(&arguments);
            let run = Self::run_background_exec(
                &state,
                &session_id,
                &tool,
                arguments,
                permissions,
                script_ctx,
                timeout,
            );
            let outcome_and_output = tokio::select! {
                result = run => result,
                _ = cancel_token.cancelled() => {
                    (crate::background_exec::Outcome::Cancelled, String::new())
                }
            };
            let (outcome, output) = outcome_and_output;
            let seconds = began.elapsed().as_secs_f64();

            let output_path = Self::keep_full_output(&state, &session_id, &task_id, &output).await;
            let summary = crate::background_exec::report(
                &task_id,
                &tool,
                &outcome,
                seconds,
                &output,
                output_path.as_deref(),
            );
            let status = match &outcome {
                crate::background_exec::Outcome::Finished { .. } => {
                    drift_core::BackgroundTaskStatus::Completed
                }
                crate::background_exec::Outcome::Failed { .. } => {
                    drift_core::BackgroundTaskStatus::Failed
                }
                crate::background_exec::Outcome::Cancelled => {
                    drift_core::BackgroundTaskStatus::Cancelled
                }
            };
            state
                .session_manager
                .complete_background_task(&session_id, &task_id, status, Some(summary.clone()))
                .await;
            // A cancelled task was removed from the table by the cancel itself, and its caller
            // already knows: there is nothing to report.
            if matches!(outcome, crate::background_exec::Outcome::Cancelled) {
                return;
            }
            if let Err(e) = state
                .session_manager
                .add_background_report(
                    &session_id,
                    Message::User(format!("[background task {task_id}] {summary}").into()),
                )
                .await
            {
                tracing::warn!(
                    "{tool}: failed to append background task report for session {}: {}",
                    session_id.0,
                    e
                );
            } else {
                Self::spawn_followup_turn(state.clone(), session_id.clone(), Duration::ZERO);
            }
            for connection in state.connections.fanout(&session_id.0).await {
                let notification = SessionNotification::new(
                    SessionId::new(session_id.0.clone()),
                    SessionUpdate::AgentThoughtChunk(ContentChunk::new(create_text_content_block(
                        summary.clone(),
                    ))),
                );
                let _ = connection.send_notification(notification);
            }
        });
    }

    /// Runs the tool for a background task and returns how it ended and what it printed.
    pub(super) async fn run_background_exec(
        state: &ServerState,
        session_id: &DriftSessionId,
        tool: &str,
        arguments: serde_json::Value,
        permissions: Option<PermissionSet>,
        script_ctx: Option<crate::code_exec::CallContext>,
        timeout: Duration,
    ) -> (crate::background_exec::Outcome, String) {
        use crate::background_exec::Outcome;
        if tool == drift_tools::CODE_EXEC_TOOL_NAME {
            let Some(ctx) = script_ctx else {
                return (Outcome::Failed { error: "no script context".into() }, String::new());
            };
            let source = arguments.get("source").and_then(|v| v.as_str()).unwrap_or_default();
            let names = Self::script_callable_tools(state).await;
            let ran = crate::code_exec::run_within(&ctx, source, &names, timeout, None).await;
            return match ran {
                Ok(out) => {
                    let detail = serde_json::json!({ "tool_calls": out.tool_calls });
                    let mut text = out.text;
                    if let Some(v) = out.value {
                        text.push_str(&format!("\nreturned: {v}"));
                    }
                    (Outcome::Finished { detail }, text)
                }
                Err(e) => (Outcome::Failed { error: e }, String::new()),
            };
        }
        let registry = Arc::clone(&state.tool_registry);
        let ctx = Self::make_session_context(state, session_id).await;
        let tool_name = tool.to_string();
        let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _raise = drift_tools::cancel::RaiseOnDrop(abandoned.clone());
        let job = crate::log_writer::spawn_blocking(move || {
            let _scope = drift_tools::cancel::enter(abandoned);
            registry.execute_checked_with(&tool_name, &arguments, permissions.as_ref(), &ctx)
        });
        match job.await {
            Ok(Ok(value)) => {
                let output = background_output_text(&value);
                (Outcome::Finished { detail: value }, output)
            }
            Ok(Err(e)) => (Outcome::Failed { error: e.to_string() }, String::new()),
            Err(join) => {
                (Outcome::Failed { error: format!("task panicked: {join}") }, String::new())
            }
        }
    }

    /// Writes a run's full output to the session's outputs directory when it is longer than the
    /// report keeps, and returns the path. `None` when it all fits or could not be written.
    pub(super) async fn keep_full_output(
        state: &ServerState,
        session_id: &DriftSessionId,
        task_id: &str,
        output: &str,
    ) -> Option<String> {
        if output.len() <= crate::background_exec::OUTPUT_TAIL_BYTES {
            return None;
        }
        let dir =
            state.session_manager.session_outputs_dir(session_id).await.unwrap_or_else(|| {
                std::env::temp_dir().join("drift").join("outputs").join(&session_id.0)
            });
        let path = dir.join(format!("{task_id}.txt"));
        match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, output)) {
            Ok(()) => Some(path.display().to_string()),
            Err(e) => {
                tracing::warn!("could not keep the full output of {task_id}: {e}");
                None
            }
        }
    }

    /// Spawns the background task that actually runs a `web_crawl` special
    /// tool call: the crawl runs on a blocking thread via the same
    /// permission-checked `execute_checked_with` path a synchronous tool call
    /// would have gone through. `effective_permissions` is the set already
    /// resolved by the caller (`execute_special_tool`) — via the same
    /// ask/session-overlay flow normal tool calls use in `PermissionMode::Ask`,
    /// or the static base policy otherwise — so this call is authorized
    /// against exactly what was granted, not re-derived from the static
    /// policy alone. Running just off the turn's critical path means it
    /// isn't subject to the per-tool timeout and doesn't block the client.
    ///
    /// Cancellation via `/task cancel` is best-effort, not mid-page:
    /// `tokio::select!` races the crawl's `JoinHandle` against
    /// `cancel_token.cancelled()`, so cancelling stops *waiting* for the
    /// crawl but does not interrupt whatever HTTP request or file write is
    /// already in progress inside the `spawn_blocking` closure — that
    /// closure keeps running to completion in the background (its result is
    /// simply discarded). Tighter cancellation (interrupting between pages)
    /// would require threading the `CancellationToken` into
    /// `WebCrawlTool::execute`'s loop itself; out of scope for this
    /// iteration.
    ///
    /// On completion (success, failure, or cancellation), the task's status
    /// is recorded via `complete_background_task`, a one-line summary is
    /// silently appended to the session's message history as a new
    /// `Message::User` (Option A: no automatic re-trigger of
    /// `run_tool_calling_loop` — the model sees the outcome on its next
    /// actual turn), and a lightweight `AgentThoughtChunk` notification is
    /// sent immediately over the live connection (if any) so a human
    /// watching the client UI sees completion in real time.
    ///
    /// `progress` is the [`drift_core::ProgressHandle`] returned alongside
    /// `task_id`/`cancel_token` by `register_background_task`: the write side
    /// of a shared `RwLock` cell, not a channel. It's wrapped in a plain
    /// closure and passed to `execute_checked_with_progress`, which the crawl
    /// (running synchronously on the blocking thread below) calls directly
    /// after each page to report live fetched/pending/failed/skipped counts
    /// -- `/task` reads the same cell to render them while the crawl is
    /// still running.
    pub(super) fn spawn_web_crawl(
        state: ServerState,
        session_id: DriftSessionId,
        tool_args: serde_json::Value,
        effective_permissions: Option<PermissionSet>,
        task_id: String,
        cancel_token: tokio_util::sync::CancellationToken,
        progress: drift_core::ProgressHandle,
    ) {
        crate::log_writer::spawn(async move {
            let registry = Arc::clone(&state.tool_registry);
            let ctx = Self::make_session_context(&state, &session_id).await;

            let crawl_args = tool_args.clone();
            let crawl = crate::log_writer::spawn_blocking(move || {
                let report: &(dyn Fn(serde_json::Value) + Send + Sync) =
                    &|value| *progress.write().unwrap() = Some(value);
                registry.execute_checked_with_progress(
                    drift_tools::WEB_CRAWL_TOOL_NAME,
                    &crawl_args,
                    effective_permissions.as_ref(),
                    &ctx,
                    Some(report),
                )
            });

            let outcome: Result<serde_json::Value, String> = tokio::select! {
                result = crawl => match result {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(join_err) => Err(format!("crawl task panicked: {join_err}")),
                },
                _ = cancel_token.cancelled() => Err("cancelled by /task cancel".to_string()),
            };

            let (status, summary) = match &outcome {
                Ok(value) => (
                    drift_core::BackgroundTaskStatus::Completed,
                    format!(
                        "web_crawl [{task_id}] finished: {} pages fetched, {} failed, {} skipped -> {}",
                        value.get("pages_fetched").cloned().unwrap_or_default(),
                        value.get("pages_failed").cloned().unwrap_or_default(),
                        value.get("pages_skipped").cloned().unwrap_or_default(),
                        value.get("destination").cloned().unwrap_or_default(),
                    ),
                ),
                Err(e) if e.starts_with("cancelled") => (
                    drift_core::BackgroundTaskStatus::Cancelled,
                    format!("web_crawl [{task_id}] cancelled."),
                ),
                Err(e) => (
                    drift_core::BackgroundTaskStatus::Failed,
                    format!("web_crawl [{task_id}] failed: {e}"),
                ),
            };

            state
                .session_manager
                .complete_background_task(&session_id, &task_id, status, Some(summary.clone()))
                .await;

            // Append the summary to history, then launch a follow-up turn
            // so the model actually sees and acts on it -- rather than only
            // silently recording it for whenever a human happens to prompt
            // the session next (see `spawn_followup_turn`'s doc for the
            // safety pattern: it waits for the turn guard and yields
            // entirely if a real prompt is already queued behind it).
            if let Err(e) = state
                .session_manager
                .add_background_report(
                    &session_id,
                    Message::User(format!("[background task {task_id}] {summary}").into()),
                )
                .await
            {
                tracing::warn!(
                    "web_crawl: failed to append background task summary for session {}: {}",
                    session_id.0,
                    e
                );
            } else {
                Self::spawn_followup_turn(state.clone(), session_id.clone(), Duration::ZERO);
            }

            // Lightweight, immediate notification for every client
            // currently watching this session — independent of
            // whether/when the model is next queried.
            for connection in state.connections.fanout(&session_id.0).await {
                let notification = SessionNotification::new(
                    SessionId::new(session_id.0.clone()),
                    SessionUpdate::AgentThoughtChunk(ContentChunk::new(create_text_content_block(
                        summary.clone(),
                    ))),
                );
                let _ = connection.send_notification(notification);
            }
        });
    }

    /// The file that lists the running emitters of a session. `None` without persistence.
    async fn emitter_record(
        state: &ServerState,
        session_id: &DriftSessionId,
    ) -> Option<std::path::PathBuf> {
        let log = state.session_manager.session_log_path(session_id).await?;
        Some(log.with_file_name("emitters.json"))
    }

    fn spawn_emitter(
        run: EmitterRun,
        tool: String,
        arguments: serde_json::Value,
        permissions: Option<PermissionSet>,
        script_ctx: Option<crate::code_exec::CallContext>,
        options: crate::emitter::Options,
        cancel_token: tokio_util::sync::CancellationToken,
    ) {
        crate::log_writer::spawn(async move {
            use crate::emitter::{End, Exit};
            let began = std::time::Instant::now();
            let (tx, rx) = tokio::sync::mpsc::channel(1024);
            let program = Self::run_emitting(&run, &tool, arguments, permissions, script_ctx, tx);
            let ended = crate::emitter::pump(rx, program, &options, &cancel_token, &run).await;
            if ended.end == End::Cancelled {
                // By the user, the model, or a session or process that ends; the first two are off
                // the record already, and of the others the model is told when it is asked again.
                return;
            }
            let file = Self::keep_full_output(
                &run.state,
                &run.session_id,
                &format!("{}-last", run.task_id),
                &ended.rest.text(),
            )
            .await;
            let Some(text) = crate::emitter::last_message(
                &run.task_id,
                &ended,
                options.until.as_ref(),
                began.elapsed(),
                file.as_deref(),
            ) else {
                return;
            };
            if let Some(path) = Self::emitter_record(&run.state, &run.session_id).await {
                crate::emitter::record::remove(&path, &run.task_id);
            }
            let failed = matches!(&ended.end, End::Exited(Exit::Failed(_)))
                || matches!(&ended.end, End::Exited(Exit::Finished { code: Some(c), .. }) if *c != 0);
            let status = if failed {
                drift_core::BackgroundTaskStatus::Failed
            } else {
                drift_core::BackgroundTaskStatus::Completed
            };
            let summary = text.lines().next().unwrap_or_default().to_string();
            run.state
                .session_manager
                .complete_background_task(&run.session_id, &run.task_id, status, Some(summary))
                .await;
            run.report(text).await;
        });
    }

    /// Runs the tool of an emitter, giving what it prints to `lines`. Dropping the future stops it.
    async fn run_emitting(
        run: &EmitterRun,
        tool: &str,
        arguments: serde_json::Value,
        permissions: Option<PermissionSet>,
        script_ctx: Option<crate::code_exec::CallContext>,
        lines: tokio::sync::mpsc::Sender<String>,
    ) -> crate::emitter::Exit {
        use crate::emitter::Exit;
        let state = &run.state;
        if tool == drift_tools::CODE_EXEC_TOOL_NAME {
            let Some(ctx) = script_ctx else { return Exit::Failed("no script context".into()) };
            let source = arguments.get("source").and_then(|v| v.as_str()).unwrap_or_default();
            let names = Self::script_callable_tools(state).await;
            // The emitter's own time limit is the only one.
            let budget = Duration::from_secs(10 * 365 * 24 * 3600);
            return match crate::code_exec::run_within(&ctx, source, &names, budget, Some(lines))
                .await
            {
                Ok(out) => Exit::Finished {
                    code: None,
                    note: out.value.map(|v| format!("returned: {v}")).unwrap_or_default(),
                },
                Err(e) => Exit::Failed(e),
            };
        }
        let registry = Arc::clone(&state.tool_registry);
        let ctx = Self::make_session_context(state, &run.session_id).await;
        let tool = tool.to_string();
        let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _raise = drift_tools::cancel::RaiseOnDrop(abandoned.clone());
        let job = crate::log_writer::spawn_blocking(move || {
            let _scope = drift_tools::cancel::enter(abandoned);
            let sink = |line: serde_json::Value| {
                if let serde_json::Value::String(line) = line {
                    let _ = lines.blocking_send(line); // closed: the emitter is over
                }
            };
            registry.execute_checked_with_progress(
                &tool,
                &arguments,
                permissions.as_ref(),
                &ctx,
                Some(&sink),
            )
        });
        match job.await {
            Ok(Ok(value)) => Exit::Finished {
                code: value.get("exit_code").and_then(|v| v.as_i64()),
                note: value.get("stderr").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            },
            Ok(Err(e)) => Exit::Failed(e.to_string()),
            Err(join) => Exit::Failed(format!("task panicked: {join}")),
        }
    }

    /// Stops a task for the model. A source the user started with `/input` is the user's.
    pub(super) async fn stop_task(
        state: &ServerState,
        session_id: &DriftSessionId,
        task_id: &str,
    ) -> Result<(), String> {
        let tasks = state.session_manager.list_background_tasks(session_id).await;
        let mine = |t: &&drift_core::BackgroundTaskInfo| {
            t.status == drift_core::BackgroundTaskStatus::Running
                && t.kind != crate::input_source::INPUT_TASK_KIND
        };
        if !tasks.iter().filter(mine).any(|t| t.id == task_id) {
            let running: Vec<&str> = tasks.iter().filter(mine).map(|t| t.id.as_str()).collect();
            return Err(if running.is_empty() {
                format!("{task_id} is not running; no task of this session is")
            } else {
                format!("{task_id} is not running; running are {}", running.join(", "))
            });
        }
        Self::cancel_task(state, session_id, task_id).await.map_err(|e| e.to_string())
    }

    /// `/task cancel`: stops the task and leaves a note for the model, which would otherwise go on
    /// waiting for it. The note wakes nobody.
    pub(crate) async fn cancel_task_for_user(
        state: &ServerState,
        session_id: &DriftSessionId,
        task_id: &str,
    ) -> Result<(), drift_core::CoreError> {
        let started_by_model = state
            .session_manager
            .list_background_tasks(session_id)
            .await
            .iter()
            .any(|t| t.id == task_id && t.kind != crate::input_source::INPUT_TASK_KIND);
        Self::cancel_task(state, session_id, task_id).await?;
        if started_by_model {
            let note = format!(
                "[background task {task_id}] stopped by the user. Nothing more will come from it. \
                 Do not start it again unless the user asks."
            );
            if let Err(e) =
                state.session_manager.add_message(session_id, Message::User(note.into())).await
            {
                tracing::warn!("session {}: no note about {task_id}: {e}", session_id.0);
            }
        }
        Ok(())
    }

    async fn cancel_task(
        state: &ServerState,
        session_id: &DriftSessionId,
        task_id: &str,
    ) -> Result<(), drift_core::CoreError> {
        state.session_manager.cancel_background_task(session_id, task_id).await?;
        if let Some(path) = Self::emitter_record(state, session_id).await {
            crate::emitter::record::remove(&path, task_id);
        }
        Ok(())
    }

    /// Tells the model, at the start of a turn, of emitters that ended with their process or with
    /// the session, which nobody could report then.
    pub(super) async fn report_lost_emitters(state: &ServerState, session_id: &DriftSessionId) {
        let Some(path) = Self::emitter_record(state, session_id).await else { return };
        if !path.exists() {
            return;
        }
        let running: Vec<String> = state
            .session_manager
            .list_background_tasks(session_id)
            .await
            .into_iter()
            .filter(|t| t.status == drift_core::BackgroundTaskStatus::Running)
            .map(|t| t.id)
            .collect();
        let lost = crate::emitter::record::take_lost(&path, &running);
        if lost.is_empty() {
            return;
        }
        let list: String =
            lost.iter().map(|e| format!("\n- {} ({})", e.task_id, e.description)).collect();
        let note = format!(
            "[background tasks] drift or this session was restarted, which stopped these emitters; \
             what they would have sent since is missing:{list}\nStart again those that are still \
             needed. This note is from drift, not from the user."
        );
        if let Err(e) =
            state.session_manager.add_message(session_id, Message::User(note.into())).await
        {
            tracing::warn!("session {}: no note about lost emitters: {e}", session_id.0);
        }
    }
}

/// An emitter and the session it reports to.
struct EmitterRun {
    state: ServerState,
    session_id: DriftSessionId,
    task_id: String,
    progress: drift_core::ProgressHandle,
}

impl EmitterRun {
    /// Adds `text` to the conversation, wakes the model if it is idle, and shows it to the clients.
    async fn report(&self, text: String) {
        let (state, session_id) = (&self.state, &self.session_id);
        if let Err(e) = state
            .session_manager
            .add_background_report(session_id, Message::User(text.clone().into()))
            .await
        {
            tracing::warn!("{}: no message for session {}: {e}", self.task_id, session_id.0);
            return;
        }
        AcpServer::spawn_followup_turn(state.clone(), session_id.clone(), Duration::ZERO);
        for connection in state.connections.fanout(&session_id.0).await {
            let _ = connection.send_notification(SessionNotification::new(
                SessionId::new(session_id.0.clone()),
                SessionUpdate::AgentThoughtChunk(ContentChunk::new(create_text_content_block(
                    text.clone(),
                ))),
            ));
        }
    }
}

#[async_trait::async_trait]
impl crate::emitter::EmitterHost for EmitterRun {
    async fn unseen(&self) -> bool {
        self.state.session_manager.has_pending_followup(&self.session_id)
    }

    async fn send(&self, number: u64, pending: crate::emitter::Pending) {
        let file = AcpServer::keep_full_output(
            &self.state,
            &self.session_id,
            &format!("{}-{number}", self.task_id),
            &pending.text(),
        )
        .await;
        *self.progress.write().unwrap_or_else(|p| p.into_inner()) =
            Some(serde_json::json!({ "messages": number }));
        self.report(crate::emitter::message(&self.task_id, number, &pending, file.as_deref()))
            .await;
    }
}
