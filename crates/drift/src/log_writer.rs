//! Where `tracing` output goes.
//!
//! drift runs as an ACP agent over stdio; writing logs to stderr leaks raw
//! diagnostics (and ANSI escapes) into the client's transcript. Logs are
//! instead appended to the `drift.log` of the session they are about. Events
//! about no session (startup, connections, CLI subcommands) go to
//! `~/.drift/drift.log`. A drift that runs as a service writes to the system
//! log, see [`crate::system_log`].

use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use drift_core::{SessionId, SessionManager};
use tokio::task::JoinHandle;
use tracing::Level;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;

use crate::system_log;

/// A log file is set aside when it reaches this size.
const MAX_BYTES: u64 = 10 * 1024 * 1024;
/// How many files that were set aside are kept: `drift.log.1` is the newest.
const KEEP: u32 = 2;

static CURRENT: RwLock<Option<PathBuf>> = RwLock::new(None);
static FALLBACK: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Where the log goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Target {
    /// The system log when drift runs as a service, files otherwise.
    Auto,
    /// Files under `~/.drift`.
    File,
    /// journald on Linux; the unified log, and files too, on macOS.
    System,
}

/// The session that a task works for.
#[derive(Clone)]
struct SessionLog {
    id: Arc<str>,
    path: Arc<OnceLock<PathBuf>>, // set once the session is loaded
}

tokio::task_local! {
    // Of the task and not of the process: a daemon serves many sessions at once.
    static SESSION: SessionLog;
}

/// Installs the global subscriber.
pub fn init(level: &str, target: Target) -> Result<(), Box<dyn std::error::Error>> {
    let system = match target {
        Target::File => false,
        Target::Auto => system_log::is_service() && system_log::open().is_ok(),
        Target::System => {
            system_log::open().map_err(|e| format!("--log-to system: {e}"))?;
            true
        }
    };
    let max = match level {
        "trace" => Level::TRACE,
        "debug" => Level::DEBUG,
        "warn" => Level::WARN,
        "error" => Level::ERROR,
        _ => Level::INFO,
    };
    let to_system = system.then(|| {
        tracing_subscriber::fmt::layer().with_ansi(false).without_time().with_writer(ToSystem)
    });
    let to_file = (!system || !system_log::KEEPS_EVERYTHING)
        .then(|| tracing_subscriber::fmt::layer().with_ansi(false).with_writer(ToFile));
    let to_console = if system { console_log() } else { None }
        .map(|path| tracing_subscriber::fmt::layer().with_ansi(false).with_writer(ToConsole(path)));
    let subscriber = tracing_subscriber::registry()
        .with(levels(max))
        .with(to_system)
        .with(to_file)
        .with(to_console);
    tracing::subscriber::set_global_default(subscriber)?;
    Ok(())
}

/// A file that Console.app lists, with all that the service logs: of the unified log it shows only
/// what comes in while it is streaming.
fn console_log() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    Some(dirs::home_dir()?.join("Library/Logs/Drift/drift.log"))
}

/// `max` for everything but the ACP library, which logs whole messages below INFO: a request
/// can carry a session's variables, and those are never written down.
fn levels(max: Level) -> tracing_subscriber::filter::Targets {
    tracing_subscriber::filter::Targets::new()
        .with_default(max)
        .with_target("agent_client_protocol", max.min(Level::INFO))
}

/// Sets the global fallback log path used when no session is active.
pub fn set_fallback_log(path: PathBuf) {
    *FALLBACK.write().unwrap_or_else(|p| p.into_inner()) = Some(path);
}

/// Sets (or clears, with `None`) the log path of a process that has one session. A server uses
/// [`scope`] instead.
pub fn set_session_log(path: Option<PathBuf>) {
    *CURRENT.write().unwrap_or_else(|p| p.into_inner()) = path;
}

/// Runs `work` with its log going to the session. The path follows with [`locate`], since the
/// session may not be loaded yet.
pub async fn scope<F: Future>(id: &str, work: F) -> F::Output {
    SESSION.scope(SessionLog { id: id.into(), path: Arc::default() }, work).await
}

/// Says where the log file of the task's session is.
pub fn locate(path: Option<PathBuf>) {
    if let Some(path) = path {
        let _ = SESSION.try_with(|s| s.path.set(path));
    }
}

/// `tokio::spawn` for work of a session other than the caller's, or from outside one.
pub fn spawn_for<F>(manager: SessionManager, id: SessionId, work: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(async move {
        scope(&id.0, async {
            locate(manager.session_log_path(&id).await);
            work.await
        })
        .await
    })
}

/// `tokio::spawn` that stays with the caller's session.
pub fn spawn<F>(work: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match SESSION.try_with(Clone::clone) {
        Ok(session) => tokio::spawn(SESSION.scope(session, work)),
        Err(_) => tokio::spawn(work),
    }
}

/// `tokio::task::spawn_blocking` that stays with the caller's session.
pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    match SESSION.try_with(Clone::clone) {
        Ok(session) => tokio::task::spawn_blocking(move || SESSION.sync_scope(session, work)),
        Err(_) => tokio::task::spawn_blocking(work),
    }
}

fn active_path() -> Option<PathBuf> {
    if let Ok(Some(path)) = SESSION.try_with(|s| s.path.get().cloned()) {
        return Some(path);
    }
    if let Some(p) = CURRENT.read().unwrap_or_else(|p| p.into_inner()).clone() {
        return Some(p);
    }
    FALLBACK.read().unwrap_or_else(|p| p.into_inner()).clone()
}

/// Opens a log for appending. It is for its owner only, also when an older version made it
/// readable by others.
fn open_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(file)
}

fn aside(path: &Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    name.into()
}

/// Sets a full log aside. Several processes may write to one log: only the one that locks the full
/// file moves it, and one that comes later finds a new file at the path.
fn rotate(path: &Path, full: &File, max: u64) -> io::Result<()> {
    if full.try_lock().is_err() {
        return Ok(());
    }
    if std::fs::metadata(path)?.len() < max {
        return Ok(());
    }
    for n in (1..KEEP).rev() {
        let _ = std::fs::rename(aside(path, n), aside(path, n + 1));
    }
    std::fs::rename(path, aside(path, 1))
}

fn append(path: &Path, line: &[u8], max: u64) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut file = open_private(path)?;
    if file.metadata()?.len() >= max && rotate(path, &file, max).is_ok() {
        file = open_private(path)?;
    }
    file.write_all(line)
}

/// Writes each event to the file it belongs to.
struct ToFile;

/// Writes each event to the system log.
struct ToSystem;

/// Everything into one file, each line tagged with the session it is about.
struct ToConsole(PathBuf);

struct ConsoleWriter<'a>(&'a Path);

struct FileWriter;

struct SystemWriter(Level);

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // No destination yet: silently drop so logging never panics or
        // blocks the ACP stdio loop.
        if let Some(path) = active_path() {
            append(&path, buf, MAX_BYTES)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for SystemWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let session = SESSION.try_with(|s| s.id.clone()).ok();
        let text = String::from_utf8_lossy(buf);
        if system_log::write(self.0, session.as_deref(), &text).is_err()
            && system_log::KEEPS_EVERYTHING
        {
            return FileWriter.write(buf); // there is no other copy
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for ConsoleWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match SESSION.try_with(|s| s.id.clone()) {
            Ok(id) => append(self.0, &[b"[", id.as_bytes(), b"] ", buf].concat(), MAX_BYTES)?,
            Err(_) => append(self.0, buf, MAX_BYTES)?,
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for ToConsole {
    type Writer = ConsoleWriter<'a>;

    fn make_writer(&'a self) -> ConsoleWriter<'a> {
        ConsoleWriter(&self.0)
    }
}

impl<'a> MakeWriter<'a> for ToFile {
    type Writer = FileWriter;

    fn make_writer(&'a self) -> FileWriter {
        FileWriter
    }
}

impl<'a> MakeWriter<'a> for ToSystem {
    type Writer = SystemWriter;

    fn make_writer(&'a self) -> SystemWriter {
        SystemWriter(Level::INFO)
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> SystemWriter {
        SystemWriter(*meta.level())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // `CURRENT`/`FALLBACK` are process-global statics, so any two tests in
    // this module that mutate them race under cargo's default parallel test
    // execution. Every test that touches them must hold this lock for its
    // whole body to keep them from interleaving.
    static GLOBAL_STATE_LOCK: Mutex<()> = Mutex::new(());

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn the_one_session_of_a_process_comes_before_the_fallback() {
        let _guard = GLOBAL_STATE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let (fallback, session) = (dir.path().join("drift.log"), dir.path().join("s/drift.log"));
        set_fallback_log(fallback.clone());
        set_session_log(None);
        FileWriter.write_all(b"no session\n").unwrap();
        set_session_log(Some(session.clone()));
        FileWriter.write_all(b"in session\n").unwrap();
        set_session_log(None);
        assert_eq!(read(&fallback), "no session\n");
        assert_eq!(read(&session), "in session\n");
    }

    #[tokio::test]
    async fn sessions_at_once_keep_their_own_logs() {
        let dir = tempfile::tempdir().unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let work = |name: &'static str| {
            let (path, barrier) = (dir.path().join(name), barrier.clone());
            async move {
                locate(Some(path));
                barrier.wait().await; // both are located before either writes
                FileWriter.write_all(format!("{name} turn\n").as_bytes()).unwrap();
                spawn(async move { FileWriter.write_all(b"task\n").unwrap() }).await.unwrap();
                spawn_blocking(|| FileWriter.write_all(b"thread\n").unwrap()).await.unwrap();
            }
        };
        tokio::join!(tokio::spawn(scope("a", work("a"))), tokio::spawn(scope("b", work("b"))))
            .0
            .unwrap();
        assert_eq!(read(&dir.path().join("a")), "a turn\ntask\nthread\n");
        assert_eq!(read(&dir.path().join("b")), "b turn\ntask\nthread\n");
    }

    #[tokio::test]
    async fn the_console_file_has_the_lines_of_every_session() {
        let dir = tempfile::tempdir().unwrap();
        let to = ToConsole(dir.path().join("Drift/drift.log"));
        to.make_writer().write_all(b"no session\n").unwrap();
        scope("s1", async { to.make_writer().write_all(b"a turn\n").unwrap() }).await;
        assert_eq!(read(&to.0), "no session\n[s1] a turn\n");
    }

    #[test]
    fn a_full_log_is_set_aside_and_the_oldest_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drift.log");
        for n in 1..=5 {
            append(&path, format!("line {n}\n").as_bytes(), 7).unwrap();
        }
        assert_eq!(read(&path), "line 5\n");
        assert_eq!(read(&aside(&path, 1)), "line 4\n");
        assert_eq!(read(&aside(&path, 2)), "line 3\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn writers_at_once_lose_no_line_to_a_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drift.log");
        append(&path, &[b'x'; 5000], 5000).unwrap();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| (0..50).for_each(|_| append(&path, b"line\n", 5000).unwrap()));
            }
        });
        let lines = |p: &Path| read(p).matches("line\n").count();
        assert_eq!(lines(&path) + lines(&aside(&path, 1)), 400);
        assert!(!aside(&path, 2).exists(), "it was rotated twice");
    }

    #[cfg(unix)]
    #[test]
    fn a_log_is_for_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old");
        std::fs::write(&old, "").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        for path in [old, dir.path().join("new")] {
            append(&path, b"line\n", 100).unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}
