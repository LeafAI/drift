//! Running `shell_exec`, `script_exec` and `code_exec` in the background.
//!
//! A call with `background: true` does not block the turn: it returns a task id at once and the
//! work goes on while the conversation continues. When it ends, its result (exit status, how long
//! it took, the tail of its output) is added to the conversation and a follow-up turn runs, exactly
//! as `web_crawl`'s completion is, and `/task` lists and cancels it like any other task.
//!
//! This module holds the parts that do not need a running session: which calls are background
//! requests, the limit on how many may run, and how a finished run is reported.

pub use drift_tools::background::{wants_background, without_background_flag};
use serde_json::Value;

/// How many background tasks one session may have running at once, unless configured.
pub const DEFAULT_MAX_BACKGROUND_TASKS: usize = 8;

/// How much of a run's output is put into the conversation. The rest goes to a file.
pub const OUTPUT_TAIL_BYTES: usize = 8 * 1024;

/// Why a new background task cannot start, or `None` if it can.
///
/// `running` is how many the session already has running, `limit` the configured maximum
/// (`0` turns background runs off).
pub fn refusal(running: usize, limit: usize) -> Option<String> {
    if limit == 0 {
        return Some(
            "background runs are turned off (max_background_tasks is 0); run it without \
             `background` instead"
                .to_string(),
        );
    }
    (running >= limit).then(|| {
        format!(
            "this session already has {running} background tasks running (the limit is {limit}); \
             wait for one to finish or cancel one with /task cancel <id>, then try again"
        )
    })
}

/// The part of `output` that goes into the conversation: all of it when it fits `max_bytes`, else
/// the last `max_bytes` (the end of a build log is the part that says how it went), cut at a
/// character boundary. The flag says whether anything was dropped.
pub fn tail(output: &str, max_bytes: usize) -> (&str, bool) {
    if output.len() <= max_bytes {
        return (output, false);
    }
    let mut start = output.len() - max_bytes;
    while !output.is_char_boundary(start) {
        start += 1;
    }
    (&output[start..], true)
}

/// How a background run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// It ran to the end. `detail` is the tool's own result (for `shell_exec`, its `exit_code`).
    Finished { detail: Value },
    /// It failed or hit its time limit.
    Failed { error: String },
    /// `/task cancel`, or the session ended.
    Cancelled,
}

/// The one-line report added to the conversation when a background run ends.
///
/// `output_path` is where the full output was kept when `tail` dropped part of it.
pub fn report(
    task_id: &str,
    tool: &str,
    outcome: &Outcome,
    seconds: f64,
    output: &str,
    output_path: Option<&str>,
) -> String {
    let (shown, cut) = tail(output, OUTPUT_TAIL_BYTES);
    let head = match outcome {
        Outcome::Finished { detail } => match detail.get("exit_code").and_then(Value::as_i64) {
            Some(0) => format!("{tool} [{task_id}] finished (exit code 0) after {seconds:.1}s"),
            Some(code) => format!("{tool} [{task_id}] exited with code {code} after {seconds:.1}s"),
            None => format!("{tool} [{task_id}] finished after {seconds:.1}s"),
        },
        Outcome::Failed { error } => {
            format!("{tool} [{task_id}] failed after {seconds:.1}s: {error}")
        }
        Outcome::Cancelled => format!("{tool} [{task_id}] cancelled after {seconds:.1}s."),
    };
    if shown.trim().is_empty() {
        return head;
    }
    let mut text = format!("{head}\n");
    if cut {
        match output_path {
            Some(path) => text.push_str(&format!(
                "[output cut to its last {OUTPUT_TAIL_BYTES} bytes; the full output is in {path}]\n"
            )),
            None => text.push_str(&format!("[output cut to its last {OUTPUT_TAIL_BYTES} bytes]\n")),
        }
    }
    text.push_str(shown);
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_new_task_is_refused_at_the_limit_and_the_message_says_what_to_do() {
        assert!(refusal(0, 8).is_none());
        assert!(refusal(7, 8).is_none(), "one below the limit still starts");
        let msg = refusal(8, 8).expect("the ninth is refused");
        assert!(msg.contains("8"), "{msg}");
        assert!(msg.contains("/task cancel"), "{msg}");
        assert!(refusal(9, 8).is_some());
    }

    #[test]
    fn a_limit_of_zero_turns_background_runs_off_and_says_so() {
        let msg = refusal(0, 0).expect("zero means off");
        assert!(msg.contains("max_background_tasks"), "{msg}");
        assert!(msg.contains("without"), "it names the alternative: {msg}");
    }

    #[test]
    fn the_default_limit_is_eight() {
        assert_eq!(DEFAULT_MAX_BACKGROUND_TASKS, 8);
    }

    #[test]
    fn output_that_fits_is_kept_whole_and_longer_output_keeps_its_end() {
        assert_eq!(tail("short", 100), ("short", false));
        assert_eq!(tail("abcdefghij", 4), ("ghij", true));
        assert_eq!(tail("abcdefghij", 10), ("abcdefghij", false), "exactly the budget is not cut");
        assert_eq!(tail("", 4), ("", false));
    }

    #[test]
    fn a_cut_never_splits_a_character() {
        let s = "ααααα"; // five two-byte characters
        let (t, cut) = tail(s, 5);
        assert!(cut);
        assert!(t.chars().all(|c| c == 'α'), "{t:?}");
        assert!(t.len() <= 5);
    }

    #[test]
    fn a_report_says_how_it_ended_in_one_line_when_there_is_no_output() {
        let ok = report(
            "task-1",
            "shell_exec",
            &Outcome::Finished { detail: json!({"exit_code": 0}) },
            2.34,
            "",
            None,
        );
        assert_eq!(ok, "shell_exec [task-1] finished (exit code 0) after 2.3s");
        let bad = report(
            "task-2",
            "shell_exec",
            &Outcome::Finished { detail: json!({"exit_code": 2}) },
            1.0,
            "   \n",
            None,
        );
        assert_eq!(
            bad, "shell_exec [task-2] exited with code 2 after 1.0s",
            "whitespace-only output adds nothing"
        );
        let failed =
            report("task-3", "code_exec", &Outcome::Failed { error: "boom".into() }, 0.5, "", None);
        assert_eq!(failed, "code_exec [task-3] failed after 0.5s: boom");
        assert_eq!(
            report("task-4", "script_exec", &Outcome::Cancelled, 9.0, "", None),
            "script_exec [task-4] cancelled after 9.0s."
        );
    }

    #[test]
    fn a_report_with_output_puts_the_output_after_the_headline() {
        let r = report(
            "task-1",
            "shell_exec",
            &Outcome::Finished { detail: json!({"exit_code": 1}) },
            3.0,
            "error: nope\n",
            None,
        );
        assert!(r.starts_with("shell_exec [task-1] exited with code 1 after 3.0s\n"), "{r}");
        assert!(r.ends_with("error: nope\n"), "{r}");
        assert!(!r.contains("cut"), "nothing was cut: {r}");
    }

    #[test]
    fn a_report_of_long_output_keeps_the_end_and_says_where_the_rest_is() {
        let long = format!("{}END", "x".repeat(OUTPUT_TAIL_BYTES * 2));
        let r = report(
            "task-1",
            "shell_exec",
            &Outcome::Finished { detail: json!({"exit_code": 0}) },
            1.0,
            &long,
            Some("/tmp/out/task-1.txt"),
        );
        assert!(r.ends_with("END"), "the end of the output is what is kept");
        assert!(r.contains("/tmp/out/task-1.txt"), "{}", &r[..200.min(r.len())]);
        assert!(r.len() < OUTPUT_TAIL_BYTES + 400, "a report stays small: {} bytes", r.len());
    }

    #[test]
    fn a_report_of_cut_output_without_a_saved_file_still_says_it_was_cut() {
        let long = "y".repeat(OUTPUT_TAIL_BYTES + 10);
        let r =
            report("t", "code_exec", &Outcome::Finished { detail: json!({}) }, 1.0, &long, None);
        assert!(r.contains("output cut"), "{}", &r[..120]);
    }
}
