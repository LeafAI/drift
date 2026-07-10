//! Interactive terminal chat mode: reads a line, drives one turn through the
//! same session/tool-calling machinery `drift acp` uses, and prints the
//! result as plain text — no ACP JSON-RPC involved.

use crate::acp_permission::PermissionRuntime;
use crate::acp_server::{AcpServer, CancelToken, ServerState};
use crate::chat_prompt::{
    PromptRequest, TerminalPermissionPrompter, TerminalUserPrompter, map_permission_answer,
    map_question_answer, read_line_blocking,
};
use crate::config;
use crate::{AcpArgs, auto_connect_mcp_servers, build_tool_registry, derive_project_name};
use aisdk::core::messages::Message;
use drift_core::{SessionId as DriftSessionId, SessionManager};
use drift_provider::DriftProviderConfig;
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
    let provider_name = cfg.resolve_provider(args.provider.as_deref());
    let provider_type = cfg
        .providers
        .get(&provider_name)
        .map(|pc| pc.effective_type(&provider_name))
        .unwrap_or_else(|| provider_name.clone());
    let model = cfg.resolve_model(&provider_name, args.model.as_deref());
    let api_key = cfg.resolve_api_key(&provider_name, args.api_key.as_deref());
    let base_url = cfg.resolve_base_url(&provider_name, args.base_url.as_deref());
    let stream_include_usage =
        cfg.providers.get(&provider_name).map(|pc| pc.stream_include_usage).unwrap_or(false);
    let context_window = cfg.providers.get(&provider_name).and_then(|pc| pc.context_window);

    let mut provider_config = DriftProviderConfig::new(provider_type, model)
        .with_stream_include_usage(stream_include_usage);
    if let Some(cw) = context_window {
        provider_config = provider_config.with_context_window(cw);
    }
    if let Some(k) = api_key {
        provider_config = provider_config.with_api_key(k);
    }
    if let Some(url) = base_url {
        provider_config = provider_config.with_base_url(url);
    }

    let tool_registry = build_tool_registry(&cfg);

    let project_name = derive_project_name();
    let session_manager = if args.no_session_persistence {
        SessionManager::new()
    } else {
        SessionManager::with_persistence(
            dirs::home_dir().ok_or("HOME directory not found")?.join(".drift"),
            project_name,
        )
    };

    let compaction =
        cfg.providers.get(&provider_name).map(|pc| pc.compaction.clone()).unwrap_or_default();

    let mcp_client_manager = McpClientManager::new();
    auto_connect_mcp_servers(&mcp_client_manager).await;

    let permission_runtime =
        PermissionRuntime::new(cfg.permission_mode(), cfg.classify_permission_set());
    let turn_timeout = cfg.turn_timeout_seconds.map(std::time::Duration::from_secs);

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
    )
    .map_err(|e| format!("Failed to build chat session state: {}", e))?;

    Ok(server.into_state())
}

/// Runs the interactive terminal chat REPL. Reuses the same tool-calling
/// loop `drift acp` drives per turn (`AcpServer::run_tool_calling_loop`),
/// but reads input from a line editor and renders progress as plain text
/// instead of speaking ACP JSON-RPC.
pub(crate) async fn run_chat(args: AcpArgs) -> Result<(), Box<dyn Error>> {
    let state = build_chat_state(&args).await?;

    let session_id_str = args
        .session
        .clone()
        .unwrap_or_else(|| chrono::Utc::now().format("%y%m%d%H%M%S").to_string());
    let session_id = DriftSessionId(session_id_str.clone());

    if !state.session_manager.session_exists(&session_id).await {
        let restored = state.session_manager.restore_session(&session_id).await;
        if restored.is_none() {
            state
                .session_manager
                .create_session_with_id(&session_id_str, "Chat Session".to_string())
                .await;
        }
    }
    // Covers both a brand-new session and a restored session whose disk
    // state has metadata.json but no messages.json (e.g. a session from
    // before messages were persisted after each turn) — either way it needs
    // its system prompt seeded before the first turn runs.
    if state.session_manager.message_count(&session_id).await.unwrap_or(0) == 0 {
        state
            .session_manager
            .add_message(&session_id, Message::System(state.system_prompt.as_str().into()))
            .await
            .ok();
    }

    let history = state.session_manager.get_messages(&session_id).await.unwrap_or_default();
    let kept_history = render_kept_history(&history);
    println!(
        "[🌊 {session_id_str} · model: {} · messages: {} — type 'exit' or Ctrl-D to quit.]\n",
        state.model,
        kept_history.len()
    );

    if !kept_history.is_empty() {
        println!("── conversation so far ──");
        for line in &kept_history {
            println!("{line}");
        }
        println!();
    }

    let mut editor = rustyline::DefaultEditor::new()?;
    let ask_mode = state.permissions.mode == crate::config::PermissionMode::Ask;

    loop {
        let line = match editor.readline("> ") {
            Ok(l) => l,
            Err(rustyline::error::ReadlineError::Eof) => break,
            Err(rustyline::error::ReadlineError::Interrupted) => break,
            Err(e) => return Err(Box::new(e)),
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let _ = editor.add_history_entry(trimmed);
        if trimmed == "exit" || trimmed == "quit" {
            break;
        }

        if let Some(parsed) = crate::slash::parse_slash(trimmed) {
            let reply = match parsed {
                Ok(cmd) => crate::slash::dispatch(&state, &session_id, cmd, &None).await,
                Err(usage) => usage,
            };
            println!("{reply}");
            continue;
        }

        if let Err(e) = state
            .session_manager
            .add_message(&session_id, Message::User(trimmed.to_string().into()))
            .await
        {
            eprintln!("Warning: failed to record message: {e}");
        }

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
            Some(Arc::new(TerminalPermissionPrompter::new(prompt_tx.clone())))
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
        let render_handle = tokio::spawn(async move {
            use std::io::Write;
            let mut sd_rx = sd_rx;
            let mut stream_open = sd_rx.is_some();
            let mut usage_open = true;
            let mut mid_line = false;
            let mut thinking = String::new();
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
                            Some(drift_provider::StreamDelta::Reasoning(r)) => {
                                thinking.push_str(&r);
                                flush_deadline = Some(
                                    tokio::time::Instant::now() + std::time::Duration::from_secs(1),
                                );
                            }
                            Some(drift_provider::StreamDelta::Text(t)) => {
                                if !thinking.is_empty() {
                                    print_line(
                                        &mut mid_line,
                                        &format!("💭 thinking: {}", std::mem::take(&mut thinking)),
                                    );
                                }
                                flush_deadline = None;
                                print!("{t}");
                                let _ = std::io::stdout().flush();
                                mid_line = true;
                            }
                            None => {
                                if !thinking.is_empty() {
                                    print_line(
                                        &mut mid_line,
                                        &format!("💭 thinking: {}", std::mem::take(&mut thinking)),
                                    );
                                }
                                stream_open = false;
                            }
                        }
                    }
                    _ = async { tokio::time::sleep_until(flush_deadline.unwrap()).await }, if flush_deadline.is_some() => {
                        print_line(
                            &mut mid_line,
                            &format!("💭 thinking: {}", std::mem::take(&mut thinking)),
                        );
                        flush_deadline = None;
                    }
                    notification = usage_rx.recv(), if usage_open => {
                        match notification {
                            Some(n) => {
                                if let Some(text) = crate::chat_render::render_notification(&n) {
                                    print_line(&mut mid_line, &text);
                                }
                            }
                            None => usage_open = false,
                        }
                    }
                    request = prompt_rx.recv() => {
                        match request {
                            Some(PromptRequest::Permission { header, args_line, reply }) => {
                                print_line(&mut mid_line, &header);
                                println!("{args_line}");
                                println!("[y]es-once / [a]lways / [n]o-once / [N]ever");
                                print!("> ");
                                let _ = std::io::stdout().flush();
                                // A real terminal echoes the typed answer + Enter, but
                                // piped/non-tty stdin (scripts, tests) doesn't — so this
                                // process's own last write is still "> " with no newline
                                // either way. Mark mid_line true so whatever prints next
                                // (e.g. this same tool call's completion notification)
                                // gets its own line instead of landing right after "> ".
                                mid_line = true;
                                let answer = tokio::task::spawn_blocking(read_line_blocking)
                                    .await
                                    .unwrap_or_default();
                                let _ = reply.send(map_permission_answer(&answer));
                            }
                            Some(PromptRequest::Question { question, options, reply }) => {
                                print_line(&mut mid_line, &format!("❓ {question}"));
                                for (i, opt) in options.iter().enumerate() {
                                    println!("  [{}] {}", i + 1, opt);
                                }
                                print!("> ");
                                let _ = std::io::stdout().flush();
                                mid_line = true;
                                let answer = tokio::task::spawn_blocking(read_line_blocking)
                                    .await
                                    .unwrap_or_default();
                                let _ = reply.send(map_question_answer(&answer, &options));
                            }
                            None => {}
                        }
                    }
                }
            }
            mid_line
        });

        let cancel_token = CancelToken::default();
        state.cancellations.lock().await.insert(session_id.0.clone(), cancel_token.clone());

        let turn = AcpServer::run_tool_calling_loop(
            state.clone(),
            &session_id,
            stream_sink,
            Some(usage_tx),
            prompter,
            user_prompter,
        );

        let result = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => None,
            r = turn => Some(r),
        };
        state.cancellations.lock().await.remove(&session_id.0);
        // Both channels close once run_tool_calling_loop returns (usage_tx
        // and stream_sink were moved into it); await so all buffered output
        // finishes printing before the turn's final text prints below.
        let mid_line = render_handle.await.unwrap_or(false);

        // Save messages to disk after each turn, mirroring the ACP path
        // (acp_server.rs) — without this, a resumed session's history is
        // empty even though the in-memory conversation happened.
        if let Err(e) = state.session_manager.save_messages(&session_id).await {
            eprintln!("Warning: failed to save session messages: {e}");
        }

        if mid_line {
            // The reply was streamed token-by-token above without a
            // trailing newline per chunk; close the line before anything
            // else prints (including the match arms below).
            println!();
        }
        match result {
            None => println!("(cancelled)"),
            Some(Ok(final_text)) => {
                if !state.stream && !final_text.is_empty() {
                    println!("{final_text}");
                }
            }
            Some(Err(e)) => eprintln!("Error: {e}"),
        }
    }

    Ok(())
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
}
