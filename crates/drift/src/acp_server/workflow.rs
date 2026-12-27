//! Running workflow definitions step by step.

use super::*;

impl AcpServer {
    /// Runs a workflow definition step-by-step, following transitions.
    pub async fn run_workflow(
        state: ServerState,
        session_id: &str,
        definition: &WorkflowDefinition,
        prompter: Option<Arc<dyn drift_tools::PermissionPrompter>>,
    ) -> AcpServerResult<String> {
        const MAX_TOTAL_ITERATIONS: u32 = 100;
        let sid = DriftSessionId(session_id.to_string());
        let mut engine = WorkflowEngine::new();

        engine
            .start_workflow(sid.clone(), definition.clone())
            .map_err(|e| AcpServerError::InvalidRequest(e.to_string()))?;

        let mut current_id = definition.steps.first().map(|s| s.id.clone()).unwrap_or_default();
        let mut total_iterations = 0;
        let mut final_text = String::new();

        while total_iterations < MAX_TOTAL_ITERATIONS {
            if current_id.is_empty() {
                break;
            }

            let step = match definition.steps.iter().find(|s| s.id == current_id) {
                Some(s) => s.clone(),
                None => {
                    return Err(AcpServerError::InvalidRequest(format!(
                        "Step not found: {}",
                        current_id
                    )));
                }
            };

            let timeout_secs = step
                .config
                .get("timeout_seconds")
                .and_then(|v| v.as_u64())
                .or(definition.globals.timeout_seconds)
                .unwrap_or(300);

            let workflow_ref = engine
                .get_workflow(&sid)
                .ok_or_else(|| AcpServerError::InvalidRequest("workflow not found".into()))?;

            let early_terminate = if step.step_type == StepType::Evaluate {
                step.config
                    .get("max_iterations")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32)
                    .filter(|&max| workflow_ref.iteration_count >= max)
            } else {
                None
            };

            let context = StepContext {
                iteration_count: workflow_ref.iteration_count,
                total_iterations: total_iterations as u64,
            };

            let output = if let Some(max) = early_terminate {
                let early_output = StepOutput {
                    step_id: step.id.clone(),
                    success: true,
                    text: format!("max_iterations ({}) reached, terminating workflow", max),
                    data: serde_json::json!({"goal_met": true}),
                };
                engine
                    .execute_step_with_observers(&sid, &step, &context, || async move {
                        Ok::<_, AcpServerError>(early_output)
                    })
                    .await?
            } else {
                let state_clone = state.clone();
                let step_clone = step.clone();
                let globals_clone = definition.globals.clone();
                let sid_clone = sid.clone();
                let prompter_clone = prompter.clone();
                engine
                    .execute_step_with_observers(&sid, &step, &context, || async move {
                        match tokio::time::timeout(
                            Duration::from_secs(timeout_secs),
                            Self::execute_step(
                                &state_clone,
                                &sid_clone,
                                &step_clone,
                                &globals_clone,
                                prompter_clone,
                            ),
                        )
                        .await
                        {
                            Ok(result) => result,
                            Err(_elapsed) => Ok(StepOutput {
                                step_id: step_clone.id.clone(),
                                success: false,
                                text: format!("step timeout after {}s", timeout_secs),
                                data: serde_json::json!({"timeout": true}),
                            }),
                        }
                    })
                    .await?
            };

            final_text = output.text.clone();

            let mut updated_workflow = workflow_ref.clone();
            updated_workflow.step_outputs.insert(step.id.clone(), output.clone());
            if step.step_type == StepType::Evaluate {
                updated_workflow.iteration_count += 1;
            }
            engine.update_workflow(&sid, updated_workflow);

            let next = WorkflowEngine::evaluate_transitions(&step.transitions, &output);

            match next {
                Some(ref n) if n == "end" => break,
                Some(n) => current_id = n,
                None => break,
            }

            total_iterations += 1;
        }

        if total_iterations >= MAX_TOTAL_ITERATIONS {
            return Err(AcpServerError::InvalidRequest(format!(
                "Maximum total workflow iterations ({}) exceeded",
                MAX_TOTAL_ITERATIONS
            )));
        }

        Ok(final_text)
    }

    /// Dispatches a step to the appropriate executor based on its type.
    pub(super) async fn execute_step(
        state: &ServerState,
        session_id: &DriftSessionId,
        step: &drift_core::workflow::Step,
        globals: &WorkflowGlobals,
        prompter: Option<Arc<dyn drift_tools::PermissionPrompter>>,
    ) -> AcpServerResult<StepOutput> {
        match step.step_type {
            StepType::Initialize => Self::execute_initialize(state, session_id, step).await,
            StepType::AgentTurn => {
                Self::execute_agent_turn(state, session_id, step, globals, prompter).await
            }
            StepType::ShellCommand => Self::execute_shell_command(step).await,
            StepType::HttpCall => Self::execute_http_call(step).await,
            StepType::McpCall => Self::execute_mcp_call(state, step).await,
            StepType::AcpSession => Self::execute_acp_session(state, session_id, step).await,
            StepType::Evaluate => Self::execute_evaluate(state, session_id, step).await,
            StepType::Script => Self::execute_script(state, step).await,
        }
    }

    /// Sets the system prompt with the workflow goal.
    pub(super) async fn execute_initialize(
        state: &ServerState,
        session_id: &DriftSessionId,
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let goal = step
            .config
            .get("goal")
            .and_then(|v| v.as_str())
            .unwrap_or("Complete the assigned task.");
        let sys_prompt =
            step.config.get("system_prompt").and_then(|v| v.as_str()).map(|s| s.to_string());

        let system = sys_prompt.unwrap_or_else(|| {
            format!(
                "You are an AI assistant working to accomplish the following goal: {}\n\n\
                 Use tools when helpful. Provide your best response.",
                goal
            )
        });

        for msg in Message::builder().system(&system).user(goal).build() {
            state.session_manager.add_message(session_id, msg).await.ok();
        }

        Ok(StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: format!("initialized with goal: {}", goal),
            data: serde_json::json!({}),
        })
    }

    /// Executes an LLM interaction with tool calling support.
    pub(super) async fn execute_agent_turn(
        state: &ServerState,
        session_id: &DriftSessionId,
        step: &drift_core::workflow::Step,
        globals: &WorkflowGlobals,
        prompter: Option<Arc<dyn drift_tools::PermissionPrompter>>,
    ) -> AcpServerResult<StepOutput> {
        let max_tool_iters = step
            .config
            .get("max_tool_iterations")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .or(globals.max_tool_iterations)
            .unwrap_or(5);
        let step_tools: Option<Vec<String>> = step
            .config
            .get("tools")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .or_else(|| globals.tools.clone());

        let mut tool_iter = 0;
        let mut last_text = String::new();
        let spill = ToolResultSpill::for_session(state, session_id).await;
        let ctx = Self::make_session_context(state, session_id).await;

        while tool_iter < max_tool_iters {
            tool_iter += 1;
            let messages = state.session_manager.get_messages(session_id).await?;

            // Registry + MCP tools, narrowed by the step's `tools` filter when
            // present. A filter matching nothing yields an empty list, which
            // becomes `None` below so the provider gets no tools at all.
            let tool_list =
                Self::build_llm_tool_list(state, step_tools.as_deref(), ctx.clone()).await;

            let tools_option =
                if tool_list.tools.lock().unwrap().is_empty() { None } else { Some(tool_list) };

            let response = {
                let provider = Self::effective_provider(state, session_id).await;
                let mut provider = drift_provider::acquire_generator(&provider).await;
                provider.generate_text_with_tools(messages, tools_option).await?
            };

            last_text = response.text.clone();

            if response.tool_calls.is_empty() {
                state
                    .session_manager
                    .add_message(session_id, Message::Assistant(response.text.clone().into()))
                    .await?;
                break;
            }

            // Record tool use events
            for tc in &response.tool_calls {
                state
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
                    .ok();
            }

            let agent_turn_permission_mode = state.permissions.effective_mode(&session_id.0).await;
            let ask_owned = match &prompter {
                Some(p) if agent_turn_permission_mode.wants_interactive_prompter() => {
                    let overlay = state.permissions.overlay_for(&session_id.0).await;
                    Some((Arc::clone(p), overlay))
                }
                _ => None,
            };
            let ask = ask_owned.as_ref().map(|(p, overlay)| AskResolution {
                base: &state.permissions.base,
                prompter: p.as_ref(),
                overlay: overlay.clone(),
                plan_mode: agent_turn_permission_mode.blocks_mutations(),
            });
            // The same policy gate as the main loop: forbidden calls never reach the executor.
            let (permitted_calls, refused_results) =
                Self::split_policy_refused(state, &response.tool_calls);
            let mut tool_results = Self::execute_tool_calls_with_mcp(
                &state.tool_registry,
                &state.mcp_client_manager,
                &permitted_calls,
                ask.as_ref(),
                agent_turn_permission_mode.skips_permission_checks(),
                Some(&spill),
                ctx.clone(),
                state.default_tool_timeout,
                Self::client_tool_invoker(state, &session_id.0).await,
            )
            .await;
            tool_results.extend(refused_results);
            let tool_results = Self::results_in_call_order(&response.tool_calls, tool_results);

            for result in &tool_results {
                state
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
                    .ok();
            }

            let mut turn_messages = Self::create_assistant_tool_call_messages(
                &response.text,
                &response.tool_calls,
                response.reasoning_content.as_deref(),
                Self::effective_requires_reasoning_content(state, session_id).await,
                response.provider_replay.as_ref(),
            );
            turn_messages.extend(tool_results.iter().map(Self::create_tool_message));
            state.session_manager.add_messages(session_id, turn_messages).await?;
        }

        Ok(StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: last_text,
            data: serde_json::json!({}),
        })
    }

    /// Executes a shell command and returns stdout + stderr.
    pub(super) async fn execute_shell_command(
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let command = step.config.get("command").and_then(|v| v.as_str()).ok_or_else(|| {
            AcpServerError::InvalidRequest("shell_command requires 'command'".into())
        })?;

        let args: Vec<String> = step
            .config
            .get("args")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();

        let cwd = step.config.get("cwd").and_then(|v| v.as_str()).unwrap_or(".");

        let output = tokio::process::Command::new(command)
            .args(&args)
            .current_dir(cwd)
            .output()
            .await
            .map_err(|e| AcpServerError::ToolError(format!("shell command failed: {}", e)))?;

        let success = output.status.success();
        let text = String::from_utf8_lossy(if success { &output.stdout } else { &output.stderr })
            .into_owned();
        let exit_code = output.status.code().unwrap_or(-1);

        Ok(StepOutput {
            step_id: step.id.clone(),
            success,
            text,
            data: serde_json::json!({ "exit_code": exit_code }),
        })
    }

    /// Makes an HTTP request using reqwest.
    pub(super) async fn execute_http_call(
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let url = step
            .config
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AcpServerError::InvalidRequest("http_call requires 'url'".into()))?;

        let method = step.config.get("method").and_then(|v| v.as_str()).unwrap_or("GET");

        let timeout_secs =
            step.config.get("timeout_seconds").and_then(|v| v.as_u64()).unwrap_or(30);

        let mut client_builder =
            reqwest::Client::builder().timeout(Duration::from_secs(timeout_secs));

        if let Some(headers_val) = step.config.get("headers")
            && let Some(headers_obj) = headers_val.as_object()
        {
            let mut headers = reqwest::header::HeaderMap::new();
            for (key, value) in headers_obj {
                if let Some(value_str) = value.as_str() {
                    let header_name =
                        reqwest::header::HeaderName::try_from(key.as_str()).map_err(|e| {
                            AcpServerError::InvalidRequest(format!(
                                "invalid header name '{}': {}",
                                key, e
                            ))
                        })?;
                    let header_value =
                        reqwest::header::HeaderValue::try_from(value_str).map_err(|e| {
                            AcpServerError::InvalidRequest(format!(
                                "invalid header value for '{}': {}",
                                key, e
                            ))
                        })?;
                    headers.insert(header_name, header_value);
                }
            }
            client_builder = client_builder.default_headers(headers);
        }

        let client = client_builder.build().map_err(|e| {
            AcpServerError::ToolError(format!("failed to build HTTP client: {}", e))
        })?;

        let method_upper = method.to_uppercase();
        let mut req = match method_upper.as_str() {
            "GET" => client.get(url),
            "POST" => client.post(url),
            "PUT" => client.put(url),
            "DELETE" => client.delete(url),
            "PATCH" => client.patch(url),
            "HEAD" => client.head(url),
            "OPTIONS" => client.request(reqwest::Method::OPTIONS, url),
            m => {
                return Err(AcpServerError::InvalidRequest(format!(
                    "unsupported HTTP method: {}",
                    m
                )));
            }
        };

        if let Some(body_val) = step.config.get("body") {
            if body_val.is_object() || body_val.is_array() {
                req = req.json(body_val);
            } else if let Some(body_str) = body_val.as_str() {
                req = req.body(body_str.to_string());
            }
        }

        let response = req
            .send()
            .await
            .map_err(|e| AcpServerError::ToolError(format!("http call failed: {}", e)))?;

        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();

        Ok(StepOutput {
            step_id: step.id.clone(),
            success: (200..300).contains(&status),
            text,
            data: serde_json::json!({ "status": status }),
        })
    }

    /// Calls an MCP tool on a connected server.
    pub(super) async fn execute_mcp_call(
        state: &ServerState,
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let tool_name = step.config.get("tool_name").and_then(|v| v.as_str()).ok_or_else(|| {
            AcpServerError::InvalidRequest("mcp_call requires 'tool_name'".into())
        })?;

        let arguments = step.config.get("arguments").cloned().unwrap_or(serde_json::Value::Null);

        let result = state
            .mcp_client_manager
            .execute_tool(tool_name, arguments)
            .await
            .map_err(|e| AcpServerError::ToolError(format!("MCP call failed: {}", e)))?;

        Ok(StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: result.to_string(),
            data: result,
        })
    }

    /// Spawns an independent ACP agent session for a sub-task.
    pub(super) async fn execute_acp_session(
        state: &ServerState,
        session_id: &DriftSessionId,
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let prompt = step
            .config
            .get("prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("Complete the assigned task.");

        let system_prompt = step.config.get("system_prompt").and_then(|v| v.as_str());

        let timeout_secs =
            step.config.get("timeout_seconds").and_then(|v| v.as_u64()).unwrap_or(300);

        let prompt = if prompt.trim().is_empty() { "Complete the assigned task." } else { prompt };

        let sub_id = DriftSessionId(format!("sub-{}", uuid::Uuid::new_v4()));
        state
            .session_manager
            .create_session_with_id(&sub_id.0, "ACP Sub-Session".to_string())
            .await;

        let messages = if let Some(sys) = system_prompt {
            Message::builder().system(sys).user(prompt).build()
        } else {
            Message::builder().user(prompt).build()
        };
        for msg in messages {
            state.session_manager.add_message(&sub_id, msg).await.ok();
        }

        let messages = match state.session_manager.get_messages(&sub_id).await {
            Ok(m) => m,
            Err(e) => {
                state.session_manager.delete_session(&sub_id).await.ok();
                return Ok(StepOutput {
                    step_id: step.id.clone(),
                    success: false,
                    text: format!("Failed to retrieve messages: {}", e),
                    data: serde_json::json!({}),
                });
            }
        };

        let ctx = Self::make_session_context(state, &sub_id).await;
        let tool_list = Self::build_llm_tool_list(state, None, ctx).await;
        let tools_option =
            if tool_list.tools.lock().unwrap().is_empty() { None } else { Some(tool_list) };

        let provider = Self::effective_provider(state, session_id).await;
        let provider_result = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
            let mut provider = drift_provider::acquire_generator(&provider).await;
            provider.generate_text_with_tools(messages, tools_option).await
        })
        .await;

        // The sub-session is ephemeral: always remove it before returning so the
        // session manager does not accumulate one entry per sub-task forever.
        let output = match provider_result {
            Ok(Ok(response)) => StepOutput {
                step_id: step.id.clone(),
                success: true,
                text: response.text,
                data: serde_json::json!({}),
            },
            Ok(Err(e)) => StepOutput {
                step_id: step.id.clone(),
                success: false,
                text: format!("Provider error: {}", e),
                data: serde_json::json!({}),
            },
            Err(_) => StepOutput {
                step_id: step.id.clone(),
                success: false,
                text: format!("ACP session timed out after {}s", timeout_secs),
                data: serde_json::json!({ "timeout": true }),
            },
        };

        state.session_manager.delete_session(&sub_id).await.ok();
        Ok(output)
    }

    /// Evaluates termination conditions for the workflow.
    pub(super) async fn execute_evaluate(
        state: &ServerState,
        session_id: &DriftSessionId,
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let goal_check_prompt = step
            .config
            .get("goal_check_prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("Has the goal been met? Answer YES or NO.");

        let no_tool_calls =
            step.config.get("no_tool_calls").and_then(|v| v.as_bool()).unwrap_or(false);

        let messages = state.session_manager.get_messages(session_id).await?;
        let mut extended_messages = messages.clone();
        extended_messages.push(Message::User(aisdk::core::UserMessage {
            content: goal_check_prompt.to_string(),
            media: Vec::new(),
        }));

        let response = {
            let provider = Self::effective_provider(state, session_id).await;
            let mut provider = drift_provider::acquire_generator(&provider).await;
            if no_tool_calls {
                provider.generate_text(extended_messages).await?
            } else {
                provider.generate_text_with_tools(extended_messages, None).await?
            }
        };

        let goal_met = response.text.starts_with("YES") || response.text.starts_with("yes");

        Ok(StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: response.text,
            data: serde_json::json!({"goal_met": goal_met}),
        })
    }

    /// Executes an inline Drift Script with AI/ACP/stdlib bindings.
    pub(super) async fn execute_script(
        state: &ServerState,
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let source = step.config.get("source").and_then(|v| v.as_str()).ok_or_else(|| {
            AcpServerError::InvalidRequest("script step requires 'source' in config".into())
        })?;

        let stmts = ScriptParser::new()
            .parse(source)
            .map_err(|e| AcpServerError::InvalidRequest(format!("script parse error: {}", e)))?;

        let env = Arc::new(Environment::new());

        // Inject shared ACP binding so scripts can use acp.send() / acp.receive()
        state.acp_binding.inject(&env);

        // Inject workflow binding
        let workflow_ai = DriftScriptAi::builder().with_workflow().build();
        workflow_ai.inject_all(&env);

        let mut interpreter =
            Interpreter::with_env(env).with_source(Some(Arc::new(source.to_string())));
        // `embedded()` (not `new()`): the workflow script runs inside the ACP
        // server's own process, so `os.exit` must error instead of exiting.
        drift_script_stdlib::BindingRegistry::embedded().register_to(&interpreter);

        match interpreter.evaluate(&stmts).await {
            Ok(_) => Ok(StepOutput {
                step_id: step.id.clone(),
                success: true,
                text: "script executed successfully".into(),
                data: serde_json::json!({"executed": true}),
            }),
            Err(e) => Ok(StepOutput {
                step_id: step.id.clone(),
                success: false,
                text: format!("script error: {}", e),
                data: serde_json::json!({"error": e.to_string()}),
            }),
        }
    }
}
