//! What a file-modifying tool actually changed, reported beside its result.
//!
//! A tool that writes a file knows the exact bytes it replaced and the exact
//! bytes it wrote, because it read and wrote them itself. Capturing the change
//! there (rather than snapshotting around the call) cannot race with another
//! writer, costs no extra I/O, and never has to re-derive an edit's logic.
//!
//! The change travels *next to* the tool's result and is never part of it: the
//! JSON the model reads is byte-identical with or without this.

use std::path::{Path, PathBuf};

/// The largest file, on either side of a change, whose text is reported. Beyond
/// this a diff is more weight than insight, and a client that renders it would
/// stall on a pathological file.
pub const MAX_DIFF_SIDE_BYTES: usize = 256 * 1024;

/// One file's before and after, as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Absolute path the tool wrote.
    pub path: PathBuf,
    /// Content before the call; `None` when the call created the file.
    pub old: Option<String>,
    /// Content after the call.
    pub new: String,
}

/// A change that is to be shown, or the reason it cannot be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeReport {
    /// Both sides are small text: send them.
    Text { path: PathBuf, old: Option<String>, new: String },
    /// A side was too large to send. Sizes are in bytes so a client can say
    /// "file too large to diff (1.2 MB -> 1.3 MB)" instead of showing nothing.
    TooLarge { path: PathBuf, old_bytes: Option<usize>, new_bytes: usize },
}

impl ChangeReport {
    pub fn path(&self) -> &Path {
        match self {
            Self::Text { path, .. } | Self::TooLarge { path, .. } => path,
        }
    }
}

impl FileChange {
    /// Decides whether this change is sent as text. Tools only ever hand over
    /// valid UTF-8 (`String`), so "binary" is decided where the bytes are read
    /// -- see [`read_text_for_change`]; a NUL byte still marks text that is
    /// not worth diffing.
    pub fn into_report(self) -> ChangeReport {
        let old_len = self.old.as_ref().map(String::len);
        let too_big = self.new.len() > MAX_DIFF_SIDE_BYTES
            || old_len.is_some_and(|n| n > MAX_DIFF_SIDE_BYTES)
            || self.new.contains('\0')
            || self.old.as_deref().is_some_and(|o| o.contains('\0'));
        if too_big {
            ChangeReport::TooLarge {
                path: self.path,
                old_bytes: old_len,
                new_bytes: self.new.len(),
            }
        } else {
            ChangeReport::Text { path: self.path, old: self.old, new: self.new }
        }
    }
}

/// What was at a path before a tool changed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreImage {
    /// Nothing there: the call creates the file.
    Missing,
    /// Small UTF-8 text, read in full.
    Text(String),
    /// Bigger than [`MAX_DIFF_SIDE_BYTES`]. Deliberately not read: a diff of it
    /// is never sent, and slurping a multi-gigabyte file into memory just to
    /// throw it away would make an edit far more expensive than the edit.
    Oversized(u64),
    /// A directory, unreadable, or not UTF-8: nothing trustworthy to report.
    Unreadable,
}

/// Looks at `path` as it is before a tool changes it.
pub fn pre_image(path: &Path) -> PreImage {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PreImage::Missing,
        Err(_) => return PreImage::Unreadable,
    };
    if !meta.is_file() {
        return PreImage::Unreadable;
    }
    if meta.len() > MAX_DIFF_SIDE_BYTES as u64 {
        return PreImage::Oversized(meta.len());
    }
    match std::fs::read(path).map(String::from_utf8) {
        Ok(Ok(text)) => PreImage::Text(text),
        _ => PreImage::Unreadable,
    }
}

impl PreImage {
    /// The report for a call that replaced the file's whole content with
    /// `new`. `None` when there is no trustworthy "before" to compare against.
    pub fn report_replacement(self, path: &Path, new: &str) -> Option<ChangeReport> {
        match self {
            Self::Missing => Some(
                FileChange { path: path.to_path_buf(), old: None, new: new.into() }.into_report(),
            ),
            Self::Text(old) => Some(
                FileChange { path: path.to_path_buf(), old: Some(old), new: new.into() }
                    .into_report(),
            ),
            Self::Oversized(old_len) => Some(ChangeReport::TooLarge {
                path: path.to_path_buf(),
                old_bytes: Some(old_len as usize),
                new_bytes: new.len(),
            }),
            Self::Unreadable => None,
        }
    }

    /// The report for a call that appended `tail` to the file.
    pub fn report_append(self, path: &Path, tail: &str) -> Option<ChangeReport> {
        match self {
            Self::Missing => Some(
                FileChange { path: path.to_path_buf(), old: None, new: tail.into() }.into_report(),
            ),
            Self::Text(old) => {
                let new = format!("{old}{tail}");
                Some(FileChange { path: path.to_path_buf(), old: Some(old), new }.into_report())
            }
            Self::Oversized(old_len) => Some(ChangeReport::TooLarge {
                path: path.to_path_buf(),
                old_bytes: Some(old_len as usize),
                new_bytes: old_len as usize + tail.len(),
            }),
            Self::Unreadable => None,
        }
    }
}

/// Most unclaimed reports kept per session. A report is claimed when its call
/// completes, normally moments after it is recorded; the cap only matters when
/// a turn is torn down between the two, so it is a leak guard, not a limit
/// anyone should reach.
const MAX_UNCLAIMED_PER_SESSION: usize = 32;

/// Holds the reports of file changes between a tool making them and the call's
/// completion being announced.
///
/// The tool runs in one place (inside the registry, whichever execution path
/// got it there) and its completion is announced in another, and aisdk's inline
/// path knows no tool-call id, so the two are matched on what both sides know:
/// the session, the tool's name and its exact input. Identical calls (same
/// tool, same input, same session) are claimed in the order they were
/// recorded.
///
/// `enabled` is the switch for the whole feature: when off nothing is read
/// before a write and nothing is held.
#[derive(Debug)]
pub struct ChangeRecorder {
    enabled: std::sync::atomic::AtomicBool,
    held: std::sync::Mutex<
        std::collections::HashMap<String, std::collections::VecDeque<(String, ChangeReport)>>,
    >,
}

impl Default for ChangeRecorder {
    fn default() -> Self {
        Self {
            enabled: std::sync::atomic::AtomicBool::new(true),
            held: std::sync::Mutex::default(),
        }
    }
}

impl ChangeRecorder {
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, std::sync::atomic::Ordering::Relaxed);
        if !enabled {
            self.lock().clear();
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<
        '_,
        std::collections::HashMap<String, std::collections::VecDeque<(String, ChangeReport)>>,
    > {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn key(tool: &str, input: &serde_json::Value) -> String {
        format!("{tool}\u{0}{input}")
    }

    /// Records the change `tool` made for `input` in `session`.
    pub fn record(
        &self,
        session: &str,
        tool: &str,
        input: &serde_json::Value,
        report: ChangeReport,
    ) {
        if !self.is_enabled() {
            return;
        }
        let mut held = self.lock();
        let queue = held.entry(session.to_string()).or_default();
        queue.push_back((Self::key(tool, input), report));
        while queue.len() > MAX_UNCLAIMED_PER_SESSION {
            queue.pop_front();
        }
    }

    /// Claims (and removes) the oldest unclaimed report for exactly this call.
    pub fn claim(
        &self,
        session: &str,
        tool: &str,
        input: &serde_json::Value,
    ) -> Option<ChangeReport> {
        let key = Self::key(tool, input);
        let mut held = self.lock();
        let queue = held.get_mut(session)?;
        let at = queue.iter().position(|(k, _)| *k == key)?;
        let (_, report) = queue.remove(at)?;
        if queue.is_empty() {
            held.remove(session);
        }
        Some(report)
    }

    /// Drops everything held for `session` (a turn ended or the session closed).
    pub fn discard_session(&self, session: &str) {
        self.lock().remove(session);
    }

    /// Reports currently held for `session`.
    pub fn held_for(&self, session: &str) -> usize {
        self.lock().get(session).map_or(0, |q| q.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(old: Option<&str>, new: &str) -> FileChange {
        FileChange {
            path: PathBuf::from("/p/f.txt"),
            old: old.map(str::to_string),
            new: new.to_string(),
        }
    }

    #[test]
    fn small_text_is_reported_as_text() {
        let r = change(Some("a\n"), "b\n").into_report();
        assert_eq!(
            r,
            ChangeReport::Text {
                path: PathBuf::from("/p/f.txt"),
                old: Some("a\n".into()),
                new: "b\n".into()
            }
        );
    }

    #[test]
    fn a_new_file_has_no_old_text() {
        let ChangeReport::Text { old, .. } = change(None, "x").into_report() else { panic!() };
        assert_eq!(old, None);
    }

    #[test]
    fn exactly_at_the_limit_is_still_text_and_one_over_is_not() {
        let at = "x".repeat(MAX_DIFF_SIDE_BYTES);
        assert!(matches!(change(Some(&at), &at).into_report(), ChangeReport::Text { .. }));
        let over = "x".repeat(MAX_DIFF_SIDE_BYTES + 1);
        assert!(matches!(change(None, &over).into_report(), ChangeReport::TooLarge { .. }));
    }

    #[test]
    fn either_side_being_too_large_suppresses_both() {
        let big = "x".repeat(MAX_DIFF_SIDE_BYTES + 1);
        let old_big = change(Some(&big), "small").into_report();
        let new_big = change(Some("small"), &big).into_report();
        for r in [old_big, new_big] {
            assert!(matches!(r, ChangeReport::TooLarge { .. }), "{r:?}");
        }
    }

    #[test]
    fn too_large_reports_sizes_not_text() {
        let big = "y".repeat(MAX_DIFF_SIDE_BYTES + 10);
        let ChangeReport::TooLarge { old_bytes, new_bytes, .. } =
            change(Some("tiny"), &big).into_report()
        else {
            panic!()
        };
        assert_eq!(old_bytes, Some(4));
        assert_eq!(new_bytes, MAX_DIFF_SIDE_BYTES + 10);
    }

    #[test]
    fn a_nul_byte_marks_content_not_worth_diffing() {
        assert!(matches!(change(None, "a\0b").into_report(), ChangeReport::TooLarge { .. }));
        assert!(matches!(change(Some("a\0b"), "ok").into_report(), ChangeReport::TooLarge { .. }));
    }

    #[test]
    fn size_is_counted_in_bytes_not_characters() {
        // 3 bytes per char: 100k chars is 300 KB, over the limit.
        let wide = "€".repeat(100_000);
        assert!(matches!(change(None, &wide).into_report(), ChangeReport::TooLarge { .. }));
    }

    #[test]
    fn a_missing_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(pre_image(&dir.path().join("nope")), PreImage::Missing);
    }

    #[test]
    fn small_text_is_read_and_non_utf8_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("a.txt");
        std::fs::write(&ok, "héllo").unwrap();
        assert_eq!(pre_image(&ok), PreImage::Text("héllo".to_string()));
        let bin = dir.path().join("b.bin");
        std::fs::write(&bin, [0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(pre_image(&bin), PreImage::Unreadable);
    }

    #[test]
    fn a_directory_is_unreadable_not_a_creation() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(pre_image(dir.path()), PreImage::Unreadable);
    }

    #[test]
    fn a_big_file_is_sized_but_never_read() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.txt");
        std::fs::write(&big, vec![b'x'; MAX_DIFF_SIDE_BYTES + 1]).unwrap();
        assert_eq!(pre_image(&big), PreImage::Oversized(MAX_DIFF_SIDE_BYTES as u64 + 1));
        let edge = dir.path().join("edge.txt");
        std::fs::write(&edge, vec![b'x'; MAX_DIFF_SIDE_BYTES]).unwrap();
        assert!(
            matches!(pre_image(&edge), PreImage::Text(_)),
            "exactly at the limit is still text"
        );
    }

    #[test]
    fn replacement_reports_by_pre_image() {
        let p = Path::new("/p/f");
        assert!(matches!(
            PreImage::Missing.report_replacement(p, "n"),
            Some(ChangeReport::Text { old: None, .. })
        ));
        assert!(matches!(
            PreImage::Text("o".into()).report_replacement(p, "n"),
            Some(ChangeReport::Text { old: Some(_), .. })
        ));
        assert_eq!(
            PreImage::Oversized(9_000_000).report_replacement(p, "new"),
            Some(ChangeReport::TooLarge {
                path: p.into(),
                old_bytes: Some(9_000_000),
                new_bytes: 3
            })
        );
        assert_eq!(PreImage::Unreadable.report_replacement(p, "n"), None);
    }

    #[test]
    fn append_reports_the_concatenation_and_sizes() {
        let p = Path::new("/p/f");
        let Some(ChangeReport::Text { old, new, .. }) =
            PreImage::Text("ab".into()).report_append(p, "cd")
        else {
            panic!()
        };
        assert_eq!((old.as_deref(), new.as_str()), (Some("ab"), "abcd"));
        assert_eq!(
            PreImage::Oversized(1_000_000).report_append(p, "xyz"),
            Some(ChangeReport::TooLarge {
                path: p.into(),
                old_bytes: Some(1_000_000),
                new_bytes: 1_000_003
            })
        );
        assert_eq!(PreImage::Unreadable.report_append(p, "x"), None);
    }

    // ---- ChangeRecorder ----------------------------------------------------

    fn rep(n: &str) -> ChangeReport {
        ChangeReport::Text { path: PathBuf::from("/p/f"), old: None, new: n.into() }
    }

    #[test]
    fn a_recorded_change_is_claimed_once_by_its_exact_call() {
        let r = ChangeRecorder::default();
        let input = serde_json::json!({"path": "a", "content": "x"});
        r.record("s", "file_write", &input, rep("one"));
        assert_eq!(r.claim("s", "file_write", &input), Some(rep("one")));
        assert_eq!(r.claim("s", "file_write", &input), None, "a report is claimed only once");
        assert_eq!(r.held_for("s"), 0);
    }

    #[test]
    fn a_different_input_tool_or_session_does_not_claim_it() {
        let r = ChangeRecorder::default();
        let input = serde_json::json!({"path": "a"});
        r.record("s", "file_write", &input, rep("x"));
        assert_eq!(r.claim("s", "file_write", &serde_json::json!({"path": "b"})), None);
        assert_eq!(r.claim("s", "file_edit", &input), None);
        assert_eq!(r.claim("other", "file_write", &input), None);
        assert_eq!(r.held_for("s"), 1, "a failed claim must not consume the report");
    }

    #[test]
    fn identical_calls_are_claimed_in_the_order_they_were_made() {
        let r = ChangeRecorder::default();
        let input = serde_json::json!({"path": "a"});
        r.record("s", "file_append", &input, rep("first"));
        r.record("s", "file_append", &input, rep("second"));
        assert_eq!(r.claim("s", "file_append", &input), Some(rep("first")));
        assert_eq!(r.claim("s", "file_append", &input), Some(rep("second")));
    }

    #[test]
    fn a_disabled_recorder_holds_nothing_and_clears_what_it_had() {
        let r = ChangeRecorder::default();
        let input = serde_json::json!({});
        r.record("s", "t", &input, rep("x"));
        r.set_enabled(false);
        assert_eq!(r.held_for("s"), 0);
        r.record("s", "t", &input, rep("y"));
        assert_eq!(r.held_for("s"), 0);
        r.set_enabled(true);
        r.record("s", "t", &input, rep("z"));
        assert_eq!(r.held_for("s"), 1);
    }

    #[test]
    fn unclaimed_reports_are_bounded_per_session_and_oldest_go_first() {
        let r = ChangeRecorder::default();
        for i in 0..(MAX_UNCLAIMED_PER_SESSION + 10) {
            r.record("s", "t", &serde_json::json!({"i": i}), rep("x"));
        }
        assert_eq!(r.held_for("s"), MAX_UNCLAIMED_PER_SESSION);
        assert_eq!(r.claim("s", "t", &serde_json::json!({"i": 0})), None, "oldest was dropped");
        assert!(
            r.claim("s", "t", &serde_json::json!({"i": MAX_UNCLAIMED_PER_SESSION + 9})).is_some()
        );
    }

    #[test]
    fn discarding_a_session_forgets_only_that_session() {
        let r = ChangeRecorder::default();
        let input = serde_json::json!({});
        r.record("a", "t", &input, rep("x"));
        r.record("b", "t", &input, rep("y"));
        r.discard_session("a");
        assert_eq!(r.held_for("a"), 0);
        assert_eq!(r.held_for("b"), 1);
    }
}
