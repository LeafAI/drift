//! The Unix socket beside `drift acp --listen`, for programs of the same user on this machine.
//!
//! Who can open it could run drift and read its configuration anyway, so it asks for no login. The
//! TCP port cannot tell such a program from a stranger who comes through a tunnel.

use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;

use tokio::net::{UnixListener, UnixStream};

/// What `drift acp --listen` serves on its socket.
#[derive(Debug, Clone)]
pub(crate) struct LocalSocket {
    pub path: PathBuf,
    /// The web user that its sessions belong to, so that this user sees them in the browser.
    pub owner: Option<String>,
}

/// The socket of the daemon that listens on `port`.
pub(crate) fn path(port: u16) -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".drift").join("run").join(format!("acp-{port}.sock")))
}

/// Call it once the port is ours: a socket that is already there was left by a dead process.
pub(crate) fn bind(socket: &LocalSocket) -> io::Result<UnixListener> {
    let dir = socket.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, PermissionsExt::from_mode(0o700))?;
    match std::fs::remove_file(&socket.path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(&socket.path)?;
    std::fs::set_permissions(&socket.path, PermissionsExt::from_mode(0o600))?;
    Ok(listener)
}

/// Whether the program at the other end runs as this process's user.
pub(crate) fn is_ours(stream: &UnixStream) -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    stream.peer_cred().is_ok_and(|peer| peer.uid() == unsafe { libc::geteuid() })
}
