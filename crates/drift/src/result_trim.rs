//! Shape-aware trimming of oversized tool results.
//!
//! Spilling a whole result to a file keeps the context small but leaves the
//! model with nothing but a path. For the tools whose output has a known
//! shape, most of the value sits in a predictable place: the first and last
//! lines of a command's output (the error is almost always at the end), the
//! first few matches per file for a search. Trimming keeps those parts inline,
//! says exactly what was cut, and points at the file holding the full output.
//!
//! A trimmed result is still measured against the inline budget afterwards,
//! so a result that stays too big even when trimmed is spilled as before.

/// Lines kept from the head and from the tail of a command's output.
const HEAD_LINES: usize = 60;
const TAIL_LINES: usize = 120;
/// Matches kept per file, and files kept, for a directory search.
const MATCHES_PER_FILE: usize = 10;
const FILES_KEPT: usize = 40;

/// Trims `content` in place according to `tool`'s output shape. Returns a
/// one-line description of what was cut when anything was, so the caller can
/// tell the model; `None` leaves the content untouched.
pub(crate) fn trim(tool: &str, content: &mut serde_json::Value, budget: usize) -> Option<String> {
    match tool {
        "shell_exec" | "script_exec" => trim_command_output(content, budget),
        "file_grep" => trim_grep(content),
        _ => None,
    }
}

/// Keeps the first `HEAD_LINES` and last `TAIL_LINES` lines of `stdout` and
/// `stderr` (stderr gets priority when both are long: it is where the error
/// lives), capped so the two together fit well inside `budget`.
fn trim_command_output(content: &mut serde_json::Value, budget: usize) -> Option<String> {
    let obj = content.as_object_mut()?;
    let mut notes = Vec::new();
    // Each stream may use half the budget, minus room for the fields around it.
    let per_stream = budget / 2 - budget / 16;
    for key in ["stderr", "stdout"] {
        let Some(serde_json::Value::String(text)) = obj.get(key) else { continue };
        if text.len() <= per_stream {
            continue;
        }
        let (kept, cut_lines, cut_bytes) = head_tail(text, HEAD_LINES, TAIL_LINES, per_stream);
        notes.push(format!("{key}: {cut_lines} lines ({cut_bytes} bytes) omitted from the middle"));
        obj.insert(key.into(), serde_json::Value::String(kept));
    }
    (!notes.is_empty()).then(|| notes.join("; "))
}

/// The first `head` and last `tail` lines of `text`, shrinking both until
/// the result fits in `max_bytes`, with a marker in between. Returns the
/// kept text and how many lines / bytes were cut.
fn head_tail(text: &str, head: usize, tail: usize, max_bytes: usize) -> (String, usize, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let (mut head, mut tail) = (head.min(lines.len()), tail.min(lines.len()));
    loop {
        if head + tail >= lines.len() {
            // Lines alone do not explain the size: a few huge lines. Cut by bytes.
            let keep = max_bytes / 2;
            let start = floor_char(text, keep);
            let end = ceil_char(text, text.len().saturating_sub(keep));
            if start >= end {
                return (text.to_string(), 0, 0);
            }
            let kept = format!(
                "{}\n[... {} bytes omitted ...]\n{}",
                &text[..start],
                end - start,
                &text[end..]
            );
            return (kept, 0, end - start);
        }
        let cut = &lines[head..lines.len() - tail];
        let cut_bytes: usize = cut.iter().map(|l| l.len() + 1).sum();
        let kept = format!(
            "{}\n[... {} lines omitted ...]\n{}",
            lines[..head].join("\n"),
            cut.len(),
            lines[lines.len() - tail..].join("\n")
        );
        if kept.len() <= max_bytes || (head <= 5 && tail <= 10) {
            return (kept, cut.len(), cut_bytes);
        }
        head = (head * 2 / 3).max(5);
        tail = (tail * 2 / 3).max(10);
    }
}

fn floor_char(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// Keeps the first `MATCHES_PER_FILE` matches of the first `FILES_KEPT`
/// files, adding `omitted_matches` per file and `omitted_files` at the top so
/// the counts stay truthful.
fn trim_grep(content: &mut serde_json::Value) -> Option<String> {
    let obj = content.as_object_mut()?;
    let files = obj.get_mut("files")?.as_array_mut()?;
    let mut cut_matches = 0usize;
    for file in files.iter_mut() {
        let Some(fobj) = file.as_object_mut() else { continue };
        let Some(matches) = fobj.get_mut("matches").and_then(|m| m.as_array_mut()) else {
            continue;
        };
        if matches.len() > MATCHES_PER_FILE {
            let omitted = matches.len() - MATCHES_PER_FILE;
            matches.truncate(MATCHES_PER_FILE);
            cut_matches += omitted;
            fobj.insert("omitted_matches".into(), serde_json::Value::from(omitted));
        }
    }
    let cut_files = files.len().saturating_sub(FILES_KEPT);
    if cut_files > 0 {
        files.truncate(FILES_KEPT);
        obj.insert("omitted_files".into(), serde_json::Value::from(cut_files));
    }
    if cut_matches == 0 && cut_files == 0 {
        return None;
    }
    Some(format!(
        "file_grep: kept at most {MATCHES_PER_FILE} matches per file and {FILES_KEPT} files \
         ({cut_matches} matches and {cut_files} files omitted); narrow the pattern or path for the rest"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn numbered(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn a_small_command_output_is_left_alone() {
        let mut v = json!({"stdout": "ok\n", "stderr": "", "exit_code": 0});
        assert!(trim("shell_exec", &mut v, 16 * 1024).is_none());
        assert_eq!(v["stdout"], "ok\n");
    }

    #[test]
    fn a_long_build_log_keeps_its_head_and_its_tail() {
        let mut v = json!({"stdout": numbered(5000), "stderr": "", "exit_code": 1});
        let note = trim("shell_exec", &mut v, 16 * 1024).expect("trimmed");
        let out = v["stdout"].as_str().unwrap();
        assert!(out.starts_with("line 1\nline 2\n"), "{out}");
        assert!(out.ends_with("line 4999\nline 5000"), "{out}");
        assert!(out.contains("lines omitted"), "{out}");
        assert!(out.len() <= 16 * 1024 / 2, "fits half the budget: {}", out.len());
        assert!(note.contains("stdout:") && note.contains("omitted"), "{note}");
    }

    #[test]
    fn stderr_is_trimmed_independently_of_stdout() {
        let mut v = json!({"stdout": "fine", "stderr": numbered(4000), "exit_code": 1});
        let note = trim("shell_exec", &mut v, 8 * 1024).unwrap();
        assert_eq!(v["stdout"], "fine");
        assert!(v["stderr"].as_str().unwrap().ends_with("line 4000"));
        assert!(note.starts_with("stderr:"), "{note}");
    }

    #[test]
    fn a_few_enormous_lines_are_cut_by_bytes_not_lines() {
        let huge = "x".repeat(50_000);
        let mut v = json!({"stdout": huge, "stderr": "", "exit_code": 0});
        trim("shell_exec", &mut v, 16 * 1024).unwrap();
        let out = v["stdout"].as_str().unwrap();
        assert!(out.contains("bytes omitted"), "{out}");
        assert!(out.len() < 20_000, "{}", out.len());
    }

    #[test]
    fn multibyte_text_is_cut_on_char_boundaries() {
        let huge = "é".repeat(30_000);
        let mut v = json!({"stdout": huge, "stderr": "", "exit_code": 0});
        trim("shell_exec", &mut v, 8 * 1024).unwrap();
        assert!(v["stdout"].as_str().is_some());
    }

    #[test]
    fn grep_results_are_capped_per_file_and_by_file_count_with_honest_counts() {
        let file = |name: &str, n: usize| json!({"file": name, "count": n, "matches": (0..n).map(|i| json!({"line_number": i, "content": "m"})).collect::<Vec<_>>()});
        let mut v = json!({
            "files": (0..50).map(|i| file(&format!("f{i}"), 25)).collect::<Vec<_>>(),
            "total_files": 50, "total_matches": 1250
        });
        let note = trim("file_grep", &mut v, 16 * 1024).unwrap();
        let files = v["files"].as_array().unwrap();
        assert_eq!(files.len(), FILES_KEPT);
        assert_eq!(files[0]["matches"].as_array().unwrap().len(), MATCHES_PER_FILE);
        assert_eq!(files[0]["omitted_matches"], 15);
        assert_eq!(v["omitted_files"], 10);
        assert_eq!(v["total_matches"], 1250, "totals are not rewritten");
        assert!(note.contains("10 files omitted"), "{note}");
    }

    #[test]
    fn a_small_grep_result_is_left_alone() {
        let mut v = json!({"files": [{"file": "a", "matches": [{"line_number": 1, "content": "x"}]}], "total_matches": 1});
        assert!(trim("file_grep", &mut v, 16 * 1024).is_none());
        assert!(v.get("omitted_files").is_none());
    }

    #[test]
    fn unknown_tools_are_never_touched() {
        let mut v = json!({"content": "x".repeat(100_000)});
        assert!(trim("file_read", &mut v, 1024).is_none());
        assert_eq!(v["content"].as_str().unwrap().len(), 100_000);
    }
}
