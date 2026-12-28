//! `/input <cmd> [argv...]`: a process whose standard output stands in for the user's typing.
//!
//! The command is started (or, if the same command line is already running for the session, left
//! alone) and every line it prints becomes a user message that interrupts whatever the agent is
//! doing and starts a new turn. Lines are plain text: they are never parsed as `/commands` or
//! `!escapes`, so what the process prints cannot run anything or change the session's settings.
//!
//! An input source is a background task of kind `input`, so `/task` lists it, `/task cancel`
//! stops it, and it dies with its session and with the process, as every other background task
//! does. What differs between transports (ACP and terminal chat) is how a line starts a turn and
//! how the user is told something; that is the [`InputHost`] trait. Everything else lives here and
//! needs only a [`drift_core::SessionManager`], so it is tested without a server.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use drift_core::{BackgroundTaskInfo, BackgroundTaskStatus, SessionId, SessionManager};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::slash::InputCommand;

/// The kind a source is registered under in the session's background task table.
pub(crate) const INPUT_TASK_KIND: &str = "input";

/// Lines longer than this are cut (and say so); the rest of the line is discarded.
const MAX_LINE_BYTES: usize = 64 * 1024;

/// Lines that arrive within this long of each other are one message, so a burst interrupts once.
const QUIET: Duration = Duration::from_millis(100);

/// A burst is cut here even if the process is still printing.
const MAX_BATCH_LINES: usize = 200;
const MAX_BATCH_BYTES: usize = 256 * 1024;

/// How many lines may wait for the session before the process is made to wait (pipe back-pressure).
const LINE_QUEUE: usize = 1024;

/// How much of the process's stderr is kept to explain a failure.
const STDERR_TAIL_BYTES: usize = 4096;

/// How long `/input` waits to learn that the command died at once (bad arguments, missing file).
pub(crate) const STARTUP_WINDOW: Duration = Duration::from_secs(1);

/// What differs between the transports an input source can feed.
#[async_trait]
pub(crate) trait InputHost: Send + Sync + 'static {
    /// Shows text the source has just printed, as it arrives, before (and whether or not) it is a
    /// complete line. It is not yet input; only [`Self::deliver`] is.
    async fn echo(&self, text: String);
    /// Hands over the lines the source has completed (their newline has arrived) as the user's
    /// next message: interrupt the turn in flight and start a new one. The text was already
    /// passed to [`Self::echo`], so it is not shown again.
    async fn deliver(&self, text: String);
    /// Tells the user something about the source itself (it ended, and how).
    async fn notify(&self, text: String);
}

/// What `run_command` needs to know about the session it acts for.
#[derive(Clone)]
pub(crate) struct InputContext {
    pub sessions: SessionManager,
    pub session_id: SessionId,
    pub cwd: PathBuf,
    /// The session's limit on running background tasks (`0` turns them off).
    pub max_tasks: usize,
    /// A supervisor's policy forbids the user-typed shell escape, and this is one.
    pub disabled_by_policy: bool,
    pub startup_window: Duration,
}

/// Splits `/input`'s argument text into an argv: whitespace separates words, `'...'` is literal,
/// `"..."` allows `\"` and `\\`, and a backslash outside quotes escapes the next character.
pub(crate) fn parse_argv(text: &str) -> Result<Vec<String>, String> {
    let mut argv = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    argv.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err("unterminated ' quote".to_string()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(e @ ('"' | '\\')) => word.push(e),
                            Some(other) => {
                                word.push('\\');
                                word.push(other);
                            }
                            None => return Err("unterminated \" quote".to_string()),
                        },
                        Some(c) => word.push(c),
                        None => return Err("unterminated \" quote".to_string()),
                    }
                }
            }
            '\\' => {
                in_word = true;
                word.push(chars.next().unwrap_or('\\'));
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        argv.push(word);
    }
    Ok(argv)
}

/// The inverse of [`parse_argv`]: the command line as one string that parses back to `argv`.
/// It is the source's name in `/task` and what "already running" is decided on.
pub(crate) fn render_argv(argv: &[String]) -> String {
    let plain = |a: &str| {
        !a.is_empty() && a.chars().all(|c| c.is_alphanumeric() || "-_./=:@%+,".contains(c))
    };
    argv.iter()
        .map(|a| {
            if plain(a) {
                a.clone()
            } else {
                format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\""))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the reader makes of the process's output as it arrives.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event {
    /// Text that has just arrived, shown to the user at once. It is not input yet.
    Echo(String),
    /// A line is complete (its newline arrived): this is input. Its text was already echoed.
    Line(String),
}

/// Turns bytes into text a piece at a time: a character split across two reads is held back until
/// its end arrives, and bytes that are not UTF-8 become U+FFFD instead of failing.
#[derive(Default)]
struct Utf8Pieces {
    held: Vec<u8>,
}

impl Utf8Pieces {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.held.extend_from_slice(bytes);
        let mut out = String::new();
        let mut rest: &[u8] = &self.held;
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(e) => {
                    let (valid, after) = rest.split_at(e.valid_up_to());
                    out.push_str(&String::from_utf8_lossy(valid));
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{fffd}');
                            rest = &after[n..];
                        }
                        None => {
                            rest = after;
                            break;
                        }
                    }
                }
            }
        }
        self.held = rest.to_vec();
        out
    }

    /// Whatever is still held, as text (an unfinished character becomes U+FFFD).
    fn finish(&mut self) -> String {
        let out = String::from_utf8_lossy(&self.held).into_owned();
        self.held.clear();
        out
    }
}

fn echoable(text: String) -> String {
    if text.contains('\r') { text.replace('\r', "") } else { text }
}

/// Reads `reader` to its end, sending [`Event::Echo`] for text as it arrives and [`Event::Line`]
/// for each line whose newline has arrived. A line is kept to `max` bytes (the rest of it is
/// neither echoed nor kept, and is dropped without being buffered); a trailing `\r` is dropped.
/// Returns whether the output ended in the middle of a line that had text in it: that text was
/// echoed but, having no newline, was never sent as input.
pub(crate) async fn read_events<R: AsyncBufRead + Unpin>(
    mut reader: R,
    max: usize,
    tx: mpsc::Sender<Event>,
) -> std::io::Result<bool> {
    let mut line: Vec<u8> = Vec::new();
    let mut cut = false;
    let mut pieces = Utf8Pieces::default();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            let rest = echoable(pieces.finish());
            if !rest.is_empty() && tx.send(Event::Echo(rest)).await.is_err() {
                return Ok(false);
            }
            return Ok(line.iter().any(|b| !b.is_ascii_whitespace()));
        }
        let mut consumed = 0;
        while consumed < chunk.len() {
            let rest = &chunk[consumed..];
            let newline = rest.iter().position(|b| *b == b'\n');
            let content = &rest[..newline.unwrap_or(rest.len())];
            let room = max.saturating_sub(line.len());
            let keep = &content[..content.len().min(room)];
            cut |= keep.len() < content.len();
            line.extend_from_slice(keep);
            let mut shown = pieces.push(keep);
            if newline.is_some() {
                shown.push_str(&pieces.finish());
                shown.push('\n');
            }
            let shown = echoable(shown);
            if !shown.is_empty() && tx.send(Event::Echo(shown)).await.is_err() {
                return Ok(false);
            }
            consumed += content.len() + usize::from(newline.is_some());
            if newline.is_some() {
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                let mut text = String::from_utf8_lossy(&line).into_owned();
                if cut {
                    text = format!("{text} [line cut at {max} bytes]");
                }
                line.clear();
                cut = false;
                if !text.trim().is_empty() && tx.send(Event::Line(text)).await.is_err() {
                    return Ok(false);
                }
            }
        }
        reader.consume(consumed);
    }
}

/// Waits for a line, then keeps taking lines until none has arrived for `quiet` (or a cap is hit),
/// and returns them as one message. Text that arrives meanwhile is echoed to `host` at once and
/// does not hold the message back. `None` once the stream has ended and nothing is pending.
pub(crate) async fn next_message(
    rx: &mut mpsc::Receiver<Event>,
    quiet: Duration,
    host: &dyn InputHost,
) -> Option<String> {
    let first = loop {
        match rx.recv().await? {
            Event::Echo(text) => host.echo(text).await,
            Event::Line(line) => break line,
        }
    };
    let mut bytes = first.len();
    let mut lines = vec![first];
    let mut deadline = tokio::time::Instant::now() + quiet;
    while lines.len() < MAX_BATCH_LINES && bytes < MAX_BATCH_BYTES {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => break,
            event = rx.recv() => match event {
                Some(Event::Echo(text)) => host.echo(text).await,
                Some(Event::Line(line)) => {
                    bytes += line.len();
                    lines.push(line);
                    deadline = tokio::time::Instant::now() + quiet;
                }
                None => break,
            },
        }
    }
    Some(lines.join("\n"))
}

/// Keeps the last `cap` bytes of everything `reader` yields.
async fn read_tail<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > cap {
                    let cut = tail.len() - cap;
                    tail.drain(..cut);
                }
            }
            Err(e) => {
                tracing::debug!("input source: reading stderr failed: {e}");
                break;
            }
        }
    }
    tail
}

/// How the process ended, as the user is told it.
#[derive(Debug, Clone)]
struct ExitReport {
    success: bool,
    how: String,
    stderr: String,
    /// Output ended in the middle of a line, which was therefore never sent as input.
    unfinished: bool,
}

fn describe_exit(status: &std::io::Result<std::process::ExitStatus>) -> (bool, String) {
    match status {
        Ok(s) => match s.code() {
            Some(code) => (s.success(), format!("exit code {code}")),
            None => {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(sig) = s.signal() {
                        return (false, format!("killed by signal {sig}"));
                    }
                }
                (false, "ended abnormally".to_string())
            }
        },
        Err(e) => (false, format!("could not be waited for: {e}")),
    }
}

fn with_stderr(head: String, stderr: &str) -> String {
    let stderr = stderr.trim();
    if stderr.is_empty() { head } else { format!("{head}\nstderr:\n{stderr}") }
}

fn spawn_child(
    argv: &[String],
    cwd: &std::path::Path,
    env: &[(String, String)],
) -> std::io::Result<Child> {
    let Some((program, args)) = argv.split_first() else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "no command given"));
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.spawn()
}

/// Stops the process and everything it started. A no-op for a process that already ended.
async fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid
        && let Err(e) =
            tokio::task::spawn_blocking(move || crate::shell_escape::kill_process_group(pid)).await
    {
        tracing::warn!("input source: killing process group {pid} failed: {e}");
    }
}

/// Everything the pump task owns.
struct Pump {
    child: Child,
    command_line: String,
    task_id: String,
    sessions: SessionManager,
    session_id: SessionId,
    cancel: CancellationToken,
    host: Arc<dyn InputHost>,
    startup: oneshot::Sender<ExitReport>,
}

/// Reads the process's output into messages for `host` until it ends or is cancelled, then reports
/// how it ended: to `startup` if `/input` is still waiting for that, else to the user directly.
async fn pump(p: Pump) {
    let Pump { mut child, command_line, task_id, sessions, session_id, cancel, host, startup } = p;
    let pid = child.id();
    let (line_tx, mut line_rx) = mpsc::channel::<Event>(LINE_QUEUE);
    let reader = child.stdout.take().map(|out| {
        tokio::spawn(async move {
            match read_events(BufReader::new(out), MAX_LINE_BYTES, line_tx).await {
                Ok(unfinished) => unfinished,
                Err(e) => {
                    tracing::debug!("input source: reading stdout failed: {e}");
                    false
                }
            }
        })
    });
    let stderr_task = child.stderr.take().map(|e| tokio::spawn(read_tail(e, STDERR_TAIL_BYTES)));

    let mut cancelled = loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break true,
            batch = next_message(&mut line_rx, QUIET, host.as_ref()) => match batch {
                Some(text) => host.deliver(text).await,
                None => break false,
            },
        }
    };
    if cancelled {
        kill_group(pid).await;
    }
    let status = if cancelled {
        child.wait().await
    } else {
        tokio::select! {
            () = cancel.cancelled() => {
                cancelled = true;
                kill_group(pid).await;
                child.wait().await
            }
            status = child.wait() => status,
        }
    };
    if cancelled {
        return;
    }
    let stderr = match stderr_task {
        Some(task) => match tokio::time::timeout(Duration::from_secs(1), task).await {
            Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
            _ => String::new(),
        },
        None => String::new(),
    };
    let unfinished = match reader {
        Some(task) => task.await.unwrap_or(false),
        None => false,
    };
    let (success, how) = describe_exit(&status);
    let report = ExitReport { success, how, stderr, unfinished };
    let summary = format!("`{command_line}` ended ({})", report.how);
    let state =
        if success { BackgroundTaskStatus::Completed } else { BackgroundTaskStatus::Failed };
    sessions.complete_background_task(&session_id, &task_id, state, Some(summary)).await;
    if let Err(unclaimed) = startup.send(report) {
        host.notify(ended_notice(&command_line, &unclaimed)).await;
    }
}

const UNFINISHED_NOTE: &str =
    "Its last line had no newline, so it was shown but not sent as input.";

fn ended_notice(command_line: &str, report: &ExitReport) -> String {
    let mut head = format!("Input source `{command_line}` ended ({}).", report.how);
    if report.unfinished {
        head = format!("{head} {UNFINISHED_NOTE}");
    }
    with_stderr(head, &report.stderr)
}

fn running_inputs(tasks: &[BackgroundTaskInfo]) -> impl Iterator<Item = &BackgroundTaskInfo> {
    tasks.iter().filter(|t| t.kind == INPUT_TASK_KIND && t.status == BackgroundTaskStatus::Running)
}

/// Runs one `/input` subcommand and returns the reply for the user.
pub(crate) async fn run_command(
    ctx: &InputContext,
    cmd: InputCommand,
    host: Arc<dyn InputHost>,
) -> String {
    match cmd {
        InputCommand::List => list(ctx).await,
        InputCommand::Stop { target } => stop(ctx, target.as_deref()).await,
        InputCommand::Start { argv } => start(ctx, argv, host).await,
    }
}

async fn list(ctx: &InputContext) -> String {
    let tasks = ctx.sessions.list_background_tasks(&ctx.session_id).await;
    let lines: Vec<String> = tasks
        .iter()
        .filter(|t| t.kind == INPUT_TASK_KIND)
        .map(|t| format!("- `{}` {:?} — {}", t.id, t.status, t.description))
        .collect();
    if lines.is_empty() {
        "No input sources. Start one with `/input <cmd> [argv...]`.".to_string()
    } else {
        format!("## Input sources\n\n{}", lines.join("\n"))
    }
}

async fn stop(ctx: &InputContext, target: Option<&str>) -> String {
    let tasks = ctx.sessions.list_background_tasks(&ctx.session_id).await;
    let wanted =
        target.map(|t| parse_argv(t).map(|a| render_argv(&a)).unwrap_or_else(|_| t.to_string()));
    let ids: Vec<String> = running_inputs(&tasks)
        .filter(|t| match (target, &wanted) {
            (Some(raw), Some(line)) => t.id == raw || &t.description == line,
            _ => true,
        })
        .map(|t| t.id.clone())
        .collect();
    if ids.is_empty() {
        return match target {
            Some(t) => format!("No running input source matches `{t}`."),
            None => "No input source is running.".to_string(),
        };
    }
    let mut stopped = Vec::new();
    for id in &ids {
        match ctx.sessions.cancel_background_task(&ctx.session_id, id).await {
            Ok(()) => stopped.push(id.clone()),
            Err(e) => tracing::warn!("input source {id}: stop failed: {e}"),
        }
    }
    format!(
        "Stopped input source{} {}.",
        if stopped.len() == 1 { "" } else { "s" },
        stopped.join(", ")
    )
}

async fn start(ctx: &InputContext, argv: Vec<String>, host: Arc<dyn InputHost>) -> String {
    if ctx.disabled_by_policy {
        return "`/input` is disabled by the policy this agent runs under.".to_string();
    }
    let command_line = render_argv(&argv);
    let tasks = ctx.sessions.list_background_tasks(&ctx.session_id).await;
    if let Some(existing) = running_inputs(&tasks).find(|t| t.description == command_line) {
        return format!("`{command_line}` is already running as {}.", existing.id);
    }
    let running = tasks.iter().filter(|t| t.status == BackgroundTaskStatus::Running).count();
    if ctx.max_tasks == 0 {
        return "background tasks are turned off (max_background_tasks is 0), so an input source \
                cannot start"
            .to_string();
    }
    if let Some(reason) = crate::background_exec::refusal(running, ctx.max_tasks) {
        return format!("Cannot start `{command_line}`: {reason}");
    }
    let child = match spawn_child(&argv, &ctx.cwd, &ctx.sessions.session_env(&ctx.session_id)) {
        Ok(child) => child,
        Err(e) => return format!("Could not start `{command_line}`: {e}"),
    };
    let (task_id, cancel, _progress) = ctx
        .sessions
        .register_background_task(&ctx.session_id, INPUT_TASK_KIND, command_line.clone())
        .await;
    let (startup_tx, startup_rx) = oneshot::channel();
    tokio::spawn(pump(Pump {
        child,
        command_line: command_line.clone(),
        task_id: task_id.clone(),
        sessions: ctx.sessions.clone(),
        session_id: ctx.session_id.clone(),
        cancel,
        host,
        startup: startup_tx,
    }));
    match tokio::time::timeout(ctx.startup_window, startup_rx).await {
        Ok(Ok(report)) if !report.success => with_stderr(
            format!("`{command_line}` failed to start ({}).", report.how),
            &report.stderr,
        ),
        Ok(Ok(report)) => {
            let mut text = format!(
                "`{command_line}` ended right away ({}); whatever it printed was delivered.",
                report.how
            );
            if report.unfinished {
                text = format!("{text} {UNFINISHED_NOTE}");
            }
            text
        }
        Ok(Err(_)) | Err(_) => format!(
            "Reading input from `{command_line}` ({task_id}). Each line it prints interrupts the \
             current turn and starts a new one; stop it with `/input stop`."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn argv(text: &str) -> Vec<String> {
        parse_argv(text).expect("parses")
    }

    #[test]
    fn parse_argv_splits_on_whitespace() {
        assert_eq!(argv("tail -f  /var/log/x"), ["tail", "-f", "/var/log/x"]);
        assert_eq!(argv("  a\tb  "), ["a", "b"]);
        assert!(argv("").is_empty());
        assert!(argv("   ").is_empty());
    }

    #[test]
    fn parse_argv_honours_quotes_and_escapes() {
        assert_eq!(argv(r#"sh -c "echo 'a b'; echo c""#), ["sh", "-c", "echo 'a b'; echo c"]);
        assert_eq!(argv("echo 'it is' fine"), ["echo", "it is", "fine"]);
        assert_eq!(argv(r#"echo "say \"hi\" \\ done""#), ["echo", r#"say "hi" \ done"#]);
        assert_eq!(argv(r"echo a\ b"), ["echo", "a b"]);
        assert_eq!(argv(r#"echo "" x"#), ["echo", "", "x"]);
        assert_eq!(argv(r#"echo a"b c"d"#), ["echo", "ab cd"]);
        assert_eq!(argv(r#"echo "a\nb""#), ["echo", r"a\nb"]);
        assert_eq!(argv(r"echo trailing\"), ["echo", r"trailing\"]);
    }

    #[test]
    fn parse_argv_rejects_unterminated_quotes() {
        assert!(parse_argv("echo 'oops").is_err());
        assert!(parse_argv(r#"echo "oops"#).is_err());
        assert!(parse_argv(r#"echo "oops\"#).is_err());
    }

    #[test]
    fn render_argv_round_trips_through_parse_argv() {
        for words in [
            vec!["tail", "-f", "/var/log/x.log"],
            vec!["sh", "-c", "echo 'a b'; echo \"c\" \\ d"],
            vec!["echo", "", "x y"],
            vec!["a=b", "c:d", "e@f"],
        ] {
            let argv: Vec<String> = words.iter().map(|s| s.to_string()).collect();
            assert_eq!(parse_argv(&render_argv(&argv)).unwrap(), argv, "{words:?}");
        }
        assert_eq!(render_argv(&["a".into(), "b c".into()]), r#"a "b c""#);
    }

    /// Everything `read_events` produces for `chunks` fed one at a time, and its "unfinished" flag.
    async fn events_of(chunks: &[&[u8]], max: usize) -> (Vec<Event>, bool) {
        let (client, mut server) = tokio::io::duplex(64);
        let (tx, mut rx) = mpsc::channel(10_000);
        let owned: Vec<Vec<u8>> = chunks.iter().map(|c| c.to_vec()).collect();
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for c in owned {
                server.write_all(&c).await.unwrap();
                server.flush().await.unwrap();
                tokio::task::yield_now().await;
            }
        });
        let reader = tokio::spawn(read_events(BufReader::new(client), max, tx));
        writer.await.unwrap();
        let unfinished = reader.await.unwrap().unwrap();
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        (events, unfinished)
    }

    /// The echoed text joined, and the completed lines.
    fn split(events: &[Event]) -> (String, Vec<String>) {
        let mut echoed = String::new();
        let mut lines = Vec::new();
        for e in events {
            match e {
                Event::Echo(t) => echoed.push_str(t),
                Event::Line(l) => lines.push(l.clone()),
            }
        }
        (echoed, lines)
    }

    #[tokio::test]
    async fn read_events_echoes_text_and_completes_a_line_only_at_its_newline() {
        let (events, unfinished) = events_of(&[b"hel", b"lo wor", b"ld\n"], 100).await;
        assert!(!unfinished);
        let (echoed, lines) = split(&events);
        assert_eq!(echoed, "hello world\n");
        assert_eq!(lines, ["hello world"]);
        let first_line = events.iter().position(|e| matches!(e, Event::Line(_))).unwrap();
        let echoes_before: String = events[..first_line]
            .iter()
            .map(|e| match e {
                Event::Echo(t) => t.as_str(),
                Event::Line(_) => "",
            })
            .collect();
        assert_eq!(echoes_before, "hello world\n", "all of it is echoed before the line is sent");
        assert!(events.len() >= 4, "pieces are echoed as they arrive, not held for the line");
    }

    #[tokio::test]
    async fn read_events_does_not_complete_a_line_without_a_newline() {
        let (events, unfinished) = events_of(&[b"done\npartial", b" words"], 100).await;
        let (echoed, lines) = split(&events);
        assert_eq!(lines, ["done"]);
        assert_eq!(echoed, "done\npartial words", "the unfinished text is still shown");
        assert!(unfinished);
    }

    #[tokio::test]
    async fn read_events_handles_several_lines_crlf_and_blank_lines() {
        let (events, unfinished) = events_of(&[b"one\r\n\n  \ntwo\n"], 100).await;
        let (echoed, lines) = split(&events);
        assert_eq!(lines, ["one", "two"], "blank lines are not input");
        assert_eq!(echoed, "one\n\n  \ntwo\n", "a carriage return is not echoed");
        assert!(!unfinished);
    }

    #[tokio::test]
    async fn read_events_an_empty_or_blank_tail_is_not_unfinished_input() {
        assert_eq!(events_of(&[], 100).await, (vec![], false));
        let (_, unfinished) = events_of(&[b"a\n   "], 100).await;
        assert!(!unfinished, "trailing spaces are not an unfinished line");
    }

    #[tokio::test]
    async fn read_events_cuts_an_overlong_line_and_keeps_the_next() {
        let (events, _) = events_of(&[b"abcdefghij\nok\n"], 4).await;
        let (echoed, lines) = split(&events);
        assert_eq!(lines, ["abcd [line cut at 4 bytes]", "ok"]);
        assert_eq!(echoed, "abcd\nok\n", "what is dropped is not echoed either");
        let (events, _) = events_of(&[b"abcd\n"], 4).await;
        assert_eq!(split(&events).1, ["abcd"], "a line exactly at the limit is not cut");
    }

    #[tokio::test]
    async fn read_events_cuts_a_line_that_grows_across_reads() {
        let (events, _) = events_of(&[b"abc", b"def", b"gh\nz\n"], 4).await;
        assert_eq!(split(&events).1, ["abcd [line cut at 4 bytes]", "z"]);
    }

    #[tokio::test]
    async fn read_events_replaces_invalid_utf8() {
        let (events, _) = events_of(&[b"caf\xe9 ok\n"], 100).await;
        let (echoed, lines) = split(&events);
        assert_eq!(lines, ["caf\u{fffd} ok"]);
        assert_eq!(echoed, "caf\u{fffd} ok\n");
    }

    #[tokio::test]
    async fn read_events_joins_a_character_split_across_reads() {
        let bytes = "héllo 世界\n".as_bytes();
        let split_at = "hé".len() - 1;
        let (events, _) = events_of(&[&bytes[..split_at], &bytes[split_at..]], 100).await;
        let (echoed, lines) = split(&events);
        assert_eq!(echoed, "héllo 世界\n");
        assert_eq!(lines, ["héllo 世界"]);
        let world = "世".as_bytes();
        let (events, _) =
            events_of(&[b"a", &world[..1], &world[1..2], &world[2..], b"\n"], 100).await;
        assert_eq!(split(&events).1, ["a世"]);
    }

    #[tokio::test]
    async fn read_events_discards_a_huge_line_without_holding_it() {
        let mut big = vec![b'x'; 3_000_000];
        big.push(b'\n');
        big.extend_from_slice(b"after\n");
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let (tx, mut rx) = mpsc::channel(100_000);
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            server.write_all(&big).await.unwrap();
        });
        let reader = tokio::spawn(read_events(BufReader::new(client), 10, tx));
        writer.await.unwrap();
        reader.await.unwrap().unwrap();
        let mut events = Vec::new();
        while let Some(e) = rx.recv().await {
            events.push(e);
        }
        assert_eq!(split(&events).1, ["xxxxxxxxxx [line cut at 10 bytes]", "after"]);
    }

    #[tokio::test]
    async fn read_events_stops_quietly_when_nobody_is_listening() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let (client, mut server) = tokio::io::duplex(64);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let _ = server.write_all(b"text\nmore\n").await;
        });
        let done = read_events(BufReader::new(client), 100, tx).await.unwrap();
        assert!(!done);
    }

    fn feed(events: Vec<Event>) -> mpsc::Receiver<Event> {
        let (tx, rx) = mpsc::channel(10_000);
        for e in events {
            tx.try_send(e).unwrap();
        }
        rx
    }

    fn line_event(t: &str) -> Event {
        Event::Line(t.to_string())
    }

    #[tokio::test(start_paused = true)]
    async fn next_message_joins_a_burst_into_one_message() {
        let host = Recorder::default();
        let mut rx = feed(vec![line_event("a"), line_event("b"), line_event("c")]);
        assert_eq!(next_message(&mut rx, QUIET, &host).await.as_deref(), Some("a\nb\nc"));
    }

    #[tokio::test(start_paused = true)]
    async fn next_message_keeps_a_steady_trickle_in_one_message() {
        let host = Recorder::default();
        let (tx, mut rx) = mpsc::channel(16);
        let feeder = tokio::spawn(async move {
            for i in 0..5 {
                tx.send(line_event(&format!("l{i}"))).await.unwrap();
                tokio::time::sleep(QUIET * 2 / 3).await;
            }
        });
        // Five lines over more than three quiet periods, each gap shorter than one: one message.
        assert_eq!(
            next_message(&mut rx, QUIET, &host).await.as_deref(),
            Some("l0\nl1\nl2\nl3\nl4")
        );
        feeder.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn next_message_splits_lines_that_arrive_apart() {
        let host = Recorder::default();
        let (tx, mut rx) = mpsc::channel(16);
        tx.send(line_event("first")).await.unwrap();
        let later = tokio::spawn(async move {
            tokio::time::sleep(QUIET * 3).await;
            tx.send(line_event("second")).await.unwrap();
        });
        assert_eq!(next_message(&mut rx, QUIET, &host).await.as_deref(), Some("first"));
        assert_eq!(next_message(&mut rx, QUIET, &host).await.as_deref(), Some("second"));
        later.await.unwrap();
        assert_eq!(next_message(&mut rx, QUIET, &host).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn next_message_echoes_text_at_once_and_does_not_send_it_as_input() {
        let host = Recorder::default();
        let mut rx = feed(vec![
            Event::Echo("typ".into()),
            Event::Echo("ing...".into()),
            line_event("typing..."),
        ]);
        assert_eq!(next_message(&mut rx, QUIET, &host).await.as_deref(), Some("typing..."));
        assert_eq!(host.echoes(), ["typ", "ing..."]);
    }

    #[tokio::test(start_paused = true)]
    async fn next_message_echo_keeps_a_burst_open_only_until_the_quiet_period_ends() {
        let host = Recorder::default();
        let (tx, mut rx) = mpsc::channel(16);
        tx.send(line_event("a")).await.unwrap();
        let feeder = tokio::spawn(async move {
            tokio::time::sleep(QUIET / 2).await;
            tx.send(Event::Echo("x".into())).await.unwrap();
            tokio::time::sleep(QUIET / 2 + Duration::from_millis(1)).await;
            tx.send(line_event("b")).await.unwrap();
        });
        // An echo is not a line: it does not extend the burst, so "b" is a later message.
        assert_eq!(next_message(&mut rx, QUIET, &host).await.as_deref(), Some("a"));
        assert_eq!(next_message(&mut rx, QUIET, &host).await.as_deref(), Some("b"));
        assert_eq!(host.echoes(), ["x"]);
        feeder.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn next_message_ends_with_none_once_the_stream_is_over() {
        let host = Recorder::default();
        let mut rx = feed(vec![Event::Echo("no newline".into())]);
        assert_eq!(next_message(&mut rx, QUIET, &host).await, None);
        assert_eq!(host.echoes(), ["no newline"], "text left over at the end is still shown");
        let mut rx = feed(vec![line_event("x")]);
        assert_eq!(next_message(&mut rx, QUIET, &host).await.as_deref(), Some("x"));
        assert_eq!(next_message(&mut rx, QUIET, &host).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn next_message_cuts_a_burst_at_the_line_cap() {
        let host = Recorder::default();
        let events = (0..MAX_BATCH_LINES + 5).map(|i| line_event(&format!("l{i}"))).collect();
        let mut rx = feed(events);
        let first = next_message(&mut rx, QUIET, &host).await.unwrap();
        assert_eq!(first.lines().count(), MAX_BATCH_LINES);
        let second = next_message(&mut rx, QUIET, &host).await.unwrap();
        assert_eq!(second.lines().count(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn next_message_cuts_a_burst_at_the_byte_cap() {
        let host = Recorder::default();
        let big = "x".repeat(MAX_BATCH_BYTES / 2);
        let mut rx = feed((0..4).map(|_| line_event(&big)).collect());
        let first = next_message(&mut rx, QUIET, &host).await.unwrap();
        assert_eq!(first.lines().count(), 2, "stops once the cap is reached");
        assert!(next_message(&mut rx, QUIET, &host).await.is_some());
    }

    #[tokio::test]
    async fn read_tail_keeps_only_the_end() {
        let data = "0123456789".repeat(1000);
        let tail = read_tail(data.as_bytes(), 25).await;
        assert_eq!(tail, data.as_bytes()[data.len() - 25..]);
        assert_eq!(read_tail(&b"short"[..], 25).await, b"short");
    }

    #[derive(Default)]
    struct Recorder {
        delivered: Mutex<Vec<String>>,
        notices: Mutex<Vec<String>>,
        echoed: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl InputHost for Recorder {
        async fn echo(&self, text: String) {
            self.echoed.lock().unwrap().push(text);
        }
        async fn deliver(&self, text: String) {
            self.delivered.lock().unwrap().push(text);
        }
        async fn notify(&self, text: String) {
            self.notices.lock().unwrap().push(text);
        }
    }

    impl Recorder {
        fn delivered(&self) -> Vec<String> {
            self.delivered.lock().unwrap().clone()
        }
        fn notices(&self) -> Vec<String> {
            self.notices.lock().unwrap().clone()
        }
        fn echoes(&self) -> Vec<String> {
            self.echoed.lock().unwrap().clone()
        }
        fn echoed_text(&self) -> String {
            self.echoes().concat()
        }
    }

    async fn context(max_tasks: usize) -> InputContext {
        let sessions = SessionManager::new();
        let session = sessions.create_session("input".to_string()).await;
        InputContext {
            sessions,
            session_id: session.id,
            cwd: std::env::temp_dir(),
            max_tasks,
            disabled_by_policy: false,
            startup_window: Duration::from_millis(400),
        }
    }

    fn start_cmd(words: &[&str]) -> InputCommand {
        InputCommand::Start { argv: words.iter().map(|s| s.to_string()).collect() }
    }

    fn sh(script: &str) -> InputCommand {
        start_cmd(&["sh", "-c", script])
    }

    async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..200 {
            if ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for {what}");
    }

    fn alive(pid: i32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    async fn running_ids(ctx: &InputContext) -> Vec<String> {
        let tasks = ctx.sessions.list_background_tasks(&ctx.session_id).await;
        running_inputs(&tasks).map(|t| t.id.clone()).collect()
    }

    #[tokio::test]
    async fn a_command_that_cannot_be_started_is_reported_and_leaves_no_task() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        let reply = run_command(&ctx, start_cmd(&["/no/such/program-xyz", "--flag"]), host).await;
        assert!(reply.contains("Could not start"), "{reply}");
        assert!(reply.contains("/no/such/program-xyz --flag"), "{reply}");
        assert!(reply.to_lowercase().contains("no such file"), "{reply}");
        assert!(ctx.sessions.list_background_tasks(&ctx.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn a_command_that_dies_at_once_is_reported_with_its_exit_code_and_stderr() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        let reply = run_command(&ctx, sh("echo $((6*7)) >&2; exit 7"), host.clone()).await;
        assert!(reply.contains("failed to start"), "{reply}");
        assert!(reply.contains("exit code 7"), "{reply}");
        assert!(reply.contains("stderr:\n42"), "stderr is shown: {reply}");
        assert!(host.notices().is_empty(), "the reply carries it, no second notice");
        assert!(running_ids(&ctx).await.is_empty());
    }

    #[tokio::test]
    async fn lines_are_delivered_as_messages_in_order_and_a_burst_is_one_message() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        let reply = run_command(
            &ctx,
            sh("echo one; echo two; echo three; sleep 0.6; echo later; sleep 5"),
            host.clone(),
        )
        .await;
        assert!(reply.contains("Reading input from"), "{reply}");
        assert!(reply.contains("task-1"), "{reply}");
        wait_for("both messages", || host.delivered().len() == 2).await;
        assert_eq!(host.delivered(), ["one\ntwo\nthree", "later"]);
        run_command(&ctx, InputCommand::Stop { target: None }, host).await;
    }

    #[tokio::test]
    async fn blank_lines_are_skipped_and_text_is_not_interpreted() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        run_command(&ctx, sh("printf '\\n   \\n/cancel\\n!rm -rf x\\n'; sleep 5"), host.clone())
            .await;
        wait_for("the lines", || !host.delivered().is_empty()).await;
        assert_eq!(host.delivered(), ["/cancel\n!rm -rf x"]);
        run_command(&ctx, InputCommand::Stop { target: None }, host).await;
    }

    #[tokio::test]
    async fn text_is_echoed_as_it_arrives_and_only_a_newline_sends_it() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        run_command(
            &ctx,
            sh("printf 'par'; sleep 0.5; printf 'tial'; sleep 1; echo ' done'; sleep 5"),
            host.clone(),
        )
        .await;
        wait_for("the first piece", || host.echoed_text().starts_with("par")).await;
        assert!(host.delivered().is_empty(), "nothing is sent before the newline");
        wait_for("the message", || !host.delivered().is_empty()).await;
        assert_eq!(host.delivered(), ["partial done"]);
        assert_eq!(host.echoed_text(), "partial done\n");
        run_command(&ctx, InputCommand::Stop { target: None }, host).await;
    }

    #[tokio::test]
    async fn a_last_line_without_a_newline_is_shown_but_dropped_and_the_user_is_told() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        run_command(&ctx, sh("echo sent; sleep 0.7; printf 'half a thought'"), host.clone()).await;
        wait_for("the end notice", || !host.notices().is_empty()).await;
        assert_eq!(host.delivered(), ["sent"]);
        assert!(host.echoed_text().contains("half a thought"));
        let notice = host.notices().remove(0);
        assert!(notice.contains("no newline") && notice.contains("not sent as input"), "{notice}");
    }

    #[tokio::test]
    async fn a_source_that_exits_at_once_mid_line_says_so_in_the_reply() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        let reply = run_command(&ctx, sh("printf 'no newline'"), host.clone()).await;
        assert!(reply.contains("ended right away") && reply.contains("no newline"), "{reply}");
        assert!(host.delivered().is_empty());
        assert_eq!(host.echoed_text(), "no newline");
    }

    #[tokio::test]
    async fn the_command_runs_in_the_sessions_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(8).await;
        ctx.cwd = dir.path().to_path_buf();
        let host = Arc::new(Recorder::default());
        run_command(&ctx, sh("pwd; sleep 5"), host.clone()).await;
        wait_for("pwd", || !host.delivered().is_empty()).await;
        let printed = std::fs::canonicalize(host.delivered()[0].trim()).unwrap();
        assert_eq!(printed, std::fs::canonicalize(dir.path()).unwrap());
        run_command(&ctx, InputCommand::Stop { target: None }, host).await;
    }

    #[tokio::test]
    async fn starting_the_same_command_line_twice_does_not_start_a_second_process() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        run_command(&ctx, sh("sleep 30"), host.clone()).await;
        let again = run_command(&ctx, sh("sleep 30"), host.clone()).await;
        assert!(again.contains("already running as task-1"), "{again}");
        assert_eq!(running_ids(&ctx).await, ["task-1"]);
        let other = run_command(&ctx, sh("sleep 31"), host.clone()).await;
        assert!(other.contains("Reading input"), "{other}");
        assert_eq!(running_ids(&ctx).await.len(), 2);
        run_command(&ctx, InputCommand::Stop { target: None }, host).await;
    }

    #[tokio::test]
    async fn stop_kills_the_process_group_and_names_what_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        let script = format!("echo $$ > {}; (sleep 60 &) ; echo up; sleep 60", pidfile.display());
        run_command(&ctx, sh(&script), host.clone()).await;
        wait_for("the child to start", || host.delivered().iter().any(|m| m == "up")).await;
        let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        assert!(alive(pid));

        let reply = run_command(&ctx, InputCommand::Stop { target: None }, host.clone()).await;
        assert!(reply.contains("Stopped input source task-1"), "{reply}");
        wait_for("the process to die", || !alive(pid)).await;
        assert!(running_ids(&ctx).await.is_empty());
        assert!(host.notices().is_empty(), "a stop the user asked for is not announced again");
    }

    #[tokio::test]
    async fn stop_can_pick_a_source_by_id_or_by_command_line() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        run_command(&ctx, sh("sleep 30"), host.clone()).await;
        run_command(&ctx, sh("sleep 31"), host.clone()).await;
        let by_id =
            run_command(&ctx, InputCommand::Stop { target: Some("task-1".into()) }, host.clone())
                .await;
        assert!(by_id.contains("task-1"), "{by_id}");
        assert_eq!(running_ids(&ctx).await, ["task-2"]);
        let line = render_argv(&["sh".into(), "-c".into(), "sleep 31".into()]);
        let by_line =
            run_command(&ctx, InputCommand::Stop { target: Some(line) }, host.clone()).await;
        assert!(by_line.contains("task-2"), "{by_line}");
        assert!(running_ids(&ctx).await.is_empty());
        let none =
            run_command(&ctx, InputCommand::Stop { target: Some("task-9".into()) }, host.clone())
                .await;
        assert!(none.contains("No running input source matches"), "{none}");
        let nothing = run_command(&ctx, InputCommand::Stop { target: None }, host).await;
        assert!(nothing.contains("No input source is running"), "{nothing}");
    }

    #[tokio::test]
    async fn task_cancel_and_session_end_kill_the_process_too() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        let mut pids = Vec::new();
        for n in 0..2 {
            let pidfile = dir.path().join(format!("pid{n}"));
            let script = format!("echo $$ > {}; echo up{n}; sleep 60", pidfile.display());
            run_command(&ctx, sh(&script), host.clone()).await;
            wait_for("start", || host.delivered().iter().any(|m| m == &format!("up{n}"))).await;
            pids.push(std::fs::read_to_string(&pidfile).unwrap().trim().parse::<i32>().unwrap());
        }
        ctx.sessions.cancel_background_task(&ctx.session_id, "task-1").await.unwrap();
        wait_for("task-1 to die", || !alive(pids[0])).await;
        assert!(alive(pids[1]));
        assert_eq!(ctx.sessions.cancel_all_background_tasks(&ctx.session_id).await, 1);
        wait_for("task-2 to die", || !alive(pids[1])).await;
    }

    #[tokio::test]
    async fn a_source_that_ends_later_tells_the_user_how() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        let reply =
            run_command(&ctx, sh("sleep 0.7; echo last; echo $((6*7)) >&2; exit 3"), host.clone())
                .await;
        assert!(reply.contains("Reading input"), "{reply}");
        wait_for("the end notice", || !host.notices().is_empty()).await;
        let notice = host.notices().remove(0);
        assert!(notice.contains("ended (exit code 3)"), "{notice}");
        assert!(notice.contains("stderr:\n42"), "{notice}");
        assert_eq!(host.delivered(), ["last"], "its output arrives before the notice");
        let tasks = ctx.sessions.list_background_tasks(&ctx.session_id).await;
        assert_eq!(tasks[0].status, BackgroundTaskStatus::Failed);
        assert!(running_ids(&ctx).await.is_empty());
    }

    #[tokio::test]
    async fn a_source_that_ends_cleanly_later_says_exit_code_zero() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        run_command(&ctx, sh("sleep 0.7"), host.clone()).await;
        wait_for("the end notice", || !host.notices().is_empty()).await;
        assert!(host.notices()[0].contains("ended (exit code 0)"), "{:?}", host.notices());
        let tasks = ctx.sessions.list_background_tasks(&ctx.session_id).await;
        assert_eq!(tasks[0].status, BackgroundTaskStatus::Completed);
    }

    #[tokio::test]
    async fn a_command_that_prints_and_exits_at_once_still_has_its_output_delivered() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        let reply = run_command(&ctx, sh("echo hello; echo world"), host.clone()).await;
        assert!(reply.contains("ended right away (exit code 0)"), "{reply}");
        assert_eq!(host.delivered(), ["hello\nworld"]);
    }

    #[tokio::test]
    async fn an_overlong_line_is_cut_and_marked() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        let script =
            format!("head -c {} /dev/zero | tr '\\0' x; echo; sleep 5", MAX_LINE_BYTES + 10);
        run_command(&ctx, sh(&script), host.clone()).await;
        wait_for("the line", || !host.delivered().is_empty()).await;
        let got = host.delivered().remove(0);
        assert!(
            got.ends_with(&format!("[line cut at {MAX_LINE_BYTES} bytes]")),
            "tail: {}",
            &got[got.len() - 40..]
        );
        assert_eq!(got.matches('x').count(), MAX_LINE_BYTES);
        run_command(&ctx, InputCommand::Stop { target: None }, host).await;
    }

    #[tokio::test]
    async fn the_limit_on_background_tasks_counts_input_sources_and_zero_turns_them_off() {
        let ctx = context(1).await;
        let host = Arc::new(Recorder::default());
        run_command(&ctx, sh("sleep 30"), host.clone()).await;
        let refused = run_command(&ctx, sh("sleep 31"), host.clone()).await;
        assert!(refused.contains("Cannot start") && refused.contains("limit is 1"), "{refused}");
        assert!(refused.contains("/task cancel"), "{refused}");
        assert_eq!(running_ids(&ctx).await.len(), 1);
        run_command(&ctx, InputCommand::Stop { target: None }, host.clone()).await;

        let off = context(0).await;
        let reply = run_command(&off, sh("sleep 30"), host).await;
        assert!(
            reply.contains("max_background_tasks is 0") && reply.contains("an input source"),
            "{reply}"
        );
        assert!(!reply.contains("without `background`"), "wrong advice for /input: {reply}");
        assert!(off.sessions.list_background_tasks(&off.session_id).await.is_empty());
    }

    #[tokio::test]
    async fn a_policy_that_forbids_shell_escapes_forbids_input_sources() {
        let mut ctx = context(8).await;
        ctx.disabled_by_policy = true;
        let host = Arc::new(Recorder::default());
        let reply = run_command(&ctx, sh("echo hi"), host.clone()).await;
        assert!(reply.contains("disabled by the policy"), "{reply}");
        assert!(host.delivered().is_empty());
        assert!(ctx.sessions.list_background_tasks(&ctx.session_id).await.is_empty());
        let listing = run_command(&ctx, InputCommand::List, host).await;
        assert!(listing.contains("No input sources"), "{listing}");
    }

    #[tokio::test]
    async fn list_shows_sources_of_this_session_only() {
        let ctx = context(8).await;
        let host = Arc::new(Recorder::default());
        assert!(
            run_command(&ctx, InputCommand::List, host.clone()).await.contains("No input sources")
        );
        run_command(&ctx, sh("sleep 30"), host.clone()).await;
        let other = ctx.sessions.create_session("other".to_string()).await;
        ctx.sessions.register_background_task(&other.id, "web_crawl", "crawl".into()).await;
        ctx.sessions
            .register_background_task(&ctx.session_id, "web_crawl", "not an input".into())
            .await;
        let listing = run_command(&ctx, InputCommand::List, host.clone()).await;
        assert!(listing.contains("task-1") && listing.contains("sleep 30"), "{listing}");
        assert!(!listing.contains("not an input"), "{listing}");
        run_command(&ctx, InputCommand::Stop { target: None }, host).await;
    }
}
