//! User-facing ACP slash commands.
//!
//! [`parse_slash`] recognizes a leading `/command` in prompt text and returns
//! a structured [`SlashCommand`]; [`dispatch`] performs the command's side
//! effect against the session and returns the reply text streamed back to the
//! client. [`command_specs`] is the advertised command list.

use crate::acp_server::{AcpServer, ServerState};
use agent_client_protocol::schema::{
    AvailableCommand, AvailableCommandInput, SessionNotification, UnstructuredCommandInput,
};
use drift_core::SessionId as DriftSessionId;
use tokio::sync::mpsc::UnboundedSender;

/// A parsed user slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    /// `/compact` — summarize older messages to free context.
    Compact,
    /// `/recent [n [yymmddhhmm]]` — list previews of recent messages.
    Recent { n: usize, before: Option<chrono::DateTime<chrono::Utc>> },
    /// `/mark n[,n..]` — protect the given messages from compaction.
    Mark { indices: Vec<usize> },
    /// `/unmark n[,n..]` — allow the given messages to be compacted again.
    Unmark { indices: Vec<usize> },
    /// `/help` — list the available commands.
    Help,
}

fn recent_usage() -> String {
    "Usage: /recent [n [yymmddhhmm]] — list the n most recent messages, \
     optionally anchored at or before the given local time."
        .to_string()
}

fn mark_usage(cmd: &str) -> String {
    format!("Usage: /{cmd} n[,n..] — one or more 0-based message indices.")
}

/// Parses a comma- and/or whitespace-separated list of `usize` indices.
/// Returns `Err(())` on any non-numeric token.
fn parse_indices(s: &str) -> Result<Vec<usize>, ()> {
    let mut out = Vec::new();
    for tok in s.split(|c: char| c == ',' || c.is_whitespace()) {
        if tok.is_empty() {
            continue;
        }
        out.push(tok.parse::<usize>().map_err(|_| ())?);
    }
    Ok(out)
}

/// Parses a `yymmddhhmm` string as a **local** wall-clock time, converting to
/// UTC. Returns `None` on a malformed or ambiguous timestamp.
fn parse_local_ts(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::TimeZone;
    let naive = chrono::NaiveDateTime::parse_from_str(s, "%y%m%d%H%M").ok()?;
    let local = chrono::Local.from_local_datetime(&naive).single()?;
    Some(local.with_timezone(&chrono::Utc))
}

/// Parses prompt text as a slash command.
///
/// Returns `None` when `text` is not a slash command (a normal prompt),
/// `Some(Ok(cmd))` for a recognized command, and `Some(Err(usage))` for a
/// malformed known command or an unknown command.
pub fn parse_slash(text: &str) -> Option<Result<SlashCommand, String>> {
    let trimmed = text.trim_start();
    let rest = trimmed.strip_prefix('/')?;
    let name = rest.split_whitespace().next().unwrap_or("");
    // Everything after the command word, for argument parsing.
    let args = rest[name.len()..].trim();

    match name {
        "compact" => Some(Ok(SlashCommand::Compact)),
        "recent" => {
            let mut tokens = args.split_whitespace();
            let n = match tokens.next() {
                None => 10,
                Some(a) => match a.parse::<usize>() {
                    Ok(v) => v,
                    Err(_) => return Some(Err(recent_usage())),
                },
            };
            let before = match tokens.next() {
                None => None,
                Some(ts) => match parse_local_ts(ts) {
                    Some(t) => Some(t),
                    None => return Some(Err(recent_usage())),
                },
            };
            Some(Ok(SlashCommand::Recent { n, before }))
        }
        "mark" | "unmark" => match parse_indices(args) {
            Ok(indices) if !indices.is_empty() => Some(Ok(if name == "mark" {
                SlashCommand::Mark { indices }
            } else {
                SlashCommand::Unmark { indices }
            })),
            _ => Some(Err(mark_usage(name))),
        },
        "help" => Some(Ok(SlashCommand::Help)),
        other => Some(Err(format!("Unknown command: /{other}"))),
    }
}

/// The advertised slash-command list. ACP command names are bare (no `/`); the
/// client renders the slash.
pub fn command_specs() -> Vec<AvailableCommand> {
    vec![
        AvailableCommand::new("compact", "Summarize older messages to free up context."),
        AvailableCommand::new("recent", "List previews of recent messages.").input(
            AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("[n [yymmddhhmm]]")),
        ),
        AvailableCommand::new("mark", "Protect messages from compaction.")
            .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("n[,n..]"))),
        AvailableCommand::new("unmark", "Allow messages to be compacted again.")
            .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("n[,n..]"))),
        AvailableCommand::new("help", "List the available commands."),
    ]
}

/// Renders the shared help text listing every command in [`command_specs`],
/// e.g. `/compact — Summarize older messages to free up context.`. Both ACP
/// and chat mode dispatch this identically; chat mode appends its own
/// terminal-only extras (`!sh`, `exit`/`quit`) after calling this.
fn render_help() -> String {
    let mut out = String::from("Available commands:\n");
    for spec in command_specs() {
        let hint = match &spec.input {
            Some(AvailableCommandInput::Unstructured(u)) => format!(" {}", u.hint),
            _ => String::new(),
        };
        out.push_str(&format!("  /{}{hint} — {}\n", spec.name, spec.description));
    }
    out.pop(); // drop the trailing newline; callers println! the whole reply
    out
}

fn join_nums(nums: &[usize]) -> String {
    nums.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")
}

/// Executes a slash command against the session, returning the reply text.
pub async fn dispatch(
    state: &ServerState,
    session_id: &DriftSessionId,
    cmd: SlashCommand,
    usage_sink: &Option<UnboundedSender<SessionNotification>>,
) -> String {
    match cmd {
        SlashCommand::Compact => {
            let keep = std::cmp::max(2, state.compaction.keep_recent_messages);
            match AcpServer::compact_once(state, session_id, keep, usage_sink).await {
                Ok(0) => "Nothing to compact.".to_string(),
                Ok(n) => format!("Compacted {n} older message(s)."),
                Err(e) => format!("Compaction failed: {e}"),
            }
        }
        SlashCommand::Recent { n, before } => {
            match state.session_manager.recent_previews(session_id, n, before).await {
                Ok(previews) if previews.is_empty() => "No messages.".to_string(),
                Ok(previews) => previews
                    .iter()
                    .map(|p| {
                        let lock = if p.compactable { "" } else { "  🔒" };
                        format!("{}: [{}] {}{}", p.index, p.role, p.preview, lock)
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(e) => format!("Failed to list recent messages: {e}"),
            }
        }
        SlashCommand::Mark { indices } => {
            let (mut marked, mut out_of_range) = (Vec::new(), Vec::new());
            for i in indices {
                match state.session_manager.set_message_compactable(session_id, i, false).await {
                    Ok(()) => marked.push(i),
                    Err(_) => out_of_range.push(i),
                }
            }
            let _ = state.session_manager.save_messages(session_id).await;
            let mut reply = String::new();
            if !marked.is_empty() {
                reply.push_str(&format!("Marked uncompactable: {}.", join_nums(&marked)));
            }
            if !out_of_range.is_empty() {
                if !reply.is_empty() {
                    reply.push(' ');
                }
                reply.push_str(&format!("Out of range: {}.", join_nums(&out_of_range)));
            }
            reply
        }
        SlashCommand::Unmark { indices } => {
            let (mut cleared, mut out_of_range) = (Vec::new(), Vec::new());
            for i in indices {
                match state.session_manager.set_message_compactable(session_id, i, true).await {
                    Ok(()) => cleared.push(i),
                    Err(_) => out_of_range.push(i),
                }
            }
            let _ = state.session_manager.save_messages(session_id).await;
            let mut reply = String::new();
            if !cleared.is_empty() {
                reply.push_str(&format!("Marked compactable: {}.", join_nums(&cleared)));
            }
            if !out_of_range.is_empty() {
                if !reply.is_empty() {
                    reply.push(' ');
                }
                reply.push_str(&format!("Out of range: {}.", join_nums(&out_of_range)));
            }
            reply
        }
        SlashCommand::Help => render_help(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_commands() {
        assert!(matches!(parse_slash("/compact"), Some(Ok(SlashCommand::Compact))));
        assert!(matches!(
            parse_slash("/recent"),
            Some(Ok(SlashCommand::Recent { n: 10, before: None }))
        ));
        assert!(matches!(
            parse_slash("/recent 3"),
            Some(Ok(SlashCommand::Recent { n: 3, before: None }))
        ));
        // 2026-07-03 15:42 local
        assert!(matches!(
            parse_slash("/recent 5 2607031542"),
            Some(Ok(SlashCommand::Recent { n: 5, before: Some(_) }))
        ));
        assert!(
            matches!(parse_slash("/mark 4"), Some(Ok(SlashCommand::Mark { indices })) if indices == vec![4])
        );
        assert!(
            matches!(parse_slash("/mark 3,5,7"), Some(Ok(SlashCommand::Mark { indices })) if indices == vec![3,5,7])
        );
        assert!(
            matches!(parse_slash("/unmark 3, 5"), Some(Ok(SlashCommand::Unmark { indices })) if indices == vec![3,5])
        );
        assert!(matches!(parse_slash("/help"), Some(Ok(SlashCommand::Help))));
    }

    #[test]
    fn non_slash_is_none_and_bad_args_are_err() {
        assert!(parse_slash("hello").is_none());
        assert!(matches!(parse_slash("/mark x"), Some(Err(_))));
        assert!(matches!(parse_slash("/mark"), Some(Err(_)))); // empty list
        assert!(matches!(parse_slash("/recent 3 99999999"), Some(Err(_)))); // bad timestamp
        assert!(matches!(parse_slash("/bogus"), Some(Err(_))));
    }

    #[test]
    fn command_specs_lists_help_alongside_the_rest() {
        let specs = command_specs();
        let names: Vec<&str> = specs.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["compact", "recent", "mark", "unmark", "help"]);
    }

    #[test]
    fn render_help_mentions_every_command_by_name() {
        let text = render_help();
        for spec in command_specs() {
            assert!(
                text.contains(&format!("/{}", spec.name)),
                "missing /{} in help text",
                spec.name
            );
        }
    }
}
