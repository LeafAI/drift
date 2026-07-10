//! ANSI color support for chat mode's terminal output. Color is applied only
//! when the target stream is a real terminal and the environment doesn't opt
//! out (`NO_COLOR`, or `TERM=dumb`) — plain text otherwise, so piped output
//! (tests, `| tee`, non-interactive invocations) never gets escape codes.

use std::io::IsTerminal;

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const CYAN: &str = "\x1b[36m";

/// Whether stdout output should be colored: a real terminal, no `NO_COLOR`,
/// and not `TERM=dumb`. Computed once at REPL startup and threaded through
/// every render call for that process's lifetime.
pub(crate) fn stdout_supports_color() -> bool {
    supports_color(std::io::stdout().is_terminal(), no_color_set(), term_is_dumb())
}

/// Same check for stderr, since stdout/stderr can be redirected independently.
pub(crate) fn stderr_supports_color() -> bool {
    supports_color(std::io::stderr().is_terminal(), no_color_set(), term_is_dumb())
}

fn no_color_set() -> bool {
    std::env::var_os("NO_COLOR").is_some()
}

fn term_is_dumb() -> bool {
    std::env::var_os("TERM").is_some_and(|t| t == "dumb")
}

fn supports_color(is_terminal: bool, no_color: bool, term_dumb: bool) -> bool {
    is_terminal && !no_color && !term_dumb
}

fn paint(use_color: bool, code: &str, text: &str) -> String {
    if use_color { format!("{code}{text}{RESET}") } else { text.to_string() }
}

pub(crate) fn bold(use_color: bool, text: &str) -> String {
    paint(use_color, BOLD, text)
}

pub(crate) fn dim(use_color: bool, text: &str) -> String {
    paint(use_color, DIM, text)
}

pub(crate) fn red(use_color: bool, text: &str) -> String {
    paint(use_color, RED, text)
}

pub(crate) fn green(use_color: bool, text: &str) -> String {
    paint(use_color, GREEN, text)
}

pub(crate) fn yellow(use_color: bool, text: &str) -> String {
    paint(use_color, YELLOW, text)
}

pub(crate) fn cyan(use_color: bool, text: &str) -> String {
    paint(use_color, CYAN, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_color_requires_terminal() {
        assert!(!supports_color(false, false, false));
        assert!(supports_color(true, false, false));
    }

    #[test]
    fn no_color_env_disables_even_on_terminal() {
        assert!(!supports_color(true, true, false));
    }

    #[test]
    fn dumb_term_disables_even_on_terminal() {
        assert!(!supports_color(true, false, true));
    }

    #[test]
    fn paint_wraps_with_code_and_reset_when_enabled() {
        assert_eq!(bold(true, "hi"), format!("{BOLD}hi{RESET}"));
        assert_eq!(dim(true, "hi"), format!("{DIM}hi{RESET}"));
        assert_eq!(red(true, "hi"), format!("{RED}hi{RESET}"));
        assert_eq!(green(true, "hi"), format!("{GREEN}hi{RESET}"));
        assert_eq!(yellow(true, "hi"), format!("{YELLOW}hi{RESET}"));
        assert_eq!(cyan(true, "hi"), format!("{CYAN}hi{RESET}"));
    }

    #[test]
    fn paint_returns_plain_text_when_disabled() {
        assert_eq!(bold(false, "hi"), "hi");
        assert_eq!(red(false, "hi"), "hi");
    }
}
