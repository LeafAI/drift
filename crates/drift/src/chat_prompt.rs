//! Terminal-native implementations of drift-tools' `PermissionPrompter` and
//! `UserPrompter` traits, in place of the ACP JSON-RPC round-trip
//! `AcpPermissionPrompter`/`AcpUserPrompter` perform.
//!
//! Neither prompter prints directly: both send a [`PromptRequest`] through a
//! channel and await the reply on a oneshot. `chat.rs`'s single terminal
//! printer task drains that same channel alongside tool-call/usage
//! notifications and (when `--stream` is on) live provider deltas — so a
//! permission or `ask_user` prompt can never print in the middle of, or
//! race with, an unrelated notification line. Blocking stdin reads still
//! happen off the async runtime via `spawn_blocking`, but only ever from
//! that one printer task, never from here.

use drift_core::permissions::Permission;
use drift_tools::{PermissionPrompter, PromptDecision, PromptedCall, UserAnswer, UserPrompter};
use tokio::sync::{mpsc, oneshot};

/// One request to show something in the terminal and block for the user's
/// answer, sent through the shared channel `chat.rs`'s printer task drains.
pub enum PromptRequest {
    /// A tool call needs permission. `header`/`args_line` are pre-formatted
    /// so the printer task doesn't need to know about `Permission`/
    /// `PromptedCall` — it just prints two lines, the options line, then
    /// blocks for one of the four answers.
    Permission { header: String, args_line: String, reply: oneshot::Sender<PromptDecision> },
    /// A mid-turn `ask_user` question with numbered options.
    Question { question: String, options: Vec<String>, reply: oneshot::Sender<Option<UserAnswer>> },
    /// A browser callback, not a keyboard question. Never read stdin.
    ExternalAuth { message: String },
    /// A credential. The printer must not echo it and must not log the reply.
    Secret { purpose: String, reply: oneshot::Sender<Option<String>> },
}

/// Reads one line from stdin on a blocking thread, trimmed. Returns an empty
/// string on EOF (Ctrl-D) so callers can treat it as "no input" uniformly.
pub(crate) fn read_line_blocking() -> String {
    let mut input = String::new();
    let _ = std::io::stdin().read_line(&mut input);
    input.trim().to_string()
}

/// Maps a permission-prompt answer to its decision: `y` allow-once, `a`
/// allow-always (this session), `N` reject-always (this session), anything
/// else (including EOF/empty) reject-once — fail safe, matching the ACP
/// path's fallback to `PromptDecision::RejectOnce(None)` when no answer is
/// obtained. A reject answer (`n`/`N`/unrecognized) may be followed by free
/// text explaining why, e.g. `n use curl instead of wget` or `N never touch
/// that file`; the remainder after the first whitespace-separated token is
/// attached as the reason so the model sees *why* it was denied, not just
/// that it was.
pub(crate) fn map_permission_answer(answer: &str) -> PromptDecision {
    let mut parts = answer.splitn(2, char::is_whitespace);
    let head = parts.next().unwrap_or("");
    let reason = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    match head {
        "y" => PromptDecision::AllowOnce,
        "a" => PromptDecision::AllowAlways,
        "N" => PromptDecision::RejectAlways(reason),
        _ => PromptDecision::RejectOnce(reason),
    }
}

/// Maps a 1-based option-number answer to the selected option's
/// [`UserAnswer`], or `None` if unparseable/out-of-range/empty — matching
/// `UserPrompter`'s contract that `None` means "cancelled or no interactive
/// user available". The number may be followed by free text, e.g. `2 but
/// keep the budget under $500`; mirrors `map_permission_answer`'s "first
/// token is the decision, the rest is a free-text comment" convention.
pub(crate) fn map_question_answer(line: &str, options: &[String]) -> Option<UserAnswer> {
    let mut parts = line.splitn(2, char::is_whitespace);
    let idx: usize = parts.next().unwrap_or("").parse().ok()?;
    let label = options.get(idx.checked_sub(1)?).cloned()?;
    let extra = parts.next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    Some(UserAnswer { label, extra })
}

/// Sends a [`PromptRequest::Permission`] and awaits the printer task's reply.
/// Fails safe (`RejectOnce`) if the channel is closed or the reply is lost —
/// this only happens if the printer task itself has already exited.
pub struct TerminalPermissionPrompter {
    tx: mpsc::UnboundedSender<PromptRequest>,
}

impl TerminalPermissionPrompter {
    pub fn new(tx: mpsc::UnboundedSender<PromptRequest>) -> Self {
        Self { tx }
    }
}

#[async_trait::async_trait]
impl PermissionPrompter for TerminalPermissionPrompter {
    async fn ask(&self, call: &PromptedCall, perm: &Permission) -> PromptDecision {
        let header = format!("🔐 {} requires permission: {}", call.name, perm.to_pattern_string());
        let args_line = format!("  args: {}", call.input);
        let (reply_tx, reply_rx) = oneshot::channel();
        if self.tx.send(PromptRequest::Permission { header, args_line, reply: reply_tx }).is_err() {
            return PromptDecision::RejectOnce(None);
        }
        reply_rx.await.unwrap_or(PromptDecision::RejectOnce(None))
    }
}

/// Sends a [`PromptRequest::Question`] and awaits the printer task's reply.
/// Fails safe (`None`) if the channel is closed or the reply is lost.
pub struct TerminalUserPrompter {
    tx: mpsc::UnboundedSender<PromptRequest>,
}

impl TerminalUserPrompter {
    pub fn new(tx: mpsc::UnboundedSender<PromptRequest>) -> Self {
        Self { tx }
    }
}

#[async_trait::async_trait]
impl UserPrompter for TerminalUserPrompter {
    async fn ask_question(&self, question: &str, options: &[String]) -> Option<UserAnswer> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let request = PromptRequest::Question {
            question: question.to_string(),
            options: options.to_vec(),
            reply: reply_tx,
        };
        if self.tx.send(request).is_err() {
            return None;
        }
        reply_rx.await.ok().flatten()
    }

    async fn wait_for_external_auth(&self, message: &str) {
        if self.tx.send(PromptRequest::ExternalAuth { message: message.to_string() }).is_ok() {
            std::future::pending::<()>().await;
        }
    }

    async fn ask_secret(&self, purpose: &str) -> Option<String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let request = PromptRequest::Secret { purpose: purpose.to_string(), reply: reply_tx };
        if self.tx.send(request).is_err() {
            return None;
        }
        let secret = reply_rx.await.ok().flatten()?;
        let secret = secret.trim().to_string();
        if secret.is_empty() { None } else { Some(secret) }
    }
}

// Interactive secrets must never fall back to an echoing console. For piped
// stdin (including scripted clients), no terminal echo mode needs changing.
#[cfg(unix)]
struct EchoGuard {
    saved: libc::termios,
}

#[cfg(unix)]
impl EchoGuard {
    fn suppress() -> std::io::Result<Self> {
        let mut saved = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr initializes saved on success; fd 0 is stdin.
        if unsafe { libc::tcgetattr(0, saved.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let saved = unsafe { saved.assume_init() };
        let mut quiet = saved;
        quiet.c_lflag &= !libc::ECHO;
        // SAFETY: quiet is an initialized termios for this terminal.
        if unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { saved })
    }
}

#[cfg(unix)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        // SAFETY: saved is the original mode of stdin.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.saved) };
    }
}

#[cfg(windows)]
struct EchoGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
    saved: u32,
}

#[cfg(windows)]
impl EchoGuard {
    fn suppress() -> std::io::Result<Self> {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
        };
        // SAFETY: GetStdHandle returns a borrowed standard input handle;
        // GetConsoleMode checks its validity and initializes saved on success.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut saved = 0;
        if unsafe { GetConsoleMode(handle, &mut saved) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Preserve all other console flags (including line input).
        if unsafe { SetConsoleMode(handle, saved & !ENABLE_ECHO_INPUT) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { handle, saved })
    }
}

#[cfg(windows)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        // SAFETY: the borrowed stdin handle is not closed by this guard.
        unsafe { windows_sys::Win32::System::Console::SetConsoleMode(self.handle, self.saved) };
    }
}

#[cfg(not(any(unix, windows)))]
struct EchoGuard;

#[cfg(not(any(unix, windows)))]
impl EchoGuard {
    fn suppress() -> std::io::Result<Self> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "masked input is unsupported"))
    }
}

pub(crate) fn read_secret_blocking() -> String {
    use std::io::IsTerminal;
    let _guard = if std::io::stdin().is_terminal() {
        match EchoGuard::suppress() {
            Ok(guard) => Some(guard),
            Err(_) => {
                eprintln!("Cannot disable terminal echo; credential input cancelled.");
                return String::new();
            }
        }
    } else {
        None
    };
    read_line_blocking()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_answer_mapping_is_correct() {
        assert_eq!(map_permission_answer("y"), PromptDecision::AllowOnce);
        assert_eq!(map_permission_answer("a"), PromptDecision::AllowAlways);
        assert_eq!(map_permission_answer("N"), PromptDecision::RejectAlways(None));
        assert_eq!(map_permission_answer("n"), PromptDecision::RejectOnce(None));
        assert_eq!(map_permission_answer(""), PromptDecision::RejectOnce(None));
        assert_eq!(map_permission_answer("garbage"), PromptDecision::RejectOnce(None));
    }

    #[test]
    fn reject_once_attaches_free_text_reason() {
        assert_eq!(
            map_permission_answer("n use curl instead"),
            PromptDecision::RejectOnce(Some("use curl instead".to_string()))
        );
    }

    #[test]
    fn reject_always_attaches_free_text_reason() {
        assert_eq!(
            map_permission_answer("N never touch that file"),
            PromptDecision::RejectAlways(Some("never touch that file".to_string()))
        );
    }

    #[test]
    fn allow_answers_ignore_trailing_text() {
        // Only reject answers carry a reason through to the model; extra text
        // after y/a is just ignored rather than silently discarded data loss
        // (there's nowhere for an allow's "reason" to go).
        assert_eq!(map_permission_answer("y sure go ahead"), PromptDecision::AllowOnce);
        assert_eq!(map_permission_answer("a always fine"), PromptDecision::AllowAlways);
    }

    #[test]
    fn reject_reason_whitespace_is_trimmed_and_empty_becomes_none() {
        assert_eq!(map_permission_answer("n   "), PromptDecision::RejectOnce(None));
        assert_eq!(
            map_permission_answer("n   trim me  "),
            PromptDecision::RejectOnce(Some("trim me".to_string()))
        );
    }

    #[tokio::test]
    async fn permission_prompter_sends_request_and_returns_reply() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let prompter = TerminalPermissionPrompter::new(tx);
        let call =
            PromptedCall { id: None, name: "shell_exec".into(), input: serde_json::json!({}) };
        let perm = Permission::ShellExec("curl".into());

        let handle = tokio::spawn(async move { prompter.ask(&call, &perm).await });
        match rx.recv().await.expect("request sent") {
            PromptRequest::Permission { header, reply, .. } => {
                assert!(header.contains("shell_exec"));
                let _ = reply.send(PromptDecision::AllowOnce);
            }
            PromptRequest::Question { .. }
            | PromptRequest::Secret { .. }
            | PromptRequest::ExternalAuth { .. } => {
                panic!("expected a Permission request")
            }
        }
        assert_eq!(handle.await.unwrap(), PromptDecision::AllowOnce);
    }

    #[tokio::test]
    async fn permission_prompter_fails_safe_when_reply_is_dropped() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let prompter = TerminalPermissionPrompter::new(tx);
        let call =
            PromptedCall { id: None, name: "shell_exec".into(), input: serde_json::json!({}) };
        let perm = Permission::ShellExec("curl".into());

        let handle = tokio::spawn(async move { prompter.ask(&call, &perm).await });
        match rx.recv().await.expect("request sent") {
            PromptRequest::Permission { reply, .. } => drop(reply),
            PromptRequest::Question { .. }
            | PromptRequest::Secret { .. }
            | PromptRequest::ExternalAuth { .. } => {
                panic!("expected a Permission request")
            }
        }
        assert_eq!(handle.await.unwrap(), PromptDecision::RejectOnce(None));
    }

    #[tokio::test]
    async fn user_prompter_sends_request_and_returns_reply() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let prompter = TerminalUserPrompter::new(tx);
        let options = vec!["Continue".to_string(), "Clear".to_string()];

        let opts = options.clone();
        let handle = tokio::spawn(async move { prompter.ask_question("what now?", &opts).await });
        match rx.recv().await.expect("request sent") {
            PromptRequest::Question { question, options: got, reply } => {
                assert_eq!(question, "what now?");
                assert_eq!(got, options);
                let _ = reply.send(Some(UserAnswer { label: "Clear".to_string(), extra: None }));
            }
            PromptRequest::Permission { .. }
            | PromptRequest::Secret { .. }
            | PromptRequest::ExternalAuth { .. } => {
                panic!("expected a Question request")
            }
        }
        assert_eq!(
            handle.await.unwrap(),
            Some(UserAnswer { label: "Clear".to_string(), extra: None })
        );
    }

    #[tokio::test]
    async fn external_auth_does_not_ask_for_a_keyboard_reply() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let prompter = TerminalUserPrompter::new(tx);
        let handle = tokio::spawn(async move {
            prompter.wait_for_external_auth("Open browser").await;
        });
        match rx.recv().await.unwrap() {
            PromptRequest::ExternalAuth { message } => assert_eq!(message, "Open browser"),
            _ => panic!("expected non-blocking browser notice"),
        }
        assert!(!handle.is_finished());
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn question_answer_mapping_is_correct() {
        let options = vec!["Continue".to_string(), "Clear".to_string()];
        assert_eq!(
            map_question_answer("1", &options),
            Some(UserAnswer { label: "Continue".to_string(), extra: None })
        );
        assert_eq!(
            map_question_answer("2", &options),
            Some(UserAnswer { label: "Clear".to_string(), extra: None })
        );
        assert_eq!(map_question_answer("0", &options), None, "out of range (too low)");
        assert_eq!(map_question_answer("3", &options), None, "out of range (too high)");
        assert_eq!(map_question_answer("garbage", &options), None);
        assert_eq!(map_question_answer("", &options), None);
    }

    #[test]
    fn question_answer_attaches_free_text_extra() {
        let options = vec!["Continue".to_string(), "Clear".to_string()];
        assert_eq!(
            map_question_answer("2 but keep the budget under $500", &options),
            Some(UserAnswer {
                label: "Clear".to_string(),
                extra: Some("but keep the budget under $500".to_string())
            })
        );
        // Whitespace-only trailing text is treated as no extra.
        assert_eq!(
            map_question_answer("1   ", &options),
            Some(UserAnswer { label: "Continue".to_string(), extra: None })
        );
    }
}
