//! Routes `tracing` output to per-session log files instead of stderr.
//!
//! drift runs as an ACP agent over stdio; writing logs to stderr leaks raw
//! diagnostics (and ANSI escapes) into the client's transcript. Logs are
//! instead appended to the active session's `drift.log`. Events emitted before
//! any session is active (startup, CLI subcommands) fall back to a global
//! `~/.drift/drift.log` so early diagnostics are never lost.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::RwLock;

static CURRENT: RwLock<Option<PathBuf>> = RwLock::new(None);
static FALLBACK: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Sets the global fallback log path used when no session is active.
pub fn set_fallback_log(path: PathBuf) {
    *FALLBACK.write().unwrap_or_else(|p| p.into_inner()) = Some(path);
}

/// Sets (or clears, with `None`) the active session's log path. Subsequent
/// tracing events route here until changed.
pub fn set_session_log(path: Option<PathBuf>) {
    *CURRENT.write().unwrap_or_else(|p| p.into_inner()) = path;
}

fn active_path() -> Option<PathBuf> {
    if let Some(p) = CURRENT.read().unwrap_or_else(|p| p.into_inner()).clone() {
        return Some(p);
    }
    FALLBACK.read().unwrap_or_else(|p| p.into_inner()).clone()
}

/// `MakeWriter` that resolves the destination log file per event.
pub struct SessionLogMakeWriter;

/// Writer bound to a resolved path; appends each chunk to that file.
pub struct SessionLogWriter {
    path: Option<PathBuf>,
}

impl Write for SessionLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &self.path {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let mut file = OpenOptions::new().create(true).append(true).open(path)?;
                file.write(buf)
            }
            // No destination yet: silently drop so logging never panics or
            // blocks the ACP stdio loop.
            None => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SessionLogMakeWriter {
    type Writer = SessionLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SessionLogWriter { path: active_path() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tracing_subscriber::fmt::MakeWriter;

    // `CURRENT`/`FALLBACK` are process-global statics, so any two tests in
    // this module that mutate them race under cargo's default parallel test
    // execution -- e.g. `routes_to_active_session_log` setting `CURRENT` to
    // `Some(..)` while `falls_back_when_no_session_active` is between its
    // own `set_session_log(None)` and its read-back would make
    // `active_path()` resolve to the *other* test's session path instead of
    // the fallback. Every test that touches `CURRENT`/`FALLBACK` must hold
    // this lock for its whole body to keep them from interleaving.
    static GLOBAL_STATE_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn falls_back_when_no_session_active() {
        let _guard = GLOBAL_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = std::env::temp_dir().join(format!("drift-log-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let fallback = dir.join("drift.log");
        set_session_log(None);
        set_fallback_log(fallback.clone());

        let mut w = SessionLogMakeWriter.make_writer();
        w.write_all(b"hello fallback\n").unwrap();

        let contents = std::fs::read_to_string(&fallback).unwrap();
        assert!(contents.contains("hello fallback"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn routes_to_active_session_log() {
        let _guard = GLOBAL_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = std::env::temp_dir().join(format!("drift-log-sess-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let session_log = dir.join("session").join("drift.log");
        set_session_log(Some(session_log.clone()));

        let mut w = SessionLogMakeWriter.make_writer();
        w.write_all(b"session line\n").unwrap();

        let contents = std::fs::read_to_string(&session_log).unwrap();
        assert!(contents.contains("session line"));

        set_session_log(None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
