//! Notices when a turn is going round in circles and tells the model so.
//!
//! Two patterns are watched, per turn:
//!
//! - the same call (tool name + identical arguments) issued again and again,
//!   whether it keeps failing or keeps "succeeding" without changing anything;
//! - edits to one file that keep failing (`file_edit` whose `old_string` is
//!   never found, repeated `file_write` errors), which usually means the model
//!   is working from a stale picture of the file.
//!
//! When a threshold is crossed the detector returns a short notice. The caller
//! appends it to the last tool result of the batch, so it reaches the model
//! with the evidence it describes and never breaks the assistant/tool message
//! pairing strict providers require. Each pattern notifies at most once per
//! streak, so the model is nudged, not nagged.

use std::collections::HashMap;

/// Identical calls in a row before the model is told.
const REPEAT_THRESHOLD: u32 = 3;
/// Failed edits to one file before the model is told.
const EDIT_FAILURE_THRESHOLD: u32 = 3;

/// One executed tool call, as the detector sees it.
pub struct Observed<'a> {
    pub name: &'a str,
    pub arguments: &'a serde_json::Value,
    pub is_error: bool,
}

#[derive(Default)]
pub struct StallDetector {
    last_signature: Option<String>,
    repeats: u32,
    repeat_notified: bool,
    edit_failures: HashMap<String, u32>,
    edit_notified: HashMap<String, bool>,
}

impl StallDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one batch of executed calls (in call order) and returns a notice
    /// when a pattern crossed its threshold in this batch.
    pub fn observe(&mut self, batch: &[Observed<'_>]) -> Option<String> {
        let mut notices = Vec::new();
        for call in batch {
            if let Some(n) = self.observe_repeat(call) {
                notices.push(n);
            }
            if let Some(n) = self.observe_edit_failure(call) {
                notices.push(n);
            }
        }
        (!notices.is_empty()).then(|| notices.join("\n"))
    }

    fn observe_repeat(&mut self, call: &Observed<'_>) -> Option<String> {
        let signature = format!("{}\u{0}{}", call.name, call.arguments);
        if self.last_signature.as_deref() == Some(signature.as_str()) {
            self.repeats += 1;
        } else {
            self.last_signature = Some(signature);
            self.repeats = 1;
            self.repeat_notified = false;
        }
        if self.repeats >= REPEAT_THRESHOLD && !self.repeat_notified {
            self.repeat_notified = true;
            let outcome = if call.is_error { "failed" } else { "returned the same result" };
            return Some(format!(
                "[drift] `{}` has now been called {} times in a row with identical arguments and {outcome} each time. \
                 Repeating it will not change the outcome. Re-read the relevant file or output, state what you \
                 expected versus what you got, and try a different approach; if you are blocked, say so.",
                call.name, self.repeats
            ));
        }
        None
    }

    fn observe_edit_failure(&mut self, call: &Observed<'_>) -> Option<String> {
        if !matches!(call.name, "file_edit" | "file_write" | "file_append") {
            return None;
        }
        let path = call.arguments.get("path").and_then(|p| p.as_str())?;
        if !call.is_error {
            self.edit_failures.remove(path);
            self.edit_notified.remove(path);
            return None;
        }
        let count = self.edit_failures.entry(path.to_string()).or_insert(0);
        *count += 1;
        let notified = self.edit_notified.entry(path.to_string()).or_insert(false);
        if *count >= EDIT_FAILURE_THRESHOLD && !*notified {
            *notified = true;
            return Some(format!(
                "[drift] {count} consecutive edits to `{path}` have failed. Your copy of the file is probably \
                 stale: read the exact region again with `file_read` and quote `old_string` verbatim from that \
                 output (or rewrite the whole file with `file_write` if it is small).",
            ));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call<'a>(name: &'a str, args: &'a serde_json::Value, is_error: bool) -> Observed<'a> {
        Observed { name, arguments: args, is_error }
    }

    #[test]
    fn three_identical_calls_in_a_row_produce_one_notice_then_silence() {
        let mut d = StallDetector::new();
        let args = json!({"command": "cargo test"});
        assert!(d.observe(&[call("shell_exec", &args, true)]).is_none());
        assert!(d.observe(&[call("shell_exec", &args, true)]).is_none());
        let notice = d.observe(&[call("shell_exec", &args, true)]).expect("third repeat notifies");
        assert!(notice.contains("3 times in a row") && notice.contains("failed"), "{notice}");
        assert!(d.observe(&[call("shell_exec", &args, true)]).is_none(), "no nagging");
    }

    #[test]
    fn a_different_call_resets_the_streak() {
        let mut d = StallDetector::new();
        let a = json!({"x": 1});
        let b = json!({"x": 2});
        d.observe(&[call("t", &a, false)]);
        d.observe(&[call("t", &a, false)]);
        d.observe(&[call("t", &b, false)]);
        assert!(d.observe(&[call("t", &a, false)]).is_none());
        assert!(d.observe(&[call("t", &a, false)]).is_none());
        assert!(d.observe(&[call("t", &a, false)]).is_some());
    }

    #[test]
    fn successful_repeats_are_reported_as_same_result_not_failure() {
        let mut d = StallDetector::new();
        let args = json!({"path": "a.rs", "start_line": 1, "end_line": 50});
        for _ in 0..2 {
            d.observe(&[call("file_read", &args, false)]);
        }
        let notice = d.observe(&[call("file_read", &args, false)]).unwrap();
        assert!(notice.contains("returned the same result"), "{notice}");
    }

    #[test]
    fn failed_edits_to_one_file_notify_even_with_different_old_strings() {
        let mut d = StallDetector::new();
        let e1 = json!({"path": "src/x.rs", "old_string": "a", "new_string": "b"});
        let e2 = json!({"path": "src/x.rs", "old_string": "c", "new_string": "d"});
        let e3 = json!({"path": "src/x.rs", "old_string": "e", "new_string": "f"});
        assert!(d.observe(&[call("file_edit", &e1, true)]).is_none());
        assert!(d.observe(&[call("file_edit", &e2, true)]).is_none());
        let notice = d.observe(&[call("file_edit", &e3, true)]).unwrap();
        assert!(notice.contains("src/x.rs") && notice.contains("stale"), "{notice}");
    }

    #[test]
    fn a_successful_edit_clears_that_files_failure_count() {
        let mut d = StallDetector::new();
        let bad = json!({"path": "f", "old_string": "zz", "new_string": ""});
        let good = json!({"path": "f", "old_string": "a", "new_string": "b"});
        d.observe(&[call("file_edit", &bad, true)]);
        d.observe(&[call("file_edit", &bad, true)]);
        d.observe(&[call("file_edit", &good, false)]);
        assert!(d.observe(&[call("file_edit", &bad, true)]).is_none());
    }

    #[test]
    fn failures_on_different_files_do_not_add_up() {
        let mut d = StallDetector::new();
        let a = json!({"path": "a", "old_string": "x", "new_string": ""});
        let b = json!({"path": "b", "old_string": "x", "new_string": ""});
        let c = json!({"path": "c", "old_string": "x", "new_string": ""});
        assert!(d.observe(&[call("file_edit", &a, true), call("file_edit", &b, true)]).is_none());
        assert!(d.observe(&[call("file_edit", &c, true)]).is_none());
    }

    #[test]
    fn both_patterns_in_one_batch_are_joined() {
        let mut d = StallDetector::new();
        let e = json!({"path": "p", "old_string": "q", "new_string": ""});
        d.observe(&[call("file_edit", &e, true)]);
        d.observe(&[call("file_edit", &e, true)]);
        let notice = d.observe(&[call("file_edit", &e, true)]).unwrap();
        assert_eq!(notice.matches("[drift]").count(), 2, "{notice}");
    }
}
