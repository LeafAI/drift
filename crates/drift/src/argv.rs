//! Options of `acp` and `chat` mean the same on either side of the command, as a launcher that
//! puts its own arguments first needs (`drift --stream acp`).

use std::ffi::OsString;

use clap::{ArgAction, Command, CommandFactory, FromArgMatches};

/// Options of the program itself, which stay where they are.
const PROGRAM: [&str; 2] = ["log-level", "log-to"];

pub(crate) fn parse<T: CommandFactory + FromArgMatches>(
    argv: impl IntoIterator<Item = OsString>,
) -> Result<T, clap::Error> {
    let command = T::command();
    let (argv, moved) = move_after_command(&command, argv.into_iter().collect());
    // Said on both sides, the later one holds; lists are joined.
    let command = if moved { command.args_override_self(true) } else { command };
    T::from_arg_matches(&command.try_get_matches_from(argv)?)
}

/// `argv` with the options found before `acp` or `chat` put right after it.
fn move_after_command(command: &Command, argv: Vec<OsString>) -> (Vec<OsString>, bool) {
    let (mut kept, mut moved) = (Vec::new(), Vec::new());
    let mut rest = argv.iter().cloned().enumerate().peekable();
    kept.extend(rest.next().map(|(_, program)| program));
    while let Some((at, token)) = rest.next() {
        let Some(text) = token.to_str() else { break };
        if matches!(text, "acp" | "chat") {
            if moved.is_empty() {
                break;
            }
            kept.push(token);
            kept.extend(moved);
            kept.extend(argv[at + 1..].iter().cloned());
            return (kept, true);
        }
        let Some((id, takes)) = option(command, text) else { break };
        let value = match takes {
            Takes::Nothing => None,
            Takes::Value => rest.next(),
            Takes::MaybeValue => rest.next_if(|(_, next)| !next.to_string_lossy().starts_with('-')),
        };
        let to = if PROGRAM.contains(&id.as_str()) { &mut kept } else { &mut moved };
        to.push(token);
        to.extend(value.map(|(_, value)| value));
    }
    (argv, false)
}

enum Takes {
    Nothing,
    Value,
    MaybeValue,
}

/// The long name of the option that `token` is, and what it takes from the following token.
fn option(command: &Command, token: &str) -> Option<(String, Takes)> {
    let (arg, attached) = if let Some(long) = token.strip_prefix("--") {
        let name = long.split('=').next()?;
        (command.get_arguments().find(|a| a.get_long() == Some(name))?, long.contains('='))
    } else {
        let mut chars = token.strip_prefix('-')?.chars();
        let short = chars.next()?;
        (command.get_arguments().find(|a| a.get_short() == Some(short))?, chars.next().is_some())
    };
    let takes = if attached || !matches!(arg.get_action(), ArgAction::Set | ArgAction::Append) {
        Takes::Nothing
    } else if arg.get_num_args().is_some_and(|n| n.min_values() == 0) {
        Takes::MaybeValue
    } else {
        Takes::Value
    };
    Some((arg.get_long()?.to_string(), takes))
}
