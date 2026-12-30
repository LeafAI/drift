//! Tools the server answers itself instead of the registry.

use super::*;
use crate::prompt_mode::PromptMode;

impl AcpServer {
    /// Parses a `plan` tool-call argument object into a `PlanOp`. Returns a
    /// human-readable error for unknown ops, missing required ids, or invalid
    /// status strings.
    pub(super) fn parse_plan_op(
        args: &serde_json::Value,
    ) -> Result<drift_core::plan::PlanOp, String> {
        use drift_core::plan::{PlanItemStatus, PlanOp};
        let op = args.get("op").and_then(|v| v.as_str()).ok_or("missing 'op'")?;
        let parse_status = |args: &serde_json::Value| -> Result<Option<PlanItemStatus>, String> {
            match args.get("status").and_then(|v| v.as_str()) {
                None => Ok(None),
                Some("open") => Ok(Some(PlanItemStatus::Open)),
                Some("in_progress") => Ok(Some(PlanItemStatus::InProgress)),
                Some("closed") => Ok(Some(PlanItemStatus::Closed)),
                Some(other) => Err(format!("invalid status '{other}'")),
            }
        };
        let id =
            |args: &serde_json::Value| args.get("id").and_then(|v| v.as_u64()).map(|n| n as u32);
        let order = args.get("order").and_then(|v| v.as_u64()).map(|n| n as u32);
        let content = args.get("content").and_then(|v| v.as_str()).map(|s| s.to_string());
        match op {
            "add" => {
                let content = content.ok_or("'add' requires 'content'")?;
                Ok(PlanOp::Add { content, order })
            }
            "update" => {
                let id = id(args).ok_or("'update' requires 'id'")?;
                Ok(PlanOp::Update { id, content, order, status: parse_status(args)? })
            }
            "close" => {
                let id = id(args).ok_or("'close' requires 'id'")?;
                Ok(PlanOp::Close { id })
            }
            "list" => Ok(PlanOp::List),
            other => Err(format!("unknown op '{other}'")),
        }
    }

    pub(super) async fn execute_special_tool(
        state: &ServerState,
        session_id: &DriftSessionId,
        user_prompter: &Option<Arc<dyn drift_tools::UserPrompter>>,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
        ask: Option<&AskResolution<'_>>,
        code: Option<&crate::code_exec::CallContext>,
        tc: &ToolCall,
    ) -> ToolResult {
        let err_result = |msg: String| ToolResult {
            name: tc.name.clone(),
            content: serde_json::json!({ "error": msg }),
            is_error: true,
            id: tc.id.clone(),
        };
        // A supervisor's policy can forbid a tool outright. This is the point the tool RUNS, so
        // it holds however the model came to name it: hiding it from the tool list would not,
        // because the loop dispatches special tools by name straight from the model's reply.
        if let Some(refusal) = Self::policy_refusal(state, &tc.name) {
            return err_result(refusal);
        }
        if crate::background_exec::wants_background(&tc.name, &tc.arguments) {
            return Self::start_background_exec(state, session_id, ask, code, tc).await;
        }
        match tc.name.as_str() {
            n if n == drift_tools::USE_TOOL_NAME => {
                let answer = Self::answer_use_tool(state, session_id, &tc.arguments).await;
                let is_error = answer.is_err();
                ToolResult {
                    name: tc.name.clone(),
                    content: answer.unwrap_or_else(|error| error),
                    is_error,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::CODE_EXEC_TOOL_NAME => {
                let Some(code) = code else {
                    return err_result("code_exec is not available here".to_string());
                };
                let Some(source) = tc.arguments.get("source").and_then(|v| v.as_str()) else {
                    return err_result("code_exec needs a `source` string".to_string());
                };
                let tool_names = Self::script_callable_tools(state).await;
                // The script's calls are reported as nested under this one. Without an id of its
                // own the call is known by its name, as `acp_tool_call_id` does for any call.
                let mut code = code.clone();
                code.parent_tool_call_id = Some(
                    tc.id.clone().unwrap_or_else(|| drift_tools::CODE_EXEC_TOOL_NAME.to_string()),
                );
                crate::code_exec::into_result(
                    tc,
                    crate::code_exec::run_within(
                        &code,
                        source,
                        &tool_names,
                        crate::code_exec::foreground_budget(&tc.arguments),
                        None,
                    )
                    .await,
                )
            }
            n if n == drift_tools::COMPACT_TOOL_NAME => {
                let keep = std::cmp::max(2, state.compaction.keep_recent_messages);
                match Self::compact_once(state, session_id, keep, usage_sink).await {
                    Ok(0) => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({
                            "summarized": 0,
                            "note": "nothing to compact"
                        }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Ok(n) => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({ "summarized": n, "kept_recent": keep }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(e) => err_result(e.to_string()),
                }
            }
            n if n == drift_tools::PLAN_TOOL_NAME => {
                let op = match Self::parse_plan_op(&tc.arguments) {
                    Ok(op) => op,
                    Err(e) => return err_result(e),
                };
                match state.session_manager.apply_plan_op(session_id, op).await {
                    // `add`/`update`/`close` only ever touch one item — echo
                    // back just that item (full content/status included) so
                    // the model isn't handed the entire plan on every single
                    // mutation. `list` is a genuine read of everything, so it
                    // keeps returning the full sorted plan.
                    Ok(drift_core::plan::PlanOpResult::Item(item)) => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({ "item": item }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Ok(drift_core::plan::PlanOpResult::List(plan)) => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({ "plan": plan }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(e) => err_result(e.to_string()),
                }
            }
            n if n == drift_tools::ASK_USER_TOOL_NAME => {
                let question =
                    tc.arguments.get("question").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let options: Vec<String> = tc
                    .arguments
                    .get("options")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();
                if options.len() < 2 || options.len() > 4 {
                    return err_result("ask_user requires 2-4 string options".to_string());
                }
                match user_prompter {
                    Some(p) => match p.ask_question(&question, &options).await {
                        Some(answer) => ToolResult {
                            name: tc.name.clone(),
                            content: serde_json::json!({
                                "answer": answer.label,
                                "extra": answer.extra
                            }),
                            is_error: false,
                            id: tc.id.clone(),
                        },
                        None => ToolResult {
                            name: tc.name.clone(),
                            content: serde_json::json!({
                                "answer": null,
                                "note": "user cancelled or did not answer; proceed with best judgment"
                            }),
                            is_error: false,
                            id: tc.id.clone(),
                        },
                    },
                    None => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({
                            "answer": null,
                            "note": "no interactive user available; proceed with best judgment"
                        }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                }
            }
            n if n == drift_tools::SCHEDULE_WAKEUP_TOOL_NAME => {
                match Self::parse_schedule_wakeup(&tc.arguments) {
                    Ok(mut req) => {
                        // Dedup recurring chains: a model driving an
                        // autonomous loop tends to re-call schedule_wakeup
                        // every turn. A recurring request for this session
                        // with the same interval as an already-running chain
                        // merges into it -- its prompt is unioned into the
                        // chain's shared prompt list (skipped if identical)
                        // -- instead of stacking a parallel infinite chain
                        // that would multiply wakeups.
                        if req.recurring {
                            let mut active = state.active_wakeups.lock().await;
                            let chains = active.entry(session_id.0.clone()).or_default();
                            chains.retain(|c| !c.cancel_token.is_cancelled());
                            if let Some(existing) = chains
                                .iter()
                                .find(|c| same_wakeup_interval(c.delay_seconds, req.delay_seconds))
                            {
                                let merged = {
                                    let mut prompts =
                                        existing.prompts.write().unwrap_or_else(|p| p.into_inner());
                                    if !prompts.contains(&req.prompt) {
                                        prompts.push(req.prompt.clone());
                                    }
                                    prompts.len()
                                };
                                return ToolResult {
                                    name: tc.name.clone(),
                                    content: serde_json::json!({
                                        "scheduled": true,
                                        "merged_into_existing": true,
                                        "delay_seconds": existing.delay_seconds,
                                        "task_id": existing.task_id,
                                        "merged_prompt_count": merged,
                                        "note": "A recurring wakeup with this interval is already \
                                            running for this session; your prompt was merged into \
                                            it instead of scheduling a duplicate chain. Cancel \
                                            with /task cancel <task_id>.",
                                    }),
                                    is_error: false,
                                    id: tc.id.clone(),
                                };
                            }
                        }

                        let description = format!(
                            "wakeup in {}s ({}): {}",
                            req.delay_seconds,
                            if req.recurring { "recurring" } else { "once" },
                            req.reason,
                        );
                        let (task_id, cancel_token, progress) = state
                            .session_manager
                            .register_background_task(session_id, "schedule_wakeup", description)
                            .await;
                        if req.recurring {
                            let prompts =
                                Arc::new(std::sync::RwLock::new(vec![req.prompt.clone()]));
                            req.shared_prompts = Some(Arc::clone(&prompts));
                            state
                                .active_wakeups
                                .lock()
                                .await
                                .entry(session_id.0.clone())
                                .or_default()
                                .push(ActiveRecurringWakeup {
                                    task_id: task_id.clone(),
                                    delay_seconds: req.delay_seconds,
                                    prompts,
                                    cancel_token: cancel_token.clone(),
                                });
                        }
                        Self::spawn_scheduled_wakeup(
                            state.clone(),
                            session_id.clone(),
                            req.clone(),
                            Some(WakeupTaskRegistration {
                                task_id: task_id.clone(),
                                cancel_token,
                                progress,
                            }),
                        );
                        ToolResult {
                            name: tc.name.clone(),
                            content: serde_json::json!({
                                "scheduled": true,
                                "delay_seconds": req.delay_seconds,
                                "reason": req.reason,
                                "recurring": req.recurring,
                                "task_id": task_id,
                                "note": "Listed under /task; cancel with /task cancel <task_id>.",
                            }),
                            is_error: false,
                            id: tc.id.clone(),
                        }
                    }
                    Err(e) => err_result(e),
                }
            }
            n if n == drift_tools::WEB_CRAWL_TOOL_NAME => {
                // Unlike normal tool calls, `web_crawl` is intercepted here
                // and never passes through `execute_tool_calls_inner`'s own
                // gap-resolution path. In `PermissionMode::Ask` with a live
                // prompter, resolve its permissions the same way a normal
                // tool call's gaps would be resolved — via
                // `session/request_permission` — so an interactively granted
                // permission actually takes effect; otherwise (enforce mode,
                // or ask mode without a live connection) fall through to
                // `None`, deferring to `execute_checked_with`'s own registry
                // policy + bypass semantics inside `spawn_web_crawl`, exactly
                // as a normal tool call would be checked outside ask mode.
                let effective_permissions = if let Some(ask) = ask {
                    let special_ctx = Self::make_session_context(state, session_id).await;
                    let required = state.tool_registry.required_permissions(
                        &tc.name,
                        &tc.arguments,
                        &special_ctx,
                    );
                    let mut eff = PermissionSet::new();
                    for perm in &required {
                        let call = PromptedCall {
                            id: tc.id.clone(),
                            name: tc.name.clone(),
                            input: tc.arguments.clone(),
                        };
                        match drift_tools::resolve_permission_with_mode(
                            ask.base,
                            ask.overlay.as_ref(),
                            ask.prompter,
                            &call,
                            perm,
                            ask.plan_mode,
                        )
                        .await
                        {
                            ResolvedPermission::Allow => eff.allow(perm.to_pattern_string()),
                            ResolvedPermission::Deny { reason, always } => {
                                return err_result(permission_denied_message(
                                    &tc.name,
                                    reason.as_deref(),
                                    always,
                                ));
                            }
                        }
                    }
                    Some(eff)
                } else if state
                    .permissions
                    .effective_mode(&session_id.0)
                    .await
                    .skips_permission_checks()
                {
                    // `ask` is `None` here for two different reasons: plain
                    // `enforce` mode (no live prompter at all, in which case
                    // falling through to `execute_checked_with_progress`'s
                    // own registry-static policy inside `spawn_web_crawl` is
                    // correct and intentional) and a session whose
                    // *effective* mode is `bypass` (in which case that same
                    // fallback would wrongly enforce against a policy that
                    // predates any later `session/set_mode` switch). An
                    // explicit allow-everything set distinguishes the two.
                    Some(PermissionSet::from_allowed_patterns(["*"]))
                } else {
                    None
                };

                let description = format!(
                    "crawling {} -> {}",
                    tc.arguments.get("url").and_then(|v| v.as_str()).unwrap_or("?"),
                    tc.arguments.get("destination").and_then(|v| v.as_str()).unwrap_or("?"),
                );
                let (task_id, cancel_token, progress) = state
                    .session_manager
                    .register_background_task(session_id, "web_crawl", description)
                    .await;
                Self::spawn_web_crawl(
                    state.clone(),
                    session_id.clone(),
                    tc.arguments.clone(),
                    effective_permissions,
                    task_id.clone(),
                    cancel_token,
                    progress,
                );
                ToolResult {
                    name: tc.name.clone(),
                    content: serde_json::json!({
                        "status": "started",
                        "task_id": task_id,
                        "note": "Crawling in the background; use /task to check progress. \
                                 Results will be added to the conversation when it finishes."
                    }),
                    is_error: false,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::SESSION_INFO_UPDATE_TOOL_NAME => {
                let title = tc.arguments.get("title").and_then(|v| v.as_str());
                let Some(title) = title else {
                    // Nothing to update -- every field is optional, but an
                    // empty call is still a no-op the model should learn
                    // from rather than silently succeed at doing nothing.
                    return err_result(
                        "session_info_update requires at least one field (e.g. 'title')"
                            .to_string(),
                    );
                };
                if let Err(e) =
                    state.session_manager.set_session_title(session_id, title.to_string()).await
                {
                    tracing::warn!(
                        "Failed to persist session title for session {}: {}",
                        session_id.0,
                        e
                    );
                }
                send_session_info_update(session_id, title, usage_sink);
                ToolResult {
                    name: tc.name.clone(),
                    content: serde_json::json!({ "updated": ["title"] }),
                    is_error: false,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::DELEGATE_TOOL_NAME => {
                let prompt = tc.arguments.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
                if prompt.trim().is_empty() {
                    return err_result("delegate requires a non-empty 'prompt'".to_string());
                }
                let provider_name =
                    tc.arguments.get("provider").and_then(|v| v.as_str()).map(str::to_string);

                // Resolves this delegation's own permission mode BEFORE
                // creating the sub-session, so a bad explicit override is
                // rejected up front rather than after already having
                // spawned it. An explicit `permission_mode` argument wins;
                // omitted, the delegation inherits the PARENT session's own
                // effective mode (its `session/set_mode`/`/mode` override,
                // or the server default if it never set one) -- without
                // this, a delegation created from a session already running
                // in `bypass`/`auto_approve`/`plan` would silently fall back
                // to the server's own configured default (typically
                // `enforce`), denying tool calls the parent session would
                // have allowed and surfacing as a confusing permission
                // failure inside an otherwise-working session. `ask` is
                // downgraded to `auto_approve`: a delegation has no live
                // client connection to interactively prompt (see
                // `spawn_delegate`'s `run_tool_calling_loop` call, which
                // passes no prompter), so an inherited or requested `ask`
                // would otherwise deny every gap outright with no way to
                // ever approve one.
                let requested_mode =
                    match tc.arguments.get("permission_mode").and_then(|v| v.as_str()) {
                        Some(id) => match crate::config::PermissionMode::from_wire_id(id) {
                            Some(mode) => Some(mode),
                            None => {
                                let known = crate::config::PermissionMode::ALL
                                    .iter()
                                    .map(|m| m.wire_id())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                return err_result(format!(
                                    "delegate: unknown permission_mode '{id}'; known modes: {known}"
                                ));
                            }
                        },
                        None => None,
                    };
                let parent_mode = state.permissions.effective_mode(&session_id.0).await;
                let delegation_mode = match requested_mode.unwrap_or(parent_mode) {
                    crate::config::PermissionMode::Ask => {
                        crate::config::PermissionMode::AutoApprove
                    }
                    other => other,
                };

                // Allocated up front (before the sub-session itself is
                // created) so the sub-session's own id can be DERIVED from
                // it below, rather than the two being independently
                // generated (one a small monotonic counter, the other a
                // random UUID) with no relationship to each other -- which
                // made the friendly `/delegate <id>` handle and the actual
                // persisted session id on disk look like two unrelated
                // identifiers for what a user perceives as one thing.
                if let Some(why) = Self::mode_refusal(state, delegation_mode.wire_id()) {
                    return err_result(format!("delegate: {why}"));
                }
                let deleg_id = state.session_manager.allocate_delegation_id(session_id).await;
                let sub_id = DriftSessionId(format!("{}-{deleg_id}", session_id.0));
                state
                    .session_manager
                    .create_delegation_session(session_id, &sub_id.0, "Delegation".to_string())
                    .await;
                state.permissions.set_mode_override(&sub_id.0, delegation_mode).await;
                // A system message is not optional here: some providers
                // (concretely, Anthropic's native OAuth/bearer client)
                // require a specific identity string as the first system
                // block for their own OAuth gate check to pass -- a
                // request with no system block at all is rejected, and
                // observed in practice to come back as a generic HTTP 429
                // `rate_limit_error` rather than a clearer auth error,
                // easily mistaken for real rate limiting. Every other
                // session-creating path (`handle_new_session`,
                // `ensure_system_message`) already seeds this; a
                // delegation's sub-session is a real session too and must
                // not skip it just because it's created programmatically
                // rather than via `session/new`.
                let default_system_prompt = Self::build_default_system_prompt(state, &sub_id).await;
                if let Err(e) = state
                    .session_manager
                    .add_message(&sub_id, Message::System(default_system_prompt.as_str().into()))
                    .await
                {
                    return err_result(format!(
                        "delegate: failed to seed sub-session system prompt: {e}"
                    ));
                }
                if let Err(e) =
                    state.session_manager.add_message(&sub_id, Message::User(prompt.into())).await
                {
                    return err_result(format!("delegate: failed to seed sub-session prompt: {e}"));
                }

                // Only install an explicit override when `provider` was
                // given. When omitted, the sub-session simply has no entry
                // in `provider_overrides` at all, so `effective_provider`
                // falls back to the server default exactly like any other
                // session with no override -- this deliberately does NOT
                // snapshot the *parent* session's own current override,
                // since that's a separate, session-scoped `_cc.leafai/provider/set`
                // concern the delegate tool has no need to duplicate.
                if let Some(name) = &provider_name {
                    let config = match state
                        .config
                        .latest()
                        .build_provider_config_for_named_provider(name, None, None, None, &[])
                    {
                        Ok(config) => config,
                        Err(e) => {
                            return err_result(format!(
                                "delegate: unknown or invalid provider '{name}': {e}"
                            ));
                        }
                    };
                    let model = config.model.clone();
                    let api_key_suffix = mask_api_key_suffix(config.api_key.as_deref());
                    // Read off `config` before `DriftProvider::new` consumes
                    // it: this delegation's own provider may require
                    // `reasoning_content` differently than the server's
                    // startup default (e.g. a DeepSeek-default server
                    // delegating to Anthropic, or vice versa) -- see
                    // `SessionProviderOverride::requires_reasoning_content`'s
                    // doc for the corruption this prevents.
                    let requires_reasoning_content = config.effective_requires_reasoning_content();
                    let max_generations_per_turn = config.effective_max_generations_per_turn();
                    let override_config = Arc::new(config.clone());
                    let provider = match DriftProvider::new(config) {
                        Ok(provider) => {
                            Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>
                        }
                        Err(e) => {
                            return err_result(format!(
                                "delegate: failed to build provider '{name}': {e}"
                            ));
                        }
                    };
                    state.provider_overrides.lock().await.insert(
                        sub_id.0.clone(),
                        SessionProviderOverride {
                            provider,
                            model,
                            api_key_suffix,
                            requires_reasoning_content,
                            max_generations_per_turn,
                            config: override_config,
                        },
                    );
                }

                // Delegations otherwise have no rate-limit resilience at
                // all: unlike a top-level `session/prompt` turn, whose
                // `{429}` nudge is an explicit opt-in the user configures,
                // a delegation's sub-session is created here with no nudge
                // configuration whatsoever, so its very first HTTP 429
                // would be immediately fatal (see `run_tool_calling_loop`'s
                // handling: a `RateLimited` nudge retries with capped
                // exponential backoff forever, `None` returns the error
                // outright). Auto-configuring it here reuses that exact
                // same, already-tested retry machinery for every
                // delegation without requiring separate retry logic.
                state
                    .session_manager
                    .set_nudge(
                        &sub_id,
                        drift_core::NudgeConfig {
                            condition: drift_core::NudgeCondition::RateLimited,
                            prompt: "Continue the task.".to_string(),
                            timeout_secs: None,
                        },
                    )
                    .await;

                let (deleg_id, cancel_token, mailbox_rx, queue) = state
                    .session_manager
                    .register_delegation(
                        session_id,
                        deleg_id,
                        sub_id.clone(),
                        prompt.to_string(),
                        provider_name.clone(),
                    )
                    .await;
                Self::spawn_delegate(
                    state.clone(),
                    session_id.clone(),
                    sub_id.clone(),
                    deleg_id.clone(),
                    cancel_token,
                    mailbox_rx,
                    queue,
                );
                ToolResult {
                    name: tc.name.clone(),
                    content: serde_json::json!({
                        "status": "started",
                        "delegation_id": deleg_id,
                        "sub_session_id": sub_id.0,
                        "note": "Running in the background as its own multi-turn session; \
                                 use /delegate <id> to check on it, or /delegate \
                                 to list every delegation this session has started."
                    }),
                    is_error: false,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::DELEGATION_CHECK_TOOL_NAME => {
                let deleg_id = tc.arguments.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if deleg_id.trim().is_empty() {
                    return err_result("delegation_check requires a non-empty 'id'".to_string());
                }
                let Some(deleg) = state.session_manager.get_delegation(session_id, deleg_id).await
                else {
                    return err_result(format!("no such delegation: {deleg_id}"));
                };

                let status_label = format!("{:?}", deleg.status).to_lowercase();
                let queued: Vec<String> = {
                    let q = deleg.queue.read().await;
                    q.iter().map(|m| m.rendered.clone()).collect()
                };

                let message = tc.arguments.get("message").and_then(|v| v.as_str());
                let send_result = match message {
                    None => None,
                    Some(text) if text.trim().is_empty() => None,
                    Some(text) => Some(deleg.mailbox_tx.send(Message::User(text.into()))),
                };

                ToolResult {
                    name: tc.name.clone(),
                    content: serde_json::json!({
                        "id": deleg.id,
                        "sub_session_id": deleg.sub_session_id.0,
                        "prompt": deleg.prompt,
                        "provider": deleg.provider_name,
                        "status": status_label,
                        "summary": deleg.result_summary,
                        "queued_output": queued,
                        "message_sent": send_result.as_ref().map(|r| r.is_ok()),
                        "message_error": send_result.as_ref().and_then(|r| {
                            r.as_ref().err().map(|_| {
                                "delegation is no longer running; its background loop has \
                                 already exited, so this message was not delivered"
                                    .to_string()
                            })
                        }),
                    }),
                    is_error: false,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::AGENT_PEERS_TOOL_NAME => {
                match crate::agent_conn::list_peers().await {
                    Ok(content) => ToolResult {
                        name: tc.name.clone(),
                        content,
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(error) => err_result(error),
                }
            }
            n if n == drift_tools::AGENT_OPEN_TOOL_NAME => {
                let draft = match crate::agent_peers::PeerDraft::from_tool_args(&tc.arguments) {
                    Ok(draft) => draft,
                    Err(error) => return err_result(error.to_string()),
                };
                let prompter = user_prompter.as_ref().map(|p| p.as_ref());
                match crate::agent_conn::open_peer(&session_id.0, draft, prompter).await {
                    Ok(content) => ToolResult {
                        name: tc.name.clone(),
                        content,
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(error) => err_result(error),
                }
            }
            n if n == drift_tools::TASK_STOP_TOOL_NAME => {
                let Some(id) = tc.arguments.get("task_id").and_then(|v| v.as_str()) else {
                    return err_result("task_stop needs a `task_id`".to_string());
                };
                match Self::stop_task(state, session_id, id).await {
                    Ok(()) => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({ "status": "stopped", "task_id": id }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(e) => err_result(e),
                }
            }
            n if n == drift_tools::SESSION_LIST_TOOL_NAME => {
                let depth = crate::agent_conn::session_depth(&session_id.0);
                let mut entries = Vec::new();
                for e in state.session_manager.list_active_session_entries().await {
                    let target = &e.metadata.id;
                    if !Self::local_prompt_access(state, &session_id.0, target, depth) {
                        continue;
                    }
                    entries.push(serde_json::json!({"session_id":target,"title":e.metadata.name,"cwd":e.metadata.cwd,
                        "running":state.cancellations.lock().await.get(target).is_some_and(|t|!t.is_cancelled()),
                        "queue_length":state.connections.prompts.len(target)}));
                }
                entries.sort_by(|a, b| a["session_id"].as_str().cmp(&b["session_id"].as_str()));
                ToolResult {
                    name: tc.name.clone(),
                    content: serde_json::json!({"sessions":entries}),
                    is_error: false,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::PROMPT_TOOL_NAME => {
                let Some(target) = tc.arguments["session_id"].as_str().filter(|s| !s.is_empty())
                else {
                    return err_result("session_id is required".into());
                };
                let Some(prompt) = tc.arguments["prompt"].as_str() else {
                    return err_result("prompt is required".into());
                };
                if target == session_id.0 {
                    return err_result(
                        "cannot prompt the current session; use schedule_wakeup".into(),
                    );
                }
                let depth = crate::agent_conn::session_depth(&session_id.0);
                let mode = match PromptMode::parse(&tc.arguments, depth) {
                    Ok(mode) => mode,
                    Err(e) => return err_result(e),
                };
                if !Self::local_prompt_access(state, &session_id.0, target, depth)
                    || !state
                        .session_manager
                        .session_exists(&DriftSessionId(target.to_string()))
                        .await
                {
                    return err_result("session not found or not accessible".into());
                }
                let _wait = match mode {
                    PromptMode::Sync => {
                        match state.connections.prompts.wait_edge(&session_id.0, target) {
                            Ok(edge) => Some(edge),
                            Err(e) => return err_result(e),
                        }
                    }
                    PromptMode::Async => {
                        if let Err(e) = Self::room_for_task(state, session_id).await {
                            return err_result(e);
                        }
                        None
                    }
                    PromptMode::Notify => None,
                };
                let (id, completion) = match Self::enqueue_message(
                    state.clone(),
                    DriftSessionId(target.to_string()),
                    prompt.to_string(),
                    format!("local:{}", session_id.0),
                    depth,
                    None,
                    Some(session_id.0.clone()),
                ) {
                    Ok(v) => v,
                    Err(e) => return err_result(e),
                };
                let content = match mode {
                    PromptMode::Notify => {
                        serde_json::json!({"status":"accepted","request_id":id,"session_id":target})
                    }
                    PromptMode::Async => {
                        let reply = {
                            let id = id.clone();
                            async move {
                                completion.await.unwrap_or_else(|_| {
                                    serde_json::json!({"status":"failed","request_id":id,
                                        "error":"queued turn failed"})
                                })
                            }
                        };
                        let from = format!("Session {target}");
                        let task = Self::await_reply(state, session_id, from, reply).await;
                        serde_json::json!({"status":"accepted","task_id":task,"request_id":id,
                            "session_id":target,"note":prompt_reports::LATER})
                    }
                    PromptMode::Sync => match completion.await {
                        Ok(v) => v,
                        Err(_) => return err_result("queued turn failed".into()),
                    },
                };
                let is_error =
                    matches!(content["status"].as_str(), Some("failed" | "rejected" | "cancelled"));
                ToolResult { name: tc.name.clone(), content, is_error, id: tc.id.clone() }
            }
            n if n == drift_tools::AGENT_SESSION_TOOL_NAME => {
                match crate::agent_conn::agent_session(&tc.arguments).await {
                    Ok(content) => ToolResult {
                        name: tc.name.clone(),
                        content,
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(error) => err_result(error),
                }
            }
            n if n == drift_tools::AGENT_PROMPT_TOOL_NAME => {
                let depth = crate::agent_conn::session_depth(&session_id.0);
                match Self::agent_prompt_tool(state, session_id, &tc.arguments, depth).await {
                    Ok(content) => {
                        let is_error = matches!(
                            content["status"].as_str(),
                            Some("failed" | "rejected" | "cancelled")
                        );
                        ToolResult { name: tc.name.clone(), content, is_error, id: tc.id.clone() }
                    }
                    Err(error) => err_result(error),
                }
            }
            n if n == drift_tools::AGENT_CLOSE_TOOL_NAME => {
                let key = tc.arguments.get("agent_key").and_then(|v| v.as_str()).unwrap_or("");
                match crate::agent_conn::close_peer(key).await {
                    Ok(content) => ToolResult {
                        name: tc.name.clone(),
                        content,
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(error) => err_result(error),
                }
            }
            _ => err_result(format!("not a special tool: {}", tc.name)),
        }
    }
}
