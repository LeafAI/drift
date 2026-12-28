//! The log of the operating system: journald on Linux, the unified log on macOS.
//!
//! Used when drift runs as a service. A drift that an editor started keeps to its files: its
//! stderr belongs to the client, and nobody looks for an editor's agent in the system log.

use std::io;

use tracing::Level;

/// Whether this process was started by the service manager.
pub fn is_service() -> bool {
    imp::is_service()
}

/// Prepares the system log. An error means that it cannot be used here.
pub fn open() -> io::Result<()> {
    imp::open()
}

/// Whether the system log keeps whole messages for later, so that files are not needed as well.
/// macOS cuts long messages and decides by itself what to drop.
pub const KEEPS_EVERYTHING: bool = cfg!(target_os = "linux");

/// Writes one message, tagged with the session it is about.
pub fn write(level: Level, session: Option<&str>, message: &str) -> io::Result<()> {
    imp::write(level, session, message.trim_end())
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::os::unix::net::UnixDatagram;
    use std::sync::OnceLock;

    static SOCKET: OnceLock<UnixDatagram> = OnceLock::new();

    /// A longer message would need a file descriptor passed to journald.
    const MAX_MESSAGE: usize = 48 * 1024;

    /// systemd sets `JOURNAL_STREAM` to the device and inode of the stderr it connected to the
    /// journal. Programs further down inherit the variable, but not that stderr.
    pub fn is_service() -> bool {
        let Ok(stream) = std::env::var("JOURNAL_STREAM") else { return false };
        // SAFETY: `stat` is plain data, and `fstat` only writes to it.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(libc::STDERR_FILENO, &mut stat) } != 0 {
            return false;
        }
        stream == format!("{}:{}", stat.st_dev, stat.st_ino)
    }

    pub fn open() -> io::Result<()> {
        let socket = UnixDatagram::unbound()?;
        socket.connect("/run/systemd/journal/socket")?;
        let _ = SOCKET.set(socket);
        Ok(())
    }

    pub fn write(level: Level, session: Option<&str>, message: &str) -> io::Result<()> {
        let socket = SOCKET.get().ok_or(io::ErrorKind::NotConnected)?;
        socket.send(&record(level, session, message)).map(|_| ())
    }

    fn record(level: Level, session: Option<&str>, message: &str) -> Vec<u8> {
        let priority = match level {
            Level::ERROR => "3",
            Level::WARN => "4",
            Level::INFO => "6",
            _ => "7",
        };
        let mut out = Vec::with_capacity(message.len() + 128);
        field(&mut out, "PRIORITY", priority);
        field(&mut out, "SYSLOG_IDENTIFIER", "drift");
        if let Some(session) = session {
            field(&mut out, "DRIFT_SESSION", session);
        }
        let cut = message.floor_char_boundary(MAX_MESSAGE);
        if cut < message.len() {
            field(&mut out, "MESSAGE", &format!("{} [cut]", &message[..cut]));
        } else {
            field(&mut out, "MESSAGE", message);
        }
        out
    }

    /// The form with a length, which a newline in the value cannot break out of.
    fn field(out: &mut Vec<u8>, name: &str, value: &str) {
        out.extend_from_slice(name.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
        out.push(b'\n');
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_newline_in_a_message_starts_no_new_field() {
            let bytes = record(Level::WARN, Some("s1"), "one\nPRIORITY=0");
            let mut want = b"PRIORITY\n\x01\0\0\0\0\0\0\x004\n".to_vec();
            want.extend_from_slice(b"SYSLOG_IDENTIFIER\n\x05\0\0\0\0\0\0\0drift\n");
            want.extend_from_slice(b"DRIFT_SESSION\n\x02\0\0\0\0\0\0\0s1\n");
            want.extend_from_slice(b"MESSAGE\n\x0e\0\0\0\0\0\0\0one\nPRIORITY=0\n");
            assert_eq!(bytes, want);
        }

        #[test]
        fn a_long_message_is_cut_at_a_character() {
            let bytes = record(Level::INFO, None, &"é".repeat(MAX_MESSAGE));
            assert!(bytes.len() < MAX_MESSAGE + 200);
            assert!(String::from_utf8_lossy(&bytes).contains("é [cut]"));
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::ffi::{CString, c_char};

    unsafe extern "C" {
        fn drift_os_log(kind: u8, message: *const c_char);
    }

    /// launchd starts the packaged agent directly and names it. Programs further down inherit the
    /// name, but launchd is not their parent.
    pub fn is_service() -> bool {
        // SAFETY: `getppid` has no preconditions.
        let parent = unsafe { libc::getppid() };
        parent == 1
            && std::env::var("XPC_SERVICE_NAME").is_ok_and(|n| n.starts_with("com.leafai.drift"))
    }

    pub fn open() -> io::Result<()> {
        Ok(())
    }

    pub fn write(level: Level, session: Option<&str>, message: &str) -> io::Result<()> {
        // The "info" type is kept in memory only, so INFO is written as "default".
        let kind = match level {
            Level::ERROR => 0x10,
            Level::WARN | Level::INFO => 0x00,
            _ => 0x02,
        };
        let text = match session {
            Some(session) => format!("[{session}] {message}"),
            None => message.to_string(),
        };
        let text = CString::new(text.replace('\0', " "))?;
        // SAFETY: `text` is a C string that outlives the call, and os_log copies it.
        unsafe { drift_os_log(kind, text.as_ptr()) };
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::*;

    pub fn is_service() -> bool {
        false
    }

    pub fn open() -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "this system has no log drift can write to"))
    }

    pub fn write(_: Level, _: Option<&str>, _: &str) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
