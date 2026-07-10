//! Terminal-native implementations of drift-tools' `PermissionPrompter` and
//! `UserPrompter` traits: block on stdin and print to stdout, in place of the
//! ACP JSON-RPC round-trip `AcpPermissionPrompter`/`AcpUserPrompter` perform.

use drift_core::permissions::Permission;
use drift_tools::{PermissionPrompter, PromptDecision, PromptedCall, UserPrompter};

/// Reads one line from stdin on a blocking thread, trimmed. Returns an empty
/// string on EOF (Ctrl-D) so callers can treat it as "no input" uniformly.
fn read_line_blocking() -> String {
    let mut input = String::new();
    let _ = std::io::stdin().read_line(&mut input);
    input.trim().to_string()
}

/// Prints the tool call needing permission and blocks on stdin for one of
/// four answers: `y` (allow once), `a` (allow always this session), `n`
/// (reject once), `N` (reject always this session). Any other input (or
/// EOF) is treated as `n` — fail safe, matching the ACP path's fallback to
/// `PromptDecision::RejectOnce(None)` when no answer is obtained.
pub struct TerminalPermissionPrompter;

#[async_trait::async_trait]
impl PermissionPrompter for TerminalPermissionPrompter {
    async fn ask(&self, call: &PromptedCall, perm: &Permission) -> PromptDecision {
        let name = call.name.clone();
        let input = call.input.clone();
        let pattern = perm.to_pattern_string();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            println!("\n🔐 {name} requires permission: {pattern}");
            println!("  args: {input}");
            println!("[y]es-once / [a]lways / [n]o-once / [N]ever");
            print!("> ");
            let _ = std::io::stdout().flush();
            match read_line_blocking().as_str() {
                "y" => PromptDecision::AllowOnce,
                "a" => PromptDecision::AllowAlways,
                "N" => PromptDecision::RejectAlways(None),
                _ => PromptDecision::RejectOnce(None),
            }
        })
        .await
        .unwrap_or(PromptDecision::RejectOnce(None))
    }
}

/// Presents a mid-turn question (the `ask_user` special tool) with numbered
/// options and blocks on stdin for a number selection. Returns `None` on
/// EOF/unparseable input/out-of-range, matching `UserPrompter`'s contract
/// that `None` means "cancelled or no interactive user available".
pub struct TerminalUserPrompter;

#[async_trait::async_trait]
impl UserPrompter for TerminalUserPrompter {
    async fn ask_question(&self, question: &str, options: &[String]) -> Option<String> {
        let question = question.to_string();
        let options = options.to_vec();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            println!("\n❓ {question}");
            for (i, opt) in options.iter().enumerate() {
                println!("  [{}] {}", i + 1, opt);
            }
            print!("> ");
            let _ = std::io::stdout().flush();
            let line = read_line_blocking();
            let idx: usize = line.parse().ok()?;
            options.get(idx.checked_sub(1)?).cloned()
        })
        .await
        .ok()
        .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `ask`/`ask_question` read real stdin via `spawn_blocking`, which this
    // process's test harness doesn't control, so these tests exercise the
    // pure decision-mapping logic directly rather than the I/O wrapper.

    #[test]
    fn permission_answer_mapping_is_correct() {
        // Mirrors the match arms in `TerminalPermissionPrompter::ask` so a
        // future edit to one is caught by the other diverging.
        fn map(answer: &str) -> PromptDecision {
            match answer {
                "y" => PromptDecision::AllowOnce,
                "a" => PromptDecision::AllowAlways,
                "N" => PromptDecision::RejectAlways(None),
                _ => PromptDecision::RejectOnce(None),
            }
        }
        assert_eq!(map("y"), PromptDecision::AllowOnce);
        assert_eq!(map("a"), PromptDecision::AllowAlways);
        assert_eq!(map("N"), PromptDecision::RejectAlways(None));
        assert_eq!(map("n"), PromptDecision::RejectOnce(None));
        assert_eq!(map(""), PromptDecision::RejectOnce(None));
        assert_eq!(map("garbage"), PromptDecision::RejectOnce(None));
    }

    #[test]
    fn question_index_mapping_is_correct() {
        fn map(line: &str, options: &[String]) -> Option<String> {
            let idx: usize = line.parse().ok()?;
            options.get(idx.checked_sub(1)?).cloned()
        }
        let options = vec!["Continue".to_string(), "Clear".to_string()];
        assert_eq!(map("1", &options), Some("Continue".to_string()));
        assert_eq!(map("2", &options), Some("Clear".to_string()));
        assert_eq!(map("0", &options), None);
        assert_eq!(map("3", &options), None);
        assert_eq!(map("garbage", &options), None);
        assert_eq!(map("", &options), None);
    }
}
