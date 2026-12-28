//! Running tool calls: permissions, hooks, timeouts and parallelism.

use super::*;

impl AcpServer {
    /// Executes tool calls with timeout protection and returns results, in
    /// input order. When `ask` is `Some`, each call's required permissions are
    /// resolved first (sequentially, one prompt at a time); authorized calls
    /// run via `execute_checked_with` with an effective set that allows exactly
    /// the resolved permissions, and denied calls become permission-error
    /// results without executing. When `ask` is `None`, behavior is identical
    /// to the historical path (`execute_checked`). Only used by tests — all
    /// production call sites route through [`Self::execute_tool_calls_with_mcp`].
    #[cfg(test)]
    pub(super) async fn execute_tool_calls(
        registry: &Arc<ToolRegistry>,
        tool_calls: &[ToolCall],
        ask: Option<&AskResolution<'_>>,
        session_context: SessionContext,
    ) -> Vec<ToolResult> {
        // 1s rather than the real default (30s, or whatever `tool_timeout_seconds`
        // configures): this test-only wrapper is also used by the hang/timeout
        // test, which needs the timeout to fire quickly.
        Self::execute_tool_calls_inner(
            registry,
            None,
            tool_calls,
            ask,
            false,
            None,
            session_context,
            None,
            Duration::from_secs(1),
            None,
        )
        .await
    }

    /// Like [`Self::execute_tool_calls`], but calls whose names are absent
    /// from the registry and carry the MCP `server__tool` namespace are
    /// executed through the MCP client manager instead of failing with
    /// "Tool not found". Used by the workflow agent-turn loop, which exposes
    /// MCP tools to the model via [`Self::build_llm_tool_list`].
    ///
    /// `default_timeout` is the per-call wall-clock budget applied when a
    /// call doesn't request a longer one of its own -- see
    /// [`Self::execute_tool_calls_inner`]'s doc for how a call's own
    /// `timeout_secs`-shaped argument can extend it.
    ///
    /// `bypass` must reflect the *session's* actually-effective permission
    /// mode ([`crate::config::PermissionMode::skips_permission_checks`]),
    /// not just the server-wide configured default -- passed through to
    /// [`Self::execute_tool_calls_inner`]'s registry-static fallback path
    /// (taken whenever `ask` is `None`, which is always true outside
    /// `wants_interactive_prompter` modes, i.e. `Enforce` and `Bypass`
    /// alike) so a session switched to `bypass` via `session/set_mode`
    /// genuinely skips checks here, instead of still being enforced against
    /// the registry's static, process-startup-time policy.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_tool_calls_with_mcp(
        registry: &Arc<ToolRegistry>,
        mcp: &Arc<dyn McpClientProvider + Send + Sync>,
        tool_calls: &[ToolCall],
        ask: Option<&AskResolution<'_>>,
        bypass: bool,
        spill: Option<&ToolResultSpill>,
        session_context: SessionContext,
        default_timeout: Duration,
        client_invoker: Option<Arc<dyn drift_tools::ClientToolInvoker>>,
    ) -> Vec<ToolResult> {
        Self::execute_tool_calls_inner(
            registry,
            Some(mcp),
            tool_calls,
            ask,
            bypass,
            spill,
            session_context,
            None,
            default_timeout,
            client_invoker,
        )
        .await
    }

    /// Like [`Self::execute_tool_calls_with_mcp`], additionally running
    /// `PreToolUse`/`PostToolUse` command hooks around each call when
    /// `hooks` configures any for the matching tool name. Used by the main
    /// ACP prompt-turn loop; the workflow agent-turn loop and tests use the
    /// hookless wrappers above. See [`Self::execute_tool_calls_with_mcp`]'s
    /// doc for what `bypass` means.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_tool_calls_with_hooks(
        registry: &Arc<ToolRegistry>,
        mcp: &Arc<dyn McpClientProvider + Send + Sync>,
        tool_calls: &[ToolCall],
        ask: Option<&AskResolution<'_>>,
        bypass: bool,
        spill: Option<&ToolResultSpill>,
        session_context: SessionContext,
        hooks: &drift_tools::hooks_config::HooksConfig,
        default_timeout: Duration,
        client_invoker: Option<Arc<dyn drift_tools::ClientToolInvoker>>,
    ) -> Vec<ToolResult> {
        Self::execute_tool_calls_inner(
            registry,
            Some(mcp),
            tool_calls,
            ask,
            bypass,
            spill,
            session_context,
            Some(hooks),
            default_timeout,
            client_invoker,
        )
        .await
    }

    /// Wall-clock budget applied to a single tool/MCP call: the call's own
    /// explicitly-requested `timeout_secs` argument takes priority over
    /// `default_timeout` in *either* direction -- longer or shorter -- and
    /// `default_timeout` only applies when the call doesn't specify one at
    /// all.
    ///
    /// Previously this took `max(default_timeout, requested)`, which meant
    /// a caller explicitly asking for a *shorter* timeout than the outer
    /// default (e.g. an agent requesting `timeout_secs: 15` against a 30s
    /// default) had its request silently overridden back up to 30s -- the
    /// opposite of what an explicit per-call timeout is for. The caller's
    /// own request must win outright: it is honored as given, whether
    /// that's shorter (so a call meant to fail fast still does) or longer
    /// (so e.g. `shell_exec`'s own `timeout_secs`, default 120s, is never
    /// truncated by a shorter outer default). Tools with no such argument
    /// (most built-ins, all MCP tools) are unaffected and simply get
    /// `default_timeout`.
    pub(super) fn effective_tool_timeout(
        default_timeout: Duration,
        tool_args: &serde_json::Value,
    ) -> Duration {
        match tool_args.get("timeout_secs").and_then(|v| v.as_u64()) {
            Some(requested) => Duration::from_secs(requested),
            None => default_timeout,
        }
    }

    /// `bypass` (see [`Self::execute_tool_calls_with_mcp`]'s doc) governs the
    /// registry-static fallback path taken when `ask` is `None`: `true`
    /// authorizes every call against an explicit allow-everything set rather
    /// than falling through to the registry's own static policy, so a
    /// session whose effective mode is `Bypass` is never denied by a stale
    /// process-startup-time policy that doesn't know about a later
    /// `session/set_mode` switch.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_tool_calls_inner(
        registry: &Arc<ToolRegistry>,
        mcp: Option<&Arc<dyn McpClientProvider + Send + Sync>>,
        tool_calls: &[ToolCall],
        ask: Option<&AskResolution<'_>>,
        bypass: bool,
        spill: Option<&ToolResultSpill>,
        session_context: SessionContext,
        hooks: Option<&drift_tools::hooks_config::HooksConfig>,
        default_timeout: Duration,
        client_invoker: Option<Arc<dyn drift_tools::ClientToolInvoker>>,
    ) -> Vec<ToolResult> {
        // Phase 1: authorization plan, in input order. `PreToolUse` hooks run
        // first (a hook `deny` takes priority over the ask-mode prompt -- the
        // model never even sees a permission prompt for a call a hook has
        // already vetoed) and can also override the call's arguments before
        // execution via `updated_input`.
        // `Run(None)` -> execute_checked (registry policy); `Run(Some(eff))` ->
        // execute_checked_with(Some(eff)); `Denied(result)` -> do not execute.
        enum Plan {
            Run(Option<PermissionSet>),
            Denied(ToolResult),
        }

        let mut plan: Vec<Plan> = Vec::with_capacity(tool_calls.len());
        // Effective arguments per call, after any `PreToolUse` `updated_input`
        // override. Populated in the same loop as `plan`, indexed identically.
        let mut effective_args: Vec<serde_json::Value> = Vec::with_capacity(tool_calls.len());
        for tool_call in tool_calls {
            let mut args = tool_call.arguments.clone();

            if let Some(hooks) = hooks {
                let pre_outcome = drift_tools::hooks_engine::run_hooks_in(
                    hooks,
                    HookEvent::PreToolUse,
                    &tool_call.name,
                    &pre_tool_use_input(&session_context, &tool_call.name, &args, &tool_call.id),
                    session_context.path_override.as_deref(),
                    session_context.env(),
                )
                .await;
                match pre_outcome.decision {
                    HookDecision::Deny { reason } => {
                        effective_args.push(args);
                        plan.push(Plan::Denied(ToolResult {
                            name: tool_call.name.clone(),
                            content: serde_json::json!({ "error": hook_denied_message(&tool_call.name, &reason) }),
                            is_error: true,
                            id: tool_call.id.clone(),
                        }));
                        continue;
                    }
                    HookDecision::Ask { .. } | HookDecision::Allow { .. } | HookDecision::None => {
                        if let Some(updated) = pre_outcome.updated_input {
                            args = updated;
                        }
                    }
                }
            }
            effective_args.push(args.clone());

            match ask {
                None if bypass => {
                    // Explicit allow-everything check_set, not `None`
                    // (which would fall through to the registry's own
                    // static policy) -- see this function's doc for why
                    // that policy can be stale relative to the session's
                    // actual `session/set_mode`-effective mode.
                    plan.push(Plan::Run(Some(PermissionSet::from_allowed_patterns(["*"]))));
                }
                None => plan.push(Plan::Run(None)),
                Some(ask) => {
                    let call = PromptedCall {
                        id: tool_call.id.clone(),
                        name: tool_call.name.clone(),
                        input: args.clone(),
                    };
                    let required =
                        registry.required_permissions(&tool_call.name, &args, &session_context);
                    let mut eff = PermissionSet::new();
                    let mut authorized = true;
                    let mut deny_reason: Option<String> = None;
                    let mut deny_always = false;
                    for perm in &required {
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
                                authorized = false;
                                deny_reason = reason;
                                deny_always = always;
                                break;
                            }
                        }
                    }
                    if authorized {
                        plan.push(Plan::Run(Some(eff)));
                    } else {
                        plan.push(Plan::Denied(ToolResult {
                            name: tool_call.name.clone(),
                            content: serde_json::json!({
                                "error": permission_denied_message(
                                    &tool_call.name,
                                    deny_reason.as_deref(),
                                    deny_always,
                                )
                            }),
                            is_error: true,
                            id: tool_call.id.clone(),
                        }));
                    }
                }
            }
        }

        // Phase 2: execute authorized calls in parallel; denied calls pass
        // through. Indices keep input order on reassembly.
        let mut handles = Vec::new();
        let mut abort_handles: Vec<tokio::task::AbortHandle> = Vec::new();
        let mut denied: Vec<(usize, ToolResult)> = Vec::new();
        for (idx, (tool_call, entry)) in tool_calls.iter().zip(plan).enumerate() {
            let eff = match entry {
                Plan::Denied(result) => {
                    denied.push((idx, result));
                    continue;
                }
                Plan::Run(eff) => eff,
            };
            let registry_arc = Arc::clone(registry);
            let mcp_opt = mcp.cloned();
            let tool_name = tool_call.name.clone();
            let tool_args = effective_args[idx].clone();
            let tool_id = tool_call.id.clone();
            let session_ctx = session_context.clone();
            let hooks_owned = hooks.cloned();
            let call_timeout = Self::effective_tool_timeout(default_timeout, &tool_args);
            let client_invoker_opt = client_invoker.clone();

            let handle = crate::log_writer::spawn(async move {
                let tool_name_inner = tool_name.clone();
                let tool_id_inner = tool_id.clone();

                // Client-side tools (canonical fs_*/terminal_* names or the
                // `_` extension namespace) execute on the connected ACP
                // client via the invoker, never on the agent host. Consulted
                // only on a registry miss -- built-in tools always win a
                // name collision -- mirroring the MCP routing rule below.
                let client_route = if registry_arc.get(&tool_name_inner).is_none() {
                    Self::client_tool_wire_method(&tool_name_inner).zip(client_invoker_opt)
                } else {
                    None
                };

                // MCP tools (`server__tool`) live outside the registry: when an
                // MCP client manager is available, route them there instead of
                // failing with "Tool not found".
                let tool_result = if let Some((wire_method, invoker)) = client_route {
                    let result = tokio::time::timeout(
                        call_timeout,
                        invoker.invoke(&wire_method, tool_args.clone()),
                    )
                    .await;
                    match result {
                        Ok(Ok(content)) => ToolResult {
                            name: tool_name_inner.clone(),
                            content,
                            is_error: false,
                            id: tool_id_inner.clone(),
                        },
                        Ok(Err(e)) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": e }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                        Err(_timeout) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": format!("Client-side tool call timed out after {} seconds", call_timeout.as_secs()) }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                    }
                } else if let Some(mcp) = mcp_opt.filter(|_| {
                    registry_arc.get(&tool_name_inner).is_none() && tool_name_inner.contains("__")
                }) {
                    let mcp_result = tokio::time::timeout(
                        call_timeout,
                        mcp.execute_tool(&tool_name_inner, tool_args.clone()),
                    )
                    .await;
                    match mcp_result {
                        Ok(Ok(content)) => ToolResult {
                            name: tool_name_inner.clone(),
                            content,
                            is_error: false,
                            id: tool_id_inner.clone(),
                        },
                        Ok(Err(e)) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": e.to_string() }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                        Err(_timeout) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": format!("Tool execution timed out after {} seconds", call_timeout.as_secs()) }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                    }
                } else {
                    let registry_for_blocking = Arc::clone(&registry_arc);
                    let tool_name_blocking = tool_name_inner.clone();
                    let tool_id_blocking = tool_id_inner.clone();
                    let tool_args_blocking = tool_args.clone();
                    let session_ctx_blocking = session_ctx.clone();
                    // Raised when this future is dropped (the turn was cancelled) or abandoned
                    // (the call timed out): a blocking tool that polls it stops instead of finishing
                    // work nobody is waiting for.
                    let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let _raise_on_drop = drift_tools::cancel::RaiseOnDrop(abandoned.clone());
                    let result = tokio::time::timeout(
                        call_timeout,
                        crate::log_writer::spawn_blocking(move || {
                            let _cancel_scope = drift_tools::cancel::enter(abandoned);
                            if registry_for_blocking.get(&tool_name_blocking).is_none() {
                                return ToolResult {
                                    name: tool_name_blocking.clone(),
                                    content: serde_json::json!({ "error": format!("Tool not found: {}", tool_name_blocking) }),
                                    is_error: true,
                                    id: tool_id_blocking.clone(),
                                };
                            }
                            match registry_for_blocking.execute_checked_with(&tool_name_blocking, &tool_args_blocking, eff.as_ref(), &session_ctx_blocking) {
                                Ok(content) => ToolResult {
                                    name: tool_name_blocking.clone(),
                                    content,
                                    is_error: false,
                                    id: tool_id_blocking.clone(),
                                },
                                Err(e) => ToolResult {
                                    name: tool_name_blocking.clone(),
                                    content: serde_json::json!({ "error": e.to_string() }),
                                    is_error: true,
                                    id: tool_id_blocking.clone(),
                                },
                            }
                        }),
                    )
                    .await;

                    match result {
                        Ok(Ok(tool_result)) => tool_result,
                        Ok(Err(join_error)) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": format!("Tool execution panicked: {}", join_error) }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                        Err(_timeout) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": format!("Tool execution timed out after {} seconds", call_timeout.as_secs()) }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                    }
                };

                match &hooks_owned {
                    Some(hooks) => {
                        run_post_tool_use_hook(hooks, &session_ctx, &tool_args, tool_result).await
                    }
                    None => tool_result,
                }
            });
            abort_handles.push(handle.abort_handle());
            handles.push((idx, tool_call.name.clone(), tool_call.id.clone(), handle));
        }
        // From here until every call has answered, cancelling this future aborts them all.
        let _abort_on_drop = AbortOnDrop(abort_handles);

        let mut indexed: Vec<(usize, ToolResult)> = denied;
        for (idx, name, id, handle) in handles {
            let result = match handle.await {
                Ok(tool_result) => tool_result,
                Err(join_error) => ToolResult {
                    name,
                    content: serde_json::json!({ "error": format!("Tool task failed: {}", join_error) }),
                    is_error: true,
                    id,
                },
            };
            indexed.push((idx, result));
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        indexed
            .into_iter()
            .map(|(_, r)| match spill {
                Some(spill) => spill.apply(r),
                None => r,
            })
            .collect()
    }
}
