//! User-facing ACP slash commands.
//!
//! [`parse_slash`] recognizes a leading `/command` in prompt text and returns
//! a structured [`SlashCommand`]; [`dispatch`] performs the command's side
//! effect against the session and returns the reply text streamed back to the
//! client. [`command_specs`] is the advertised command list.

use crate::acp_server::{AcpServer, DEFAULT_PLAN_CONTINUATION_PROMPT, ServerState};
use agent_client_protocol::schema::v1::{
    AvailableCommand, AvailableCommandInput, SessionNotification, UnstructuredCommandInput,
};
use aisdk::core::messages::Message;
use drift_core::MemoryEntry;
use drift_core::SessionId as DriftSessionId;
use drift_core::{NudgeCondition, NudgeConfig};
use drift_script_ai::MemoryBinding;
use tokio::sync::mpsc::UnboundedSender;

/// A parsed user slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryCommand {
    /// `/memory` or `/memory list [scope]`
    List { scope: Option<String> },
    /// `/memory add [scope] <content>`
    Add { scope: String, content: String },
    /// `/memory delete <scope> <id>`
    Delete { scope: String, id: String },
    /// `/memory promote <source> <id> <target>`
    Promote { source: String, id: String, target: String },
    /// `/memory search <query>`
    Search { query: String },
}

/// A parsed `/nudge` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NudgeCommand {
    /// `/nudge` — show the current nudge setting.
    Status,
    /// `/nudge off` — disable the nudge.
    Off,
    /// `/nudge {429|plan-not-empty[:sec]} <prompt...>` — enable the nudge for
    /// one condition. `timeout_secs` is the optional `:sec` suffix, accepted
    /// only on `plan-not-empty`.
    Set { condition: NudgeCondition, prompt: String, timeout_secs: Option<u64> },
}

/// A parsed `/task` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskCommand {
    /// `/task` — list background tasks for this session.
    List,
    /// `/task cancel <id>` — cancel a running background task by id.
    Cancel { id: String },
}

/// A parsed `/input` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputCommand {
    /// `/input` — list this session's input sources.
    List,
    /// `/input stop [<id>|<cmd>]` — stop one input source, or all of them.
    Stop { target: Option<String> },
    /// `/input <cmd> [argv...]` — start the command (unless it is already running) and read its
    /// standard output line by line as the user's input.
    Start { argv: Vec<String> },
}

/// An action to perform on a delegation before echoing its transcript,
/// parsed from the optional trailing `send <msg>`/`cancel`/`show` on
/// `/delegate <id> send <msg>`/`/delegate <id> cancel`/`/delegate <id>
/// show`. `n` is never combined with an action -- an explicit tail count
/// only ever appears on the bare view form (`/delegate <id> [n]`);
/// `send`/`cancel`/`show` always echo the default
/// [`DEFAULT_DELEGATE_FOCUS_TAIL`]-shaped view afterward (`show` doesn't use
/// `tail` at all -- see its own doc).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegateAction {
    /// `send <msg>` — forward `msg` into the delegation's own mailbox, the
    /// same mechanism its background tool-calling loop already polls
    /// between turns.
    Send { message: String },
    /// `cancel` — cancel the running delegation.
    Cancel,
    /// `show` — display the delegation's own full, untruncated original
    /// prompt plus the single latest message in its sub-session, instead of
    /// the usual last-`tail`-messages transcript dump. A compact "identity
    /// card" view for recalling what a delegation was actually asked to do
    /// and where it currently stands, without scrolling through its whole
    /// recent history.
    Show,
}

/// A parsed `/delegate` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegateCommand {
    /// `/delegate` — list every delegation this session has started.
    List,
    /// `/delegate <id> [n]`, `/delegate <id> send <msg>`,
    /// `/delegate <id> cancel`, or `/delegate <id> show` — every
    /// interaction with one specific delegation is this single,
    /// self-contained form: no persistent "focus"/attach state exists
    /// (there is no `/delegate exit`), so a plain prompt is never silently
    /// redirected into a delegation's mailbox -- sending it a message is
    /// always the explicit `send <msg>` action. `action` runs first (if
    /// present); for `send`/`cancel`/`None` the last `tail` messages of the
    /// delegation's own sub-session history are then echoed, so the caller
    /// sees the effect immediately against the real transcript. `show`
    /// instead displays the original prompt plus the single latest message
    /// (see [`DelegateAction::Show`]'s doc) -- it does not use `tail` at
    /// all. `tail` defaults to [`DEFAULT_DELEGATE_FOCUS_TAIL`] and can only
    /// be overridden on the bare view form (`/delegate <id> <n>`) --
    /// `send`/`cancel`/`show` always use the default (or, for `show`,
    /// ignore it entirely).
    Show { id: String, tail: usize, action: Option<DelegateAction> },
}

/// Default number of trailing sub-session messages `/delegate <id>` echoes
/// when no explicit count is given.
const DEFAULT_DELEGATE_FOCUS_TAIL: usize = 16;

/// A parsed user slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Peer(crate::peer_slash::PeerCommand),
    /// `/compact` — summarize older messages to free context.
    Compact,
    /// `/recent [n [yymmddhhmm]]` — list previews of recent messages.
    Recent {
        n: usize,
        before: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// `/mark n[,n..]` — protect the given messages from compaction.
    Mark {
        indices: Vec<usize>,
    },
    /// `/unmark n[,n..]` — allow the given messages to be compacted again.
    Unmark {
        indices: Vec<usize>,
    },
    /// `/help` — list the available commands.
    Help,
    /// `/memory ...` — manage the 4-scope persistent memory system.
    Memory(MemoryCommand),
    /// `/nudge ...` — configure the session's auto-nudge (off by default).
    Nudge(NudgeCommand),
    /// `/cancel` — cancel the turn currently in flight, if any.
    Cancel,
    Insert {
        text: String,
    },
    Prompt {
        id: String,
        text: String,
    },
    Queue {
        action: String,
        id: Option<String>,
    },
    /// `/task ...` — manage background tasks (e.g. `web_crawl`).
    Task(TaskCommand),
    /// `/input ...` — use a process's standard output as the user's input.
    Input(InputCommand),
    /// `/plan` — list every plan item (any status), full detail.
    Plan,
    /// `/metadata` — show metadata for the current session.
    Metadata,
    /// `/delegate ...` — list, attach to, or cancel background delegations
    /// started by the `delegate` tool.
    Delegate(DelegateCommand),
    /// `/mode [<id>]` — show the session's current/available permission
    /// modes, or switch to a named one. The same operation ACP's
    /// `session/set_mode` performs, exposed as a slash command so a chat-mode
    /// user (with no separate `session/set_mode` request available) can
    /// change enforcement mid-session too.
    Mode {
        mode_id: Option<String>,
    },
}

/// How [`dispatch`]'s reply text should be shaped for the surface it's
/// headed to. Most commands render identically either way (plain text/
/// Markdown), but a command whose payload is genuinely structured data
/// (currently only `/plan`) renders as raw JSON for a programmatic ACP
/// client and as a human-readable list for an interactive terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashOutputFormat {
    /// ACP mode: the reply is a `SessionUpdate::AgentMessageChunk` a
    /// programmatic client may parse — structured commands emit JSON.
    Acp,
    /// Interactive terminal chat mode: the reply is printed directly for a
    /// human to read — structured commands emit a rendered Markdown list.
    Chat,
}

fn recent_usage() -> String {
    "Usage: /recent [n [yymmddhhmm]] — list the n most recent messages, \
     optionally anchored at or before the given local time."
        .to_string()
}

fn mark_usage(cmd: &str) -> String {
    format!("Usage: /{cmd} n[,n..] — one or more 0-based message indices.")
}

fn task_usage() -> String {
    "Usage: /task — list background tasks; /task cancel <id> — cancel a running one.".to_string()
}

fn input_usage() -> String {
    "Usage: /input <cmd> [argv...] — read the command's stdout line by line as your input \
     (each line interrupts the current turn); /input — list sources; /input stop [<id>|<cmd>] — \
     stop one or all."
        .to_string()
}

fn delegate_usage() -> String {
    "Usage: /delegate — list every delegation started by this session; \
     /delegate <id> [n] — echo the last n (default 16) messages of its \
     own sub-session history; \
     /delegate <id> send <msg> — forward <msg> into the delegation's \
     mailbox, then echo its last 16 messages; \
     /delegate <id> cancel — cancel the delegation, then echo its last \
     16 messages; \
     /delegate <id> show — show the delegation's full original prompt \
     plus its single latest message."
        .to_string()
}

/// Splits `s` on its first run of whitespace, returning `(first_word,
/// rest)` with `rest` trimmed of any leading whitespace. `rest` is empty
/// when `s` has no whitespace at all. Shared by `/delegate`'s parser, whose
/// grammar (`<id> [n [send <msg> | cancel]]`) needs to peel off one token
/// at a time while keeping the *untouched* remainder available for `send`'s
/// message text, which itself must not be re-tokenized on whitespace (a
/// message is everything after the `send` keyword, verbatim).
fn split_first_word(s: &str) -> (&str, &str) {
    match s.split_once(char::is_whitespace) {
        Some((first, rest)) => (first, rest.trim_start()),
        None => (s, ""),
    }
}

/// Parses the optional trailing `send <msg>`/`cancel`/`show` action for
/// `/delegate <id> [n ...]`. `rest` is already trimmed and non-empty (the
/// caller only invokes this once it knows there's more after the id/tail).
fn parse_delegate_action(rest: &str) -> Result<DelegateAction, String> {
    let (keyword, message) = split_first_word(rest);
    match keyword {
        "send" if !message.is_empty() => Ok(DelegateAction::Send { message: message.to_string() }),
        "send" => Err(delegate_usage()),
        "cancel" if message.is_empty() => Ok(DelegateAction::Cancel),
        "show" if message.is_empty() => Ok(DelegateAction::Show),
        _ => Err(delegate_usage()),
    }
}

fn mode_usage() -> String {
    let known = crate::config::PermissionMode::ALL
        .iter()
        .map(|m| m.wire_id())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Usage: /mode — show the current mode and the full list; \
         /mode <id> — switch to one of: {known}."
    )
}

fn nudge_usage() -> String {
    "Usage: /nudge — show the current settings; /nudge off — disable; \
     /nudge plan-not-empty[:sec] <prompt> — when the model stops calling tools \
     while the plan still has open items, send it <prompt> and continue; with \
     the :sec suffix, also cancel a generation that returns nothing within sec \
     seconds (sec > 0) and send <prompt> as a fresh request; \
     /nudge 429 <prompt> — when the provider rejects a request with \
     HTTP 429, back off exponentially, then send <prompt> and retry; \
     /nudge plan-not-empty-once — a lighter opt-in toggle (no <prompt> needed): \
     the first time a turn stalls with open plan items, send a single built-in \
     reminder and continue, at most once per turn. All three conditions are \
     independent and may be configured together."
        .to_string()
}

/// Parses a `/nudge` condition token: `429` or `plan-not-empty[:sec]`, where
/// the optional `:sec` suffix (a positive integer, `plan-not-empty` only)
/// becomes the timeout. The legacy `{...}`-braced forms are still accepted.
/// `None` (a usage error) for unknown tokens and malformed suffixes.
///
/// `plan-not-empty-once` is deliberately *not* recognized here: unlike the
/// other conditions it takes no `<prompt>` argument, so it's special-cased
/// directly in `parse_slash`'s `"nudge"` arm (alongside `off`) rather than
/// going through this prompt-requiring path.
fn parse_nudge_condition(token: &str) -> Option<(NudgeCondition, Option<u64>)> {
    let bare = token.strip_prefix('{').and_then(|t| t.strip_suffix('}')).unwrap_or(token);
    match bare {
        "plan-not-empty" => Some((NudgeCondition::PlanNotEmpty, None)),
        "429" => Some((NudgeCondition::RateLimited, None)),
        _ => {
            let secs: u64 = bare.strip_prefix("plan-not-empty:")?.parse().ok()?;
            if secs == 0 {
                return None;
            }
            Some((NudgeCondition::PlanNotEmpty, Some(secs)))
        }
    }
}

/// Renders a nudge condition back to its `/nudge` token form.
fn nudge_condition_token(condition: NudgeCondition) -> &'static str {
    match condition {
        NudgeCondition::PlanNotEmpty => "plan-not-empty",
        NudgeCondition::RateLimited => "429",
        NudgeCondition::PlanNotEmptyOnce => "plan-not-empty-once",
    }
}

/// Renders a full nudge config back to its `/nudge` token form, including the
/// `:sec` timeout suffix when one is set.
fn nudge_config_token(config: &NudgeConfig) -> String {
    match config.timeout_secs {
        Some(secs) => format!("{}:{secs}", nudge_condition_token(config.condition)),
        None => nudge_condition_token(config.condition).to_string(),
    }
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

/// Renders a UTC timestamp as a local `yymmddhhmm` string -- the exact
/// inverse of [`parse_local_ts`], so a timestamp shown by `/delegate <id>
/// [n]` can be pasted straight back into `/recent <n> <yymmddhhmm>` to
/// anchor a view at that same moment.
fn format_local_ts(ts: &chrono::DateTime<chrono::Utc>) -> String {
    ts.with_timezone(&chrono::Local).format("%y%m%d%H%M").to_string()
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
        "peer" => Some(crate::peer_slash::parse(args).map(SlashCommand::Peer)),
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
        "cancel" | "abort" => Some(Ok(SlashCommand::Cancel)),
        "insert" => Some(if args.trim().is_empty() {
            Err("Usage: /insert <message>".into())
        } else {
            Ok(SlashCommand::Insert { text: args.trim().into() })
        }),
        "prompt" => {
            let args = args.trim_start();
            let split = args.find(char::is_whitespace).unwrap_or(args.len());
            let id = &args[..split];
            let text = args[split..].trim_start();
            Some(if id.is_empty() || text.is_empty() {
                Err("Usage: /prompt <session_id> <message>".into())
            } else {
                Ok(SlashCommand::Prompt { id: id.into(), text: text.into() })
            })
        }
        "queue" => {
            let words = args.split_whitespace().collect::<Vec<_>>();
            Some(match words.as_slice() {
                [] | ["list"] => Ok(SlashCommand::Queue { action: "list".into(), id: None }),
                ["clear"] => Ok(SlashCommand::Queue { action: "clear".into(), id: None }),
                ["remove", id] => {
                    Ok(SlashCommand::Queue { action: "remove".into(), id: Some(id.to_string()) })
                }
                _ => Err("Usage: /queue [list | remove <id> | clear]".into()),
            })
        }
        "plan" => Some(Ok(SlashCommand::Plan)),
        "metadata" => Some(Ok(SlashCommand::Metadata)),
        "mode" => {
            let mode_id = args.split_whitespace().next().map(|s| s.to_string());
            Some(Ok(SlashCommand::Mode { mode_id }))
        }
        "task" => {
            let mut tokens = args.split_whitespace();
            match tokens.next() {
                None => Some(Ok(SlashCommand::Task(TaskCommand::List))),
                Some("cancel") => match tokens.next() {
                    Some(id) => {
                        Some(Ok(SlashCommand::Task(TaskCommand::Cancel { id: id.to_string() })))
                    }
                    None => Some(Err(task_usage())),
                },
                Some(other) => Some(Err(format!("Unknown /task subcommand: {other}"))),
            }
        }
        "input" => {
            if args.is_empty() {
                return Some(Ok(SlashCommand::Input(InputCommand::List)));
            }
            let (first, rest) = split_first_word(args);
            if first == "stop" {
                let target = (!rest.is_empty()).then(|| rest.to_string());
                return Some(Ok(SlashCommand::Input(InputCommand::Stop { target })));
            }
            match crate::input_source::parse_argv(args) {
                Ok(argv) if !argv.is_empty() => {
                    Some(Ok(SlashCommand::Input(InputCommand::Start { argv })))
                }
                Ok(_) => Some(Err(input_usage())),
                Err(why) => Some(Err(format!("{why}\n{}", input_usage()))),
            }
        }
        "delegate" => {
            let rest = args.trim();
            if rest.is_empty() {
                return Some(Ok(SlashCommand::Delegate(DelegateCommand::List)));
            }
            let (id, rest) = split_first_word(rest);
            if rest.is_empty() {
                return Some(Ok(SlashCommand::Delegate(DelegateCommand::Show {
                    id: id.to_string(),
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: None,
                })));
            }
            let (first_word, after_first_word) = split_first_word(rest);
            match first_word.parse::<usize>() {
                // `n` with nothing after it: `/delegate <id> <n>`, a bare
                // view with an explicit tail count.
                Ok(tail) if after_first_word.is_empty() => {
                    Some(Ok(SlashCommand::Delegate(DelegateCommand::Show {
                        id: id.to_string(),
                        tail,
                        action: None,
                    })))
                }
                // `n` followed by more text: not valid -- `send`/`cancel`
                // always use the default tail, so an explicit count can
                // only ever appear on the bare view form above. Reported
                // as a usage error rather than silently accepting
                // `/delegate <id> 5 send <msg>` and ignoring the `5`.
                Ok(_) => Some(Err(delegate_usage())),
                // The first word after the id isn't a tail count at all --
                // treat the whole remainder as an action instead:
                // `/delegate <id> send <msg>`/`/delegate <id> cancel` both
                // use the default tail.
                Err(_) => match parse_delegate_action(rest) {
                    Ok(action) => Some(Ok(SlashCommand::Delegate(DelegateCommand::Show {
                        id: id.to_string(),
                        tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                        action: Some(action),
                    }))),
                    Err(usage) => Some(Err(usage)),
                },
            }
        }
        "memory" => {
            let mut tokens = args.split_whitespace();
            let sub = tokens.next().unwrap_or("list");
            match sub {
                "list" => {
                    let scope = tokens.next().map(|s| s.to_string());
                    Some(Ok(SlashCommand::Memory(MemoryCommand::List { scope })))
                }
                "add" => {
                    let scope = match tokens.next() {
                        Some(s) => s.to_string(),
                        None => {
                            return Some(Err("Usage: /memory add <scope> <content>".to_string()));
                        }
                    };
                    let content: String = tokens.collect::<Vec<_>>().join(" ");
                    if content.is_empty() {
                        return Some(Err("Usage: /memory add <scope> <content>".to_string()));
                    }
                    Some(Ok(SlashCommand::Memory(MemoryCommand::Add { scope, content })))
                }
                "delete" => {
                    let scope = match tokens.next() {
                        Some(s) => s.to_string(),
                        None => return Some(Err("Usage: /memory delete <scope> <id>".to_string())),
                    };
                    let id = match tokens.next() {
                        Some(s) => s.to_string(),
                        None => return Some(Err("Usage: /memory delete <scope> <id>".to_string())),
                    };
                    Some(Ok(SlashCommand::Memory(MemoryCommand::Delete { scope, id })))
                }
                "promote" => {
                    let source = match tokens.next() {
                        Some(s) => s.to_string(),
                        None => {
                            return Some(Err(
                                "Usage: /memory promote <source> <id> <target>".to_string()
                            ));
                        }
                    };
                    let id = match tokens.next() {
                        Some(s) => s.to_string(),
                        None => {
                            return Some(Err(
                                "Usage: /memory promote <source> <id> <target>".to_string()
                            ));
                        }
                    };
                    let target = match tokens.next() {
                        Some(s) => s.to_string(),
                        None => {
                            return Some(Err(
                                "Usage: /memory promote <source> <id> <target>".to_string()
                            ));
                        }
                    };
                    Some(Ok(SlashCommand::Memory(MemoryCommand::Promote { source, id, target })))
                }
                "search" => {
                    let query: String = tokens.collect::<Vec<_>>().join(" ");
                    if query.is_empty() {
                        return Some(Err("Usage: /memory search <query>".to_string()));
                    }
                    Some(Ok(SlashCommand::Memory(MemoryCommand::Search { query })))
                }
                other => Some(Err(format!("Unknown memory subcommand: /memory {other}"))),
            }
        }
        "nudge" => {
            if args.is_empty() {
                return Some(Ok(SlashCommand::Nudge(NudgeCommand::Status)));
            }
            if args == "off" || args == "disable" {
                return Some(Ok(SlashCommand::Nudge(NudgeCommand::Off)));
            }
            // No-argument toggle: unlike `plan-not-empty`/`429`, this one
            // never takes a user-supplied prompt -- it always sends the
            // built-in `DEFAULT_PLAN_CONTINUATION_PROMPT` text, so it's
            // special-cased here rather than going through the generic
            // `<prompt>`-requiring path below.
            if args == "plan-not-empty-once" {
                return Some(Ok(SlashCommand::Nudge(NudgeCommand::Set {
                    condition: NudgeCondition::PlanNotEmptyOnce,
                    prompt: DEFAULT_PLAN_CONTINUATION_PROMPT.to_string(),
                    timeout_secs: None,
                })));
            }
            let (cond_token, prompt) = match args.split_once(char::is_whitespace) {
                Some((c, p)) => (c, p.trim()),
                None => (args, ""),
            };
            match parse_nudge_condition(cond_token) {
                Some((condition, timeout_secs)) if !prompt.is_empty() => {
                    Some(Ok(SlashCommand::Nudge(NudgeCommand::Set {
                        condition,
                        prompt: prompt.to_string(),
                        timeout_secs,
                    })))
                }
                _ => Some(Err(nudge_usage())),
            }
        }
        other => Some(Err(format!("Unknown command: /{other}"))),
    }
}

/// The advertised slash-command list. ACP command names are bare (no `/`); the
/// client renders the slash.
pub fn command_specs() -> Vec<AvailableCommand> {
    vec![
        AvailableCommand::new("peer", "Manage remote ACP peers and sessions; allow/deny local session sharing; list, open, close, attach, resume, send, cancel, delete.").input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("[list | allowed | allow [sid] | deny [sid] | open <target> | close <key> | <key> <action> ...]"))),
        AvailableCommand::new("compact", "Summarize older messages to free up context."),
        AvailableCommand::new("recent", "List previews of recent messages.").input(
            AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("[n [yymmddhhmm]]")),
        ),
        AvailableCommand::new("mark", "Protect messages from compaction.")
            .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("n[,n..]"))),
        AvailableCommand::new("unmark", "Allow messages to be compacted again.")
            .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("n[,n..]"))),
        AvailableCommand::new("help", "List the available commands."),
        AvailableCommand::new("memory", "Manage persistent memories across scopes.").input(
            AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
                "[list|add|delete|promote|search] ...",
            )),
        ),
        AvailableCommand::new(
            "nudge",
            "Re-prompt a stalled model while a condition holds (off by default).",
        )
        .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
            "[off | {429|plan-not-empty[:sec]} <prompt>]",
        ))),
        AvailableCommand::new("abort", "Abort the current turn; pending prompts remain queued."),
        AvailableCommand::new("insert","Abort the active turn and insert a literal prompt at the head of the queue.")
            .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("<message>"))),
        AvailableCommand::new("prompt","Queue a message to another accessible local session.")
            .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("<session_id> <message>"))),
        AvailableCommand::new("queue", "List or remove pending session prompts.")
            .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("[list | remove <id> | clear]"))),
        AvailableCommand::new("cancel", "Alias for /abort."),
        AvailableCommand::new("task", "Manage background tasks (e.g. web_crawl).").input(
            AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("[cancel <id>]")),
        ),
        AvailableCommand::new(
            "input",
            "Use a process's stdout as your input: each line aborts the active turn and inserts a prompt at the head of the queue.",
        )
        .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
            "[<cmd> [argv...] | stop [<id>|<cmd>]]",
        ))),
        AvailableCommand::new(
            "plan",
            "List every plan item, any status. JSON in ACP mode, a rendered list in chat mode.",
        ),
        AvailableCommand::new(
            "metadata",
            "Show metadata for the current session (cwd, timestamps, mode, token usage, ...). \
             JSON in ACP mode, a rendered list in chat mode.",
        ),
        AvailableCommand::new(
            "mode",
            "Show or change this session's permission mode (enforce/ask/plan/auto_approve/bypass).",
        )
        .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("[<id>]"))),
        AvailableCommand::new(
            "delegate",
            "List, view, message, cancel, or inspect background delegations started by the \
             delegate tool.",
        )
        .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
            "[<id> [n] | <id> send <msg> | <id> cancel | <id> show]",
        ))),
        // These three are handled by `crate::plugin_invoke`, not this module
        // (they run before `parse_slash` and, unlike every command above,
        // don't short-circuit the turn on success -- they rewrite the
        // effective prompt and let a real turn run). Advertised here purely
        // for discoverability/help text.
        //
        // `render_help_item` always renders `` `/{name}` `{hint}` `` with a
        // space between the name and the hint, so the hint field can only
        // ever hold space-separated trailing arguments -- it cannot express
        // `<plugin>:<skill>`, which is colon-*glued* directly onto the
        // command word with no space (`/skill:<plugin>:<skill>`, never
        // `/skill :<plugin>:<skill>` or `/skill <plugin>:<skill>`). The
        // glued `:<plugin>:<skill>` part is therefore placeholder text baked
        // into `name` itself; only the actually space-separated
        // `[description]` argument goes in the hint.
        AvailableCommand::new(
            "skill:<plugin>:<skill>",
            "Run an installed plugin's skill (see `drift plugin list`).",
        )
        .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("[description]"))),
        AvailableCommand::new(
            "cmd:<plugin>:<command>",
            "Run an installed plugin's command (see `drift plugin list`).",
        )
        .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("[description]"))),
        AvailableCommand::new(
            "agent:<plugin>:<agent>",
            "Switch this session's active agent to a plugin's (see `drift plugin list`).",
        )
        .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("[description]"))),
    ]
}

/// Semantic groups for the `/help` listing. Commands absent from every group
/// fall back to "General" so newly added commands are never silently dropped.
const HELP_GROUPS: &[(&str, &[&str])] = &[
    ("Message Compaction", &["compact", "recent", "mark", "unmark"]),
    ("Memory Management", &["memory"]),
    ("Remote Agents", &["peer"]),
    (
        "Workflow Control",
        &[
            "nudge", "abort", "insert", "prompt", "queue", "cancel", "task", "input", "plan",
            "metadata", "mode", "delegate",
        ],
    ),
    ("Plugins", &["skill:<plugin>:<skill>", "cmd:<plugin>:<command>", "agent:<plugin>:<agent>"]),
    ("General", &["help"]),
];

/// Renders one command as a Markdown list item, backtick-quoting the command
/// name and its argument hint so renderers don't mangle them.
fn render_help_item(spec: &AvailableCommand) -> String {
    let hint = match &spec.input {
        Some(AvailableCommandInput::Unstructured(u)) => format!(" `{}`", u.hint),
        _ => String::new(),
    };
    format!("- `/{}`{hint} — {}\n", spec.name, spec.description)
}

/// Renders the shared help text listing every command in [`command_specs`]
/// as Markdown: `###` headings per semantic group, one list item per command
/// with the name and argument hint in backticks. Both ACP and chat mode
/// dispatch this identically; chat mode appends its own terminal-only extras
/// (`!sh`, `exit`/`quit`) after calling this.
fn render_help() -> String {
    let specs = command_specs();
    let mut out = String::from("## Available Commands\n");
    let mut listed: Vec<&str> = Vec::new();
    for (title, names) in HELP_GROUPS {
        let group: Vec<&AvailableCommand> =
            names.iter().filter_map(|n| specs.iter().find(|s| s.name == *n)).collect();
        if group.is_empty() {
            continue;
        }
        out.push_str(&format!("\n### {title}\n\n"));
        for spec in group {
            out.push_str(&render_help_item(spec));
            listed.push(spec.name.as_str());
        }
    }
    let ungrouped: Vec<&AvailableCommand> =
        specs.iter().filter(|s| !listed.contains(&s.name.as_str())).collect();
    if !ungrouped.is_empty() {
        out.push_str("\n### Other\n\n");
        for spec in ungrouped {
            out.push_str(&render_help_item(spec));
        }
    }
    // `!<command>` is not a `/`-prefixed slash command (`render_help_item`
    // always renders `` `/{name}` ``, which would misrender it), so it's
    // documented here by hand instead of through `command_specs`. Supported
    // in both ACP mode (`acp_server::handle_prompt_request`, streaming
    // captured output back as `session/update`s) and chat mode
    // (`chat::run_shell_escape`, inheriting the terminal directly) — see
    // each module's own doc comment for the transport-specific mechanics.
    out.push_str(
        "\n### Shell Escape\n\n- `!<command>` — Run a shell command directly, bypassing the \\\n         model and any permission prompt.\n",
    );
    out.push_str("\n### Peer Commands\n\n");
    out.push_str(crate::peer_slash::USAGE);
    out.push('\n');
    out.pop(); // drop the trailing newline; callers println! the whole reply
    out
}

fn join_nums(nums: &[usize]) -> String {
    nums.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ")
}

/// Renders a coarse "Ns ago" / "Nm ago" / "Nh ago" / "Nd ago" relative
/// timestamp for `/task`'s listing. No existing shared humanized-duration
/// helper was found elsewhere in the codebase (`session.rs`/`slash.rs`), so
/// this is a minimal purpose-built one — precision beyond whole units isn't
/// needed for a coarse task-status listing.
fn humanize_since(since: chrono::DateTime<chrono::Utc>) -> String {
    let secs = (chrono::Utc::now() - since).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

/// Renders a task's live [`drift_core::ProgressHandle`] snapshot (if any) as
/// a short human-readable suffix, e.g. `\" (fetched: 3, pending: 12)\"`. Keys
/// are read generically off the JSON object -- this isn't `web_crawl`-
/// specific -- so any future async tool's progress reports render the same
/// way as long as they're a flat object of scalar fields. Returns an empty
/// string when there's no progress yet, or it isn't a JSON object.
fn render_progress_suffix(task: &drift_core::BackgroundTaskInfo) -> String {
    let Some(value) = task.progress.read().unwrap().clone() else {
        return String::new();
    };
    let Some(obj) = value.as_object() else {
        return String::new();
    };
    if obj.is_empty() {
        return String::new();
    }
    let fields = obj
        .iter()
        .map(|(k, v)| format!("{k}: {}", v.as_str().map(str::to_string).unwrap_or(v.to_string())))
        .collect::<Vec<_>>()
        .join(", ");
    format!(" ({fields})")
}

/// Renders one [`drift_core::BackgroundTaskInfo`] as a single `/task` listing
/// item: a Markdown bullet with the id and kind backtick-quoted (matching the
/// convention used elsewhere, e.g. [`render_help_item`]), e.g.:
/// `- \`task-1\` [\`web_crawl\`] running, started 2m ago (fetched: 3, pending: 12) — crawling https://x -> ./y`
///
/// `Cancelled` tasks are handled defensively but never actually reach here in
/// practice: [`drift_core::SessionManager::cancel_background_task`] removes a
/// task from the list the moment it's cancelled rather than retaining it with
/// a `Cancelled` status, so `list_background_tasks` never returns one.
fn render_task_line(task: &drift_core::BackgroundTaskInfo) -> String {
    use drift_core::BackgroundTaskStatus as Status;
    match task.status {
        Status::Running => format!(
            "- `{}` [`{}`] running, started {}{} — {}",
            task.id,
            task.kind,
            humanize_since(task.started_at),
            render_progress_suffix(task),
            task.description
        ),
        Status::Completed | Status::Failed | Status::Cancelled => {
            let status_label = match task.status {
                Status::Completed => "completed",
                Status::Failed => "failed",
                Status::Cancelled => "cancelled",
                Status::Running => unreachable!(),
            };
            let finished = task.finished_at.unwrap_or(task.started_at);
            let summary = task.result_summary.as_deref().unwrap_or(&task.description);
            format!(
                "- `{}` [`{}`] {}, finished {} — {}",
                task.id,
                task.kind,
                status_label,
                humanize_since(finished),
                summary
            )
        }
    }
}

/// Truncates `text` to its first line, then to at most 64 characters of
/// that line -- shared by [`render_delegation_line`]'s prompt/summary
/// display so a long or multi-line prompt/result doesn't blow out the
/// `/delegate` list into a multi-line wall of text per entry (each entry is
/// meant to be a single, scannable bullet). Appends an ellipsis when either
/// truncation actually removed something, so it's visible that the full
/// text is longer than what's shown.
fn truncate_first_line(text: &str) -> String {
    let first_line = text.lines().next().unwrap_or("");
    let truncated_by_newline = first_line.len() != text.len();
    let mut chars = first_line.chars();
    let head: String = chars.by_ref().take(64).collect();
    let truncated_by_length = chars.next().is_some();
    if truncated_by_newline || truncated_by_length { format!("{head}…") } else { head }
}

/// Renders one [`drift_core::DelegationInfo`] as a single `/delegate` listing
/// item, mirroring [`render_task_line`]'s shape: a Markdown bullet with the
/// delegation id and its sub-session id backtick-quoted, e.g.
/// `- \`1\` (sub \`20260101-1\`) running, started 2m ago — do the thing`. The
/// prompt/summary is truncated to its first line and 64 characters (see
/// [`truncate_first_line`]) so a long or multi-line one doesn't turn the
/// list into a wall of text -- the full text is still available via
/// `/delegate <id>`. Unlike a background task, a `Cancelled` delegation
/// genuinely can reach here -- [`drift_core::SessionManager::cancel_delegation`]
/// deliberately keeps the entry (its persisted sub-session is still worth
/// pointing to), so all four statuses are real, reachable cases.
fn render_delegation_line(deleg: &drift_core::DelegationInfo) -> String {
    use drift_core::BackgroundTaskStatus as Status;
    match deleg.status {
        Status::Running => format!(
            "- `{}` (sub `{}`) running, started {} — {}",
            deleg.id,
            deleg.sub_session_id.0,
            humanize_since(deleg.started_at),
            truncate_first_line(&deleg.prompt)
        ),
        Status::Completed | Status::Failed | Status::Cancelled => {
            let status_label = match deleg.status {
                Status::Completed => "completed",
                Status::Failed => "failed",
                Status::Cancelled => "cancelled",
                Status::Running => unreachable!(),
            };
            let finished = deleg.finished_at.unwrap_or(deleg.started_at);
            let summary = deleg.result_summary.as_deref().unwrap_or(&deleg.prompt);
            format!(
                "- `{}` (sub `{}`) {}, finished {} — {}",
                deleg.id,
                deleg.sub_session_id.0,
                status_label,
                humanize_since(finished),
                truncate_first_line(summary)
            )
        }
    }
}

/// Renders `/plan`'s reply: every plan item, any status (open, in_progress,
/// or closed — unlike the carryover prompt, which only counts non-closed
/// ones). `format` decides the shape: [`SlashOutputFormat::Acp`] emits the
/// items as a raw JSON array a programmatic client can parse directly;
/// [`SlashOutputFormat::Chat`] renders a Markdown checklist for a human to
/// read in the terminal, with a checkbox reflecting status (`[x]` closed,
/// `[~]` in progress, `[ ]` open).
fn render_plan(items: &[drift_core::plan::PlanItem], format: SlashOutputFormat) -> String {
    if items.is_empty() {
        return match format {
            SlashOutputFormat::Acp => "[]".to_string(),
            SlashOutputFormat::Chat => "No plan items.".to_string(),
        };
    }
    match format {
        SlashOutputFormat::Acp => serde_json::to_string(items).unwrap_or_else(|_| "[]".to_string()),
        SlashOutputFormat::Chat => {
            let mut out = String::from("## Plan\n\n");
            for item in items {
                let checkbox = match item.status {
                    drift_core::plan::PlanItemStatus::Closed => "x",
                    drift_core::plan::PlanItemStatus::InProgress => "~",
                    drift_core::plan::PlanItemStatus::Open => " ",
                };
                out.push_str(&format!("- [{checkbox}] `{}` {}\n", item.id, item.content));
            }
            out.pop(); // drop the trailing newline; callers println! the whole reply
            out
        }
    }
}

/// Renders `/metadata`'s reply from the same `_meta` map
/// `session/load`/`session/resume` attach (see
/// [`AcpServer::build_session_metadata_meta`]'s doc for the exact fields and
/// why session/load reuses this too) -- so `/metadata` mid-session and a
/// fresh `session/load` never disagree about what a session's metadata is.
/// `format` decides the shape: [`SlashOutputFormat::Acp`] emits the map as
/// raw JSON a programmatic client can parse directly; [`SlashOutputFormat::Chat`]
/// renders a Markdown key/value list for a human to read in the terminal,
/// with the JSON key names converted to `snake_case` labels and absent
/// optional fields (`cwd`, `lastUserMessageAt`, `lastActivityAt`, when a
/// session has no messages yet) simply omitted.
fn render_metadata(
    meta: &serde_json::Map<String, serde_json::Value>,
    format: SlashOutputFormat,
) -> String {
    if meta.is_empty() {
        return match format {
            SlashOutputFormat::Acp => "{}".to_string(),
            SlashOutputFormat::Chat => "No metadata available for this session.".to_string(),
        };
    }
    match format {
        SlashOutputFormat::Acp => serde_json::to_string(meta).unwrap_or_else(|_| "{}".to_string()),
        SlashOutputFormat::Chat => {
            // Fixed, human-meaningful order rather than the map's own
            // (insertion) order -- title/timestamps first, counters and
            // mode/usage last.
            const FIELD_ORDER: &[(&str, &str)] = &[
                ("sessionId", "Session ID"),
                ("title", "Title"),
                ("cwd", "Cwd"),
                ("createdAt", "Created at"),
                ("lastUserMessageAt", "Last user message at"),
                ("lastActivityAt", "Last activity at"),
                ("messageCount", "Message count"),
                ("effectiveMode", "Effective mode"),
                ("tokenUsage", "Token usage"),
                ("model", "Model"),
                ("apiKeySuffix", "Api key suffix"),
            ];
            let mut out = String::from("## Session Metadata\n\n");
            for (key, label) in FIELD_ORDER {
                let Some(value) = meta.get(*key) else { continue };
                if value.is_null() {
                    continue;
                }
                let rendered = match value {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                out.push_str(&format!("- **{label}**: {rendered}\n"));
            }
            out.pop(); // drop the trailing newline; callers println! the whole reply
            out
        }
    }
}

/// Executes a slash command against the session, returning the reply text.
/// `format` only affects commands whose payload is structured data (see
/// [`SlashOutputFormat`]); every other command renders identically in both
/// modes.
pub async fn dispatch(
    state: &ServerState,
    session_id: &DriftSessionId,
    cmd: SlashCommand,
    usage_sink: &Option<UnboundedSender<SessionNotification>>,
    format: SlashOutputFormat,
) -> String {
    match cmd {
        SlashCommand::Peer(cmd) => crate::peer_slash::render(
            crate::peer_slash::execute_local(state, &session_id.0, None, cmd, None).await,
            format == SlashOutputFormat::Acp,
        ),
        SlashCommand::Compact => {
            // `/compact` runs outside any turn (slash commands are
            // intercepted in `handle_prompt_request` before a turn starts),
            // so unlike `compact_once`'s other callers it must acquire the
            // turn guard itself to satisfy `compact_once`'s documented
            // precondition and serialize against a concurrently in-flight
            // turn for this session. A non-blocking `try_lock` rather than
            // waiting: unlike a `session/prompt`, `/compact` has no
            // preemption path, so blocking here would make the reply hang
            // for as long as the other turn runs, which reads as a stuck
            // client rather than a deliberate wait.
            let turn_lock = state.session_manager.turn_guard(session_id).await;
            let Ok(_turn_guard) = turn_lock.try_lock() else {
                return "A turn is currently in progress for this session; \
                         try /compact again once it finishes (or /cancel it first)."
                    .to_string();
            };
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
        SlashCommand::Cancel => {
            // Same cancellation path as an ACP `session/cancel` notification:
            // signal the token registered for the in-flight turn, which the
            // turn's `tokio::select!` is awaiting. Dropping the turn future
            // aborts the provider call and any queued tool execution.
            if state.connections.prompts.abort(&session_id.0) {
                return "Turn cancelled.".to_string();
            }
            let token = state.cancellations.lock().await.get(&session_id.0).cloned();
            match token {
                Some(token) => {
                    token.cancel();
                    "Turn cancelled.".to_string()
                }
                None => "No turn in progress.".to_string(),
            }
        }
        SlashCommand::Insert { text } => {
            match crate::acp_server::AcpServer::enqueue_message(
                state.clone(),
                session_id.clone(),
                text,
                "client-insert".into(),
                0,
                None,
                None,
            ) {
                Ok((request_id, _)) => {
                    serde_json::json!({"status":"accepted","request_id":request_id}).to_string()
                }
                Err(error) => error,
            }
        }
        SlashCommand::Prompt { id, text } => {
            let target = drift_core::SessionId(id.clone());
            if id == session_id.0 {
                "Use a normal prompt for the current session.".into()
            } else if !crate::acp_server::AcpServer::local_prompt_access(
                state,
                &session_id.0,
                &id,
                0,
            ) || !state.session_manager.session_exists(&target).await
            {
                "Local session not found or not accessible.".into()
            } else {
                match crate::acp_server::AcpServer::enqueue_message(state.clone(),target,text,
                    format!("local:{}",session_id.0),0,None,Some(session_id.0.clone())) {
                    Ok((request_id,_))=>serde_json::json!({"status":"accepted","session_id":id,"request_id":request_id}).to_string(),
                    Err(error)=>error
                }
            }
        }
        SlashCommand::Queue { action, id } => {
            let q = &state.connections.prompts;
            match action.as_str() {
                "clear" => format!("Removed {} pending prompt(s).", q.clear(&session_id.0)),
                "remove" => {
                    if q.remove(&session_id.0, id.as_deref().unwrap_or("")) {
                        "Pending prompt removed.".into()
                    } else {
                        "No matching pending prompt.".into()
                    }
                }
                _ => serde_json::json!({"session_id":session_id.0,"pending":q.list(&session_id.0)})
                    .to_string(),
            }
        }
        SlashCommand::Input(cmd) => {
            // Terminal chat mode handles `/input` itself before reaching here (its lines go to
            // the REPL, not to a connection); this is the ACP path.
            let ctx = crate::input_acp::context(state, session_id).await;
            let host = crate::input_acp::AcpInputHost::new(state.clone(), session_id.clone());
            crate::input_source::run_command(&ctx, cmd, std::sync::Arc::new(host)).await
        }
        SlashCommand::Task(TaskCommand::List) => {
            let tasks = state.session_manager.list_background_tasks(session_id).await;
            if tasks.is_empty() {
                "No background tasks.".to_string()
            } else {
                let mut out = String::from("## Background Tasks\n\n");
                out.push_str(&tasks.iter().map(render_task_line).collect::<Vec<_>>().join("\n"));
                out
            }
        }
        SlashCommand::Task(TaskCommand::Cancel { id }) => {
            match crate::acp_server::AcpServer::cancel_task_for_user(state, session_id, &id).await {
                Ok(()) => format!("Cancelled task {id}."),
                Err(e) => format!("Failed to cancel task {id}: {e}"),
            }
        }
        SlashCommand::Delegate(DelegateCommand::List) => {
            let delegations = state.session_manager.list_delegations(session_id).await;
            if delegations.is_empty() {
                "No delegations.".to_string()
            } else {
                let mut out = String::from("## Delegations\n\n");
                out.push_str(
                    &delegations.iter().map(render_delegation_line).collect::<Vec<_>>().join("\n"),
                );
                out
            }
        }
        SlashCommand::Delegate(DelegateCommand::Show {
            id,
            tail,
            action: Some(DelegateAction::Show),
        }) => {
            match state.session_manager.get_delegation(session_id, &id).await {
                None => format!("No such delegation: {id}."),
                Some(deleg) => {
                    let _ = tail; // `show` doesn't use a tail count at all.
                    let mut out = format!(
                        "`{id}` (sub `{}`, {:?}).\n\n**Prompt:** {}\n",
                        deleg.sub_session_id.0, deleg.status, deleg.prompt
                    );
                    // The single latest message in the sub-session (not the
                    // last `tail` messages the other forms dump) -- a
                    // compact "what is it actually doing right now" glance,
                    // distinct from the full recent-history view.
                    match state
                        .session_manager
                        .get_session(&drift_core::SessionId(deleg.sub_session_id.0.clone()))
                        .await
                    {
                        Ok(sub_session) => {
                            let latest =
                                sub_session.messages.iter().enumerate().rev().find(|(_, m)| {
                                    !matches!(m, aisdk::core::messages::Message::System(_))
                                });
                            match latest {
                                Some((i, m)) => {
                                    let (role, text) = drift_core::session::preview_of(m);
                                    let ts = sub_session
                                        .message_times
                                        .get(i)
                                        .map(format_local_ts)
                                        .unwrap_or_else(|| "?".to_string());
                                    out.push_str(&format!("\n**Latest:** [{ts}] [{role}] {text}"));
                                }
                                None => out.push_str("\nNo messages yet."),
                            }
                        }
                        Err(e) => {
                            out.push_str(&format!(
                                "\nFailed to read delegation sub-session history: {e}"
                            ));
                        }
                    }
                    out
                }
            }
        }
        SlashCommand::Delegate(DelegateCommand::Show { id, tail, action }) => {
            match state.session_manager.get_delegation(session_id, &id).await {
                None => format!("No such delegation: {id}."),
                Some(deleg) => {
                    let mut out = String::new();
                    // Run the requested action first (if any), so its
                    // outcome is reported before the transcript dump below
                    // -- there is no persistent "focus"/attach state
                    // anymore; every `/delegate <id> ...` invocation is
                    // self-contained, so sending a message is always this
                    // explicit `send` action, never an implicit forward of
                    // a later plain prompt.
                    match action {
                        Some(DelegateAction::Send { message }) => {
                            match deleg.mailbox_tx.send(Message::User(message.into())) {
                                Ok(()) => out.push_str(&format!("Sent to `{id}`.\n")),
                                Err(_) => out.push_str(&format!(
                                    "Delegation `{id}` is no longer running; message not \
                                     delivered.\n"
                                )),
                            }
                        }
                        Some(DelegateAction::Cancel) => {
                            match state.session_manager.cancel_delegation(session_id, &id).await {
                                Ok(()) => out.push_str(&format!("Cancelled `{id}`.\n")),
                                Err(e) => out.push_str(&format!("Failed to cancel `{id}`: {e}.\n")),
                            }
                        }
                        Some(DelegateAction::Show) => {
                            unreachable!("handled by the dedicated Show-action arm above")
                        }
                        None => {}
                    }
                    out.push_str(&format!(
                        "`{id}` (sub `{}`, {:?}).\n",
                        deleg.sub_session_id.0, deleg.status
                    ));
                    // Echo the delegation's own sub-session transcript
                    // directly (its actual, durable message history) rather
                    // than the transient `queue`/`result_summary` this used
                    // to show: those only ever carry one entry per full
                    // turn-round and, for `queue`, are destructively
                    // drained on first view, so re-viewing later (or a
                    // second `/delegate <id>`) previously showed nothing at
                    // all even though the delegation was plainly still
                    // producing real content. Reading the sub-session's
                    // history instead always reflects a live, shifting
                    // window of its latest `tail` messages, exactly like
                    // `/recent` does for the current session. Read via
                    // `get_session` (not `get_messages`) so each message's
                    // own `message_times` entry is available to stamp the
                    // echoed line, lockstep with `messages` the same way
                    // `/recent`'s own previews already use it.
                    match state
                        .session_manager
                        .get_session(&drift_core::SessionId(deleg.sub_session_id.0.clone()))
                        .await
                    {
                        Ok(sub_session) if sub_session.messages.is_empty() => {
                            out.push_str("No messages yet.");
                        }
                        Ok(sub_session) => {
                            let start = sub_session.messages.len().saturating_sub(tail);
                            out.push('\n');
                            out.push_str(
                                &sub_session.messages[start..]
                                    .iter()
                                    .enumerate()
                                    .map(|(i, m)| (start + i, m))
                                    .filter(|(_, m)| {
                                        !matches!(m, aisdk::core::messages::Message::System(_))
                                    })
                                    .map(|(i, m)| {
                                        let (role, text) = drift_core::session::preview_of(m);
                                        let ts = sub_session
                                            .message_times
                                            .get(i)
                                            .map(format_local_ts)
                                            .unwrap_or_else(|| "?".to_string());
                                        format!("[{ts}] [{role}] {text}")
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n\n"),
                            );
                        }
                        Err(e) => {
                            out.push_str(&format!(
                                "Failed to read delegation sub-session history: {e}"
                            ));
                        }
                    }
                    out
                }
            }
        }
        SlashCommand::Plan => {
            let items = match state.session_manager.get_plan(session_id).await {
                Ok(items) => items,
                Err(e) => return format!("Failed to read plan: {e}"),
            };
            render_plan(&items, format)
        }
        SlashCommand::Metadata => {
            let meta = AcpServer::build_session_metadata_meta(state, &session_id.0).await;
            render_metadata(&meta, format)
        }
        SlashCommand::Mode { mode_id: None } => {
            let current = state.permissions.effective_mode(&session_id.0).await;
            let mut out = format!(
                "Current mode: {} — {}\n\nAvailable modes:",
                current.wire_id(),
                current.display_name()
            );
            for mode in crate::config::PermissionMode::ALL {
                let marker = if mode == current { "* " } else { "  " };
                out.push_str(&format!(
                    "\n{marker}{} ({}) — {}",
                    mode.wire_id(),
                    mode.display_name(),
                    mode.description()
                ));
            }
            out
        }
        SlashCommand::Mode { mode_id: Some(mode_id) } => {
            match crate::config::PermissionMode::from_wire_id(&mode_id) {
                Some(mode) => {
                    // Same shared path ACP `session/set_mode` uses, so
                    // `/mode` can't drift out of sync with it on what a
                    // mode switch actually does.
                    match AcpServer::apply_session_mode(state, session_id, mode, &mode_id).await {
                        Ok(()) => {
                            format!("Mode set to {} ({}).", mode.wire_id(), mode.display_name())
                        }
                        Err(why) => format!("Cannot switch mode: {why}."),
                    }
                }
                None => format!("Unknown mode '{mode_id}'.\n\n{}", mode_usage()),
            }
        }
        SlashCommand::Memory(cmd) => {
            let (reply, changed) = dispatch_memory(&state.memory, cmd).await;
            if changed {
                refresh_memory_snapshot(state, session_id).await;
            }
            reply
        }
        SlashCommand::Nudge(cmd) => match cmd {
            NudgeCommand::Status => {
                let configs = state.session_manager.get_nudges(session_id).await;
                if configs.is_empty() {
                    "Nudge is off.".to_string()
                } else {
                    configs
                        .iter()
                        .map(|cfg| {
                            format!("Nudge is on: {} — {}", nudge_config_token(cfg), cfg.prompt)
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
            NudgeCommand::Off => {
                state.session_manager.clear_nudges(session_id).await;
                "Nudge disabled.".to_string()
            }
            NudgeCommand::Set { condition, prompt, timeout_secs } => {
                let token = nudge_condition_token(condition);
                state
                    .session_manager
                    .set_nudge(session_id, NudgeConfig { condition, prompt, timeout_secs })
                    .await;
                match (condition, timeout_secs) {
                    (NudgeCondition::PlanNotEmpty, Some(secs)) => format!(
                        "Nudge enabled: while {token}, a stalled turn re-prompts the model, \
                         and a generation silent for {secs}s is cancelled and re-prompted."
                    ),
                    (NudgeCondition::PlanNotEmpty, None) => format!(
                        "Nudge enabled: while {token}, a stalled turn re-prompts the model."
                    ),
                    (NudgeCondition::RateLimited, _) => format!(
                        "Nudge enabled: on {token}, drift backs off (1s/2s/4s cap) and retries \
                         with your prompt."
                    ),
                    (NudgeCondition::PlanNotEmptyOnce, _) => format!(
                        "Nudge enabled: the first time a turn stalls with open plan items, \
                         {token} sends a single built-in reminder and continues, at most once \
                         per turn."
                    ),
                }
            }
        },
    }
}

/// First line of the mid-session memory snapshot System message appended by
/// [`refresh_memory_snapshot`]. A refresh removes any prior message starting
/// with this marker before appending the new snapshot, so repeated `/memory`
/// edits keep exactly one snapshot — the latest — instead of accumulating
/// stale copies.
pub(crate) const MEMORY_SNAPSHOT_MARKER: &str = "Memory update — the persistent memories changed during this session. \
     This snapshot supersedes any earlier memory sections.";

/// Appends a fresh layered-memory snapshot as a System message so the current
/// conversation sees `/memory add/delete/promote` immediately. The initial
/// system prompt embeds the memories only once, at session creation/restore,
/// and is never regenerated — without this, edits would only take effect in
/// the *next* session. Any previous snapshot message is dropped first, and the
/// updated history is persisted.
async fn refresh_memory_snapshot(state: &ServerState, session_id: &DriftSessionId) {
    let memory_text = state.memory.as_layered_prompt().await;
    // `as_layered_prompt` is empty when the last memory was deleted; still
    // announce the change so stale memories aren't acted on.
    let body =
        if memory_text.is_empty() { "## Memories\n\n(none)".to_string() } else { memory_text };
    let snapshot = format!("{MEMORY_SNAPSHOT_MARKER}\n\n{body}");

    if let Ok(session) = state.session_manager.get_session(session_id).await {
        let is_stale = |m: &Message| matches!(m, Message::System(s) if s.content.starts_with(MEMORY_SNAPSHOT_MARKER));
        if session.messages.iter().any(&is_stale) {
            let (mut messages, mut compactable, mut times) = (Vec::new(), Vec::new(), Vec::new());
            for (i, m) in session.messages.iter().enumerate() {
                if !is_stale(m) {
                    messages.push(m.clone());
                    compactable.push(session.compactable.get(i).copied().unwrap_or(true));
                    times.push(
                        session.message_times.get(i).copied().unwrap_or_else(chrono::Utc::now),
                    );
                }
            }
            let _ = state
                .session_manager
                .replace_messages_with_meta(session_id, messages, compactable, times)
                .await;
        }
    }

    let _ = state
        .session_manager
        .add_message(session_id, Message::System(snapshot.as_str().into()))
        .await;
    let _ = state.session_manager.save_messages(session_id).await;
}

/// Executes a `/memory` subcommand against the 4-scope memory system.
///
/// Returns the reply text and whether the persisted memory content actually
/// changed — `true` only when an add/delete/promote both mutated a scope and
/// saved it to disk. The caller uses the flag to refresh the session's
/// in-conversation memory snapshot; queries and failed mutations must not
/// trigger a refresh.
async fn dispatch_memory(memory: &MemoryBinding, cmd: MemoryCommand) -> (String, bool) {
    match cmd {
        MemoryCommand::List { scope } => {
            let reply = if let Some(ref s) = scope {
                match memory.scope_manager(s) {
                    Ok(mgr) => {
                        let m = mgr.lock().await;
                        let entries = m.list();
                        if entries.is_empty() {
                            format!("No memories in scope '{s}'.")
                        } else {
                            let mut out = format!("Memories in scope '{s}':\n");
                            for e in entries {
                                out.push_str(&format!(
                                    "  [{}] {}\n",
                                    &e.id[..8.min(e.id.len())],
                                    e.content
                                ));
                            }
                            out
                        }
                    }
                    Err(e) => e,
                }
            } else {
                memory.as_layered_prompt().await
            };
            (reply, false)
        }
        MemoryCommand::Add { scope, content } => match memory.scope_manager(&scope) {
            Ok(mgr) => {
                let mut m = mgr.lock().await;
                let entry = MemoryEntry::new(content);
                let id = entry.id.clone();
                if m.append(entry) {
                    match m.save() {
                        Ok(()) => (format!("Added memory to '{scope}': [{id}]"), true),
                        Err(e) => (format!("Added to memory but save failed: {e}"), false),
                    }
                } else {
                    ("Duplicate content already exists in this scope.".to_string(), false)
                }
            }
            Err(e) => (e, false),
        },
        MemoryCommand::Delete { scope, id } => match memory.scope_manager(&scope) {
            Ok(mgr) => {
                let mut m = mgr.lock().await;
                if m.delete(&id) {
                    match m.save() {
                        Ok(()) => (format!("Deleted memory [{id}] from '{scope}'."), true),
                        Err(e) => (format!("Deleted from memory but save failed: {e}"), false),
                    }
                } else {
                    (format!("Memory [{id}] not found in scope '{scope}'."), false)
                }
            }
            Err(e) => (e, false),
        },
        MemoryCommand::Promote { source, id, target } => {
            match memory.promote(&source, &id, &target).await {
                Ok(()) => (format!("Promoted memory [{id}] from '{source}' to '{target}'."), true),
                Err(e) => (format!("Promote failed: {e}"), false),
            }
        }
        MemoryCommand::Search { query } => {
            let mut results = Vec::new();
            for scope in ["global", "user", "project", "session"] {
                if let Ok(mgr) = memory.scope_manager(scope) {
                    let m = mgr.lock().await;
                    for entry in m.list() {
                        if entry.content.contains(&query) {
                            results.push((
                                scope.to_string(),
                                entry.id.clone(),
                                entry.content.clone(),
                            ));
                        }
                    }
                }
            }
            let reply = if results.is_empty() {
                format!("No memories matching '{query}'.")
            } else {
                let mut out = format!("Memories matching '{query}':\n");
                for (scope, id, content) in &results {
                    out.push_str(&format!(
                        "  [{scope}] [{}] {}\n",
                        &id[..8.min(id.len())],
                        content
                    ));
                }
                out
            };
            (reply, false)
        }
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
        assert!(matches!(parse_slash("/cancel"), Some(Ok(SlashCommand::Cancel))));
        assert!(matches!(parse_slash("/cancel now"), Some(Ok(SlashCommand::Cancel))));
        assert!(matches!(parse_slash("/plan"), Some(Ok(SlashCommand::Plan))));
        assert!(matches!(parse_slash("/metadata"), Some(Ok(SlashCommand::Metadata))));
    }

    #[test]
    fn parse_slash_mode_with_and_without_an_argument() {
        assert!(matches!(parse_slash("/mode"), Some(Ok(SlashCommand::Mode { mode_id: None }))));
        assert!(matches!(
            parse_slash("/mode bypass"),
            Some(Ok(SlashCommand::Mode { mode_id: Some(id) })) if id == "bypass"
        ));
        // Only the first whitespace-separated token is taken as the id;
        // trailing garbage doesn't error at parse time (validated later, at
        // dispatch, against the known mode list).
        assert!(matches!(
            parse_slash("/mode bypass extra"),
            Some(Ok(SlashCommand::Mode { mode_id: Some(id) })) if id == "bypass"
        ));
    }

    #[test]
    fn parse_slash_task_list_and_cancel() {
        assert!(matches!(parse_slash("/task"), Some(Ok(SlashCommand::Task(TaskCommand::List)))));
        assert!(matches!(
            parse_slash("/task cancel task-3"),
            Some(Ok(SlashCommand::Task(TaskCommand::Cancel { id }))) if id == "task-3"
        ));
        // Missing id after "cancel" is a usage error, not a panic.
        assert!(matches!(parse_slash("/task cancel"), Some(Err(_))));
        // Unknown subcommand is also a usage error.
        assert!(matches!(parse_slash("/task bogus"), Some(Err(_))));
    }

    #[test]
    fn parse_slash_input_start_list_and_stop() {
        assert!(matches!(parse_slash("/input"), Some(Ok(SlashCommand::Input(InputCommand::List)))));
        assert!(matches!(
            parse_slash("/input   "),
            Some(Ok(SlashCommand::Input(InputCommand::List)))
        ));
        match parse_slash("/input tail -f \"/var/log/a b.log\"") {
            Some(Ok(SlashCommand::Input(InputCommand::Start { argv }))) => {
                assert_eq!(argv, ["tail", "-f", "/var/log/a b.log"]);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            parse_slash("/input stop"),
            Some(Ok(SlashCommand::Input(InputCommand::Stop { target: None })))
        ));
        assert!(matches!(
            parse_slash("/input stop task-2"),
            Some(Ok(SlashCommand::Input(InputCommand::Stop { target: Some(t) }))) if t == "task-2"
        ));
        assert!(matches!(
            parse_slash("/input stop tail -f x"),
            Some(Ok(SlashCommand::Input(InputCommand::Stop { target: Some(t) }))) if t == "tail -f x"
        ));
        // A command that merely starts with "stop" is a command, not the subcommand.
        match parse_slash("/input stopwatch --go") {
            Some(Ok(SlashCommand::Input(InputCommand::Start { argv }))) => {
                assert_eq!(argv, ["stopwatch", "--go"]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parse_slash_input_reports_an_unterminated_quote_with_the_usage() {
        let Some(Err(msg)) = parse_slash("/input echo 'oops") else { panic!("expected an error") };
        assert!(msg.contains("unterminated") && msg.contains("Usage: /input"), "{msg}");
        let Some(Err(msg)) = parse_slash("/input \"\"") else {
            // An empty quoted word is still a word: that is a command named "".
            return;
        };
        assert!(msg.contains("Usage: /input"), "{msg}");
    }

    #[test]
    fn parse_slash_delegate_list_and_bare_show() {
        assert!(matches!(
            parse_slash("/delegate"),
            Some(Ok(SlashCommand::Delegate(DelegateCommand::List)))
        ));
        assert!(matches!(
            parse_slash("/delegate deleg-1"),
            Some(Ok(SlashCommand::Delegate(DelegateCommand::Show { id, tail, action: None })))
                if id == "deleg-1" && tail == DEFAULT_DELEGATE_FOCUS_TAIL
        ));
        assert!(matches!(
            parse_slash("/delegate deleg-1 5"),
            Some(Ok(SlashCommand::Delegate(DelegateCommand::Show { id, tail, action: None })))
                if id == "deleg-1" && tail == 5
        ));
    }

    #[test]
    fn parse_slash_delegate_send_always_uses_the_default_tail() {
        assert!(matches!(
            parse_slash("/delegate deleg-1 send keep going"),
            Some(Ok(SlashCommand::Delegate(DelegateCommand::Show {
                id,
                tail,
                action: Some(DelegateAction::Send { message }),
            }))) if id == "deleg-1"
                && tail == DEFAULT_DELEGATE_FOCUS_TAIL
                && message == "keep going"
        ));
        // A message that itself contains the literal word "cancel" is never
        // misparsed -- once the `send` keyword is consumed, everything
        // after it is message text, not re-tokenized.
        assert!(matches!(
            parse_slash("/delegate deleg-1 send please cancel the migration step"),
            Some(Ok(SlashCommand::Delegate(DelegateCommand::Show {
                action: Some(DelegateAction::Send { message }),
                ..
            }))) if message == "please cancel the migration step"
        ));
        // Missing message text after "send" is a usage error, not a panic.
        assert!(matches!(parse_slash("/delegate deleg-1 send"), Some(Err(_))));
        // An explicit tail count is not accepted before `send` -- it only
        // ever applies to the bare view form (`/delegate <id> <n>`).
        assert!(matches!(parse_slash("/delegate deleg-1 5 send keep going"), Some(Err(_))));
    }

    #[test]
    fn parse_slash_delegate_cancel_always_uses_the_default_tail() {
        assert!(matches!(
            parse_slash("/delegate deleg-1 cancel"),
            Some(Ok(SlashCommand::Delegate(DelegateCommand::Show {
                id,
                tail,
                action: Some(DelegateAction::Cancel),
            }))) if id == "deleg-1" && tail == DEFAULT_DELEGATE_FOCUS_TAIL
        ));
        // Trailing garbage after "cancel" is a usage error, not silently
        // ignored.
        assert!(matches!(parse_slash("/delegate deleg-1 cancel now"), Some(Err(_))));
        // An explicit tail count is not accepted before `cancel` either.
        assert!(matches!(parse_slash("/delegate deleg-1 5 cancel"), Some(Err(_))));
    }

    #[test]
    fn parse_slash_delegate_show_action() {
        assert!(matches!(
            parse_slash("/delegate deleg-1 show"),
            Some(Ok(SlashCommand::Delegate(DelegateCommand::Show {
                id,
                tail,
                action: Some(DelegateAction::Show),
            }))) if id == "deleg-1" && tail == DEFAULT_DELEGATE_FOCUS_TAIL
        ));
        // Trailing garbage after "show" is a usage error, not silently
        // ignored.
        assert!(matches!(parse_slash("/delegate deleg-1 show now"), Some(Err(_))));
        // An explicit tail count is not accepted before `show` either --
        // same rule as `send`/`cancel`.
        assert!(matches!(parse_slash("/delegate deleg-1 5 show"), Some(Err(_))));
    }

    #[test]
    fn parse_slash_delegate_rejects_an_unknown_trailing_keyword() {
        assert!(matches!(parse_slash("/delegate deleg-1 bogus"), Some(Err(_))));
        assert!(matches!(parse_slash("/delegate deleg-1 5 bogus"), Some(Err(_))));
    }

    #[test]
    fn render_task_line_produces_a_markdown_bullet() {
        use drift_core::{BackgroundTaskInfo, BackgroundTaskStatus};

        let (mut running, _token, _progress) = BackgroundTaskInfo::new(
            "task-1".to_string(),
            "web_crawl".to_string(),
            "crawling https://x -> ./y".to_string(),
        );
        let line = render_task_line(&running);
        assert!(line.starts_with("- `task-1` [`web_crawl`] running"), "got: {line}");
        assert!(line.contains("crawling https://x -> ./y"));

        running.status = BackgroundTaskStatus::Completed;
        running.finished_at = Some(chrono::Utc::now());
        running.result_summary = Some("done".to_string());
        let line = render_task_line(&running);
        assert!(line.starts_with("- `task-1` [`web_crawl`] completed"), "got: {line}");
        assert!(line.contains("done"));
    }

    #[test]
    fn render_task_line_shows_live_progress_while_running() {
        use drift_core::BackgroundTaskInfo;

        let (running, _token, progress) = BackgroundTaskInfo::new(
            "task-1".to_string(),
            "web_crawl".to_string(),
            "crawling https://x -> ./y".to_string(),
        );

        // No progress reported yet: no parenthesized suffix at all.
        let line = render_task_line(&running);
        assert!(!line.contains('('), "got: {line}");

        *progress.write().unwrap() =
            Some(serde_json::json!({ "fetched": 3, "pending": 12, "failed": 0, "skipped": 1 }));
        let line = render_task_line(&running);
        assert!(line.contains("fetched: 3"), "got: {line}");
        assert!(line.contains("pending: 12"), "got: {line}");
        assert!(line.contains("failed: 0"), "got: {line}");
        assert!(line.contains("skipped: 1"), "got: {line}");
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
        assert_eq!(
            names,
            vec![
                "peer",
                "compact",
                "recent",
                "mark",
                "unmark",
                "help",
                "memory",
                "nudge",
                "abort",
                "insert",
                "prompt",
                "queue",
                "cancel",
                "task",
                "input",
                "plan",
                "metadata",
                "mode",
                "delegate",
                "skill:<plugin>:<skill>",
                "cmd:<plugin>:<command>",
                "agent:<plugin>:<agent>"
            ]
        );
    }

    #[test]
    fn render_help_mentions_every_command_by_name() {
        let text = render_help();
        for spec in command_specs() {
            assert!(
                text.contains(&format!("`/{}`", spec.name)),
                "missing `/{}` in help text",
                spec.name
            );
        }
    }

    #[test]
    fn render_help_is_grouped_markdown() {
        let text = render_help();
        assert!(text.starts_with("## Available Commands"));
        // Every group with at least one advertised command gets its heading.
        let specs = command_specs();
        for (title, names) in HELP_GROUPS {
            let expected = names.iter().any(|n| specs.iter().any(|s| s.name == *n));
            assert_eq!(
                text.contains(&format!("### {title}")),
                expected,
                "heading presence mismatch for {title}"
            );
        }
        // Argument hints are backtick-quoted separately from the command name.
        assert!(text.contains("- `/mark` `n[,n..]` — Protect messages from compaction."));
        // No command falls through to the "Other" fallback group today.
        assert!(!text.contains("### Other"));
    }

    #[test]
    fn parses_memory_list() {
        assert!(matches!(
            parse_slash("/memory"),
            Some(Ok(SlashCommand::Memory(MemoryCommand::List { scope: None })))
        ));
        assert!(matches!(
            parse_slash("/memory list"),
            Some(Ok(SlashCommand::Memory(MemoryCommand::List { scope: None })))
        ));
        assert!(matches!(
            parse_slash("/memory list user"),
            Some(Ok(SlashCommand::Memory(MemoryCommand::List { scope }))) if scope == Some("user".to_string())
        ));
    }

    #[test]
    fn parses_memory_add() {
        let cmd = parse_slash("/memory add user remember this");
        match cmd {
            Some(Ok(SlashCommand::Memory(MemoryCommand::Add { scope, content }))) => {
                assert_eq!(scope, "user");
                assert_eq!(content, "remember this");
            }
            _ => panic!("Expected Memory Add, got {:?}", cmd),
        }
    }

    #[test]
    fn parses_memory_add_missing_args() {
        assert!(matches!(parse_slash("/memory add"), Some(Err(_))));
        assert!(matches!(parse_slash("/memory add user"), Some(Err(_))));
    }

    #[test]
    fn parses_memory_delete() {
        let cmd = parse_slash("/memory delete user abc123");
        match cmd {
            Some(Ok(SlashCommand::Memory(MemoryCommand::Delete { scope, id }))) => {
                assert_eq!(scope, "user");
                assert_eq!(id, "abc123");
            }
            _ => panic!("Expected Memory Delete, got {:?}", cmd),
        }
    }

    #[test]
    fn parses_memory_delete_missing_args() {
        assert!(matches!(parse_slash("/memory delete"), Some(Err(_))));
        assert!(matches!(parse_slash("/memory delete user"), Some(Err(_))));
    }

    #[test]
    fn parses_memory_promote() {
        let cmd = parse_slash("/memory promote session abc123 project");
        match cmd {
            Some(Ok(SlashCommand::Memory(MemoryCommand::Promote { source, id, target }))) => {
                assert_eq!(source, "session");
                assert_eq!(id, "abc123");
                assert_eq!(target, "project");
            }
            _ => panic!("Expected Memory Promote, got {:?}", cmd),
        }
    }

    #[test]
    fn parses_memory_promote_missing_args() {
        assert!(matches!(parse_slash("/memory promote"), Some(Err(_))));
        assert!(matches!(parse_slash("/memory promote session"), Some(Err(_))));
        assert!(matches!(parse_slash("/memory promote session abc"), Some(Err(_))));
    }

    #[test]
    fn parses_memory_search() {
        let cmd = parse_slash("/memory search my query here");
        match cmd {
            Some(Ok(SlashCommand::Memory(MemoryCommand::Search { query }))) => {
                assert_eq!(query, "my query here");
            }
            _ => panic!("Expected Memory Search, got {:?}", cmd),
        }
    }

    #[test]
    fn parses_memory_search_missing_query() {
        assert!(matches!(parse_slash("/memory search"), Some(Err(_))));
    }

    #[test]
    fn parses_memory_unknown_subcommand() {
        assert!(matches!(parse_slash("/memory bogus"), Some(Err(_))));
    }

    #[test]
    fn parses_nudge_set() {
        let cmd = parse_slash("/nudge plan-not-empty some prompt text");
        match &cmd {
            Some(Ok(SlashCommand::Nudge(NudgeCommand::Set {
                condition,
                prompt,
                timeout_secs,
            }))) => {
                assert_eq!(*condition, NudgeCondition::PlanNotEmpty);
                assert_eq!(prompt, "some prompt text");
                assert_eq!(*timeout_secs, None);
            }
            _ => panic!("Expected Nudge Set, got {:?}", cmd),
        }
        // The legacy braced token still parses to the same command.
        assert_eq!(parse_slash("/nudge {plan-not-empty} some prompt text"), cmd);
    }

    #[test]
    fn parses_nudge_plan_not_empty_with_timeout_suffix() {
        let cmd = parse_slash("/nudge plan-not-empty:60 keep going");
        match &cmd {
            Some(Ok(SlashCommand::Nudge(NudgeCommand::Set {
                condition,
                prompt,
                timeout_secs,
            }))) => {
                assert_eq!(*condition, NudgeCondition::PlanNotEmpty);
                assert_eq!(prompt, "keep going");
                assert_eq!(*timeout_secs, Some(60));
            }
            _ => panic!("Expected Nudge Set with timeout, got {:?}", cmd),
        }
        // The legacy braced token accepts the suffix too.
        assert_eq!(parse_slash("/nudge {plan-not-empty:60} keep going"), cmd);
    }

    #[test]
    fn parses_nudge_rejects_malformed_timeout_suffixes() {
        // Non-numeric, zero, and negative suffixes are usage errors, as is a
        // suffix on the `429` condition (only `plan-not-empty` takes one).
        for line in [
            "/nudge plan-not-empty:abc keep going",
            "/nudge plan-not-empty:0 keep going",
            "/nudge plan-not-empty:-5 keep going",
            "/nudge plan-not-empty: keep going",
            "/nudge 429:60 keep going",
        ] {
            assert!(matches!(parse_slash(line), Some(Err(_))), "expected usage error for {line}");
        }
    }

    #[test]
    fn parses_nudge_429_set() {
        let cmd = parse_slash("/nudge 429 slow down and retry");
        match &cmd {
            Some(Ok(SlashCommand::Nudge(NudgeCommand::Set {
                condition,
                prompt,
                timeout_secs,
            }))) => {
                assert_eq!(*condition, NudgeCondition::RateLimited);
                assert_eq!(prompt, "slow down and retry");
                assert_eq!(*timeout_secs, None);
            }
            _ => panic!("Expected Nudge Set, got {:?}", cmd),
        }
        // The legacy braced token still parses to the same command.
        assert_eq!(parse_slash("/nudge {429} slow down and retry"), cmd);
        // The two condition tokens coexist: each parses to its own variant.
        assert!(matches!(
            parse_slash("/nudge plan-not-empty keep going"),
            Some(Ok(SlashCommand::Nudge(NudgeCommand::Set {
                condition: NudgeCondition::PlanNotEmpty,
                ..
            })))
        ));
        // A `429` token without a prompt is a usage error, like `plan-not-empty`.
        assert!(matches!(parse_slash("/nudge 429"), Some(Err(_))));
    }

    #[test]
    fn nudge_condition_tokens_round_trip() {
        for condition in [NudgeCondition::PlanNotEmpty, NudgeCondition::RateLimited] {
            let token = nudge_condition_token(condition);
            assert_eq!(parse_nudge_condition(token), Some((condition, None)));
        }
        // The config token round-trips the timeout suffix as well.
        let config = NudgeConfig {
            condition: NudgeCondition::PlanNotEmpty,
            prompt: String::new(),
            timeout_secs: Some(60),
        };
        assert_eq!(nudge_config_token(&config), "plan-not-empty:60");
        assert_eq!(
            parse_nudge_condition(&nudge_config_token(&config)),
            Some((NudgeCondition::PlanNotEmpty, Some(60)))
        );
    }

    #[test]
    fn parses_nudge_off_and_disable() {
        assert!(matches!(
            parse_slash("/nudge off"),
            Some(Ok(SlashCommand::Nudge(NudgeCommand::Off)))
        ));
        assert!(matches!(
            parse_slash("/nudge disable"),
            Some(Ok(SlashCommand::Nudge(NudgeCommand::Off)))
        ));
    }

    #[test]
    fn parses_nudge_status() {
        assert!(matches!(
            parse_slash("/nudge"),
            Some(Ok(SlashCommand::Nudge(NudgeCommand::Status)))
        ));
    }

    #[test]
    fn parses_nudge_plan_not_empty_once_bare_toggle() {
        // Unlike `plan-not-empty`/`429`, this condition takes no <prompt> --
        // it always uses the built-in DEFAULT_PLAN_CONTINUATION_PROMPT text.
        let cmd = parse_slash("/nudge plan-not-empty-once");
        match &cmd {
            Some(Ok(SlashCommand::Nudge(NudgeCommand::Set {
                condition,
                prompt,
                timeout_secs,
            }))) => {
                assert_eq!(*condition, NudgeCondition::PlanNotEmptyOnce);
                assert_eq!(prompt, crate::acp_server::DEFAULT_PLAN_CONTINUATION_PROMPT);
                assert_eq!(*timeout_secs, None);
            }
            _ => panic!("Expected Nudge Set for plan-not-empty-once, got {:?}", cmd),
        }
        // Trailing text after the bare toggle is not accepted -- it's not a
        // <prompt>-taking condition, so anything extra falls through to the
        // generic parser and fails as an unrecognized condition token.
        assert!(matches!(parse_slash("/nudge plan-not-empty-once extra text"), Some(Err(_))));
    }

    #[test]
    fn parses_nudge_bad_args() {
        // Unknown condition token.
        assert!(matches!(parse_slash("/nudge {bogus} keep going"), Some(Err(_))));
        // Known condition but no prompt.
        assert!(matches!(parse_slash("/nudge {plan-not-empty}"), Some(Err(_))));
        // Bare word that is neither off/disable nor a condition.
        assert!(matches!(parse_slash("/nudge keep going"), Some(Err(_))));
    }

    mod cancel {
        use super::*;
        use crate::acp_server::CancelToken;
        use crate::config::CompactionConfig;
        use drift_core::SessionManager;
        use drift_provider::{MockProvider, TextGenerator};
        use drift_script_ai::AcpBinding;
        use drift_tools::{McpClientManager, ToolRegistry};
        use std::sync::Arc;
        use tokio::sync::Mutex;

        fn test_state() -> (ServerState, DriftSessionId) {
            let session_manager = SessionManager::new();
            let state = ServerState {
                provider_config: None,
                max_generations_per_turn: None,
                provider: Arc::new(Mutex::new(MockProvider::new(vec![])))
                    as Arc<Mutex<dyn TextGenerator>>,
                tool_registry: Arc::new(ToolRegistry::new()),
                mcp_client_manager: Arc::new(McpClientManager::new()),
                session_manager: session_manager.clone(),
                acp_binding: AcpBinding::with_shared(Arc::new(session_manager)),
                workflow_definition: None,
                preload_session_id: None,
                stream: false,
                compaction: CompactionConfig::default(),
                context_window: 0,
                cancellations: Default::default(),
                connections: Default::default(),
                turn_timeout: None,
                model: Arc::new(tokio::sync::RwLock::new(String::new())),
                api_key_suffix: Arc::new(tokio::sync::RwLock::new(None)),
                permissions: Default::default(),
                system_prompt: String::new(),
                memory: MemoryBinding::empty(),
                tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
                hooks: Default::default(),
                requires_reasoning_content_field: false,
                default_tool_timeout: std::time::Duration::from_secs(30),
                client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
                client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
                active_wakeups: Default::default(),
                resolved_path: None,
                provider_overrides: Default::default(),
                config: Arc::new(crate::config::DriftConfig::default()),
            };
            (state, DriftSessionId("cancel-test".to_string()))
        }

        #[tokio::test]
        async fn cancel_without_turn_reports_no_turn_in_progress() {
            let (state, sid) = test_state();
            let reply =
                dispatch(&state, &sid, SlashCommand::Cancel, &None, SlashOutputFormat::Chat).await;
            assert_eq!(reply, "No turn in progress.");
        }

        #[tokio::test]
        async fn cancel_signals_the_registered_turn_token() {
            let (state, sid) = test_state();
            let token = CancelToken::default();
            state.cancellations.lock().await.insert(sid.0.clone(), token.clone());

            let reply =
                dispatch(&state, &sid, SlashCommand::Cancel, &None, SlashOutputFormat::Chat).await;

            assert_eq!(reply, "Turn cancelled.");
            assert!(token.is_cancelled(), "the in-flight turn's token must be signalled");
        }
    }

    mod plan {
        use super::*;
        use crate::config::CompactionConfig;
        use drift_core::SessionManager;
        use drift_provider::{MockProvider, TextGenerator};
        use drift_script_ai::AcpBinding;
        use drift_tools::{McpClientManager, ToolRegistry};
        use std::sync::Arc;
        use tokio::sync::Mutex;

        async fn test_state() -> (ServerState, DriftSessionId) {
            let session_manager = SessionManager::new();
            let session = session_manager.create_session("t".to_string()).await;
            let sid = session.id.clone();
            let state = ServerState {
                provider_config: None,
                max_generations_per_turn: None,
                provider: Arc::new(Mutex::new(MockProvider::new(vec![])))
                    as Arc<Mutex<dyn TextGenerator>>,
                tool_registry: Arc::new(ToolRegistry::new()),
                mcp_client_manager: Arc::new(McpClientManager::new()),
                session_manager: session_manager.clone(),
                acp_binding: AcpBinding::with_shared(Arc::new(session_manager)),
                workflow_definition: None,
                preload_session_id: None,
                stream: false,
                compaction: CompactionConfig::default(),
                context_window: 0,
                cancellations: Default::default(),
                connections: Default::default(),
                turn_timeout: None,
                model: Arc::new(tokio::sync::RwLock::new(String::new())),
                api_key_suffix: Arc::new(tokio::sync::RwLock::new(None)),
                permissions: Default::default(),
                system_prompt: String::new(),
                memory: MemoryBinding::empty(),
                tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
                hooks: Default::default(),
                requires_reasoning_content_field: false,
                default_tool_timeout: std::time::Duration::from_secs(30),
                client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
                client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
                active_wakeups: Default::default(),
                resolved_path: None,
                provider_overrides: Default::default(),
                config: Arc::new(crate::config::DriftConfig::default()),
            };
            (state, sid)
        }

        #[tokio::test]
        async fn plan_with_no_items_reports_empty_in_both_formats() {
            let (state, sid) = test_state().await;
            let acp =
                dispatch(&state, &sid, SlashCommand::Plan, &None, SlashOutputFormat::Acp).await;
            assert_eq!(acp, "[]");
            let chat =
                dispatch(&state, &sid, SlashCommand::Plan, &None, SlashOutputFormat::Chat).await;
            assert_eq!(chat, "No plan items.");
        }

        #[tokio::test]
        async fn acp_format_returns_raw_json_array_with_every_status() {
            let (state, sid) = test_state().await;
            state
                .session_manager
                .apply_plan_op(
                    &sid,
                    drift_core::plan::PlanOp::Add { content: "open item".into(), order: None },
                )
                .await
                .unwrap();
            state
                .session_manager
                .apply_plan_op(
                    &sid,
                    drift_core::plan::PlanOp::Add {
                        content: "in progress item".into(),
                        order: None,
                    },
                )
                .await
                .unwrap();
            state
                .session_manager
                .apply_plan_op(
                    &sid,
                    drift_core::plan::PlanOp::Update {
                        id: 2,
                        content: None,
                        order: None,
                        status: Some(drift_core::plan::PlanItemStatus::InProgress),
                    },
                )
                .await
                .unwrap();
            state
                .session_manager
                .apply_plan_op(
                    &sid,
                    drift_core::plan::PlanOp::Add { content: "closed item".into(), order: None },
                )
                .await
                .unwrap();
            state
                .session_manager
                .apply_plan_op(&sid, drift_core::plan::PlanOp::Close { id: 3 })
                .await
                .unwrap();

            let reply =
                dispatch(&state, &sid, SlashCommand::Plan, &None, SlashOutputFormat::Acp).await;

            let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap_or_else(|e| {
                panic!("ACP /plan reply must be valid JSON: {e}; got: {reply}")
            });
            let items = parsed.as_array().expect("top-level JSON array");
            assert_eq!(items.len(), 3, "every status must be included, not just open items");
            assert_eq!(items[0]["content"], "open item");
            assert_eq!(items[0]["status"], "open");
            assert_eq!(items[1]["content"], "in progress item");
            assert_eq!(items[1]["status"], "in_progress");
            assert_eq!(items[2]["content"], "closed item");
            assert_eq!(items[2]["status"], "closed");
        }

        #[tokio::test]
        async fn chat_format_renders_a_markdown_checklist() {
            let (state, sid) = test_state().await;
            state
                .session_manager
                .apply_plan_op(
                    &sid,
                    drift_core::plan::PlanOp::Add {
                        content: "write the tests".into(),
                        order: None,
                    },
                )
                .await
                .unwrap();
            state
                .session_manager
                .apply_plan_op(&sid, drift_core::plan::PlanOp::Close { id: 1 })
                .await
                .unwrap();

            let reply =
                dispatch(&state, &sid, SlashCommand::Plan, &None, SlashOutputFormat::Chat).await;

            assert!(reply.contains("## Plan"), "got: {reply}");
            assert!(reply.contains("- [x] `1` write the tests"), "got: {reply}");
            // Must not be parseable as a bare JSON array -- it's rendered text.
            assert!(serde_json::from_str::<serde_json::Value>(&reply).is_err());
        }
    }

    mod metadata {
        use super::*;
        use crate::config::CompactionConfig;
        use aisdk::core::messages::Message as AiMessage;
        use drift_core::SessionManager;
        use drift_provider::{MockProvider, TextGenerator};
        use drift_script_ai::AcpBinding;
        use drift_tools::{McpClientManager, ToolRegistry};
        use std::sync::Arc;
        use tokio::sync::Mutex;

        async fn test_state() -> (ServerState, DriftSessionId) {
            let session_manager = SessionManager::new();
            let session = session_manager.create_session("Metadata Test".to_string()).await;
            let sid = session.id.clone();
            let state = ServerState {
                provider_config: None,
                max_generations_per_turn: None,
                provider: Arc::new(Mutex::new(MockProvider::new(vec![])))
                    as Arc<Mutex<dyn TextGenerator>>,
                tool_registry: Arc::new(ToolRegistry::new()),
                mcp_client_manager: Arc::new(McpClientManager::new()),
                session_manager: session_manager.clone(),
                acp_binding: AcpBinding::with_shared(Arc::new(session_manager)),
                workflow_definition: None,
                preload_session_id: None,
                stream: false,
                compaction: CompactionConfig::default(),
                context_window: 0,
                cancellations: Default::default(),
                connections: Default::default(),
                turn_timeout: None,
                model: Arc::new(tokio::sync::RwLock::new(String::new())),
                api_key_suffix: Arc::new(tokio::sync::RwLock::new(None)),
                permissions: Default::default(),
                system_prompt: String::new(),
                memory: MemoryBinding::empty(),
                tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
                hooks: Default::default(),
                requires_reasoning_content_field: false,
                default_tool_timeout: std::time::Duration::from_secs(30),
                client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
                client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
                active_wakeups: Default::default(),
                resolved_path: None,
                provider_overrides: Default::default(),
                config: Arc::new(crate::config::DriftConfig::default()),
            };
            (state, sid)
        }

        #[tokio::test]
        async fn acp_format_returns_raw_json_matching_session_load_s_own_meta() {
            let (state, sid) = test_state().await;
            state.session_manager.add_message(&sid, AiMessage::User("hello".into())).await.unwrap();

            let reply =
                dispatch(&state, &sid, SlashCommand::Metadata, &None, SlashOutputFormat::Acp).await;

            let parsed: serde_json::Value = serde_json::from_str(&reply).unwrap_or_else(|e| {
                panic!("ACP /metadata reply must be valid JSON: {e}; got: {reply}")
            });
            assert_eq!(parsed["sessionId"], sid.0);
            assert_eq!(parsed["title"], "Metadata Test");
            assert_eq!(parsed["messageCount"], 1);
            assert!(parsed["createdAt"].is_string());
            assert!(parsed["lastUserMessageAt"].is_string());
            assert!(parsed["effectiveMode"].is_string());

            // Must be exactly the same map `session/load`/`session/resume`
            // attach via `_meta` -- /metadata is meant to surface identical
            // data mid-session, not a divergent view of it.
            let direct_meta = AcpServer::build_session_metadata_meta(&state, &sid.0).await;
            assert_eq!(parsed, serde_json::Value::Object(direct_meta));
        }

        #[tokio::test]
        async fn chat_format_renders_a_markdown_key_value_list() {
            let (state, sid) = test_state().await;

            let reply =
                dispatch(&state, &sid, SlashCommand::Metadata, &None, SlashOutputFormat::Chat)
                    .await;

            assert!(reply.contains("## Session Metadata"), "got: {reply}");
            assert!(reply.contains(&format!("**Session ID**: {}", sid.0)), "got: {reply}");
            assert!(reply.contains("**Title**: Metadata Test"), "got: {reply}");
            assert!(reply.contains("**Message count**: 0"), "got: {reply}");
            // A session with no messages yet has no lastUserMessageAt --
            // must be omitted, not rendered as "null".
            assert!(!reply.contains("Last user message at"), "got: {reply}");
            // Must not be parseable as bare JSON -- it's rendered text.
            assert!(serde_json::from_str::<serde_json::Value>(&reply).is_err());
        }

        #[tokio::test]
        async fn metadata_reflects_the_session_s_own_cwd_when_set() {
            let (state, sid) = test_state().await;
            state
                .session_manager
                .set_session_cwd(&sid, std::path::PathBuf::from("/tmp/my-project"))
                .await
                .unwrap();

            let acp =
                dispatch(&state, &sid, SlashCommand::Metadata, &None, SlashOutputFormat::Acp).await;
            let parsed: serde_json::Value = serde_json::from_str(&acp).unwrap();
            assert_eq!(parsed["cwd"], "/tmp/my-project");

            let chat =
                dispatch(&state, &sid, SlashCommand::Metadata, &None, SlashOutputFormat::Chat)
                    .await;
            assert!(chat.contains("**Cwd**: /tmp/my-project"), "got: {chat}");
        }

        #[tokio::test]
        async fn metadata_reports_the_active_model_and_masked_api_key_suffix_when_set() {
            let (state, sid) = test_state().await;
            *state.model.write().await = "claude-sonnet-4-5".to_string();
            *state.api_key_suffix.write().await = Some("ab12".to_string());

            let acp =
                dispatch(&state, &sid, SlashCommand::Metadata, &None, SlashOutputFormat::Acp).await;
            let parsed: serde_json::Value = serde_json::from_str(&acp).unwrap();
            assert_eq!(parsed["model"], "claude-sonnet-4-5");
            assert_eq!(parsed["apiKeySuffix"], "ab12");

            let chat =
                dispatch(&state, &sid, SlashCommand::Metadata, &None, SlashOutputFormat::Chat)
                    .await;
            assert!(chat.contains("**Model**: claude-sonnet-4-5"), "got: {chat}");
            assert!(chat.contains("**Api key suffix**: ab12"), "got: {chat}");
        }

        #[tokio::test]
        async fn metadata_omits_api_key_suffix_in_chat_mode_when_no_key_is_configured() {
            let (state, sid) = test_state().await;

            let chat =
                dispatch(&state, &sid, SlashCommand::Metadata, &None, SlashOutputFormat::Chat)
                    .await;
            assert!(
                !chat.contains("Api key suffix"),
                "no api key configured must omit the field, not render it as null: {chat}"
            );
        }
    }

    mod mode_command {
        use super::*;
        use crate::config::{CompactionConfig, PermissionMode};
        use drift_core::SessionManager;
        use drift_provider::{MockProvider, TextGenerator};
        use drift_script_ai::AcpBinding;
        use drift_tools::{McpClientManager, ToolRegistry};
        use std::sync::Arc;
        use tokio::sync::Mutex;

        async fn test_state() -> (ServerState, DriftSessionId) {
            let session_manager = SessionManager::new();
            let session = session_manager.create_session("Mode Test".to_string()).await;
            let sid = session.id.clone();
            let state = ServerState {
                provider_config: None,
                max_generations_per_turn: None,
                provider: Arc::new(Mutex::new(MockProvider::new(vec![])))
                    as Arc<Mutex<dyn TextGenerator>>,
                tool_registry: Arc::new(ToolRegistry::new()),
                mcp_client_manager: Arc::new(McpClientManager::new()),
                session_manager: session_manager.clone(),
                acp_binding: AcpBinding::with_shared(Arc::new(session_manager)),
                workflow_definition: None,
                preload_session_id: None,
                stream: false,
                compaction: CompactionConfig::default(),
                context_window: 0,
                cancellations: Default::default(),
                connections: Default::default(),
                turn_timeout: None,
                model: Arc::new(tokio::sync::RwLock::new(String::new())),
                api_key_suffix: Arc::new(tokio::sync::RwLock::new(None)),
                permissions: Default::default(),
                system_prompt: String::new(),
                memory: MemoryBinding::empty(),
                tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
                hooks: Default::default(),
                requires_reasoning_content_field: false,
                default_tool_timeout: std::time::Duration::from_secs(30),
                client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
                client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
                active_wakeups: Default::default(),
                resolved_path: None,
                provider_overrides: Default::default(),
                config: Arc::new(crate::config::DriftConfig::default()),
            };
            (state, sid)
        }

        #[tokio::test]
        async fn no_argument_shows_the_current_mode_and_the_full_list() {
            let (state, sid) = test_state().await;

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Mode { mode_id: None },
                &None,
                SlashOutputFormat::Acp,
            )
            .await;

            assert!(reply.contains("Current mode: enforce"), "got: {reply}");
            for mode in PermissionMode::ALL {
                assert!(reply.contains(mode.wire_id()), "missing {} in: {reply}", mode.wire_id());
            }
            // The current mode is marked distinctly from the rest.
            assert!(reply.contains("* enforce"), "got: {reply}");
        }

        #[tokio::test]
        async fn switching_to_a_known_mode_actually_changes_enforcement() {
            let (state, sid) = test_state().await;
            assert_eq!(state.permissions.effective_mode(&sid.0).await, PermissionMode::Enforce);

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Mode { mode_id: Some("bypass".to_string()) },
                &None,
                SlashOutputFormat::Acp,
            )
            .await;

            assert!(reply.contains("Mode set to bypass"), "got: {reply}");
            assert_eq!(state.permissions.effective_mode(&sid.0).await, PermissionMode::Bypass);

            // Reflected back by a no-argument /mode too.
            let status = dispatch(
                &state,
                &sid,
                SlashCommand::Mode { mode_id: None },
                &None,
                SlashOutputFormat::Acp,
            )
            .await;
            assert!(status.contains("Current mode: bypass"), "got: {status}");
        }

        #[tokio::test]
        async fn switching_to_an_unknown_mode_leaves_enforcement_unchanged() {
            let (state, sid) = test_state().await;

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Mode { mode_id: Some("nonexistent".to_string()) },
                &None,
                SlashOutputFormat::Acp,
            )
            .await;

            assert!(reply.contains("Unknown mode 'nonexistent'"), "got: {reply}");
            assert_eq!(state.permissions.effective_mode(&sid.0).await, PermissionMode::Enforce);
        }

        #[tokio::test]
        async fn mode_switch_is_visible_through_the_acp_session_mode_state_too() {
            // /mode and ACP session/set_mode must not drift out of sync:
            // both write through PermissionRuntime::set_mode_override, so
            // build_session_mode_state (what session/load's `_meta` and
            // SessionModeState report) must reflect a /mode switch exactly
            // as it would a session/set_mode call.
            let (state, sid) = test_state().await;
            dispatch(
                &state,
                &sid,
                SlashCommand::Mode { mode_id: Some("ask".to_string()) },
                &None,
                SlashOutputFormat::Acp,
            )
            .await;

            let mode_state = AcpServer::build_session_mode_state(&state, &sid.0).await;
            assert_eq!(mode_state.current_mode_id.0.as_ref(), "ask");
        }
    }

    mod memory_refresh {
        use super::*;
        use crate::config::CompactionConfig;
        use aisdk::core::messages::SystemMessage;
        use drift_core::{MemoryManager, SessionManager};
        use drift_provider::{MockProvider, TextGenerator};
        use drift_script_ai::AcpBinding;
        use drift_tools::{McpClientManager, ToolRegistry};
        use std::sync::Arc;
        use tokio::sync::Mutex;

        /// Builds a `ServerState` whose memory scopes persist under `dir`
        /// (so `save()` succeeds) and a session seeded with the usual initial
        /// system-prompt message.
        async fn test_setup(dir: &std::path::Path) -> (ServerState, DriftSessionId) {
            let scope = |name: &str| {
                Arc::new(Mutex::new(MemoryManager::with_storage(dir.join(format!("{name}.yaml")))))
            };
            let memory = MemoryBinding::with_managers(
                scope("global"),
                scope("user"),
                scope("project"),
                scope("session"),
            );
            let session_manager = SessionManager::new();
            let session = session_manager.create_session("t".to_string()).await;
            let sid = session.id.clone();
            session_manager
                .add_message(&sid, Message::System(SystemMessage::new("base system prompt")))
                .await
                .unwrap();
            let state = ServerState {
                resolved_path: None,
                provider_config: None,
                max_generations_per_turn: None,
                provider: Arc::new(Mutex::new(MockProvider::new(vec![])))
                    as Arc<Mutex<dyn TextGenerator>>,
                tool_registry: Arc::new(ToolRegistry::new()),
                mcp_client_manager: Arc::new(McpClientManager::new()),
                session_manager: session_manager.clone(),
                acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
                workflow_definition: None,
                preload_session_id: None,
                stream: false,
                compaction: CompactionConfig {
                    enabled: false,
                    keep_recent_messages: 2,
                    max_rounds: 2,
                    ..Default::default()
                },
                context_window: 0,
                cancellations: Default::default(),
                connections: Default::default(),
                turn_timeout: None,
                model: Arc::new(tokio::sync::RwLock::new(String::new())),
                api_key_suffix: Arc::new(tokio::sync::RwLock::new(None)),
                permissions: Default::default(),
                system_prompt: "base system prompt".to_string(),
                memory,
                tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
                hooks: Default::default(),
                requires_reasoning_content_field: false,
                default_tool_timeout: std::time::Duration::from_secs(30),
                client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
                client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
                active_wakeups: Default::default(),
                provider_overrides: Default::default(),
                config: Arc::new(crate::config::DriftConfig::default()),
            };
            (state, sid)
        }

        /// Parses and dispatches a slash-command line, returning the reply.
        async fn run(state: &ServerState, sid: &DriftSessionId, line: &str) -> String {
            let cmd = parse_slash(line).expect("slash").expect("valid command");
            dispatch(state, sid, cmd, &None, SlashOutputFormat::Chat).await
        }

        /// Contents of every snapshot System message currently in the history.
        async fn snapshots(state: &ServerState, sid: &DriftSessionId) -> Vec<String> {
            state
                .session_manager
                .get_messages(sid)
                .await
                .unwrap()
                .iter()
                .filter_map(|m| match m {
                    Message::System(s) if s.content.starts_with(MEMORY_SNAPSHOT_MARKER) => {
                        Some(s.content.clone())
                    }
                    _ => None,
                })
                .collect()
        }

        async fn count(state: &ServerState, sid: &DriftSessionId) -> usize {
            state.session_manager.message_count(sid).await.unwrap()
        }

        /// Extracts the entry id from an `Added memory to '<scope>': [<id>]` reply.
        fn added_id(reply: &str) -> String {
            reply.rsplit('[').next().unwrap().trim_end_matches(']').to_string()
        }

        #[tokio::test]
        async fn add_appends_snapshot_system_message() {
            let dir = tempfile::tempdir().unwrap();
            let (state, sid) = test_setup(dir.path()).await;
            let before = count(&state, &sid).await;

            let reply = run(&state, &sid, "/memory add user remember the plan").await;

            assert!(reply.starts_with("Added memory to 'user'"), "unexpected reply: {reply}");
            assert_eq!(count(&state, &sid).await, before + 1);
            let snaps = snapshots(&state, &sid).await;
            assert_eq!(snaps.len(), 1);
            assert!(snaps[0].contains("## Memories"));
            assert!(snaps[0].contains("- remember the plan"));
        }

        #[tokio::test]
        async fn add_duplicate_does_not_append() {
            let dir = tempfile::tempdir().unwrap();
            let (state, sid) = test_setup(dir.path()).await;
            run(&state, &sid, "/memory add user remember the plan").await;
            let before = count(&state, &sid).await;

            let reply = run(&state, &sid, "/memory add user remember the plan").await;

            assert!(reply.contains("Duplicate"), "unexpected reply: {reply}");
            assert_eq!(count(&state, &sid).await, before);
            assert_eq!(snapshots(&state, &sid).await.len(), 1);
        }

        #[tokio::test]
        async fn delete_refreshes_only_on_success() {
            let dir = tempfile::tempdir().unwrap();
            let (state, sid) = test_setup(dir.path()).await;
            let reply = run(&state, &sid, "/memory add user remember the plan").await;
            let id = added_id(&reply);
            let before = count(&state, &sid).await;

            // A missing id must not touch the history.
            let reply = run(&state, &sid, "/memory delete user no-such-id").await;
            assert!(reply.contains("not found"), "unexpected reply: {reply}");
            assert_eq!(count(&state, &sid).await, before);

            // A real delete replaces the snapshot; the last memory going away
            // is announced as an explicitly empty section.
            let reply = run(&state, &sid, &format!("/memory delete user {id}")).await;
            assert!(reply.starts_with("Deleted memory"), "unexpected reply: {reply}");
            let snaps = snapshots(&state, &sid).await;
            assert_eq!(snaps.len(), 1);
            assert!(!snaps[0].contains("remember the plan"));
            assert!(snaps[0].contains("(none)"));
        }

        #[tokio::test]
        async fn promote_refreshes_snapshot() {
            let dir = tempfile::tempdir().unwrap();
            let (state, sid) = test_setup(dir.path()).await;
            let reply = run(&state, &sid, "/memory add session keep it").await;
            let id = added_id(&reply);

            let reply = run(&state, &sid, &format!("/memory promote session {id} project")).await;

            assert!(reply.starts_with("Promoted memory"), "unexpected reply: {reply}");
            let snaps = snapshots(&state, &sid).await;
            assert_eq!(snaps.len(), 1);
            assert!(snaps[0].contains("### Project"));
            assert!(snaps[0].contains("- keep it"));

            // A failed promote (id already moved) leaves the history alone.
            let before = count(&state, &sid).await;
            let reply = run(&state, &sid, &format!("/memory promote session {id} project")).await;
            assert!(reply.contains("Promote failed"), "unexpected reply: {reply}");
            assert_eq!(count(&state, &sid).await, before);
        }

        #[tokio::test]
        async fn list_and_search_do_not_append() {
            let dir = tempfile::tempdir().unwrap();
            let (state, sid) = test_setup(dir.path()).await;
            run(&state, &sid, "/memory add user remember the plan").await;
            let before = count(&state, &sid).await;

            run(&state, &sid, "/memory list").await;
            run(&state, &sid, "/memory list user").await;
            run(&state, &sid, "/memory search plan").await;

            assert_eq!(count(&state, &sid).await, before);
            assert_eq!(snapshots(&state, &sid).await.len(), 1);
        }

        #[tokio::test]
        async fn repeated_adds_keep_single_latest_snapshot() {
            let dir = tempfile::tempdir().unwrap();
            let (state, sid) = test_setup(dir.path()).await;

            run(&state, &sid, "/memory add user fact one").await;
            run(&state, &sid, "/memory add user fact two").await;
            run(&state, &sid, "/memory add project fact three").await;

            // Exactly one snapshot survives: the seed system prompt plus the
            // latest snapshot, which sits at the end of the history and holds
            // all three facts.
            let messages = state.session_manager.get_messages(&sid).await.unwrap();
            assert_eq!(messages.len(), 2);
            let snaps = snapshots(&state, &sid).await;
            assert_eq!(snaps.len(), 1);
            assert!(matches!(
                messages.last().unwrap(),
                Message::System(s) if s.content.starts_with(MEMORY_SNAPSHOT_MARKER)
            ));
            for fact in ["fact one", "fact two", "fact three"] {
                assert!(snaps[0].contains(&format!("- {fact}")), "missing {fact}");
            }
        }
    }

    mod delegate {
        use super::*;
        use crate::config::CompactionConfig;
        use drift_core::{DelegationInfo, SessionId, SessionManager};
        use drift_provider::{MockProvider, TextGenerator};
        use drift_script_ai::AcpBinding;
        use drift_tools::{McpClientManager, ToolRegistry};
        use std::sync::Arc;
        use tokio::sync::Mutex;

        fn test_state() -> (ServerState, DriftSessionId) {
            let session_manager = SessionManager::new();
            let state = ServerState {
                provider_config: None,
                max_generations_per_turn: None,
                provider: Arc::new(Mutex::new(MockProvider::new(vec![])))
                    as Arc<Mutex<dyn TextGenerator>>,
                tool_registry: Arc::new(ToolRegistry::new()),
                mcp_client_manager: Arc::new(McpClientManager::new()),
                session_manager: session_manager.clone(),
                acp_binding: AcpBinding::with_shared(Arc::new(session_manager)),
                workflow_definition: None,
                preload_session_id: None,
                stream: false,
                compaction: CompactionConfig::default(),
                context_window: 0,
                cancellations: Default::default(),
                connections: Default::default(),
                turn_timeout: None,
                model: Arc::new(tokio::sync::RwLock::new(String::new())),
                api_key_suffix: Arc::new(tokio::sync::RwLock::new(None)),
                permissions: Default::default(),
                system_prompt: String::new(),
                memory: MemoryBinding::empty(),
                tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
                hooks: Default::default(),
                requires_reasoning_content_field: false,
                default_tool_timeout: std::time::Duration::from_secs(30),
                client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
                client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
                active_wakeups: Default::default(),
                resolved_path: None,
                provider_overrides: Default::default(),
                config: Arc::new(crate::config::DriftConfig::default()),
            };
            (state, DriftSessionId("delegate-test".to_string()))
        }

        #[tokio::test]
        async fn list_reports_no_delegations_when_none_exist() {
            let (state, sid) = test_state();
            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::List),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;
            assert_eq!(reply, "No delegations.");
        }

        #[tokio::test]
        async fn list_shows_a_registered_delegation() {
            let (state, sid) = test_state();
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id.clone(),
                    SessionId("deleg-sub-1".to_string()),
                    "summarize the repo".to_string(),
                    None,
                )
                .await;

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::List),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;
            // The delegation id is a bare, short number (e.g. "1"), not a
            // "deleg-N" prefix.
            assert_eq!(allocated_id, "1");
            assert!(reply.contains(&format!("`{allocated_id}`")), "unexpected reply: {reply}");
            assert!(reply.contains("summarize the repo"), "unexpected reply: {reply}");
        }

        #[tokio::test]
        async fn show_on_unknown_id_reports_no_such_delegation() {
            let (state, sid) = test_state();
            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: "deleg-999".to_string(),
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: None,
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;
            assert_eq!(reply, "No such delegation: deleg-999.");
        }

        #[tokio::test]
        async fn show_echoes_the_sub_sessions_own_history() {
            let (state, sid) = test_state();
            state.session_manager.create_session_with_id(&sid.0, "Test".to_string()).await;
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            let (deleg_id, ..) = state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id,
                    SessionId("deleg-sub-1".to_string()),
                    "task".to_string(),
                    None,
                )
                .await;
            // The sub-session itself must actually exist (as
            // `create_delegation_session` would create it for a real
            // delegation) with real conversation history for `Show` to
            // echo -- unlike the old destructively-drained `queue`, this is
            // read directly from the sub-session's own message history.
            let sub_id = SessionId("deleg-sub-1".to_string());
            state.session_manager.create_session_with_id(&sub_id.0, "Delegation".to_string()).await;
            state
                .session_manager
                .add_message(&sub_id, Message::System("sys prompt".into()))
                .await
                .unwrap();
            state
                .session_manager
                .add_message(&sub_id, Message::User("do it".into()))
                .await
                .unwrap();
            state
                .session_manager
                .add_message(&sub_id, Message::Assistant("line one".to_string().into()))
                .await
                .unwrap();
            state
                .session_manager
                .add_message(&sub_id, Message::Assistant("line two".to_string().into()))
                .await
                .unwrap();

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: deleg_id.clone(),
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: None,
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;

            assert!(reply.contains(&deleg_id), "unexpected reply: {reply}");
            assert!(reply.contains("line one"), "unexpected reply: {reply}");
            assert!(reply.contains("line two"), "unexpected reply: {reply}");
            // The system prompt is never echoed -- it's an implementation
            // detail, not conversation content.
            assert!(!reply.contains("sys prompt"), "unexpected reply: {reply}");
        }

        #[tokio::test]
        async fn show_stamps_each_echoed_message_with_its_own_timestamp() {
            let (state, sid) = test_state();
            state.session_manager.create_session_with_id(&sid.0, "Test".to_string()).await;
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            let (deleg_id, ..) = state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id,
                    SessionId("deleg-sub-1".to_string()),
                    "task".to_string(),
                    None,
                )
                .await;
            let sub_id = SessionId("deleg-sub-1".to_string());
            state.session_manager.create_session_with_id(&sub_id.0, "Delegation".to_string()).await;
            state
                .session_manager
                .add_message(&sub_id, Message::Assistant("hello".to_string().into()))
                .await
                .unwrap();

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: deleg_id,
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: None,
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;

            // Each echoed line is stamped `[<yymmddhhmm>] [<role>] <text>` --
            // the same local `yymmddhhmm` shape `/recent`'s own `before`
            // argument accepts, so a timestamp shown here can be pasted
            // straight into `/recent <n> <yymmddhhmm>`.
            let expected_ts = format_local_ts(
                &state.session_manager.get_session(&sub_id).await.unwrap().message_times[0],
            );
            assert!(
                reply.contains(&format!("[{expected_ts}] [assistant] hello")),
                "unexpected reply: {reply}"
            );
        }

        #[tokio::test]
        async fn show_with_a_smaller_tail_shows_only_the_last_n_messages() {
            let (state, sid) = test_state();
            state.session_manager.create_session_with_id(&sid.0, "Test".to_string()).await;
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            let (deleg_id, ..) = state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id,
                    SessionId("deleg-sub-1".to_string()),
                    "task".to_string(),
                    None,
                )
                .await;
            let sub_id = SessionId("deleg-sub-1".to_string());
            state.session_manager.create_session_with_id(&sub_id.0, "Delegation".to_string()).await;
            for i in 1..=5 {
                state
                    .session_manager
                    .add_message(&sub_id, Message::Assistant(format!("message {i}").into()))
                    .await
                    .unwrap();
            }

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: deleg_id,
                    tail: 2,
                    action: None,
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;

            assert!(reply.contains("message 4"), "unexpected reply: {reply}");
            assert!(reply.contains("message 5"), "unexpected reply: {reply}");
            assert!(!reply.contains("message 3"), "unexpected reply: {reply}");
            assert!(!reply.contains("message 1"), "unexpected reply: {reply}");
        }

        #[tokio::test]
        async fn show_on_a_sub_session_with_no_messages_yet_reports_that() {
            let (state, sid) = test_state();
            state.session_manager.create_session_with_id(&sid.0, "Test".to_string()).await;
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            let (deleg_id, ..) = state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id,
                    SessionId("deleg-sub-1".to_string()),
                    "task".to_string(),
                    None,
                )
                .await;
            state
                .session_manager
                .create_session_with_id("deleg-sub-1", "Delegation".to_string())
                .await;

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: deleg_id,
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: None,
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;

            assert!(reply.contains("No messages yet."), "unexpected reply: {reply}");
        }

        /// Regression test: a delegation's live `queue`/`result_summary`
        /// only ever carry one entry per full turn-round, and `queue` used
        /// to be destructively drained on first view -- so re-viewing an
        /// already-viewed, already-finished delegation previously showed
        /// nothing at all even though its own sub-session plainly has a
        /// full transcript on disk. `Show` must keep echoing that
        /// transcript directly regardless of how many times the delegation
        /// has already been viewed, and regardless of its status.
        #[tokio::test]
        async fn show_on_an_already_finished_delegation_still_echoes_its_sub_session_history() {
            let (state, sid) = test_state();
            state.session_manager.create_session_with_id(&sid.0, "Test".to_string()).await;
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            let (deleg_id, ..) = state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id,
                    SessionId("deleg-sub-1".to_string()),
                    "task".to_string(),
                    None,
                )
                .await;
            let sub_id = SessionId("deleg-sub-1".to_string());
            state.session_manager.create_session_with_id(&sub_id.0, "Delegation".to_string()).await;
            state
                .session_manager
                .add_message(
                    &sub_id,
                    Message::Assistant("the real final answer".to_string().into()),
                )
                .await
                .unwrap();
            state
                .session_manager
                .complete_delegation(
                    &sid,
                    &deleg_id,
                    drift_core::BackgroundTaskStatus::Completed,
                    Some("delegate [deleg-1]: the real final answer".to_string()),
                )
                .await;

            // View it twice -- unlike the old destructively-drained queue,
            // both views must see the same content since it's read from the
            // sub-session's own durable history each time.
            for _ in 0..2 {
                let reply = dispatch(
                    &state,
                    &sid,
                    SlashCommand::Delegate(DelegateCommand::Show {
                        id: deleg_id.clone(),
                        tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                        action: None,
                    }),
                    &None,
                    SlashOutputFormat::Chat,
                )
                .await;
                assert!(
                    reply.contains("the real final answer"),
                    "must echo the sub-session's own history: {reply}"
                );
            }
        }

        #[tokio::test]
        async fn show_with_send_forwards_into_the_mailbox_and_still_echoes_history() {
            let (state, sid) = test_state();
            state.session_manager.create_session_with_id(&sid.0, "Test".to_string()).await;
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            let (deleg_id, _token, mut mailbox_rx, _queue) = state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id,
                    SessionId("deleg-sub-1".to_string()),
                    "task".to_string(),
                    None,
                )
                .await;
            state
                .session_manager
                .create_session_with_id("deleg-sub-1", "Delegation".to_string())
                .await;

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: deleg_id.clone(),
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: Some(DelegateAction::Send { message: "keep going".to_string() }),
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;

            assert!(reply.contains(&format!("Sent to `{deleg_id}`")), "unexpected reply: {reply}");
            let forwarded = mailbox_rx.try_recv().expect("message must be forwarded");
            match forwarded {
                Message::User(u) => assert_eq!(u.content, "keep going"),
                other => panic!("expected a User message, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn show_with_send_to_a_finished_delegation_reports_the_failure() {
            let (state, sid) = test_state();
            state.session_manager.create_session_with_id(&sid.0, "Test".to_string()).await;
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            let (deleg_id, _token, mailbox_rx, _queue) = state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id,
                    SessionId("deleg-sub-1".to_string()),
                    "task".to_string(),
                    None,
                )
                .await;
            state
                .session_manager
                .create_session_with_id("deleg-sub-1", "Delegation".to_string())
                .await;
            // The delegation's background loop already exited: dropping
            // the receiver closes the mailbox from the send side.
            drop(mailbox_rx);

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: deleg_id.clone(),
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: Some(DelegateAction::Send { message: "keep going".to_string() }),
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;

            assert!(
                reply.contains("no longer running") && reply.contains("not delivered"),
                "unexpected reply: {reply}"
            );
        }

        #[tokio::test]
        async fn show_with_cancel_stops_a_running_delegation_and_still_echoes_history() {
            let (state, sid) = test_state();
            state.session_manager.create_session_with_id(&sid.0, "Test".to_string()).await;
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            let (deleg_id, token, ..) = state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id,
                    SessionId("deleg-sub-1".to_string()),
                    "task".to_string(),
                    None,
                )
                .await;
            state
                .session_manager
                .create_session_with_id("deleg-sub-1", "Delegation".to_string())
                .await;

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: deleg_id.clone(),
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: Some(DelegateAction::Cancel),
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;

            assert!(
                reply.contains(&format!("Cancelled `{deleg_id}`")),
                "unexpected reply: {reply}"
            );
            assert!(token.is_cancelled());
        }

        #[tokio::test]
        async fn show_with_cancel_on_unknown_id_reports_failure_not_a_panic() {
            let (state, sid) = test_state();
            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: "deleg-999".to_string(),
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: Some(DelegateAction::Cancel),
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;
            assert_eq!(reply, "No such delegation: deleg-999.");
        }

        #[tokio::test]
        async fn show_action_displays_the_full_original_prompt_and_the_latest_message() {
            let (state, sid) = test_state();
            state.session_manager.create_session_with_id(&sid.0, "Test".to_string()).await;
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            let long_prompt = format!("{}\nsecond line kept in full", "a".repeat(100));
            let (deleg_id, ..) = state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id,
                    SessionId("deleg-sub-1".to_string()),
                    long_prompt.clone(),
                    None,
                )
                .await;
            let sub_id = SessionId("deleg-sub-1".to_string());
            state.session_manager.create_session_with_id(&sub_id.0, "Delegation".to_string()).await;
            state
                .session_manager
                .add_message(&sub_id, Message::Assistant("older message".to_string().into()))
                .await
                .unwrap();
            state
                .session_manager
                .add_message(&sub_id, Message::Assistant("newest message".to_string().into()))
                .await
                .unwrap();

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: deleg_id,
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: Some(DelegateAction::Show),
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;

            // The full, untruncated original prompt must appear -- unlike
            // the `/delegate` list view, `show` never truncates it.
            assert!(reply.contains(&long_prompt), "must show the full prompt verbatim: {reply}");
            // Only the single latest message, not the older one too.
            assert!(reply.contains("newest message"), "unexpected reply: {reply}");
            assert!(
                !reply.contains("older message"),
                "must show only the single latest message, not the full tail: {reply}"
            );
        }

        #[tokio::test]
        async fn show_action_on_a_sub_session_with_no_messages_yet_reports_that() {
            let (state, sid) = test_state();
            state.session_manager.create_session_with_id(&sid.0, "Test".to_string()).await;
            let allocated_id = state.session_manager.allocate_delegation_id(&sid).await;
            let (deleg_id, ..) = state
                .session_manager
                .register_delegation(
                    &sid,
                    allocated_id,
                    SessionId("deleg-sub-1".to_string()),
                    "task".to_string(),
                    None,
                )
                .await;
            state
                .session_manager
                .create_session_with_id("deleg-sub-1", "Delegation".to_string())
                .await;

            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: deleg_id,
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: Some(DelegateAction::Show),
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;

            assert!(reply.contains("No messages yet."), "unexpected reply: {reply}");
            assert!(reply.contains("task"), "must still show the original prompt: {reply}");
        }

        #[tokio::test]
        async fn show_action_on_unknown_id_reports_failure_not_a_panic() {
            let (state, sid) = test_state();
            let reply = dispatch(
                &state,
                &sid,
                SlashCommand::Delegate(DelegateCommand::Show {
                    id: "deleg-999".to_string(),
                    tail: DEFAULT_DELEGATE_FOCUS_TAIL,
                    action: Some(DelegateAction::Show),
                }),
                &None,
                SlashOutputFormat::Chat,
            )
            .await;
            assert_eq!(reply, "No such delegation: deleg-999.");
        }

        #[test]
        fn render_delegation_line_shows_running_and_finished_forms() {
            let (info, _token, _rx, _queue) = DelegationInfo::new(
                "deleg-1".to_string(),
                SessionId("deleg-sub-1".to_string()),
                "do the thing".to_string(),
                None,
            );
            let line = render_delegation_line(&info);
            assert!(line.starts_with("- `deleg-1` (sub `deleg-sub-1`) running"), "got: {line}");
            assert!(line.contains("do the thing"));
        }

        #[test]
        fn render_delegation_line_truncates_a_long_multi_line_prompt() {
            let long_first_line = "a".repeat(100);
            let prompt = format!("{long_first_line}\nsecond line should never appear");
            let (mut info, ..) = DelegationInfo::new(
                "deleg-1".to_string(),
                SessionId("deleg-sub-1".to_string()),
                prompt,
                None,
            );
            let line = render_delegation_line(&info);
            assert!(
                line.contains(&format!("{}…", "a".repeat(64))),
                "must truncate to the first 64 chars of the first line: {line}"
            );
            assert!(
                !line.contains("second line should never appear"),
                "must never show anything past the first line: {line}"
            );

            // A finished delegation's result_summary is truncated the same
            // way when it's the long/multi-line one being shown.
            info.status = drift_core::BackgroundTaskStatus::Completed;
            info.result_summary =
                Some(format!("{}\nsecond summary line should never appear", "b".repeat(100)));
            let line = render_delegation_line(&info);
            assert!(
                line.contains(&format!("{}…", "b".repeat(64))),
                "must truncate a long finished result_summary too: {line}"
            );
            assert!(!line.contains("second summary line should never appear"));
        }

        #[test]
        fn render_delegation_line_leaves_a_short_single_line_prompt_untouched() {
            let (info, ..) = DelegationInfo::new(
                "deleg-1".to_string(),
                SessionId("deleg-sub-1".to_string()),
                "short prompt".to_string(),
                None,
            );
            let line = render_delegation_line(&info);
            assert!(line.contains("short prompt"), "got: {line}");
            assert!(!line.contains('…'), "must not add an ellipsis when nothing was cut: {line}");
        }
    }
}
