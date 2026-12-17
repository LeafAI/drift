//! The file-modifying tools report exactly what they changed, and doing so
//! never alters what the model reads.

use crate::{
    ChangeReport, FileAppendTool, FileEditTool, FileWriteTool, MAX_DIFF_SIDE_BYTES, Tool,
    ToolRegistry,
};
use drift_core::SessionContext;
use serde_json::{Value, json};
use std::path::Path;

/// A text report's `(old, new)`; panics on anything else.
fn text_of(report: &Option<ChangeReport>) -> (Option<String>, String) {
    match report {
        Some(ChangeReport::Text { old, new, .. }) => (old.clone(), new.clone()),
        other => panic!("expected a text report, got {other:?}"),
    }
}

fn ctx(dir: &Path) -> SessionContext {
    SessionContext {
        session_id: drift_core::SessionId("t".to_string()),
        session_dir: dir.to_path_buf(),
        cwd: dir.to_path_buf(),
        session_manager: None,
        path_override: None,
    }
}

/// Runs `tool` both ways on identical starting files and returns
/// `(plain execute JSON, reporting JSON, reported change, final file text)`.
fn both_ways(
    tool: &dyn Tool,
    start: Option<&str>,
    input: impl Fn(&Path) -> Value,
) -> (Value, Value, Option<ChangeReport>, Option<String>) {
    let run = |reporting: bool| {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        if let Some(s) = start {
            std::fs::write(&file, s).unwrap();
        }
        let c = ctx(dir.path());
        let input = input(&file);
        let (value, change) = if reporting {
            let (v, c) = tool.execute_reporting_change(&input, None, &c, None).unwrap();
            (v, c)
        } else {
            (tool.execute(&input, &c).unwrap(), None)
        };
        // Paths differ between the two temp dirs; compare shapes with the dir erased.
        let scrub = |v: &Value| v.to_string().replace(dir.path().to_str().unwrap(), "<DIR>");
        let after = std::fs::read_to_string(&file).ok();
        let change = change.map(|c| match c {
            ChangeReport::Text { path, old, new } => ChangeReport::Text {
                path: path.strip_prefix(dir.path()).unwrap().to_path_buf(),
                old,
                new,
            },
            ChangeReport::TooLarge { path, old_bytes, new_bytes } => ChangeReport::TooLarge {
                path: path.strip_prefix(dir.path()).unwrap().to_path_buf(),
                old_bytes,
                new_bytes,
            },
        });
        (serde_json::from_str::<Value>(&scrub(&value)).unwrap(), change, after)
    };
    let (plain, _, plain_after) = run(false);
    let (reporting, change, reporting_after) = run(true);
    assert_eq!(plain_after, reporting_after, "reporting must leave the same file on disk");
    (plain, reporting, change, reporting_after)
}

fn assert_identical_json(plain: &Value, reporting: &Value) {
    assert_eq!(
        plain.to_string(),
        reporting.to_string(),
        "the JSON the model reads must be byte-identical with and without reporting"
    );
}

// ---- file_write -----------------------------------------------------------

#[test]
fn write_over_an_existing_file_reports_old_and_new() {
    let (plain, rep, change, after) =
        both_ways(&FileWriteTool, Some("old\n"), |f| json!({"path": f, "content": "new\n"}));
    assert_identical_json(&plain, &rep);
    assert_eq!(after.as_deref(), Some("new\n"));
    assert_eq!(text_of(&change), (Some("old\n".into()), "new\n".into()));
    assert_eq!(change.unwrap().path(), Path::new("f.txt"));
}

#[test]
fn write_creating_a_file_reports_no_old_text() {
    let (plain, rep, change, _) =
        both_ways(&FileWriteTool, None, |f| json!({"path": f, "content": "fresh"}));
    assert_identical_json(&plain, &rep);
    assert_eq!(text_of(&change), (None, "fresh".into()));
}

#[test]
fn write_creating_missing_parent_directories_still_reports() {
    let dir = tempfile::tempdir().unwrap();
    let c = ctx(dir.path());
    let (_, change) = FileWriteTool
        .execute_reporting_change(&json!({"path": "a/b/c.txt", "content": "x"}), None, &c, None)
        .unwrap();
    let change = change.expect("a change");
    assert!(change.path().ends_with("a/b/c.txt"));
    assert_eq!(text_of(&Some(change)), (None, "x".into()));
}

#[test]
fn write_over_a_non_utf8_file_succeeds_but_reports_no_change() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bin");
    std::fs::write(&file, [0xff, 0xfe, 0x00, 0x01]).unwrap();
    let (value, change) = FileWriteTool
        .execute_reporting_change(
            &json!({"path": file, "content": "text now"}),
            None,
            &ctx(dir.path()),
            None,
        )
        .unwrap();
    assert_eq!(value["bytes_written"], 8, "the write itself must still happen");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "text now");
    assert!(change.is_none(), "no previous text to report, so no (wrong) change");
}

#[test]
fn a_failed_write_reports_nothing() {
    let dir = tempfile::tempdir().unwrap();
    // Writing onto a directory fails.
    let r = FileWriteTool.execute_reporting_change(
        &json!({"path": dir.path(), "content": "x"}),
        None,
        &ctx(dir.path()),
        None,
    );
    assert!(r.is_err());
}

// ---- file_append ----------------------------------------------------------

#[test]
fn append_reports_the_whole_file_before_and_after() {
    let (plain, rep, change, after) =
        both_ways(&FileAppendTool, Some("one\n"), |f| json!({"path": f, "content": "two\n"}));
    assert_identical_json(&plain, &rep);
    assert_eq!(after.as_deref(), Some("one\ntwo\n"));
    assert_eq!(text_of(&change), (Some("one\n".into()), "one\ntwo\n".into()));
}

#[test]
fn append_creating_a_file_has_no_old_text() {
    let (plain, rep, change, _) =
        both_ways(&FileAppendTool, None, |f| json!({"path": f, "content": "first"}));
    assert_identical_json(&plain, &rep);
    assert_eq!(text_of(&change), (None, "first".into()));
}

#[test]
fn append_to_a_non_utf8_file_appends_but_reports_no_change() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bin");
    std::fs::write(&file, [0xff, 0xfe]).unwrap();
    let (_, change) = FileAppendTool
        .execute_reporting_change(
            &json!({"path": file, "content": "tail"}),
            None,
            &ctx(dir.path()),
            None,
        )
        .unwrap();
    assert!(change.is_none());
    assert_eq!(std::fs::read(&file).unwrap(), [&[0xff, 0xfe][..], b"tail"].concat());
}

// ---- file_edit ------------------------------------------------------------

#[test]
fn pattern_edit_reports_the_exact_replacement() {
    let (plain, rep, change, after) = both_ways(
        &FileEditTool,
        Some("alpha beta\ngamma\n"),
        |f| json!({"path": f, "old_string": "beta", "new_string": "BETA"}),
    );
    assert_identical_json(&plain, &rep);
    assert_eq!(after.as_deref(), Some("alpha BETA\ngamma\n"));
    assert_eq!(
        text_of(&change),
        (Some("alpha beta\ngamma\n".into()), "alpha BETA\ngamma\n".into())
    );
}

#[test]
fn replace_all_reports_every_replacement() {
    let (plain, rep, change, _) = both_ways(
        &FileEditTool,
        Some("x a x a x\n"),
        |f| json!({"path": f, "old_string": "x", "new_string": "y", "replace_all": true}),
    );
    assert_identical_json(&plain, &rep);
    assert_eq!(text_of(&change).1, "y a y a y\n");
}

#[test]
fn line_range_edit_reports_before_and_after() {
    let (plain, rep, change, after) = both_ways(
        &FileEditTool,
        Some("l1\nl2\nl3\n"),
        |f| json!({"path": f, "start_line": 2, "end_line": 2, "content": "NEW"}),
    );
    assert_identical_json(&plain, &rep);
    assert_eq!(after.as_deref(), Some("l1\nNEW\nl3\n"));
    assert_eq!(text_of(&change), (Some("l1\nl2\nl3\n".into()), "l1\nNEW\nl3\n".into()));
}

#[test]
fn line_range_edit_past_the_end_appends_and_reports_it() {
    let (plain, rep, change, _) = both_ways(
        &FileEditTool,
        Some("a\n"),
        |f| json!({"path": f, "start_line": 5, "end_line": 6, "content": "z"}),
    );
    assert_identical_json(&plain, &rep);
    assert_eq!(text_of(&change).1, "a\nz\n");
}

#[test]
fn an_edit_that_changes_nothing_still_reports_equal_sides() {
    let (_, _, change, _) = both_ways(
        &FileEditTool,
        Some("same\n"),
        |f| json!({"path": f, "old_string": "same", "new_string": "same"}),
    );
    let (old, new) = text_of(&change);
    assert_eq!(old.as_deref(), Some(new.as_str()), "reported even when nothing differs");
}

#[test]
fn crlf_line_endings_are_preserved_in_the_report() {
    let (_, _, change, after) = both_ways(
        &FileEditTool,
        Some("a\r\nb\r\n"),
        |f| json!({"path": f, "old_string": "b", "new_string": "B"}),
    );
    assert_eq!(after.as_deref(), Some("a\r\nB\r\n"));
    assert_eq!(text_of(&change), (Some("a\r\nb\r\n".into()), "a\r\nB\r\n".into()));
}

#[test]
fn multibyte_text_round_trips_exactly() {
    let (_, _, change, _) = both_ways(
        &FileEditTool,
        Some("héllo wörld ✓\n"),
        |f| json!({"path": f, "old_string": "wörld", "new_string": "世界"}),
    );
    assert_eq!(text_of(&change).1, "héllo 世界 ✓\n");
}

#[test]
fn failed_edits_report_nothing_and_leave_the_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f.txt");
    std::fs::write(&file, "keep\n").unwrap();
    let c = ctx(dir.path());
    for input in [
        json!({"path": file, "old_string": "absent", "new_string": "x"}),
        json!({"path": dir.path().join("missing.txt"), "old_string": "a", "new_string": "b"}),
    ] {
        assert!(FileEditTool.execute_reporting_change(&input, None, &c, None).is_err());
    }
    // Ambiguous match without replace_all.
    std::fs::write(&file, "dup dup\n").unwrap();
    let r = FileEditTool.execute_reporting_change(
        &json!({"path": file, "old_string": "dup", "new_string": "x"}),
        None,
        &c,
        None,
    );
    assert!(r.is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "dup dup\n");
}

// ---- other tools and the registry ------------------------------------------

#[test]
fn tools_that_do_not_modify_files_report_no_change() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f.txt");
    std::fs::write(&file, "x\n").unwrap();
    let (_, change) = crate::FileReadTool
        .execute_reporting_change(
            &json!({"path": file, "start_line": 1, "end_line": 1}),
            None,
            &ctx(dir.path()),
            None,
        )
        .unwrap();
    assert!(change.is_none());
}

#[test]
fn the_registry_returns_the_change_and_the_old_entry_points_return_the_same_json() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("r.txt");
    std::fs::write(&file, "before\n").unwrap();
    let mut registry = ToolRegistry::new();
    registry.register("file_write", FileWriteTool);
    registry.set_permissions(drift_core::permissions::PermissionSet::from_allowed_patterns(["*"]));
    let c = ctx(dir.path());
    let input = json!({"path": file, "content": "after\n"});

    let (detailed, change) =
        registry.execute_checked_detailed("file_write", &input, None, &c, None).unwrap();
    assert_eq!(text_of(&change), (Some("before\n".into()), "after\n".into()));

    let plain = registry.execute_checked("file_write", &input, &c).unwrap();
    assert_eq!(detailed.to_string(), plain.to_string());
}

#[test]
fn the_detailed_path_enforces_the_same_permission_checks() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("denied.txt");
    let mut registry = ToolRegistry::new();
    registry.register("file_write", FileWriteTool);
    // Empty allow list under an explicit deny: the write must be refused.
    let mut set = drift_core::permissions::PermissionSet::new();
    set.deny("fs:write:*".to_string());
    registry.set_permissions(set);
    let r = registry.execute_checked_detailed(
        "file_write",
        &json!({"path": file, "content": "no"}),
        None,
        &ctx(dir.path()),
        None,
    );
    assert!(r.is_err(), "reporting a change must not become a way around authorization");
    assert!(!file.exists(), "a denied write must not have happened");
}

// ---- size limits ------------------------------------------------------------

fn big(n: usize) -> String {
    "x".repeat(n)
}

#[test]
fn writing_a_big_file_reports_sizes_not_text() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big.txt");
    let content = big(MAX_DIFF_SIDE_BYTES + 5);
    let (_, change) = FileWriteTool
        .execute_reporting_change(
            &json!({"path": file, "content": content}),
            None,
            &ctx(dir.path()),
            None,
        )
        .unwrap();
    assert_eq!(
        change,
        Some(ChangeReport::TooLarge {
            path: file.clone(),
            old_bytes: None,
            new_bytes: MAX_DIFF_SIDE_BYTES + 5
        })
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap().len(), MAX_DIFF_SIDE_BYTES + 5);
}

#[test]
fn overwriting_a_big_file_with_a_small_one_reports_the_old_size() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big.txt");
    std::fs::write(&file, big(MAX_DIFF_SIDE_BYTES + 100)).unwrap();
    let (_, change) = FileWriteTool
        .execute_reporting_change(
            &json!({"path": file, "content": "tiny"}),
            None,
            &ctx(dir.path()),
            None,
        )
        .unwrap();
    assert_eq!(
        change,
        Some(ChangeReport::TooLarge {
            path: file.clone(),
            old_bytes: Some(MAX_DIFF_SIDE_BYTES + 100),
            new_bytes: 4
        })
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "tiny");
}

#[test]
fn appending_to_a_big_file_reports_the_combined_size_without_reading_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big.txt");
    std::fs::write(&file, big(MAX_DIFF_SIDE_BYTES * 2)).unwrap();
    let (_, change) = FileAppendTool
        .execute_reporting_change(
            &json!({"path": file, "content": "tail"}),
            None,
            &ctx(dir.path()),
            None,
        )
        .unwrap();
    assert_eq!(
        change,
        Some(ChangeReport::TooLarge {
            path: file,
            old_bytes: Some(MAX_DIFF_SIDE_BYTES * 2),
            new_bytes: MAX_DIFF_SIDE_BYTES * 2 + 4
        })
    );
}

#[test]
fn editing_a_file_that_grows_past_the_limit_reports_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("grow.txt");
    std::fs::write(&file, "marker").unwrap();
    let (_, change) = FileEditTool
        .execute_reporting_change(
            &json!({"path": file, "old_string": "marker", "new_string": big(MAX_DIFF_SIDE_BYTES + 1)}),
            None,
            &ctx(dir.path()),
            None,
        )
        .unwrap();
    assert!(
        matches!(change, Some(ChangeReport::TooLarge { old_bytes: Some(6), .. })),
        "{change:?}"
    );
}

#[test]
fn a_file_exactly_at_the_limit_is_still_reported_as_text() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("edge.txt");
    let (_, change) = FileWriteTool
        .execute_reporting_change(
            &json!({"path": file, "content": big(MAX_DIFF_SIDE_BYTES)}),
            None,
            &ctx(dir.path()),
            None,
        )
        .unwrap();
    assert!(matches!(change, Some(ChangeReport::Text { .. })), "{change:?}");
}

#[test]
fn the_plain_execute_path_never_looks_at_the_previous_content() {
    // Not reading what nobody asked for matters: `execute` must do exactly the
    // I/O it always did. An unreadable previous version (a directory entry
    // that is a FIFO would hang a read) must not be touched at all.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f.txt");
    std::fs::write(&file, [0xff, 0xfe]).unwrap();
    let v =
        FileWriteTool.execute(&json!({"path": file, "content": "ok"}), &ctx(dir.path())).unwrap();
    assert_eq!(v["bytes_written"], 2);
}

// ---- registry recording --------------------------------------------------------

fn write_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register("file_write", FileWriteTool);
    registry.set_permissions(drift_core::permissions::PermissionSet::from_allowed_patterns(["*"]));
    registry
}

#[test]
fn every_registry_entry_point_records_the_change_for_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let registry = write_registry();
    let c = ctx(dir.path());
    let input = json!({"path": dir.path().join("a.txt"), "content": "hi"});

    // The plain, string-returning entry points (what aisdk's inline pass and the
    // hooks path use) drop the change from their return value, but it must still
    // be recorded, or those paths would never produce a diff.
    registry.execute_checked("file_write", &input, &c).unwrap();
    let claimed = registry.changes().claim("t", "file_write", &input);
    assert!(matches!(claimed, Some(ChangeReport::Text { old: None, .. })), "{claimed:?}");
}

#[test]
fn a_failed_or_non_modifying_call_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let registry = write_registry();
    let c = ctx(dir.path());
    let bad = json!({"path": dir.path(), "content": "x"}); // a directory
    assert!(registry.execute_checked("file_write", &bad, &c).is_err());
    assert_eq!(registry.changes().held_for("t"), 0);
}

#[test]
fn with_reporting_off_the_tool_runs_without_reading_the_file_and_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let registry = write_registry();
    registry.changes().set_enabled(false);
    // Ordinary readable text: with reporting ON this call would produce a
    // change, so seeing none is what proves the switch really turns it off.
    let file = dir.path().join("t.txt");
    std::fs::write(&file, "before").unwrap();
    let input = json!({"path": file, "content": "after"});
    let (value, change) = registry
        .execute_checked_detailed("file_write", &input, None, &ctx(dir.path()), None)
        .unwrap();
    assert!(change.is_none(), "reporting is off: no change may be produced");
    assert_eq!(value["bytes_written"], 5);
    assert_eq!(registry.changes().held_for("t"), 0);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "after", "the tool itself is unaffected");

    // Control: the same call with reporting on does produce one.
    registry.changes().set_enabled(true);
    std::fs::write(&file, "before").unwrap();
    let (_, change) = registry
        .execute_checked_detailed("file_write", &input, None, &ctx(dir.path()), None)
        .unwrap();
    assert!(change.is_some(), "the control must show the switch is what made the difference");
}
