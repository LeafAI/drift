//! Turning a file change a tool made into the ACP content a client renders as
//! a diff, and into the record kept so a reloaded session can show it again.
//!
//! The functions here are pure: no server state, no I/O. That keeps the wire
//! shapes -- which are what a client actually depends on -- unit-testable on
//! their own.

use agent_client_protocol::schema::v1::{Diff, ToolCallContent};
use drift_tools::ChangeReport;
use serde_json::{Map, Value, json};
use std::path::PathBuf;

/// `_meta` key on a tool-call update describing a change too large to send.
///
/// A client that renders diffs shows `Diff` content when it is present; when it
/// is absent it can read this to say "file too large to diff (1.2 MB -> 1.3 MB)"
/// instead of showing nothing at all.
pub(crate) const DIFF_META_KEY: &str = "diff";

/// The ACP content block for a change, if the change is small enough to send.
pub(crate) fn diff_content(report: &ChangeReport) -> Option<ToolCallContent> {
    match report {
        ChangeReport::Text { path, old, new } => {
            Some(ToolCallContent::Diff(Diff::new(path.clone(), new.clone()).old_text(old.clone())))
        }
        ChangeReport::TooLarge { .. } => None,
    }
}

/// `_meta` entries describing `report`, to merge into a tool-call update's own.
/// Present only for a change that could not be sent as text.
pub(crate) fn diff_meta(report: &ChangeReport) -> Option<Map<String, Value>> {
    let ChangeReport::TooLarge { path, old_bytes, new_bytes } = report else { return None };
    let mut diff = Map::new();
    diff.insert("path".into(), json!(path.display().to_string()));
    diff.insert("truncated".into(), json!(true));
    diff.insert("oldBytes".into(), json!(old_bytes));
    diff.insert("newBytes".into(), json!(new_bytes));
    let mut meta = Map::new();
    meta.insert(DIFF_META_KEY.into(), Value::Object(diff));
    Some(meta)
}

/// The record persisted for a reloaded session to replay. `tool_call_id` ties it
/// back to the call it belongs to.
pub(crate) fn to_record(tool_call_id: &str, report: &ChangeReport) -> Value {
    match report {
        ChangeReport::Text { path, old, new } => json!({
            "toolCallId": tool_call_id,
            "path": path.display().to_string(),
            "old": old,
            "new": new,
        }),
        ChangeReport::TooLarge { path, old_bytes, new_bytes } => json!({
            "toolCallId": tool_call_id,
            "path": path.display().to_string(),
            "truncated": true,
            "oldBytes": old_bytes,
            "newBytes": new_bytes,
        }),
    }
}

/// Reads a persisted record back. `None` for anything malformed, so one bad
/// line costs a diff and never the session.
pub(crate) fn from_record(record: &Value) -> Option<(String, ChangeReport)> {
    let id = record.get("toolCallId")?.as_str()?.to_string();
    let path = PathBuf::from(record.get("path")?.as_str()?);
    if record.get("truncated").and_then(Value::as_bool) == Some(true) {
        let new_bytes = usize::try_from(record.get("newBytes")?.as_u64()?).ok()?;
        let old_bytes =
            record.get("oldBytes").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
        return Some((id, ChangeReport::TooLarge { path, old_bytes, new_bytes }));
    }
    let new = record.get("new")?.as_str()?.to_string();
    let old = match record.get("old")? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        _ => return None,
    };
    Some((id, ChangeReport::Text { path, old, new }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(old: Option<&str>, new: &str) -> ChangeReport {
        ChangeReport::Text {
            path: PathBuf::from("/p/f.rs"),
            old: old.map(str::to_string),
            new: new.to_string(),
        }
    }

    fn too_large() -> ChangeReport {
        ChangeReport::TooLarge {
            path: PathBuf::from("/p/big.bin"),
            old_bytes: Some(900_000),
            new_bytes: 1_200_000,
        }
    }

    #[test]
    fn text_becomes_acp_diff_content_with_both_sides() {
        let Some(ToolCallContent::Diff(d)) = diff_content(&text(Some("a\n"), "b\n")) else {
            panic!("expected diff content")
        };
        assert_eq!(d.path, PathBuf::from("/p/f.rs"));
        assert_eq!(d.old_text.as_deref(), Some("a\n"));
        assert_eq!(d.new_text, "b\n");
    }

    #[test]
    fn a_new_file_has_no_old_text_on_the_wire() {
        let Some(ToolCallContent::Diff(d)) = diff_content(&text(None, "x")) else { panic!() };
        assert_eq!(d.old_text, None);
        let wire = serde_json::to_value(ToolCallContent::Diff(d)).unwrap();
        assert!(wire.get("oldText").is_none(), "absent, not null: {wire}");
        assert_eq!(wire["type"], "diff");
        assert_eq!(wire["newText"], "x");
        assert_eq!(wire["path"], "/p/f.rs");
    }

    #[test]
    fn a_change_too_large_to_send_has_no_diff_content_but_has_meta() {
        assert!(diff_content(&too_large()).is_none());
        let meta = diff_meta(&too_large()).expect("meta");
        let d = &meta[DIFF_META_KEY];
        assert_eq!(d["truncated"], true);
        assert_eq!(d["path"], "/p/big.bin");
        assert_eq!(d["oldBytes"], 900_000);
        assert_eq!(d["newBytes"], 1_200_000);
    }

    #[test]
    fn small_changes_carry_no_truncation_meta() {
        assert!(diff_meta(&text(Some("a"), "b")).is_none());
    }

    #[test]
    fn a_too_large_new_file_reports_a_null_old_size() {
        let r = ChangeReport::TooLarge { path: "/p/n".into(), old_bytes: None, new_bytes: 5 };
        assert_eq!(diff_meta(&r).unwrap()[DIFF_META_KEY]["oldBytes"], Value::Null);
    }

    #[test]
    fn records_round_trip_for_every_shape() {
        for report in [
            text(Some("old"), "new"),
            text(None, "created"),
            too_large(),
            ChangeReport::TooLarge { path: "/p/n".into(), old_bytes: None, new_bytes: 7 },
        ] {
            let record = to_record("call-9", &report);
            assert_eq!(from_record(&record), Some(("call-9".to_string(), report)));
        }
    }

    #[test]
    fn malformed_records_are_skipped_not_fatal() {
        for bad in [
            json!({}),
            json!({"toolCallId": "c"}),
            json!({"toolCallId": "c", "path": "/p"}),
            json!({"toolCallId": "c", "path": "/p", "new": 5, "old": null}),
            json!({"toolCallId": "c", "path": "/p", "new": "x", "old": 5}),
            json!({"toolCallId": "c", "path": "/p", "truncated": true}),
            json!({"toolCallId": 7, "path": "/p", "new": "x", "old": null}),
            json!("not an object"),
        ] {
            assert_eq!(from_record(&bad), None, "{bad}");
        }
    }

    #[test]
    fn multibyte_text_survives_the_record() {
        let r = text(Some("héllo ✓"), "世界 ✓");
        assert_eq!(from_record(&to_record("c", &r)).unwrap().1, r);
    }
}
