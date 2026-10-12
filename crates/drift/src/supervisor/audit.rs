//! The supervisor's audit trail: an append-only file of one JSON object per line.
//!
//! What goes in is decided by [`drift_link::AuditEvent`], which has no field that could hold a
//! prompt, a reply, a secret, a digest or a cookie. This module only renders those events and
//! writes them. Rendering escapes every free-text field through JSON encoding and truncates it, so
//! a user name or reason containing a newline cannot forge a second record.
//!
//! Writing is best-effort by design - a full disk or a bad path must not stop the supervisor from
//! serving - but never silent: a failure is logged at `warn`, and the number of records lost is
//! kept and reported with the next record that does get written.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use drift_link::{AuditEvent, AuditSink};
use serde_json::{Value, json};

const MAX_FIELD_CHARS: usize = 200;

fn clip(s: &str) -> String {
    s.chars().take(MAX_FIELD_CHARS).collect()
}

fn clip_all(items: &[String]) -> Vec<String> {
    items.iter().map(|s| clip(s)).collect()
}

/// One event as a JSON object (without the timestamp, which the writer adds).
fn render(event: &AuditEvent) -> Value {
    match event {
        AuditEvent::WorkerConnected { user } => {
            json!({"event": "worker_connected", "user": clip(user)})
        }
        AuditEvent::WorkerDisconnected { user, reason } => {
            json!({"event": "worker_disconnected", "user": clip(user), "reason": reason})
        }
        AuditEvent::WorkerRefused { peer, status } => {
            json!({"event": "worker_refused", "ip": peer.to_string(), "status": status})
        }
        AuditEvent::ConnectionOpened { user } => {
            json!({"event": "connection_opened", "user": clip(user)})
        }
        AuditEvent::ConnectionRefused { user, why } => {
            json!({"event": "connection_refused", "user": user.as_deref().map(clip), "why": why})
        }
        AuditEvent::ConnectionEnded { user, outcome, duration } => json!({
            "event": "connection_ended", "user": clip(user),
            "outcome": outcome.as_str(), "duration_ms": duration.as_millis() as u64,
        }),
        AuditEvent::RequestRefused { user, method, reason } => json!({
            "event": "request_refused", "user": clip(user),
            "method": clip(method), "reason": clip(reason),
        }),
        AuditEvent::Violation { user, reason, stop_worker } => json!({
            "event": "violation", "user": clip(user),
            "reason": clip(reason), "stop_worker": stop_worker,
        }),
        AuditEvent::RegistryChanged { added, removed, rotated } => json!({
            "event": "registry_changed", "added": clip_all(added),
            "removed": clip_all(removed), "rotated": clip_all(rotated),
        }),
    }
}

/// Renders `event` as one line (no trailing newline) stamped with `unix_ms`.
pub(crate) fn render_line(event: &AuditEvent, unix_ms: u128) -> String {
    let mut v = render(event);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("ts_ms".into(), json!(unix_ms.min(u64::MAX as u128) as u64));
    }
    v.to_string()
}

/// Appends events to a file. Cloning is cheap; clones share the loss counter.
pub(crate) struct FileAudit {
    path: PathBuf,
    /// Serialises writers. On a local filesystem an `O_APPEND` write is already atomic, and no
    /// test here can show the lock doing anything (measured: 400 KB lines from 4 threads were
    /// never torn). It stays for the cases that cannot be reproduced on a developer machine: a
    /// short write that `write_all` finishes in a second call, and filesystems (NFS) where append
    /// is not atomic. A torn audit record is worse than a few nanoseconds of lock.
    lock: Mutex<()>,
    lost: AtomicU64,
}

impl FileAudit {
    /// Opens (creating, owner-only) the file now, so a path that can never be written is a start-up
    /// error rather than a log line nobody reads.
    pub(crate) fn open(path: &Path) -> std::io::Result<Self> {
        Self::append(path, &[])?;
        Ok(Self { path: path.to_path_buf(), lock: Mutex::new(()), lost: AtomicU64::new(0) })
    }

    fn append(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        {
            use std::os::unix::fs::OpenOptionsExt;
            // The log names users and addresses.
            opts.mode(0o600);
        }
        // Opened on every write, so a log rotated away underneath us is recreated rather than
        // written to a file nobody reads.
        opts.open(path)?.write_all(bytes)
    }

    fn write_event(&self, event: &AuditEvent, unix_ms: u128) {
        let _one_at_a_time = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut text = String::new();
        let lost = self.lost.swap(0, Ordering::Relaxed);
        if lost > 0 {
            text.push_str(&json!({"event": "audit_gap", "lost": lost, "ts_ms": unix_ms.min(u64::MAX as u128) as u64}).to_string());
            text.push('\n');
        }
        text.push_str(&render_line(event, unix_ms));
        text.push('\n');
        if let Err(e) = Self::append(&self.path, text.as_bytes()) {
            self.lost.fetch_add(1 + lost, Ordering::Relaxed);
            tracing::warn!(
                "cannot write the audit log {}: {e}; the event is lost",
                self.path.display()
            );
        }
    }
}

impl AuditSink for FileAudit {
    fn record(&self, event: AuditEvent) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        self.write_event(&event, now);
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use drift_link::Outcome;

    use super::*;

    fn lines(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).expect("every line is JSON"))
            .collect()
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn every_event_renders_as_one_json_object_with_its_event_name_and_a_timestamp() {
        let all = [
            AuditEvent::WorkerConnected { user: "a".into() },
            AuditEvent::WorkerDisconnected { user: "a".into(), reason: "x" },
            AuditEvent::WorkerRefused { peer: ip("10.0.0.1"), status: 401 },
            AuditEvent::ConnectionOpened { user: "a".into() },
            AuditEvent::ConnectionRefused { user: None, why: "w" },
            AuditEvent::ConnectionEnded {
                user: "a".into(),
                outcome: Outcome::Closed,
                duration: Duration::from_millis(1500),
            },
            AuditEvent::RequestRefused { user: "a".into(), method: "m".into(), reason: "r".into() },
            AuditEvent::Violation { user: "a".into(), reason: "r".into(), stop_worker: true },
            AuditEvent::RegistryChanged {
                added: vec!["a".into()],
                removed: vec![],
                rotated: vec!["b".into()],
            },
        ];
        let mut names = std::collections::BTreeSet::new();
        for e in &all {
            let line = render_line(e, 1234);
            assert!(!line.contains('\n'));
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["ts_ms"], 1234);
            names.insert(v["event"].as_str().unwrap().to_string());
        }
        assert_eq!(names.len(), all.len(), "each kind of event has its own name: {names:?}");
    }

    #[test]
    fn the_details_of_an_event_are_all_there() {
        let v: Value = serde_json::from_str(&render_line(
            &AuditEvent::ConnectionEnded {
                user: "alice".into(),
                outcome: Outcome::Violation,
                duration: Duration::from_millis(2500),
            },
            1,
        ))
        .unwrap();
        assert_eq!(
            (v["user"].as_str(), v["outcome"].as_str(), v["duration_ms"].as_u64()),
            (Some("alice"), Some("violation"), Some(2500))
        );
        let v: Value = serde_json::from_str(&render_line(
            &AuditEvent::WorkerRefused { peer: ip("::1"), status: 403 },
            1,
        ))
        .unwrap();
        assert_eq!((v["ip"].as_str(), v["status"].as_u64()), (Some("::1"), Some(403)));
        let v: Value = serde_json::from_str(&render_line(
            &AuditEvent::ConnectionRefused { user: None, why: "no worker running" },
            1,
        ))
        .unwrap();
        assert!(v["user"].is_null() && v["why"] == "no worker running");
    }

    #[test]
    fn a_name_with_a_newline_or_quote_cannot_forge_a_second_record() {
        let evil = "alice\n{\"event\":\"worker_connected\",\"user\":\"root\"}\"";
        let line = render_line(&AuditEvent::WorkerConnected { user: evil.into() }, 1);
        assert_eq!(line.lines().count(), 1, "{line}");
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["user"], evil, "the text is preserved, escaped, not interpreted");
        assert_eq!(v["event"], "worker_connected");
    }

    #[test]
    fn long_free_text_is_clipped() {
        let long = "x".repeat(10_000);
        let v: Value = serde_json::from_str(&render_line(
            &AuditEvent::RequestRefused { user: long.clone(), method: long.clone(), reason: long },
            1,
        ))
        .unwrap();
        for k in ["user", "method", "reason"] {
            assert_eq!(v[k].as_str().unwrap().chars().count(), MAX_FIELD_CHARS, "{k}");
        }
        let v: Value = serde_json::from_str(&render_line(
            &AuditEvent::RegistryChanged {
                added: vec!["y".repeat(999)],
                removed: vec![],
                rotated: vec![],
            },
            1,
        ))
        .unwrap();
        assert_eq!(v["added"][0].as_str().unwrap().chars().count(), MAX_FIELD_CHARS);
    }

    #[test]
    fn multibyte_text_is_clipped_on_a_character_boundary() {
        let s = "张".repeat(500);
        let v: Value =
            serde_json::from_str(&render_line(&AuditEvent::WorkerConnected { user: s }, 1))
                .unwrap();
        assert_eq!(v["user"].as_str().unwrap().chars().count(), MAX_FIELD_CHARS);
    }

    #[test]
    fn records_are_appended_in_order_to_a_private_file() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("sub/audit.log");
        let log = FileAudit::open(&path).unwrap();
        for u in ["a", "b", "c"] {
            log.record(AuditEvent::WorkerConnected { user: u.into() });
        }
        let got: Vec<String> =
            lines(&path).iter().map(|v| v["user"].as_str().unwrap().to_string()).collect();
        assert_eq!(got, ["a", "b", "c"]);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn existing_records_are_kept_across_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("audit.log");
        FileAudit::open(&path)
            .unwrap()
            .record(AuditEvent::WorkerConnected { user: "before".into() });
        FileAudit::open(&path)
            .unwrap()
            .record(AuditEvent::WorkerConnected { user: "after".into() });
        assert_eq!(lines(&path).len(), 2);
    }

    #[test]
    fn a_log_that_cannot_be_opened_is_a_startup_error_not_a_silent_loss() {
        let d = tempfile::tempdir().unwrap();
        let blocker = d.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        assert!(FileAudit::open(&blocker.join("audit.log")).is_err(), "a parent that is a file");
        assert!(FileAudit::open(d.path()).is_err(), "a directory is not a log");
    }

    #[test]
    fn a_log_rotated_away_underneath_is_recreated_and_writing_continues() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("audit.log");
        let log = FileAudit::open(&path).unwrap();
        log.record(AuditEvent::WorkerConnected { user: "one".into() });
        std::fs::rename(&path, d.path().join("audit.log.1")).unwrap();
        log.record(AuditEvent::WorkerConnected { user: "two".into() });
        assert_eq!(lines(&path).len(), 1, "the new file holds the new record");
        assert_eq!(lines(&path)[0]["user"], "two");
        assert_eq!(lines(&d.path().join("audit.log.1"))[0]["user"], "one");
    }

    #[test]
    fn after_rotation_nothing_more_is_written_to_the_rotated_file() {
        // `after_rotation` is what a held-open handle gets wrong: it keeps appending to the file
        // that has been renamed away, and the live log stays empty.
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("audit.log");
        let rotated = d.path().join("audit.log.1");
        let log = FileAudit::open(&path).unwrap();
        log.record(AuditEvent::WorkerConnected { user: "before".into() });
        std::fs::rename(&path, &rotated).unwrap();
        for u in ["a", "b", "c"] {
            log.record(AuditEvent::WorkerConnected { user: u.into() });
        }
        assert_eq!(lines(&rotated).len(), 1, "the rotated file must not grow");
        assert_eq!(lines(&path).len(), 3, "the live log must receive every later record");
    }

    #[test]
    fn threads_writing_long_records_never_tear_each_other() {
        // Long records are the ones that could be split across two writes. Holds on a local
        // filesystem with or without the writer lock; see the note on `FileAudit::lock`.
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("audit.log");
        let log = std::sync::Arc::new(FileAudit::open(&path).unwrap());
        let big = |c: char| c.to_string().repeat(MAX_FIELD_CHARS);
        let threads: Vec<_> = ['a', 'b', 'c', 'd']
            .into_iter()
            .map(|c| {
                let log = log.clone();
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        log.record(AuditEvent::RequestRefused {
                            user: big(c),
                            method: big(c),
                            reason: big(c),
                        });
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        for v in lines(&path) {
            let (u, m, r) = (
                v["user"].as_str().unwrap(),
                v["method"].as_str().unwrap(),
                v["reason"].as_str().unwrap(),
            );
            assert!(
                u.chars().all(|c| c == u.chars().next().unwrap()) && u == m && m == r,
                "a record mixes two writers: {v}"
            );
        }
    }

    #[test]
    fn a_loss_is_reported_exactly_once_even_when_writers_race_to_report_it() {
        // The loss counter is taken and reset by whoever writes next (`swap`, atomic), so racing
        // writers must still report the loss exactly once and with the right count.
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("audit.log");
        let log = std::sync::Arc::new(FileAudit::open(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap(); // every write fails
        for _ in 0..10 {
            log.record(AuditEvent::WorkerConnected { user: "lost".into() });
        }
        std::fs::remove_dir(&path).unwrap(); // writing works again
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let (log, barrier) = (log.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    log.record(AuditEvent::WorkerConnected { user: format!("after{t}") });
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let got = lines(&path);
        let gaps: Vec<&Value> = got.iter().filter(|v| v["event"] == "audit_gap").collect();
        assert_eq!(gaps.len(), 1, "the loss must be reported once: {got:?}");
        assert_eq!(gaps[0]["lost"], 10, "and with the right count: {got:?}");
        assert_eq!(got.iter().filter(|v| v["event"] == "worker_connected").count(), 8);
    }

    #[test]
    fn a_failed_write_never_panics_and_the_loss_is_reported_by_the_next_record() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("audit.log");
        let log = FileAudit::open(&path).unwrap();
        log.record(AuditEvent::WorkerConnected { user: "ok".into() });
        // Replace the log by a directory: every write now fails.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        log.record(AuditEvent::WorkerConnected { user: "lost1".into() });
        log.record(AuditEvent::WorkerConnected { user: "lost2".into() });
        // Writing works again.
        std::fs::remove_dir(&path).unwrap();
        log.record(AuditEvent::WorkerConnected { user: "back".into() });
        let got = lines(&path);
        assert_eq!(got[0]["event"], "audit_gap");
        assert_eq!(got[0]["lost"], 2, "{got:?}");
        assert_eq!(got[1]["user"], "back");
    }

    #[test]
    fn concurrent_writers_never_interleave_a_line() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("audit.log");
        let log = std::sync::Arc::new(FileAudit::open(&path).unwrap());
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let log = log.clone();
                std::thread::spawn(move || {
                    for i in 0..50 {
                        log.record(AuditEvent::RequestRefused {
                            user: format!("user{t}"),
                            method: "session/set_mode".into(),
                            reason: format!("reason {i} {}", "z".repeat(150)),
                        });
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(lines(&path).len(), 400, "every line parses as JSON, none torn");
    }
}
