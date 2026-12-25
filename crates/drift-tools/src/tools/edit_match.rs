//! Locating `old_string` in a file for `file_edit`, with two fallbacks for
//! the mismatches a model most often makes when it quotes code back: trailing
//! whitespace on a line, and the block's indentation level.
//!
//! Exact matching is tried first and is the only mode that can match inside a
//! line. The fallbacks are line-based: `old_string` must then cover whole
//! lines of the file. A fallback never changes which text is replaced beyond
//! those whitespace differences, and the result says which mode matched so
//! the model learns its quote was not verbatim.

/// How `old_string` was located.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchMode {
    /// Byte-for-byte.
    Exact,
    /// Lines equal once trailing whitespace is removed from both sides.
    TrailingWhitespace,
    /// Lines equal once trailing whitespace is removed and the common leading
    /// indentation of each block is removed; the file's indentation wins.
    Indentation,
}

impl MatchMode {
    pub fn as_str(self) -> &'static str {
        match self {
            MatchMode::Exact => "exact",
            MatchMode::TrailingWhitespace => "trailing-whitespace",
            MatchMode::Indentation => "indentation",
        }
    }
}

/// One located occurrence: the byte span in the file and the replacement
/// text adjusted to the file's own indentation when the match was relaxed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
}

/// The line terminator of `content`: CRLF only when every line uses it. A file
/// with mixed endings has no single style to follow and is treated as LF.
pub fn line_ending(content: &str) -> &'static str {
    let crlf = content.matches("\r\n").count();
    if crlf > 0 && crlf == content.matches('\n').count() { "\r\n" } else { "\n" }
}

/// `text` with every line terminator replaced by `eol`.
pub fn with_line_ending(text: &str, eol: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', eol)
}

/// Every occurrence of `old` in `content`, found by the first mode that
/// yields at least one. `new` is the replacement the caller wants; the
/// returned `replacement` is `new` re-indented to match the file when the
/// `Indentation` mode was needed, otherwise `new` verbatim.
pub fn locate(content: &str, old: &str, new: &str) -> (MatchMode, Vec<Located>) {
    let exact: Vec<Located> = content
        .match_indices(old)
        .map(|(i, m)| Located { start: i, end: i + m.len(), replacement: new.to_string() })
        .collect();
    if !exact.is_empty() {
        return (MatchMode::Exact, exact);
    }
    let relaxed = locate_by_lines(content, old, new, false);
    if !relaxed.is_empty() {
        return (MatchMode::TrailingWhitespace, relaxed);
    }
    (MatchMode::Indentation, locate_by_lines(content, old, new, true))
}

/// Line-based search. With `reindent` false, lines compare equal after
/// trailing whitespace is removed. With it true, each block's common leading
/// indentation is also removed before comparing, and the replacement is
/// shifted from `old`'s indentation to the file's.
fn locate_by_lines(content: &str, old: &str, new: &str, reindent: bool) -> Vec<Located> {
    let old_lines: Vec<&str> = old.lines().collect();
    if old_lines.is_empty() || old_lines.iter().all(|l| l.trim().is_empty()) {
        return Vec::new();
    }
    let file_lines = split_keeping_offsets(content);
    if old_lines.len() > file_lines.len() {
        return Vec::new();
    }
    let old_indent = if reindent { common_indent(&old_lines) } else { "" };
    let old_norm: Vec<&str> = old_lines.iter().map(|l| normalize(l, old_indent)).collect();

    let mut found = Vec::new();
    let mut i = 0;
    while i + old_lines.len() <= file_lines.len() {
        let window = &file_lines[i..i + old_lines.len()];
        let window_text: Vec<&str> = window.iter().map(|(_, l)| *l).collect();
        let file_indent = if reindent { common_indent(&window_text) } else { "" };
        let matches =
            window_text.iter().zip(&old_norm).all(|(f, o)| normalize(f, file_indent) == *o);
        if matches {
            let start = window[0].0;
            let (last_off, last_line) = window[window.len() - 1];
            let end = last_off + last_line.len();
            let replacement = if reindent && file_indent != old_indent {
                reindent_block(new, old_indent, file_indent)
            } else {
                new.to_string()
            };
            found.push(Located { start, end, replacement });
            i += old_lines.len();
        } else {
            i += 1;
        }
    }
    found
}

/// Lines of `content` paired with their byte offsets, without terminators.
fn split_keeping_offsets(content: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let body = body.strip_suffix('\r').unwrap_or(body);
        out.push((offset, body));
        offset += line.len();
    }
    out
}

/// Strips `indent` from the front (when present) and trailing whitespace.
fn normalize<'a>(line: &'a str, indent: &str) -> &'a str {
    let line = line.strip_prefix(indent).unwrap_or(line);
    line.trim_end()
}

/// The longest leading whitespace shared by every non-blank line.
fn common_indent<'a>(lines: &[&'a str]) -> &'a str {
    let mut common: Option<&str> = None;
    for line in lines.iter().filter(|l| !l.trim().is_empty()) {
        let indent = &line[..line.len() - line.trim_start().len()];
        common = Some(match common {
            None => indent,
            Some(c) => {
                let n = c.bytes().zip(indent.bytes()).take_while(|(a, b)| a == b).count();
                &c[..n]
            }
        });
    }
    common.unwrap_or("")
}

/// Replaces the leading `from` on every non-blank line of `block` with `to`.
/// A line that does not start with `from` is left alone, so a replacement
/// that is less indented than the quote is not broken.
fn reindent_block(block: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(block.len());
    for piece in block.split_inclusive('\n') {
        let (line, terminator) = match piece.strip_suffix('\n') {
            Some(l) => (l, "\n"),
            None => (piece, ""),
        };
        if line.trim().is_empty() {
            out.push_str(line);
        } else if let Some(rest) = line.strip_prefix(from) {
            out.push_str(to);
            out.push_str(rest);
        } else {
            out.push_str(line);
        }
        out.push_str(terminator);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(content: &str, old: &str, new: &str) -> (MatchMode, String) {
        let (mode, found) = locate(content, old, new);
        assert_eq!(found.len(), 1, "{found:?}");
        let l = &found[0];
        (mode, format!("{}{}{}", &content[..l.start], l.replacement, &content[l.end..]))
    }

    #[test]
    fn exact_wins_and_can_match_inside_a_line() {
        let (mode, out) = apply("let x = 1;\n", "x = 1", "x = 2");
        assert_eq!(mode, MatchMode::Exact);
        assert_eq!(out, "let x = 2;\n");
    }

    #[test]
    fn trailing_whitespace_in_the_file_is_forgiven() {
        let content = "fn a() {   \n    1\n}\n";
        let (mode, out) = apply(content, "fn a() {\n    1\n}", "fn a() {\n    2\n}");
        assert_eq!(mode, MatchMode::TrailingWhitespace);
        assert_eq!(out, "fn a() {\n    2\n}\n");
    }

    #[test]
    fn trailing_whitespace_in_the_quote_is_forgiven() {
        let content = "a\nb\nc\n";
        let (mode, out) = apply(content, "b  ", "B");
        assert_eq!(mode, MatchMode::TrailingWhitespace);
        assert_eq!(out, "a\nB\nc\n");
    }

    #[test]
    fn a_block_quoted_at_the_wrong_indentation_is_found_and_the_file_indentation_kept() {
        let content = "impl X {\n        fn f() {\n            1\n        }\n}\n";
        let old = "fn f() {\n    1\n}";
        let new = "fn f() {\n    2\n}";
        let (mode, out) = apply(content, old, new);
        assert_eq!(mode, MatchMode::Indentation);
        assert_eq!(out, "impl X {\n        fn f() {\n            2\n        }\n}\n");
    }

    #[test]
    fn over_indented_quote_is_shifted_back_to_the_file() {
        let content = "fn f() {\n    1\n}\n";
        let (mode, out) =
            apply(content, "    fn f() {\n        1\n    }", "    fn g() {\n        1\n    }");
        assert_eq!(mode, MatchMode::Indentation);
        assert_eq!(out, "fn g() {\n    1\n}\n");
    }

    #[test]
    fn relative_indentation_must_still_agree() {
        let content = "    a\n        b\n";
        let (_, found) = locate(content, "a\n    b", "x");
        assert_eq!(found.len(), 1);
        let (_, none) = locate(content, "a\nb", "x");
        assert!(none.is_empty(), "different relative indentation is not the same code");
    }

    #[test]
    fn relaxed_modes_need_whole_lines() {
        let (_, found) = locate("let x = 1;  \n", "x = 1", "x = 2");
        assert_eq!(found.len(), 1, "exact still matches a substring");
        // Not an exact substring (the quote adds a trailing space in the
        // middle of the line), and not a whole line either: no match.
        let (_, none) = locate("let x = 1;  \n", "x = 1 ;", "y");
        assert!(none.is_empty(), "a partial line does not match relaxed");
    }

    #[test]
    fn multiple_relaxed_occurrences_are_all_reported_in_order() {
        let content = "  a \n  b\n  a \n";
        let (mode, found) = locate(content, "    a", "    z");
        assert_eq!(mode, MatchMode::Indentation);
        assert_eq!(found.iter().map(|l| l.start).collect::<Vec<_>>(), vec![0, 9]);
        assert!(found.iter().all(|l| l.replacement == "  z"), "{found:?}");
    }

    #[test]
    fn crlf_files_match_relaxed() {
        let content = "a\r\nb\r\n";
        let (mode, found) = locate(content, "a\nb", "c\nd");
        assert_eq!(mode, MatchMode::TrailingWhitespace);
        assert_eq!(found[0].end, "a\r\nb".len());
    }

    #[test]
    fn line_ending_is_crlf_only_when_uniform() {
        assert_eq!(line_ending("a\r\nb\r\n"), "\r\n");
        assert_eq!(line_ending("a\r\nb\n"), "\n");
        assert_eq!(line_ending("a"), "\n");
        assert_eq!(with_line_ending("a\r\nb\nc", "\r\n"), "a\r\nb\r\nc");
    }

    #[test]
    fn blank_or_empty_quote_never_matches_relaxed() {
        assert!(locate("a\n\nb\n", "   ", "x").1.is_empty());
    }
}
