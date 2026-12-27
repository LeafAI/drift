//! Unlocking a drift process that has no terminal.
//!
//! The process listens on its own socket in a private directory and waits. `drift vault
//! unlock` sends the passphrase to every process that is waiting. The socket is gone as
//! soon as the vault is open.

use crate::{Result, Vault, VaultError};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const POLL: Duration = Duration::from_millis(100);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// Deriving the key takes about a second; a slow machine gets more.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_DELAY: Duration = Duration::from_secs(60);
const MAX_PASSPHRASE: u64 = 4096;
const OK: &[u8] = b"unlocked";

struct Socket(PathBuf);

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Waits until someone sends the right passphrase. `give_up` is asked often; when it says
/// so, the result is `None`. Wrong attempts make the next one wait, up to a minute.
pub fn wait(vault: &Path, dir: &Path, give_up: impl Fn() -> bool) -> Result<Option<Vault>> {
    let path = dir.join(format!("{}.sock", std::process::id()));
    let io = |action| {
        let path = path.clone();
        move |source| VaultError::Io { action, path, source }
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(io("cannot create"))?;
    std::fs::set_permissions(dir, PermissionsExt::from_mode(0o700))
        .map_err(io("cannot protect"))?;
    // Left by a dead process that had our process id.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).map_err(io("cannot listen on"))?;
    let _socket = Socket(path.clone());
    listener.set_nonblocking(true).map_err(io("cannot listen on"))?;

    let mut failures = 0u32;
    let mut not_before = Instant::now();
    while !give_up() {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(POLL);
                continue;
            }
            Err(e) => return Err(io("cannot listen on")(e)),
        };
        // Read even when the answer is no: closing a socket with unread data resets it on
        // Linux, and the sender would lose the reply.
        let received = receive(&mut stream).map_err(|e| e.to_string());
        let answer = if Instant::now() < not_before {
            Err("too many wrong attempts; wait a minute and try again".to_string())
        } else {
            received
                .and_then(|passphrase| Vault::unlock(vault, &passphrase).map_err(|e| e.to_string()))
        };
        let reply = answer.as_ref().map_or_else(|e| e.as_bytes(), |_| OK);
        let _ = stream.write_all(reply);
        if let Ok(vault) = answer {
            return Ok(Some(vault));
        }
        if Instant::now() >= not_before {
            failures += 1;
            let delay = Duration::from_secs(1 << failures.saturating_sub(1).min(6));
            not_before = Instant::now() + delay.min(MAX_DELAY);
        }
    }
    Ok(None)
}

fn receive(stream: &mut UnixStream) -> std::io::Result<Zeroizing<String>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    // Reserved up front, so that growing does not leave copies behind.
    let mut text = Zeroizing::new(String::with_capacity(MAX_PASSPHRASE as usize));
    stream.take(MAX_PASSPHRASE).read_to_string(&mut text)?;
    Ok(text)
}

/// The processes that wait for the passphrase. Sockets of dead ones are removed.
pub fn waiting(dir: &Path) -> Vec<(u32, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<(u32, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let pid: u32 = path.file_name()?.to_str()?.strip_suffix(".sock")?.parse().ok()?;
            // Signal 0 checks for the process without touching it.
            let alive = unsafe { libc::kill(libc::pid_t::try_from(pid).ok()?, 0) } == 0;
            if !alive {
                let _ = std::fs::remove_file(&path);
            }
            alive.then_some((pid, path))
        })
        .collect();
    found.sort();
    found
}

/// Sends the passphrase to one waiting process and reports what it said.
pub fn send(socket: &Path, passphrase: &str) -> std::result::Result<(), String> {
    let talk = || -> std::io::Result<String> {
        let mut stream = UnixStream::connect(socket)?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        stream.set_read_timeout(Some(ANSWER_TIMEOUT))?;
        stream.write_all(passphrase.as_bytes())?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut answer = String::new();
        stream.take(MAX_PASSPHRASE).read_to_string(&mut answer)?;
        Ok(answer)
    };
    match talk() {
        Ok(answer) if answer.as_bytes() == OK => Ok(()),
        Ok(answer) => Err(answer),
        Err(e) => Err(e.to_string()),
    }
}

/// Whether the program at the other end of our standard input is gone. Reads nothing.
pub fn stdin_closed() -> bool {
    // macOS reports a hang-up only when asked for it.
    let mut fd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLHUP, revents: 0 };
    // SAFETY: one valid pollfd, and a zero timeout.
    unsafe { libc::poll(&mut fd, 1, 0) > 0 && fd.revents & libc::POLLHUP != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{PASS, vault};

    #[test]
    fn a_waiting_process_opens_only_for_the_right_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let file = vault(dir.path(), "v").path().to_path_buf();
        let sockets = dir.path().join("s");
        // The wait ends by itself, so a failed assertion below cannot leave the test hanging.
        let deadline = Instant::now() + Duration::from_secs(60);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| wait(&file, &sockets, || Instant::now() > deadline));
            let socket = loop {
                if let Some((_, path)) = waiting(&sockets).pop() {
                    break path;
                }
                assert!(Instant::now() < deadline, "nothing is waiting");
                std::thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(std::fs::metadata(&sockets).unwrap().permissions().mode() & 0o777, 0o700);
            assert!(send(&socket, "a wrong passphrase").unwrap_err().contains("wrong passphrase"));
            assert!(send(&socket, PASS).unwrap_err().contains("too many"), "slowed down");
            std::thread::sleep(Duration::from_millis(1100));
            send(&socket, PASS).unwrap();
            assert!(waiter.join().unwrap().unwrap().is_some());
            assert!(!socket.exists());
        });
    }

    #[test]
    fn waiting_ends_when_told_and_dead_sockets_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let file = vault(dir.path(), "v").path().to_path_buf();
        assert!(wait(&file, dir.path(), || true).unwrap().is_none());
        let dead = dir.path().join("2147483646.sock");
        std::fs::write(&dead, "").unwrap();
        assert!(waiting(dir.path()).is_empty() && !dead.exists());
    }
}
