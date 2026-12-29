//! `notify.command`: the user's own command, run when the daemon needs a person.
//!
//! It is read from `config.yaml` directly, so that it works while the vault is locked, which is
//! when it matters most. It therefore cannot contain a `vault:` reference.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const TIME_LIMIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyConfig {
    /// Run by `sh`. The message is in `$DRIFT_MESSAGE` and on standard input, its kind in
    /// `$DRIFT_EVENT`.
    pub command: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    /// The daemon waits for `drift vault unlock`.
    #[cfg_attr(not(all(feature = "vault", unix)), allow(dead_code))]
    Locked,
    /// The service ended, and not because someone stopped it.
    Stopped,
    /// The system killed something the daemon had started, for lack of memory.
    OutOfMemory,
    /// `drift notify`.
    Test,
}

impl Event {
    fn name(self) -> &'static str {
        match self {
            Self::Locked => "locked",
            Self::Stopped => "stopped",
            Self::OutOfMemory => "out-of-memory",
            Self::Test => "test",
        }
    }
}

struct Notifier {
    command: String,
    path: Option<OsString>,
}

/// What `config` says about notifications, or `None` if it says nothing.
fn read(config: &Path) -> Result<Option<Notifier>, String> {
    #[derive(Deserialize)]
    struct Part {
        notify: Option<NotifyConfig>,
        path: Option<crate::config::PathConfig>,
    }
    let text = std::fs::read_to_string(config).map_err(|e| e.to_string())?;
    let part: Part = serde_yaml::from_str(&text).map_err(|e| e.to_string())?;
    let Some(notify) = part.notify.filter(|n| !n.command.trim().is_empty()) else {
        return Ok(None);
    };
    let paths = crate::config::DriftConfig { path: part.path, ..Default::default() };
    Ok(Some(Notifier { command: notify.command, path: paths.resolve_path() }))
}

impl Notifier {
    fn run(&self, event: Event, message: &str, limit: Duration) -> Result<(), String> {
        let mut command = Command::new("sh");
        command
            .args(["-c", &self.command])
            .env("DRIFT_EVENT", event.name())
            .env("DRIFT_MESSAGE", message)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(path) = &self.path {
            command.env("PATH", path);
        }
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn().map_err(|e| e.to_string())?;
        if let Some(mut stdin) = child.stdin.take() {
            // A command that does not read it is fine.
            let _ = writeln!(stdin, "{message}");
        }
        let stderr = child.stderr.take();
        let said = std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut pipe) = stderr {
                let _ = pipe.read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).trim().chars().take(300).collect::<String>()
        });
        let deadline = Instant::now() + limit;
        loop {
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(status) if status.success() => return Ok(()),
                Some(status) => {
                    return Err(format!("{status}: {}", said.join().unwrap_or_default()));
                }
                None if Instant::now() >= deadline => {
                    // On Unix with all that it started.
                    #[cfg(unix)]
                    drift_tools::process_group::kill_process_group(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("no end after {}s", limit.as_secs()));
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }
}

fn on_this_host(message: &str) -> String {
    let host = Command::new("hostname").output().ok().filter(|o| o.status.success());
    let host = host.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    match host.filter(|h| !h.is_empty()) {
        Some(host) => format!("drift on {host}: {message}"),
        None => format!("drift: {message}"),
    }
}

/// Tells the user, without waiting for it. That it failed is only logged.
pub(crate) fn tell(event: Event, message: String) {
    std::thread::spawn(move || {
        let sent = read(&crate::config::config_path()).and_then(|notifier| {
            notifier.map_or(Ok(()), |n| n.run(event, &on_this_host(&message), TIME_LIMIT))
        });
        if let Err(e) = sent {
            tracing::warn!("notify.command ({}): {e}", event.name());
        }
    });
}

/// Watches for commands of the daemon that the system kills for lack of memory.
pub(crate) async fn watch_memory() {
    let Some(mut seen) = drift_tools::oom::kills() else { return };
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let now = drift_tools::oom::kills().unwrap_or(seen);
        if now > seen {
            tell(
                Event::OutOfMemory,
                format!(
                    "memory ran out and the system killed {} process(es) it had started",
                    now - seen
                ),
            );
        }
        seen = now;
    }
}

#[derive(clap::Args, Debug)]
pub(crate) struct NotifyArgs {
    /// What to say
    #[arg(default_value = "this is a test")]
    message: String,

    /// Run by the systemd unit when the service has ended: says why, unless it was asked to stop
    #[arg(long, hide = true)]
    service_ended: bool,
}

pub(crate) fn run(args: &NotifyArgs) -> Result<(), String> {
    let (event, message) = if args.service_ended {
        let var = |name| std::env::var(name).unwrap_or_default();
        let Some(message) = why_it_ended(&var("SERVICE_RESULT"), &var("EXIT_STATUS")) else {
            return Ok(());
        };
        (Event::Stopped, message)
    } else {
        (Event::Test, args.message.clone())
    };
    match read(&crate::config::config_path())? {
        Some(notifier) => notifier.run(event, &on_this_host(&message), TIME_LIMIT),
        None if args.service_ended => Ok(()),
        None => Err("config.yaml has no notify.command".to_string()),
    }
}

fn why_it_ended(result: &str, status: &str) -> Option<String> {
    let why = match result {
        "" | "success" => return None,
        "oom-kill" => "memory ran out".to_string(),
        "signal" | "core-dump" => format!("it was killed ({status})"),
        "exit-code" => format!("it failed (exit code {status})"),
        other => other.to_string(),
    };
    Some(format!("the service has stopped: {why}. systemd starts it again"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn config(dir: &Path, yaml: &str) -> Result<Option<Notifier>, String> {
        let path = dir.join("config.yaml");
        std::fs::write(&path, yaml).unwrap();
        read(&path)
    }

    #[test]
    fn the_command_gets_the_message_as_text_and_works_beside_a_locked_vault() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let yaml = format!(
            "credentials: {{c: {{api_key: 'vault:c'}}}}\nnotify:\n  command: 'cat > {0}; printf \
             \"%s|%s\" \"$DRIFT_EVENT\" \"$DRIFT_MESSAGE\" >> {0}'\n",
            out.display()
        );
        let notifier = config(dir.path(), &yaml).unwrap().unwrap();
        let message = "a $(touch nope) `b` \"c\"";
        notifier.run(Event::Locked, message, TIME_LIMIT).unwrap();
        let wrote = std::fs::read_to_string(out).unwrap();
        assert_eq!(wrote, format!("{message}\nlocked|{message}"));
    }

    #[test]
    fn a_command_that_fails_or_hangs_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let run = |command: &str, limit| {
            let yaml = format!("notify: {{command: '{command}'}}");
            config(dir.path(), &yaml).unwrap().unwrap().run(Event::Test, "m", limit)
        };
        let error = run("echo no session >&2; exit 3", TIME_LIMIT).unwrap_err();
        assert!(error.contains('3') && error.contains("no session"), "{error}");
        let began = Instant::now();
        assert!(run("sleep 20", Duration::from_millis(200)).is_err());
        assert!(began.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn nothing_is_said_without_a_command_or_when_the_user_stopped_the_service() {
        let dir = tempfile::tempdir().unwrap();
        assert!(config(dir.path(), "providers: {}").unwrap().is_none());
        assert!(config(dir.path(), "notify: {command: x, mail: y}").is_err());
        assert_eq!(why_it_ended("success", "0"), None);
        assert!(why_it_ended("oom-kill", "KILL").unwrap().contains("memory"));
    }
}
