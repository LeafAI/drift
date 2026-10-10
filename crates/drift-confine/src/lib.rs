//! Irreversible self-confinement for a drift worker.
//!
//! A worker runs the agent - model-chosen shell commands, file writes, MCP servers - on behalf of
//! one user, in a container it shares with the supervisor and other users' workers. Where the
//! container cannot give each worker its own namespaces, the worker confines *itself*, once, before
//! it touches anything the user controls:
//!
//! * **Landlock**: the filesystem is reachable only through the paths in the [`Plan`] (read-only or
//!   read-write), and TCP `connect` only to the ports it lists; no TCP `bind`.
//! * **seccomp**: a denylist of syscalls a worker never needs and that widen the attack surface
//!   (ptrace and cross-process memory access, namespaces, mounts, bpf, io_uring, ...), and a
//!   `socket` filter that leaves only TCP over IPv4/IPv6.
//! * `no_new_privs`, non-dumpable, and an empty capability set. Non-dumpable protects the worker
//!   process itself; programs it starts are dumpable again after `exec`, and are kept apart by
//!   Landlock (no `/proc` access) and seccomp (no `ptrace`, no `process_vm_*`) instead.
//!
//! None of it can be undone by the process, and every layer is inherited by everything the process
//! starts. [`apply`] returns what was actually enforced; anything the plan requires and the kernel
//! cannot do is an error, never a quiet downgrade.
//!
//! Confinement applies to the **calling thread and threads it creates afterwards**, so call [`apply`]
//! before starting an async runtime or any other thread.
//!
//! Only Linux can do this. Elsewhere [`apply`] returns [`ConfineError::Unsupported`].

use std::path::PathBuf;

/// What a confined worker may reach.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// Directories (or files) readable and executable, never writable: the system's programs and
    /// libraries. Each must exist.
    pub read_only: Vec<PathBuf>,
    /// Directories readable and writable: the worker's own volume. Each must exist.
    pub read_write: Vec<PathBuf>,
    /// Individual device files opened read-write (`/dev/null`, `/dev/urandom`, ...). One that is
    /// missing or cannot be opened is skipped: containers differ in which they provide, and a
    /// daemon has no `/dev/tty`.
    pub devices: Vec<PathBuf>,
    /// TCP ports the worker may connect to, on any address. Everything else is refused.
    pub connect_ports: Vec<u16>,
    /// Whether the kernel must be able to enforce the TCP rules (Landlock ABI 4, Linux 6.7).
    pub tcp: TcpRule,
}

/// How to treat a kernel that cannot restrict TCP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TcpRule {
    /// Refuse to start without TCP rules.
    #[default]
    Required,
    /// Continue with files and syscalls only, and report `tcp: false` in [`Achieved`].
    IfAvailable,
}

#[cfg(target_os = "linux")]
impl TcpRule {
    /// Whether TCP rules will be applied, given whether the kernel can enforce them. A plan that
    /// requires them on a kernel that cannot is an error: the alternative is a worker that believes
    /// it can only reach the supervisor and can reach anything.
    pub(crate) fn decide(self, kernel_supports: bool) -> Result<bool, ConfineError> {
        match (self, kernel_supports) {
            (_, true) => Ok(true),
            (TcpRule::IfAvailable, false) => Ok(false),
            (TcpRule::Required, false) => Err(ConfineError::TcpNotEnforceable),
        }
    }
}

impl Plan {
    /// The usual shape: system directories read-only, one volume read-write, standard devices.
    pub fn standard(volume: impl Into<PathBuf>, connect_ports: Vec<u16>) -> Self {
        let existing = |paths: &[&str]| -> Vec<PathBuf> {
            paths.iter().map(PathBuf::from).filter(|p| p.exists()).collect()
        };
        Self {
            read_only: existing(&["/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/etc"]),
            read_write: vec![volume.into()],
            devices: existing(&[
                "/dev/null",
                "/dev/zero",
                "/dev/full",
                "/dev/random",
                "/dev/urandom",
                "/dev/tty",
            ]),
            connect_ports,
            tcp: TcpRule::Required,
        }
    }
}

/// What [`apply`] actually enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Achieved {
    /// The Landlock ABI version in force (1..).
    pub landlock_abi: u8,
    /// Filesystem rules are enforced.
    pub fs: bool,
    /// TCP connect/bind rules are enforced.
    pub tcp: bool,
    /// The seccomp filters are installed.
    pub seccomp: bool,
    /// `no_new_privs` is set.
    pub no_new_privs: bool,
    /// The process is non-dumpable, so same-uid processes cannot read its memory.
    pub dumpable_off: bool,
    /// No effective or permitted capability remains, and none can be regained through exec.
    pub capabilities_clear: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfineError {
    #[error("self-confinement needs Linux")]
    Unsupported,
    #[error("the plan names {what} {path}, which cannot be used: {detail}")]
    BadPath { what: &'static str, path: String, detail: String },
    #[error("the plan allows no read-write directory, so the worker would have nowhere to work")]
    NoWorkDirectory,
    #[error("Landlock is not available on this kernel: {0}")]
    LandlockUnavailable(String),
    #[error("this kernel cannot restrict TCP (Landlock ABI 4, Linux 6.7, or newer is needed)")]
    TcpNotEnforceable,
    #[error(
        "the process has {0} threads; confinement applies per thread, so threads started before it \
         would stay unconfined. Apply it first thing in main, before any runtime"
    )]
    NotSingleThreaded(usize),
    #[error("could not apply the Landlock rules: {0}")]
    Landlock(String),
    #[error("could not install the seccomp filter: {0}")]
    Seccomp(String),
    #[error("could not set {what}: {detail}")]
    Process { what: &'static str, detail: String },
    #[error(
        "capabilities remain after dropping ({detail}); a process running as root that cannot \
         drop them would hand them to every command it starts"
    )]
    CapabilitiesRetained { detail: String },
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod syscalls;

/// Confines the calling thread, and everything it creates from now on. Irreversible.
#[cfg(target_os = "linux")]
pub fn apply(plan: &Plan) -> Result<Achieved, ConfineError> {
    linux::apply(plan, &linux::Layers::ALL)
}

/// Which layers [`apply_layers`] applies.
#[cfg(all(target_os = "linux", feature = "test-layers"))]
pub use linux::Layers;

/// The seccomp denylist, by name, for tests that exercise every entry.
#[cfg(all(target_os = "linux", feature = "test-layers"))]
pub fn denied_syscalls() -> Vec<(&'static str, i64)> {
    syscalls::denied()
}

/// Applies only the chosen layers. For tests that prove each layer on its own; never for workers.
#[cfg(all(target_os = "linux", feature = "test-layers"))]
pub fn apply_layers(plan: &Plan, layers: &Layers) -> Result<Achieved, ConfineError> {
    linux::apply(plan, layers)
}

/// Confinement is Linux-only.
#[cfg(not(target_os = "linux"))]
pub fn apply(_plan: &Plan) -> Result<Achieved, ConfineError> {
    Err(ConfineError::Unsupported)
}

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn off_linux_it_refuses_instead_of_pretending() {
        assert!(matches!(apply(&Plan::default()), Err(ConfineError::Unsupported)));
    }
}

#[cfg(test)]
mod plan_tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_required_tcp_rule_on_a_kernel_without_it_is_an_error() {
        assert!(matches!(TcpRule::Required.decide(false), Err(ConfineError::TcpNotEnforceable)));
        assert!(TcpRule::Required.decide(true).unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_optional_tcp_rule_degrades_only_when_the_kernel_cannot() {
        assert!(!TcpRule::IfAvailable.decide(false).unwrap());
        assert!(TcpRule::IfAvailable.decide(true).unwrap());
    }

    #[test]
    fn the_standard_plan_keeps_only_paths_that_exist_and_one_writable_volume() {
        let dir = std::env::temp_dir();
        let plan = Plan::standard(&dir, vec![9]);
        assert_eq!(plan.read_write, vec![dir]);
        assert_eq!(plan.connect_ports, vec![9]);
        assert!(plan.read_only.iter().all(|p| p.exists()));
        assert!(plan.devices.iter().all(|p| p.exists()));
        assert!(
            !plan.read_only.iter().any(|p| p.as_os_str() == "/home" || p.as_os_str() == "/root")
        );
    }
}
