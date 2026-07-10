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
use drift_tools::{PermissionPrompter, PromptDecision, PromptedCall, UserPrompter};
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
    Question { question: String, options: Vec<String>, reply: oneshot::Sender<Option<String>> },
}

/// Reads one line from stdin on a blocking thread, trimmed. Returns an empty
/// string on EOF (Ctrl-D) so callers can treat it as "no input" uniformly.
pub(crate) fn read_line_blocking() -> String {
    let mut input = String::new();
    let _ = std::io::stdin().read_line(&mut input);
    input.trim().to_string()
}

/// Maps a permission-prompt answer to its decision: `y` allow-once, `a`
/// allow-always (this session), `N` reject-always (this session). Any other
/// input (including EOF/empty) is treated as `n` — fail safe, matching the
/// ACP path's fallback to `PromptDecision::RejectOnce(None)` when no answer
/// is obtained.
pub(crate) fn map_permission_answer(answer: &str) -> PromptDecision {
    match answer {
        "y" => PromptDecision::AllowOnce,
        "a" => PromptDecision::AllowAlways,
        "N" => PromptDecision::RejectAlways(None),
        _ => PromptDecision::RejectOnce(None),
    }
}

/// Maps a 1-based option-number answer to the selected option's label, or
/// `None` if unparseable/out-of-range/empty — matching `UserPrompter`'s
/// contract that `None` means "cancelled or no interactive user available".
pub(crate) fn map_question_answer(line: &str, options: &[String]) -> Option<String> {
    let idx: usize = line.parse().ok()?;
    options.get(idx.checked_sub(1)?).cloned()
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
    async fn ask_question(&self, question: &str, options: &[String]) -> Option<String> {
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
    fn question_index_mapping_is_correct() {
        let options = vec!["Continue".to_string(), "Clear".to_string()];
        assert_eq!(map_question_answer("1", &options), Some("Continue".to_string()));
        assert_eq!(map_question_answer("2", &options), Some("Clear".to_string()));
        assert_eq!(map_question_answer("0", &options), None);
        assert_eq!(map_question_answer("3", &options), None);
        assert_eq!(map_question_answer("garbage", &options), None);
        assert_eq!(map_question_answer("", &options), None);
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
            PromptRequest::Question { .. } => panic!("expected a Permission request"),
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
            PromptRequest::Question { .. } => panic!("expected a Permission request"),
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
                let _ = reply.send(Some("Clear".to_string()));
            }
            PromptRequest::Permission { .. } => panic!("expected a Question request"),
        }
        assert_eq!(handle.await.unwrap(), Some("Clear".to_string()));
    }
}
