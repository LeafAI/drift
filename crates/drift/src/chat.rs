//! Interactive terminal chat mode: reads a line, drives one turn through the
//! same session/tool-calling machinery `drift acp` uses, and prints the
//! result as plain text — no ACP JSON-RPC involved.

use crate::acp_permission::PermissionRuntime;
use crate::acp_server::{AcpServer, CancelToken, ServerState};
use crate::chat_prompt::{
    PromptRequest, TerminalPermissionPrompter, TerminalUserPrompter, map_permission_answer,
    map_question_answer,
};
use crate::config;
use crate::shell_escape::parse_shell_escape;
use crate::{AcpArgs, build_tool_registry, derive_project_name};
use aisdk::core::messages::Message;
use drift_core::{SessionId as DriftSessionId, SessionManager};
use drift_script_ai::MemoryBinding;
use drift_tools::McpClientManager;
use std::error::Error;
use std::sync::Arc;

/// Builds the `ServerState` shared by both chat and ACP mode. This mirrors
/// `run_acp`'s setup (crates/drift/src/main.rs) exactly except it does not
/// start MCP config file-watching (`start_mcp_config_polling`) — chat mode
/// connects MCP servers once at startup via `auto_connect_mcp_servers`
/// rather than polling `mcp.yaml` for changes mid-session, since a chat
/// session is a single foreground process the user can just restart.
async fn build_chat_state(args: &AcpArgs) -> Result<ServerState, Box<dyn Error>> {
    if let Some(ref cwd) = args.cwd {
        std::env::set_current_dir(cwd)
            .map_err(|e| format!("Failed to change to --cwd '{}': {}", cwd, e))?;
    }
    let cfg = config::DriftConfig::load()?;
    let cwd = std::env::current_dir()?;
    let discovered = crate::agents::discover_agents(&cwd, dirs::home_dir().as_deref());
    let active_agent = crate::agents::resolve_active_agent(
        &discovered,
        args.agent.as_deref(),
        cfg.default_agent.as_deref(),
    )?;

    let stream = args.stream || cfg.stream;

    // Apply profiles before building the provider client (env vars must be set
    // before reqwest::ClientBuilder reads them). The provider's own
    // `profiles:` list applies by default; CLI `--profiles` are merged after
    // it and win on field collisions.
    let provider_name = cfg.resolve_provider(args.provider.as_deref());
    let (_profile_http_proxy, _profile_https_proxy, profile_env) =
        cfg.resolve_provider_profiles(&provider_name, &args.profiles)?;
    for (k, v) in &profile_env {
        // SAFETY: called early in startup before any threads read these vars.
        unsafe { std::env::set_var(k, v) };
    }

    let provider_config = cfg.build_provider_config_for_named_provider(
        &provider_name,
        args.model.as_deref(),
        args.api_key.as_deref(),
        args.base_url.as_deref(),
        &args.profiles,
    )?;

    let memory_binding = MemoryBinding::new(&cwd).unwrap_or_else(MemoryBinding::empty);
    memory_binding.load().await.ok();
    let memory_arc = Arc::new(memory_binding.clone());
    let tool_registry = build_tool_registry(&cfg, Some(Arc::clone(&memory_arc)));

    let project_name = derive_project_name();
    let session_manager = if args.no_session_persistence {
        SessionManager::new()
    } else {
        SessionManager::with_persistence(
            dirs::home_dir().ok_or("HOME directory not found")?.join(".drift"),
            project_name,
        )
    };

    let compaction = cfg.resolve_compaction(&provider_name);

    let mcp_client_manager = McpClientManager::with_path(cfg.resolve_path());

    let permission_runtime =
        PermissionRuntime::new(cfg.permission_mode(), cfg.classify_permission_set());
    let turn_timeout = cfg.turn_timeout_seconds.map(std::time::Duration::from_secs);
    let hooks_config =
        drift_tools::hooks_config::HooksConfig::load_merged(&cwd).unwrap_or_else(|e| {
            tracing::warn!("Failed to load hooks.yaml: {}; continuing with no hooks", e);
            Default::default()
        });

    let server = AcpServer::new(
        provider_config,
        tool_registry,
        mcp_client_manager,
        session_manager,
        None, // chat mode does not support workflow loops
        args.session.clone(),
        stream,
        compaction,
        permission_runtime,
        active_agent.system_prompt,
        turn_timeout,
        memory_binding,
        cfg.resolved_tool_result_max_inline_bytes(),
        hooks_config,
        std::time::Duration::from_secs(cfg.resolved_tool_timeout_secs()),
        std::sync::Arc::new(cfg.clone()),
    )
    .map_err(|e| format!("Failed to build chat session state: {}", e))?;

    // Connect configured MCP servers now and keep `mcp.yaml` under watch so
    // runtime edits reconcile into this chat session (same behavior as
    // `drift acp`). The poller task is detached and owns only an `Arc` of the
    // manager, so dropping `server` right after does not stop it.
    server.start_mcp_config_polling().await;

    Ok(server.into_state())
}

/// Runs the interactive terminal chat REPL. Reuses the same tool-calling
/// loop `drift acp` drives per turn (`AcpServer::run_tool_calling_loop`),
/// but reads input from a line editor and renders progress as plain text
/// instead of speaking ACP JSON-RPC.
pub(crate) async fn run_chat(args: AcpArgs) -> Result<(), Box<dyn Error>> {
    let state = build_chat_state(&args).await?;

    // `--claude <uuid>`: migrate the Claude Code transcript (and project
    // memories) into a fresh drift session, then resume it. Runs after
    // `build_chat_state` so any `--cwd` change has already landed and the
    // imported session is created under the right project folder.
    let resume_session =
        crate::resolve_claude_migration(args.claude.as_deref(), args.session.clone())?;

    let session_id_str =
        resume_session.unwrap_or_else(|| chrono::Utc::now().format("%y%m%d%H%M%S").to_string());
    let session_id = DriftSessionId(session_id_str.clone());

    // Wire up the session-scope memory path now that the session id is known.
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    state.memory.new_session(&cwd, &session_id_str).await;

    if !state.session_manager.session_exists(&session_id).await {
        let restored = state.session_manager.restore_session(&session_id).await;
        let source = if restored.is_none() {
            state
                .session_manager
                .create_session_with_id(&session_id_str, "Chat Session".to_string())
                .await;
            "new"
        } else {
            "resume"
        };
        crate::acp_server::run_session_start_hook(&state.hooks, &session_id, source).await;
    } else {
        crate::acp_server::run_session_start_hook(&state.hooks, &session_id, "resume").await;
    }

    // Route tracing output to the session's drift.log (same as ACP mode).
    let log_path = state.session_manager.session_log_path(&session_id).await;
    crate::log_writer::set_session_log(log_path);

    // Covers a brand-new session, a restored session whose disk state has
    // metadata.json but no messages.json (e.g. a session from before
    // messages were persisted after each turn), and a session imported from
    // Claude Code (`--claude`), which carries history but no drift system
    // message — any of these needs the system prompt seeded before the
    // first turn runs.
    let has_system = state
        .session_manager
        .get_messages(&session_id)
        .await
        .map(|msgs| msgs.iter().any(|m| matches!(m, Message::System(_))))
        .unwrap_or(false);
    if !has_system {
        let memory_text = state.memory.as_layered_prompt().await;
        let layout = crate::acp_server::session_project_layout(&state, &session_id).await;
        let full_system_prompt = if memory_text.is_empty() {
            format!("{}\n\n{layout}", state.base_system_prompt())
        } else {
            format!("{}\n\n{layout}\n\n{}", state.base_system_prompt(), memory_text)
        };
        state
            .session_manager
            .add_message(&session_id, Message::System(full_system_prompt.as_str().into()))
            .await
            .ok();
        // Pass tool docs to the provider for separate cached system block.
        let tool_docs = state.tool_registry.generate_tool_documentation();
        let provider = AcpServer::effective_provider(&state, &session_id).await;
        provider.lock().await.set_tool_documentation(tool_docs);
    }

    let use_color = crate::chat_color::stdout_supports_color();

    let history = state.session_manager.get_messages(&session_id).await.unwrap_or_default();
    let kept_history = render_kept_history(&history);
    let current_model = state.model.read().await.clone();
    println!(
        "{}",
        crate::chat_color::bold(
            use_color,
            &format!(
                "[🌊 {session_id_str} · model: {} · messages: {} — type 'exit' or Ctrl-D to quit.]",
                current_model,
                kept_history.len()
            )
        )
    );
    println!();

    if !kept_history.is_empty() {
        println!("{}", crate::chat_color::dim(use_color, "── conversation so far ──"));
        for line in &kept_history {
            println!("{}", crate::chat_color::dim(use_color, line));
        }
        println!();
    }

    let mut editor = rustyline::DefaultEditor::new()?;
    // `/input` sources: once one is started the keyboard moves to a plain reader thread (see
    // `chat_input`), so the loop can wait on it and on the sources together. None until then.
    let mut keyboard: Option<crate::chat_input::SharedKeyboard> = None;
    let screen = Arc::new(crate::chat_input::ChatScreen::new());
    let (source_tx, mut source_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (ended_tx, mut ended_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    // A message from a source that interrupted a turn, to run as the next one.
    let mut pending: std::collections::VecDeque<(String, crate::prompt_queue::Ticket)> =
        Default::default();
    let ask_mode = state.permissions.mode.wants_interactive_prompter();

    // Ctrl-C's job in chat mode, in priority order: if a `!<command>` escape
    // is executing, Ctrl-C terminates it outright; otherwise, if a turn is in
    // flight, Ctrl-C cancels the turn (the same CancelToken path as `/cancel`
    // and ACP `session/cancel`); otherwise (nothing running, or extra presses
    // once a kill/cancel is already in flight) it does nothing at all — it
    // never exits the process. Installing a handler for this at all
    // permanently replaces the process-wide default SIGINT disposition (kill
    // the process) for the rest of this run — that's fine here since the
    // desired behavior for "nothing running" is already a no-op. Rustyline's
    // own Ctrl-C handling at the `> ` prompt is unaffected: it puts the
    // terminal in raw mode for the duration of `readline()`, which disables
    // the terminal driver's signal generation entirely, so a Ctrl-C typed
    // there never reaches this OS-level watcher in the first place — confirmed
    // by driving a real pty in manual testing.
    let (sh_pid_tx, sh_pid_rx) = tokio::sync::watch::channel::<Option<u32>>(None);
    let (turn_token_tx, turn_token_rx) = tokio::sync::watch::channel::<Option<CancelToken>>(None);
    spawn_ctrl_c_watcher(sh_pid_rx, turn_token_rx, use_color);
    let mut peer_focus: Option<PeerFocus> = None;

    loop {
        let mut pending_ticket = None;
        let (line, mut from_source) = if let Some((text, ticket)) = pending.pop_front() {
            pending_ticket = Some(ticket);
            (text, true)
        } else if let Some(kb) = &keyboard {
            screen.show_prompt();
            match crate::chat_input::wait_next(Some(kb), &mut source_rx, &mut ended_rx).await {
                crate::chat_input::Next::Line(l) => (l, false),
                crate::chat_input::Next::Source(text) => (text, true),
                crate::chat_input::Next::SourceEnded => continue,
                crate::chat_input::Next::KeyboardClosed => break,
            }
        } else {
            let prompt = peer_focus
                .as_ref()
                .map(|focus| format!("{}:{} > ", focus.key, focus.id))
                .unwrap_or_else(|| "> ".to_string());
            match editor.readline(&prompt) {
                Ok(l) => (l, false),
                Err(rustyline::error::ReadlineError::Eof) => break,
                Err(rustyline::error::ReadlineError::Interrupted) if peer_focus.is_some() => {
                    let focus = peer_focus.as_ref().unwrap();
                    let result = crate::agent_conn::talk(&serde_json::json!({
                        "agent_key":focus.key,"action":"cancel","session_id":focus.id
                    }))
                    .await;
                    println!("{}", crate::peer_slash::render(result, false));
                    continue;
                }
                Err(rustyline::error::ReadlineError::Interrupted) => break,
                Err(e) => return Err(Box::new(e)),
            }
        };
        screen.prompt_visible.store(false, std::sync::atomic::Ordering::SeqCst);
        let user_insert = !from_source
            && matches!(
                crate::slash::parse_slash(line.trim()),
                Some(Ok(crate::slash::SlashCommand::Insert { .. }))
            );
        let line = if user_insert {
            from_source = true;
            line.trim().strip_prefix("/insert").unwrap_or("").trim_start().to_string()
        } else {
            line
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !from_source {
            let _ = editor.add_history_entry(trimmed);
            if trimmed == "exit" || trimmed == "quit" {
                break;
            }
        }

        // Only the human keyboard may issue peer management commands.
        let parsed_peer = if trimmed.split_whitespace().next() == Some("/peer") {
            Some(crate::peer_slash::parse(trimmed.strip_prefix("/peer").unwrap_or("")))
        } else {
            None
        };
        if from_source && parsed_peer.is_some() {
            println!("Peer commands must be entered by the user.");
            continue;
        }
        if !from_source && trimmed == "/leave" && peer_focus.is_some() {
            peer_focus.take();
            println!("Returned to local session (remote session left open).");
            continue;
        }
        if let Some(parsed) = parsed_peer {
            use crate::peer_slash::PeerCommand;
            match parsed {
                Err(error) => println!("{error}"),
                Ok(PeerCommand::Leave) => {
                    peer_focus.take();
                    println!("Returned to local session (remote session left open).");
                }
                Ok(PeerCommand::Enter { key, id }) => {
                    if keyboard.is_some() {
                        println!(
                            "Interactive peer mode requires the terminal editor; restart without /input sources."
                        );
                        continue;
                    }
                    // Subscribe before attaching, so the first live update cannot race the view.
                    match crate::agent_conn::subscribe_peer(&key) {
                        Ok(updates) => match crate::agent_conn::enter_session(&key, &id).await {
                            Ok(()) => {
                                peer_focus.take();
                                let printer = editor.create_external_printer().ok();
                                peer_focus = Some(PeerFocus::new(key, id, updates, printer));
                                println!(
                                    "Entered remote session. /leave returns to the local session; /cancel cancels the remote turn."
                                );
                            }
                            Err(error) => println!("Peer error: {error}"),
                        },
                        Err(error) => println!("Peer error: {error}"),
                    }
                }
                Ok(command) => {
                    let leave = match (&command, peer_focus.as_ref()) {
                        (PeerCommand::Close(key), Some(focus)) => key == &focus.key,
                        (PeerCommand::Session { key, args }, Some(focus)) => {
                            key == &focus.key
                                && args["session_id"] == focus.id
                                && matches!(
                                    args["action"].as_str(),
                                    Some("detach" | "close" | "delete")
                                )
                        }
                        _ => false,
                    };
                    let token = CancelToken::default();
                    let _ = turn_token_tx.send(Some(token.clone()));
                    let prompter =
                        DirectPeerPrompter { keyboard: keyboard.clone(), cancel: token.clone() };
                    let result = if let PeerCommand::Session { args, .. } = &command
                        && args["action"] == "prompt"
                    {
                        peer_prompt(args.clone(), &token).await
                    } else {
                        crate::peer_slash::execute_local(
                            &state,
                            &session_id.0,
                            None,
                            command,
                            Some(&prompter),
                        )
                        .await
                    };
                    let same_stream = result.as_ref().ok().is_some_and(|result| {
                        peer_focus.as_ref().is_some_and(|focus| {
                            result["action"] == "prompt"
                                && result["status"] != "accepted"
                                && result["agent_key"] == focus.key
                                && result["session_id"] == focus.id
                        })
                    });
                    if leave && result.is_ok() {
                        peer_focus.take();
                    } else if result.as_ref().ok().is_some_and(|result| {
                        result["connected"] == true
                            && peer_focus.as_ref().is_some_and(|focus| {
                                result["agent_key"] == focus.key && focus.printer.is_finished()
                            })
                    }) {
                        peer_focus.take();
                        println!(
                            "Remote connection reopened; use /peer <key> enter <sid> to start a new view."
                        );
                    }
                    let _ = turn_token_tx.send(None);
                    if same_stream {
                        println!("Remote turn: {}", result.as_ref().unwrap()["stop_reason"]);
                    } else {
                        println!("{}", crate::peer_slash::render(result, false));
                    }
                }
            }
            continue;
        }
        if let Some(focus) = peer_focus.as_ref()
            && !from_source
        {
            if focus.printer.is_finished() {
                println!("Remote view ended; use /leave or enter a shared session again.");
                continue;
            }
            let args = if matches!(trimmed, "/cancel" | "/abort") {
                serde_json::json!({"agent_key":focus.key,"session_id":focus.id,"action":"cancel"})
            } else {
                serde_json::json!({"agent_key":focus.key,"session_id":focus.id,"prompt":trimmed})
            };
            let token = CancelToken::default();
            let _ = turn_token_tx.send(Some(token.clone()));
            let result = peer_prompt(args, &token).await;
            let _ = turn_token_tx.send(None);
            match result {
                Ok(value) if value["action"] == "prompt" => {
                    println!("\nRemote turn: {}", value["stop_reason"])
                }
                result => println!("{}", crate::peer_slash::render(result, false)),
            }
            continue;
        }

        // Intercept `/skill:<plugin>:<skill>`, `/cmd:<plugin>:<command>`, and
        // `/agent:<plugin>:<agent>` BEFORE the built-in slash-command parser
        // below, for the same reason `handle_prompt_request` (ACP mode) does:
        // `parse_slash`'s catch-all `other => Unknown command: /{other}` arm
        // matches every `/`-prefixed line, so it would swallow
        // `/skill:demo:greet` as an "unknown command" before this branch ever
        // ran. Unlike the built-in commands below, a resolved invocation does
        // NOT print-and-continue: it rewrites `effective_text` and falls
        // through into the normal turn below, so the model actually runs
        // against the resolved skill/command/agent content. `/agent`
        // additionally switches the session's system prompt immediately;
        // with no trailing description there is nothing to run, so that case
        // still prints a confirmation and `continue`s like a slash command.
        let mut effective_text = trimmed.to_string();
        if from_source {
            // Text printed by an input source is plain input: never a `/command`, `!escape` or
            // plugin invocation.
        } else if let Some(parsed) = crate::plugin_invoke::parse(trimmed) {
            match parsed.and_then(|inv| crate::plugin_invoke::resolve(&inv)) {
                Ok(crate::plugin_invoke::PluginResolution::Prompt(text)) => {
                    effective_text = text;
                }
                Ok(crate::plugin_invoke::PluginResolution::List(listing)) => {
                    println!("{listing}");
                    continue;
                }
                Ok(crate::plugin_invoke::PluginResolution::AgentSwitch {
                    system_prompt,
                    continuation,
                }) => {
                    if let Err(e) =
                        AcpServer::switch_session_system_prompt(&state, &session_id, &system_prompt)
                            .await
                    {
                        eprintln!(
                            "{}",
                            crate::chat_color::red(
                                crate::chat_color::stderr_supports_color(),
                                &format!("Warning: failed to switch agent: {e}")
                            )
                        );
                    }
                    match continuation {
                        Some(text) => effective_text = text,
                        None => {
                            println!("Switched this session's active agent.");
                            continue;
                        }
                    }
                }
                Err(usage_or_error) => {
                    println!("{usage_or_error}");
                    continue;
                }
            }
        } else if let Some(parsed) = crate::slash::parse_slash(trimmed) {
            let is_help = parsed == Ok(crate::slash::SlashCommand::Help);
            let reply = match parsed {
                Ok(crate::slash::SlashCommand::Input(cmd)) => {
                    if matches!(cmd, crate::slash::InputCommand::Start { .. }) && keyboard.is_none()
                    {
                        keyboard = Some(crate::chat_input::spawn_plain_keyboard());
                    }
                    let ctx = crate::input_acp::context(&state, &session_id).await;
                    let host = crate::chat_input::ChatInputHost::new(
                        source_tx.clone(),
                        ended_tx.clone(),
                        screen.clone(),
                    );
                    crate::input_source::run_command(&ctx, cmd, Arc::new(host)).await
                }
                Ok(cmd) => {
                    crate::slash::dispatch(
                        &state,
                        &session_id,
                        cmd,
                        &None,
                        crate::slash::SlashOutputFormat::Chat,
                    )
                    .await
                }
                Err(usage) => usage,
            };
            println!("{reply}");
            if is_help {
                // `render_help` (shared with ACP mode) already documents
                // `!<command>` itself under its own "Shell Escape" section;
                // only the genuinely terminal-only extras go here.
                println!();
                println!("### Terminal Chat Mode Only");
                println!("- /peer <key> enter <sid> — Switch to a remote session; /leave returns.");
                println!();
                println!("- Ctrl-C while a `!<command>` is running — Terminate it.");
                println!("- Ctrl-C during a turn — Cancel the turn (same as `/cancel`).");
                println!("- `exit`, `quit`, Ctrl-D — End the session.");
            }
            continue;
        }

        if !from_source && let Some(command) = parse_shell_escape(trimmed) {
            if command.is_empty() {
                println!("Usage: !<command>");
            } else {
                match state.connections.prompts.enqueue(&session_id.0, "terminal-shell") {
                    Ok(ticket) => {
                        let lock = state.session_manager.turn_guard(&session_id).await;
                        if let Some(_guard) = ticket.begin(lock).await {
                            run_shell_escape(
                                command,
                                use_color,
                                &sh_pid_tx,
                                state.resolved_path.as_deref(),
                            )
                            .await;
                        }
                    }
                    Err(e) => println!("{e}"),
                }
            }
            continue;
        }

        let ticket = match pending_ticket.map(Ok).unwrap_or_else(|| {
            if from_source {
                state
                    .connections
                    .prompts
                    .insert(&session_id.0, if user_insert { "client-insert" } else { "input" })
            } else {
                state.connections.prompts.enqueue(&session_id.0, "terminal")
            }
        }) {
            Ok(ticket) => ticket,
            Err(e) => {
                println!("{e}");
                continue;
            }
        };
        let lock = state.session_manager.turn_guard(&session_id).await;
        let Some(_turn_guard) = ticket.begin(lock).await else {
            continue;
        };

        // UserPromptSubmit hooks: same contract as ACP mode -- a `deny`
        // blocks the turn before the prompt enters history (the hook's
        // reason is printed instead), and any additional_context is folded
        // into the prompt text.
        let effective_text = match crate::acp_server::run_user_prompt_submit_hook(
            &state.hooks,
            &session_id,
            &cwd,
            &effective_text,
        )
        .await
        {
            Ok(text) => text,
            Err(reason) => {
                println!(
                    "{}",
                    crate::chat_color::red(crate::chat_color::stderr_supports_color(), &reason)
                );
                continue;
            }
        };

        if let Err(e) = state
            .session_manager
            .add_message(&session_id, Message::User(effective_text.clone().into()))
            .await
        {
            eprintln!(
                "{}",
                crate::chat_color::red(
                    crate::chat_color::stderr_supports_color(),
                    &format!("Warning: failed to record message: {e}")
                )
            );
        }

        let cancel_token = _turn_guard.token();
        let (usage_tx, mut usage_rx) = tokio::sync::mpsc::unbounded_channel();
        let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<PromptRequest>();

        // Only created when --stream is on; otherwise the turn's return value
        // is printed once at the end and no live deltas ever arrive.
        let (stream_sink, sd_rx) = if state.stream {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<drift_provider::StreamDelta>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let prompter: Option<Arc<dyn drift_tools::PermissionPrompter>> = if ask_mode {
            let terminal_prompter = Arc::new(TerminalPermissionPrompter::new(prompt_tx.clone()));
            if state.permissions.mode.auto_approves() {
                Some(Arc::new(drift_tools::AutoApprovingPrompter::new(terminal_prompter)))
            } else {
                Some(terminal_prompter)
            }
        } else {
            None
        };
        let user_prompter: Option<Arc<dyn drift_tools::UserPrompter>> =
            Some(Arc::new(TerminalUserPrompter::new(prompt_tx)));

        // Single consumer task for everything printed during the turn: tool
        // calls, usage updates, (when --stream is on) live provider deltas,
        // and permission/ask_user prompts. These used to be up to three
        // independently scheduled printers (two tasks plus chat_prompt.rs's
        // own spawn_blocking calls), racing on stdout with no ordering
        // guarantee between them — e.g. a permission prompt could print (and
        // block for input) before a thinking chunk from the same LLM
        // response had been printed, even though the model "thought" before
        // proposing that tool call. Since the tool-calling loop is a single
        // task that always sends tool-call/usage notifications before later
        // asking permission for one of those calls, routing all three event
        // kinds through this one channel-draining task preserves that
        // ordering: each is just an item in the same strictly-ordered queue,
        // handled one at a time. A `mid_line` flag additionally guarantees no
        // full line ever lands mid-way through unterminated streamed text.
        // Returns the final `mid_line` state so the caller knows whether to
        // close the line before printing anything else.
        let answer_keyboard = keyboard.clone();
        let answer_cancel = cancel_token.clone();
        let render_handle = tokio::spawn(async move {
            use std::io::Write;
            let mut sd_rx = sd_rx;
            let mut stream_open = sd_rx.is_some();
            let mut usage_open = true;
            let mut mid_line = false;
            let mut thinking = String::new();
            // Whitespace-only text deltas are buffered rather than printed:
            // some models (agnes-2.0-flash) emit only newlines on the text
            // channel during tool-calling steps (real content is in
            // reasoning), which would render as stray blank lines. Flushed as
            // a prefix of the next real text delta, dropped at stream end.
            let mut pending_ws = String::new();
            let mut flush_deadline: Option<tokio::time::Instant> = None;

            fn print_line(mid_line: &mut bool, text: &str) {
                if *mid_line {
                    println!();
                    *mid_line = false;
                }
                println!("{text}");
            }

            while stream_open || usage_open {
                tokio::select! {
                    biased;
                    delta = async { sd_rx.as_mut().unwrap().recv().await }, if stream_open => {
                        match delta {
                            Some(drift_provider::StreamDelta::Activity) => continue,
                        Some(drift_provider::StreamDelta::Reasoning(r)) => {
                                thinking.push_str(&r);
                                flush_deadline = Some(
                                    tokio::time::Instant::now() + std::time::Duration::from_secs(1),
                                );
                            }
                            Some(drift_provider::StreamDelta::Text(t)) => {
                                if t.trim().is_empty() {
                                    pending_ws.push_str(&t);
                                    continue;
                                }
                                if !thinking.is_empty() {
                                    print_line(
                                        &mut mid_line,
                                        &crate::chat_color::dim(
                                            use_color,
                                            &format!("💭 thinking: {}", std::mem::take(&mut thinking)),
                                        ),
                                    );
                                }
                                flush_deadline = None;
                                print!("{}{t}", std::mem::take(&mut pending_ws));
                                let _ = std::io::stdout().flush();
                                mid_line = true;
                            }
                            None => {
                                if !thinking.is_empty() {
                                    print_line(
                                        &mut mid_line,
                                        &crate::chat_color::dim(
                                            use_color,
                                            &format!("💭 thinking: {}", std::mem::take(&mut thinking)),
                                        ),
                                    );
                                }
                                stream_open = false;
                            }
                        }
                    }
                    _ = async { tokio::time::sleep_until(flush_deadline.unwrap()).await }, if flush_deadline.is_some() => {
                        print_line(
                            &mut mid_line,
                            &crate::chat_color::dim(
                                use_color,
                                &format!("💭 thinking: {}", std::mem::take(&mut thinking)),
                            ),
                        );
                        flush_deadline = None;
                    }
                    notification = usage_rx.recv(), if usage_open => {
                        match notification {
                            Some(n) => {
                                if let Some(text) =
                                    crate::chat_render::render_notification(&n, use_color)
                                {
                                    print_line(&mut mid_line, &text);
                                }
                            }
                            None => usage_open = false,
                        }
                    }
                    request = prompt_rx.recv() => {
                        match request {
                            Some(PromptRequest::Permission { header, args_line, reply }) => {
                                print_line(&mut mid_line, &crate::chat_color::yellow(use_color, &header));
                                println!("{}", crate::chat_color::dim(use_color, &args_line));
                                println!(
                                    "{}",
                                    crate::chat_color::dim(
                                        use_color,
                                        "[y]es-once / [a]lways / [n]o-once / [N]ever — append a reason, e.g. \"n use curl instead\""
                                    )
                                );
                                print!("> ");
                                let _ = std::io::stdout().flush();
                                // A real terminal echoes the typed answer + Enter, but
                                // piped/non-tty stdin (scripts, tests) doesn't — so this
                                // process's own last write is still "> " with no newline
                                // either way. Mark mid_line true so whatever prints next
                                // (e.g. this same tool call's completion notification)
                                // gets its own line instead of landing right after "> ".
                                mid_line = true;
                                let answer = crate::chat_input::read_answer(&answer_keyboard, &answer_cancel).await;
                                let _ = reply.send(map_permission_answer(&answer));
                            }
                            Some(PromptRequest::Secret { purpose, reply }) => {
                                print_line(
                                    &mut mid_line,
                                    &crate::chat_color::yellow(
                                        use_color,
                                        &format!("{purpose}
                (input is hidden and is not sent to the model)"),
                                    ),
                                );
                                print!("> ");
                                let _ = std::io::stdout().flush();
                                mid_line = true;
                                let answer = tokio::task::spawn_blocking(crate::chat_prompt::read_secret_blocking).await.unwrap_or_default();
                                println!();
                                let _ = reply.send((!answer.is_empty()).then_some(answer));
                            }
                            Some(PromptRequest::ExternalAuth { message }) => {
                                print_line(
                                    &mut mid_line,
                                    &crate::chat_color::yellow(use_color, &format!("❓ {message}")),
                                );
                                println!("Waiting for browser authorization (Ctrl-C to cancel).");
                            }
                            Some(PromptRequest::Question { question, options, reply }) => {
                                print_line(
                                    &mut mid_line,
                                    &crate::chat_color::yellow(use_color, &format!("❓ {question}")),
                                );
                                for (i, opt) in options.iter().enumerate() {
                                    println!(
                                        "{}",
                                        crate::chat_color::dim(
                                            use_color,
                                            &format!("  [{}] {}", i + 1, opt)
                                        )
                                    );
                                }
                                println!(
                                    "{}",
                                    crate::chat_color::dim(
                                        use_color,
                                        "  (optionally add free text after the number, e.g. \
                                         \"2 but keep the budget under $500\")"
                                    )
                                );
                                print!("> ");
                                let _ = std::io::stdout().flush();
                                mid_line = true;
                                let answer = crate::chat_input::read_answer(&answer_keyboard, &answer_cancel).await;
                                let _ = reply.send(map_question_answer(&answer, &options));
                            }
                            None => {}
                        }
                    }
                }
            }
            mid_line
        });

        state.cancellations.lock().await.insert(session_id.0.clone(), cancel_token.clone());
        // Expose the token to the Ctrl-C watcher for the duration of the turn.
        let _ = turn_token_tx.send(Some(cancel_token.clone()));

        let turn = AcpServer::run_tool_calling_loop(
            state.clone(),
            &session_id,
            stream_sink,
            Some(usage_tx),
            prompter,
            user_prompter,
        );

        // Catch panics at the turn boundary: the turn is awaited inline on
        // the REPL task, so an uncaught panic would unwind through `run_chat`
        // into `main` and exit the process. Tool `execute` panics are already
        // contained by `execute_tool_calls`' spawn_blocking; this guards
        // everything else in the turn.
        let turn = {
            use futures::FutureExt;
            std::panic::AssertUnwindSafe(turn).catch_unwind()
        };
        let mut interrupted_by_input = false;
        let result = {
            tokio::pin!(turn);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => break None,
                    Some(text) = source_rx.recv() => {
                        match state.connections.prompts.insert(&session_id.0,"input") {
                            Ok(ticket)=>{ pending.push_front((text,ticket)); interrupted_by_input=true; break None; },
                            Err(e)=>println!("Input prompt rejected: {e}"),
                        }
                    }
                    r = &mut turn => break Some(r.unwrap_or_else(|payload| {
                        Err(crate::acp_server::AcpServerError::Internal(format!(
                            "turn panicked: {}",crate::acp_server::panic_message(payload.as_ref())
                        )))
                    })),
                }
            }
        };
        state.cancellations.lock().await.remove(&session_id.0);
        let _ = turn_token_tx.send(None);
        // Both channels close once run_tool_calling_loop returns (usage_tx
        // and stream_sink were moved into it); await so all buffered output
        // finishes printing before the turn's final text prints below.
        let mid_line = render_handle.await.unwrap_or(false);

        // Save messages to disk after each turn, mirroring the ACP path
        // (acp_server.rs) — without this, a resumed session's history is
        // empty even though the in-memory conversation happened.
        let use_stderr_color = crate::chat_color::stderr_supports_color();
        if let Err(e) = state.session_manager.save_messages(&session_id).await {
            eprintln!(
                "{}",
                crate::chat_color::red(
                    use_stderr_color,
                    &format!("Warning: failed to save session messages: {e}")
                )
            );
        }

        if mid_line {
            // The reply was streamed token-by-token above without a
            // trailing newline per chunk; close the line before anything
            // else prints (including the match arms below).
            println!();
        }
        match result {
            None if interrupted_by_input => {
                println!("{}", crate::chat_color::yellow(use_color, "(interrupted by input)"))
            }
            None => println!("{}", crate::chat_color::yellow(use_color, "(cancelled)")),
            Some(Ok(final_text)) => {
                if !state.stream && !final_text.is_empty() {
                    println!("{final_text}");
                }
            }
            Some(Err(e)) => {
                eprintln!("{}", crate::chat_color::red(use_stderr_color, &format!("Error: {e}")))
            }
        }
    }

    // Input sources and background commands die with the session.
    if state.session_manager.cancel_all_background_tasks(&session_id).await > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    // SessionEnd hooks: the REPL is exiting (exit/quit/Ctrl-D), the chat-mode
    // equivalent of ACP's `session/close`.
    crate::acp_server::run_session_end_hook(&state.hooks, &session_id, "exit").await;

    Ok(())
}

/// Spawns the Ctrl-C watcher described in `run_chat`: runs for the whole
/// session's lifetime, acting on each Ctrl-C by priority — kill the
/// currently-running `!<command>` child if there is one, else cancel the
/// in-flight turn if there is one, else do nothing.
fn spawn_ctrl_c_watcher(
    mut sh_pid_rx: tokio::sync::watch::Receiver<Option<u32>>,
    mut turn_token_rx: tokio::sync::watch::Receiver<Option<CancelToken>>,
    use_color: bool,
) {
    tokio::spawn(async move {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                // Signal registration failures tend to repeat; back off so a
                // persistent failure doesn't turn this loop into a busy spin.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            let active_pid = *sh_pid_rx.borrow_and_update();
            if let Some(pid) = active_pid {
                println!("{}", crate::chat_color::yellow(use_color, "killing command"));
                kill_shell_child(pid).await;
                continue;
            }
            let turn_token = turn_token_rx.borrow_and_update().clone();
            if let Some(token) = turn_token
                && !token.is_cancelled()
            {
                println!("{}", crate::chat_color::yellow(use_color, "cancelling turn"));
                token.cancel();
            }
        }
    });
}

/// Kills a `!<command>` child's process group (unix) or the child itself
/// (elsewhere) outright. One Ctrl-C is a definitive "stop it", not a
/// negotiation, so this always sends the signal the target can't ignore —
/// there's no escalation, since a second Ctrl-C while nothing is running
/// (including right after this one fires) does nothing. Takes a bare pid
/// rather than `&mut Child` so the caller (the Ctrl-C watcher, a separate
/// task from the one awaiting `child.wait()`) never needs to share mutable
/// access to the `Child`.
async fn kill_shell_child(pid: u32) {
    #[cfg(unix)]
    {
        let _ =
            tokio::process::Command::new("kill").arg("-KILL").arg(format!("-{pid}")).status().await;
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::process::Command::new("taskkill")
            .arg("/PID")
            .arg(pid.to_string())
            .arg("/F")
            .status()
            .await;
    }
}

/// Runs a `!<command>` escape: spawns the command directly via `sh -c`,
/// bypassing the LLM/tool loop and its permission prompt entirely, since the
/// human typed it themselves and is watching it run. Stdio is inherited
/// (tokio's default) so it behaves like a normal foreground command — it can
/// print interactively and read from stdin. The child is placed in its own
/// process group (unix) so a terminal-generated Ctrl-C reaches only drift's
/// own process, not the child; `spawn_ctrl_c_watcher` forwards it explicitly
/// via `sh_pid_tx`/`kill_shell_child` instead.
async fn run_shell_escape(
    command: &str,
    use_color: bool,
    sh_pid_tx: &tokio::sync::watch::Sender<Option<u32>>,
    path_override: Option<&std::ffi::OsStr>,
) {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(command);
    if let Some(path) = path_override {
        cmd.env("PATH", path);
    }
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "{}",
                crate::chat_color::red(
                    crate::chat_color::stderr_supports_color(),
                    &format!("Failed to spawn command: {e}")
                )
            );
            return;
        }
    };

    let _ = sh_pid_tx.send(child.id());
    let status = child.wait().await;
    let _ = sh_pid_tx.send(None);

    match status {
        Ok(s) if s.success() => {
            println!("{}", crate::chat_color::green(use_color, "✅ command completed"));
        }
        Ok(s) => {
            println!(
                "{}",
                crate::chat_color::red(
                    use_color,
                    &format!("❌ command exited: {}", describe_exit(&s))
                )
            );
        }
        Err(e) => {
            println!(
                "{}",
                crate::chat_color::red(use_color, &format!("❌ failed to wait for command: {e}"))
            );
        }
    }
}

/// Describes an `ExitStatus` as `code N` or (unix only) `signal N`, for the
/// `!sh` completion message.
fn describe_exit(status: &std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return format!("signal {sig}");
        }
    }
    "unknown".to_string()
}

/// Index of the first message after the most recent compaction summary, or
/// `0` if the session was never compacted. `/compact` (`AcpServer::compact_once`)
/// inserts a `[User marker, Assistant "Understood."]` pair in place of the
/// messages it summarized — everything from that pair onward is the literal
/// (non-summarized) tail of the conversation.
fn last_compaction_boundary(messages: &[Message]) -> usize {
    for (i, msg) in messages.iter().enumerate().rev() {
        if let Message::User(u) = msg
            && u.content.starts_with(drift_core::compaction::COMPACTION_MARKER)
        {
            return (i + 2).min(messages.len());
        }
    }
    0
}

/// Renders the messages kept since the last compaction (or the whole
/// history, if none happened yet) for display before the user types
/// anything, so resuming a session shows what's actually still in context.
/// Uses the same `[role] text` shape as the `/recent` slash command.
fn render_kept_history(messages: &[Message]) -> Vec<String> {
    let start = last_compaction_boundary(messages);
    messages[start..]
        .iter()
        .filter(|m| !matches!(m, Message::System(_)))
        .map(|m| {
            let (role, text) = drift_core::session::preview_of(m);
            format!("[{role}] {text}")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aisdk::core::messages::AssistantMessage;

    fn user(text: &str) -> Message {
        Message::User(text.to_string().into())
    }

    fn assistant(text: &str) -> Message {
        Message::Assistant(AssistantMessage::from(text.to_string()))
    }

    fn system(text: &str) -> Message {
        Message::System(text.to_string().into())
    }

    #[test]
    fn boundary_is_zero_when_never_compacted() {
        let messages = vec![system("sys"), user("hi"), assistant("hello")];
        assert_eq!(last_compaction_boundary(&messages), 0);
    }

    #[test]
    fn boundary_skips_marker_and_understood_reply() {
        let marker = format!("{} some summary", drift_core::compaction::COMPACTION_MARKER);
        let messages = vec![
            system("sys"),
            user(&marker),
            assistant("Understood."),
            user("what's next?"),
            assistant("Let's continue."),
        ];
        assert_eq!(last_compaction_boundary(&messages), 3);
    }

    #[test]
    fn boundary_uses_the_most_recent_marker_when_compacted_twice() {
        let marker = format!("{} summary", drift_core::compaction::COMPACTION_MARKER);
        let messages = vec![
            user(&marker),
            assistant("Understood."),
            user("first follow-up"),
            user(&marker),
            assistant("Understood."),
            user("second follow-up"),
        ];
        assert_eq!(last_compaction_boundary(&messages), 5);
    }

    #[test]
    fn render_kept_history_skips_system_and_compacted_messages() {
        let marker = format!("{} some summary", drift_core::compaction::COMPACTION_MARKER);
        let messages = vec![
            system("sys"),
            user(&marker),
            assistant("Understood."),
            user("hello"),
            assistant("hi there"),
        ];
        assert_eq!(render_kept_history(&messages), vec!["[user] hello", "[assistant] hi there"]);
    }

    #[test]
    fn render_kept_history_returns_empty_for_fresh_session() {
        let messages = vec![system("sys")];
        assert!(render_kept_history(&messages).is_empty());
    }

    // `parse_shell_escape` itself now lives in `shell_escape.rs` (shared
    // with the ACP-mode execution path) and is tested there.

    #[test]
    fn describes_exit_code() {
        let status = std::process::Command::new("sh").arg("-c").arg("exit 3").status().unwrap();
        assert_eq!(describe_exit(&status), "code 3");
    }

    #[cfg(unix)]
    #[test]
    fn describes_exit_signal() {
        let status =
            std::process::Command::new("sh").arg("-c").arg("kill -TERM $$").status().unwrap();
        assert_eq!(describe_exit(&status), "signal 15");
    }
}

/// Peer management runs outside the model turn and its printer queue.
/// Credentials use masked input rather than editor history.
struct DirectPeerPrompter {
    keyboard: Option<crate::chat_input::SharedKeyboard>,
    cancel: CancelToken,
}

#[async_trait::async_trait]
impl drift_tools::UserPrompter for DirectPeerPrompter {
    async fn ask_question(
        &self,
        question: &str,
        options: &[String],
    ) -> Option<drift_tools::UserAnswer> {
        println!("{question}");
        for (index, option) in options.iter().enumerate() {
            println!("  [{}] {option}", index + 1);
        }
        let answer = crate::chat_input::read_answer(&self.keyboard, &self.cancel).await;
        if self.cancel.is_cancelled() {
            return None;
        }
        map_question_answer(&answer, options)
    }
    async fn ask_secret(&self, purpose: &str) -> Option<String> {
        if self.keyboard.is_some() {
            println!(
                "Masked peer credentials require the terminal editor; restart without /input sources."
            );
            return None;
        }
        println!("{purpose}\n(input is hidden and is not sent to the model)");
        let answer =
            tokio::task::spawn_blocking(crate::chat_prompt::read_secret_blocking).await.ok()?;
        (!answer.is_empty() && !self.cancel.is_cancelled()).then_some(answer)
    }
    async fn wait_for_external_auth(&self, message: &str) {
        println!("{message}\nWaiting for browser authorization (Ctrl-C to cancel).");
        self.cancel.cancelled().await;
    }
}

async fn peer_prompt(
    args: serde_json::Value,
    token: &CancelToken,
) -> Result<serde_json::Value, String> {
    crate::agent_conn::talk_cancellable(&args, token).await
}

struct PeerFocus {
    key: String,
    id: String,
    printer: tokio::task::JoinHandle<()>,
}
impl Drop for PeerFocus {
    fn drop(&mut self) {
        self.printer.abort();
    }
}
impl PeerFocus {
    fn new<P: rustyline::ExternalPrinter + Send + 'static>(
        key: String,
        id: String,
        mut updates: tokio::sync::broadcast::Receiver<serde_json::Value>,
        mut printer: Option<P>,
    ) -> Self {
        let target = id.clone();
        let task = tokio::spawn(async move {
            loop {
                let (text, closed) = match updates.recv().await {
                    Ok(frame) if frame["method"] == "_peer/disconnected" => (
                        "Remote connection closed. /leave returns to the local session.\n"
                            .to_string(),
                        true,
                    ),
                    Ok(frame)
                        if frame["method"] == crate::acp_server::SESSION_REVOKED_METHOD
                            && frame["params"]["sessionId"] == target =>
                    {
                        (
                            "Remote session access ended. /leave returns to the local session.\n"
                                .to_string(),
                            true,
                        )
                    }
                    Ok(frame) if frame["params"]["sessionId"] == target => {
                        let update = &frame["params"]["update"];
                        if !matches!(
                            update["sessionUpdate"].as_str(),
                            Some(
                                "agent_message_chunk"
                                    | "agent_thought_chunk"
                                    | "user_message_chunk"
                            )
                        ) {
                            continue;
                        }
                        let Some(text) = update["content"]["text"].as_str() else { continue };
                        (
                            text.chars()
                                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                                .collect::<String>(),
                            false,
                        )
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        (format!("\n[{n} remote updates skipped]\n"), false)
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                if let Some(p) = printer.as_mut() {
                    let _ = p.print(text);
                } else {
                    use std::io::Write;
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                }
                if closed {
                    break;
                }
            }
        });
        Self { key, id, printer: task }
    }
}
